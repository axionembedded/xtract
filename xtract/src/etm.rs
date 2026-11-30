//! Embedded Trace Macrocell registers (ETMv3, as on Cortex-M3/M4), as offsets
//! from the ETM base address. ETMv4 shares the ID field layout at `IDR`
//! (TRCIDR1), which is what [`EtmId`] relies on.

use crate::{Result, TargetMemory};

pub const CR: u64 = 0x000; // Main Control
pub const CCR: u64 = 0x004; // Configuration Code
pub const TRIGGER: u64 = 0x008; // Trigger Event
pub const SR: u64 = 0x010; // Status
pub const SCR: u64 = 0x014; // System Configuration
pub const TSSCR: u64 = 0x018; // TraceEnable Start/Stop Control
pub const TEEVR: u64 = 0x020; // TraceEnable Event
pub const TECR1: u64 = 0x024; // TraceEnable Control 1
pub const FFLR: u64 = 0x02C; // FIFOFULL Level
pub const SYNCFR: u64 = 0x1E0; // Synchronization Frequency
pub const IDR: u64 = 0x1E4; // ID (TRCIDR1 on ETMv4)
pub const CCER: u64 = 0x1E8; // Configuration Code Extension
pub const TESSEICR: u64 = 0x1F0; // TraceEnable Start/Stop EmbeddedICE Control
pub const TSEVR: u64 = 0x1F8; // Timestamp Event
pub const TRACEIDR: u64 = 0x200; // CoreSight Trace ID
pub const PDSR: u64 = 0x314; // Device Power-Down Status
pub const LAR: u64 = 0xFB0; // Lock Access
pub const LSR: u64 = 0xFB4; // Lock Status

/// Address Comparator Value Register `n` (0..16).
pub const fn acvr(n: u64) -> u64 {
    0x040 + 4 * n
}
/// Address Comparator Access Type Register `n` (0..16).
pub const fn actr(n: u64) -> u64 {
    0x080 + 4 * n
}
/// Counter Reload Value Register `n` (0..4).
pub const fn cntrldvr(n: u64) -> u64 {
    0x140 + 4 * n
}

pub use crate::coresight::LAR_UNLOCK;

/// CR bits.
pub const CR_POWER_DOWN: u32 = 1 << 0;
/// Stall the processor when the ETM FIFO is nearly full (needs FIFOFULL support).
pub const CR_STALL_PROCESSOR: u32 = 1 << 7;
/// Output an address packet for every taken branch, not only indirect ones.
pub const CR_BRANCH_OUTPUT: u32 = 1 << 8;
pub const CR_PROGRAMMING: u32 = 1 << 10;
pub const CR_ETM_ENABLE: u32 = 1 << 11;
pub const CR_CYCLE_ACCURATE: u32 = 1 << 12;
/// SR bits.
pub const SR_PROG_BIT: u32 = 1 << 1;
/// CCR bit 31: ETMIDR is present.
pub const CCR_ID_REGISTER_PRESENT: u32 = 1 << 31;
/// CCR bit 23: FIFOFULL logic present (processor stalling possible).
pub const CCR_FIFOFULL: u32 = 1 << 23;
/// IDR bit 20: alternative branch address packet encoding.
pub const IDR_ALT_BRANCH: u32 = 1 << 20;

/// ETM event encoding for "always true" (hard-wired resource 0x6F, function A).
pub const EVENT_ALWAYS: u32 = 0x6F;
/// ETM event encoding for "never" (function NOT A, A = always).
pub const EVENT_NEVER: u32 = 0x406F;
/// TECR1 bit 25: the selected regions are excluded. With none selected, everything is traced.
pub const TECR1_EXCLUDE: u32 = 1 << 25;

/// How many times to poll SR.PROGBIT before giving up.
const PROG_POLLS: usize = 100;

