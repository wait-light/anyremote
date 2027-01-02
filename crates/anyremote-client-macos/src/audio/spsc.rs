//! Lock-free single-producer single-consumer (SPSC) stereo PCM frame ring
//! buffer decoupling CoreAudio realtime callbacks from WSOLA pacing and Opus
//! encoding threads.

use std::{
    cell::UnsafeCell,
    sync::atomic::{AtomicUsize, Ordering},
};

/// Power-of-two capacity: 4096 stereo frames (~85.3 ms at 48 kHz).
pub(super) const SPSC_CAPACITY: usize = 4096;
const SPSC_MASK: usize = SPSC_CAPACITY - 1;

/// Lock-free wait-free SPSC ring of 48 kHz stereo `[left, right]` PCM16 frames.
///
/// Safety invariant:
/// - At most one thread calls [`Self::push_slice`] concurrently.
/// - At most one thread calls [`Self::pop_slice`] concurrently.
/// - [`Self::reset_when_stopped`] is called only while both producer and
///   consumer are quiescent (e.g. while CoreAudio queue is paused/stopped).
pub(super) struct SpscStereoRing {
    buf: Box<[UnsafeCell<[i16; 2]>; SPSC_CAPACITY]>,
    head: AtomicUsize,
    tail: AtomicUsize,
}

// SAFETY: Single-producer / single-consumer protocol enforced by `Acquire`/`Release`
// index atomics guarantees producer and consumer never access the same slot concurrently.
unsafe impl Send for SpscStereoRing {}
// SAFETY: Shared across exactly one producer thread and one consumer thread.
unsafe impl Sync for SpscStereoRing {}

impl SpscStereoRing {
    pub(super) fn new() -> Self {
        let mut vec = Vec::with_capacity(SPSC_CAPACITY);
        for _ in 0..SPSC_CAPACITY {
            vec.push(UnsafeCell::new([0i16; 2]));
        }
        let buf: Box<[UnsafeCell<[i16; 2]>; SPSC_CAPACITY]> = vec
            .into_boxed_slice()
            .try_into()
            .unwrap_or_else(|_| unreachable!("exact SPSC_CAPACITY"));
        Self {
            buf,
            head: AtomicUsize::new(0),
            tail: AtomicUsize::new(0),
        }
    }

    pub(super) fn len(&self) -> usize {
        let tail = self.tail.load(Ordering::Acquire);
        let head = self.head.load(Ordering::Acquire);
        tail.wrapping_sub(head)
    }

    /// Producer-side non-blocking push. Returns number of frames written.
    pub(super) fn push_slice(&self, src: &[[i16; 2]]) -> usize {
        let tail = self.tail.load(Ordering::Relaxed);
        let head = self.head.load(Ordering::Acquire);
        let used = tail.wrapping_sub(head);
        let free = SPSC_CAPACITY.saturating_sub(used);
        let count = src.len().min(free);
        for (i, &frame) in src.iter().take(count).enumerate() {
            let slot = tail.wrapping_add(i) & SPSC_MASK;
            // SAFETY: Slot is strictly in `[tail, head + SPSC_CAPACITY)` so the
            // consumer cannot read it until `tail` advances with `Release`.
            unsafe {
                *self.buf[slot].get() = frame;
            }
        }
        if count > 0 {
            self.tail.store(tail.wrapping_add(count), Ordering::Release);
        }
        count
    }

    /// Consumer-side non-blocking pop. Returns number of frames read.
    pub(super) fn pop_slice(&self, dst: &mut [[i16; 2]]) -> usize {
        let head = self.head.load(Ordering::Relaxed);
        let tail = self.tail.load(Ordering::Acquire);
        let avail = tail.wrapping_sub(head);
        let count = dst.len().min(avail);
        for (i, out) in dst.iter_mut().take(count).enumerate() {
            let slot = head.wrapping_add(i) & SPSC_MASK;
            // SAFETY: Slot is strictly in `[head, tail)` so the producer will
            // not overwrite it until `head` advances with `Release`.
            *out = unsafe { *self.buf[slot].get() };
        }
        if count > 0 {
            self.head.store(head.wrapping_add(count), Ordering::Release);
        }
        count
    }

    /// Discards all buffered frames while the consumer is quiescent (paused/stopped).
    pub(super) fn reset_when_stopped(&self) {
        let tail = self.tail.load(Ordering::Acquire);
        self.head.store(tail, Ordering::Release);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    #[test]
    fn spsc_ring_preserves_order_across_wraparound_and_threads() {
        let ring = Arc::new(SpscStereoRing::new());
        let prod = ring.clone();
        let total = SPSC_CAPACITY * 5 + 317;

        let handle = std::thread::spawn(move || {
            let mut sent = 0usize;
            while sent < total {
                let batch = (total - sent).min(480);
                let chunk: Vec<[i16; 2]> = (sent..sent + batch)
                    .map(|i| [(i & 0x7FFF) as i16, -((i & 0x7FFF) as i16)])
                    .collect();
                let mut offset = 0;
                while offset < chunk.len() {
                    let n = prod.push_slice(&chunk[offset..]);
                    if n == 0 {
                        std::thread::yield_now();
                    } else {
                        offset += n;
                    }
                }
                sent += batch;
            }
        });

        let mut received = 0usize;
        let mut buf = [[0i16; 2]; 192];
        while received < total {
            let n = ring.pop_slice(&mut buf);
            if n == 0 {
                std::thread::yield_now();
                continue;
            }
            for &frame in &buf[..n] {
                let expected = [(received & 0x7FFF) as i16, -((received & 0x7FFF) as i16)];
                assert_eq!(frame, expected, "mismatch at frame {received}");
                received += 1;
            }
        }
        handle.join().unwrap();
        assert_eq!(ring.len(), 0);
    }
}
