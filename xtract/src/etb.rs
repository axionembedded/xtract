//! Embedded Trace Buffer registers, as offsets from the ETB base address.
//!
//! ETBs are optional SoC components; find one with
//! [`crate::coresight::walk_rom_table`] rather than assuming an address.

pub const RDP: u64 = 0x004; // RAM Depth (in 32-bit words)
pub const STS: u64 = 0x00C; // Status
pub const RRD: u64 = 0x010; // RAM Read Data
pub const RRP: u64 = 0x014; // RAM Read Pointer
pub const RWP: u64 = 0x018; // RAM Write Pointer
pub const TRG: u64 = 0x01C; // Trigger Counter
pub const CTL: u64 = 0x020; // Control
pub const FFSR: u64 = 0x300; // Formatter and Flush Status
pub const FFCR: u64 = 0x304; // Formatter and Flush Control

/// STS bits.
pub const STS_FULL: u32 = 1 << 0;
pub const STS_TRIGGERED: u32 = 1 << 1;
pub const STS_ACQ_COMP: u32 = 1 << 2;
pub const STS_FT_EMPTY: u32 = 1 << 3;
/// CTL bit 0: enable trace capture.
pub const CTL_TRACE_CAPTURE_EN: u32 = 1 << 0;
/// FFCR bits.
pub const FFCR_EN_FTC: u32 = 1 << 0;
pub const FFCR_STOP_FL: u32 = 1 << 12;