/// ETM trace configuration.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Settings {
    /// CoreSight trace ID for the ETM's stream in TPIU frames (1..=0x6F).
    pub trace_id: u8,
    /// Stall the processor rather than drop trace when the FIFO fills.
    /// Makes trace lossless over a slow port at the cost of execution speed.
    pub stall: bool,
    /// Bytes of FIFO space left when stalling starts (ETMFFLR).
    pub fifo_level: u8,
    /// Emit an address for every taken branch (ETMCR.BranchOutput). Costs
    /// bandwidth, but control flow can then be followed without decoding
    /// instructions.
    pub branch_output: bool,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            trace_id: 2,
            stall: true,
            fifo_level: 8,
            branch_output: false,
        }
    }
}

/// ETM registers changed by [`start`], restored by [`stop`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Restore {
    cr: u32,
    trace_id: u32,
    trigger: u32,
    teevr: u32,
    tecr1: u32,
    fflr: u32,
}

/// Program the ETM at `base` to trace all instructions, then enable it.
///
/// Follows the ETMv3 programming sequence: unlock, set the programming bit
/// and wait for SR.PROGBIT, write the configuration, then clear the
/// programming bit. DEMCR.TRCENA must already be set.
pub fn start(mem: &mut impl TargetMemory, base: u64, settings: &Settings) -> Result<Restore> {
    mem.write_u32(base + LAR, LAR_UNLOCK)?;
    let restore = Restore {
        cr: mem.read_u32(base + CR)?,
        trace_id: mem.read_u32(base + TRACEIDR)?,
        trigger: mem.read_u32(base + TRIGGER)?,
        teevr: mem.read_u32(base + TEEVR)?,
        tecr1: mem.read_u32(base + TECR1)?,
        fflr: mem.read_u32(base + FFLR)?,
    };

    // Power up and enter programming mode.
    mem.write_u32(base + CR, CR_PROGRAMMING)?;
    wait_prog_bit(mem, base, true)?;

    mem.write_u32(base + TRACEIDR, u32::from(settings.trace_id & 0x7F))?;
    mem.write_u32(base + TRIGGER, EVENT_NEVER)?;
    mem.write_u32(base + TEEVR, EVENT_ALWAYS)?;
    mem.write_u32(base + TECR1, TECR1_EXCLUDE)?;
    mem.write_u32(base + FFLR, u32::from(settings.fifo_level))?;

    let mut cr = CR_ETM_ENABLE | CR_PROGRAMMING;
    if settings.stall {
        cr |= CR_STALL_PROCESSOR;
    }
    if settings.branch_output {
        cr |= CR_BRANCH_OUTPUT;
    }
    mem.write_u32(base + CR, cr)?;
    // Clearing the programming bit last starts tracing.
    mem.write_u32(base + CR, cr & !CR_PROGRAMMING)?;
    wait_prog_bit(mem, base, false)?;
    Ok(restore)
}

/// Stop tracing and put the ETM registers back as [`start`] found them.
pub fn stop(mem: &mut impl TargetMemory, base: u64, restore: Restore) -> Result<()> {
    let cr = mem.read_u32(base + CR)?;
    mem.write_u32(base + CR, cr | CR_PROGRAMMING)?;
    wait_prog_bit(mem, base, true)?;
    mem.write_u32(base + TRACEIDR, restore.trace_id)?;
    mem.write_u32(base + TRIGGER, restore.trigger)?;
    mem.write_u32(base + TEEVR, restore.teevr)?;
    mem.write_u32(base + TECR1, restore.tecr1)?;
    mem.write_u32(base + FFLR, restore.fflr)?;
    mem.write_u32(base + CR, restore.cr)?;
    // Any value other than the key locks the programming registers again.
    mem.write_u32(base + LAR, 0)?;
    Ok(())
}

fn wait_prog_bit(mem: &mut impl TargetMemory, base: u64, set: bool) -> Result<()> {
    for _ in 0..PROG_POLLS {
        if (mem.read_u32(base + SR)? & SR_PROG_BIT != 0) == set {
            return Ok(());
        }
    }
    Err(crate::Error::Other(format!(
        "ETM at {base:#010x}: SR.PROGBIT did not {}",
        if set { "set" } else { "clear" }
    )))
}

