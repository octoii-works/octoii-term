//! The holder's process and local socket boundary.

#[cfg(windows)]
#[path = "holder/pty_windows.rs"]
mod pty_windows;
#[cfg_attr(windows, path = "holder/socket_windows.rs")]
mod socket;
mod terminal;
mod transport;

use std::collections::BTreeMap;
#[cfg(unix)]
use std::fs::File;
use std::io;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

#[cfg(unix)]
use tokio::io::unix::AsyncFd;
use tokio::sync::{Notify, OwnedSemaphorePermit, Semaphore};
use tokio::task::JoinSet;
#[cfg(unix)]
use tokio::time::MissedTickBehavior;
use tokio::time::{self, Instant};

use crate::process::{self, PtyProcess};
use crate::protocol::{
    CancelReason, ClientFrame, Command, HOLDER_PROTOCOL_VERSION, HolderAuthToken, HolderFrame,
    HolderStats, PROTOCOL, Reject, Reply, SendOutcome, TermId, TermSpawnSpec, read_frame,
    write_frame,
};

pub(crate) use socket::{ClientStream, clean_stale_socket, connect_socket};
use socket::{ServerStream, bind_socket};
#[cfg(unix)]
use terminal::IoProgress;
use terminal::{Terminal, WriteRequest, reply_write};
use transport::{Charge, CloseMode, Outbox, Request};

const AUTH_TIMEOUT: Duration = Duration::from_secs(2);
const CLOSE_GRACE: Duration = Duration::from_millis(200);
const AUTH_LIMIT: usize = 32;
const MAX_CONCURRENT_SPAWNS: usize = 32;
const REAP_INTERVAL: Duration = Duration::from_millis(8);

/// Run the holder until an authenticated drain finishes all managed terminals.
/// `bootstrap` hands the newly generated token to the starting host on a private channel.
/// `spawn` can apply the holder executable's trusted local launch policy through [`PtyProcess`].
pub(crate) async fn run(
    socket: PathBuf,
    holder_gen: u64,
    idle_grace: Duration,
    bootstrap: impl FnOnce(&HolderAuthToken) -> io::Result<()>,
    spawn: Arc<SpawnPty>,
) -> io::Result<()> {
    let (mut listener, _socket_guard) = bind_socket(socket).await?;
    let token = HolderAuthToken::generate()?;
    bootstrap(&token)?;

    let core = Arc::new(Core::new(token, holder_gen, spawn));
    let shutdown = core.wait_for_shutdown(idle_grace);
    tokio::pin!(shutdown);
    let authenticating = Arc::new(Semaphore::new(AUTH_LIMIT));
    let mut connections = JoinSet::new();
    loop {
        tokio::select! {
            biased;
            _ = &mut shutdown => break,
            _ = connections.join_next(), if !connections.is_empty() => {},
            stream = listener.accept() => {
                let stream = stream?;
                if let Ok(permit) = authenticating.clone().try_acquire_owned() {
                    connections.spawn(serve_connection(core.clone(), stream, permit));
                }
            }
        }
    }
    core.close();
    let _ = time::timeout(CLOSE_GRACE, async {
        while connections.join_next().await.is_some() {}
    })
    .await;
    Ok(())
}

#[cfg(unix)]
fn register_master(master: File) -> io::Result<AsyncFd<File>> {
    // AsyncFd owns the File, and its descriptor is stable until AsyncFd drops it.
    unsafe { AsyncFd::register(master) }.map_err(io::Error::from)
}

#[derive(Clone)]
struct Controller {
    epoch: u64,
    outbox: Arc<Outbox>,
}

enum Admission {
    Control(Controller),
    Reply(HolderFrame),
}

#[derive(Default, PartialEq, Eq)]
enum Lifecycle {
    #[default]
    Serving,
    Draining,
    Stopping,
}

#[derive(Default)]
struct State {
    control_epoch: u64,
    controller: Option<Controller>,
    terminals: BTreeMap<TermId, Terminal>,
    next_terminal: u64,
    pending_spawns: usize,
    live_pty_count: usize,
    lifecycle: Lifecycle,
    idle_since: Option<Instant>,
}

impl State {
    fn no_work(&self) -> bool {
        self.pending_spawns == 0 && self.live_pty_count == 0
    }
}

pub(crate) type SpawnPty = dyn Fn(&TermSpawnSpec) -> process::Result<PtyProcess> + Send + Sync;

