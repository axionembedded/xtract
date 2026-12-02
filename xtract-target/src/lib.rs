//! Target-side companion to [xtract](https://github.com/axionembedded/xtract):
//! profile and time a Cortex-M without a debug probe, over a UART.
//!
//! Two kinds of data go out, separately or together:
//!
//! - **PC samples.** A periodic interrupt records the PC it interrupted, for
//!   a statistical profile of where time goes.
//! - **Events.** The firmware marks points in time ([`event`]) and spans
//!   ([`begin`] and [`end`]) with an ID, timestamped in core clock cycles.
//!
//! Both are encoded into checksummed frames (see [`protocol`]) and queued in
//! a small ring buffer, which the UART's transmit interrupt drains. On the
//! host, `xtract serial --port <tty> --elf <firmware>` decodes the stream
//! into a profile, an event table, and Perfetto, speedscope and JSON-lines
//! exports.
//!
//! The firmware provides the hardware glue, because it owns the clocks,
//! pins and interrupt vectors:
//!
//! 1. A UART with its transmit pin routed and its clock on. [`stm32::Usart`]
//!    drives the STM32 USARTs; call its `on_interrupt` from the UART vector.
//!    Any other UART works through [`tx_pop`] and the `kick` function.
//! 2. A timestamp: a free-running 32-bit counter at the core clock. On
//!    ARMv7-M and later, [`cycle_counter::enable`] starts `DWT_CYCCNT` and
//!    [`cycle_counter::read`] reads it. ARMv6-M has no cycle counter, so the
//!    firmware builds one from a timer. Without a timestamp, events can't be
//!    sent and samples are timed by their sequence numbers.
//! 3. For PC samples, a timer that interrupts every `sample_period` core
//!    cycles. Its vector is defined with [`pc_sampler!`], which records the
//!    stacked PC and then calls a function you give it to acknowledge the
//!    timer.
//! 4. [`start`], before the timer interrupt is enabled and before the first
//!    event.
//!
//! The sampler only sees code it can interrupt, so give the timer a higher
//! priority than every handler you want in the profile; handlers at the same
//! or a higher priority never appear. Give the UART interrupt the lowest
//! priority. Whether the UART's own cost shows up depends on timing: its
//! interrupts are started by the sampler and run from the same clock, so
//! they can fall at fixed offsets from the sampling interrupt and never be
//! caught. In xtract's test firmware they were invisible on an STM32F411 at
//! 16 MHz and 115200 baud, and took 11% of the samples on an STM32L031 at
//! 2.1 MHz.
//!
//! To measure the true overhead, sample the same run from a debug probe
//! (`xtract sample`), which isn't tied to the target's clock. On that
//! STM32F411 at 1000 samples per second, the probe saw 4.6% of the time in
//! the sampler, frame encoding and UART interrupt, while the UART stream
//! itself showed almost none of it.
//!
//! The overhead is one short interrupt per sample, plus encoding one frame
//! every [`protocol::SAMPLES_PER_FRAME`] samples, plus one interrupt per byte
//! sent (about 6 bytes per sample and 13 to 17 per event). Queueing a frame
//! briefly disables interrupts (encoding and copying under 100 bytes), so
//! events can be sent from any context. When the UART can't keep up, whole
//! frames are dropped and the host reports the gap; nothing ever blocks.

#![no_std]
#![deny(missing_docs)]
#![deny(clippy::undocumented_unsafe_blocks)]

pub mod cycle_counter;
pub mod protocol;
mod ring;
pub mod stm32;

use core::cell::UnsafeCell;
use protocol::{
    Event, EventKind, FLAG_TIMESTAMPS, Header, MAX_WIRE, METHOD_PC_SAMPLING, SAMPLES_PER_FRAME,
};

/// Bytes of encoded frames waiting for the UART. Enough for about 80 ms at
/// 1000 samples per second.
pub const BUFFER_SIZE: usize = 512;

/// Frames between repeated headers (about one second at 1000 samples per
/// second).
const HEADER_EVERY: u32 = 128;

static TX: ring::Ring<BUFFER_SIZE> = ring::Ring::new();

/// How the firmware set things up.
#[derive(Debug, Clone, Copy)]
pub struct Config {
    /// Core clock in Hz.
    pub clock_hz: u32,
    /// Core clock cycles between sampling interrupts; 0 if the firmware
    /// doesn't sample.
    pub sample_period: u32,
    /// Reads a free-running 32-bit counter at the core clock, such as
    /// [`cycle_counter::read`]. `None` disables events and sample
    /// timestamps.
    pub timestamp: Option<fn() -> u32>,
}

