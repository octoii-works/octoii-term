use std::collections::{BTreeMap, HashMap, VecDeque};
use std::io;
use std::path::Path;
use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use tokio::sync::{Mutex as AsyncMutex, broadcast, mpsc, watch};
use tokio::time::Instant;

use crate::client::{Authenticated, Response, Rpc};
use crate::protocol::{
    CancelReason, Command, HolderAuthToken, HolderStats, MAX_WRITE_BYTES, ProcessSignal, PtySize,
    Reject, ReplayGap, Reply, SendOutcome, TermId, TermInfo, TermSpawnSpec, TermState,
    TerminationReceipt, WriteKind, WriteSegment,
};
use crate::vt::{
    IncompleteReason, KeyAction, KeyCode, KeyEvent, ProgramState, ScreenSnapshot, ScrollbackPage,
    TermEvent, TermMeta, Vt, VtBackendError, VtBackendKind, VtCheckpoint, VtInput, VtSnapshot,
};

#[derive(Debug, thiserror::Error)]
pub enum TermError {
    #[error(transparent)]
    Io(#[from] io::Error),
    #[error("holder authentication was rejected")]
    Unauthorized,
    #[error("holder authentication timed out")]
    HandshakeTimeout,
    #[error("holder protocol version {holder_protocol_version} is incompatible")]
    IncompatibleHolder { holder_protocol_version: u16 },
    #[error("holder connection closed before an effect could be confirmed")]
    Disconnected,
    #[error("holder request queue is full")]
    Busy,
    #[error("terminal generation counter is exhausted")]
    Exhausted,
    #[error("holder protocol error: {0}")]
    Protocol(&'static str),
    #[error(transparent)]
    Rejected(#[from] Reject),
    #[error("terminal attachment is stale")]
    StaleAttachment,
    #[error("viewer does not have controller authorization")]
    Observer,
    #[error("viewer is no longer the input owner")]
    StaleOwner,
    #[error("terminal output can no longer restore the authoritative screen")]
    ScreenGap,
    #[error("terminal ended while waiting for a safe attachment point")]
    Ended,
    #[error("terminal dimensions are outside the supported range")]
    InvalidSize,
    #[error("terminal input is larger than the holder request limit")]
    InputTooLarge,
    #[error("terminal timing option is outside the supported range")]
    InvalidDuration,
    #[error(transparent)]
    VtBackend(#[from] VtBackendError),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd, Hash)]
pub struct ViewerId(pub u64);

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ViewerRole {
    Observer,
    Controller,
}

/// A trusted embedding host issues this after authorizing a programmatic injection.
#[derive(Clone, Copy, Debug)]
pub struct InjectorPrincipal(());

impl InjectorPrincipal {
    pub fn authorized_by_host() -> Self {
        Self(())
    }
}

/// A trusted embedding host issues this after authorizing lifecycle control.
#[derive(Clone, Copy, Debug)]
pub struct ControlPrincipal(());

impl ControlPrincipal {
    pub fn authorized_by_host() -> Self {
        Self(())
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum KeyInput {
    Bytes(Vec<u8>),
    Enter,
    Escape,
    Backspace,
    Terminal(VtInput),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DeliveryMode {
    Paste,
    PasteAndEnter { paste_gap: Duration },
}

#[derive(Clone, Copy, Debug)]
pub struct TermOptions {
    pub draft_wait_timeout: Duration,
    pub draft_idle_window: Duration,
    pub vt_backend: VtBackendKind,
}

impl TermOptions {
    pub fn with_vt_backend(mut self, backend: VtBackendKind) -> Self {
        self.vt_backend = backend;
        self
    }
}

impl Default for TermOptions {
    fn default() -> Self {
        Self {
            draft_wait_timeout: Duration::from_secs(60),
            draft_idle_window: Duration::from_secs(2),
            vt_backend: VtBackendKind::default(),
        }
    }
}

/// An exact, host-persistable parser checkpoint, tied to a holder incarnation and PTY.
#[derive(Serialize, Deserialize)]
pub struct TermCheckpoint {
    generation: u64,
    info: TermInfo,
    parser: VtCheckpoint,
}

#[derive(Clone, Debug)]
pub enum EngineEvent {
    Terminal(TermEvent),
    Lifecycle(TermState),
    ReplayGap(ReplayGap),
    ScreenGap,
    QueryResponseFailed,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ScreenBoundary {
    Status(ProgramState),
    Exit,
}

#[derive(Clone, PartialEq, Eq)]
pub struct ScreenObservation {
    pub boundary: ScreenBoundary,
    pub text: String,
}

type ScreenFilter = Arc<dyn Fn(String) -> Option<String> + Send + Sync>;
const MAX_PENDING_SCREENS: usize = 16;
const MAX_OBSERVED_SCREEN_BYTES: usize = 16 * 1024;

struct ScreenObservations {
    filter: ScreenFilter,
    pending: VecDeque<ScreenObservation>,
}

impl ScreenObservations {
    fn has_room(&self) -> bool {
        self.pending.len() < MAX_PENDING_SCREENS
    }

    fn record(&mut self, boundary: ScreenBoundary, text: String) -> bool {
        if self.has_room()
            && let Some(text) = (self.filter)(text)
            && text.len() <= MAX_OBSERVED_SCREEN_BYTES
            && self.pending.back().is_none_or(|last| last.text != text)
        {
            self.pending.push_back(ScreenObservation { boundary, text });
        }
        self.has_room()
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum AttachFrame {
    Data { stream_offset: u64, bytes: Vec<u8> },
    ResyncRequired,
}

pub struct TerminalAttachment {
    pub snapshot: VtSnapshot,
    pub attachment_gen: u64,
    pub owner_epoch: Option<u64>,
    initial_tail: Option<AttachFrame>,
    frames: broadcast::Receiver<AttachFrame>,
    authorization: watch::Receiver<()>,
    resync: bool,
}

impl TerminalAttachment {
    pub async fn next_frame(&mut self) -> Option<AttachFrame> {
        if self.resync {
            return None;
        }
        if let Some(tail) = self.initial_tail.take() {
            self.authorization.has_changed().ok()?;
            return Some(tail);
        }
        let frame = tokio::select! {
            biased;
            _ = self.authorization.changed() => return None,
            frame = self.frames.recv() => frame,
        };
        self.authorization.has_changed().ok()?;
        match frame {
            Ok(AttachFrame::ResyncRequired) | Err(broadcast::error::RecvError::Lagged(_)) => {
                self.resync = true;
                Some(AttachFrame::ResyncRequired)
            }
            Ok(frame) => Some(frame),
            Err(broadcast::error::RecvError::Closed) => None,
        }
    }
}

#[derive(Clone)]
pub struct TermManager {
    engine: Arc<Engine>,
}

impl TermManager {
    pub async fn connect(
        socket: impl AsRef<Path>,
        token: HolderAuthToken,
    ) -> Result<Self, TermError> {
        Self::recover(socket, token, TermOptions::default(), Vec::new()).await
    }

    pub async fn recover(
        socket: impl AsRef<Path>,
        token: HolderAuthToken,
        options: TermOptions,
        checkpoints: Vec<TermCheckpoint>,
    ) -> Result<Self, TermError> {
        Self::from_connection(
            Authenticated::open(socket.as_ref(), token).await?,
            options,
            checkpoints,
        )
        .await
    }

    pub(crate) async fn from_connection(
        authenticated: Authenticated,
        options: TermOptions,
        checkpoints: Vec<TermCheckpoint>,
    ) -> Result<Self, TermError> {
        let engine = Arc::new(Engine {
            generation: authenticated.generation,
            control_epoch: authenticated.epoch,
            options,
            rpc: OnceLock::new(),
            terms: Mutex::new(BTreeMap::new()),
        });
        let mut checkpoints: HashMap<_, _> =
            checkpoints.into_iter().map(|cp| (cp.info.id, cp)).collect();
        let mut replay = Vec::with_capacity(authenticated.terms.len());
        for info in &authenticated.terms {
            let term = engine.register(info.clone(), checkpoints.remove(&info.id))?;
            let raw_offset = term.live.lock().expect("terminal state").vt.raw_offset();
            replay.push(Command::ReplayFrom {
                term: info.id,
                raw_offset,
            });
        }
        authenticated.start(&engine);
        for request in replay {
            engine.rpc().request(request).await?;
        }
        Ok(Self { engine })
    }

    pub fn holder_generation(&self) -> u64 {
        self.engine.generation
    }

    pub fn control_epoch(&self) -> u64 {
        self.engine.control_epoch
    }

    pub async fn spawn(&self, spec: TermSpawnSpec) -> Result<TermId, TermError> {
        self.spawn_inner(spec, None).await
    }

    /// Observes complete visible text at OSC boundaries and exit for a fresh PTY.
    /// Host policy filters text before it can enter the bounded observation queue.
    /// The guard expires on input, loss of continuity, or loss of this connection.
    pub async fn spawn_with_screen_observations(
        &self,
        spec: TermSpawnSpec,
        filter: impl Fn(String) -> Option<String> + Send + Sync + 'static,
    ) -> Result<TermId, TermError> {
        self.spawn_inner(spec, Some(Arc::new(filter))).await
    }

    async fn spawn_inner(
        &self,
        spec: TermSpawnSpec,
        filter: Option<ScreenFilter>,
    ) -> Result<TermId, TermError> {
        if !spec.size.is_valid() {
            return Err(TermError::InvalidSize);
        }
        let command = if filter.is_some() {
            Command::SpawnObserved(spec)
        } else {
            Command::Spawn(spec)
        };
        let Reply::Spawned(info) = self.engine.rpc().request(command).await? else {
            return Err(TermError::Protocol("expected spawn receipt"));
        };
        if let Some(filter) = filter {
            let term = self
                .engine
                .get(info.id)
                .ok_or(TermError::Protocol("missing spawned terminal"))?;
            let mut live = term.live.lock().expect("terminal state");
            if live.info.echo_enabled
                && live.secret_epoch == 0
                && live.info.state == TermState::Running
            {
                live.screens = Some(ScreenObservations {
                    filter,
                    pending: VecDeque::new(),
                });
            }
        }
        self.engine
            .rpc()
            .request(Command::ReplayFrom {
                term: info.id,
                raw_offset: 0,
            })
            .await?;
        Ok(info.id)
    }

    pub fn list(&self) -> Vec<TermInfo> {
        self.engine
            .terms
            .lock()
            .expect("terminal table")
            .values()
            .map(|term| term.live.lock().expect("terminal state").info.clone())
            .collect()
    }

    pub fn get(&self, id: TermId) -> Option<TermHandle> {
        Some(TermHandle {
            engine: Arc::clone(&self.engine),
            term: self.engine.get(id)?,
        })
    }

    pub async fn holder_stats(&self) -> Result<HolderStats, TermError> {
        match self.engine.rpc().request(Command::Health).await? {
            Reply::Stats(stats) => Ok(stats),
            _ => Err(TermError::Protocol("expected holder health statistics")),
        }
    }

    pub async fn enter_drain(&self) -> Result<(), TermError> {
        self.engine.ack(Command::EnterDrain).await
    }
}

pub(crate) struct Engine {
    generation: u64,
    control_epoch: u64,
    options: TermOptions,
    rpc: OnceLock<Rpc>,
    terms: Mutex<BTreeMap<TermId, Arc<Terminal>>>,
}

impl Engine {
    pub(crate) fn install_rpc(&self, rpc: Rpc) {
        assert!(self.rpc.set(rpc).is_ok());
    }

    fn rpc(&self) -> &Rpc {
        self.rpc.get().expect("authenticated transport initialized")
    }

    fn get(&self, id: TermId) -> Option<Arc<Terminal>> {
        self.terms.lock().expect("terminal table").get(&id).cloned()
    }

    fn register(
        self: &Arc<Self>,
        info: TermInfo,
        checkpoint: Option<TermCheckpoint>,
    ) -> Result<Arc<Terminal>, TermError> {
        if !info.size.is_valid() {
            return Err(TermError::Protocol("invalid PTY dimensions from holder"));
        }
        let (query_tx, query_rx) = mpsc::channel(128);
        let term = Arc::new(Terminal {
            id: info.id,
            live: Mutex::new(Live::restore(
                self.generation,
                self.options.vt_backend,
                info,
                checkpoint,
            )?),
            action: AsyncMutex::new(()),
            updates: watch::channel(()).0,
            frames: broadcast::channel(128).0,
            events: broadcast::channel(64).0,
            query_tx,
        });
        let mut terms = self.terms.lock().expect("terminal table");
        if terms.contains_key(&term.id) {
            return Err(TermError::Protocol("duplicate terminal id"));
        }
        terms.insert(term.id, Arc::clone(&term));
        tokio::spawn(answer_queries(
            Arc::downgrade(self),
            Arc::downgrade(&term),
            query_rx,
        ));
        Ok(term)
    }

    pub(crate) fn apply_reply(self: &Arc<Self>, reply: &Reply) -> Result<(), TermError> {
        match reply {
            Reply::Spawned(info) => {
                self.register(info.clone(), None)?;
            }
            Reply::Replay {
                info,
                offset,
                bytes,
                gap,
                screen_eligible,
            } => {
                let term = self
                    .get(info.id)
                    .ok_or(TermError::Protocol("replay for unknown terminal"))?;
                if let Some(gap) = gap {
                    term.gap(*offset, Some(*gap));
                }
                term.output(*offset, bytes, *screen_eligible);
                term.update_info(info.clone(), *screen_eligible);
            }
            _ => (),
        }
        Ok(())
    }

    pub(crate) fn apply_output(
        &self,
        id: TermId,
        offset: u64,
        bytes: &[u8],
        screen_eligible: bool,
    ) {
        if let Some(term) = self.get(id) {
            term.output(offset, bytes, screen_eligible);
        }
    }

    pub(crate) fn apply_info(
        self: &Arc<Self>,
        info: TermInfo,
        screen_eligible: bool,
    ) -> Result<(), TermError> {
        if let Some(term) = self.get(info.id) {
            term.update_info(info, screen_eligible);
        } else {
            let id = info.id;
            self.register(info, None)?;
            self.rpc().submit(Command::ReplayFrom {
                term: id,
                raw_offset: 0,
            })?;
        }
        Ok(())
    }

    pub(crate) fn disconnected(&self, state: TermState) {
        for term in self.terms.lock().expect("terminal table").values() {
            let mut live = term.live.lock().expect("terminal state");
            live.ground = None;
            live.screens = None;
            if matches!(live.info.state, TermState::Running) {
                live.info.state = state;
                let _ = term.events.send(EngineEvent::Lifecycle(state));
                term.updates.send_replace(());
            }
        }
    }

    async fn ack(&self, command: Command) -> Result<(), TermError> {
        match self.rpc().request(command).await? {
            Reply::Ack => Ok(()),
            _ => Err(TermError::Protocol("expected acknowledgement")),
        }
    }
}

#[derive(Clone, Copy, Eq, PartialEq)]
struct Viewer {
    id: ViewerId,
    generation: u64,
    role: ViewerRole,
}

struct ViewerAuthorization {
    viewer: Viewer,
    _active: watch::Sender<()>,
}

const MAX_ATTACH_TAIL: usize = 1024 * 1024;

struct GroundResume {
    snapshot: VtSnapshot,
    tail: Vec<u8>,
}

impl GroundResume {
    fn append(&mut self, update: &crate::vt::VtUpdate) -> bool {
        let next = self
            .snapshot
            .stream_offset
            .saturating_add(self.tail.len() as u64);
        let Some(offset) = next
            .checked_sub(update.stream_offset)
            .and_then(|offset| usize::try_from(offset).ok())
        else {
            return false;
        };
        let Some(bytes) = update.filtered.get(offset..) else {
            return false;
        };
        if bytes.len() > MAX_ATTACH_TAIL.saturating_sub(self.tail.len()) {
            return false;
        }
        self.tail.extend_from_slice(bytes);
        true
    }

    fn prelude(&self) -> Option<AttachFrame> {
        (!self.tail.is_empty()).then(|| AttachFrame::Data {
            stream_offset: self.snapshot.stream_offset,
            bytes: self.tail.clone(),
        })
    }
}

struct Live {
    info: TermInfo,
    vt: Vt,
    viewers: HashMap<ViewerId, ViewerAuthorization>,
    owner: Option<Viewer>,
    attachment_gen: u64,
    write_id: u64,
    last_draft_input: Option<Instant>,
    secret_epoch: u64,
    replay_gap: Option<ReplayGap>,
    waiting_ground: usize,
    ground: Option<GroundResume>,
    screens: Option<ScreenObservations>,
}

impl Live {
    fn restore(
        generation: u64,
        backend: VtBackendKind,
        mut info: TermInfo,
        checkpoint: Option<TermCheckpoint>,
    ) -> Result<Self, TermError> {
        let backend_changed = checkpoint
            .as_ref()
            .is_some_and(|cp| cp.parser.backend() != backend);
        let restored = checkpoint.and_then(|cp| {
            if cp.generation != generation
                || cp.parser.backend() != backend
                || cp.info.identity != info.identity
                || cp.info.layout_epoch != info.layout_epoch
                || cp.info.raw_offset > info.raw_offset
            {
                return None;
            }
            let vt = Vt::restore(cp.parser).ok()?;
            if vt.raw_offset() != cp.info.raw_offset || vt.size() != info.size {
                return None;
            }
            info.foreground_pgid = cp.info.foreground_pgid;
            Some(vt)
        });
        let vt = if let Some(restored) = restored {
            restored
        } else {
            let mut vt = Vt::with_backend(info.size, backend)?;
            if backend_changed || info.raw_offset != 0 || info.layout_epoch != 0 {
                vt.mark_gap(IncompleteReason::ScreenGap);
            }
            vt
        };
        Ok(Self {
            info,
            vt,
            viewers: HashMap::new(),
            owner: None,
            attachment_gen: 0,
            write_id: 0,
            last_draft_input: None,
            secret_epoch: 0,
            replay_gap: None,
            waiting_ground: 0,
            ground: None,
            screens: None,
        })
    }

    fn viewer(&self, viewer: ViewerId, generation: u64) -> Result<Viewer, TermError> {
        self.viewers
            .get(&viewer)
            .map(|authorization| authorization.viewer)
            .filter(|current| current.generation == generation)
            .ok_or(TermError::StaleAttachment)
    }

    fn controller(
        &self,
        viewer: ViewerId,
        generation: u64,
        owner_epoch: u64,
    ) -> Result<(), TermError> {
        let current = self.viewer(viewer, generation)?;
        if current.role != ViewerRole::Controller {
            return Err(TermError::Observer);
        }
        if self.info.owner_epoch != owner_epoch || self.owner != Some(current) {
            return Err(TermError::StaleOwner);
        }
        Ok(())
    }

    fn write(
        &mut self,
        kind: WriteKind,
        segments: Vec<WriteSegment>,
    ) -> Result<(u64, Command), TermError> {
        if !matches!(kind, WriteKind::Query) {
            // No classification survives a PTY application echoing or transforming input.
            self.screens = None;
        }
        self.write_id = next(self.write_id)?;
        Ok((
            self.write_id,
            Command::Write {
                term: self.info.id,
                owner_epoch: self.info.owner_epoch,
                write_id: self.write_id,
                kind,
                segments,
            },
        ))
    }
}

struct Terminal {
    id: TermId,
    live: Mutex<Live>,
    // Serializes authorization with submission. A pending PTY write never holds this lock.
    action: AsyncMutex<()>,
    updates: watch::Sender<()>,
    frames: broadcast::Sender<AttachFrame>,
    events: broadcast::Sender<EngineEvent>,
    query_tx: mpsc::Sender<Vec<u8>>,
}

impl Terminal {
    fn gap(&self, resumed_at: u64, replay_gap: Option<ReplayGap>) {
        self.apply_gap(
            &mut self.live.lock().expect("terminal state"),
            resumed_at,
            replay_gap,
        );
        self.updates.send_replace(());
    }

    fn apply_gap(&self, live: &mut Live, resumed_at: u64, replay_gap: Option<ReplayGap>) {
        live.ground = None;
        live.screens = None;
        live.vt.skip_to(resumed_at);
        if let Some(gap) = replay_gap {
            live.replay_gap = Some(gap);
            let _ = self.events.send(EngineEvent::ReplayGap(gap));
        } else {
            live.vt.mark_gap(IncompleteReason::ScreenGap);
        }
        let _ = self.events.send(EngineEvent::ScreenGap);
        let _ = self.frames.send(AttachFrame::ResyncRequired);
    }

    fn output(&self, offset: u64, bytes: &[u8], screen_eligible: bool) {
        let mut live = self.live.lock().expect("terminal state");
        if !screen_eligible {
            live.screens = None;
        }
        if live.vt.raw_offset() != offset {
            self.apply_gap(&mut live, offset, None);
        }
        let continuous = live.vt.is_continuous();
        let request_checkpoint = live.waiting_ground != 0 && live.ground.is_none();
        let mut checkpoint = None;
        let capture = request_checkpoint.then_some(&mut checkpoint);
        let Live { vt, screens, .. } = &mut *live;
        let update = if let Some(screens) = screens
            && screens.has_room()
        {
            let mut remaining = MAX_PENDING_SCREENS;
            vt.feed_with_checkpoint(
                bytes,
                Some(&mut |state, text| {
                    remaining -= 1;
                    screens.record(ScreenBoundary::Status(state), text) && remaining != 0
                }),
                capture,
            )
        } else {
            vt.feed_with_checkpoint(bytes, None, capture)
        };
        if !live.vt.is_continuous() {
            live.screens = None;
            live.ground = None;
        } else {
            if let Some(snapshot) = checkpoint {
                live.ground = Some(GroundResume {
                    snapshot,
                    tail: Vec::new(),
                });
            }
            if live
                .ground
                .as_mut()
                .is_some_and(|ground| !ground.append(&update))
            {
                live.ground = None;
            }
        }
        live.info.raw_offset = live.vt.raw_offset();
        if continuous && !live.vt.is_continuous() {
            let _ = self.events.send(EngineEvent::ScreenGap);
            let _ = self.frames.send(AttachFrame::ResyncRequired);
        }
        if !update.filtered.is_empty() {
            let _ = self.frames.send(AttachFrame::Data {
                stream_offset: update.stream_offset,
                bytes: update.filtered,
            });
        }
        for event in update.events {
            let _ = self.events.send(EngineEvent::Terminal(event));
        }
        for response in update.responses {
            if self.query_tx.try_send(response).is_err() {
                let _ = self.events.send(EngineEvent::QueryResponseFailed);
            }
        }
        self.updates.send_replace(());
    }

    fn update_info(&self, mut info: TermInfo, screen_eligible: bool) {
        let mut live = self.live.lock().expect("terminal state");
        if info.layout_epoch > live.info.layout_epoch && info.size.is_valid() {
            let continuous = live.vt.is_continuous();
            if live.vt.raw_offset() != info.raw_offset {
                live.vt.mark_gap(IncompleteReason::ScreenGap);
            }
            live.ground = None;
            live.vt.resize(info.size);
            if continuous && !live.vt.is_continuous() {
                let _ = self.events.send(EngineEvent::ScreenGap);
            }
            let _ = self.frames.send(AttachFrame::ResyncRequired);
        }
        if live.info.echo_enabled && !info.echo_enabled {
            live.secret_epoch = live.secret_epoch.saturating_add(1);
        }
        if !screen_eligible
            || !info.echo_enabled
            || !live.vt.is_continuous()
            || matches!(info.state, TermState::Unknown | TermState::Lost)
            || matches!(info.state, TermState::Exited(exit) if exit.output_discarded)
        {
            live.screens = None;
        }
        let pgid = info.identity.pgid;
        if info.interactive_shell
            && info.foreground_pgid == Some(pgid)
            && live
                .info
                .foreground_pgid
                .is_some_and(|previous| previous != pgid)
            && let Some(event) = live.vt.clear_status()
        {
            let _ = self.events.send(EngineEvent::Terminal(event));
        }
        if info.state != live.info.state {
            let Live { vt, screens, .. } = &mut *live;
            if matches!(info.state, TermState::Exited(_))
                && info.raw_offset == vt.raw_offset()
                && let Some(observer) = screens
                && observer.has_room()
                && let Some(text) = vt.settled_text()
            {
                observer.record(ScreenBoundary::Exit, text);
            }
            let _ = self.events.send(EngineEvent::Lifecycle(info.state));
        }
        if matches!(info.state, TermState::Exited(exit) if exit.output_discarded) {
            live.ground = None;
            live.vt.mark_gap(IncompleteReason::ScreenGap);
            let _ = self.events.send(EngineEvent::ScreenGap);
            let _ = self.frames.send(AttachFrame::ResyncRequired);
        }
        info.owner_epoch = info.owner_epoch.max(live.info.owner_epoch);
        live.info = info;
        self.updates.send_replace(());
    }
}

async fn answer_queries(
    engine: Weak<Engine>,
    term: Weak<Terminal>,
    mut responses: mpsc::Receiver<Vec<u8>>,
) {
    while let Some(bytes) = responses.recv().await {
        let (Some(engine), Some(term)) = (engine.upgrade(), term.upgrade()) else {
            return;
        };
        let reply = {
            let _action = term.action.lock().await;
            let mut live = term.live.lock().expect("terminal state");
            live.write(WriteKind::Query, vec![WriteSegment { delay_ms: 0, bytes }])
                .and_then(|(id, request)| Ok((id, engine.rpc().submit(request)?)))
        };
        let success = match reply {
            Ok((id, response)) => {
                matches!(finish_write(id, response).await, Ok(SendOutcome::Written))
            }
            Err(_) => false,
        };
        if !success {
            let _ = term.events.send(EngineEvent::QueryResponseFailed);
        }
    }
}

struct GroundWait<'a>(&'a Terminal);

impl Drop for GroundWait<'_> {
    fn drop(&mut self) {
        let mut live = self.0.live.lock().expect("terminal state");
        live.waiting_ground -= 1;
        if live.waiting_ground == 0 {
            live.ground = None;
        }
    }
}

#[derive(Clone)]
pub struct TermHandle {
    engine: Arc<Engine>,
    term: Arc<Terminal>,
}

impl TermHandle {
    pub fn info(&self) -> TermInfo {
        self.term.live.lock().expect("terminal state").info.clone()
    }

    pub fn meta(&self) -> TermMeta {
        self.term
            .live
            .lock()
            .expect("terminal state")
            .vt
            .meta()
            .clone()
    }

    pub fn replay_gap(&self) -> Option<ReplayGap> {
        self.term.live.lock().expect("terminal state").replay_gap
    }

    pub fn checkpoint(&self) -> Option<TermCheckpoint> {
        let live = self.term.live.lock().expect("terminal state");
        let mut info = live.info.clone();
        info.raw_offset = live.vt.raw_offset();
        Some(TermCheckpoint {
            generation: self.engine.generation,
            info,
            parser: live.vt.checkpoint()?,
        })
    }

    pub async fn attach(
        &self,
        viewer: ViewerId,
        role: ViewerRole,
    ) -> Result<TerminalAttachment, TermError> {
        let mut updates = self.term.updates.subscribe();
        let mut waiting = None;
        loop {
            let action = self.term.action.lock().await;
            let staged = {
                let mut live = self.term.live.lock().expect("terminal state");
                if !live.vt.is_continuous() {
                    return Err(TermError::ScreenGap);
                }
                let ready = live
                    .vt
                    .try_snapshot()?
                    .map(|snapshot| (snapshot, None))
                    .or_else(|| {
                        live.ground
                            .as_ref()
                            .map(|resume| (resume.snapshot.clone(), resume.prelude()))
                    });
                if let Some((snapshot, initial_tail)) = ready {
                    live.attachment_gen = next(live.attachment_gen)?;
                    let current = Viewer {
                        id: viewer,
                        generation: live.attachment_gen,
                        role,
                    };
                    let change_owner = match live.owner {
                        Some(previous) => previous.id == viewer,
                        None => {
                            role == ViewerRole::Controller && live.info.state == TermState::Running
                        }
                    };
                    Some((
                        snapshot,
                        initial_tail,
                        self.term.frames.subscribe(),
                        current,
                        change_owner,
                    ))
                } else if live.info.state != TermState::Running {
                    return Err(TermError::Ended);
                } else {
                    if waiting.is_none() {
                        live.waiting_ground += 1;
                        waiting = Some(GroundWait(&self.term));
                    }
                    None
                }
            };
            if let Some((snapshot, initial_tail, frames, current, change_owner)) = staged {
                let owner_epoch = if change_owner {
                    let owner = (role == ViewerRole::Controller).then_some(current);
                    let epoch = self.change_owner(owner).await?;
                    owner.map(|_| epoch)
                } else {
                    None
                };
                let (active, authorization) = watch::channel(());
                self.term
                    .live
                    .lock()
                    .expect("terminal state")
                    .viewers
                    .insert(
                        viewer,
                        ViewerAuthorization {
                            viewer: current,
                            _active: active,
                        },
                    );
                return Ok(TerminalAttachment {
                    snapshot,
                    initial_tail,
                    frames,
                    attachment_gen: current.generation,
                    owner_epoch,
                    authorization,
                    resync: false,
                });
            }
            drop(action);
            updates
                .changed()
                .await
                .map_err(|_| TermError::Disconnected)?;
        }
    }

    pub async fn detach(&self, viewer: ViewerId, attachment_gen: u64) -> Result<(), TermError> {
        let _action = self.term.action.lock().await;
        let needs_release = {
            let live = self.term.live.lock().expect("terminal state");
            let current = live.viewer(viewer, attachment_gen)?;
            live.owner == Some(current) && live.info.state == TermState::Running
        };
        if needs_release {
            self.change_owner(None).await?;
        }
        let mut live = self.term.live.lock().expect("terminal state");
        live.viewers.remove(&viewer);
        if live.owner.is_some_and(|owner| owner.id == viewer) {
            live.owner = None;
        }
        Ok(())
    }

    pub async fn set_owner(&self, viewer: ViewerId, attachment_gen: u64) -> Result<u64, TermError> {
        let _action = self.term.action.lock().await;
        let current = self
            .term
            .live
            .lock()
            .expect("terminal state")
            .viewer(viewer, attachment_gen)?;
        if current.role != ViewerRole::Controller {
            return Err(TermError::Observer);
        }
        self.change_owner(Some(current)).await
    }

    async fn change_owner(&self, owner: Option<Viewer>) -> Result<u64, TermError> {
        let (owner_epoch, response) = {
            let mut live = self.term.live.lock().expect("terminal state");
            let epoch = next(live.info.owner_epoch)?;
            let response = self.engine.rpc().submit(Command::SetOwner {
                term: self.term.id,
                owner_epoch: epoch,
            })?;
            // From enqueue onward the old owner cannot act, including if the request future is dropped.
            live.info.owner_epoch = epoch;
            live.owner = None;
            live.last_draft_input = None;
            self.term.updates.send_replace(());
            (epoch, response)
        };
        if !matches!(Rpc::finish(response).await?, Reply::Ack) {
            return Err(TermError::Protocol("expected owner acknowledgement"));
        }
        self.term.live.lock().expect("terminal state").owner = owner;
        Ok(owner_epoch)
    }

    pub async fn resize(
        &self,
        viewer: ViewerId,
        attachment_gen: u64,
        owner_epoch: u64,
        size: PtySize,
    ) -> Result<(), TermError> {
        if !size.is_valid() {
            return Err(TermError::InvalidSize);
        }
        let _action = self.term.action.lock().await;
        self.term.live.lock().expect("terminal state").controller(
            viewer,
            attachment_gen,
            owner_epoch,
        )?;
        self.engine
            .ack(Command::Resize {
                term: self.term.id,
                owner_epoch,
                size,
            })
            .await
    }

    pub async fn send_keys(
        &self,
        viewer: ViewerId,
        attachment_gen: u64,
        owner_epoch: u64,
        keys: &[KeyInput],
    ) -> Result<SendOutcome, TermError> {
        let (id, response) = {
            let _action = self.term.action.lock().await;
            let mut live = self.term.live.lock().expect("terminal state");
            live.controller(viewer, attachment_gen, owner_epoch)?;
            let (bytes, committed) = encode_keys(&mut live.vt, keys)?;
            if bytes.is_empty() {
                return Ok(SendOutcome::Written);
            }
            let (id, command) = live.write(
                WriteKind::Controller,
                vec![WriteSegment { bytes, delay_ms: 0 }],
            )?;
            let response = self.engine.rpc().submit(command)?;
            if let Some(committed) = committed {
                live.last_draft_input = (!committed).then(Instant::now);
            }
            self.term.updates.send_replace(());
            (id, response)
        };
        finish_write(id, response).await
    }

    pub async fn send_injected(
        &self,
        _injector: InjectorPrincipal,
        text: &str,
        mode: DeliveryMode,
    ) -> Result<SendOutcome, TermError> {
        if text.len().saturating_add(13) > MAX_WRITE_BYTES {
            return Err(TermError::InputTooLarge);
        }
        let (owner_epoch, secret_epoch) = {
            let live = self.term.live.lock().expect("terminal state");
            (live.info.owner_epoch, live.secret_epoch)
        };
        let mut updates = self.term.updates.subscribe();
        let deadline = Instant::now()
            .checked_add(self.engine.options.draft_wait_timeout)
            .ok_or(TermError::InvalidDuration)?;
        let mut waited = false;
        loop {
            let admission = {
                let _action = self.term.action.lock().await;
                let mut live = self.term.live.lock().expect("terminal state");
                if let Some(reason) = cancellation(&live, owner_epoch, secret_epoch) {
                    return Ok(SendOutcome::Cancelled(reason));
                }
                let now = Instant::now();
                if waited && now >= deadline {
                    return Ok(SendOutcome::PendingTimeout);
                }
                let active_until = live
                    .last_draft_input
                    .map(|time| {
                        time.checked_add(self.engine.options.draft_idle_window)
                            .ok_or(TermError::InvalidDuration)
                    })
                    .transpose()?;
                if let Some(until) = active_until.filter(|until| *until > now) {
                    Injection::Wait(until.min(deadline))
                } else {
                    let segments = injected_segments(text, &mut live.vt, mode)?;
                    let (id, request) = live.write(WriteKind::Injection, segments)?;
                    Injection::Write(id, self.engine.rpc().submit(request)?)
                }
            };
            match admission {
                Injection::Write(id, response) => return finish_write(id, response).await,
                Injection::Wait(until) => {
                    waited = true;
                    tokio::select! {
                        changed = updates.changed() => { changed.map_err(|_| TermError::Disconnected)?; }
                        _ = tokio::time::sleep_until(until) => (),
                    }
                }
            }
        }
    }

    pub async fn interrupt(&self, _caller: ControlPrincipal) -> Result<(), TermError> {
        self.engine
            .ack(Command::Signal {
                term: self.term.id,
                signal: ProcessSignal::Interrupt,
            })
            .await
    }

    pub async fn kill(
        &self,
        _caller: ControlPrincipal,
        grace: Duration,
    ) -> Result<TerminationReceipt, TermError> {
        let grace_ms = u64::try_from(grace.as_millis())
            .map_err(|_| TermError::Protocol("kill grace is too large"))?;
        match self
            .engine
            .rpc()
            .request(Command::Kill {
                term: self.term.id,
                grace_ms,
            })
            .await?
        {
            Reply::Killed(receipt) => Ok(receipt),
            _ => Err(TermError::Protocol("expected termination receipt")),
        }
    }

    pub fn read_screen(&self, history_lines: usize) -> ScreenSnapshot {
        self.term
            .live
            .lock()
            .expect("terminal state")
            .vt
            .read_screen(history_lines)
    }

    /// Returns the next host-filtered candidate without releasing it.
    pub fn screen_observation(&self) -> Option<ScreenObservation> {
        self.term
            .live
            .lock()
            .expect("terminal state")
            .screens
            .as_ref()?
            .pending
            .front()
            .cloned()
    }

    /// Release a candidate after the host has handled it.
    pub fn acknowledge_screen_observation(&self, observation: &ScreenObservation) {
        let mut live = self.term.live.lock().expect("terminal state");
        if let Some(screens) = &mut live.screens
            && screens.pending.front() == Some(observation)
        {
            screens.pending.pop_front();
        }
    }

    /// Returns the current host-filtered screen if this fresh observation is still eligible.
    pub async fn observe_screen_now(&self) -> Result<Option<String>, TermError> {
        if self
            .term
            .live
            .lock()
            .expect("terminal state")
            .screens
            .is_none()
        {
            return Ok(None);
        }
        let Reply::ScreenPosition(position) = self
            .engine
            .rpc()
            .request(Command::CheckScreen { term: self.term.id })
            .await?
        else {
            return Err(TermError::Protocol("expected holder screen position"));
        };
        let live = self.term.live.lock().expect("terminal state");
        if position != Some((live.vt.raw_offset(), live.info.layout_epoch)) {
            return Ok(None);
        }
        let text = live
            .screens
            .as_ref()
            .and_then(|screens| (screens.filter)(live.vt.settled_text()?));
        Ok(text.filter(|text| text.len() <= MAX_OBSERVED_SCREEN_BYTES))
    }

    pub fn fetch_scrollback(&self, before_line: u64, limit: usize) -> ScrollbackPage {
        self.term
            .live
            .lock()
            .expect("terminal state")
            .vt
            .fetch_scrollback(before_line, limit)
    }

    pub fn subscribe_events(&self) -> broadcast::Receiver<EngineEvent> {
        self.term.events.subscribe()
    }
}

enum Injection {
    Wait(Instant),
    Write(u64, Response),
}

fn next(value: u64) -> Result<u64, TermError> {
    value.checked_add(1).ok_or(TermError::Exhausted)
}

fn cancellation(live: &Live, owner_epoch: u64, secret_epoch: u64) -> Option<CancelReason> {
    match live.info.state {
        TermState::Exited(_) => Some(CancelReason::ProcessExited),
        TermState::Lost | TermState::Unknown => Some(CancelReason::ControlChanged),
        TermState::Running if live.info.owner_epoch != owner_epoch => {
            Some(CancelReason::OwnerChanged)
        }
        TermState::Running if !live.info.echo_enabled || live.secret_epoch != secret_epoch => {
            Some(CancelReason::SecretInput)
        }
        TermState::Running => None,
    }
}

fn encode_keys(vt: &mut Vt, keys: &[KeyInput]) -> Result<(Vec<u8>, Option<bool>), TermError> {
    let mut bytes = Vec::new();
    let mut committed = None;
    for group in keys.chunk_by(|left, right| {
        matches!(left, KeyInput::Bytes(_)) == matches!(right, KeyInput::Bytes(_))
    }) {
        if matches!(group[0], KeyInput::Bytes(_)) {
            for input in group {
                if let KeyInput::Bytes(raw) = input {
                    append_input(&mut bytes, raw)?;
                    if !raw.is_empty() {
                        committed = Some(false);
                    }
                }
            }
            continue;
        }
        let mut inputs = Vec::with_capacity(group.len());
        for input in group {
            let event = match input {
                KeyInput::Enter => VtInput::Key(KeyEvent::press(KeyCode::Enter)),
                KeyInput::Escape => VtInput::Key(KeyEvent::press(KeyCode::Escape)),
                KeyInput::Backspace => VtInput::Key(KeyEvent::press(KeyCode::Backspace)),
                KeyInput::Terminal(event) => *event,
                KeyInput::Bytes(_) => unreachable!(),
            };
            inputs.push(event);
        }
        if !vt.is_continuous() {
            return Err(TermError::ScreenGap);
        }
        let encoded = vt.encode_input(&inputs)?;
        if !encoded.is_empty() {
            append_input(&mut bytes, &encoded)?;
            if let Some(key) = inputs.iter().rev().find_map(|input| match input {
                VtInput::Key(key) if key.action != KeyAction::Release => Some(key),
                _ => None,
            }) {
                committed = Some(key.code == KeyCode::Enter);
            }
        }
    }
    Ok((bytes, committed))
}

fn append_input(output: &mut Vec<u8>, input: &[u8]) -> Result<(), TermError> {
    if output.len().saturating_add(input.len()) > MAX_WRITE_BYTES {
        return Err(TermError::InputTooLarge);
    }
    output.extend_from_slice(input);
    Ok(())
}

fn injected_segments(
    text: &str,
    vt: &mut Vt,
    mode: DeliveryMode,
) -> Result<Vec<WriteSegment>, TermError> {
    let bracket = vt.bracketed_paste();
    let mut bytes = Vec::new();
    if bracket {
        bytes.extend_from_slice(b"\x1b[200~");
    }
    bytes.extend_from_slice(text.as_bytes());
    if bracket {
        bytes.extend_from_slice(b"\x1b[201~");
    }
    let mut segments = vec![WriteSegment { delay_ms: 0, bytes }];
    if let DeliveryMode::PasteAndEnter { paste_gap } = mode {
        if !vt.is_continuous() {
            return Err(TermError::ScreenGap);
        }
        let enter = vt.encode_input(&[VtInput::Key(KeyEvent::press(KeyCode::Enter))])?;
        if segments[0].bytes.len().saturating_add(enter.len()) > MAX_WRITE_BYTES {
            return Err(TermError::InputTooLarge);
        }
        segments.push(WriteSegment {
            delay_ms: u64::try_from(paste_gap.as_millis())
                .map_err(|_| TermError::InvalidDuration)?,
            bytes: enter,
        });
    }
    Ok(segments)
}

async fn finish_write(
    id: u64,
    response: tokio::sync::oneshot::Receiver<Result<Reply, TermError>>,
) -> Result<SendOutcome, TermError> {
    match Rpc::finish(response).await {
        Ok(Reply::Write { write_id, outcome }) if write_id == id => Ok(outcome),
        Ok(_) => Err(TermError::Protocol("expected matching write receipt")),
        Err(TermError::Rejected(Reject::StaleOwner)) => {
            Ok(SendOutcome::Cancelled(CancelReason::OwnerChanged))
        }
        Err(TermError::Rejected(Reject::StaleControl)) => {
            Ok(SendOutcome::Cancelled(CancelReason::ControlChanged))
        }
        Err(TermError::Rejected(Reject::Exited)) => {
            Ok(SendOutcome::Cancelled(CancelReason::ProcessExited))
        }
        Err(error) => Err(error),
    }
}
