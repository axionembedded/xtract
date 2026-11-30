//! ETMv4 registers and programming (Cortex-M7, ARMv8-M cores). Packet
//! decoding is in [`crate::etmv4`].
//!
//! Offsets are from the ETM base. They match the register indices in Arm's
//! OpenCSD snapshot files (index * 4), e.g. TRCCONFIGR(0x4) -> 0x010.

use crate::coresight::LAR_UNLOCK;
use crate::{Error, Result, TargetMemory};

pub const TRCPRGCTLR: u64 = 0x004; // Programming Control: bit 0 enables trace
pub const TRCSTATR: u64 = 0x00C; // Status: bit 0 IDLE, bit 1 PMSTABLE
pub const TRCCONFIGR: u64 = 0x010; // Trace Configuration
pub const TRCEVENTCTL0R: u64 = 0x020;
pub const TRCEVENTCTL1R: u64 = 0x024;
pub const TRCSTALLCTLR: u64 = 0x02C;
pub const TRCTSCTLR: u64 = 0x030; // Global Timestamp Control
pub const TRCSYNCPR: u64 = 0x034; // Synchronization Period
pub const TRCCCCTLR: u64 = 0x038; // Cycle Count Control
pub const TRCBBCTLR: u64 = 0x03C; // Branch Broadcast Control
pub const TRCTRACEIDR: u64 = 0x040;
pub const TRCVICTLR: u64 = 0x080; // ViewInst Main Control
pub const TRCVIIECTLR: u64 = 0x084; // ViewInst Include/Exclude Control
pub const TRCVISSCTLR: u64 = 0x088; // ViewInst Start/Stop Control
pub const TRCIDR8: u64 = 0x180;
pub const TRCIDR9: u64 = 0x184;
pub const TRCIDR10: u64 = 0x188;
pub const TRCIDR11: u64 = 0x18C;
pub const TRCIDR12: u64 = 0x190;
pub const TRCIDR13: u64 = 0x194;
pub const TRCIDR0: u64 = 0x1E0;
pub const TRCIDR1: u64 = 0x1E4;
pub const TRCIDR2: u64 = 0x1E8;
pub const TRCIDR3: u64 = 0x1EC;
pub const TRCIDR4: u64 = 0x1F0;
pub const TRCIDR5: u64 = 0x1F4;
pub const TRCOSLAR: u64 = 0x300; // OS Lock Access
pub const TRCOSLSR: u64 = 0x304; // OS Lock Status
pub const TRCPDCR: u64 = 0x310; // Power Down Control
pub const TRCPDSR: u64 = 0x314; // Power Down Status
pub const LAR: u64 = 0xFB0;
pub const DEVARCH: u64 = 0xFBC;

pub const STATR_IDLE: u32 = 1 << 0;
/// TRCCONFIGR bit 3: branch broadcast (every taken branch gets an address).
pub const CONFIGR_BB: u32 = 1 << 3;
/// TRCCONFIGR bit 4: cycle counting in instruction trace.
pub const CONFIGR_CCI: u32 = 1 << 4;
/// TRCCONFIGR bit 11: global timestamps.
pub const CONFIGR_TS: u32 = 1 << 11;
/// TRCCONFIGR bit 12: return stack (shorter returns).
pub const CONFIGR_RS: u32 = 1 << 12;
/// TRCVICTLR: event = resource 1 (always true), start/stop logic started.
pub const VICTLR_TRACE_ALL: u32 = 0x201;
/// TRCSTALLCTLR bit 8: stall the core when the trace FIFO fills.
pub const STALLCTLR_ISTALL: u32 = 1 << 8;
/// TRCIDR3 bit 26: TRCSTALLCTLR is implemented.
pub const IDR3_STALLCTL: u32 = 1 << 26;
/// DEVARCH value (minor revision masked out) identifying an ETMv4.
pub const DEVARCH_ETMV4: u32 = 0x4770_4A13;

const POLLS: usize = 1000;

/// Is the component at `base` an ETMv4 (rather than an ETMv3)?
pub fn is_etmv4(mem: &mut impl TargetMemory, base: u64) -> Result<bool> {
    Ok(mem.read_u32(base + DEVARCH)? & 0xFFF0_FFFF == DEVARCH_ETMV4)
}

/// ETMv4 trace configuration.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Settings {
    /// CoreSight trace ID for the ETM's stream (1..=0x6F).
    pub trace_id: u8,
    /// Emit an address for every taken branch (TRCCONFIGR.BB).
    pub branch_broadcast: bool,
    /// Global timestamps (TRCCONFIGR.TS).
    pub timestamps: bool,
    /// Stall the core instead of overflowing, if TRCSTALLCTLR is implemented.
    /// Not needed with an on-chip buffer, which accepts trace at full speed.
    pub stall: bool,
    /// Sync period as log2 of bytes (TRCSYNCPR); 12 = every 4096 bytes.
    pub sync_period_log2: u8,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            trace_id: 2,
            branch_broadcast: false,
            timestamps: false,
            stall: false,
            sync_period_log2: 12,
        }
    }
}

