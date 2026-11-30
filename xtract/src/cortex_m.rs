//! Architected Cortex-M debug registers (ARMv6-M, ARMv7-M, ARMv8-M).

use crate::{Result, TargetMemory};
use std::fmt;

/// CPUID Base Register.
pub const CPUID: u64 = 0xE000_ED00;
/// Debug Exception and Monitor Control Register.
pub const DEMCR: u64 = 0xE000_EDFC;
/// DEMCR.TRCENA: global enable for DWT, ITM, ETM and TPIU.
pub const DEMCR_TRCENA: u32 = 1 << 24;

/// DWT Control Register.
pub const DWT_CTRL: u64 = 0xE000_1000;
/// DWT Cycle Count Register.
pub const DWT_CYCCNT: u64 = 0xE000_1004;
/// DWT Program Counter Sample Register.
pub const DWT_PCSR: u64 = 0xE000_101C;

/// DWT_CTRL bits (ARMv7-M / ARMv8-M Mainline).
pub const DWT_CTRL_CYCCNTENA: u32 = 1 << 0;
const DWT_CTRL_POSTPRESET_MASK: u32 = 0xF << 1;
pub const DWT_CTRL_CYCTAP: u32 = 1 << 9;
pub const DWT_CTRL_PCSAMPLENA: u32 = 1 << 12;
pub const DWT_CTRL_EXCTRCENA: u32 = 1 << 16;

/// Period of DWT periodic PC sample packets.
///
/// The DWT emits a PC sample each time its POSTCNT counter underflows. POSTCNT
/// counts down once every 64 cycles (CYCTAP = 0) or 1024 cycles (CYCTAP = 1),
/// reloading from POSTPRESET, so the period is `(POSTPRESET + 1) * tap` cycles:
/// 64..=1024 in steps of 64, or 1024..=16384 in steps of 1024.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PcSamplePeriod {
    pub cyctap: bool,
    pub postpreset: u8,
}

impl PcSamplePeriod {
    pub fn cycles(self) -> u32 {
        let tap = if self.cyctap { 1024 } else { 64 };
        (u32::from(self.postpreset) + 1) * tap
    }

    /// The supported period closest to `cycles`.
    pub fn nearest(cycles: u32) -> Self {
        (0..16u8)
            .flat_map(|postpreset| [false, true].map(|cyctap| Self { cyctap, postpreset }))
            .min_by_key(|p| (p.cycles().abs_diff(cycles), p.cyctap))
            .expect("non-empty")
    }

    /// DWT_CTRL value that enables cycle counting and PC sampling at this period.
    pub fn apply(self, dwt_ctrl: u32) -> u32 {
        let mut ctrl = dwt_ctrl & !(DWT_CTRL_POSTPRESET_MASK | DWT_CTRL_CYCTAP);
        ctrl |= u32::from(self.postpreset) << 1;
        if self.cyctap {
            ctrl |= DWT_CTRL_CYCTAP;
        }
        ctrl | DWT_CTRL_CYCCNTENA | DWT_CTRL_PCSAMPLENA
    }
}

/// Decoded CPUID register.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CpuId(pub u32);

impl CpuId {
    pub fn implementer(self) -> u8 {
        (self.0 >> 24) as u8
    }
    pub fn variant(self) -> u8 {
        ((self.0 >> 20) & 0xF) as u8
    }
    pub fn part_number(self) -> u16 {
        ((self.0 >> 4) & 0xFFF) as u16
    }
    pub fn revision(self) -> u8 {
        (self.0 & 0xF) as u8
    }

    /// ARMv6-M and ARMv8-M Baseline report 0xC; ARMv7-M and ARMv8-M Mainline 0xF.
    pub fn is_baseline(self) -> bool {
        (self.0 >> 16) & 0xF == 0xC
    }

    pub fn core_name(self) -> Option<&'static str> {
        if self.implementer() != 0x41 {
            return None;
        }
        Some(match self.part_number() {
            0xC20 => "Cortex-M0",
            0xC60 => "Cortex-M0+",
            0xC21 => "Cortex-M1",
            0xC23 => "Cortex-M3",
            0xC24 => "Cortex-M4",
            0xC27 => "Cortex-M7",
            0xD20 => "Cortex-M23",
            0xD21 => "Cortex-M33",
            0xD22 => "Cortex-M55",
            0xD23 => "Cortex-M85",
            0xD31 => "Cortex-M35P",
            _ => return None,
        })
    }
}

