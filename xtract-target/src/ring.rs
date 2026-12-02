//! Single-producer, single-consumer byte ring for interrupt handlers.
//!
//! Uses only atomic loads and stores, which ARMv6-M has (it has no
//! compare-and-swap). Producers (the sampling interrupt and event calls from
//! any context) take turns by pushing with interrupts disabled, so there is
//! one producer at a time. The consumer (the UART interrupt) runs without a
//! lock, and a producer may preempt it.

use core::cell::UnsafeCell;
use core::sync::atomic::{AtomicUsize, Ordering};

pub struct Ring<const N: usize> {
    buf: UnsafeCell<[u8; N]>,
    /// Bytes ever written. Only the producer stores it.
    head: AtomicUsize,
    /// Bytes ever read. Only the consumer stores it.
    tail: AtomicUsize,
}

// SAFETY: the producer writes only slots between `head` and `tail + N`, the
// consumer reads only slots between `tail` and `head`, and each publishes its
// index with release ordering after touching the slots.
unsafe impl<const N: usize> Sync for Ring<N> {}

impl<const N: usize> Ring<N> {
    const MASK: usize = {
        assert!(N.is_power_of_two());
        N - 1
    };

    pub const fn new() -> Self {
        Self {
            buf: UnsafeCell::new([0; N]),
            head: AtomicUsize::new(0),
            tail: AtomicUsize::new(0),
        }
    }

    /// Append all of `bytes`, or nothing if they don't fit. Producer only.
    pub fn push(&self, bytes: &[u8]) -> bool {
        let head = self.head.load(Ordering::Relaxed);
        let tail = self.tail.load(Ordering::Acquire);
        if N - head.wrapping_sub(tail) < bytes.len() {
            return false;
        }
        let buf = self.buf.get().cast::<u8>();
        for (i, &byte) in bytes.iter().enumerate() {
            // SAFETY: the slot is free (between head and tail + N), so the
            // consumer isn't reading it.
            unsafe { buf.add(head.wrapping_add(i) & Self::MASK).write(byte) };
        }
        self.head
            .store(head.wrapping_add(bytes.len()), Ordering::Release);
        true
    }

    /// Take the oldest byte. Consumer only.
    pub fn pop(&self) -> Option<u8> {
        let tail = self.tail.load(Ordering::Relaxed);
        if self.head.load(Ordering::Acquire) == tail {
            return None;
        }
        // SAFETY: the slot holds a published byte the producer won't touch
        // until `tail` moves past it.
        let byte = unsafe { self.buf.get().cast::<u8>().add(tail & Self::MASK).read() };
        self.tail.store(tail.wrapping_add(1), Ordering::Release);
        Some(byte)
    }

    pub fn is_empty(&self) -> bool {
        self.head.load(Ordering::Acquire) == self.tail.load(Ordering::Relaxed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn push_is_all_or_nothing_and_wraps() {
        let ring = Ring::<8>::new();
        assert!(ring.push(&[1, 2, 3, 4, 5]));
        assert!(!ring.push(&[6, 7, 8, 9]), "only 3 bytes free");
        assert!(ring.push(&[6, 7, 8]));
        assert_eq!(ring.pop(), Some(1));
        assert_eq!(ring.pop(), Some(2));
        assert!(ring.push(&[9, 10]), "wraps around the end");
        let rest: [Option<u8>; 9] = core::array::from_fn(|_| ring.pop());
        let expected = [3, 4, 5, 6, 7, 8, 9, 10];
        assert_eq!(rest[..8], expected.map(Some));
        assert_eq!(rest[8], None);
        assert!(ring.is_empty());
    }
}
