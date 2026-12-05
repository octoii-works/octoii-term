//! The local holder wire contract. Tokens are redacted in diagnostic output.

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::fmt;
use std::io;
use std::path::PathBuf;

use serde::{Deserialize, Serialize, de::DeserializeOwned};
use subtle::ConstantTimeEq;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

pub const PROTOCOL: &str = "octoii-term/holder/v1";
/// The bootstrap Authenticate/Incompatible/DrainWithToken/DrainAccepted envelope stays stable
/// between control protocol revisions. New revisions preserve its discriminants and field order.
pub const HOLDER_PROTOCOL_VERSION: u16 = 2;
pub const AUTH_TOKEN_LEN: usize = 32;
pub const RAW_TAIL_BYTES: usize = 1024 * 1024;
pub const OUTPUT_QUEUE_BYTES: usize = 8 * 1024 * 1024;
pub const MAX_WRITE_BYTES: usize = 512 * 1024;
pub const MAX_FRAME_BYTES: usize = 2 * 1024 * 1024;

#[derive(Clone, Serialize, Deserialize)]
pub struct HolderAuthToken([u8; AUTH_TOKEN_LEN]);

impl HolderAuthToken {
    pub fn generate() -> io::Result<Self> {
        let mut bytes = [0; AUTH_TOKEN_LEN];
        getrandom::fill(&mut bytes).map_err(io::Error::other)?;
        Ok(Self(bytes))
    }

    pub fn from_bytes(bytes: [u8; AUTH_TOKEN_LEN]) -> Self {
        Self(bytes)
    }

    /// For the host credential store or the initial private bootstrap pipe.
    pub fn as_bytes(&self) -> &[u8; AUTH_TOKEN_LEN] {
        &self.0
    }

    pub fn matches(&self, candidate: &Self) -> bool {
        self.0.ct_eq(&candidate.0).into()
    }
}

impl fmt::Debug for HolderAuthToken {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("HolderAuthToken([REDACTED])")
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd, Hash, Serialize, Deserialize)]
pub struct TermId(pub u64);

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct PtySize {
    pub cols: u16,
    pub rows: u16,
}

impl PtySize {
    pub fn is_valid(self) -> bool {
        (1..=1000).contains(&self.cols)
            && (1..=1000).contains(&self.rows)
            && usize::from(self.cols) * usize::from(self.rows) <= 262_144
    }
}

