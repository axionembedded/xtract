//! CoreSight Trace Memory Controller (TMC) as an on-chip trace buffer.
//!
//! A TMC configured as an ETB or ETF stores trace in on-chip SRAM. In
//! circular buffer mode it keeps the most recent trace, overwriting the
//! oldest, so after the target has run the debugger can stop it and read
//! the last buffer's worth of trace over SWD: ETM capture without a trace
//! probe. The STM32H7's ETF holds 4 KB.
//!
//! Register map and sequences follow the CoreSight TMC Technical Reference
//! Manual (Arm DDI 0461) and Linux's `coresight-tmc-etf.c`.

use crate::coresight::LAR_UNLOCK;
use crate::{Error, Result, TargetMemory};

/// RAM Size, in 32-bit words.
pub const RSZ: u64 = 0x004;
/// Status.
pub const STS: u64 = 0x00C;
/// RAM Read Data: each read returns the next word, 0xFFFFFFFF when empty.
pub const RRD: u64 = 0x010;
/// RAM Read Pointer.
pub const RRP: u64 = 0x014;
/// RAM Write Pointer.
pub const RWP: u64 = 0x018;
/// Trigger Counter.
pub const TRG: u64 = 0x01C;
/// Control: bit 0 enables trace capture.
pub const CTL: u64 = 0x020;
/// Mode: 0 circular buffer, 1 software FIFO, 2 hardware FIFO.
pub const MODE: u64 = 0x028;
/// Formatter and Flush Status.
pub const FFSR: u64 = 0x300;
/// Formatter and Flush Control.
pub const FFCR: u64 = 0x304;
/// Device configuration: bits 7:6 give the configuration type.
pub const DEVID: u64 = 0xFC8;
pub const LAR: u64 = 0xFB0;

pub const STS_FULL: u32 = 1 << 0;
pub const STS_TMC_READY: u32 = 1 << 2;
pub const CTL_CAPTURE: u32 = 1 << 0;
pub const MODE_CIRCULAR: u32 = 0;
pub const FFCR_EN_FMT: u32 = 1 << 0;
pub const FFCR_EN_TI: u32 = 1 << 1;
pub const FFCR_FON_FLIN: u32 = 1 << 4;
pub const FFCR_FON_TRIG_EVT: u32 = 1 << 5;
pub const FFCR_FLUSH_MAN: u32 = 1 << 6;
pub const FFCR_TRIGON_TRIGIN: u32 = 1 << 8;
pub const FFCR_STOP_ON_FL: u32 = 1 << 12;
pub const FFSR_FT_STOPPED: u32 = 1 << 1;
/// What RRD returns once all captured data has been read.
pub const RRD_EMPTY: u32 = 0xFFFF_FFFF;

/// Polls before giving up on a status bit.
const POLLS: usize = 1000;

/// How the TMC was built.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConfigType {
    /// Embedded Trace Buffer: a sink with its own RAM.
    Etb,
    /// Embedded Trace Router: writes trace to system memory.
    Etr,
    /// Embedded Trace FIFO: a link with RAM that can also act as a buffer.
    Etf,
    Unknown(u8),
}

pub fn config_type(mem: &mut impl TargetMemory, base: u64) -> Result<ConfigType> {
    Ok(match (mem.read_u32(base + DEVID)? >> 6) & 0x3 {
        0 => ConfigType::Etb,
        1 => ConfigType::Etr,
        2 => ConfigType::Etf,
        other => ConfigType::Unknown(other as u8),
    })
}

/// Buffer size in bytes.
pub fn buffer_bytes(mem: &mut impl TargetMemory, base: u64) -> Result<u32> {
    Ok(mem.read_u32(base + RSZ)?.saturating_mul(4))
}

/// TMC registers changed by [`start_circular`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Restore {
    mode: u32,
    ffcr: u32,
    trg: u32,
}

/// Start capturing into the buffer in circular mode with the formatter on,
/// so several sources can share it (decode with
/// [`crate::tpiu::Deframer::frame_aligned`]).
pub fn start_circular(mem: &mut impl TargetMemory, base: u64) -> Result<Restore> {
    mem.write_u32(base + LAR, LAR_UNLOCK)?;
    let ctl = mem.read_u32(base + CTL)?;
    if ctl & CTL_CAPTURE != 0 {
        return Err(Error::Other(format!(
            "TMC at {base:#010x} is already capturing; another tool may be using it"
        )));
    }
    wait(mem, base + STS, STS_TMC_READY, true, "TMC ready")?;
    let restore = Restore {
        mode: mem.read_u32(base + MODE)?,
        ffcr: mem.read_u32(base + FFCR)?,
        trg: mem.read_u32(base + TRG)?,
    };
    mem.write_u32(base + MODE, MODE_CIRCULAR)?;
    mem.write_u32(
        base + FFCR,
        FFCR_EN_FMT | FFCR_EN_TI | FFCR_FON_FLIN | FFCR_FON_TRIG_EVT | FFCR_TRIGON_TRIGIN,
    )?;
    mem.write_u32(base + TRG, 0)?;
    mem.write_u32(base + CTL, CTL_CAPTURE)?;
    Ok(restore)
}

