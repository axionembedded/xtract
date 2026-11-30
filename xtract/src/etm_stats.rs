//! Packet-level summary of an ETMv3 capture.
//!
//! This doesn't need the program image: it counts instructions from atoms,
//! exceptions from branch packets, and where branches went. With
//! ETMCR.BranchOutput every taken branch carries its target, so counting
//! targets that are a function's first instruction gives call counts.

use crate::etmv3::Packet;
use crate::symbols::SymbolTable;
use std::collections::BTreeMap;

#[derive(Debug, Clone, Default)]
pub struct EtmReport {
    /// Packet counts by kind.
    pub packets: BTreeMap<&'static str, u64>,
    /// Instructions that executed (E atoms).
    pub executed: u64,
    /// Instructions whose condition failed (N atoms).
    pub condition_failed: u64,
    /// Address of each I-sync, in order.
    pub isyncs: Vec<u32>,
    /// Exception entries by exception number, from branch packets.
    pub exceptions: BTreeMap<u16, u64>,
    /// Taken-branch targets with a known full address, and how often.
    pub branch_targets: BTreeMap<u32, u64>,
    /// Branch packets seen before any I-sync (address not yet known).
    pub unknown_branches: u64,
}

impl EtmReport {
    pub fn instructions(&self) -> u64 {
        self.executed + self.condition_failed
    }

    pub fn branches(&self) -> u64 {
        self.branch_targets.values().sum()
    }

    /// Branches that landed on the first instruction of a function, by
    /// function: call counts, if branch output was on (otherwise only
    /// indirect calls and exception entries appear).
    pub fn function_entries(&self, symbols: &SymbolTable) -> Vec<(String, u64)> {
        let mut by_name: BTreeMap<String, u64> = BTreeMap::new();
        for (&addr, &count) in &self.branch_targets {
            if let Some(sym) = symbols.lookup(addr)
                && sym.address == addr
            {
                *by_name.entry(sym.name.clone()).or_default() += count;
            }
        }
        sorted(by_name)
    }

    /// All branch targets grouped by the function containing them.
    pub fn targets_by_function(&self, symbols: &SymbolTable) -> Vec<(String, u64)> {
        let mut by_name: BTreeMap<String, u64> = BTreeMap::new();
        for (&addr, &count) in &self.branch_targets {
            let name = symbols
                .lookup(addr)
                .map_or_else(|| format!("{addr:#010x}"), |s| s.name.clone());
            *by_name.entry(name).or_default() += count;
        }
        sorted(by_name)
    }
}

fn sorted(map: BTreeMap<String, u64>) -> Vec<(String, u64)> {
    let mut v: Vec<_> = map.into_iter().collect();
    v.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    v
}

pub fn analyze(packets: &[Packet]) -> EtmReport {
    let mut r = EtmReport::default();
    for p in packets {
        *r.packets.entry(p.kind()).or_default() += 1;
        match *p {
            Packet::Atoms { count, executed } => {
                let e = u64::from(executed.count_ones());
                r.executed += e;
                r.condition_failed += u64::from(count) - e;
            }
            Packet::ISync { address, .. } => r.isyncs.push(address),
            Packet::Branch {
                address,
                known,
                exception,
                ..
            } => {
                if let Some(e) = exception {
                    *r.exceptions.entry(e.number).or_default() += 1;
                }
                if known {
                    *r.branch_targets.entry(address).or_default() += 1;
                } else {
                    r.unknown_branches += 1;
                }
            }
            _ => {}
        }
    }
    r
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::etmv3::Exception;
    use crate::symbols::Symbol;

    fn branch(address: u32, exception: Option<u16>) -> Packet {
        Packet::Branch {
            address,
            bits: 32,
            known: true,
            exception: exception.map(|number| Exception {
                number,
                cancel_previous: false,
                resume: 0,
            }),
        }
    }

    #[test]
    fn counts_atoms_exceptions_and_function_entries() {
        let packets = [
            Packet::ASync,
            Packet::ISync {
                address: 0x100,
                thumb: true,
                reason: 1,
                cycle_count: None,
                context_id: None,
            },
            Packet::Atoms {
                count: 15,
                executed: 0x7FFF,
            },
            Packet::Atoms {
                count: 2,
                executed: 0b01,
            },
            branch(0x200, None),     // entry to `callee`
            branch(0x210, None),     // inside `callee`
            branch(0x300, Some(15)), // SysTick handler entry
            branch(0x200, None),
            Packet::Branch {
                address: 0,
                bits: 7,
                known: false,
                exception: None,
            },
        ];
        let r = analyze(&packets);
        assert_eq!((r.executed, r.condition_failed), (16, 1));
        assert_eq!(r.instructions(), 17);
        assert_eq!(r.exceptions[&15], 1);
        assert_eq!(r.unknown_branches, 1);
        assert_eq!(r.packets["Branch"], 5);

        let symbols = SymbolTable::new(vec![
            Symbol {
                name: "callee".into(),
                address: 0x200,
                size: 0x20,
            },
            Symbol {
                name: "SysTick".into(),
                address: 0x300,
                size: 0x10,
            },
        ]);
        assert_eq!(
            r.function_entries(&symbols),
            vec![("callee".to_string(), 2), ("SysTick".to_string(), 1)]
        );
        assert_eq!(
            r.targets_by_function(&symbols)[0],
            ("callee".to_string(), 3)
        );
    }
}