/// A cell whose contents are accessed only while interrupts are disabled
/// (or before [`start`] returns, when nothing else runs yet), or only from
/// one interrupt that doesn't nest with itself.
struct Exclusive<T>(UnsafeCell<T>);

// SAFETY: see `Exclusive`: there is never more than one accessor at a time.
unsafe impl<T> Sync for Exclusive<T> {}

/// State shared by every producer. Accessed only inside [`critical`].
struct Shared {
    started: bool,
    /// The header, encoded once by [`start`] since it never changes.
    header_wire: [u8; MAX_WIRE],
    header_len: usize,
    kick: fn(),
    timestamp: Option<fn() -> u32>,
    frames_until_header: u32,
    event_seq: u16,
}

static SHARED: Exclusive<Shared> = Exclusive(UnsafeCell::new(Shared {
    started: false,
    header_wire: [0; MAX_WIRE],
    header_len: 0,
    kick: || {},
    timestamp: None,
    frames_until_header: 0,
    event_seq: 0,
}));

/// State of the sampling interrupt. Accessed only from it (and by [`start`]
/// before it is enabled).
struct Sampler {
    batch: [u32; SAMPLES_PER_FRAME],
    count: usize,
    first_seq: u32,
    first_timestamp: u32,
    next_seq: u32,
}

static SAMPLER: Exclusive<Sampler> = Exclusive(UnsafeCell::new(Sampler {
    batch: [0; SAMPLES_PER_FRAME],
    count: 0,
    first_seq: 0,
    first_timestamp: 0,
    next_seq: 0,
}));

/// Run `f` with interrupts disabled, restoring the previous state after.
#[cfg(target_arch = "arm")]
fn critical<R>(f: impl FnOnce(&mut Shared) -> R) -> R {
    let primask: u32;
    // SAFETY: reads PRIMASK and masks interrupts. No `nomem`, so the
    // compiler doesn't move memory accesses across it.
    unsafe {
        core::arch::asm!("mrs {}, PRIMASK", "cpsid i", out(reg) primask, options(nostack, preserves_flags));
    }
    // SAFETY: interrupts are masked, so nothing else can be in here.
    let r = f(unsafe { &mut *SHARED.0.get() });
    if primask & 1 == 0 {
        // SAFETY: interrupts were enabled on entry.
        unsafe { core::arch::asm!("cpsie i", options(nostack, preserves_flags)) };
    }
    r
}

/// Host builds (the unit tests) are single-threaded.
#[cfg(not(target_arch = "arm"))]
fn critical<R>(f: impl FnOnce(&mut Shared) -> R) -> R {
    // SAFETY: single-threaded on the host.
    f(unsafe { &mut *SHARED.0.get() })
}

/// Set things up. `kick` is called after a frame is queued, to start the
/// UART transmitting if it's idle (for [`stm32::Usart`], call its `kick`).
///
/// Call this before the sampling interrupt is enabled and before any
/// [`event`].
pub fn start(config: Config, kick: fn()) {
    // SAFETY: the sampling interrupt isn't running yet.
    let sampler = unsafe { &mut *SAMPLER.0.get() };
    sampler.count = 0;
    sampler.next_seq = 0;
    let header = Header {
        method: METHOD_PC_SAMPLING,
        flags: if config.timestamp.is_some() {
            FLAG_TIMESTAMPS
        } else {
            0
        },
        cpuid: read_cpuid(),
        clock_hz: config.clock_hz,
        sample_period: config.sample_period,
    };
    critical(|shared| {
        shared.header_len = protocol::encode_header(&header, &mut shared.header_wire);
        shared.kick = kick;
        shared.timestamp = config.timestamp;
        shared.frames_until_header = 0;
        shared.event_seq = 0;
        shared.started = true;
    });
}

#[cfg(target_arch = "arm")]
fn read_cpuid() -> u32 {
    // SAFETY: CPUID is an architected, always-readable register.
    unsafe { core::ptr::read_volatile(0xE000_ED00 as *const u32) }
}

#[cfg(not(target_arch = "arm"))]
fn read_cpuid() -> u32 {
    0
}

