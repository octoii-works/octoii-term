use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use std::{fs, io};

use tokio::io::{AsyncReadExt, AsyncWriteExt};

use crate::client::{Authenticated, drain_by_token};
use crate::holder::clean_stale_socket;
use crate::holder_main::DEFAULT_IDLE_GRACE;
use crate::protocol::AUTH_TOKEN_LEN;
use crate::{HolderAuthToken, TermCheckpoint, TermError, TermManager, TermOptions};

#[cfg_attr(unix, path = "launcher/unix.rs")]
#[cfg_attr(windows, path = "launcher/windows.rs")]
mod platform;

use platform::{acquire_lock, clear_drain, write_generation};

const BOOTSTRAP_TIMEOUT: Duration = Duration::from_secs(5);
pub const BOOTSTRAP_ACK: u8 = 0xa5;

/// Secure credential custody is the responsibility of the embedding host.
/// `store` must persist successfully before it returns.
pub trait HolderCredentialStore: Send + Sync {
    fn load(&self, generation: u64) -> io::Result<HolderAuthToken>;
    fn store(&self, generation: u64, token: &HolderAuthToken) -> io::Result<()>;
}

#[derive(Debug, thiserror::Error)]
pub enum LaunchError {
    #[error(transparent)]
    Io(#[from] io::Error),
    #[error(transparent)]
    Terminal(#[from] TermError),
    #[error("holder did not finish credential bootstrap")]
    BootstrapTimeout,
    #[error("holder credential store failed: {0}")]
    Credential(io::Error),
    #[error("the elected holder generation is {generation}")]
    AlreadyUpgraded { generation: u64 },
    #[error("holder {current} is published, but holder {old} still needs EnterDrain: {source}")]
    DrainPending {
        current: u64,
        old: u64,
        source: TermError,
    },
    #[error("invalid holder generation record")]
    InvalidGeneration,
    #[error("holder idle grace cannot be represented in milliseconds")]
    InvalidIdleGrace,
}

#[derive(Clone)]
pub struct HolderLauncher {
    directory: PathBuf,
    executable: PathBuf,
    arguments: Vec<OsString>,
    idle_grace: Duration,
    credentials: Arc<dyn HolderCredentialStore>,
}

impl HolderLauncher {
    /// Use a directory private to the current user. It stores coordination metadata only.
    pub fn new(
        directory: impl Into<PathBuf>,
        executable: impl Into<PathBuf>,
        credentials: Arc<dyn HolderCredentialStore>,
    ) -> Self {
        Self {
            directory: directory.into(),
            executable: executable.into(),
            arguments: Vec::new(),
            idle_grace: DEFAULT_IDLE_GRACE,
            credentials,
        }
    }

    /// Add an entry point such as the host binary's hidden `__term-holder` subcommand.
    pub fn with_entry_argument(mut self, argument: impl Into<OsString>) -> Self {
        self.arguments.push(argument.into());
        self
    }

    pub fn with_idle_grace(mut self, idle_grace: Duration) -> Self {
        self.idle_grace = idle_grace;
        self
    }

    /// Return the endpoint locator for this generation. On Windows, the
    /// transport maps the locator to a named pipe in the kernel namespace.
    pub fn socket(&self, generation: u64) -> PathBuf {
        self.directory.join(format!("holder.{generation}.sock"))
    }

    pub async fn connect_or_spawn_holder(
        &self,
        options: TermOptions,
        checkpoints: Vec<TermCheckpoint>,
    ) -> Result<TermManager, LaunchError> {
        let _lock = self.elect().await?;
        let authenticated = match self.current_generation()? {
            Some(generation) => self.reclaim_or_replace(generation).await?,
            None => self.publish_new(0).await?,
        };
        Ok(TermManager::from_connection(authenticated, options, checkpoints).await?)
    }

    async fn reclaim_or_replace(&self, generation: u64) -> Result<Authenticated, LaunchError> {
        self.reconcile_drain(generation).await?;
        match self.connect(generation).await {
            Ok(holder) => Ok(holder),
            Err(LaunchError::Terminal(TermError::IncompatibleHolder { .. })) => {
                let holder = self.prepare_generation(generation).await?;
                write_generation(&self.directory, "draining", generation)?;
                write_generation(&self.directory, "current", holder.generation)?;
                self.reconcile_drain(holder.generation).await?;
                Ok(holder)
            }
            Err(error) if unavailable(&error) => {
                if clean_stale_socket(&self.socket(generation)).await? {
                    self.publish_new(generation).await
                } else {
                    Err(error)
                }
            }
            Err(error) => Err(error),
        }
    }

    async fn publish_new(&self, previous: u64) -> Result<Authenticated, LaunchError> {
        let holder = self.prepare_generation(previous).await?;
        write_generation(&self.directory, "current", holder.generation)?;
        Ok(holder)
    }

    pub async fn connect_generation(
        &self,
        generation: u64,
        options: TermOptions,
        checkpoints: Vec<TermCheckpoint>,
    ) -> Result<TermManager, LaunchError> {
        Ok(
            TermManager::from_connection(self.connect(generation).await?, options, checkpoints)
                .await?,
        )
    }

    /// Only the elected caller starts a new generation. The supplied old manager keeps routing
    /// existing terminals and enters drain once the new generation is ready for new callers.
    pub async fn upgrade(
        &self,
        old: &TermManager,
        options: TermOptions,
    ) -> Result<TermManager, LaunchError> {
        let _lock = self.elect().await?;
        self.require_current(old.holder_generation()).await?;
        self.publish_upgrade(old, options).await
    }

    /// Elect before claiming the previous holder. Competing engines can call this from separate
    /// processes; only the winner takes control or starts a new holder. The returned managers
    /// route existing terminals and new spawns respectively.
    pub async fn upgrade_recovering(
        &self,
        expected: u64,
        options: TermOptions,
        checkpoints: Vec<TermCheckpoint>,
    ) -> Result<(TermManager, TermManager), LaunchError> {
        let _lock = self.elect().await?;
        self.require_current(expected).await?;
        let old = self
            .connect_generation(expected, options, checkpoints)
            .await?;
        let new = self.publish_upgrade(&old, options).await?;
        Ok((old, new))
    }

    async fn require_current(&self, expected: u64) -> Result<(), LaunchError> {
        let current = self
            .current_generation()?
            .ok_or(LaunchError::InvalidGeneration)?;
        if current != expected {
            return Err(LaunchError::AlreadyUpgraded {
                generation: current,
            });
        }
        self.reconcile_drain(current).await
    }

    async fn publish_upgrade(
        &self,
        old: &TermManager,
        options: TermOptions,
    ) -> Result<TermManager, LaunchError> {
        let old_generation = old.holder_generation();
        let holder = self.prepare_generation(old_generation).await?;
        let generation = holder.generation;
        let new = TermManager::from_connection(holder, options, Vec::new()).await?;
        write_generation(&self.directory, "draining", old_generation)?;
        write_generation(&self.directory, "current", generation)?;
        old.enter_drain()
            .await
            .map_err(|source| LaunchError::DrainPending {
                current: generation,
                old: old_generation,
                source,
            })?;
        self.clear_drain()?;
        Ok(new)
    }

    async fn reconcile_drain(&self, current: u64) -> Result<(), LaunchError> {
        let Some(old) =
            read_generation(&self.directory.join("draining"))?.filter(|old| *old < current)
        else {
            return Ok(());
        };
        let socket = self.socket(old);
        if !clean_stale_socket(&socket).await? {
            let token = self.load_token(old).await?;
            match drain_by_token(&socket, token, old).await {
                Ok(()) => (),
                Err(source) => {
                    // An empty old generation can exit while its drain request is in flight.
                    if !clean_stale_socket(&socket).await? {
                        return Err(LaunchError::DrainPending {
                            current,
                            old,
                            source,
                        });
                    }
                }
            }
        }
        self.clear_drain()
    }

    fn clear_drain(&self) -> Result<(), LaunchError> {
        clear_drain(&self.directory)?;
        Ok(())
    }

    pub fn current_generation(&self) -> Result<Option<u64>, LaunchError> {
        read_generation(&self.directory.join("current"))
    }

    async fn prepare_generation(&self, current: u64) -> Result<Authenticated, LaunchError> {
        let allocated = read_generation(&self.directory.join("allocated"))?.unwrap_or(current);
        if allocated > current {
            match self.connect(allocated).await {
                Ok(holder) => return Ok(holder),
                Err(error) if unavailable(&error) => {
                    if !clean_stale_socket(&self.socket(allocated)).await? {
                        return Err(error);
                    }
                }
                Err(error) => return Err(error),
            }
        }
        let next = allocated
            .max(current)
            .checked_add(1)
            .ok_or(LaunchError::InvalidGeneration)?;
        write_generation(&self.directory, "allocated", next)?;
        self.launch(next).await
    }

    async fn load_token(&self, generation: u64) -> Result<HolderAuthToken, LaunchError> {
        let credentials = Arc::clone(&self.credentials);
        tokio::task::spawn_blocking(move || credentials.load(generation))
            .await
            .map_err(io::Error::other)?
            .map_err(LaunchError::Credential)
    }

    async fn connect(&self, generation: u64) -> Result<Authenticated, LaunchError> {
        let token = self.load_token(generation).await?;
        let holder = Authenticated::open(&self.socket(generation), token).await?;
        if holder.generation != generation {
            return Err(LaunchError::InvalidGeneration);
        }
        Ok(holder)
    }

    async fn launch(&self, generation: u64) -> Result<Authenticated, LaunchError> {
        let socket = self.socket(generation);
        let idle_grace_ms = u64::try_from(self.idle_grace.as_millis())
            .map_err(|_| LaunchError::InvalidIdleGrace)?;
        let mut arguments = self.arguments.clone();
        arguments.extend([
            "--socket".into(),
            socket.as_os_str().to_owned(),
            "--generation".into(),
            generation.to_string().into(),
            "--idle-grace-ms".into(),
            idle_grace_ms.to_string().into(),
        ]);
        let (mut child, mut input, mut output) = platform::launch(&self.executable, arguments)?;
        let bootstrap = async {
            let mut bytes = [0; AUTH_TOKEN_LEN];
            output.read_exact(&mut bytes).await?;
            let token = HolderAuthToken::from_bytes(bytes);
            let credentials = Arc::clone(&self.credentials);
            let persisted_token = token.clone();
            tokio::task::spawn_blocking(move || credentials.store(generation, &persisted_token))
                .await
                .map_err(io::Error::other)?
                .map_err(LaunchError::Credential)?;
            input.write_all(&[BOOTSTRAP_ACK]).await?;
            input.shutdown().await?;
            let holder = Authenticated::open(&socket, token).await?;
            if holder.generation != generation {
                return Err(LaunchError::InvalidGeneration);
            }
            Ok(holder)
        };
        let result = tokio::time::timeout(BOOTSTRAP_TIMEOUT, bootstrap).await;
        let holder = match result {
            Ok(Ok(holder)) => holder,
            Ok(Err(error)) => {
                drop(input);
                let _ = child.kill().await;
                return Err(error);
            }
            Err(_) => {
                let _ = child.kill().await;
                return Err(LaunchError::BootstrapTimeout);
            }
        };
        platform::release_child(child);
        Ok(holder)
    }

    async fn elect(&self) -> Result<platform::Lock, LaunchError> {
        let directory = self.directory.clone();
        Ok(
            tokio::task::spawn_blocking(move || acquire_lock(&directory))
                .await
                .map_err(io::Error::other)??,
        )
    }
}

fn unavailable(error: &LaunchError) -> bool {
    matches!(error, LaunchError::Terminal(TermError::Io(error))
        if matches!(error.kind(), io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused))
        || matches!(error, LaunchError::Credential(error) if error.kind() == io::ErrorKind::NotFound)
}

fn read_generation(path: &Path) -> Result<Option<u64>, LaunchError> {
    match fs::read_to_string(path) {
        Ok(data) => data
            .trim()
            .parse()
            .ok()
            .filter(|n| *n != 0)
            .map(Some)
            .ok_or(LaunchError::InvalidGeneration),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error.into()),
    }
}
