use std::collections::VecDeque;
use std::io;
use std::sync::{Arc, Mutex};

use tokio::io::AsyncWrite;
use tokio::sync::{Notify, watch};

use crate::protocol::{HolderFrame, OUTPUT_QUEUE_BYTES, Reject, Reply, write_frame};

const DATA_FRAMES: usize = 2048;
const CONTROL_FRAMES: usize = 256;

#[derive(Clone, Copy)]
pub(super) enum Charge {
    Control,
    Data(usize),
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
    closed: bool,
}

impl Queue {
    fn release(&mut self, charge: Charge) {
        match charge {
            Charge::Control => self.control_frames -= 1,
            Charge::Data(bytes) => {
                self.data_bytes -= bytes;
                self.data_frames -= 1;
            }
        }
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
        if queue.closed {
            return false;
        }
        match charge {
            Charge::Control if queue.control_frames < CONTROL_FRAMES => queue.control_frames += 1,
            Charge::Data(bytes)
                if bytes <= OUTPUT_QUEUE_BYTES - queue.data_bytes
                    && queue.data_frames < DATA_FRAMES =>
            {
                queue.data_frames += 1;
                queue.data_bytes += bytes;
            }
            _ => return false,
        }
        queue.entries.push_back(Entry { frame, charge });
        self.ready.notify_one();
        true
    }

    pub(super) fn data_capacity(&self) -> usize {
        let queue = self.queue.lock().unwrap();
        if queue.closed || queue.data_frames == DATA_FRAMES {
            return 0;
        }
        OUTPUT_QUEUE_BYTES - queue.data_bytes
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
            self.queue.lock().unwrap().release(entry.charge);
            if matches!(entry.charge, Charge::Data(_)) {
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
