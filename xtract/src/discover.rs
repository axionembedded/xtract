//! Find out which trace capture paths a target supports.

use crate::coresight::{Component, ComponentKind, walk_rom_table};
use crate::cortex_m::{self, CpuId, DwtInfo};
use crate::etm::{self, EtmId};
use crate::{Result, TargetMemory};
use std::fmt;

/// Number of DWT_PCSR reads used to decide whether PC sampling works.
const PCSR_PROBE_READS: usize = 8;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PcSampling {
    /// DWT_PCSR returned program counter values.
    Supported,
    /// DWT_PCSR read as zero: not implemented on this core.
    NotImplemented,
    /// DWT_PCSR read as 0xFFFFFFFF: core halted or in a state PCSR cannot sample.
    CoreNotRunning,
    /// No DWT, or DWT_PCSR could not be read.
    Unavailable,
}

/// Everything discovery learned about a target.
#[derive(Debug, Clone)]
pub struct Capabilities {
    pub cpu: Option<CpuId>,
    pub components: Vec<Component>,
    pub dwt: Option<DwtInfo>,
    pub pc_sampling: PcSampling,
    pub etm: Option<EtmId>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PathStatus {
    /// Works with the hardware attached now (a plain SWD probe).
    Available,
    /// The target supports it, but capture needs more hardware.
    NeedsHardware,
    Unavailable,
}

impl fmt::Display for PathStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Available => "available",
            Self::NeedsHardware => "needs extra hardware",
            Self::Unavailable => "unavailable",
        })
    }
}

/// One way of getting execution data off the target.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CapturePath {
    pub name: &'static str,
    pub status: PathStatus,
    pub detail: String,
}

impl Capabilities {
    pub fn has(&self, kind: ComponentKind) -> bool {
        self.find(kind).is_some()
    }

    pub fn find(&self, kind: ComponentKind) -> Option<&Component> {
        self.components.iter().find(|c| c.id.kind() == kind)
    }

    /// Capture paths in order of how much they reveal.
    pub fn capture_paths(&self) -> Vec<CapturePath> {
        let on_chip_buffer = self
            .components
            .iter()
            .find(|c| c.id.kind().is_on_chip_buffer());
        let mut paths = Vec::new();

        let etm = match (self.find(ComponentKind::Etm), on_chip_buffer) {
            (None, _) => (PathStatus::Unavailable, "no ETM on this target".to_string()),
            (Some(_), Some(buf)) => (
                PathStatus::Available,
                format!(
                    "{} at {:#010x} can store trace on-chip",
                    buf.id.kind(),
                    buf.id.base
                ),
            ),
            (Some(_), None) => (
                PathStatus::NeedsHardware,
                "ETM present but no on-chip buffer: needs a parallel trace probe \
                 (e.g. J-Trace, ORBTrace), or ETM over SWO at very limited bandwidth"
                    .to_string(),
            ),
        };
        paths.push(CapturePath {
            name: "ETM instruction trace",
            status: etm.0,
            detail: etm.1,
        });

        if on_chip_buffer.is_some_and(|c| c.id.kind() == ComponentKind::Mtb) {
            paths.push(CapturePath {
                name: "MTB branch trace",
                status: PathStatus::Available,
                detail: "branch trace into SRAM, read back over SWD".into(),
            });
        }

        let swo = self.has(ComponentKind::Itm) && self.has(ComponentKind::Tpiu);
        paths.push(CapturePath {
            name: "ITM/DWT over SWO",
            status: if swo {
                PathStatus::Available
            } else {
                PathStatus::Unavailable
            },
            detail: if swo {
                "software events, exception trace and periodic PC samples; \
                 needs a probe that captures SWO (ST-LINK/V2-1 and later do)"
                    .into()
            } else {
                "no ITM or no TPIU".into()
            },
        });

        let (status, detail) = match self.pc_sampling {
            PcSampling::Supported => (
                PathStatus::Available,
                "host polls DWT_PCSR over SWD: statistical profile, works with any probe".into(),
            ),
            PcSampling::CoreNotRunning => (
                PathStatus::Available,
                "DWT_PCSR present, but the core is halted or sleeping now".into(),
            ),
            PcSampling::NotImplemented => (
                PathStatus::Unavailable,
                "DWT_PCSR reads as zero (not implemented)".into(),
            ),
            PcSampling::Unavailable => (PathStatus::Unavailable, "no DWT".into()),
        };
        paths.push(CapturePath {
            name: "PC sampling over SWD",
            status,
            detail,
        });

        paths
    }
}

