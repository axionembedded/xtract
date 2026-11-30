//! Turn PC samples into a profile and export it.

use crate::sampler::PcSample;
use crate::symbols::SymbolTable;
use std::collections::HashMap;

/// Label for a sample whose PC is not inside any known function.
pub const UNKNOWN: &str = "[unknown]";

/// Name the function containing `pc`, or the raw address when there are no symbols.
pub fn label(pc: u32, symbols: Option<&SymbolTable>) -> String {
    match symbols {
        Some(table) => table
            .lookup(pc)
            .map_or_else(|| UNKNOWN.to_string(), |s| s.name.clone()),
        None => format!("{pc:#010x}"),
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProfileEntry {
    pub name: String,
    pub samples: u64,
}

/// Flat profile: samples per function, most samples first.
#[derive(Debug, Clone, Default)]
pub struct Profile {
    pub entries: Vec<ProfileEntry>,
    pub total: u64,
}

impl Profile {
    pub fn build(samples: &[PcSample], symbols: Option<&SymbolTable>) -> Self {
        let mut counts: HashMap<String, u64> = HashMap::new();
        for s in samples {
            *counts.entry(label(s.pc, symbols)).or_default() += 1;
        }
        let mut entries: Vec<_> = counts
            .into_iter()
            .map(|(name, samples)| ProfileEntry { name, samples })
            .collect();
        entries.sort_by(|a, b| b.samples.cmp(&a.samples).then_with(|| a.name.cmp(&b.name)));
        Self {
            entries,
            total: samples.len() as u64,
        }
    }

    pub fn percent(&self, entry: &ProfileEntry) -> f64 {
        100.0 * entry.samples as f64 / self.total.max(1) as f64
    }

    /// Folded-stack format (`name count` per line), read by flamegraph.pl,
    /// inferno and speedscope.
    pub fn to_folded(&self) -> String {
        self.entries
            .iter()
            .map(|e| format!("{} {}\n", e.name.replace(';', ":"), e.samples))
            .collect()
    }
}

/// Export samples in speedscope's file format, in time order, so speedscope's
/// timeline view shows which function was running when.
///
/// Each sample is weighted by the host time until the next sample, in
/// microseconds. Samples carry no call stacks, so each is a single frame.
pub fn to_speedscope(
    samples: &[PcSample],
    symbols: Option<&SymbolTable>,
    name: &str,
) -> serde_json::Value {
    let mut frame_index: HashMap<String, usize> = HashMap::new();
    let mut frames = Vec::new();
    let mut stacks = Vec::with_capacity(samples.len());
    let mut weights = Vec::with_capacity(samples.len());

    for (i, s) in samples.iter().enumerate() {
        let label = label(s.pc, symbols);
        let index = *frame_index.entry(label.clone()).or_insert_with(|| {
            frames.push(serde_json::json!({ "name": label }));
            frames.len() - 1
        });
        stacks.push(serde_json::json!([index]));
        let next = samples.get(i + 1).map_or(s.at, |n| n.at);
        weights.push((next - s.at).as_micros() as u64);
    }
    let end: u64 = weights.iter().sum();

    serde_json::json!({
        "$schema": "https://www.speedscope.app/file-format-schema.json",
        "shared": { "frames": frames },
        "profiles": [{
            "type": "sampled",
            "name": name,
            "unit": "microseconds",
            "startValue": 0,
            "endValue": end,
            "samples": stacks,
            "weights": weights,
        }],
        "exporter": concat!("xtract ", env!("CARGO_PKG_VERSION")),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::symbols::Symbol;
    use std::time::Duration;

    fn samples(pcs: &[u32]) -> Vec<PcSample> {
        pcs.iter()
            .enumerate()
            .map(|(i, &pc)| PcSample {
                pc,
                at: Duration::from_micros(100 * i as u64),
            })
            .collect()
    }

    fn table() -> SymbolTable {
        SymbolTable::new(vec![
            Symbol {
                name: "heavy".into(),
                address: 0x100,
                size: 0x40,
            },
            Symbol {
                name: "light".into(),
                address: 0x200,
                size: 0x40,
            },
        ])
    }

    #[test]
    fn aggregates_by_function() {
        let s = samples(&[0x100, 0x104, 0x130, 0x200, 0x999]);
        let table = table();
        let p = Profile::build(&s, Some(&table));
        let got: Vec<_> = p
            .entries
            .iter()
            .map(|e| (e.name.as_str(), e.samples))
            .collect();
        assert_eq!(got, vec![("heavy", 3), (UNKNOWN, 1), ("light", 1)]);
        assert_eq!(p.percent(&p.entries[0]), 60.0);
        assert_eq!(p.to_folded(), "heavy 3\n[unknown] 1\nlight 1\n");
    }

    #[test]
    fn falls_back_to_addresses_without_symbols() {
        let p = Profile::build(&samples(&[0x0800_0000]), None);
        assert_eq!(p.entries[0].name, "0x08000000");
    }

    #[test]
    fn speedscope_export_is_time_ordered() {
        let table = table();
        let v = to_speedscope(&samples(&[0x100, 0x200, 0x100]), Some(&table), "run");
        assert_eq!(v["shared"]["frames"][1]["name"], "light");
        assert_eq!(
            v["profiles"][0]["samples"],
            serde_json::json!([[0], [1], [0]])
        );
        assert_eq!(
            v["profiles"][0]["weights"],
            serde_json::json!([100, 100, 0])
        );
        assert_eq!(v["profiles"][0]["endValue"], 200);
    }
}
