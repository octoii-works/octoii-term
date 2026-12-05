#![cfg(unix)]

use std::io::{self, BufRead, Read, Write};
use std::mem::MaybeUninit;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use octoii_term::protocol::{
    AUTH_TOKEN_LEN, ClientFrame, Command, HolderFrame, MAX_WRITE_BYTES, PROTOCOL, RAW_TAIL_BYTES,
    Reply, WriteKind, WriteSegment, read_frame, write_frame,
};
use octoii_term::{
    AttachFrame, BOOTSTRAP_ACK, CancelReason, HolderAuthToken, SendOutcome, TermId, TermInfo,
    TermManager, TermSpawnSpec, TermState, ViewerId, ViewerRole,
};
use tempfile::TempDir;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::UnixStream;
use tokio::net::unix::OwnedWriteHalf;
use tokio::process::{Child, Command as ProcessCommand};
use tokio::sync::mpsc;
use tokio::time::{sleep, timeout};

const WAIT: Duration = Duration::from_secs(8);

struct Holder {
    child: Child,
    dir: TempDir,
    socket: PathBuf,
    token: HolderAuthToken,
}

impl Holder {
    async fn launch() -> Self {
        let dir = tempfile::Builder::new()
            .prefix("ot-pty-")
            .tempdir_in("/tmp")
            .unwrap();
        let socket = dir.path().join("holder.sock");
        let mut child = bootstrap_child(&socket);
        let token = read_token(&mut child).await;
        child
            .stdin
            .take()
            .unwrap()
            .write_all(&[BOOTSTRAP_ACK])
            .await
            .unwrap();
        assert_eq!(
            std::fs::metadata(&socket).unwrap().permissions().mode() & 0o777,
            0o600
        );
        Self {
            child,
            dir,
            socket,
            token,
        }
    }

    async fn attach(&self) -> Peer {
        let (stream, epoch, terms) = self.connect().await;
        Peer::new(stream, epoch, terms)
    }

    async fn connect(&self) -> (UnixStream, u64, Vec<TermInfo>) {
        connect(&self.socket, self.token.clone()).await
    }

    async fn drain(mut self, mut peer: Peer) {
        peer.send(99, Command::EnterDrain).await;
        assert!(matches!(peer.reply(99).await, Reply::Ack));
        assert!(
            timeout(WAIT, self.child.wait())
                .await
                .unwrap()
                .unwrap()
                .success()
        );
        assert!(!self.socket.exists());
    }
}

async fn connect(
    socket: impl AsRef<Path>,
    token: HolderAuthToken,
) -> (UnixStream, u64, Vec<TermInfo>) {
    let mut stream = UnixStream::connect(socket).await.unwrap();
    authenticate(&mut stream, token).await;
    match receive(&mut stream).await {
        HolderFrame::Authenticated {
            control_epoch,
            holder_gen,
            terms,
            ..
        } => {
            assert_eq!(holder_gen, 1);
            (stream, control_epoch, terms)
        }
        frame => panic!("holder refused a valid token: {frame:?}"),
    }
}

