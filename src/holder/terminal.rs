use std::collections::VecDeque;
use std::io;
use std::time::Duration;

use tokio::time::Instant;

use crate::process::{ProcessError, PtyProcess};
use crate::protocol::{
    CancelReason, DescendantStatus, HolderFrame, HolderTermStats, MAX_WRITE_BYTES, ProcessExit,
    ProcessSignal, PtySize, RAW_TAIL_BYTES, Reject, ReplayGap, Reply, SendOutcome, TermId,
    TermInfo, TermSpawnSpec, TermState, TerminationReceipt, WriteKind, WriteSegment,
};

use super::transport::{Charge, CloseMode, Outbox, Request};

const IO_CHUNK: usize = 16 * 1024;
const INPUT_QUEUE_BYTES: usize = 2 * 1024 * 1024;
const INPUT_QUEUE_WRITES: usize = 128;
const MAX_SEGMENTS: usize = 128;

#[derive(Default)]
struct RawTail {
    bytes: VecDeque<u8>,
    end: u64,
}

impl RawTail {
    fn append(&mut self, bytes: &[u8]) -> io::Result<u64> {
        let start = self.end;
        self.end = self
            .end
            .checked_add(bytes.len() as u64)
            .ok_or_else(|| io::Error::other("raw offset exhausted"))?;
        let overflow = (self.bytes.len() + bytes.len()).saturating_sub(RAW_TAIL_BYTES);
        self.bytes.drain(..overflow);
        self.bytes.extend(bytes);
        Ok(start)
    }

    fn replay(&self, requested: u64) -> Result<(u64, Vec<u8>, Option<ReplayGap>), Reject> {
        if requested > self.end {
            return Err(Reject::Invalid(
                "replay offset is ahead of terminal output".into(),
            ));
        }
        let retained = self.end - self.bytes.len() as u64;
        let offset = requested.max(retained);
        let gap = (requested < retained).then_some(ReplayGap {
            missed_from: requested,
            resumed_at: retained,
        });
        let start = (offset - retained) as usize;
        Ok((offset, self.bytes.range(start..).copied().collect(), gap))
    }
}

pub(super) struct WriteRequest {
    pub(super) owner_epoch: u64,
    pub(super) id: u64,
    pub(super) kind: WriteKind,
    pub(super) segments: Vec<WriteSegment>,
}

struct PendingWrite {
    request: Request,
    write: WriteRequest,
    charge: usize,
    segment: usize,
    consumed: usize,
    ready: Option<Instant>,
}

impl PendingWrite {
    fn finish(self, outcome: SendOutcome) {
        reply_write(&self.request, self.write.id, outcome);
    }

    fn due(&mut self, now: Instant) -> Instant {
        *self.ready.get_or_insert_with(|| {
            now + Duration::from_millis(self.write.segments[self.segment].delay_ms)
        })
    }

    fn advance(&mut self, written: usize) -> bool {
        self.consumed += written;
        if self.consumed == self.write.segments[self.segment].bytes.len() {
            self.segment += 1;
            self.consumed = 0;
            self.ready = None;
        }
        self.segment == self.write.segments.len()
    }
}

struct PendingKill {
    request: Request,
    deadline: Option<Instant>,
}

#[derive(Clone, Copy)]
enum Output {
    Open,
    #[cfg(unix)]
    Finishing(usize),
    #[cfg(windows)]
    ClosingConpty(Instant),
    Closed,
}

#[derive(Clone, Copy)]
pub(super) enum IoProgress {
    Ready,
    Blocked,
}

pub(super) struct Terminal {
    process: Option<PtyProcess>,
    pub(super) info: TermInfo,
    pub(super) screen_eligible: bool,
    tail: RawTail,
    output: Output,
    subscribed: bool,
    pending: VecDeque<PendingWrite>,
    pending_bytes: usize,
    exit: Option<ProcessExit>,
    kill: Option<PendingKill>,
    force_stopped: bool,
    #[cfg(windows)]
    resizing: bool,
}