/// Decoded ETM ID register (ETMIDR on ETMv3, TRCIDR1 on ETMv4).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EtmId(pub u32);

impl EtmId {
    pub fn implementer(self) -> u8 {
        (self.0 >> 24) as u8
    }

    /// Architecture major version: 1..=3 for ETMv1..v3, 4 for ETMv4.
    ///
    /// ETMv1..v3 encode the major version minus one; ETMv4 encodes 4 directly.
    pub fn major(self) -> u8 {
        match ((self.0 >> 8) & 0xF) as u8 {
            v @ 0..=2 => v + 1,
            v => v,
        }
    }

    pub fn minor(self) -> u8 {
        ((self.0 >> 4) & 0xF) as u8
    }

    pub fn revision(self) -> u8 {
        (self.0 & 0xF) as u8
    }
}

impl std::fmt::Display for EtmId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "ETMv{}.{} rev {}",
            self.major(),
            self.minor(),
            self.revision()
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::memory::fake::FakeMemory;

    const BASE: u64 = 0xE004_1000;

    #[test]
    fn start_programs_and_stop_restores() {
        let mut mem = FakeMemory::default();
        // Reset values read from a Cortex-M4 (STM32F411).
        mem.set(BASE + CR, 0x411)
            .set(BASE + TRACEIDR, 0)
            .set(BASE + TRIGGER, 0)
            .set(BASE + TEEVR, 0)
            .set(BASE + TECR1, 0)
            .set(BASE + FFLR, 0)
            .set(BASE + SR, 0);
        // PROGBIT reads: set after entering programming, clear after leaving,
        // set again when stopping.
        mem.sequences
            .insert(BASE + SR, vec![SR_PROG_BIT, 0, SR_PROG_BIT]);

        let settings = Settings {
            branch_output: true,
            ..Settings::default()
        };
        let restore = start(&mut mem, BASE, &settings).unwrap();
        assert_eq!(
            mem.read_u32(BASE + CR).unwrap(),
            0x980,
            "ETMEN | BranchOutput | stall"
        );
        assert_eq!(mem.read_u32(BASE + TRACEIDR).unwrap(), 2);
        assert_eq!(mem.read_u32(BASE + TEEVR).unwrap(), EVENT_ALWAYS);
        assert_eq!(mem.read_u32(BASE + TECR1).unwrap(), TECR1_EXCLUDE);
        assert_eq!(mem.read_u32(BASE + FFLR).unwrap(), 8);

        stop(&mut mem, BASE, restore).unwrap();
        assert_eq!(mem.read_u32(BASE + CR).unwrap(), 0x411);
        assert_eq!(mem.read_u32(BASE + TEEVR).unwrap(), 0);
        assert_eq!(mem.read_u32(BASE + LAR).unwrap(), 0);
    }

    #[test]
    fn start_fails_if_programming_mode_never_reached() {
        let mut mem = FakeMemory::default();
        for reg in [CR, TRACEIDR, TRIGGER, TEEVR, TECR1, FFLR, SR] {
            mem.set(BASE + reg, 0);
        }
        assert!(start(&mut mem, BASE, &Settings::default()).is_err());
    }

    #[test]
    fn decodes_cortex_m4_etm_id() {
        // Cortex-M4 TRM: ETMIDR reset value 0x4114F250 (ETMv3.5).
        let id = EtmId(0x4114_F250);
        assert_eq!(id.implementer(), 0x41);
        assert_eq!((id.major(), id.minor()), (3, 5));
        assert_eq!(id.to_string(), "ETMv3.5 rev 0");
    }

    #[test]
    fn decodes_etmv4_id() {
        assert_eq!(EtmId(0x4100_F440).major(), 4);
    }

    #[test]
    fn comparator_offsets() {
        assert_eq!(acvr(15), 0x07C);
        assert_eq!(actr(0), 0x080);
        assert_eq!(cntrldvr(3), 0x14C);
    }
}