struct Core {
    token: HolderAuthToken,
    holder_gen: u64,
    started_at: Instant,
    spawn: Arc<SpawnPty>,
    // Every control transition and actual PTY write takes this lock. I/O under it is nonblocking.
    state: Mutex<State>,
    activity: Arc<Notify>,
    lifecycle_changed: Notify,
}

impl Core {
    fn new(token: HolderAuthToken, holder_gen: u64, spawn: Arc<SpawnPty>) -> Self {
        let started_at = Instant::now();
        Self {
            token,
            holder_gen,
            started_at,
            spawn,
            state: Mutex::new(State {
                idle_since: Some(started_at),
                ..State::default()
            }),
            activity: Arc::new(Notify::new()),
            lifecycle_changed: Notify::new(),
        }
    }

    fn matches_credential(&self, protocol: &str, token: &HolderAuthToken) -> bool {
        protocol == PROTOCOL && self.token.matches(token)
    }

    fn authenticate(
        &self,
        protocol: &str,
        token: &HolderAuthToken,
        holder_protocol_version: u16,
    ) -> Admission {
        let rejected = Admission::Reply(HolderFrame::Rejected);
        if !self.matches_credential(protocol, token) {
            return rejected;
        }
        if holder_protocol_version != HOLDER_PROTOCOL_VERSION {
            return Admission::Reply(HolderFrame::Incompatible {
                holder_protocol_version: HOLDER_PROTOCOL_VERSION,
            });
        }
        let mut state = self.state.lock().unwrap();
        if state.lifecycle == Lifecycle::Stopping {
            return rejected;
        }
        let Some(epoch) = state.control_epoch.checked_add(1) else {
            return rejected;
        };
        let outbox = Arc::new(Outbox::new(self.activity.clone()));
        let terms = state
            .terminals
            .values()
            .map(|terminal| terminal.info.clone())
            .collect();
        if !outbox.push(
            HolderFrame::Authenticated {
                control_epoch: epoch,
                holder_gen: self.holder_gen,
                holder_protocol_version: HOLDER_PROTOCOL_VERSION,
                terms,
            },
            Charge::Control,
        ) {
            return rejected;
        }

        let controller = Controller { epoch, outbox };
        for terminal in state.terminals.values_mut() {
            terminal.rebind();
        }
        if let Some(old) = state.controller.replace(controller.clone()) {
            old.outbox.close(CloseMode::DiscardData);
        }
        state.control_epoch = epoch;
        self.update_lifecycle(&mut state);
        self.activity.notify_waiters();
        Admission::Control(controller)
    }

    fn drain_with_token(&self, protocol: &str, token: &HolderAuthToken) -> HolderFrame {
        if !self.matches_credential(protocol, token) {
            return HolderFrame::Rejected;
        }
        let mut state = self.state.lock().unwrap();
        if state.lifecycle == Lifecycle::Serving {
            state.lifecycle = Lifecycle::Draining;
        }
        self.update_lifecycle(&mut state);
        HolderFrame::DrainAccepted {
            holder_gen: self.holder_gen,
        }
    }

    fn disconnect(&self, epoch: u64) {
        let mut state = self.state.lock().unwrap();
        if state
            .controller
            .as_ref()
            .is_none_or(|controller| controller.epoch != epoch)
        {
            return;
        }
        for terminal in state.terminals.values_mut() {
            terminal.rebind();
        }
        if let Some(controller) = state.controller.take() {
            controller.outbox.close(CloseMode::DiscardData);
        }
        self.update_lifecycle(&mut state);
        self.activity.notify_waiters();
    }

    fn close(&self) {
        if let Some(controller) = self.state.lock().unwrap().controller.take() {
            controller.outbox.close(CloseMode::Drain);
        }
    }

    fn update_lifecycle(&self, state: &mut State) {
        if state.lifecycle == Lifecycle::Draining && state.no_work() {
            state.lifecycle = Lifecycle::Stopping;
            self.lifecycle_changed.notify_one();
            return;
        }
        let previous = state.idle_since;
        if state.lifecycle == Lifecycle::Serving && state.no_work() && state.controller.is_none() {
            state.idle_since.get_or_insert_with(Instant::now);
        } else {
            state.idle_since = None;
        }
        if previous != state.idle_since {
            self.lifecycle_changed.notify_one();
        }
    }