impl Terminal {
    pub(super) fn new(
        id: TermId,
        spec: &TermSpawnSpec,
        process: PtyProcess,
        observe_screen: bool,
    ) -> Self {
        let (echo_enabled, foreground_pgid) = observed_modes(&process);
        let info = TermInfo {
            id,
            identity: process.identity(),
            state: TermState::Running,
            size: spec.size,
            owner_epoch: 0,
            layout_epoch: 0,
            raw_offset: 0,
            echo_enabled,
            foreground_pgid,
            interactive_shell: spec.interactive_shell,
        };
        Self {
            process: Some(process),
            screen_eligible: observe_screen && info.echo_enabled,
            info,
            tail: RawTail::default(),
            output: Output::Open,
            subscribed: false,
            pending: VecDeque::new(),
            pending_bytes: 0,
            exit: None,
            kill: None,
            force_stopped: false,
            #[cfg(windows)]
            resizing: false,
        }
    }

    pub(super) fn done(&self) -> bool {
        self.process.is_none()
    }

    pub(super) fn stats(&self) -> HolderTermStats {
        HolderTermStats {
            term: self.info.id,
            raw_offset: self.tail.end,
            retained_from: self.tail.end - self.tail.bytes.len() as u64,
            retained_bytes: self.tail.bytes.len(),
        }
    }

    pub(super) fn rebind(&mut self) {
        self.subscribed = false;
        self.cancel_writes(CancelReason::ControlChanged);
    }

    pub(super) fn replay(&mut self, request: &Request, requested: u64) {
        self.sample_screen_echo(None);
        let (offset, bytes, gap) = match self.tail.replay(requested) {
            Ok(replay) => replay,
            Err(error) => return request.reply(Err(error)),
        };
        let charge = if bytes.is_empty() {
            Charge::Control
        } else {
            Charge::Replay(bytes.len())
        };
        let reply = Reply::Replay {
            info: self.info.clone(),
            offset,
            bytes,
            gap,
            screen_eligible: self.screen_eligible,
        };
        if request.push_reply(Ok(reply), charge) {
            self.subscribed = true;
        } else {
            request.reply(Err(Reject::Backpressure));
        }
    }

    pub(super) fn screen_position(&mut self, outbox: Option<&Outbox>) -> Option<(u64, u64)> {
        self.sample_screen_echo(outbox);
        if !self.subscribed || !self.screen_eligible {
            return None;
        }
        match self.info.state {
            #[cfg(unix)]
            TermState::Running if self.process.as_ref()?.pending_output_len().ok()? == 0 => {}
            TermState::Exited(exit) if !exit.output_discarded => {}
            _ => return None,
        }
        Some((self.info.raw_offset, self.info.layout_epoch))
    }

    pub(super) fn set_owner(&mut self, epoch: u64) -> Result<Reply, Reject> {
        self.running_process()?;
        if self.info.owner_epoch.checked_add(1) != Some(epoch) {
            return Err(Reject::StaleOwner);
        }
        self.info.owner_epoch = epoch;
        self.cancel_writes(CancelReason::OwnerChanged);
        Ok(Reply::Ack)
    }

    #[cfg(unix)]
    pub(super) fn resize(&mut self, owner_epoch: u64, size: PtySize) -> Result<Reply, Reject> {
        if self.info.owner_epoch != owner_epoch {
            return Err(Reject::StaleOwner);
        }
        if !size.is_valid() {
            return Err(Reject::Invalid("invalid terminal dimensions".into()));
        }
        let process = self.running_process()?;
        if size != self.info.size {
            let next_layout =
                self.info.layout_epoch.checked_add(1).ok_or_else(|| {
                    Reject::Invalid("terminal layout generation exhausted".into())
                })?;
            process.resize(size).map_err(process_error)?;
            self.info.size = size;
            self.info.layout_epoch = next_layout;
        }
        Ok(Reply::Ack)
    }

