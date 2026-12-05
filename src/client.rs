use std::collections::HashMap;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;

use tokio::sync::{mpsc, oneshot, watch};

use crate::holder::{ClientStream, connect_socket};
use crate::manager::{Engine, TermError};
use crate::protocol::{
    ClientFrame, Command, HOLDER_PROTOCOL_VERSION, HolderAuthToken, HolderFrame, PROTOCOL, Reply,
    TermInfo, TermState, read_frame, write_frame,
};

const REQUEST_LIMIT: usize = 128;
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(3);

pub(crate) struct Authenticated {
    socket: PathBuf,
    wire: ClientStream,
    pub(crate) epoch: u64,
    pub(crate) generation: u64,
    pub(crate) terms: Vec<TermInfo>,
}

impl Authenticated {
    pub(crate) async fn open(path: &Path, token: HolderAuthToken) -> Result<Self, TermError> {
        let (wire, reply) = bootstrap(
            path,
            ClientFrame::Authenticate {
                protocol: PROTOCOL.into(),
                token,
                holder_protocol_version: HOLDER_PROTOCOL_VERSION,
            },
        )
        .await?;
        match reply {
            HolderFrame::Authenticated {
                control_epoch,
                holder_gen,
                terms,
                holder_protocol_version,
            } if holder_protocol_version == HOLDER_PROTOCOL_VERSION => Ok(Self {
                socket: path.into(),
                wire,
                epoch: control_epoch,
                generation: holder_gen,
                terms,
            }),
            HolderFrame::Incompatible {
                holder_protocol_version,
            }
            | HolderFrame::Authenticated {
                holder_protocol_version,
                ..
            } => Err(TermError::IncompatibleHolder {
                holder_protocol_version,
            }),
            HolderFrame::Rejected => Err(TermError::Unauthorized),
            _ => Err(TermError::Protocol("expected holder handshake")),
        }
    }

    pub(crate) fn start(self, engine: &Arc<Engine>) {
        let (tx, rx) = mpsc::channel(REQUEST_LIMIT);
        let (closed, close_reader) = watch::channel(false);
        #[cfg(unix)]
        let (reader, writer) = self.wire.into_split();
        #[cfg(windows)]
        let (reader, writer) = tokio::io::split(self.wire);
        let shared = Arc::new(Transport {
            engine: Arc::downgrade(engine),
            socket: self.socket,
            pending: Mutex::new(Some(HashMap::new())),
            closed,
        });
        engine.install_rpc(Rpc {
            shared: Arc::clone(&shared),
            tx,
            next_request: AtomicU64::new(1),
            epoch: self.epoch,
        });
        tokio::spawn(read_replies(
            reader,
            Arc::clone(&shared),
            close_reader.clone(),
        ));
        tokio::spawn(write_requests(writer, rx, shared, close_reader));
    }
}

pub(crate) async fn drain_by_token(
    path: &Path,
    token: HolderAuthToken,
    generation: u64,
) -> Result<(), TermError> {
    let (_, reply) = bootstrap(
        path,
        ClientFrame::DrainWithToken {
            protocol: PROTOCOL.into(),
            token,
        },
    )
    .await?;
    match reply {
        HolderFrame::DrainAccepted { holder_gen } if holder_gen == generation => Ok(()),
        HolderFrame::Rejected => Err(TermError::Unauthorized),
        _ => Err(TermError::Protocol(
            "expected drain receipt from the previous generation",
        )),
    }
}

async fn bootstrap(
    path: &Path,
    request: ClientFrame,
) -> Result<(ClientStream, HolderFrame), TermError> {
    let open = async {
        let mut wire = connect_socket(path).await?;
        write_frame(&mut wire, &request).await?;
        let reply = read_frame(&mut wire).await.map_err(map_handshake_error)?;
        Ok((wire, reply))
    };
    tokio::time::timeout(HANDSHAKE_TIMEOUT, open)
        .await
        .map_err(|_| TermError::HandshakeTimeout)?
}

fn map_handshake_error(error: io::Error) -> TermError {
    match error.kind() {
        io::ErrorKind::UnexpectedEof | io::ErrorKind::ConnectionReset => TermError::Unauthorized,
        _ => TermError::Io(error),
    }
}

pub(crate) type Response = oneshot::Receiver<Result<Reply, TermError>>;
type Pending = HashMap<u64, oneshot::Sender<Result<Reply, TermError>>>;

