//! Extract trace and profiling data from Arm Cortex-M targets so it can be
//! visualized on the host after the code has run.
//!
//! The crate is split so that most of it works without hardware:
//!
//! - [`memory`]: the [`TargetMemory`] trait every hardware access goes through.
//! - [`coresight`]: CoreSight ROM table walking and component identification.
//! - [`cortex_m`]: architected Cortex-M debug registers (CPUID, DEMCR, DWT).
//! - [`etm`], [`etm4`], [`etb`]: ETMv3/ETMv4 and ETB register maps and ETM programming.
//! - [`discover`]: capability discovery, i.e. which capture paths a target supports.
//! - [`sampler`]: statistical PC sampling through `DWT_PCSR`.
//! - [`serial`]: PC samples streamed over a UART by firmware using the
//!   `xtract-target` crate, for targets without a debug probe attached.
//! - [`itm`]: ITM/DWT packet decoding for SWO captures; [`swv`] summarizes them.
//! - [`tpiu`]: TPIU formatter frames, which carry ETM and ITM on one port.
//! - [`etmv3`]: ETMv3 packet decoding; [`etm_stats`] summarizes a capture.
//! - [`tmc`], [`funnel`]: on-chip trace buffers (ETB/ETF) and trace funnels.
//! - [`symbols`]: ELF symbol tables for turning addresses into function names.
//! - [`profile`]: aggregation and export (text, folded stacks, speedscope).
//! - [`export`]: decoded packets as JSON lines, and Perfetto timelines.
//! - [`probe`] (feature `probe`, on by default): [`TargetMemory`] over a probe-rs session.

pub mod coresight;
pub mod cortex_m;
pub mod discover;
pub mod error;
pub mod etb;
pub mod etm;
pub mod etm4;
pub mod etm_stats;
pub mod etmv3;
pub mod etmv4;
pub mod export;
pub mod funnel;
pub mod itm;
pub mod memory;
#[cfg(feature = "probe")]
pub mod probe;
pub mod profile;
pub mod sampler;
pub mod serial;
pub mod swv;
pub mod symbols;
pub mod tmc;
pub mod tpiu;

pub use error::{Error, Result};
pub use memory::TargetMemory;