/// Queue a frame built by `build` (which returns its length, or 0 for no
/// frame), preceded by a header when one is due. Runs with interrupts
/// disabled. Returns false if there was no frame or it didn't fit.
fn queue(build: impl FnOnce(&mut Shared, &mut [u8; MAX_WIRE]) -> usize) -> bool {
    let (queued, kick) = critical(|shared| {
        let mut frame = [0u8; MAX_WIRE];
        let n = build(shared, &mut frame);
        if n == 0 {
            return (false, None);
        }
        if shared.frames_until_header == 0 && TX.push(&shared.header_wire[..shared.header_len]) {
            shared.frames_until_header = HEADER_EVERY;
        }
        let queued = TX.push(&frame[..n]);
        if queued {
            shared.frames_until_header = shared.frames_until_header.saturating_sub(1);
        }
        (queued, Some(shared.kick))
    });
    if let Some(kick) = kick {
        kick();
    }
    queued
}

/// Record one sample. Call only from the sampling interrupt ([`pc_sampler!`]
/// does); it is not reentrant.
pub fn record_pc(pc: u32) {
    // SAFETY: only the sampling interrupt calls this, and it doesn't nest.
    let s = unsafe { &mut *SAMPLER.0.get() };
    if s.count == 0 {
        s.first_seq = s.next_seq;
        s.first_timestamp = critical(|shared| shared.timestamp.map_or(0, |read| read()));
    }
    s.batch[s.count] = pc;
    s.count += 1;
    s.next_seq = s.next_seq.wrapping_add(1);
    if s.count < SAMPLES_PER_FRAME {
        return;
    }
    s.count = 0;
    // A full buffer drops the frame; the host sees the gap in sequence numbers.
    queue(|_, wire| protocol::encode_pc_samples(s.first_seq, s.first_timestamp, &s.batch, wire));
}

/// Record the PC from a stacked exception frame.
///
/// # Safety
///
/// `frame` must point to the exception frame the core stacked on entry to
/// the current exception, and this must be called from the sampling
/// interrupt. [`pc_sampler!`] arranges both.
pub unsafe fn record_frame(frame: *const u32) {
    // SAFETY: the caller guarantees `frame` is a stacked exception frame,
    // whose seventh word is the return address (the interrupted PC).
    record_pc(unsafe { core::ptr::read_volatile(frame.add(6)) });
}

fn send_event(id: u8, kind: EventKind, value: Option<u32>) {
    queue(|shared, wire| {
        let Some(read) = shared.timestamp.filter(|_| shared.started) else {
            return 0;
        };
        let event = Event {
            seq: shared.event_seq,
            timestamp: read(),
            id,
            kind,
            value,
        };
        // Counted even if the frame doesn't fit, so the host sees the gap.
        shared.event_seq = shared.event_seq.wrapping_add(1);
        protocol::encode_event(&event, wire)
    });
}

/// Mark a point in time with an ID and a value. Safe to call from any
/// context, including interrupt handlers. Does nothing before [`start`] or
/// without a timestamp.
pub fn event(id: u8, value: u32) {
    send_event(id, EventKind::Instant, Some(value));
}

/// Start a span with an ID; [`end`] with the same ID finishes it. Spans
/// with different IDs may overlap. Safe to call from any context.
pub fn begin(id: u8) {
    send_event(id, EventKind::Begin, None);
}

/// Finish the span started by the latest [`begin`] with this ID.
pub fn end(id: u8) {
    send_event(id, EventKind::End, None);
}

/// Run `f` inside a span with this ID.
pub fn span<R>(id: u8, f: impl FnOnce() -> R) -> R {
    begin(id);
    let r = f();
    end(id);
    r
}

/// The next byte to send, for a UART transmit interrupt. Call it from one
/// context only.
pub fn tx_pop() -> Option<u8> {
    TX.pop()
}

/// Whether bytes are waiting to be sent.
pub fn tx_pending() -> bool {
    !TX.is_empty()
}

