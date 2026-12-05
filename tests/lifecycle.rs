#![cfg(unix)]

use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use octoii_term::protocol::{
    ClientFrame, HOLDER_PROTOCOL_VERSION, HolderFrame, PROTOCOL, read_frame, write_frame,
};
use octoii_term::{
    HolderAuthToken, HolderCredentialStore, HolderLauncher, TermOptions, TermSpawnSpec,
};
use tempfile::{Builder, TempDir};
use tokio::net::{UnixListener, UnixStream};
use tokio::time::{sleep, timeout};

const WAIT: Duration = Duration::from_secs(15);
const IDLE: Duration = Duration::from_millis(600);

#[derive(Default)]
struct Credentials(Mutex<BTreeMap<u64, HolderAuthToken>>);

impl HolderCredentialStore for Credentials {
    fn load(&self, generation: u64) -> io::Result<HolderAuthToken> {
        self.0
            .lock()
            .unwrap()
            .get(&generation)
            .cloned()
            .ok_or(io::ErrorKind::NotFound.into())
    }

    fn store(&self, generation: u64, token: &HolderAuthToken) -> io::Result<()> {
        self.0.lock().unwrap().insert(generation, token.clone());
        Ok(())
    }
}

fn private_dir() -> TempDir {
    let dir = Builder::new().prefix("otl-").tempdir_in("/tmp").unwrap();
    fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o700)).unwrap();
    dir
}

fn launcher(dir: &Path, store: Arc<Credentials>) -> HolderLauncher {
    HolderLauncher::new(dir, env!("CARGO_BIN_EXE_octoii-term-holder"), store).with_idle_grace(IDLE)
}