    async fn wait_for_shutdown(&self, idle_grace: Duration) {
        loop {
            let changed = self.lifecycle_changed.notified();
            tokio::pin!(changed);
            changed.as_mut().enable();
            let wait = {
                let mut state = self.state.lock().unwrap();
                if state.lifecycle == Lifecycle::Stopping {
                    return;
                }
                let wait = state
                    .idle_since
                    .map(|since| idle_grace.saturating_sub(since.elapsed()));
                if wait == Some(Duration::ZERO) {
                    state.lifecycle = Lifecycle::Stopping;
                    return;
                }
                wait
            };
            match wait {
                Some(wait) => {
                    tokio::select! {
                        _ = changed => {},
                        _ = time::sleep(wait) => {},
                    }
                }
                None => changed.await,
            }
        }
    }

    fn stats(&self, state: &State) -> HolderStats {
        HolderStats {
            holder_gen: self.holder_gen,
            control_epoch: state.control_epoch,
            uptime_ms: self
                .started_at
                .elapsed()
                .as_millis()
                .try_into()
                .unwrap_or(u64::MAX),
            live_pty_count: state.live_pty_count,
            terminals: state.terminals.values().map(Terminal::stats).collect(),
        }
    }

    fn request(
        self: &Arc<Self>,
        controller: &Controller,
        id: u64,
        control_epoch: u64,
        command: Command,
    ) {
        let mut state = self.state.lock().unwrap();
        let request = Request {
            id,
            epoch: controller.epoch,
            outbox: controller.outbox.clone(),
        };
        if state
            .controller
            .as_ref()
            .is_none_or(|current| current.epoch != controller.epoch)
            || control_epoch != controller.epoch
            || controller.outbox.is_closed()
        {
            match command {
                Command::Write { write_id, .. } => {
                    reply_write(
                        &request,
                        write_id,
                        SendOutcome::Cancelled(CancelReason::ControlChanged),
                    );
                }
                _ => request.reply(Err(Reject::StaleControl)),
            }
            return;
        }

        match command {
            Command::Spawn(spec) => self.start_spawn(&mut state, request, spec, false),
            Command::SpawnObserved(spec) => self.start_spawn(&mut state, request, spec, true),
            Command::CheckScreen { term } => {
                with_terminal(&mut state, term, request, |terminal, request| {
                    let position = terminal.screen_position(Some(&request.outbox));
                    request.reply(Ok(Reply::ScreenPosition(position)));
                });
            }
            Command::ReplayFrom { term, raw_offset } => {
                with_terminal(&mut state, term, request, |terminal, request| {
                    terminal.replay(&request, raw_offset)
                });
            }
            Command::SetOwner { term, owner_epoch } => {
                with_terminal(&mut state, term, request, |terminal, request| {
                    let reply = terminal.set_owner(owner_epoch);
                    if reply.is_ok() {
                        terminal.publish(Some(&request.outbox));
                    }
                    request.reply(reply);
                });
            }
            Command::Resize {
                term,
                owner_epoch,
                size,
            } => {
                #[cfg(unix)]
                with_terminal(&mut state, term, request, |terminal, request| {
                    let previous = terminal.info.layout_epoch;
                    let reply = terminal.resize(owner_epoch, size);
                    if terminal.info.layout_epoch != previous {
                        terminal.publish(Some(&request.outbox));
                    }
                    request.reply(reply);
                });
                #[cfg(windows)]
                with_terminal(&mut state, term, request, |terminal, request| {
                    pty_windows::resize(self.clone(), term, terminal, request, owner_epoch, size);
                });
            }
            Command::Write {
                term,
                owner_epoch,
                write_id,
                kind,
                segments,
            } => {
                with_terminal(&mut state, term, request, |terminal, request| {
                    terminal.enqueue(
                        request,
                        WriteRequest {
                            owner_epoch,
                            id: write_id,
                            kind,
                            segments,
                        },
                    );
                });
            }
            Command::CancelPendingWrites { term, owner_epoch } => {
                with_terminal(&mut state, term, request, |terminal, request| {
                    request.reply(terminal.cancel_pending(owner_epoch))
                });
            }
            Command::Signal { term, signal } => {
                with_terminal(&mut state, term, request, |terminal, request| {
                    request.reply(terminal.signal(signal))
                });
            }
            Command::Kill { term, grace_ms } => {
                with_terminal(&mut state, term, request, |terminal, request| {
                    terminal.kill(request, grace_ms)
                });
            }
            Command::EnterDrain => {
                if state.lifecycle == Lifecycle::Serving {
                    state.lifecycle = Lifecycle::Draining;
                }
                request.reply(Ok(Reply::Ack));
            }
            Command::Health => return request.reply(Ok(Reply::Stats(self.stats(&state)))),
        }
        self.update_lifecycle(&mut state);
        self.activity.notify_waiters();
    }

