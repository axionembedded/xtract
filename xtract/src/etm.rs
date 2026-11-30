//! Embedded Trace Macrocell registers (ETMv3, as on Cortex-M3/M4), as offsets
//! from the ETM base address. ETMv4 shares the ID field layout at `IDR`
//! (TRCIDR1), which is what [`EtmId`] relies on.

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

/// Value written to LAR to unlock the ETM's programming registers.
pub const LAR_UNLOCK: u32 = 0xC5AC_CE55;

/// CR bits.
pub const CR_POWER_DOWN: u32 = 1 << 0;
pub const CR_PROGRAMMING: u32 = 1 << 10;
pub const CR_ETM_ENABLE: u32 = 1 << 11;
/// SR bits.
pub const SR_PROG_BIT: u32 = 1 << 1;
/// CCR bit 31: ETMIDR is present.
pub const CCR_ID_REGISTER_PRESENT: u32 = 1 << 31;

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
