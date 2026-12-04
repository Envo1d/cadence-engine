//! Bounded blocking queues between the pipeline threads.
//!
//! Both queues apply **backpressure**: a producer that gets ahead blocks
//! until the consumer catches up, so memory use is bounded no matter how
//! fast the demuxer or decoder runs. Every blocking wait also watches two
//! conditions so a thread can never get stuck in it:
//!
//! * the pipeline is shutting down (`stop`);
//! * a seek happened (the item being pushed belongs to an old *generation*
//!   and is no longer wanted).
//!
//! Waits use a short timeout as a safety net, but wake-ups normally come
//! from `notify_all` on push, pop, clear and shutdown.

use std::collections::VecDeque;
use std::sync::atomic::Ordering;
use std::sync::{Condvar, Mutex, MutexGuard};
use std::time::Duration;

use engine_media::Packet;
use engine_video::VideoFrame;

use crate::Shared;

const WAIT: Duration = Duration::from_millis(50);

/// What flows from the demux thread to a decode thread.
#[derive(Debug)]
pub(crate) enum Item {
    Packet {
        generation: u64,
        packet: Packet,
    },
    /// A seek happened: drop decoder state, resume at `target`.
    Flush {
        generation: u64,
        target: Duration,
    },
    /// End of file for this generation.
    Eof {
        generation: u64,
    },
}

impl Item {
    pub(crate) fn generation(&self) -> u64 {
        match self {
            Self::Packet { generation, .. }
            | Self::Flush { generation, .. }
            | Self::Eof { generation } => *generation,
        }
    }
}

pub(crate) fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    // A poisoned lock means another pipeline thread panicked while holding
    // it. The data (a queue) is still structurally valid, so keep going
    // rather than cascading the panic.
    m.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

#[derive(Debug)]
pub(crate) struct PacketQueue {
    items: Mutex<VecDeque<Item>>,
    changed: Condvar,
    capacity: usize,
}

impl PacketQueue {
    pub(crate) fn new(capacity: usize) -> Self {
        Self {
            items: Mutex::new(VecDeque::new()),
            changed: Condvar::new(),
            capacity: capacity.max(1),
        }
    }

    /// Blocks while full. Returns `false` (dropping the item) if the
    /// pipeline stops or the item's generation becomes stale meanwhile.
    pub(crate) fn push(&self, item: Item, shared: &Shared) -> bool {
        let mut q = lock(&self.items);
        loop {
            if shared.stop.load(Ordering::Acquire)
                || item.generation() < shared.generation.load(Ordering::Acquire)
            {
                return false;
            }
            // Control items always go in, so a seek or EOF is never lost.
            if q.len() < self.capacity || !matches!(item, Item::Packet { .. }) {
                q.push_back(item);
                self.changed.notify_all();
                return true;
            }
            q = self
                .changed
                .wait_timeout(q, WAIT)
                .map_or_else(|e| e.into_inner().0, |r| r.0);
        }
    }

    /// Blocks while empty. `None` once the pipeline stops.
    pub(crate) fn pop(&self, shared: &Shared) -> Option<Item> {
        let mut q = lock(&self.items);
        loop {
            if shared.stop.load(Ordering::Acquire) {
                return None;
            }
            if let Some(item) = q.pop_front() {
                self.changed.notify_all();
                return Some(item);
            }
            q = self
                .changed
                .wait_timeout(q, WAIT)
                .map_or_else(|e| e.into_inner().0, |r| r.0);
        }
    }

    pub(crate) fn clear(&self) {
        lock(&self.items).clear();
        self.changed.notify_all();
    }

    pub(crate) fn wake(&self) {
        self.changed.notify_all();
    }
}

/// Decoded video frames waiting for presentation, in presentation order.
#[derive(Debug)]
pub(crate) struct FrameQueue {
    frames: Mutex<VecDeque<(u64, VideoFrame)>>,
    changed: Condvar,
    capacity: usize,
}

impl FrameQueue {
    pub(crate) fn new(capacity: usize) -> Self {
        Self {
            frames: Mutex::new(VecDeque::new()),
            changed: Condvar::new(),
            capacity: capacity.max(1),
        }
    }

    /// Blocks while full; `false` if the frame became stale or the pipeline stopped.
    pub(crate) fn push(&self, generation: u64, frame: VideoFrame, shared: &Shared) -> bool {
        let mut q = lock(&self.frames);
        loop {
            if shared.stop.load(Ordering::Acquire)
                || generation < shared.generation.load(Ordering::Acquire)
            {
                return false;
            }
            if q.len() < self.capacity {
                let was_empty = q.is_empty();
                q.push_back((generation, frame));
                self.changed.notify_all();
                drop(q);
                // The consumer may be idle waiting for a picture (after open
                // or a seek, or after an underrun); a full queue it drains on
                // its own schedule.
                if was_empty {
                    shared.wake.wake();
                }
                return true;
            }
            q = self
                .changed
                .wait_timeout(q, WAIT)
                .map_or_else(|e| e.into_inner().0, |r| r.0);
        }
    }

    /// Runs `f` on the queue with stale frames removed, then wakes the producer.
    pub(crate) fn with_current<R>(
        &self,
        generation: u64,
        f: impl FnOnce(&mut VecDeque<(u64, VideoFrame)>) -> R,
    ) -> R {
        let mut q = lock(&self.frames);
        while q.front().is_some_and(|(g, _)| *g < generation) {
            q.pop_front();
        }
        let r = f(&mut q);
        self.changed.notify_all();
        r
    }

    pub(crate) fn clear(&self) {
        lock(&self.frames).clear();
        self.changed.notify_all();
    }

    pub(crate) fn wake(&self) {
        self.changed.notify_all();
    }
}