    fn start_spawn(
        self: &Arc<Self>,
        state: &mut State,
        request: Request,
        spec: TermSpawnSpec,
        observe_screen: bool,
    ) {
        if state.lifecycle != Lifecycle::Serving {
            return request.reply(Err(Reject::Draining));
        }
        if state.pending_spawns == MAX_CONCURRENT_SPAWNS {
            return request.reply(Err(Reject::Backpressure));
        }
        if !spec.size.is_valid() {
            return request.reply(Err(Reject::Invalid("invalid terminal dimensions".into())));
        }
        let Some(next_id) = state.next_terminal.checked_add(1) else {
            return request.reply(Err(Reject::Invalid("terminal IDs exhausted".into())));
        };
        state.next_terminal = next_id;
        state.pending_spawns += 1;

        let core = self.clone();
        tokio::spawn(async move {
            let result =
                create_terminal(TermId(next_id), spec, core.spawn.clone(), observe_screen).await;
            core.finish_spawn(request, result);
        });
    }

    fn finish_spawn(self: &Arc<Self>, request: Request, result: Result<CreatedTerminal, Reject>) {
        let mut state = self.state.lock().unwrap();
        state.pending_spawns -= 1;
        match result {
            Ok(terminal) => {
                #[cfg(unix)]
                let (terminal, master) = terminal;
                let info = terminal.info.clone();
                let screen_eligible = terminal.screen_eligible;
                state.live_pty_count += 1;
                state.terminals.insert(info.id, terminal);
                #[cfg(unix)]
                tokio::spawn(service_terminal(self.clone(), info.id, master));
                #[cfg(windows)]
                tokio::spawn(pty_windows::service_terminal(self.clone(), info.id));
                if let Some(controller) = &state.controller
                    && controller.epoch != request.epoch
                    && !controller.outbox.push(
                        HolderFrame::State {
                            info: info.clone(),
                            screen_eligible,
                        },
                        Charge::Control,
                    )
                {
                    controller.outbox.close(CloseMode::DiscardData);
                }
                request.reply(Ok(Reply::Spawned(info)));
            }
            Err(error) => request.reply(Err(error)),
        }
        self.update_lifecycle(&mut state);
    }

    fn step<T>(
        &self,
        term: TermId,
        action: impl FnOnce(&mut Terminal, Option<&Controller>) -> T,
    ) -> Option<T> {
        let mut state = self.state.lock().unwrap();
        let State {
            terminals,
            controller,
            ..
        } = &mut *state;
        let active = controller
            .as_ref()
            .filter(|controller| !controller.outbox.is_closed());
        let terminal = terminals.get_mut(&term)?;
        let was_live = !terminal.done();
        let result = action(terminal, active);
        if was_live && terminal.done() {
            state.live_pty_count -= 1;
            self.update_lifecycle(&mut state);
        }
        Some(result)
    }
}

fn with_terminal(
    state: &mut State,
    id: TermId,
    request: Request,
    apply: impl FnOnce(&mut Terminal, Request),
) {
    match state.terminals.get_mut(&id) {
        Some(terminal) => apply(terminal, request),
        None => request.reply(Err(Reject::UnknownTerm)),
    }
}

#[cfg(unix)]
type CreatedTerminal = (Terminal, AsyncFd<File>);
#[cfg(windows)]
type CreatedTerminal = Terminal;

async fn create_terminal(
    id: TermId,
    spec: TermSpawnSpec,
    spawn: Arc<SpawnPty>,
    observe_screen: bool,
) -> Result<CreatedTerminal, Reject> {
    let (spec, process) = tokio::task::spawn_blocking(move || {
        let process = spawn(&spec);
        (spec, process)
    })
    .await
    .map_err(|error| Reject::Process(error.to_string()))?;
    let process = process.map_err(|error| Reject::Process(error.to_string()))?;
    #[cfg(windows)]
    return Ok(Terminal::new(id, &spec, process, observe_screen));
    #[cfg(unix)]
    finish_unix_terminal(id, &spec, process, observe_screen).await
}