/// ID and configuration register values a packet decoder needs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Registers {
    pub idr0: u32,
    pub idr1: u32,
    pub idr2: u32,
    pub idr8: u32,
    pub configr: u32,
    pub traceidr: u32,
}

/// Registers changed by [`start`], restored by [`stop`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Restore {
    prgctlr: u32,
    configr: u32,
    eventctl0r: u32,
    eventctl1r: u32,
    stallctlr: Option<u32>,
    tsctlr: u32,
    syncpr: u32,
    ccctlr: u32,
    bbctlr: u32,
    traceidr: u32,
    victlr: u32,
    viiectlr: u32,
    visscltr: u32,
}

/// Program the ETMv4 at `base` to trace all instructions and enable it.
/// Returns the saved registers and the register values the decoder needs.
pub fn start(
    mem: &mut impl TargetMemory,
    base: u64,
    settings: &Settings,
) -> Result<(Restore, Registers)> {
    mem.write_u32(base + LAR, LAR_UNLOCK)?;
    // Clear the OS lock, which blocks programming when set.
    mem.write_u32(base + TRCOSLAR, 0)?;
    let idr3 = mem.read_u32(base + TRCIDR3)?;
    let has_stall = idr3 & IDR3_STALLCTL != 0;
    if settings.stall && !has_stall {
        return Err(Error::Other(
            "this ETM cannot stall the core (TRCIDR3.STALLCTL = 0)".into(),
        ));
    }

    let restore = Restore {
        prgctlr: mem.read_u32(base + TRCPRGCTLR)?,
        configr: mem.read_u32(base + TRCCONFIGR)?,
        eventctl0r: mem.read_u32(base + TRCEVENTCTL0R)?,
        eventctl1r: mem.read_u32(base + TRCEVENTCTL1R)?,
        stallctlr: if has_stall {
            Some(mem.read_u32(base + TRCSTALLCTLR)?)
        } else {
            None
        },
        tsctlr: mem.read_u32(base + TRCTSCTLR)?,
        syncpr: mem.read_u32(base + TRCSYNCPR)?,
        ccctlr: mem.read_u32(base + TRCCCCTLR)?,
        bbctlr: mem.read_u32(base + TRCBBCTLR)?,
        traceidr: mem.read_u32(base + TRCTRACEIDR)?,
        victlr: mem.read_u32(base + TRCVICTLR)?,
        viiectlr: mem.read_u32(base + TRCVIIECTLR)?,
        visscltr: mem.read_u32(base + TRCVISSCTLR)?,
    };

    // Disable and wait for idle before programming.
    mem.write_u32(base + TRCPRGCTLR, 0)?;
    wait(mem, base + TRCSTATR, STATR_IDLE, true)?;

    let mut configr = 0;
    if settings.branch_broadcast {
        configr |= CONFIGR_BB;
    }
    if settings.timestamps {
        configr |= CONFIGR_TS;
    }
    mem.write_u32(base + TRCCONFIGR, configr)?;
    mem.write_u32(base + TRCEVENTCTL0R, 0)?;
    mem.write_u32(base + TRCEVENTCTL1R, 0)?;
    if has_stall {
        let stall = if settings.stall { STALLCTLR_ISTALL } else { 0 };
        mem.write_u32(base + TRCSTALLCTLR, stall)?;
    }
    mem.write_u32(base + TRCTSCTLR, 0)?;
    mem.write_u32(base + TRCSYNCPR, u32::from(settings.sync_period_log2))?;
    mem.write_u32(base + TRCCCCTLR, 0)?;
    // TRCBBCTLR.MODE = 0 (exclude) with no address ranges selected: when
    // TRCCONFIGR.BB is set, branches are broadcast everywhere.
    mem.write_u32(base + TRCBBCTLR, 0)?;
    mem.write_u32(base + TRCTRACEIDR, u32::from(settings.trace_id & 0x7F))?;
    mem.write_u32(base + TRCVICTLR, VICTLR_TRACE_ALL)?;
    mem.write_u32(base + TRCVIIECTLR, 0)?;
    mem.write_u32(base + TRCVISSCTLR, 0)?;

    let registers = Registers {
        idr0: mem.read_u32(base + TRCIDR0)?,
        idr1: mem.read_u32(base + TRCIDR1)?,
        idr2: mem.read_u32(base + TRCIDR2)?,
        idr8: mem.read_u32(base + TRCIDR8)?,
        configr: mem.read_u32(base + TRCCONFIGR)?,
        traceidr: mem.read_u32(base + TRCTRACEIDR)?,
    };

    mem.write_u32(base + TRCPRGCTLR, 1)?;
    wait(mem, base + TRCSTATR, STATR_IDLE, false)?;
    Ok((restore, registers))
}

