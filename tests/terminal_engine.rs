#![cfg(any(target_os = "macos", target_os = "linux"))]

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use octoii_term::protocol::AUTH_TOKEN_LEN;
use octoii_term::vt::{
    Color, ProgressState, ProgressUpdate, ShellBoundary, TermEvent, TermNotification,
};
use octoii_term::{
    AttachFrame, BOOTSTRAP_ACK, CancelReason, DeliveryMode, EngineEvent, HolderAuthToken,
    InjectorPrincipal, KeyInput, SendOutcome, TermError, TermHandle, TermManager, TermOptions,
    TermSpawnSpec, TermState, ViewerId, ViewerRole,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::process::{Child, Command};
use tokio::time::{sleep, timeout};

const LIMIT: Duration = Duration::from_secs(8);
const POLL: Duration = Duration::from_millis(10);
const PENDING_PROBE: Duration = Duration::from_millis(40);

struct Fixture {
    holder: Child,
    manager: TermManager,
    directory: tempfile::TempDir,
}

impl Fixture {
    async fn start(options: TermOptions) -> Self {
        let directory = tempfile::Builder::new()
            .prefix("ot-engine-")
            .tempdir_in("/tmp")
            .unwrap();
        fs::set_permissions(directory.path(), fs::Permissions::from_mode(0o700)).unwrap();
        let socket = directory.path().join("holder.sock");
        let mut holder = Command::new(env!("CARGO_BIN_EXE_octoii-term-holder"))
            .args(["--socket"])
            .arg(&socket)
            .args(["--generation", "1"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let manager = timeout(LIMIT, async {
            let mut bytes = [0; AUTH_TOKEN_LEN];
            let mut stdout = holder.stdout.take().unwrap();
            stdout.read_exact(&mut bytes).await.unwrap();
            let token = HolderAuthToken::from_bytes(bytes);
            let mut stdin = holder.stdin.take().unwrap();
            stdin.write_all(&[BOOTSTRAP_ACK]).await.unwrap();
            stdin.shutdown().await.unwrap();
            TermManager::recover(&socket, token, options, Vec::new())
                .await
                .unwrap()
        })
        .await
        .expect("holder bootstrap timed out");
        Self {
            holder,
            manager,
            directory,
        }
    }

    fn path(&self, name: &str) -> PathBuf {
        self.directory.path().join(name)
    }

    async fn shell(&self, script: &str, paths: &[&Path]) -> TermHandle {
        let mut spec = TermSpawnSpec::new("/bin/sh");
        spec.args
            .extend(["-c".into(), script.into(), "fixture".into()]);
        spec.args
            .extend(paths.iter().map(|path| path.as_os_str().to_owned()));
        spec.env.insert("PATH".into(), "/usr/bin:/bin".into());
        let id = timeout(LIMIT, self.manager.spawn(spec))
            .await
            .unwrap()
            .unwrap();
        self.manager.get(id).unwrap()
    }

    async fn finish(mut self) {
        self.manager.enter_drain().await.unwrap();
        let status = timeout(LIMIT, self.holder.wait()).await.unwrap().unwrap();
        assert!(status.success());
    }
}

async fn wait_for(description: &str, mut completed: impl FnMut() -> bool) {
    timeout(LIMIT, async {
        while !completed() {
            sleep(POLL).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("timed out waiting for {description}"));
}

async fn received(term: &TermHandle, raw_offset: u64) {
    wait_for("the holder output boundary", || {
        term.read_screen(0).raw_offset == raw_offset
    })
    .await;
}

fn release(path: &Path) {
    fs::write(path, []).unwrap();
}

#[tokio::test]
async fn attached_viewer_waits_for_ground_and_gets_no_clipboard_or_queries() {
    let fixture = Fixture::start(TermOptions::default()).await;
    let gates = ["csi", "utf8", "osc", "live-prefix", "live-suffix"].map(|name| fixture.path(name));
    let term = fixture
        .shell(
            r#"
            wait_gate() { while [ ! -e "$1" ]; do sleep 0.01; done; }
            stty raw -echo min 0 time 5
            printf 'begin\033[3'
            wait_gate "$1"
            printf '1m\347\225'
            wait_gate "$2"
            printf '\214\033]52;c;private-attach'
            wait_gate "$3"
            printf '\033\\ok'
            wait_gate "$4"
            printf '\033]5'
            wait_gate "$5"
            printf '2;c;private-live\007\033[c'
            answer=$(dd bs=1 count=64 2>/dev/null | od -An -v -tx1)
            printf '\r\nanswer: %s\r\n' "$answer"
            "#,
            &gates.each_ref().map(PathBuf::as_path),
        )
        .await;

    let first = b"begin\x1b[3".len() as u64;
    let second = first + b"1m\xe7\x95".len() as u64;
    let third = second + b"\x8c\x1b]52;c;private-attach".len() as u64;
    received(&term, first).await;
    let attach = term.attach(ViewerId(1), ViewerRole::Observer);
    tokio::pin!(attach);
    assert!(timeout(PENDING_PROBE, &mut attach).await.is_err());
    release(&gates[0]);
    received(&term, second).await;
    assert!(timeout(PENDING_PROBE, &mut attach).await.is_err());
    release(&gates[1]);
    received(&term, third).await;
    assert!(timeout(PENDING_PROBE, &mut attach).await.is_err());
    release(&gates[2]);

    let mut attachment = timeout(LIMIT, &mut attach).await.unwrap().unwrap();
    let snapshot = &attachment.snapshot;
    assert_eq!(snapshot.stream_offset, "begin\x1b[31m界ok".len() as u64);
    assert_eq!(snapshot.cells[5].text, "界");
    assert!(snapshot.cells[6].wide_continuation);
    assert_eq!(snapshot.cells[7].text, "o");
    assert_eq!(snapshot.cells[7].foreground, Color::Idx(1));
    assert!(!String::from_utf8_lossy(&snapshot.ansi).contains("private-attach"));
    assert_eq!(attachment.owner_epoch, None);
    let mut stream_offset = snapshot.stream_offset;

    release(&gates[3]);
    received(&term, third + b"\x1b\\ok\x1b]5".len() as u64).await;
    assert!(
        timeout(PENDING_PROBE, attachment.next_frame())
            .await
            .is_err()
    );
    release(&gates[4]);

    let mut stream = Vec::new();
    timeout(LIMIT, async {
        while !stream.ends_with(b"\r\n") || !stream.windows(7).any(|bytes| bytes == b"answer:") {
            let Some(AttachFrame::Data {
                stream_offset: start,
                bytes,
            }) = attachment.next_frame().await
            else {
                panic!("the Viewer stream lost continuity");
            };
            assert_eq!(start, stream_offset);
            stream_offset += bytes.len() as u64;
            stream.extend_from_slice(&bytes);
        }
    })
    .await
    .unwrap();
    let stream = str::from_utf8(&stream).unwrap();
    assert!(!stream.contains('\x1b'));
    assert!(!stream.contains("private-live"));
    let answer = stream
        .lines()
        .find_map(|line| line.strip_prefix("answer:"))
        .unwrap();
    assert_eq!(
        answer.split_whitespace().collect::<Vec<_>>(),
        ["1b", "5b", "3f", "31", "3b", "32", "63"],
    );
    wait_for(
        "the terminal command exit",
        || matches!(term.info().state, TermState::Exited(exit) if exit.code == Some(0)),
    )
    .await;
    fixture.finish().await;
}

#[tokio::test]
async fn holder_delivers_standard_osc_signals_as_terminal_events() {
    let fixture = Fixture::start(TermOptions::default()).await;
    let gate = fixture.path("signals");
    let term = fixture
        .shell(
            r#"
            printf 'ready\n'
            while [ ! -e "$1" ]; do sleep 0.01; done
            printf '\033]9;quiet notice\007\033]9;4;1;40\033\\'
            printf '\033]777;notify;Build;finished\007'
            printf '\033]133;C\033\\visible\033]133;D;0\007'
            "#,
            &[&gate],
        )
        .await;
    wait_for("the shell to reach the gate", || {
        term.read_screen(0).visible_text.contains("ready")
    })
    .await;
    let mut events = term.subscribe_events();
    release(&gate);

    let progress = ProgressUpdate {
        state: ProgressState::Normal,
        progress: Some(40),
    };
    let expected = [
        TermEvent::Notification(TermNotification {
            title: None,
            body: "quiet notice".into(),
        }),
        TermEvent::Progress(progress),
        TermEvent::Notification(TermNotification {
            title: Some("Build".into()),
            body: "finished".into(),
        }),
        TermEvent::ShellBoundary(ShellBoundary::CommandExecuted),
        TermEvent::ShellBoundary(ShellBoundary::CommandFinished { exit_code: Some(0) }),
    ];
    timeout(LIMIT, async {
        for expected in expected {
            loop {
                if let EngineEvent::Terminal(event) = events.recv().await.unwrap() {
                    assert_eq!(event, expected);
                    break;
                }
            }
        }
    })
    .await
    .expect("standard OSC events arrived");
    assert_eq!(term.meta().progress, Some(progress));
    assert_eq!(term.read_screen(0).visible_text, "ready\nvisible");
    fixture.finish().await;
}

#[tokio::test]
async fn reconnect_and_secret_input_preserve_the_human_draft() {
    let fixture = Fixture::start(TermOptions {
        draft_idle_window: Duration::from_secs(10),
        draft_wait_timeout: Duration::from_secs(1),
        ..TermOptions::default()
    })
    .await;
    let secret = fixture.path("secret");
    let unsecret = fixture.path("unsecret");
    let untrusted = fixture.path("must-stay-absent");
    let hint = fixture.path("emit-hint");
    let term = fixture
        .shell(
            r#"
            wait_gate() { while [ ! -e "$1" ]; do sleep 0.01; done; }
            stty icanon echo
            printf 'ready\n'
            wait_gate "$4"
            printf '\033]7577;touch %s;/tmp\007' "$3"
            wait_gate "$1"
            stty -echo
            printf 'secret input\n'
            wait_gate "$2"
            stty echo
            IFS= read -r line
            printf 'received: %s\n' "$line"
            "#,
            &[&secret, &unsecret, &untrusted, &hint],
        )
        .await;
    wait_for("the human prompt", || {
        term.read_screen(0).visible_text.contains("ready")
    })
    .await;
    let mut events = term.subscribe_events();
    release(&hint);
    let resume = timeout(LIMIT, async {
        loop {
            if let EngineEvent::Terminal(TermEvent::ResumeHintChanged(resume)) =
                events.recv().await.unwrap()
            {
                break resume;
            }
        }
    })
    .await
    .unwrap();
    assert_eq!(
        resume.command_line,
        format!("touch {}", untrusted.display())
    );
    assert_eq!(resume.cwd.as_deref(), Some("/tmp"));
    assert!(!untrusted.exists());

    let viewer = ViewerId(1);
    let mut first = term.attach(viewer, ViewerRole::Controller).await.unwrap();
    let second = term.attach(viewer, ViewerRole::Controller).await.unwrap();
    assert_eq!(first.attachment_gen + 1, second.attachment_gen);
    assert!(timeout(LIMIT, first.next_frame()).await.unwrap().is_none());
    assert!(matches!(
        term.detach(viewer, first.attachment_gen).await,
        Err(TermError::StaleAttachment)
    ));
    let generation = second.attachment_gen;
    let owner = second.owner_epoch.unwrap();
    assert_eq!(first.owner_epoch.unwrap() + 1, owner);
    assert_eq!(
        term.send_keys(
            viewer,
            generation,
            owner,
            &[KeyInput::Bytes(b"human-".to_vec())]
        )
        .await
        .unwrap(),
        SendOutcome::Written,
    );

    let inject = InjectorPrincipal::authorized_by_host();
    let (timeout_result, ()) = tokio::join!(
        term.send_injected(inject, "unwanted", DeliveryMode::Paste),
        async {
            for chunk in [b"wri".as_slice(), b"tten"] {
                sleep(Duration::from_millis(90)).await;
                assert_eq!(
                    term.send_keys(
                        viewer,
                        generation,
                        owner,
                        &[KeyInput::Bytes(chunk.to_vec())]
                    )
                    .await
                    .unwrap(),
                    SendOutcome::Written,
                );
            }
        }
    );
    assert_eq!(timeout_result.unwrap(), SendOutcome::PendingTimeout);

    let waiting = term.send_injected(inject, "secret-interference", DeliveryMode::Paste);
    tokio::pin!(waiting);
    assert!(timeout(PENDING_PROBE, &mut waiting).await.is_err());
    release(&secret);
    assert_eq!(
        timeout(LIMIT, &mut waiting).await.unwrap().unwrap(),
        SendOutcome::Cancelled(CancelReason::SecretInput),
    );
    assert!(!term.info().echo_enabled);
    assert_eq!(
        term.send_injected(inject, "secret-interference", DeliveryMode::Paste)
            .await
            .unwrap(),
        SendOutcome::Cancelled(CancelReason::SecretInput),
    );
    release(&unsecret);
    wait_for("echo restoration", || term.info().echo_enabled).await;
    assert_eq!(
        term.send_keys(viewer, generation, owner, &[KeyInput::Enter])
            .await
            .unwrap(),
        SendOutcome::Written,
    );
    wait_for("the shell's exact input", || {
        term.read_screen(0)
            .visible_text
            .lines()
            .any(|line| line == "received: human-written")
    })
    .await;
    let visible = term.read_screen(0).visible_text;
    assert!(!visible.contains("unwanted"));
    assert!(!visible.contains("secret-interference"));
    assert!(!untrusted.exists());
    wait_for("the terminal command exit", || {
        matches!(term.info().state, TermState::Exited(_))
    })
    .await;
    term.detach(viewer, generation).await.unwrap();
    fixture.finish().await;
}
