use std::collections::{BTreeMap, VecDeque};
use std::io;
use std::sync::{Arc, Mutex};

use tokio::io::AsyncWrite;
use tokio::sync::{Notify, watch};

use crate::protocol::{HolderFrame, OUTPUT_QUEUE_BYTES, Reject, Reply, TermId, write_frame};

const DATA_FRAMES: usize = 2048;
const CONTROL_FRAMES: usize = 256;
// A single flood cannot occupy the whole transport while other PTYs need it.
const LIVE_BYTES_PER_TERM: usize = 128 * 1024;
const LIVE_FRAMES_PER_TERM: usize = 32;

#[derive(Clone, Copy)]
pub(super) enum Charge {
    Control,
    Replay(usize),
    Live { term: TermId, bytes: usize },
}

#[derive(Clone, Copy)]
pub(super) enum CloseMode {
    Drain,
    DiscardData,
}

struct Entry {
    frame: HolderFrame,
    charge: Charge,
}

#[derive(Default)]
struct Queue {
    entries: VecDeque<Entry>,
    data_bytes: usize,
    data_frames: usize,
    control_frames: usize,
    live: BTreeMap<TermId, LiveCharge>,
    closed: bool,
}

#[derive(Default)]
struct LiveCharge {
    bytes: usize,
    frames: usize,
}

impl Queue {
    fn data_capacity(&self) -> usize {
        if self.closed || self.data_frames == DATA_FRAMES {
            return 0;
        }
        OUTPUT_QUEUE_BYTES - self.data_bytes
    }

    fn live_capacity(&self, term: TermId) -> usize {
        let per_term = match self.live.get(&term) {
            Some(live) if live.frames < LIVE_FRAMES_PER_TERM => LIVE_BYTES_PER_TERM - live.bytes,
            Some(_) => 0,
            None => LIVE_BYTES_PER_TERM,
        };
        self.data_capacity().min(per_term)
    }

    fn reserve(&mut self, charge: Charge) -> bool {
        match charge {
            Charge::Control if self.control_frames < CONTROL_FRAMES => self.control_frames += 1,
            Charge::Replay(bytes) if bytes <= self.data_capacity() => {
                self.data_frames += 1;
                self.data_bytes += bytes;
            }
            Charge::Live { term, bytes } if bytes <= self.live_capacity(term) => {
                self.data_frames += 1;
                self.data_bytes += bytes;
                let live = self.live.entry(term).or_default();
                live.bytes += bytes;
                live.frames += 1;
            }
            _ => return false,
        }
        true
    }

    fn release(&mut self, charge: Charge) -> bool {
        let data_was_full = self.data_capacity() == 0;
        let mut live_ready = false;
        match charge {
            Charge::Control => self.control_frames -= 1,
            Charge::Replay(bytes) => {
                self.data_bytes -= bytes;
                self.data_frames -= 1;
            }
            Charge::Live { term, bytes } => {
                let live_was_full = self.live_capacity(term) == 0;
                self.data_bytes -= bytes;
                self.data_frames -= 1;
                let live = self.live.get_mut(&term).expect("charged live output");
                live.bytes -= bytes;
                live.frames -= 1;
                if live.frames == 0 {
                    self.live.remove(&term);
                }
                live_ready = live_was_full && self.live_capacity(term) != 0;
            }
        }
        live_ready || (data_was_full && self.data_capacity() != 0)
    }
}

pub(super) struct Outbox {
    queue: Mutex<Queue>,
    ready: Notify,
    activity: Arc<Notify>,
    closed: watch::Sender<bool>,
}

impl Outbox {
    pub(super) fn new(activity: Arc<Notify>) -> Self {
        Self {
            queue: Mutex::default(),
            ready: Notify::new(),
            activity,
            closed: watch::channel(false).0,
        }
    }

    pub(super) fn push(&self, frame: HolderFrame, charge: Charge) -> bool {
        let mut queue = self.queue.lock().unwrap();
        if queue.closed || !queue.reserve(charge) {
            return false;
        }
        queue.entries.push_back(Entry { frame, charge });
        self.ready.notify_one();
        true
    }

    pub(super) fn live_capacity(&self, term: TermId) -> usize {
        self.queue.lock().unwrap().live_capacity(term)
    }

    pub(super) fn close(&self, mode: CloseMode) {
        let mut queue = self.queue.lock().unwrap();
        if queue.closed {
            return;
        }
        queue.closed = true;
        if matches!(mode, CloseMode::DiscardData) {
            let mut kept = VecDeque::new();
            while let Some(entry) = queue.entries.pop_front() {
                if matches!(entry.charge, Charge::Control) {
                    kept.push_back(entry);
                } else {
                    queue.release(entry.charge);
                }
            }
            queue.entries = kept;
        }
        drop(queue);
        self.closed.send_replace(true);
        self.ready.notify_one();
        self.activity.notify_waiters();
    }

    pub(super) async fn closed(&self) {
        let _ = self.closed.subscribe().wait_for(|closed| *closed).await;
    }

    pub(super) fn is_closed(&self) -> bool {
        *self.closed.borrow()
    }

    pub(super) async fn write_to(&self, writer: &mut (impl AsyncWrite + Unpin)) -> io::Result<()> {
        loop {
            let ready = self.ready.notified();
            let entry = {
                let mut queue = self.queue.lock().unwrap();
                if queue.closed && queue.entries.is_empty() {
                    return Ok(());
                }
                queue.entries.pop_front()
            };
            let Some(entry) = entry else {
                ready.await;
                continue;
            };
            write_frame(writer, &entry.frame).await?;
            // A frame in a blocked socket write still occupies its queue budget.
            if self.queue.lock().unwrap().release(entry.charge) {
                self.activity.notify_waiters();
            }
        }
    }
}

#[derive(Clone)]
pub(super) struct Request {
    pub(super) id: u64,
    pub(super) epoch: u64,
    pub(super) outbox: Arc<Outbox>,
}

impl Request {
    pub(super) fn reply(&self, result: Result<Reply, Reject>) {
        if !self.push_reply(result, Charge::Control) {
            self.outbox.close(CloseMode::DiscardData);
        }
    }

    pub(super) fn push_reply(&self, result: Result<Reply, Reject>, charge: Charge) -> bool {
        self.outbox.push(
            HolderFrame::Reply {
                id: self.id,
                result,
            },
            charge,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::RAW_TAIL_BYTES;

    #[test]
    fn live_flood_leaves_capacity_for_other_pty_and_replay() {
        let busy = TermId(1);
        let quiet = TermId(2);
        let mut queue = Queue::default();
        let flood = Charge::Live {
            term: busy,
            bytes: LIVE_BYTES_PER_TERM,
        };
        assert!(queue.reserve(flood));
        assert_eq!(queue.live_capacity(busy), 0);
        assert_eq!(queue.live_capacity(quiet), LIVE_BYTES_PER_TERM);
        assert!(queue.reserve(Charge::Replay(RAW_TAIL_BYTES)));
        assert_eq!(queue.live_capacity(busy), 0);
        assert!(queue.release(flood));
        assert_eq!(queue.live_capacity(busy), LIVE_BYTES_PER_TERM);
    }
}