/// Define an interrupt handler that records the interrupted PC and then
/// calls `$ack` (for example, to clear the timer's interrupt flag).
///
/// `$vector` is the handler's symbol: the name your vector table (or PAC)
/// uses for the timer interrupt, such as `TIM2`. The handler is a small
/// assembly trampoline that finds the stacked exception frame on whichever
/// stack was in use, then calls Rust code. It works on ARMv6-M and later.
///
/// ```ignore
/// xtract_target::pc_sampler!(TIM2, || unsafe {
///     core::ptr::write_volatile(0x4000_0010 as *mut u32, 0); // TIM2_SR = 0
/// });
/// ```
#[macro_export]
macro_rules! pc_sampler {
    ($vector:ident, $ack:expr) => {
        const _: () = {
            #[unsafe(export_name = concat!("__xtract_sample_", stringify!($vector)))]
            extern "C" fn sample(frame: *const u32) {
                // SAFETY: called only by the trampoline below, with the
                // exception frame stacked on entry to this interrupt.
                unsafe { $crate::record_frame(frame) };
                ($ack)();
            }
        };

        #[cfg(target_arch = "arm")]
        ::core::arch::global_asm!(
            concat!(".section .text.", stringify!($vector), ",\"ax\",%progbits"),
            concat!(".global ", stringify!($vector)),
            concat!(".type ", stringify!($vector), ",%function"),
            ".thumb_func",
            concat!(stringify!($vector), ":"),
            // EXC_RETURN bit 2 says which stack holds the frame.
            "mov r0, lr",
            "movs r1, #4",
            "tst r0, r1",
            "bne 1f",
            "mrs r0, msp",
            "b 2f",
            "1:",
            "mrs r0, psp",
            "2:",
            // Tail-call with LR still holding EXC_RETURN, so the Rust
            // function's return is the exception return.
            "ldr r1, 3f",
            "movs r2, #1",
            "orrs r1, r2",
            "bx r1",
            ".p2align 2",
            "3:",
            concat!(".word __xtract_sample_", stringify!($vector)),
            concat!(".size ", stringify!($vector), ", . - ", stringify!($vector)),
        );
    };
}

#[cfg(test)]
mod tests {
    use super::*;
    use core::sync::atomic::{AtomicU32, Ordering};
    use protocol::{Frame, decode};

    static NOW: AtomicU32 = AtomicU32::new(0);

    fn now() -> u32 {
        NOW.load(Ordering::Relaxed)
    }

    /// Drain the transmit buffer and decode it, calling `check` on each
    /// frame. Returns the number of frames.
    fn drain(mut check: impl FnMut(Frame<'_>)) -> usize {
        let mut block = [0u8; 2 * MAX_WIRE];
        let (mut len, mut frames) = (0, 0);
        while let Some(byte) = tx_pop() {
            if byte == 0 {
                check(decode(&mut block[..len]).unwrap());
                frames += 1;
                len = 0;
            } else {
                block[len] = byte;
                len += 1;
            }
        }
        frames
    }

    // The only test that touches the global state.
    #[test]
    fn queues_header_samples_and_events() {
        event(9, 9); // before start: ignored
        assert!(!tx_pending());
        start(
            Config {
                clock_hz: 1000,
                sample_period: 10,
                timestamp: Some(now),
            },
            || {},
        );
        NOW.store(500, Ordering::Relaxed);
        begin(1);
        NOW.store(600, Ordering::Relaxed);
        end(1);
        event(2, 77);
        for pc in 0..SAMPLES_PER_FRAME as u32 {
            record_pc(0x0800_0000 + pc);
        }
        let mut kinds = [0u8; 8];
        let n = drain(|frame| match frame {
            Frame::Header(h) => {
                assert!(h.has_timestamps());
                assert_eq!((h.clock_hz, h.sample_period), (1000, 10));
                kinds[0] += 1;
            }
            Frame::Event(e) => {
                let expected = match e.seq {
                    0 => (500, 1, EventKind::Begin, None),
                    1 => (600, 1, EventKind::End, None),
                    2 => (600, 2, EventKind::Instant, Some(77)),
                    _ => panic!("unexpected event {e:?}"),
                };
                assert_eq!((e.timestamp, e.id, e.kind, e.value), expected);
                kinds[1] += 1;
            }
            frame @ Frame::PcSamples { seq, timestamp, .. } => {
                assert_eq!((seq, timestamp), (0, 600));
                assert!(frame.pcs().eq(0x0800_0000..0x0800_0008));
                kinds[2] += 1;
            }
            Frame::Unknown { .. } => panic!(),
        });
        assert_eq!(n, 5);
        assert_eq!(kinds[..3], [1, 3, 1]);

        // Another header after HEADER_EVERY queued frames (one has been
        // queued since the last header).
        let mut headers = 0;
        for _ in 0..HEADER_EVERY {
            event(3, 0);
            drain(|frame| headers += u32::from(matches!(frame, Frame::Header(_))));
        }
        assert_eq!(headers, 1);

        // A full buffer drops events; their sequence numbers show the gap.
        for _ in 0..100 {
            event(4, 0);
        }
        let (mut received, mut last_seq) = (0u16, 0u16);
        drain(|frame| {
            if let Frame::Event(e) = frame {
                received += 1;
                last_seq = e.seq;
            }
        });
        assert!(
            received < 100,
            "{received} events fit in {BUFFER_SIZE} bytes"
        );
        assert_eq!(last_seq, 2 + HEADER_EVERY as u16 + received);
    }
}
