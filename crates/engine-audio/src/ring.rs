//! A lock-free single-producer / single-consumer ring buffer of `f32` samples.
//!
//! This is the hand-off between the decoding side (which may block, allocate
//! and take locks) and the real-time audio callback (which must do none of
//! those). The callback only ever performs atomic loads and stores here, so a
//! slow decoder can never stall the sound card: at worst the callback finds the
//! ring empty and plays silence.
//!
//! # Why the storage is `AtomicU32`
//!
//! The classic implementation keeps samples in an `UnsafeCell<[f32]>` and
//! relies on the head/tail protocol to guarantee that producer and consumer
//! never touch the same slot at once. That is correct, but it needs `unsafe`.
//! Storing each sample's bit pattern in an [`AtomicU32`] and accessing it with
//! `Relaxed` ordering gives the same machine code on x86-64 and AArch64 (an
//! ordinary 32-bit load/store) while keeping the whole module in safe Rust.
//! Ordering between the sample data and the indices comes from the
//! `Release` store / `Acquire` load pairs on `head` and `tail`.
//!
//! # Index protocol
//!
//! `tail` counts samples ever written and is stored only by the producer,
//! `head` counts samples ever read and is stored only by the consumer. Both
//! grow without bound (wrapping at `usize::MAX`, which never happens in
//! practice and is handled by `wrapping_sub` anyway); the slot of a sample is
//! `index & mask`. `tail - head` is the fill level.

use std::sync::Arc;
use std::sync::atomic::{AtomicU32, AtomicUsize, Ordering};

/// Pads a value to its own cache line so that the producer's and consumer's
/// indices do not bounce the same line between CPU cores ("false sharing").
#[derive(Debug, Default)]
#[repr(align(128))]
struct CachePadded<T>(T);

#[derive(Debug)]
struct Shared {
    head: CachePadded<AtomicUsize>,
    tail: CachePadded<AtomicUsize>,
    slots: Box<[AtomicU32]>,
    mask: usize,
}

/// Creates a ring that holds at least `min_capacity` samples (rounded up to a
/// power of two, minimum 2).
///
/// Capacity is counted in *samples*, not frames: a stereo ring of 9600
/// samples holds 4800 frames (100 ms at 48 kHz).
pub fn sample_ring(min_capacity: usize) -> (RingProducer, RingConsumer) {
    let capacity = min_capacity.max(2).next_power_of_two();
    let slots: Box<[AtomicU32]> = (0..capacity).map(|_| AtomicU32::new(0)).collect();
    let shared = Arc::new(Shared {
        head: CachePadded(AtomicUsize::new(0)),
        tail: CachePadded(AtomicUsize::new(0)),
        slots,
        mask: capacity - 1,
    });
    (
        RingProducer {
            shared: Arc::clone(&shared),
            tail: 0,
        },
        RingConsumer { shared, head: 0 },
    )
}

/// The writing half. Owned by exactly one thread at a time (it is `Send`, not `Clone`).
#[derive(Debug)]
pub struct RingProducer {
    shared: Arc<Shared>,
    /// Private copy of `shared.tail`: only this half ever stores it.
    tail: usize,
}

impl RingProducer {
    pub fn capacity(&self) -> usize {
        self.shared.slots.len()
    }

    /// Samples that can be written right now without overwriting unread data.
    pub fn free(&self) -> usize {
        let head = self.shared.head.0.load(Ordering::Acquire);
        self.capacity() - self.tail.wrapping_sub(head)
    }

    /// Total number of samples ever written. Used to mark positions in the
    /// stream, e.g. "discard everything written before this point".
    pub fn written(&self) -> usize {
        self.tail
    }

    /// Writes as many samples from `data` as fit and returns how many were written.
    /// Never blocks.
    pub fn push(&mut self, data: &[f32]) -> usize {
        let n = data.len().min(self.free());
        let shared = &*self.shared;
        for (i, &s) in data[..n].iter().enumerate() {
            let slot = self.tail.wrapping_add(i) & shared.mask;
            shared.slots[slot].store(s.to_bits(), Ordering::Relaxed);
        }
        self.tail = self.tail.wrapping_add(n);
        // Release: the sample stores above become visible to a consumer that
        // observes the new tail with Acquire.
        shared.tail.0.store(self.tail, Ordering::Release);
        n
    }
}

/// The reading half, normally moved into the audio callback.
#[derive(Debug)]
pub struct RingConsumer {
    shared: Arc<Shared>,
    /// Private copy of `shared.head`: only this half ever stores it.
    head: usize,
}

impl RingConsumer {
    pub fn capacity(&self) -> usize {
        self.shared.slots.len()
    }