fn bootstrap_child(socket: &Path) -> Child {
    ProcessCommand::new(env!("CARGO_BIN_EXE_octoii-term-holder"))
        .args(["--socket", socket.to_str().unwrap(), "--generation", "1"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .unwrap()
}

async fn read_token(child: &mut Child) -> HolderAuthToken {
    let mut stdout = child.stdout.take().unwrap();
    let mut token = [0; AUTH_TOKEN_LEN];
    timeout(WAIT, stdout.read_exact(&mut token))
        .await
        .unwrap()
        .unwrap();
    let mut eof = [0; 1];
    assert_eq!(
        timeout(WAIT, stdout.read(&mut eof)).await.unwrap().unwrap(),
        0
    );
    HolderAuthToken::from_bytes(token)
}

async fn authenticate(stream: &mut UnixStream, token: HolderAuthToken) {
    write_frame(
        stream,
        &ClientFrame::Authenticate {
            protocol: PROTOCOL.into(),
            token,
            holder_protocol_version: octoii_term::protocol::HOLDER_PROTOCOL_VERSION,
        },
    )
    .await
    .unwrap();
}

async fn receive(stream: &mut UnixStream) -> HolderFrame {
    timeout(WAIT, read_frame(stream)).await.unwrap().unwrap()
}

struct Peer {
    writer: OwnedWriteHalf,
    frames: mpsc::Receiver<HolderFrame>,
    reader: tokio::task::JoinHandle<()>,
    epoch: u64,
    terms: Vec<TermInfo>,
}

impl Peer {
    fn new(stream: UnixStream, epoch: u64, terms: Vec<TermInfo>) -> Self {
        let (mut reader, writer) = stream.into_split();
        let (tx, frames) = mpsc::channel(64);
        let reader = tokio::spawn(async move {
            while let Ok(frame) = read_frame(&mut reader).await {
                if tx.send(frame).await.is_err() {
                    break;
                }
            }
        });
        Self {
            writer,
            frames,
            reader,
            epoch,
            terms,
        }
    }

    async fn send(&mut self, id: u64, command: Command) {
        self.send_as(id, self.epoch, command).await.unwrap();
    }

    async fn send_as(&mut self, id: u64, control_epoch: u64, command: Command) -> io::Result<()> {
        write_frame(
            &mut self.writer,
            &ClientFrame::Request {
                id,
                control_epoch,
                command,
            },
        )
        .await
    }

    async fn frame(&mut self) -> HolderFrame {
        let frame = timeout(WAIT, self.frames.recv())
            .await
            .expect("holder frame deadline")
            .expect("holder connection closed");
        if let HolderFrame::State { info, .. } = &frame {
            self.terms.retain(|term| term.id != info.id);
            self.terms.push(info.clone());
        }
        frame
    }

    async fn reply(&mut self, id: u64) -> Reply {
        loop {
            if let HolderFrame::Reply { id: found, result } = self.frame().await
                && found == id
            {
                return result.unwrap();
            }
        }
    }

    async fn output(&mut self, target: &[u8], initial: &[u8]) -> Vec<u8> {
        let mut collected = initial.to_vec();
        while !collected.windows(target.len()).any(|part| part == target) {
            if let HolderFrame::Output { bytes, .. } = self.frame().await {
                collected.extend(bytes);
            }
        }
        collected
    }

    async fn wait_exit(&mut self, term: TermId) {
        loop {
            if let HolderFrame::State { info, .. } = self.frame().await
                && info.id == term
                && matches!(info.state, octoii_term::TermState::Exited(_))
            {
                return;
            }
        }
    }

    async fn wait_no_echo(&mut self, term: TermId) {
        while !self
            .terms
            .iter()
            .any(|info| info.id == term && !info.echo_enabled)
        {
            self.frame().await;
        }
    }
}

impl Drop for Peer {
    fn drop(&mut self) {
        self.reader.abort();
    }
}

fn shell(script: &str, paths: &[&Path]) -> TermSpawnSpec {
    let mut spec = TermSpawnSpec::new("/bin/sh");
    spec.args = ["-c".into(), script.into(), "holder-test".into()]
        .into_iter()
        .chain(paths.iter().map(|path| path.as_os_str().to_owned()))
        .collect();
    spec
}

fn write(term: TermId, owner_epoch: u64, write_id: u64, parts: &[(u64, &[u8])]) -> Command {
    Command::Write {
        term,
        owner_epoch,
        write_id,
        kind: WriteKind::Controller,
        segments: parts
            .iter()
            .map(|(delay_ms, bytes)| WriteSegment {
                delay_ms: *delay_ms,
                bytes: bytes.to_vec(),
            })
            .collect(),
    }
}

fn assert_cancelled(reply: Reply, write_id: u64, reason: CancelReason) {
    assert!(
        matches!(reply, Reply::Write { write_id: found, outcome: SendOutcome::Cancelled(found_reason) }
        if found == write_id && found_reason == reason),
        "unexpected input receipt: {reply:?}"
    );
}

fn read_fixture_token(path: impl AsRef<Path>) -> HolderAuthToken {
    HolderAuthToken::from_bytes(std::fs::read(path).unwrap().try_into().unwrap())
}

#[tokio::test]
async fn controller_daemon_fixture() {
    let Some(socket) = std::env::var_os("OCTOII_TERM_FIXTURE_SOCKET") else {
        return;
    };
    let custody = std::env::var_os("OCTOII_TERM_FIXTURE_CREDENTIAL").unwrap();
    let ready = std::env::var_os("OCTOII_TERM_FIXTURE_READY").unwrap();
    let (stream, epoch, _) = connect(socket, read_fixture_token(custody)).await;
    std::fs::write(ready, epoch.to_string()).unwrap();
    std::future::pending::<()>().await;
    drop(stream);
}

async fn fixture_daemon(holder: &Holder) -> (Child, PathBuf, u64) {
    let custody = holder.dir.path().join("fixture-credential");
    let ready = holder.dir.path().join("fixture-ready");
    let mut file = std::fs::OpenOptions::new()
        .create_new(true)
        .mode(0o600)
        .write(true)
        .open(&custody)
        .unwrap();
    file.write_all(holder.token.as_bytes()).unwrap();
    file.sync_all().unwrap();

    let child = ProcessCommand::new(std::env::current_exe().unwrap())
        .args(["--exact", "controller_daemon_fixture"])
        .env("OCTOII_TERM_FIXTURE_SOCKET", &holder.socket)
        .env("OCTOII_TERM_FIXTURE_CREDENTIAL", &custody)
        .env("OCTOII_TERM_FIXTURE_READY", &ready)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let epoch = timeout(WAIT, async {
        loop {
            if let Ok(text) = std::fs::read_to_string(&ready)
                && let Ok(epoch) = text.parse::<u64>()
            {
                return epoch;
            }
            sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
    (child, custody, epoch)
}

#[test]
fn backpressure_terminal_fixture() {
    let Some(release) = std::env::var_os("OCTOII_TERM_FIXTURE_RELEASE") else {
        return;
    };
    let release = PathBuf::from(release);
    let mut attrs = MaybeUninit::uninit();
    // Standard input is the PTY slave and tcgetattr initializes the termios on success.
    let mut attrs = unsafe {
        assert_eq!(libc::tcgetattr(libc::STDIN_FILENO, attrs.as_mut_ptr()), 0);
        attrs.assume_init()
    };
    unsafe {
        libc::cfmakeraw(&mut attrs);
        assert_eq!(
            libc::tcsetattr(libc::STDIN_FILENO, libc::TCSANOW, &attrs),
            0
        );
    }
    let mut stdin = io::stdin().lock();
    println!("READY");
    let mut first = [0; 1];
    stdin.read_exact(&mut first).unwrap();
    println!("FIRST={}", first[0] as char);

    loop {
        let mut available: libc::c_int = 0;
        // The slave's unread input count observes the backpressured bytes without consuming them.
        assert_eq!(
            unsafe { libc::ioctl(libc::STDIN_FILENO, libc::FIONREAD, &mut available) },
            0
        );
        if available > 0 {
            break;
        }
        std::thread::sleep(Duration::from_millis(8));
    }
    println!("BUSY");
    while !release.exists() {
        std::thread::sleep(Duration::from_millis(8));
    }
    let mut line = Vec::new();
    stdin.read_until(b'\n', &mut line).unwrap();
    if let Some(prefix) = line.strip_suffix(b"NEW\n")
        && prefix.iter().all(|byte| *byte == b'A')
    {
        println!("SAFE:{}", line.len() - 1);
    } else {
        println!("UNSAFE");
    }
}

fn backpressure_terminal_spec(release: &Path) -> TermSpawnSpec {
    let mut spec = TermSpawnSpec::new(std::env::current_exe().unwrap());
    spec.args = ["--exact", "backpressure_terminal_fixture", "--nocapture"]
        .map(Into::into)
        .to_vec();
    spec.env.insert(
        "OCTOII_TERM_FIXTURE_RELEASE".into(),
        release.as_os_str().to_owned(),
    );
    spec
}

#[tokio::test]
async fn abandoned_bootstrap_removes_the_holder_socket() {
    let dir = tempfile::Builder::new()
        .prefix("ot-pty-")
        .tempdir_in("/tmp")
        .unwrap();
    let socket = dir.path().join("holder.sock");
    let mut child = bootstrap_child(&socket);
    read_token(&mut child).await;
    drop(child.stdin.take());
    assert!(
        !timeout(WAIT, child.wait())
            .await
            .unwrap()
            .unwrap()
            .success()
    );
    assert!(!socket.exists());
}

#[tokio::test]
async fn takeover_revokes_delayed_enter_and_owner_change_cancels_backpressured_input() {
    let holder = Holder::launch().await;
    let mut unauthenticated = UnixStream::connect(&holder.socket).await.unwrap();
    write_frame(
        &mut unauthenticated,
        &ClientFrame::Request {
            id: 1,
            control_epoch: 0,
            command: Command::EnterDrain,
        },
    )
    .await
    .unwrap();
    assert!(matches!(
        receive(&mut unauthenticated).await,
        HolderFrame::Rejected
    ));

    let mut unauthenticated = UnixStream::connect(&holder.socket).await.unwrap();
    authenticate(
        &mut unauthenticated,
        HolderAuthToken::from_bytes([0; AUTH_TOKEN_LEN]),
    )
    .await;
    assert!(matches!(
        receive(&mut unauthenticated).await,
        HolderFrame::Rejected
    ));

    let release = holder.dir.path().join("release");
    let mut old = holder.attach().await;
    old.send(1, Command::Spawn(backpressure_terminal_spec(&release)))
        .await;
    let Reply::Spawned(term) = old.reply(1).await else {
        panic!("terminal was not spawned")
    };
    old.send(
        2,
        Command::ReplayFrom {
            term: term.id,
            raw_offset: 0,
        },
    )
    .await;
    let Reply::Replay { info, bytes, .. } = old.reply(2).await else {
        panic!("missing replay")
    };
    old.output(b"READY\n", &bytes).await;
    if info.echo_enabled {
        old.wait_no_echo(term.id).await;
    }

    old.send(3, write(term.id, 0, 8, &[(0, b"x"), (1_500, b"\n")]))
        .await;
    old.output(b"FIRST=x\n", &[]).await;
    let (mut daemon, custody, daemon_epoch) = fixture_daemon(&holder).await;
    assert_eq!(daemon_epoch, old.epoch + 1);
    assert_cancelled(old.reply(3).await, 8, CancelReason::ControlChanged);
    let _ = old
        .send_as(4, old.epoch, write(term.id, 0, 9, &[(0, b"STALE\n")]))
        .await;
    assert!(timeout(WAIT, old.frames.recv()).await.unwrap().is_none());
    daemon.kill().await.unwrap();
    let (stream, epoch, terms) = connect(&holder.socket, read_fixture_token(custody)).await;
    let mut current = Peer::new(stream, epoch, terms);
    assert_eq!(current.epoch, daemon_epoch + 1);
    assert_eq!(current.terms[0].identity, term.identity);
    current
        .send_as(5, old.epoch, write(term.id, 0, 10, &[(0, b"STALE\n")]))
        .await
        .unwrap();
    assert_cancelled(current.reply(5).await, 10, CancelReason::ControlChanged);

    current
        .send(
            6,
            Command::ReplayFrom {
                term: term.id,
                raw_offset: 0,
            },
        )
        .await;
    assert!(matches!(current.reply(6).await, Reply::Replay { .. }));
    let bulk = vec![b'A'; MAX_WRITE_BYTES];
    current.send(7, write(term.id, 0, 11, &[(0, &bulk)])).await;
    current.output(b"BUSY\n", &[]).await;
    assert!(
        timeout(Duration::from_millis(120), current.reply(7))
            .await
            .is_err(),
        "the write must be backpressured"
    );
    current
        .send(
            8,
            Command::SetOwner {
                term: term.id,
                owner_epoch: 1,
            },
        )
        .await;
    assert_cancelled(current.reply(7).await, 11, CancelReason::OwnerChanged);
    assert!(matches!(current.reply(8).await, Reply::Ack));

    sleep(Duration::from_millis(1_500)).await;
    std::fs::write(&release, []).unwrap();
    current
        .send(9, write(term.id, 1, 12, &[(0, b"NEW\n")]))
        .await;
    assert!(matches!(
        current.reply(9).await,
        Reply::Write {
            outcome: SendOutcome::Written,
            ..
        }
    ));
    let output = current.output(b"\n", &[]).await;
    let output = std::str::from_utf8(&output).unwrap();
    let count: usize = output
        .lines()
        .find_map(|line| line.strip_prefix("SAFE:"))
        .unwrap_or_else(|| panic!("unsafe line: {output:?}"))
        .parse()
        .unwrap();
    assert!(count > 3 && count < MAX_WRITE_BYTES);
    current.wait_exit(term.id).await;
    holder.drain(current).await;
}

async fn after_output(holder: &Holder, term: TermId, head: u64) -> Peer {
    timeout(WAIT, async {
        loop {
            let peer = holder.attach().await;
            if peer
                .terms
                .iter()
                .any(|info| info.id == term && info.raw_offset >= head)
            {
                return peer;
            }
            sleep(Duration::from_millis(15)).await;
        }
    })
    .await
    .unwrap()
}

#[tokio::test]
async fn offline_output_replays_exactly_inside_the_tail_and_reports_an_overrun() {
    let holder = Holder::launch().await;
    let small = holder.dir.path().join("small");
    let large = holder.dir.path().join("large");
    let mut peer = holder.attach().await;
    peer.send(
        1,
        Command::Spawn(shell(
            r#"
        /bin/stty -opost
        printf 'READY'
        while [ ! -e "$1" ]; do /bin/sleep 0.02; done
        printf 'SMALL'
        while [ ! -e "$2" ]; do /bin/sleep 0.02; done
        /usr/bin/head -c 1100000 /dev/zero | /usr/bin/tr '\000' A
        printf 'TAIL!'
    "#,
            &[&small, &large],
        )),
    )
    .await;
    let Reply::Spawned(term) = peer.reply(1).await else {
        panic!("terminal was not spawned")
    };
    peer.send(
        2,
        Command::ReplayFrom {
            term: term.id,
            raw_offset: 0,
        },
    )
    .await;
    let Reply::Replay { bytes, .. } = peer.reply(2).await else {
        panic!("missing replay")
    };
    assert_eq!(peer.output(b"READY", &bytes).await, b"READY");
    drop(peer);

    std::fs::write(&small, []).unwrap();
    let mut peer = after_output(&holder, term.id, 10).await;
    peer.send(
        3,
        Command::ReplayFrom {
            term: term.id,
            raw_offset: 5,
        },
    )
    .await;
    let Reply::Replay {
        info,
        offset,
        bytes,
        gap,
        ..
    } = peer.reply(3).await
    else {
        panic!("missing replay")
    };
    assert_eq!(info.identity, term.identity);
    assert_eq!(offset, 5);
    assert_eq!(bytes, b"SMALL");
    assert_eq!(gap, None);
    drop(peer);

    std::fs::write(&large, []).unwrap();
    let end = 1_100_015;
    let mut peer = after_output(&holder, term.id, end).await;
    peer.send(
        4,
        Command::ReplayFrom {
            term: term.id,
            raw_offset: 10,
        },
    )
    .await;
    let Reply::Replay {
        offset,
        bytes,
        gap: Some(gap),
        ..
    } = peer.reply(4).await
    else {
        panic!("missing replay gap")
    };
    assert_eq!(gap.missed_from, 10);
    assert_eq!(gap.resumed_at, end - RAW_TAIL_BYTES as u64);
    assert_eq!(offset, gap.resumed_at);
    assert_eq!(bytes.len(), RAW_TAIL_BYTES);
    assert!(bytes.ends_with(b"TAIL!"));
    holder.drain(peer).await;
}

#[tokio::test]
async fn screen_eligibility_stays_closed_through_echo_restore_replay_and_exit() {
    let holder = Holder::launch().await;
    let protection = holder.dir.path().join("protect");
    let restore = holder.dir.path().join("restore");
    let finish = holder.dir.path().join("finish");
    let mut peer = holder.attach().await;
    peer.send(
        1,
        Command::SpawnObserved(shell(
            r#"
            set -e
            printf READY
            while [ ! -e "$1" ]; do /bin/sleep 0.02; done
            /bin/stty -echo
            printf LOCKED
            while [ ! -e "$2" ]; do /bin/sleep 0.02; done
            /bin/stty echo
            printf RESTORED
            while [ ! -e "$3" ]; do /bin/sleep 0.02; done
            "#,
            &[&protection, &restore, &finish],
        )),
    )
    .await;
    let Reply::Spawned(info) = peer.reply(1).await else {
        panic!("missing observed terminal");
    };
    let term = info.id;
    peer.send(
        2,
        Command::ReplayFrom {
            term,
            raw_offset: 0,
        },
    )
    .await;
    let Reply::Replay {
        bytes,
        screen_eligible: true,
        ..
    } = peer.reply(2).await
    else {
        panic!("fresh terminal was ineligible");
    };
    assert_eq!(peer.output(b"READY", &bytes).await, b"READY");
    peer.send(3, Command::CheckScreen { term }).await;
    assert!(matches!(
        peer.reply(3).await,
        Reply::ScreenPosition(Some((5, 0)))
    ));

    std::fs::write(protection, []).unwrap();
    loop {
        if let HolderFrame::Output {
            bytes,
            screen_eligible,
            ..
        } = peer.frame().await
        {
            assert_eq!(bytes, b"LOCKED");
            assert!(!screen_eligible);
            break;
        }
    }
    std::fs::write(restore, []).unwrap();
    assert_eq!(peer.output(b"RESTORED", &[]).await, b"RESTORED");
    drop(peer);

    let mut peer = holder.attach().await;
    peer.send(
        4,
        Command::ReplayFrom {
            term,
            raw_offset: 0,
        },
    )
    .await;
    let Reply::Replay {
        bytes,
        screen_eligible: false,
        ..
    } = peer.reply(4).await
    else {
        panic!("replay lost the sticky screen fence");
    };
    assert_eq!(bytes, b"READYLOCKEDRESTORED");
    peer.send(5, Command::CheckScreen { term }).await;
    assert!(matches!(peer.reply(5).await, Reply::ScreenPosition(None)));

    std::fs::write(finish, []).unwrap();
    loop {
        if let HolderFrame::State {
            info,
            screen_eligible,
        } = peer.frame().await
            && matches!(info.state, TermState::Exited(_))
        {
            assert!(info.echo_enabled);
            assert!(!screen_eligible);
            break;
        }
    }
    holder.drain(peer).await;
}

#[tokio::test]
async fn overflowing_the_observation_queue_preserves_the_first_sixteen() {
    let holder = Holder::launch().await;
    let manager = TermManager::connect(&holder.socket, holder.token.clone())
        .await
        .unwrap();
    let term = manager
        .spawn_with_screen_observations(
            shell(
                r#"
            i=0
            while [ "$i" -lt 17 ]; do
                printf '\033[2J\033[Hscreen-%s\033]7501;done\007' "$i"
                i=$((i+1))
            done
        "#,
                &[],
            ),
            Some,
        )
        .await
        .unwrap();
    let handle = manager.get(term).unwrap();
    timeout(WAIT, async {
        while !matches!(handle.info().state, TermState::Exited(_)) {
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    for i in 0..16 {
        let observation = handle.screen_observation().expect("queued candidate");
        assert_eq!(observation.text, format!("screen-{i}"));
        handle.acknowledge_screen_observation(&observation);
    }
    assert!(handle.screen_observation().is_none());
    assert_eq!(
        handle.observe_screen_now().await.unwrap().as_deref(),
        Some("screen-16")
    );
    drop(handle);
    drop(manager);
    let peer = holder.attach().await;
    holder.drain(peer).await;
}

#[cfg(target_os = "macos")]
#[tokio::test]
async fn viewer_rejoins_at_the_ground_between_synchronized_pty_frames() {
    let holder = Holder::launch().await;
    let marker = holder.dir.path().join("continue");
    let manager = TermManager::connect(&holder.socket, holder.token.clone())
        .await
        .unwrap();
    let id = manager
        .spawn(shell(
            r#"printf '\033[?2026hfirst'
           while [ ! -f "$1" ]; do sleep 0.01; done
           printf '\033[?2026l\033[?2026hsecond'
           sleep 1"#,
            &[&marker],
        ))
        .await
        .unwrap();
    let term = manager.get(id).unwrap();
    timeout(WAIT, async {
        while term.info().raw_offset == 0 {
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    let attach = term.attach(ViewerId(11), ViewerRole::Observer);
    tokio::pin!(attach);
    tokio::select! {
        biased;
        _ = &mut attach => panic!("the first synchronized frame was still in progress"),
        () = std::future::ready(()) => {}
    }

    std::fs::write(&marker, []).unwrap();
    let mut viewer = timeout(WAIT, attach).await.unwrap().unwrap();
    let mut screen = octoii_term::vt::Vt::new(viewer.snapshot.size);
    screen.feed(&viewer.snapshot.ansi);
    assert_eq!(screen.read_screen(0).visible_text.trim(), "first");
    let frame = timeout(WAIT, viewer.next_frame()).await.unwrap().unwrap();
    let AttachFrame::Data {
        stream_offset,
        bytes,
    } = frame
    else {
        panic!("expected contiguous data after the seed")
    };
    assert_eq!(stream_offset, viewer.snapshot.stream_offset);
    assert_eq!(bytes, b"\x1b[?2026hsecond");
    drop(manager);
    let peer = holder.attach().await;
    holder.drain(peer).await;
}

#[tokio::test]
async fn hard_kill_reaps_xnu_pty_with_backpressured_output() {
    let holder = Holder::launch().await;
    let progress = holder.dir.path().join("progress");
    let (mut stream, control_epoch, _) = holder.connect().await;
    let spec = shell(
        r#"
        /bin/stty -opost
        trap '' TERM
        blocks=0
        while :; do
            /usr/bin/head -c 4096 /dev/zero
            blocks=$((blocks + 1))
            printf '%d\n' "$blocks" > "$1"
        done
        "#,
        &[&progress],
    );
    write_frame(
        &mut stream,
        &ClientFrame::Request {
            id: 1,
            control_epoch,
            command: Command::Spawn(spec),
        },
    )
    .await
    .unwrap();
    let HolderFrame::Reply {
        result: Ok(Reply::Spawned(term)),
        ..
    } = receive(&mut stream).await
    else {
        panic!("missing terminal spawn receipt")
    };
    write_frame(
        &mut stream,
        &ClientFrame::Request {
            id: 2,
            control_epoch,
            command: Command::ReplayFrom {
                term: term.id,
                raw_offset: term.raw_offset,
            },
        },
    )
    .await
    .unwrap();
    assert!(matches!(
        receive(&mut stream).await,
        HolderFrame::Reply {
            result: Ok(Reply::Replay { .. }),
            ..
        }
    ));

    // Leave the engine side unread while the continuously writing child fills the PTY.
    // Wait for the child's progress counter to stay unchanged after at least one full block.
    timeout(WAIT, async {
        loop {
            if let Ok(previous) = std::fs::read_to_string(&progress)
                && !previous.is_empty()
            {
                sleep(Duration::from_millis(100)).await;
                if std::fs::read_to_string(&progress).ok() == Some(previous) {
                    break;
                }
            }
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    write_frame(
        &mut stream,
        &ClientFrame::Request {
            id: 3,
            control_epoch,
            command: Command::Kill {
                term: term.id,
                grace_ms: 0,
            },
        },
    )
    .await
    .unwrap();
    sleep(Duration::from_millis(120)).await;

    let receipt = timeout(WAIT, async {
        loop {
            if let HolderFrame::Reply { id: 3, result } = receive(&mut stream).await {
                let Reply::Killed(receipt) = result.unwrap() else {
                    panic!("missing kill receipt")
                };
                return receipt;
            }
        }
    })
    .await
    .unwrap();
    assert_eq!(receipt.exit.signal, Some(libc::SIGKILL));
    assert!(receipt.exit.output_discarded);
    holder
        .drain(Peer::new(stream, control_epoch, Vec::new()))
        .await;
}
