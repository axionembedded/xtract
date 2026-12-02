//! Target-side companion to [xtract](https://github.com/axionembedded/xtract):
//! profile a Cortex-M without a debug probe by streaming PC samples over a
//! UART.
//!
//! A periodic interrupt records the PC it interrupted. The samples are
//! batched into checksummed frames (see [`protocol`]) and queued in a small
//! ring buffer, which the UART's transmit interrupt drains. On the host,
//! `xtract serial --port <tty> --elf <firmware>` decodes the stream into the
//! same profile and exports as `xtract sample`.
//!
//! The firmware provides the hardware glue, because it owns the clocks,
//! pins and interrupt vectors:
//!
//! 1. A timer that interrupts every `sample_period` core cycles. Its vector
//!    is defined with [`pc_sampler!`], which records the stacked PC and then
//!    calls a function you give it to acknowledge the timer.
//! 2. A UART with its transmit pin routed and its clock on. [`stm32::Usart`]
//!    drives the STM32 USARTs; call its `on_interrupt` from the UART vector.
//!    Any other UART works through [`tx_pop`] and the `kick` function.
//! 3. [`start`], before the timer interrupt is enabled.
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
//! sent (about 5 bytes per sample). When the UART can't keep up, whole frames
//! are dropped and the host reports the gap; sampling never blocks.

#![no_std]

pub mod protocol;
mod ring;
pub mod stm32;

use core::cell::UnsafeCell;
use protocol::{Header, MAX_WIRE, METHOD_PC_SAMPLING, SAMPLES_PER_FRAME};

/// Bytes of encoded frames waiting for the UART. Enough for about 100 ms at
/// 1000 samples per second.
pub const BUFFER_SIZE: usize = 512;

/// Frames of samples between repeated headers (about one second at 1000
/// samples per second).
const HEADER_EVERY: u32 = 128;

static TX: ring::Ring<BUFFER_SIZE> = ring::Ring::new();

/// How the firmware set up sampling.
#[derive(Debug, Clone, Copy)]
pub struct Config {
    /// Core clock in Hz.
    pub clock_hz: u32,
    /// Core clock cycles between sampling interrupts.
    pub sample_period: u32,
}

struct Sampler {
    header: Header,
    kick: fn(),
    batch: [u32; SAMPLES_PER_FRAME],
    count: usize,
    first_seq: u32,
    next_seq: u32,
    frames_until_header: u32,
}

/// Sampler state. Written by [`start`] before sampling starts and afterwards
/// only from the sampling interrupt, which doesn't nest with itself.
struct SamplerCell(UnsafeCell<Sampler>);

// SAFETY: see `SamplerCell`: there is never more than one accessor at a time.
unsafe impl Sync for SamplerCell {}

static SAMPLER: SamplerCell = SamplerCell(UnsafeCell::new(Sampler {
    header: Header {
        method: METHOD_PC_SAMPLING,
        cpuid: 0,
        clock_hz: 0,
        sample_period: 0,
    },
    kick: || {},
    batch: [0; SAMPLES_PER_FRAME],
    count: 0,
    first_seq: 0,
    next_seq: 0,
    frames_until_header: 0,
}));

/// Set up the sampler. `kick` is called after a frame is queued, to start
/// the UART transmitting if it's idle (for [`stm32::Usart`], call its
/// `kick`).
///
/// Call this before the sampling interrupt is enabled.
pub fn start(config: Config, kick: fn()) {
    // SAFETY: the sampling interrupt isn't running yet, so nothing else
    // accesses the sampler.
    let sampler = unsafe { &mut *SAMPLER.0.get() };
    sampler.header = Header {
        method: METHOD_PC_SAMPLING,
        cpuid: read_cpuid(),
        clock_hz: config.clock_hz,
        sample_period: config.sample_period,
    };
    sampler.kick = kick;
    sampler.count = 0;
    sampler.next_seq = 0;
    sampler.frames_until_header = 0;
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

/// Record one sample. Call only from the sampling interrupt ([`pc_sampler!`]
/// does); it is not reentrant.
pub fn record_pc(pc: u32) {
    // SAFETY: only the sampling interrupt calls this, and it doesn't nest.
    let s = unsafe { &mut *SAMPLER.0.get() };
    if s.count == 0 {
        s.first_seq = s.next_seq;
    }
    s.batch[s.count] = pc;
    s.count += 1;
    s.next_seq = s.next_seq.wrapping_add(1);
    if s.count < SAMPLES_PER_FRAME {
        return;
    }
    s.count = 0;
    let mut wire = [0u8; MAX_WIRE];
    if s.frames_until_header == 0 {
        let n = protocol::encode_header(&s.header, &mut wire);
        if TX.push(&wire[..n]) {
            s.frames_until_header = HEADER_EVERY;
        }
    }
    s.frames_until_header -= s.frames_until_header.min(1);
    let n = protocol::encode_pc_samples(s.first_seq, &s.batch, &mut wire);
    // A full buffer drops the frame; the host sees the gap in sequence numbers.
    TX.push(&wire[..n]);
    (s.kick)();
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
