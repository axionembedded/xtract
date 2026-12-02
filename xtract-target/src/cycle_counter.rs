//! The DWT cycle counter (`DWT_CYCCNT`), a free-running 32-bit count of core
//! clock cycles, as a timestamp for [`crate::Config::timestamp`].
//!
//! ARMv7-M and later (Cortex-M3, M4, M7, M33 and others) only. ARMv6-M
//! (Cortex-M0 and M0+) has no cycle counter; don't call these there.
//!
//! The firmware enables the counter itself, so no debugger is needed. A
//! debugger that is attached later may use the counter too, but xtract only
//! reads it and leaves `DEMCR.TRCENA` as it found it.

#[cfg(target_arch = "arm")]
mod regs {
    pub const DEMCR: *mut u32 = 0xE000_EDFC as *mut u32;
    pub const DWT_CTRL: *mut u32 = 0xE000_1000 as *mut u32;
    pub const DWT_CYCCNT: *mut u32 = 0xE000_1004 as *mut u32;
    /// Software lock on the Cortex-M7's DWT; writes elsewhere are ignored.
    pub const DWT_LAR: *mut u32 = 0xE000_1FB0 as *mut u32;
    pub const TRCENA: u32 = 1 << 24;
    pub const CYCCNTENA: u32 = 1 << 0;
    pub const NOCYCCNT: u32 = 1 << 25;
    pub const UNLOCK: u32 = 0xC5AC_CE55;
}

/// Start the cycle counter. Returns whether it is running.
#[cfg(target_arch = "arm")]
pub fn enable() -> bool {
    use core::ptr::{read_volatile, write_volatile};
    use regs::*;
    // SAFETY: architected ARMv7-M debug registers. Setting TRCENA and
    // CYCCNTENA only turns the DWT and its counter on.
    unsafe {
        write_volatile(DEMCR, read_volatile(DEMCR) | TRCENA);
        write_volatile(DWT_LAR, UNLOCK);
        let ctrl = read_volatile(DWT_CTRL);
        if ctrl & NOCYCCNT != 0 {
            return false;
        }
        write_volatile(DWT_CTRL, ctrl | CYCCNTENA);
    }
    let start = read();
    core::hint::spin_loop();
    core::hint::spin_loop();
    read() != start
}

/// Read the cycle counter.
#[cfg(target_arch = "arm")]
pub fn read() -> u32 {
    // SAFETY: DWT_CYCCNT is always readable on ARMv7-M and later.
    unsafe { core::ptr::read_volatile(regs::DWT_CYCCNT) }
}

/// Host builds have no cycle counter.
#[cfg(not(target_arch = "arm"))]
pub fn enable() -> bool {
    false
}

/// Host builds have no cycle counter.
#[cfg(not(target_arch = "arm"))]
pub fn read() -> u32 {
    0
}
