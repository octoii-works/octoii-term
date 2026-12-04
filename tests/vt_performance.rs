//! Run with `cargo test --release --features ghostty-vt --test vt_performance -- --ignored --nocapture --test-threads=1`.
#![cfg(all(unix, feature = "ghostty-vt"))]

use std::fs;
use std::hint::black_box;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::Stdio;
use std::sync::Arc;
use std::time::{Duration, Instant};

use octoii_term::vt::{KeyCode, KeyEvent, Vt, VtBackendKind, VtInput};
use octoii_term::{
    AttachFrame, BOOTSTRAP_ACK, ControlPrincipal, HolderAuthToken, KeyInput, PtySize, SendOutcome,
    TermHandle, TermManager, TermOptions, TermSpawnSpec, TerminalAttachment, ViewerId, ViewerRole,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::process::{Child, Command};
use tokio::sync::Barrier;
use tokio::task::JoinSet;
use tokio::time::{sleep, timeout};

const BACKENDS: [VtBackendKind; 2] = [VtBackendKind::Rust, VtBackendKind::Ghostty];
const SIZE: PtySize = PtySize {
    cols: 100,
    rows: 36,
};
const OUTPUT_BYTES: usize = 100_000_000;
const THROUGHPUT_TRIALS: usize = 3;
const FAST_TERMINAL: usize = 1;
const QUIET_TERMINALS: usize = 19;
const KEY_SAMPLES_PER_TERM: usize = 100;
const OP_TIMEOUT: Duration = Duration::from_secs(15);
const HOLDER: &str = env!("CARGO_BIN_EXE_octoii-term-holder");

#[test]
#[ignore = "explicit comparative benchmark for both VT backends"]
fn hundred_megabyte_throughput() {
    let chunk = printable_chunk();
    for backend in BACKENDS {
        let mut samples = Vec::with_capacity(THROUGHPUT_TRIALS);
        for _ in 0..THROUGHPUT_TRIALS {
            let mut vt = Vt::with_backend(SIZE, backend).unwrap();
            let start = Instant::now();
            let mut remaining = OUTPUT_BYTES;
            while remaining != 0 {
                let len = remaining.min(chunk.len());
                black_box(vt.feed(black_box(&chunk[..len])));
                remaining -= len;
            }
            samples.push(start.elapsed());
            assert_eq!(vt.raw_offset(), OUTPUT_BYTES as u64);
            assert!(vt.is_continuous());
        }
        let median_ms = milliseconds(percentile(&mut samples, 50));
        println!(
            "throughput,{backend:?},bytes={OUTPUT_BYTES},trials={THROUGHPUT_TRIALS},median_ms={median_ms:.2},mb_per_second={:.2}",
            OUTPUT_BYTES as f64 / 1000.0 / median_ms
        );
    }
}

fn printable_chunk() -> Vec<u8> {
    let line = b"\x1b[32m0123456789 abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789\x1b[0m\r\n";
    line.repeat((64 * 1024) / line.len())
}

#[test]
#[ignore = "explicit comparable high-refresh TUI benchmark"]
fn high_refresh_tui_dirty_row_coalescing() {
    const WINDOWS: usize = 600;
    const UPDATES_PER_WINDOW: usize = 16;
    const UNIQUE_ROWS: usize = 4;
    for backend in BACKENDS {
        let mut vt = Vt::with_backend(SIZE, backend).unwrap();
        let _ = vt.render_update().unwrap();
        let mut delivered_frames = 0;
        let mut delivered_rows = 0;
        let start = Instant::now();
        for frame in 0..WINDOWS {
            vt.feed(b"\x1b[?2026h");
            for update in 0..UPDATES_PER_WINDOW {
                let row = update % UNIQUE_ROWS + 1;
                let data = format!("\x1b[{row};1H{frame:04}-{update:02}");
                vt.feed(data.as_bytes());
                assert!(
                    vt.render_update().unwrap().is_none(),
                    "must hold all updates until end of DEC 2026"
                );
            }
            vt.feed(b"\x1b[?2026l");
            if let Some(update) = vt.render_update().unwrap() {
                delivered_frames += 1;
                delivered_rows += update.rows.len();
            }
        }
        let elapsed_ms = milliseconds(start.elapsed());
        let submitted = WINDOWS * UPDATES_PER_WINDOW;
        assert_eq!(delivered_frames, WINDOWS);
        assert!(delivered_rows >= WINDOWS * UNIQUE_ROWS);
        let coalescing = 100.0 * (1.0 - delivered_rows as f64 / submitted as f64);
        println!(
            "dirty_rows,{backend:?},windows={WINDOWS},submitted={submitted},frames={delivered_frames},rows={delivered_rows},coalesced_percent={coalescing:.2},elapsed_ms={elapsed_ms:.2}"
        );
    }
}

async fn start_holder(socket: &Path, backend: VtBackendKind) -> (Child, TermManager) {
    let mut child = Command::new(HOLDER)
        .arg("--socket")
        .arg(socket)
        .args(["--generation", "1"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let mut bytes = [0; octoii_term::protocol::AUTH_TOKEN_LEN];
    let mut output = child.stdout.take().unwrap();
    timeout(OP_TIMEOUT, output.read_exact(&mut bytes))
        .await
        .unwrap()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(&[BOOTSTRAP_ACK])
        .await
        .unwrap();
    let token = HolderAuthToken::from_bytes(bytes);
    let options = TermOptions::default().with_vt_backend(backend);
    let manager = TermManager::recover(socket, token, options, Vec::new())
        .await
        .unwrap();
    (child, manager)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "starts a real holder and twenty local PTYs for each backend"]
async fn key_to_echo_p99_during_an_independent_output_flood() {
    for backend in BACKENDS {
        let directory = tempfile::Builder::new()
            .prefix("otvb-")
            .tempdir_in("/tmp")
            .unwrap();
        fs::set_permissions(directory.path(), fs::Permissions::from_mode(0o700)).unwrap();
        let socket = directory.path().join("holder.sock");
        let (mut holder, manager) = start_holder(&socket, backend).await;
        let release = directory.path().join("start");
        let flood = manager.get(manager.spawn(shell(directory.path(), r#"
            while [ ! -e start ]; do /bin/sleep 0.01; done
            exec /usr/bin/yes '0123456789 abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789'
        "#)).await.unwrap()).unwrap();
        let mut quiet = Vec::with_capacity(QUIET_TERMINALS);
        for _ in 0..QUIET_TERMINALS {
            let id = manager
                .spawn(shell(
                    directory.path(),
                    r#"
                /bin/stty -echo -icanon icrnl min 1 time 0
                printf 'READY\n'
                while IFS= read -r line; do printf 'ACK=%s\n' "$line"; done
            "#,
                ))
                .await
                .unwrap();
            quiet.push(manager.get(id).unwrap());
        }
        let start = Arc::new(Barrier::new(QUIET_TERMINALS + 1));
        let mut workers = JoinSet::new();
        for (index, term) in quiet.iter().cloned().enumerate() {
            wait_until(|| term.read_screen(0).visible_text.contains("READY")).await;
            let viewer = ViewerId(index as u64 + 1);
            let attachment = term.attach(viewer, ViewerRole::Controller).await.unwrap();
            let start = Arc::clone(&start);
            workers.spawn(async move {
                start.wait().await;
                key_samples(&term, viewer, attachment).await
            });
        }
        fs::write(release, []).unwrap();
        wait_until(|| flood.info().raw_offset >= 64 * 1024).await;
        start.wait().await;
        let mut samples = Vec::with_capacity(QUIET_TERMINALS * KEY_SAMPLES_PER_TERM);
        let mut flood_bytes = flood.info().raw_offset;
        let result = async {
            while let Some(batch) = workers.join_next().await {
                samples.extend(batch?);
            }
            flood_bytes = flood.info().raw_offset.saturating_sub(flood_bytes);
            Ok::<(), tokio::task::JoinError>(())
        }
        .await;
        workers.abort_all();
        flood
            .kill(ControlPrincipal::authorized_by_host(), Duration::ZERO)
            .await
            .unwrap();
        for term in quiet {
            term.kill(ControlPrincipal::authorized_by_host(), Duration::ZERO)
                .await
                .unwrap();
        }
        manager.enter_drain().await.unwrap();
        assert!(
            timeout(OP_TIMEOUT, holder.wait())
                .await
                .unwrap()
                .unwrap()
                .success()
        );
        assert!(!socket.exists());
        result.unwrap();
        assert_eq!(samples.len(), QUIET_TERMINALS * KEY_SAMPLES_PER_TERM);
        assert!(
            flood_bytes > 64 * 1024,
            "the busy PTY must produce output during key samples"
        );
        let p99_ms = milliseconds(percentile(&mut samples, 99));
        println!(
            "key_to_echo,{backend:?},busy={FAST_TERMINAL},quiet={QUIET_TERMINALS},samples={},flood_bytes={flood_bytes},p99_ms={p99_ms:.3}",
            samples.len()
        );
    }
}

fn shell(directory: &Path, script: &str) -> TermSpawnSpec {
    let mut spec = TermSpawnSpec::new("/bin/sh");
    spec.args = ["-c".into(), script.into()].into();
    spec.cwd = Some(directory.into());
    spec.size = SIZE;
    spec
}

async fn wait_until(mut condition: impl FnMut() -> bool) {
    timeout(OP_TIMEOUT, async {
        while !condition() {
            sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
}

async fn key_samples(
    term: &TermHandle,
    viewer: ViewerId,
    mut attachment: TerminalAttachment,
) -> Vec<Duration> {
    let mut samples = Vec::with_capacity(KEY_SAMPLES_PER_TERM);
    for index in 0..KEY_SAMPLES_PER_TERM {
        let text = format!("k{index:04}");
        let mut keys: Vec<_> = text
            .chars()
            .map(|ch| KeyInput::Terminal(VtInput::Key(KeyEvent::press(KeyCode::Character(ch)))))
            .collect();
        keys.push(KeyInput::Enter);
        let marker = format!("ACK={text}");
        let start = Instant::now();
        timeout(OP_TIMEOUT, async {
            assert_eq!(
                term.send_keys(
                    viewer,
                    attachment.attachment_gen,
                    attachment.owner_epoch.unwrap(),
                    &keys
                )
                .await
                .unwrap(),
                SendOutcome::Written
            );
            let mut stdout = Vec::new();
            loop {
                match attachment.next_frame().await {
                    Some(AttachFrame::Data { bytes, .. }) => stdout.extend(bytes),
                    other => panic!("terminal lost during key/echo benchmark: {other:?}"),
                }
                if stdout
                    .windows(marker.len())
                    .any(|chunk| chunk == marker.as_bytes())
                {
                    break;
                }
                assert!(stdout.len() < 4096);
            }
        })
        .await
        .unwrap();
        samples.push(start.elapsed());
    }
    samples
}

fn percentile(samples: &mut [Duration], percentile: usize) -> Duration {
    samples.sort_unstable();
    samples[(samples.len() * percentile).div_ceil(100) - 1]
}

fn milliseconds(duration: Duration) -> f64 {
    duration.as_secs_f64() * 1000.0
}