pub(crate) struct Rpc {
    shared: Arc<Transport>,
    tx: mpsc::Sender<ClientFrame>,
    next_request: AtomicU64,
    epoch: u64,
}

impl Rpc {
    pub(crate) fn submit(&self, command: Command) -> Result<Response, TermError> {
        let id = self
            .next_request
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |id| id.checked_add(1))
            .map_err(|_| TermError::Exhausted)?;
        let (reply, response) = oneshot::channel();
        let mut pending = self.shared.pending.lock().expect("holder pending requests");
        let pending = pending.as_mut().ok_or(TermError::Disconnected)?;
        if pending.len() >= REQUEST_LIMIT {
            return Err(TermError::Busy);
        }
        self.tx
            .try_send(ClientFrame::Request {
                id,
                control_epoch: self.epoch,
                command,
            })
            .map_err(|error| match error {
                mpsc::error::TrySendError::Full(_) => TermError::Busy,
                mpsc::error::TrySendError::Closed(_) => TermError::Disconnected,
            })?;
        pending.insert(id, reply);
        Ok(response)
    }

    pub(crate) async fn request(&self, command: Command) -> Result<Reply, TermError> {
        Self::finish(self.submit(command)?).await
    }

    pub(crate) async fn finish(response: Response) -> Result<Reply, TermError> {
        response.await.map_err(|_| TermError::Disconnected)?
    }
}

impl Drop for Rpc {
    fn drop(&mut self) {
        self.shared.closed.send_replace(true);
    }
}

struct Transport {
    engine: Weak<Engine>,
    socket: PathBuf,
    pending: Mutex<Option<Pending>>,
    closed: watch::Sender<bool>,
}

impl Transport {
    async fn disconnect(&self) {
        let pending = self.pending.lock().expect("holder pending requests").take();
        if let Some(pending) = pending {
            self.closed.send_replace(true);
            // A second connection is only a liveness probe. It cannot claim control without auth.
            let state = match connect_socket(&self.socket).await {
                Err(error)
                    if matches!(
                        error.kind(),
                        io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused
                    ) =>
                {
                    TermState::Lost
                }
                _ => TermState::Unknown,
            };
            if let Some(engine) = self.engine.upgrade() {
                engine.disconnected(state);
            }
            drop(pending);
        }
    }
}

async fn read_replies(
    mut reader: impl tokio::io::AsyncRead + Unpin,
    shared: Arc<Transport>,
    mut closed: watch::Receiver<bool>,
) {
    loop {
        let frame = tokio::select! {
            _ = closed.wait_for(|closed| *closed) => return,
            frame = read_frame::<HolderFrame>(&mut reader) => frame,
        };
        let Some(engine) = shared.engine.upgrade() else {
            return;
        };
        match frame {
            Ok(HolderFrame::Reply { id, result }) => {
                let reply = shared
                    .pending
                    .lock()
                    .expect("holder pending requests")
                    .as_mut()
                    .and_then(|pending| pending.remove(&id));
                let Some(reply) = reply else { break };
                let result = result.map_err(TermError::Rejected).and_then(|reply| {
                    engine.apply_reply(&reply)?;
                    Ok(reply)
                });
                let _ = reply.send(result);
            }
            Ok(HolderFrame::Output {
                term,
                offset,
                bytes,
                screen_eligible,
            }) => engine.apply_output(term, offset, &bytes, screen_eligible),
            Ok(HolderFrame::State {
                info,
                screen_eligible,
            }) => {
                if engine.apply_info(info, screen_eligible).is_err() {
                    break;
                }
            }
            _ => break,
        }
    }
    shared.disconnect().await;
}

async fn write_requests(
    mut writer: impl tokio::io::AsyncWrite + Unpin,
    mut rx: mpsc::Receiver<ClientFrame>,
    shared: Arc<Transport>,
    mut closed: watch::Receiver<bool>,
) {
    let write = async {
        while let Some(frame) = rx.recv().await {
            write_frame(&mut writer, &frame).await?;
        }
        Ok::<_, io::Error>(())
    };
    let failed = tokio::select! {
        _ = closed.wait_for(|closed| *closed) => false,
        _ = write => true,
    };
    if failed {
        shared.disconnect().await;
    }
}