    /// Samples available for reading.
    pub fn available(&self) -> usize {
        let tail = self.shared.tail.0.load(Ordering::Acquire);
        tail.wrapping_sub(self.head)
    }

    /// Total number of samples ever consumed (read or skipped).
    pub fn consumed(&self) -> usize {
        self.head
    }

    /// Reads up to `out.len()` samples and returns how many were read. Never blocks.
    pub fn pop(&mut self, out: &mut [f32]) -> usize {
        let n = out.len().min(self.available());
        let shared = &*self.shared;
        for (i, o) in out[..n].iter_mut().enumerate() {
            let slot = self.head.wrapping_add(i) & shared.mask;
            *o = f32::from_bits(shared.slots[slot].load(Ordering::Relaxed));
        }
        self.advance(n);
        n
    }

    /// Discards up to `n` samples without reading them; returns how many were discarded.
    pub fn skip(&mut self, n: usize) -> usize {
        let n = n.min(self.available());
        self.advance(n);
        n
    }

    /// Discards every sample written before the producer's position `mark`
    /// (a value of [`RingProducer::written`]). Samples written after `mark`
    /// are kept. Returns how many samples were discarded.
    pub fn skip_to(&mut self, mark: usize) -> usize {
        // A mark behind the read position (already consumed) gives a huge
        // wrapping difference; treat it as "nothing to skip".
        let behind = mark.wrapping_sub(self.head);
        if behind > self.capacity() {
            return 0;
        }
        self.skip(behind)
    }

    fn advance(&mut self, n: usize) {
        self.head = self.head.wrapping_add(n);
        // Release: our loads of the slots happen before the producer may
        // reuse them (it observes the new head with Acquire).
        self.shared.head.0.store(self.head, Ordering::Release);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn capacity_rounds_up() {
        let (p, c) = sample_ring(1000);
        assert_eq!(p.capacity(), 1024);
        assert_eq!(c.capacity(), 1024);
        assert_eq!(p.free(), 1024);
        assert_eq!(c.available(), 0);
    }

    #[test]
    fn push_pop_wraps_around() {
        let (mut p, mut c) = sample_ring(8);
        let mut out = [0.0f32; 8];
        let mut next = 0.0f32;
        let mut expect = 0.0f32;
        for _ in 0..50 {
            let data: Vec<f32> = (0..5).map(|i| next + i as f32).collect();
            let w = p.push(&data);
            next += w as f32;
            let r = c.pop(&mut out[..3]);
            for &s in &out[..r] {
                assert_eq!(s, expect);
                expect += 1.0;
            }
        }
        assert!(p.free() + c.available() == 8);
    }

    #[test]
    fn push_never_overwrites() {
        let (mut p, mut c) = sample_ring(4);
        assert_eq!(p.push(&[1.0, 2.0, 3.0, 4.0, 5.0]), 4);
        assert_eq!(p.push(&[6.0]), 0);
        let mut out = [0.0; 4];
        assert_eq!(c.pop(&mut out), 4);
        assert_eq!(out, [1.0, 2.0, 3.0, 4.0]);
    }

    #[test]
    fn skip_to_mark_keeps_newer_samples() {
        let (mut p, mut c) = sample_ring(16);
        p.push(&[1.0; 6]);
        let mark = p.written();
        p.push(&[2.0; 3]);
        assert_eq!(c.skip_to(mark), 6);
        let mut out = [0.0; 8];
        assert_eq!(c.pop(&mut out), 3);
        assert_eq!(&out[..3], &[2.0; 3]);
        // A stale mark is a no-op.
        assert_eq!(c.skip_to(mark), 0);
    }

    #[test]
    fn concurrent_stream_is_lossless_and_ordered() {
        const TOTAL: usize = 1_000_000;
        let (mut p, mut c) = sample_ring(512);
        let writer = std::thread::spawn(move || {
            let mut n = 0usize;
            let mut chunk = Vec::with_capacity(97);
            while n < TOTAL {
                chunk.clear();
                chunk.extend((n..(n + 97).min(TOTAL)).map(|v| v as f32));
                let mut off = 0;
                while off < chunk.len() {
                    off += p.push(&chunk[off..]);
                    std::hint::spin_loop();
                }
                n += chunk.len();
            }
        });
        let mut got = 0usize;
        let mut buf = [0.0f32; 61];
        while got < TOTAL {
            let r = c.pop(&mut buf);
            for &s in &buf[..r] {
                // f32 represents every integer below 2^24 exactly.
                assert_eq!(s, (got % (1 << 24)) as f32, "sample {got}");
                got += 1;
            }
            std::hint::spin_loop();
        }
        assert!(writer.join().is_ok());
    }
}