/// Captured trace and whether the buffer wrapped (older trace was overwritten).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Capture {
    pub data: Vec<u8>,
    pub wrapped: bool,
}

/// Flush, stop and read the buffer, then disable capture and restore the
/// registers. Data comes out oldest first, frame aligned.
pub fn stop_and_read(mem: &mut impl TargetMemory, base: u64, restore: Restore) -> Result<Capture> {
    mem.write_u32(base + LAR, LAR_UNLOCK)?;
    // Stop when the flush completes, then flush manually.
    let ffcr = mem.read_u32(base + FFCR)? | FFCR_STOP_ON_FL;
    mem.write_u32(base + FFCR, ffcr)?;
    mem.write_u32(base + FFCR, ffcr | FFCR_FLUSH_MAN)?;
    wait(mem, base + FFCR, FFCR_FLUSH_MAN, false, "flush")?;
    wait(mem, base + FFSR, FFSR_FT_STOPPED, true, "formatter stop")?;
    wait(mem, base + STS, STS_TMC_READY, true, "TMC ready")?;

    let wrapped = mem.read_u32(base + STS)? & STS_FULL != 0;
    let max_words = mem.read_u32(base + RSZ)?;
    let mut data = Vec::with_capacity(max_words as usize * 4);
    for _ in 0..max_words {
        let word = mem.read_u32(base + RRD)?;
        if word == RRD_EMPTY {
            break;
        }
        data.extend_from_slice(&word.to_le_bytes());
    }

    mem.write_u32(base + CTL, 0)?;
    mem.write_u32(base + MODE, restore.mode)?;
    mem.write_u32(base + FFCR, restore.ffcr)?;
    mem.write_u32(base + TRG, restore.trg)?;
    Ok(Capture { data, wrapped })
}

fn wait(mem: &mut impl TargetMemory, addr: u64, bit: u32, set: bool, what: &str) -> Result<()> {
    for _ in 0..POLLS {
        if (mem.read_u32(addr)? & bit != 0) == set {
            return Ok(());
        }
    }
    Err(Error::Other(format!(
        "TMC timed out waiting for {what} ({addr:#010x})"
    )))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::memory::fake::FakeMemory;

    const BASE: u64 = 0x5000;

    fn idle_etf() -> FakeMemory {
        let mut mem = FakeMemory::default();
        mem.set(BASE + DEVID, 2 << 6)
            .set(BASE + RSZ, 1024)
            .set(BASE + CTL, 0)
            .set(BASE + STS, STS_TMC_READY)
            .set(BASE + MODE, 2)
            .set(BASE + FFCR, 0)
            .set(BASE + FFSR, 0)
            .set(BASE + TRG, 0x10);
        mem
    }

    #[test]
    fn identifies_etf_and_size() {
        let mut mem = idle_etf();
        assert_eq!(config_type(&mut mem, BASE).unwrap(), ConfigType::Etf);
        assert_eq!(buffer_bytes(&mut mem, BASE).unwrap(), 4096);
    }

    #[test]
    fn captures_reads_until_empty_and_restores() {
        let mut mem = idle_etf();
        let restore = start_circular(&mut mem, BASE).unwrap();
        assert_eq!(mem.read_u32(BASE + MODE).unwrap(), MODE_CIRCULAR);
        assert_eq!(mem.read_u32(BASE + FFCR).unwrap(), 0x133);
        assert_eq!(mem.read_u32(BASE + CTL).unwrap(), CTL_CAPTURE);

        // Flush completes (FlushMan reads back clear), formatter stopped, buffer wrapped.
        mem.set(BASE + FFSR, FFSR_FT_STOPPED)
            .set(BASE + STS, STS_TMC_READY | STS_FULL);
        mem.sequences
            .insert(BASE + RRD, vec![0x0403_0201, 0x0807_0605, RRD_EMPTY]);
        // The fake stores the FlushMan write; make the poll see it cleared.
        mem.sequences.insert(BASE + FFCR, vec![0, FFCR_STOP_ON_FL]);
        let capture = stop_and_read(&mut mem, BASE, restore).unwrap();
        assert_eq!(capture.data, (1..=8).collect::<Vec<u8>>());
        assert!(capture.wrapped);
        assert_eq!(mem.read_u32(BASE + CTL).unwrap(), 0);
        assert_eq!(mem.read_u32(BASE + MODE).unwrap(), 2);
        assert_eq!(mem.read_u32(BASE + TRG).unwrap(), 0x10);
    }

    #[test]
    fn refuses_to_take_over_a_running_capture() {
        let mut mem = idle_etf();
        mem.set(BASE + CTL, CTL_CAPTURE);
        assert!(start_circular(&mut mem, BASE).is_err());
    }
}