async fn wait_for_removal(path: &Path) {
    timeout(WAIT, async {
        while path.exists() {
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn compatible_reclaim_preserves_generation_and_idle_exit_waits_for_live_work() {
    let dir = private_dir();
    let credentials = Arc::new(Credentials::default());
    let launcher = launcher(dir.path(), Arc::clone(&credentials));
    let options = TermOptions::default();
    let first = launcher
        .connect_or_spawn_holder(options, Vec::new())
        .await
        .unwrap();
    let first_epoch = first.control_epoch();
    let socket = launcher.socket(1);
    let mut incompatible = UnixStream::connect(&socket).await.unwrap();
    write_frame(
        &mut incompatible,
        &ClientFrame::Authenticate {
            protocol: PROTOCOL.into(),
            token: credentials.load(1).unwrap(),
            holder_protocol_version: HOLDER_PROTOCOL_VERSION + 1,
        },
    )
    .await
    .unwrap();
    assert!(matches!(
        read_frame(&mut incompatible).await.unwrap(),
        HolderFrame::Incompatible {
            holder_protocol_version: HOLDER_PROTOCOL_VERSION
        }
    ));
    let stats = first.holder_stats().await.unwrap();
    assert_eq!(stats.control_epoch, first_epoch);
    assert_eq!(stats.live_pty_count, 0);
    let current = launcher
        .connect_or_spawn_holder(options, Vec::new())
        .await
        .unwrap();
    assert_eq!(current.holder_generation(), 1);
    assert_eq!(current.control_epoch(), first_epoch + 1);
    drop(first);

    let mut spec = TermSpawnSpec::new("/bin/sh");
    spec.cwd = Some(dir.path().to_owned());
    spec.args = ["-c", "printf 'ready\\n'; i=0; while [ ! -e release ] && [ \"$i\" -lt 500 ]; do /bin/sleep 0.02; i=$((i+1)); done"]
        .map(Into::into).to_vec();
    let id = current.spawn(spec).await.unwrap();
    let stats = timeout(WAIT, async {
        loop {
            let stats = current.holder_stats().await.unwrap();
            if stats
                .terminals
                .iter()
                .any(|terminal| terminal.retained_bytes != 0)
            {
                break stats;
            }
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(
        (stats.holder_gen, stats.control_epoch, stats.live_pty_count),
        (1, first_epoch + 1, 1)
    );
    let term = stats.terminals.iter().find(|row| row.term == id).unwrap();
    assert_eq!(term.retained_from, 0);
    assert_eq!(term.raw_offset, term.retained_bytes as u64);
    drop(current);

    sleep(IDLE + Duration::from_millis(200)).await;
    assert!(socket.exists(), "holder exited with a live terminal");
    fs::write(dir.path().join("release"), []).unwrap();
    wait_for_removal(&socket).await;
    let new = launcher
        .connect_or_spawn_holder(options, Vec::new())
        .await
        .unwrap();
    assert_eq!(new.holder_generation(), 2);
    assert_eq!(new.holder_stats().await.unwrap().live_pty_count, 0);
    new.enter_drain().await.unwrap();
    wait_for_removal(&launcher.socket(2)).await;
}

#[tokio::test]
async fn coordinator_removes_a_dead_socket_before_launching_the_next_generation() {
    let dir = private_dir();
    let credentials = Arc::new(Credentials::default());
    let launcher = launcher(dir.path(), Arc::clone(&credentials));
    let stale = launcher.socket(1);
    drop(std::os::unix::net::UnixListener::bind(&stale).unwrap());
    assert!(stale.exists());
    fs::write(dir.path().join("current"), "1\n").unwrap();
    fs::write(dir.path().join("allocated"), "1\n").unwrap();
    credentials
        .store(1, &HolderAuthToken::generate().unwrap())
        .unwrap();
    let manager = launcher
        .connect_or_spawn_holder(TermOptions::default(), Vec::new())
        .await
        .unwrap();
    assert_eq!(manager.holder_generation(), 2);
    assert!(!stale.exists());
    manager.enter_drain().await.unwrap();
    wait_for_removal(&launcher.socket(2)).await;
}

#[tokio::test]
async fn incompatible_control_protocol_uses_the_authenticated_bootstrap_drain() {
    let dir = private_dir();
    let credentials = Arc::new(Credentials::default());
    let launcher = launcher(dir.path(), Arc::clone(&credentials));
    let old_socket = launcher.socket(1);
    let old = UnixListener::bind(&old_socket).unwrap();
    let token = HolderAuthToken::generate().unwrap();
    credentials.store(1, &token).unwrap();
    fs::write(dir.path().join("current"), "1\n").unwrap();
    fs::write(dir.path().join("allocated"), "1\n").unwrap();
    let previous = tokio::spawn(async move {
        loop {
            let (mut stream, _) = old.accept().await.unwrap();
            match read_frame(&mut stream).await {
                Ok(ClientFrame::Authenticate {
                    protocol,
                    token: candidate,
                    holder_protocol_version,
                }) => {
                    assert!(token.matches(&candidate));
                    assert_eq!(protocol, PROTOCOL);
                    assert_eq!(holder_protocol_version, HOLDER_PROTOCOL_VERSION);
                    write_frame(
                        &mut stream,
                        &HolderFrame::Incompatible {
                            holder_protocol_version: HOLDER_PROTOCOL_VERSION + 1,
                        },
                    )
                    .await
                    .unwrap();
                }
                Ok(ClientFrame::DrainWithToken {
                    protocol,
                    token: candidate,
                }) => {
                    assert!(token.matches(&candidate));
                    assert_eq!(protocol, PROTOCOL);
                    write_frame(&mut stream, &HolderFrame::DrainAccepted { holder_gen: 1 })
                        .await
                        .unwrap();
                    break;
                }
                Ok(unexpected) => panic!("unexpected holder bootstrap frame {unexpected:?}"),
                Err(error) if error.kind() == io::ErrorKind::UnexpectedEof => (),
                Err(error) => panic!("unexpected holder bootstrap error {error}"),
            }
        }
    });
    let manager = launcher
        .connect_or_spawn_holder(TermOptions::default(), Vec::new())
        .await
        .unwrap();
    assert_eq!(manager.holder_generation(), 2);
    timeout(WAIT, previous).await.unwrap().unwrap();
    manager.enter_drain().await.unwrap();
    wait_for_removal(&launcher.socket(2)).await;
}
