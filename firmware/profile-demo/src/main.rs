//! Test firmware with known answers for xtract.
//!
//! - Spends CPU time in three functions in a fixed 3:2:1 ratio, forever.
//!   Sampling should report roughly 50% `work_heavy`, 33% `work_medium` and
//!   17% `work_light` (slightly less in total, for the SysTick handler).
//! - Takes a SysTick exception at 1 kHz, so SWO exception trace should show
//!   1000 SysTick entries per second, one every `CPU_HZ / 1000` cycles.
//! - On boards with an ITM (F411RE, H753ZI), writes the loop count to stimulus port 1
//!   every iteration and a text line to port 0 about once a second. Nothing is
//!   written unless a debugger has enabled the ITM and the port. The `uart`
//!   build leaves the ITM alone: ITM and DEMCR settings survive a system
//!   reset, and a stale setup with nothing draining SWO makes the writes block.
//! - With the `uart` feature, samples its own PC about 1000 times a second
//!   (500 on the L031) and streams the samples over the ST-LINK virtual COM
//!   port for `xtract serial`, along with events (see `uart.rs`):
//!   - Every 8th loop, spans 0, 1 and 2 around `work_heavy`, `work_medium`
//!     and `work_light`. These include every interrupt that lands in them
//!     (the sampler, SysTick, and UART bytes queued by earlier events), so
//!     they come out near 3:2:1 but not exactly.
//!   - Every 8th loop, calibration spans 4, 5 and 6 around 10, 20 and 30
//!     iterations of the same loop with interrupts masked: each takes the
//!     same number of cycles every time (on the L031, whose timestamp comes
//!     from SysTick, within about 10), and the steps `5 - 4` and `6 - 5` are
//!     each 10 iterations' worth, to within a few cycles. The longest masked stretch, including both events (about 1400
//!     cycles on the M0+), stays under one SysTick period on every board,
//!     because the L031's SysTick-based timestamp loses a tick if interrupts
//!     stay masked longer.
//!   - Event 3 from SysTick every 1000 ticks, with the tick count as its
//!     value: exactly `CPU_HZ` cycles apart.

#![no_std]
#![no_main]

use core::hint::black_box;
use core::ptr::write_volatile;
use core::sync::atomic::{AtomicU32, Ordering};
use cortex_m_rt::{entry, exception};
use panic_halt as _;

/// Core clock after reset: HSI on the F411 (16 MHz) and H753 (64 MHz), MSI
/// (2.097 MHz) on the L031.
#[cfg(feature = "f411re")]
const CPU_HZ: u32 = 16_000_000;
#[cfg(feature = "h753zi")]
const CPU_HZ: u32 = 64_000_000;
#[cfg(feature = "l031k6")]
const CPU_HZ: u32 = 2_097_000;

/// Loop iterations per unit of work.
const UNIT: u32 = 2_000;

#[cfg(feature = "uart")]
mod uart;

static TICKS: AtomicU32 = AtomicU32::new(0);

/// Each work function has its own copy of the loop, so samples land in the
/// function itself rather than in a shared helper.
///
/// The iteration count passes through `black_box` so the compiler cannot
/// specialize the loop for one constant: otherwise each function's loop can
/// get a different instruction count per iteration and the time split stops
/// matching 3:2:1.
#[inline(always)]
pub(crate) fn busy(iterations: u32) {
    let iterations = black_box(iterations);
    let mut acc = 0u32;
    for i in 0..iterations {
        acc = black_box(acc.wrapping_add(i));
    }
    black_box(acc);
}

#[inline(never)]
fn work_heavy() {
    busy(3 * UNIT);
}

#[inline(never)]
fn work_medium() {
    busy(2 * UNIT);
}

#[inline(never)]
fn work_light() {
    busy(UNIT);
}

#[exception]
fn SysTick() {
    // Single writer, so load + store is enough (ARMv6-M has no atomic add).
    let ticks = TICKS.load(Ordering::Relaxed) + 1;
    TICKS.store(ticks, Ordering::Relaxed);
    #[cfg(feature = "uart")]
    uart::on_tick(ticks);
}

