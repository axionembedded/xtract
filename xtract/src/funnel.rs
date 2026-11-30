//! CoreSight trace funnel: merges several trace sources (ETM, ITM, ...) into
//! one stream for a sink (TPIU, ETF). Each input port must be enabled, and
//! SoCs such as the STM32H7 disable them all at reset.

use crate::coresight::LAR_UNLOCK;
use crate::{Result, TargetMemory};

/// Funnel Control: bits 7:0 enable slave ports 0..7, bits 11:8 hold time.
pub const CTRL: u64 = 0x000;
/// Device configuration: bits 3:0 number of slave ports.
pub const DEVID: u64 = 0xFC8;
pub const LAR: u64 = 0xFB0;

/// Number of input ports the funnel has (DEVID.PORTCOUNT; 0 means 8).
pub fn port_count(mem: &mut impl TargetMemory, base: u64) -> Result<u8> {
    let n = (mem.read_u32(base + DEVID)? & 0xF) as u8;
    Ok(if n == 0 { 8 } else { n })
}

/// Enable every input port of the funnel at `base`, returning the previous
/// control value for [`restore`].
///
/// Which port a given source is wired to is SoC-specific and not
/// discoverable, so all ports are enabled; ports with nothing driving them
/// contribute no data.
pub fn enable_all(mem: &mut impl TargetMemory, base: u64) -> Result<u32> {
    mem.write_u32(base + LAR, LAR_UNLOCK)?;
    let previous = mem.read_u32(base + CTRL)?;
    let ports = port_count(mem, base)?;
    let mask = if ports >= 8 {
        0xFF
    } else {
        (1u32 << ports) - 1
    };
    mem.write_u32(base + CTRL, previous | mask)?;
    Ok(previous)
}

pub fn restore(mem: &mut impl TargetMemory, base: u64, previous: u32) -> Result<()> {
    mem.write_u32(base + LAR, LAR_UNLOCK)?;
    mem.write_u32(base + CTRL, previous)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::memory::fake::FakeMemory;

    #[test]
    fn enables_present_ports_and_restores() {
        let mut mem = FakeMemory::default();
        // Hold time 3 (bits 11:8), no ports enabled, 2 ports present.
        mem.set(0x1000 + CTRL, 0x300).set(0x1000 + DEVID, 0x2);
        let prev = enable_all(&mut mem, 0x1000).unwrap();
        assert_eq!(mem.read_u32(0x1000 + CTRL).unwrap(), 0x303);
        restore(&mut mem, 0x1000, prev).unwrap();
        assert_eq!(mem.read_u32(0x1000 + CTRL).unwrap(), 0x300);
    }

    #[test]
    fn port_count_zero_means_eight() {
        let mut mem = FakeMemory::default();
        mem.set(DEVID, 0);
        assert_eq!(port_count(&mut mem, 0).unwrap(), 8);
    }
}
