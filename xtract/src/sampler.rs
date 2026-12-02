//! Statistical PC sampling by polling DWT_PCSR from the host.
//!
//! Reading DWT_PCSR returns the address of a recently executed instruction
//! without halting the core, so repeated reads over SWD build a statistical
//! profile on any Cortex-M with a DWT that implements PCSR. The sample rate is
//! bounded by probe round-trip latency (typically 1-10 kHz), so this shows
//! where time goes, not exact control flow.

use crate::cortex_m::{self, DWT_PCSR};
use crate::{Result, TargetMemory};
use std::time::{Duration, Instant};

/// DWT_PCSR value when the core is halted or the sample is otherwise invalid.
pub const PCSR_NOT_SAMPLED: u32 = 0xFFFF_FFFF;

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
pub struct PcSample {
    pub pc: u32,
    /// Time since sampling started. For `DWT_PCSR` polling it is host time
    /// when the read completed; for [`crate::serial`] it is target time.
    pub at: Duration,
}

#[derive(Debug, Clone, Default)]
pub struct SampleRun {
    pub samples: Vec<PcSample>,
    /// Reads that returned no PC (core halted, sleeping or in debug state).
    pub not_sampled: u64,
    pub elapsed: Duration,
}

impl SampleRun {
    pub fn rate_hz(&self) -> f64 {
        let reads = self.samples.len() as f64 + self.not_sampled as f64;
        reads / self.elapsed.as_secs_f64().max(f64::EPSILON)
    }
}

/// When to stop sampling.
#[derive(Debug, Clone, Copy)]
pub struct Limits {
    pub duration: Duration,
    /// Stop after this many valid samples, if set.
    pub max_samples: Option<usize>,
}

/// Poll DWT_PCSR until a limit is reached.
pub fn sample_pcs(mem: &mut impl TargetMemory, limits: Limits) -> Result<SampleRun> {
    cortex_m::with_trace_enabled(mem, |mem| {
        let mut run = SampleRun::default();
        let start = Instant::now();
        loop {
            let pc = mem.read_u32(DWT_PCSR)?;
            let at = start.elapsed();
            if pc == PCSR_NOT_SAMPLED {
                run.not_sampled += 1;
            } else {
                run.samples.push(PcSample { pc, at });
            }
            let full = limits
                .max_samples
                .is_some_and(|max| run.samples.len() >= max);
            if full || at >= limits.duration {
                run.elapsed = at;
                return Ok(run);
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cortex_m::DEMCR;
    use crate::memory::fake::FakeMemory;

    #[test]
    fn collects_samples_and_skips_invalid_reads() {
        let mut mem = FakeMemory::default();
        mem.set(DEMCR, 0).set(DWT_PCSR, 0x0800_0100);
        mem.sequences
            .insert(DWT_PCSR, vec![0x0800_0000, PCSR_NOT_SAMPLED, 0x0800_0004]);
        let run = sample_pcs(
            &mut mem,
            Limits {
                duration: Duration::from_secs(60),
                max_samples: Some(4),
            },
        )
        .unwrap();
        let pcs: Vec<_> = run.samples.iter().map(|s| s.pc).collect();
        assert_eq!(
            pcs,
            vec![0x0800_0000, 0x0800_0004, 0x0800_0100, 0x0800_0100]
        );
        assert_eq!(run.not_sampled, 1);
        assert_eq!(mem.read_u32(DEMCR).unwrap(), 0);
    }
}