/// Start SysTick at 1 kHz from the core clock.
fn start_systick() {
    const SYST_CSR: *mut u32 = 0xE000_E010usize as _;
    const SYST_RVR: *mut u32 = 0xE000_E014usize as _;
    const SYST_CVR: *mut u32 = 0xE000_E018usize as _;
    // SAFETY: architected SysTick registers; nothing else uses SysTick.
    unsafe {
        write_volatile(SYST_RVR, CPU_HZ / 1000 - 1);
        write_volatile(SYST_CVR, 0);
        // ENABLE | TICKINT | CLKSOURCE = processor clock.
        write_volatile(SYST_CSR, 0b111);
    }
}

/// Minimal ITM stimulus port output (ARMv7-M only).
#[cfg(all(any(feature = "f411re", feature = "h753zi"), not(feature = "uart")))]
mod itm {
    use super::*;
    use core::ptr::read_volatile;

    const STIM: *mut u32 = 0xE000_0000usize as _;
    const TER: *const u32 = 0xE000_0E00usize as _;
    const TCR: *const u32 = 0xE000_0E80usize as _;

    fn enabled(port: usize) -> bool {
        // SAFETY: architected ITM registers, always readable.
        unsafe { read_volatile(TCR) & 1 != 0 && read_volatile(TER) & (1 << port) != 0 }
    }

    fn wait_ready(port: usize) -> *mut u32 {
        // SAFETY: stimulus port `port` < 32. Reads return 1 when the FIFO can take a write.
        unsafe {
            let stim = STIM.add(port);
            while read_volatile(stim) & 1 == 0 {}
            stim
        }
    }

    pub fn write_u32(port: usize, value: u32) {
        if enabled(port) {
            // SAFETY: 32-bit write to a ready stimulus port emits a 4-byte packet.
            unsafe { write_volatile(wait_ready(port), value) }
        }
    }

    pub fn write_bytes(port: usize, bytes: &[u8]) {
        if !enabled(port) {
            return;
        }
        for &b in bytes {
            // SAFETY: 8-bit write to a ready stimulus port emits a 1-byte packet.
            unsafe { write_volatile(wait_ready(port).cast::<u8>(), b) }
        }
    }

    /// Writes "ticks <n>\n" to port 0 without any formatting machinery.
    pub fn write_ticks(ticks: u32) {
        let mut buf = [0u8; 10];
        let mut i = buf.len();
        let mut n = ticks;
        loop {
            i -= 1;
            buf[i] = b'0' + (n % 10) as u8;
            n /= 10;
            if n == 0 {
                break;
            }
        }
        write_bytes(0, b"ticks ");
        write_bytes(0, &buf[i..]);
        write_bytes(0, b"\n");
    }
}

#[entry]
fn main() -> ! {
    start_systick();
    #[cfg(feature = "uart")]
    uart::start();
    #[cfg_attr(
        any(feature = "l031k6", feature = "uart"),
        allow(unused_variables, unused_mut)
    )]
    let mut iteration = 0u32;
    #[cfg_attr(
        any(feature = "l031k6", feature = "uart"),
        allow(unused_variables, unused_mut)
    )]
    let mut last_report = 0u32;
    loop {
        #[cfg(feature = "uart")]
        uart::work_with_spans();
        #[cfg(not(feature = "uart"))]
        {
            work_heavy();
            work_medium();
            work_light();
        }

        #[cfg(all(any(feature = "f411re", feature = "h753zi"), not(feature = "uart")))]
        {
            iteration = iteration.wrapping_add(1);
            itm::write_u32(1, iteration);
            let ticks = TICKS.load(Ordering::Relaxed);
            if ticks.wrapping_sub(last_report) >= 1000 {
                last_report = ticks;
                itm::write_ticks(ticks);
            }
        }
    }
}