/// Disable trace and restore the registers [`start`] changed.
pub fn stop(mem: &mut impl TargetMemory, base: u64, restore: Restore) -> Result<()> {
    mem.write_u32(base + LAR, LAR_UNLOCK)?;
    mem.write_u32(base + TRCPRGCTLR, 0)?;
    wait(mem, base + TRCSTATR, STATR_IDLE, true)?;
    mem.write_u32(base + TRCCONFIGR, restore.configr)?;
    mem.write_u32(base + TRCEVENTCTL0R, restore.eventctl0r)?;
    mem.write_u32(base + TRCEVENTCTL1R, restore.eventctl1r)?;
    if let Some(stall) = restore.stallctlr {
        mem.write_u32(base + TRCSTALLCTLR, stall)?;
    }
    mem.write_u32(base + TRCTSCTLR, restore.tsctlr)?;
    mem.write_u32(base + TRCSYNCPR, restore.syncpr)?;
    mem.write_u32(base + TRCCCCTLR, restore.ccctlr)?;
    mem.write_u32(base + TRCBBCTLR, restore.bbctlr)?;
    mem.write_u32(base + TRCTRACEIDR, restore.traceidr)?;
    mem.write_u32(base + TRCVICTLR, restore.victlr)?;
    mem.write_u32(base + TRCVIIECTLR, restore.viiectlr)?;
    mem.write_u32(base + TRCVISSCTLR, restore.visscltr)?;
    mem.write_u32(base + TRCPRGCTLR, restore.prgctlr)?;
    mem.write_u32(base + LAR, 0)?;
    Ok(())
}

fn wait(mem: &mut impl TargetMemory, addr: u64, bit: u32, set: bool) -> Result<()> {
    for _ in 0..POLLS {
        if (mem.read_u32(addr)? & bit != 0) == set {
            return Ok(());
        }
    }
    Err(Error::Other(format!(
        "ETMv4 TRCSTATR.IDLE did not {} ({addr:#010x})",
        if set { "set" } else { "clear" }
    )))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::memory::fake::FakeMemory;

    const BASE: u64 = 0xE004_1000;

    /// Register values from OpenCSD's Cortex-M7 snapshot (v7m_svc_vector).
    fn m7() -> FakeMemory {
        let mut mem = FakeMemory::default();
        for reg in [
            TRCPRGCTLR,
            TRCCONFIGR,
            TRCEVENTCTL0R,
            TRCEVENTCTL1R,
            TRCSTALLCTLR,
            TRCTSCTLR,
            TRCSYNCPR,
            TRCCCCTLR,
            TRCBBCTLR,
            TRCTRACEIDR,
            TRCVICTLR,
            TRCVIIECTLR,
            TRCVISSCTLR,
        ] {
            mem.set(BASE + reg, 0);
        }
        mem.set(BASE + TRCIDR0, 0x28800CA1)
            .set(BASE + TRCIDR1, 0x4100F463)
            .set(BASE + TRCIDR2, 0x00001088)
            .set(BASE + TRCIDR3, 0x05090004)
            .set(BASE + TRCIDR8, 0x10)
            .set(BASE + TRCSTATR, STATR_IDLE)
            .set(BASE + DEVARCH, 0x4771_4A13);
        mem
    }

    #[test]
    fn identifies_etmv4_by_devarch() {
        let mut mem = m7();
        assert!(is_etmv4(&mut mem, BASE).unwrap());
        mem.set(BASE + DEVARCH, 0);
        assert!(!is_etmv4(&mut mem, BASE).unwrap());
    }

    #[test]
    fn start_programs_trace_all_and_stop_restores() {
        let mut mem = m7();
        mem.set(BASE + TRCSYNCPR, 0x8).set(BASE + TRCVICTLR, 0x5);
        // IDLE while disabled, then busy after enabling, then idle again on stop.
        mem.sequences
            .insert(BASE + TRCSTATR, vec![STATR_IDLE, 0, STATR_IDLE]);
        let settings = Settings {
            branch_broadcast: true,
            ..Settings::default()
        };
        let (restore, regs) = start(&mut mem, BASE, &settings).unwrap();
        assert_eq!(mem.read_u32(BASE + TRCPRGCTLR).unwrap(), 1);
        assert_eq!(mem.read_u32(BASE + TRCCONFIGR).unwrap(), CONFIGR_BB);
        assert_eq!(mem.read_u32(BASE + TRCVICTLR).unwrap(), VICTLR_TRACE_ALL);
        assert_eq!(mem.read_u32(BASE + TRCSYNCPR).unwrap(), 12);
        assert_eq!(mem.read_u32(BASE + TRCTRACEIDR).unwrap(), 2);
        assert_eq!(regs.idr0, 0x28800CA1);
        assert_eq!(regs.configr, CONFIGR_BB);

        stop(&mut mem, BASE, restore).unwrap();
        assert_eq!(mem.read_u32(BASE + TRCPRGCTLR).unwrap(), 0);
        assert_eq!(mem.read_u32(BASE + TRCSYNCPR).unwrap(), 0x8);
        assert_eq!(mem.read_u32(BASE + TRCVICTLR).unwrap(), 0x5);
        assert_eq!(mem.read_u32(BASE + TRCCONFIGR).unwrap(), 0);
    }

    #[test]
    fn stall_requires_stallctl() {
        let mut mem = m7();
        mem.set(BASE + TRCIDR3, 0);
        let settings = Settings {
            stall: true,
            ..Settings::default()
        };
        assert!(start(&mut mem, BASE, &settings).is_err());
    }
}
