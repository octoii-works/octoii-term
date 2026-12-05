#![cfg(unix)]

use std::collections::BTreeMap;
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command as StdCommand, Stdio};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use octoii_term::protocol::{AUTH_TOKEN_LEN, ClientFrame, HolderFrame, read_frame, write_frame};
use octoii_term::vt::IncompleteReason;
use octoii_term::{
    BOOTSTRAP_ACK, HolderAuthToken, HolderCredentialStore, HolderLauncher, LaunchError, TermError,
    TermManager, TermOptions, TermSpawnSpec, TermState,
};
use tempfile::{Builder, TempDir};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::UnixStream;
use tokio::process::{Child, Command};

const HOLDER: &str = env!("CARGO_BIN_EXE_octoii-term-holder");
const TEST_TIMEOUT: Duration = Duration::from_secs(15);
const FIXTURE_ROOT: &str = "OCTOII_TERM_RECOVERY_FIXTURE_ROOT";

fn scratch() -> TempDir {
    let dir = Builder::new().prefix("ot-").tempdir_in("/tmp").unwrap();
    fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o700)).unwrap();
    dir
}

async fn until(mut predicate: impl FnMut() -> bool) {
    tokio::time::timeout(TEST_TIMEOUT, async {
        while !predicate() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("fixture did not reach the expected state");
}

struct PrivateCredentials(PathBuf);

impl HolderCredentialStore for PrivateCredentials {
    fn load(&self, generation: u64) -> io::Result<HolderAuthToken> {
        let contents = fs::read(self.0.join(format!("credential-{generation}")))?;
        let bytes: [u8; AUTH_TOKEN_LEN] = contents
            .try_into()
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "fixture token length"))?;
        Ok(HolderAuthToken::from_bytes(bytes))
    }

    fn store(&self, generation: u64, token: &HolderAuthToken) -> io::Result<()> {
        let mut file = OpenOptions::new()
            .create_new(true)
            .write(true)
            .mode(0o600)
            .open(self.0.join(format!("credential-{generation}")))?;
        file.write_all(token.as_bytes())?;
        file.sync_all()
    }
}