#[cfg(unix)]
async fn finish_unix_terminal(
    id: TermId,
    spec: &TermSpawnSpec,
    mut process: PtyProcess,
    observe_screen: bool,
) -> Result<CreatedTerminal, Reject> {
    let master = match process.master().try_clone().and_then(register_master) {
        Ok(master) => master,
        Err(error) => {
            tokio::task::spawn_blocking(move || {
                let _ = process.terminate(Duration::ZERO);
            })
            .await
            .map_err(|error| Reject::Process(error.to_string()))?;
            return Err(Reject::Process(error.to_string()));
        }
    };
    Ok((Terminal::new(id, spec, process, observe_screen), master))
}

async fn serve_connection(core: Arc<Core>, mut stream: ServerStream, permit: OwnedSemaphorePermit) {
    let auth = time::timeout(AUTH_TIMEOUT, read_frame::<ClientFrame>(&mut stream)).await;
    let controller = match auth {
        Ok(Ok(ClientFrame::Authenticate {
            protocol,
            token,
            holder_protocol_version,
        })) => core.authenticate(&protocol, &token, holder_protocol_version),
        Ok(Ok(ClientFrame::DrainWithToken { protocol, token })) => {
            Admission::Reply(core.drain_with_token(&protocol, &token))
        }
        _ => Admission::Reply(HolderFrame::Rejected),
    };
    drop(permit);
    let controller = match controller {
        Admission::Control(controller) => controller,
        Admission::Reply(frame) => {
            let _ = write_frame(&mut stream, &frame).await;
            return;
        }
    };

    #[cfg(unix)]
    let (mut reader, mut writer) = stream.split();
    #[cfg(windows)]
    let (mut reader, mut writer) = tokio::io::split(stream);
    let send = controller.outbox.write_to(&mut writer);
    let receive = async {
        while let Ok(ClientFrame::Request {
            id,
            control_epoch,
            command,
        }) = read_frame(&mut reader).await
        {
            core.request(&controller, id, control_epoch, command);
        }
    };
    tokio::pin!(send, receive);
    tokio::select! {
        biased;
        _ = controller.outbox.closed() => {
            let _ = time::timeout(CLOSE_GRACE, &mut send).await;
        }
        _ = &mut send => {}
        _ = &mut receive => {
            core.disconnect(controller.epoch);
            let _ = time::timeout(CLOSE_GRACE, &mut send).await;
        }
    }
    core.disconnect(controller.epoch);
}

#[cfg(unix)]
async fn service_terminal(core: Arc<Core>, term: TermId, master: AsyncFd<File>) {
    let mut tick = time::interval(REAP_INTERVAL);
    tick.set_missed_tick_behavior(MissedTickBehavior::Skip);
    loop {
        tokio::task::consume_budget().await;
        let changed = core.activity.notified();
        tokio::pin!(changed);
        changed.as_mut().enable();
        let now = Instant::now();
        let Some((done, readable, write_at)) = core.step(term, |terminal, controller| {
            (
                terminal.done(),
                terminal.can_read(controller.map(|control| control.outbox.as_ref())),
                terminal.next_write(now),
            )
        }) else {
            break;
        };
        if done {
            break;
        }
        tokio::select! {
            _ = &mut changed => {}
            _ = tick.tick() => {
                core.step(term, |terminal, controller| terminal.refresh(controller.map(|control| control.outbox.as_ref())));
            }
            _ = time::sleep_until(write_at.unwrap_or(now)), if write_at.is_some_and(|due| due > now) => {}
            ready = master.readable(), if readable => {
                match ready {
                    Ok(mut ready) => {
                        let progress = core.step(term, |terminal, controller| terminal.read_step(controller.map(|control| control.outbox.as_ref())));
                        if matches!(progress, Some(IoProgress::Blocked)) {
                            ready.clear_ready();
                        }
                    }
                    Err(error) => mark_unknown(&core, term, error),
                }
            }
            ready = master.writable(), if write_at.is_some_and(|due| due <= now) => {
                match ready {
                    Ok(mut ready) => {
                        let progress = core.step(term, |terminal, controller| terminal.write_step(
                            controller.map(|control| control.epoch),
                            controller.map(|control| control.outbox.as_ref()),
                        ));
                        if matches!(progress, Some(IoProgress::Blocked)) {
                            ready.clear_ready();
                        }
                    }
                    Err(error) => mark_unknown(&core, term, error),
                }
            }
        }
    }
}

#[cfg(unix)]
fn mark_unknown(core: &Core, term: TermId, error: io::Error) {
    core.step(term, |terminal, controller| {
        terminal.mark_unknown(
            error.to_string(),
            controller.map(|control| control.outbox.as_ref()),
        )
    });
}
