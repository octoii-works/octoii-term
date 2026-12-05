#![cfg(windows)]

use std::collections::BTreeMap;
use std::io::{self, BufRead, Write};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use octoii_term::{
    CancelReason, ControlPrincipal, DeliveryMode, DescendantStatus, HolderAuthToken,
    HolderCredentialStore, HolderLauncher, InjectorPrincipal, KeyInput, PtySize, SendOutcome,
    TermError, TermManager, TermOptions, TermSpawnSpec, ViewerId, ViewerRole, vt::VtBackendKind,
};
use tokio::time::{sleep, timeout};

const HOLDER: &str = env!("CARGO_BIN_EXE_octoii-term-holder");
const FIXTURE: &str = "OCTOII_WINDOWS_HOLDER_TEST_FIXTURE";
const WAIT: Duration = Duration::from_secs(15);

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

#[tokio::test]
async fn private_named_pipe_auth_reconnect_and_conpty_control() {
    if std::env::var_os(FIXTURE).is_some() {
        let line = io::stdin().lock().lines().next().unwrap().unwrap();
        println!("windows holder read: {line}");
        io::stdout().flush().unwrap();
        sleep(WAIT * 3).await;
        return;
    }
    timeout(WAIT, async {
        let temp = tempfile::tempdir().unwrap();
        let launcher = HolderLauncher::new(
            temp.path().join("holder"),
            HOLDER,
            Arc::new(Credentials::default()),
        )
        .with_idle_grace(Duration::from_secs(3));
        let options = TermOptions::default().with_vt_backend(VtBackendKind::Rust);
        let owner = launcher
            .connect_or_spawn_holder(options, Vec::new())
            .await
            .unwrap();
        let generation = owner.holder_generation();
        let forged = HolderAuthToken::from_bytes([0; 32]);
        assert!(matches!(
            TermManager::connect(launcher.socket(generation), forged).await,
            Err(TermError::Unauthorized)
        ));

        let mut spec = TermSpawnSpec::new(std::env::current_exe().unwrap());
        spec.args = [
            "--exact",
            "private_named_pipe_auth_reconnect_and_conpty_control",
            "--nocapture",
        ]
        .map(Into::into)
        .into();
        spec.env.insert(FIXTURE.into(), "1".into());
        if let Some(root) = std::env::var_os("SystemRoot") {
            spec.env.insert("SystemRoot".into(), root);
        }
        let terminal = owner
            .spawn_with_screen_observations(spec, Some)
            .await
            .unwrap();
        let identity = owner.get(terminal).unwrap().info().identity;
        assert_ne!(identity.start_time, 0);
        drop(owner);
        let owner = launcher
            .connect_or_spawn_holder(options, Vec::new())
            .await
            .unwrap();
        assert_eq!(owner.holder_generation(), generation);
        let terminal = owner.get(terminal).unwrap();
        assert_eq!(terminal.info().identity, identity);
        assert!(!terminal.info().echo_enabled);
        assert!(terminal.screen_observation().is_none());
        assert_eq!(
            terminal
                .send_injected(
                    InjectorPrincipal::authorized_by_host(),
                    "secret",
                    DeliveryMode::Paste
                )
                .await
                .unwrap(),
            SendOutcome::Cancelled(CancelReason::SecretInput),
        );
        let viewer = ViewerId(1);
        let attached = terminal
            .attach(viewer, ViewerRole::Controller)
            .await
            .unwrap();
        let owner_epoch = attached.owner_epoch.unwrap();
        terminal
            .resize(
                viewer,
                attached.attachment_gen,
                owner_epoch,
                PtySize { cols: 90, rows: 26 },
            )
            .await
            .unwrap();
        assert_eq!(terminal.info().size.cols, 90);
        assert_eq!(
            terminal
                .send_keys(
                    viewer,
                    attached.attachment_gen,
                    owner_epoch,
                    &[KeyInput::Bytes(b"hello".to_vec()), KeyInput::Enter]
                )
                .await
                .unwrap(),
            SendOutcome::Written,
        );
        while !terminal
            .read_screen(10)
            .visible_text
            .contains("windows holder read: hello")
        {
            sleep(Duration::from_millis(10)).await;
        }
        let stopped = terminal
            .kill(ControlPrincipal::authorized_by_host(), Duration::ZERO)
            .await
            .unwrap();
        assert_eq!(stopped.descendants, DescendantStatus::JobEmpty);
        assert!(!stopped.exit.output_discarded);
        owner.enter_drain().await.unwrap();
    })
    .await
    .expect("Windows holder lifecycle stalled");
}