impl Default for PtySize {
    fn default() -> Self {
        Self { cols: 80, rows: 24 }
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct TermSpawnSpec {
    #[serde(with = "platform_path")]
    pub program: PathBuf,
    pub args: Vec<OsString>,
    pub env: BTreeMap<OsString, OsString>,
    #[serde(with = "platform_path::optional")]
    pub cwd: Option<PathBuf>,
    pub size: PtySize,
    pub interactive_shell: bool,
}

impl TermSpawnSpec {
    pub fn new(program: impl Into<PathBuf>) -> Self {
        Self {
            program: program.into(),
            args: Vec::new(),
            env: BTreeMap::new(),
            cwd: None,
            size: PtySize::default(),
            interactive_shell: false,
        }
    }
}

#[cfg(windows)]
#[path = "protocol/windows_path.rs"]
mod platform_path;

#[cfg(unix)]
mod platform_path {
    use std::ffi::OsString;
    use std::os::unix::ffi::{OsStrExt, OsStringExt};
    use std::path::{Path, PathBuf};

    use serde::{Deserialize, Deserializer, Serialize, Serializer};

    pub(super) fn serialize<S: Serializer>(path: &Path, serializer: S) -> Result<S::Ok, S::Error> {
        path.as_os_str().as_bytes().serialize(serializer)
    }

    pub(super) fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<PathBuf, D::Error> {
        Vec::<u8>::deserialize(deserializer).map(from_bytes)
    }

    fn from_bytes(bytes: Vec<u8>) -> PathBuf {
        OsString::from_vec(bytes).into()
    }

    pub(super) mod optional {
        use super::*;

        pub(in crate::protocol) fn serialize<S: Serializer>(
            path: &Option<PathBuf>,
            serializer: S,
        ) -> Result<S::Ok, S::Error> {
            path.as_deref()
                .map(|path| path.as_os_str().as_bytes())
                .serialize(serializer)
        }

        pub(in crate::protocol) fn deserialize<'de, D: Deserializer<'de>>(
            deserializer: D,
        ) -> Result<Option<PathBuf>, D::Error> {
            Option::<Vec<u8>>::deserialize(deserializer).map(|path| path.map(from_bytes))
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct ProcessIdentity {
    pub pid: u32,
    pub start_time: u64,
    pub pgid: i32,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct ProcessExit {
    pub code: Option<i32>,
    pub signal: Option<i32>,
    pub output_discarded: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum TermState {
    Running,
    Exited(ProcessExit),
    Lost,
    Unknown,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct TermInfo {
    pub id: TermId,
    pub identity: ProcessIdentity,
    pub state: TermState,
    pub size: PtySize,
    pub owner_epoch: u64,
    pub layout_epoch: u64,
    pub raw_offset: u64,
    pub echo_enabled: bool,
    pub foreground_pgid: Option<i32>,
    pub interactive_shell: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub enum ClientFrame {
    Authenticate {
        protocol: String,
        token: HolderAuthToken,
        holder_protocol_version: u16,
    },
    Request {
        id: u64,
        control_epoch: u64,
        command: Command,
    },
    DrainWithToken {
        protocol: String,
        token: HolderAuthToken,
    },
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub enum HolderFrame {
    Authenticated {
        control_epoch: u64,
        holder_gen: u64,
        terms: Vec<TermInfo>,
        holder_protocol_version: u16,
    },
    Rejected,
    Reply {
        id: u64,
        result: Result<Reply, Reject>,
    },
    Output {
        term: TermId,
        offset: u64,
        bytes: Vec<u8>,
        screen_eligible: bool,
    },
    State {
        info: TermInfo,
        screen_eligible: bool,
    },
    Incompatible {
        holder_protocol_version: u16,
    },
    DrainAccepted {
        holder_gen: u64,
    },
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub enum Command {
    Spawn(TermSpawnSpec),
    ReplayFrom {
        term: TermId,
        raw_offset: u64,
    },
    SetOwner {
        term: TermId,
        owner_epoch: u64,
    },
    Resize {
        term: TermId,
        owner_epoch: u64,
        size: PtySize,
    },
    Write {
        term: TermId,
        owner_epoch: u64,
        write_id: u64,
        kind: WriteKind,
        segments: Vec<WriteSegment>,
    },
    CancelPendingWrites {
        term: TermId,
        owner_epoch: u64,
    },
    Signal {
        term: TermId,
        signal: ProcessSignal,
    },
    Kill {
        term: TermId,
        grace_ms: u64,
    },
    EnterDrain,
    Health,
    SpawnObserved(TermSpawnSpec),
    CheckScreen {
        term: TermId,
    },
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum ProcessSignal {
    Hangup,
    Interrupt,
    Quit,
    Terminate,
    Kill,
    Stop,
    Continue,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum WriteKind {
    Controller,
    Injection,
    Query,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct WriteSegment {
    pub delay_ms: u64,
    pub bytes: Vec<u8>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum CancelReason {
    ControlChanged,
    OwnerChanged,
    Explicit,
    SecretInput,
    ProcessExited,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum SendOutcome {
    Written,
    Cancelled(CancelReason),
    PendingTimeout,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct ReplayGap {
    pub missed_from: u64,
    pub resumed_at: u64,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum DescendantStatus {
    Unconfirmed,
    /// Windows reported no active members of the terminal's owned Job.
    JobEmpty,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct TerminationReceipt {
    pub exit: ProcessExit,
    pub descendants: DescendantStatus,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct HolderStats {
    pub holder_gen: u64,
    pub control_epoch: u64,
    pub uptime_ms: u64,
    pub live_pty_count: usize,
    pub terminals: Vec<HolderTermStats>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct HolderTermStats {
    pub term: TermId,
    pub raw_offset: u64,
    pub retained_from: u64,
    pub retained_bytes: usize,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub enum Reply {
    Ack,
    Spawned(TermInfo),
    Replay {
        info: TermInfo,
        offset: u64,
        bytes: Vec<u8>,
        gap: Option<ReplayGap>,
        screen_eligible: bool,
    },
    Write {
        write_id: u64,
        outcome: SendOutcome,
    },
    Killed(TerminationReceipt),
    Stats(HolderStats),
    /// The authenticated holder's raw and layout positions, if the screen is eligible.
    ScreenPosition(Option<(u64, u64)>),
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize, thiserror::Error)]
pub enum Reject {
    #[error("the control connection has been superseded")]
    StaleControl,
    #[error("the terminal owner has changed")]
    StaleOwner,
    #[error("unknown terminal")]
    UnknownTerm,
    #[error("terminal has exited")]
    Exited,
    #[error("holder is draining")]
    Draining,
    #[error("invalid request: {0}")]
    Invalid(String),
    #[error("request exceeds the holder's queue budget")]
    Backpressure,
    #[error("process operation failed: {0}")]
    Process(String),
}

pub async fn read_frame<T: DeserializeOwned>(
    reader: &mut (impl AsyncRead + Unpin),
) -> io::Result<T> {
    let len = reader.read_u32().await? as usize;
    if len == 0 || len > MAX_FRAME_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "invalid holder frame length",
        ));
    }
    let mut bytes = vec![0; len];
    reader.read_exact(&mut bytes).await?;
    let (frame, remaining) = postcard::take_from_bytes(&bytes).map_err(io::Error::other)?;
    if !remaining.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "trailing holder frame data",
        ));
    }
    Ok(frame)
}

pub async fn write_frame<T: Serialize>(
    writer: &mut (impl AsyncWrite + Unpin),
    frame: &T,
) -> io::Result<()> {
    let bytes = postcard::to_stdvec(frame).map_err(io::Error::other)?;
    if bytes.len() > MAX_FRAME_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "holder frame too large",
        ));
    }
    writer.write_u32(bytes.len() as u32).await?;
    writer.write_all(&bytes).await
}

#[cfg(all(test, unix))]
mod tests {
    use std::os::unix::ffi::OsStringExt;

    use super::*;

    #[test]
    fn spawn_wire_round_trips_opaque_unix_paths() {
        let mut spec = TermSpawnSpec::new(OsString::from_vec(b"/tmp/program\xff".to_vec()));
        spec.cwd = Some(OsString::from_vec(b"/tmp/workspace\xfe".to_vec()).into());
        spec.args.push(OsString::from_vec(b"arg\xfd".to_vec()));
        let encoded = postcard::to_stdvec(&spec).unwrap();
        assert_eq!(
            postcard::from_bytes::<TermSpawnSpec>(&encoded).unwrap(),
            spec
        );
    }
}