async fn fixture_holder(directory: &Path) -> Child {
    let mut child = Command::new(HOLDER)
        .arg("--socket")
        .arg(directory.join("holder.sock"))
        .args(["--generation", "1"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let mut token = [0; AUTH_TOKEN_LEN];
    tokio::time::timeout(
        TEST_TIMEOUT,
        child.stdout.take().unwrap().read_exact(&mut token),
    )
    .await
    .unwrap()
    .unwrap();
    PrivateCredentials(directory.into())
        .store(1, &HolderAuthToken::from_bytes(token))
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(&[BOOTSTRAP_ACK])
        .await
        .unwrap();
    child
}

fn fixture_spec(directory: &Path, script: &str) -> TermSpawnSpec {
    let mut spec = TermSpawnSpec::new("/bin/sh");
    spec.args = vec!["-c".into(), script.into()];
    spec.cwd = Some(directory.into());
    spec
}

fn fixture_daemon(directory: &Path) -> Child {
    let mut command = StdCommand::new(std::env::current_exe().unwrap());
    command
        .args(["--exact", "daemon_fixture", "--nocapture"])
        .env(FIXTURE_ROOT, directory)
        .stdin(Stdio::null())
        .stdout(Stdio::null());
    Command::from(command).kill_on_drop(true).spawn().unwrap()
}

#[tokio::test]
async fn daemon_fixture() {
    let Some(directory) = std::env::var_os(FIXTURE_ROOT).map(PathBuf::from) else {
        return;
    };
    let credential = PrivateCredentials(directory.clone()).load(1).unwrap();
    let manager = TermManager::connect(directory.join("holder.sock"), credential)
        .await
        .unwrap();
    let spec = fixture_spec(
        &directory,
        r#"
        printf 'before\n'
        while [ ! -f emit ]; do sleep 0.02; done
        printf 'after\n'
        touch emitted
        while [ ! -f overflow ]; do sleep 0.02; done
        head -c 1200000 /dev/zero | tr '\000' x
        touch overflowed
        i=0
        while [ ! -f finish ] && [ "$i" -lt 500 ]; do sleep 0.02; i=$((i+1)); done
    "#,
    );
    let id = manager.spawn(spec).await.unwrap();
    let term = manager.get(id).unwrap();
    until(|| term.read_screen(0).visible_text.contains("before")).await;
    let checkpoint = term.checkpoint().unwrap();
    fs::write(
        directory.join("checkpoint"),
        postcard::to_stdvec(&checkpoint).unwrap(),
    )
    .unwrap();
    fs::write(
        directory.join("ready"),
        format!(
            "{} {} {}",
            term.info().identity.pid,
            id.0,
            manager.control_epoch()
        ),
    )
    .unwrap();
    std::future::pending::<()>().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn holder_survives_daemon_sigkill_and_reports_distinct_recovery_gaps() {
    let directory = scratch();
    let root = directory.path();
    let socket = root.join("holder.sock");
    let mut holder = fixture_holder(root).await;
    assert_eq!(
        fs::metadata(&socket).unwrap().permissions().mode() & 0o777,
        0o600
    );
    let mut intruder = UnixStream::connect(&socket).await.unwrap();
    write_frame(
        &mut intruder,
        &ClientFrame::Authenticate {
            protocol: octoii_term::protocol::PROTOCOL.into(),
            token: HolderAuthToken::generate().unwrap(),
            holder_protocol_version: octoii_term::protocol::HOLDER_PROTOCOL_VERSION,
        },
    )
    .await
    .unwrap();
    assert!(matches!(
        read_frame(&mut intruder).await.unwrap(),
        HolderFrame::Rejected
    ));

    let mut daemon = fixture_daemon(root);
    until(|| root.join("ready").exists()).await;
    let ready = fs::read_to_string(root.join("ready")).unwrap();
    let values: Vec<u64> = ready
        .split_whitespace()
        .map(|field| field.parse().unwrap())
        .collect();
    let [pid, id, old_epoch] = values[..] else {
        panic!("invalid daemon fixture receipt")
    };
    daemon.kill().await.unwrap();
    assert!(holder.try_wait().unwrap().is_none());
    fs::write(root.join("emit"), []).unwrap();
    until(|| root.join("emitted").exists()).await;

    let token = PrivateCredentials(root.into()).load(1).unwrap();
    let checkpoint = postcard::from_bytes(&fs::read(root.join("checkpoint")).unwrap()).unwrap();
    let manager = TermManager::recover(
        &socket,
        token.clone(),
        TermOptions::default(),
        vec![checkpoint],
    )
    .await
    .unwrap();
    assert!(manager.control_epoch() > old_epoch);
    let id = octoii_term::TermId(id);
    let term = manager.get(id).unwrap();
    assert_eq!(u64::from(term.info().identity.pid), pid);
    until(|| term.read_screen(0).visible_text.contains("after")).await;
    let screen = term.read_screen(0);
    assert!(screen.visible_text.contains("before"));
    assert_eq!(screen.incomplete_reason, None);
    let checkpoint = term.checkpoint().unwrap();
    drop(term);
    drop(manager);

    fs::write(root.join("overflow"), []).unwrap();
    until(|| root.join("overflowed").exists()).await;
    let manager = TermManager::recover(&socket, token, TermOptions::default(), vec![checkpoint])
        .await
        .unwrap();
    let term = manager.get(id).unwrap();
    let gap = term.replay_gap().expect("raw byte gap");
    assert!(gap.resumed_at > gap.missed_from);
    assert!(matches!(
        term.read_screen(0).incomplete_reason,
        Some(IncompleteReason::ReplayGap | IncompleteReason::ScreenGap)
    ));
    assert!(matches!(
        term.attach(octoii_term::ViewerId(1), octoii_term::ViewerRole::Observer)
            .await,
        Err(TermError::ScreenGap)
    ));
    holder.kill().await.unwrap();
    fs::write(root.join("finish"), []).unwrap();
    until(|| matches!(term.info().state, TermState::Lost | TermState::Unknown)).await;
    assert_eq!(term.info().state, TermState::Lost);
}

#[derive(Default)]
struct MemoryStore(Mutex<BTreeMap<u64, HolderAuthToken>>);

impl HolderCredentialStore for MemoryStore {
    fn load(&self, generation: u64) -> io::Result<HolderAuthToken> {
        self.0
            .lock()
            .unwrap()
            .get(&generation)
            .cloned()
            .ok_or(io::ErrorKind::NotFound.into())
    }

    fn store(&self, generation: u64, token: &HolderAuthToken) -> io::Result<()> {
        assert!(
            self.0
                .lock()
                .unwrap()
                .insert(generation, token.clone())
                .is_none()
        );
        Ok(())
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn one_upgrade_wins_while_old_terminals_draining_keep_their_route() {
    let directory = scratch();
    let credentials = Arc::new(MemoryStore::default());
    let launcher = HolderLauncher::new(directory.path(), HOLDER, credentials.clone());
    let old = launcher
        .connect_or_spawn_holder(TermOptions::default(), Vec::new())
        .await
        .unwrap();
    let old_path = launcher.socket(1);
    let id = old
        .spawn(fixture_spec(
            directory.path(),
            r#"
        printf 'old-ready\n'
        while [ ! -f release ]; do sleep 0.02; done
        printf 'old-finished\n'
    "#,
        ))
        .await
        .unwrap();
    let term = old.get(id).unwrap();
    until(|| term.read_screen(0).visible_text.contains("old-ready")).await;
    let (a, b) = tokio::join!(
        launcher.upgrade(&old, TermOptions::default()),
        launcher.upgrade(&old, TermOptions::default())
    );
    let (Ok(new), Err(LaunchError::AlreadyUpgraded { generation: 2 })) =
        (if a.is_ok() { (a, b) } else { (b, a) })
    else {
        panic!("expected exactly one upgrade winner")
    };
    assert_eq!(new.holder_generation(), 2);
    assert_eq!(launcher.current_generation().unwrap(), Some(2));
    assert_eq!(credentials.0.lock().unwrap().len(), 2);
    assert!(old_path.exists());
    assert!(matches!(
        old.spawn(TermSpawnSpec::new("/usr/bin/true")).await,
        Err(TermError::Rejected(octoii_term::protocol::Reject::Draining))
    ));
    let new_id = new
        .spawn(TermSpawnSpec::new("/usr/bin/true"))
        .await
        .unwrap();
    until(|| matches!(new.get(new_id).unwrap().info().state, TermState::Exited(_))).await;
    fs::write(directory.path().join("release"), []).unwrap();
    until(|| term.read_screen(0).visible_text.contains("old-finished")).await;
    until(|| !old_path.exists()).await;
    new.enter_drain().await.unwrap();
    until(|| !launcher.socket(2).exists()).await;
}