/// Probe the target. `rom_table_base` is normally the MEM-AP BASE register.
///
/// Discovery sets DEMCR.TRCENA while it runs (DWT and ETM registers need it)
/// and restores it afterwards. It does not halt the core or write any trace
/// configuration.
pub fn discover(mem: &mut impl TargetMemory, rom_table_base: u64) -> Result<Capabilities> {
    let components = walk_rom_table(mem, rom_table_base)?;
    let cpu = cortex_m::read_cpuid(mem).ok();
    let has_dwt = components.iter().any(|c| c.id.kind() == ComponentKind::Dwt);
    let etm_base = components
        .iter()
        .find(|c| c.id.kind() == ComponentKind::Etm)
        .map(|c| c.id.base);

    let (dwt, pc_sampling, etm) = cortex_m::with_trace_enabled(mem, |mem| {
        let dwt = if has_dwt {
            let baseline = cpu.is_some_and(CpuId::is_baseline);
            mem.read_u32(cortex_m::DWT_CTRL)
                .ok()
                .map(|ctrl| DwtInfo::decode(ctrl, baseline))
        } else {
            None
        };
        let pc_sampling = if has_dwt {
            probe_pcsr(mem)
        } else {
            PcSampling::Unavailable
        };
        let etm = etm_base.and_then(|base| mem.read_u32(base + etm::IDR).ok().map(EtmId));
        Ok((dwt, pc_sampling, etm))
    })?;

    Ok(Capabilities {
        cpu,
        components,
        dwt,
        pc_sampling,
        etm,
    })
}

fn probe_pcsr(mem: &mut impl TargetMemory) -> PcSampling {
    let mut saw_invalid = false;
    for _ in 0..PCSR_PROBE_READS {
        match mem.read_u32(cortex_m::DWT_PCSR) {
            Ok(0) => {}
            Ok(crate::sampler::PCSR_NOT_SAMPLED) => saw_invalid = true,
            Ok(_) => return PcSampling::Supported,
            Err(_) => return PcSampling::Unavailable,
        }
    }
    if saw_invalid {
        PcSampling::CoreNotRunning
    } else {
        PcSampling::NotImplemented
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::coresight::tests::{stm32f411, stm32l031};
    use crate::cortex_m::{CPUID, DEMCR, DWT_CTRL, DWT_PCSR};

    #[test]
    fn f411_has_etm_without_buffer_plus_swo_and_pc_sampling() {
        let mut mem = stm32f411();
        mem.set(CPUID, 0x410F_C241)
            .set(DEMCR, 0)
            .set(DWT_CTRL, 0x4000_0001)
            .set(DWT_PCSR, 0x0800_2944)
            .set(0xE004_1000 + etm::IDR, 0x4114_F250);
        let caps = discover(&mut mem, 0xE00F_F003).unwrap();
        assert_eq!(caps.etm.unwrap().to_string(), "ETMv3.5 rev 0");
        assert_eq!(caps.pc_sampling, PcSampling::Supported);
        let status: Vec<_> = caps
            .capture_paths()
            .iter()
            .map(|p| (p.name, p.status))
            .collect();
        assert_eq!(
            status,
            vec![
                ("ETM instruction trace", PathStatus::NeedsHardware),
                ("ITM/DWT over SWO", PathStatus::Available),
                ("PC sampling over SWD", PathStatus::Available),
            ]
        );
        assert_eq!(mem.read_u32(DEMCR).unwrap(), 0, "TRCENA restored");
    }

    #[test]
    fn l031_only_has_pc_sampling() {
        let mut mem = stm32l031();
        mem.set(CPUID, 0x410C_C601)
            .set(DEMCR, 0x0100_0000)
            .set(DWT_CTRL, 0x2000_0000)
            .set(DWT_PCSR, 0x0800_2516);
        let caps = discover(&mut mem, 0xF000_0003).unwrap();
        assert!(caps.etm.is_none());
        assert_eq!(caps.dwt.unwrap().comparators, 2);
        let available: Vec<_> = caps
            .capture_paths()
            .into_iter()
            .filter(|p| p.status == PathStatus::Available)
            .map(|p| p.name)
            .collect();
        assert_eq!(available, vec!["PC sampling over SWD"]);
    }

    #[test]
    fn halted_core_reports_pcsr_not_sampling() {
        let mut mem = stm32l031();
        mem.set(CPUID, 0x410C_C601)
            .set(DEMCR, 0)
            .set(DWT_CTRL, 0x2000_0000)
            .set(DWT_PCSR, 0xFFFF_FFFF);
        let caps = discover(&mut mem, 0xF000_0000).unwrap();
        assert_eq!(caps.pc_sampling, PcSampling::CoreNotRunning);
    }
}