impl fmt::Display for CpuId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.core_name() {
            Some(name) => write!(f, "{name} r{}p{}", self.variant(), self.revision()),
            None => write!(f, "unknown core (CPUID {:#010x})", self.0),
        }
    }
}

/// Features reported by DWT_CTRL.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DwtInfo {
    pub comparators: u8,
    pub cycle_counter: bool,
    /// Can emit trace packets (PC samples, exception trace) to the ITM.
    pub trace_packets: bool,
    pub profiling_counters: bool,
}

impl DwtInfo {
    /// Decode DWT_CTRL. On baseline cores the `NO*` feature bits are reserved,
    /// and none of those features exist.
    pub fn decode(dwt_ctrl: u32, baseline: bool) -> Self {
        let has = |bit: u32| !baseline && dwt_ctrl & (1 << bit) == 0;
        Self {
            comparators: (dwt_ctrl >> 28) as u8,
            trace_packets: has(27),
            cycle_counter: has(25),
            profiling_counters: has(24),
        }
    }
}

pub fn read_cpuid(mem: &mut impl TargetMemory) -> Result<CpuId> {
    mem.read_u32(CPUID).map(CpuId)
}

/// Run `f` with DEMCR.TRCENA set, restoring the previous value afterwards.
/// DWT and ETM registers read as zero or ignore writes while TRCENA is clear.
pub fn with_trace_enabled<M: TargetMemory, T>(
    mem: &mut M,
    f: impl FnOnce(&mut M) -> Result<T>,
) -> Result<T> {
    let demcr = mem.read_u32(DEMCR)?;
    if demcr & DEMCR_TRCENA != 0 {
        return f(mem);
    }
    mem.write_u32(DEMCR, demcr | DEMCR_TRCENA)?;
    let result = f(mem);
    // Restore TRCENA only; leave any other bit the debugger changed meanwhile.
    let now = mem.read_u32(DEMCR)?;
    mem.write_u32(DEMCR, now & !DEMCR_TRCENA)?;
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::memory::fake::FakeMemory;

    #[test]
    fn decodes_cpuid() {
        let m4 = CpuId(0x410F_C241);
        assert_eq!(m4.core_name(), Some("Cortex-M4"));
        assert!(!m4.is_baseline());
        assert_eq!(m4.to_string(), "Cortex-M4 r0p1");
        let m0p = CpuId(0x410C_C601);
        assert_eq!(m0p.core_name(), Some("Cortex-M0+"));
        assert!(m0p.is_baseline());
    }

    #[test]
    fn decodes_dwt_ctrl_from_real_boards() {
        // NUCLEO-F411RE read 0x40000001, NUCLEO-L031K6 read 0x20000000.
        let f411 = DwtInfo::decode(0x4000_0001, false);
        assert_eq!(f411.comparators, 4);
        assert!(f411.cycle_counter && f411.trace_packets && f411.profiling_counters);
        let l031 = DwtInfo::decode(0x2000_0000, true);
        assert_eq!(l031.comparators, 2);
        assert!(!l031.cycle_counter && !l031.trace_packets && !l031.profiling_counters);
    }

    #[test]
    fn picks_nearest_pc_sample_period() {
        assert_eq!(PcSamplePeriod::nearest(4096).cycles(), 4096);
        assert_eq!(PcSamplePeriod::nearest(64).cycles(), 64);
        assert_eq!(PcSamplePeriod::nearest(1).cycles(), 64);
        assert_eq!(PcSamplePeriod::nearest(100_000).cycles(), 16384);
        assert_eq!(PcSamplePeriod::nearest(1000).cycles(), 1024);
        let p = PcSamplePeriod::nearest(4096);
        assert_eq!(
            p,
            PcSamplePeriod {
                cyctap: true,
                postpreset: 3
            }
        );
        // Keeps unrelated bits (SYNCTAP, EXCTRCENA), replaces POSTPRESET and CYCTAP.
        let ctrl = p.apply(0x4001_0C1E);
        assert_eq!(ctrl, 0x4001_1E07);
    }

    #[test]
    fn restores_trcena() {
        let mut mem = FakeMemory::default();
        mem.set(DEMCR, 0x0000_0001);
        let seen = with_trace_enabled(&mut mem, |m| m.read_u32(DEMCR)).unwrap();
        assert_eq!(seen, 0x0100_0001);
        assert_eq!(mem.read_u32(DEMCR).unwrap(), 0x0000_0001);
    }
}
