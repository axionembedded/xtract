//! Spends CPU time in three functions in a fixed 3:2:1 ratio, forever.
//!
//! Sampling this with xtract should report roughly 50% `work_heavy`,
//! 33% `work_medium` and 17% `work_light`; anything else means the sampler or
//! symbolization is wrong.

#![no_std]
#![no_main]

use core::hint::black_box;
use cortex_m_rt::entry;
use panic_halt as _;

/// Loop iterations per unit of work.
const UNIT: u32 = 2_000;

/// Each work function has its own copy of the loop, so samples land in the
/// function itself rather than in a shared helper.
///
/// The iteration count passes through `black_box` so the compiler cannot
/// specialize the loop for one constant: otherwise each function's loop can
/// get a different instruction count per iteration and the time split stops
/// matching 3:2:1.
#[inline(always)]
fn busy(iterations: u32) {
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

#[entry]
fn main() -> ! {
    loop {
        work_heavy();
        work_medium();
        work_light();
    }
}