    #[cfg(windows)]
    pub(super) fn begin_resize(
        &mut self,
        owner_epoch: u64,
        size: PtySize,
    ) -> Result<Option<impl FnOnce() -> Result<(), Reject> + Send + 'static + use<>>, Reject> {
        if self.info.owner_epoch != owner_epoch {
            return Err(Reject::StaleOwner);
        }
        if !size.is_valid() {
            return Err(Reject::Invalid("invalid terminal dimensions".into()));
        }
        if self.resizing {
            return Err(Reject::Backpressure);
        }
        let process = self.running_process()?;
        if size == self.info.size {
            return Ok(None);
        }
        if self.info.layout_epoch == u64::MAX {
            return Err(Reject::Invalid(
                "terminal layout generation exhausted".into(),
            ));
        }
        let job = process.resize_job(size).map_err(process_error)?;
        self.resizing = true;
        Ok(Some(move || job().map_err(process_error)))
    }

    #[cfg(windows)]
    pub(super) fn finish_resize(
        &mut self,
        size: PtySize,
        result: Result<(), Reject>,
        outbox: Option<&Outbox>,
    ) -> Result<Reply, Reject> {
        self.resizing = false;
        result?;
        self.running_process()?;
        self.info.size = size;
        self.info.layout_epoch += 1;
        self.publish(outbox);
        Ok(Reply::Ack)
    }

    pub(super) fn enqueue(&mut self, request: Request, mut write: WriteRequest) {
        if let Some(reason) = self.input_cancellation(&write) {
            return reply_write(&request, write.id, SendOutcome::Cancelled(reason));
        }
        if write.segments.len() > MAX_SEGMENTS {
            return request.reply(Err(Reject::Invalid("too many input segments".into())));
        }
        if write
            .segments
            .iter()
            .any(|segment| segment.delay_ms > 60_000)
        {
            return request.reply(Err(Reject::Invalid(
                "input delay exceeds 60 seconds".into(),
            )));
        }
        if write
            .segments
            .iter()
            .any(|segment| segment.bytes.is_empty() && segment.delay_ms != 0)
        {
            return request.reply(Err(Reject::Invalid("empty delayed input segment".into())));
        }
        write.segments.retain(|segment| !segment.bytes.is_empty());
        let charge = write
            .segments
            .iter()
            .map(|segment| segment.bytes.len())
            .sum::<usize>();
        if charge == 0 {
            return reply_write(&request, write.id, SendOutcome::Written);
        }
        if charge > MAX_WRITE_BYTES
            || self.pending_bytes + charge > INPUT_QUEUE_BYTES
            || self.pending.len() == INPUT_QUEUE_WRITES
        {
            return request.reply(Err(Reject::Backpressure));
        }
        if self
            .pending
            .iter()
            .any(|pending| pending.write.id == write.id)
        {
            return request.reply(Err(Reject::Invalid("duplicate pending write id".into())));
        }
        self.pending_bytes += charge;
        self.pending.push_back(PendingWrite {
            request,
            write,
            charge,
            segment: 0,
            consumed: 0,
            ready: None,
        });
    }

    pub(super) fn cancel_pending(&mut self, owner_epoch: u64) -> Result<Reply, Reject> {
        if self.info.owner_epoch != owner_epoch {
            return Err(Reject::StaleOwner);
        }
        self.cancel_writes(CancelReason::Explicit);
        Ok(Reply::Ack)
    }

    pub(super) fn signal(&mut self, signal: ProcessSignal) -> Result<Reply, Reject> {
        if self.exit.is_some() {
            return Err(Reject::Exited);
        }
        self.process
            .as_mut()
            .ok_or(Reject::Exited)?
            .signal(signal)
            .map_err(process_error)?;
        if signal == ProcessSignal::Kill {
            self.force_stopped = true;
            self.cancel_writes(CancelReason::Explicit);
        }
        Ok(Reply::Ack)
    }

    pub(super) fn kill(&mut self, request: Request, grace_ms: u64) {
        if self.kill.is_some() {
            return request.reply(Err(Reject::Invalid(
                "terminal already has a pending kill".into(),
            )));
        }
        let (signal, deadline) = if grace_ms == 0 {
            (ProcessSignal::Kill, None)
        } else {
            let Some(deadline) = Instant::now().checked_add(Duration::from_millis(grace_ms)) else {
                return request.reply(Err(Reject::Invalid(
                    "invalid termination grace period".into(),
                )));
            };
            (ProcessSignal::Terminate, Some(deadline))
        };
        if let Err(error) = self.signal(signal) {
            return request.reply(Err(error));
        }
        self.kill = Some(PendingKill { request, deadline });
        self.cancel_writes(CancelReason::Explicit);
    }

    fn running_process(&self) -> Result<&PtyProcess, Reject> {
        if self.exit.is_some() || self.force_stopped {
            return Err(Reject::Exited);
        }
        self.process.as_ref().ok_or(Reject::Exited)
    }

    fn input_cancellation(&self, write: &WriteRequest) -> Option<CancelReason> {
        if self.info.owner_epoch != write.owner_epoch {
            return Some(CancelReason::OwnerChanged);
        }
        if self.done() || self.exit.is_some() {
            return Some(CancelReason::ProcessExited);
        }
        if self.kill.is_some() || self.force_stopped {
            return Some(CancelReason::Explicit);
        }
        if write.kind == WriteKind::Injection && !self.info.echo_enabled {
            return Some(CancelReason::SecretInput);
        }
        None
    }

    fn cancel_writes(&mut self, reason: CancelReason) {
        while let Some(pending) = self.pop_write() {
            pending.finish(SendOutcome::Cancelled(reason));
        }
    }

    fn pop_write(&mut self) -> Option<PendingWrite> {
        let pending = self.pending.pop_front()?;
        self.pending_bytes -= pending.charge;
        Some(pending)
    }

    pub(super) fn next_write(&mut self, now: Instant) -> Option<Instant> {
        self.pending.front_mut().map(|pending| pending.due(now))
    }

    pub(super) fn write_step(&mut self, epoch: Option<u64>, outbox: Option<&Outbox>) -> IoProgress {
        let now = Instant::now();
        if !self.next_write(now).is_some_and(|due| due <= now) {
            return IoProgress::Ready;
        }
        let changed = self.poll_modes();
        if changed {
            self.publish(outbox);
        }
        let Some(pending) = self.pending.front() else {
            return IoProgress::Ready;
        };
        let cancellation = if Some(pending.request.epoch) != epoch {
            Some(CancelReason::ControlChanged)
        } else {
            self.input_cancellation(&pending.write)
        };
        if let Some(reason) = cancellation {
            self.pop_write()
                .unwrap()
                .finish(SendOutcome::Cancelled(reason));
            return IoProgress::Ready;
        }
        if self.screen_eligible && !matches!(pending.write.kind, WriteKind::Query) {
            self.screen_eligible = false;
            self.publish(outbox);
        }

        let process = self.process.as_ref().unwrap();
        let bytes = &pending.write.segments[pending.segment].bytes[pending.consumed..];
        let bytes = &bytes[..bytes.len().min(IO_CHUNK)];
        // Core holds the authority lock while write_input rechecks liveness and writes.
        match process.write_input(bytes) {
            Ok(0) => {
                let error = io::Error::from(io::ErrorKind::WriteZero);
                self.pop_write()
                    .unwrap()
                    .request
                    .reply(Err(process_error(error)));
            }
            Ok(written) => {
                if self.pending.front_mut().unwrap().advance(written) {
                    self.pop_write().unwrap().finish(SendOutcome::Written);
                }
            }
            Err(ProcessError::Io(error)) if error.kind() == io::ErrorKind::WouldBlock => {
                return IoProgress::Blocked;
            }
            Err(ProcessError::Io(error)) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(ProcessError::ProcessChanged) => self.cancel_writes(CancelReason::ProcessExited),
            Err(error) => {
                if matches!(process.is_alive(), Ok(false)) {
                    self.cancel_writes(CancelReason::ProcessExited);
                } else {
                    self.pop_write()
                        .unwrap()
                        .request
                        .reply(Err(process_error(error)));
                }
            }
        }
        IoProgress::Ready
    }

    pub(super) fn can_read(&self, outbox: Option<&Outbox>) -> bool {
        self.read_limit(outbox) != 0
    }

    fn read_limit(&self, outbox: Option<&Outbox>) -> usize {
        let limit = match self.output {
            Output::Open => IO_CHUNK,
            #[cfg(unix)]
            Output::Finishing(remaining) => IO_CHUNK.min(remaining),
            #[cfg(windows)]
            Output::ClosingConpty(_) => IO_CHUNK,
            Output::Closed => 0,
        };
        match outbox.filter(|_| self.subscribed) {
            Some(outbox) => limit.min(outbox.live_capacity(self.info.id)),
            None => limit,
        }
    }

    pub(super) fn read_step(&mut self, outbox: Option<&Outbox>) -> IoProgress {
        let limit = self.read_limit(outbox);
        if limit == 0 {
            return IoProgress::Ready;
        }
        self.sample_screen_echo(outbox);
        let Some(process) = self.process.as_ref() else {
            return IoProgress::Ready;
        };
        let mut buffer = [0; IO_CHUNK];
        let len = match process.read_output(&mut buffer[..limit]) {
            Ok(0) => {
                self.finish_output(outbox);
                return IoProgress::Ready;
            }
            Ok(len) => len,
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                #[cfg(unix)]
                if matches!(self.output, Output::Finishing(_)) {
                    self.finish_output(outbox);
                }
                return IoProgress::Blocked;
            }
            Err(error) if error.kind() == io::ErrorKind::Interrupted => return IoProgress::Ready,
            Err(error) => {
                self.mark_unknown(error.to_string(), outbox);
                return IoProgress::Ready;
            }
        };
        self.sample_screen_echo(outbox);
        let bytes = &buffer[..len];
        let offset = match self.tail.append(bytes) {
            Ok(offset) => offset,
            Err(error) => {
                self.mark_unknown(error.to_string(), outbox);
                return IoProgress::Ready;
            }
        };
        self.info.raw_offset = self.tail.end;
        if let Some(outbox) = outbox.filter(|_| self.subscribed) {
            let frame = HolderFrame::Output {
                term: self.info.id,
                offset,
                bytes: bytes.to_vec(),
                screen_eligible: self.screen_eligible,
            };
            if !outbox.push(
                frame,
                Charge::Live {
                    term: self.info.id,
                    bytes: len,
                },
            ) {
                // A closing connection may lose the frame. The raw tail already contains it.
                outbox.close(CloseMode::DiscardData);
            }
        }
        #[cfg(unix)]
        if let Output::Finishing(remaining) = &mut self.output {
            *remaining -= len;
            if *remaining == 0 {
                self.finish_output(outbox);
            }
        }
        IoProgress::Ready
    }

    pub(super) fn refresh(&mut self, outbox: Option<&Outbox>) {
        if self.exit.is_some() {
            #[cfg(unix)]
            if matches!(self.output, Output::Finishing(_)) {
                self.read_step(outbox);
            }
            #[cfg(windows)]
            if let Output::ClosingConpty(deadline) = self.output
                && Instant::now() >= deadline
            {
                self.exit.as_mut().expect("terminal exit").output_discarded = true;
                self.finish_output(outbox);
            }
            return;
        }
        let Some(process) = self.process.as_mut() else {
            return;
        };
        match process.try_wait() {
            Ok(Some(exit)) => self.begin_exit(exit, outbox),
            Ok(None) => {
                if self.poll_modes() {
                    self.publish(outbox);
                }
                self.escalate_kill();
            }
            Err(error) => self.mark_unknown(error.to_string(), outbox),
        }
    }

    pub(super) fn mark_unknown(&mut self, message: String, outbox: Option<&Outbox>) {
        self.screen_eligible = false;
        self.cancel_writes(CancelReason::ProcessExited);
        if let Some(kill) = self.kill.take() {
            kill.request.reply(Err(Reject::Process(message)));
        }
        if let Some(process) = self.process.take() {
            tokio::task::spawn_blocking(move || drop(process));
        }
        self.output = Output::Closed;
        self.info.state = TermState::Unknown;
        self.publish(outbox);
    }

    fn escalate_kill(&mut self) {
        let Some(kill) = &mut self.kill else { return };
        let Some(deadline) = kill.deadline else {
            return;
        };
        if Instant::now() < deadline {
            return;
        }
        kill.deadline = None;
        if let Err(error) = self.signal(ProcessSignal::Kill) {
            self.kill.take().unwrap().request.reply(Err(error));
        }
    }

    fn poll_modes(&mut self) -> bool {
        let Some(process) = &self.process else {
            return false;
        };
        let (echo_enabled, foreground_pgid) = observed_modes(process);
        self.screen_eligible &= echo_enabled;
        if !echo_enabled && self.info.echo_enabled {
            self.cancel_writes(CancelReason::SecretInput);
        }
        let changed =
            self.info.echo_enabled != echo_enabled || self.info.foreground_pgid != foreground_pgid;
        self.info.echo_enabled = echo_enabled;
        self.info.foreground_pgid = foreground_pgid;
        changed
    }

    fn begin_exit(&mut self, exit: ProcessExit, outbox: Option<&Outbox>) {
        self.exit = Some(exit);
        self.cancel_writes(CancelReason::ProcessExited);
        #[cfg(unix)]
        if let Some(kill) = self.kill.take() {
            kill.request.reply(Ok(Reply::Killed(TerminationReceipt {
                exit,
                descendants: DescendantStatus::Unconfirmed,
            })));
        }
        #[cfg(windows)]
        if let Some(process) = self.process.as_mut() {
            // Close on a separate worker and keep driving the output end. The
            // leader can exit before its Job descendants or ConPTY's final VT output.
            if !matches!(process.active_processes(), Ok(0)) {
                let _ = process.terminate_tree(1);
            }
            process.close_console();
        }
        if matches!(self.output, Output::Closed) {
            self.finish_output(outbox);
            return;
        }
        #[cfg(unix)]
        {
            // Drain bytes already available at reap. Detached descendants cannot keep the holder alive.
            let pending = self
                .process
                .as_ref()
                .and_then(|process| process.pending_output_len().ok());
            self.output = Output::Finishing(pending.unwrap_or(0).saturating_add(IO_CHUNK));
            self.read_step(outbox);
        }
        #[cfg(windows)]
        {
            self.output = Output::ClosingConpty(Instant::now() + Duration::from_secs(2));
        }
    }

    fn finish_output(&mut self, outbox: Option<&Outbox>) {
        self.output = Output::Closed;
        if let Some(exit) = self.exit {
            self.sample_screen_echo(outbox);
            self.screen_eligible &= !exit.output_discarded;
            #[cfg(unix)]
            {
                self.process = None;
            }
            #[cfg(windows)]
            if let Some(process) = self.process.take() {
                if let Some(kill) = self.kill.take() {
                    let descendants = if matches!(process.active_processes(), Ok(0)) {
                        DescendantStatus::JobEmpty
                    } else {
                        DescendantStatus::Unconfirmed
                    };
                    kill.request
                        .reply(Ok(Reply::Killed(TerminationReceipt { exit, descendants })));
                }
                tokio::task::spawn_blocking(move || drop(process));
            }
            self.info.state = TermState::Exited(exit);
            self.publish(outbox);
        }
    }

    // ECHO is sampled at output and capture boundaries, as well as by poll_modes.
    // Unix termios has no portable notification for transitions between those samples.
    fn sample_screen_echo(&mut self, outbox: Option<&Outbox>) {
        if self.screen_eligible
            && let Some(process) = &self.process
            && !observed_modes(process).0
        {
            self.screen_eligible = false;
            self.publish(outbox);
        }
    }

    pub(super) fn publish(&self, outbox: Option<&Outbox>) {
        if let Some(outbox) = outbox.filter(|_| self.subscribed)
            && !outbox.push(
                HolderFrame::State {
                    info: self.info.clone(),
                    screen_eligible: self.screen_eligible,
                },
                Charge::Control,
            )
        {
            outbox.close(CloseMode::DiscardData);
        }
    }
}

#[cfg(unix)]
fn observed_modes(process: &PtyProcess) -> (bool, Option<i32>) {
    (
        process.echo_enabled().unwrap_or(false),
        process.foreground_pgid().ok().filter(|group| *group > 0),
    )
}

#[cfg(windows)]
fn observed_modes(_: &PtyProcess) -> (bool, Option<i32>) {
    // ConPTY exposes neither the hosted application's current ECHO state
    // nor a POSIX foreground group. Unknown ECHO fails closed for injection
    // and settled observation, while authoritative controller keys still work.
    (false, None)
}

pub(super) fn reply_write(request: &Request, write_id: u64, outcome: SendOutcome) {
    request.reply(Ok(Reply::Write { write_id, outcome }));
}

fn process_error(error: impl ToString) -> Reject {
    Reject::Process(error.to_string())
}
