//! Packet-level summary of an ETMv3 or ETMv4 capture.
//!
//! This doesn't need the program image: it counts atoms, exceptions, and
//! where branches went. With branch output/broadcast every taken branch
//! carries its target, so counting targets that are a function's first
//! instruction gives call counts.
//!
//! What an atom is differs between versions: ETMv3 emits one per traced
//! instruction, ETMv4 one per branch-type (P0) element, taken or not.

use crate::etmv3::Packet;
use crate::symbols::SymbolTable;
use std::collections::BTreeMap;

#[derive(Debug, Clone, Default)]
pub struct EtmReport {
    /// Packet counts by kind.
    pub packets: BTreeMap<&'static str, u64>,
    /// E atoms: executed instructions (ETMv3) or taken branches (ETMv4).
    pub executed: u64,
    /// N atoms: condition-failed instructions (ETMv3) or not-taken branches (ETMv4).
    pub condition_failed: u64,
    /// True for ETMv3, where every atom is an instruction.
    pub atoms_are_instructions: bool,
    /// Full-address sync points in order: I-syncs (ETMv3) or long address
    /// packets (ETMv4).
    pub isyncs: Vec<u32>,
    /// Exception entries by Cortex-M exception number.
    pub exceptions: BTreeMap<u16, u64>,
    /// ETMv4 exception entries with no Cortex-M vector (debug halt, lazy FP
    /// push, lockup) or a reserved type.
    pub other_exceptions: u64,
    /// Taken-branch targets with a known full address, and how often.
    pub branch_targets: BTreeMap<u32, u64>,
    /// Branch packets seen before any I-sync (address not yet known).
    pub unknown_branches: u64,
    /// ITM-style overflow packets (ETMv4): trace was lost.
    pub overflows: u64,
}

impl EtmReport {
    /// Total atoms: instructions for ETMv3, branch-type elements for ETMv4.
    pub fn atoms(&self) -> u64 {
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
    let mut r = EtmReport {
        atoms_are_instructions: true,
        ..EtmReport::default()
    };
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

/// Summarize ETMv4 packets.
pub fn analyze_v4(packets: &[crate::etmv4::Packet]) -> EtmReport {
    use crate::etmv4::{AddressKind, Packet as P, cortex_m_exception};
    let mut r = EtmReport::default();
    // Short and matched addresses are only meaningful after a full address.
    let mut known = false;
    for p in packets {
        *r.packets.entry(p.kind()).or_default() += 1;
        match *p {
            P::Atoms { count, executed } => {
                let e = u64::from(executed.count_ones());
                r.executed += e;
                r.condition_failed += u64::from(count) - e;
            }
            P::TraceInfo { .. } => known = false,
            P::Address { address, kind, .. } => {
                let value = address.value as u32;
                if matches!(kind, AddressKind::Long32 | AddressKind::Long64) {
                    known = true;
                    r.isyncs.push(value);
                }
                if known {
                    *r.branch_targets.entry(value).or_default() += 1;
                } else {
                    r.unknown_branches += 1;
                }
            }
            P::Exception { number, .. } => match cortex_m_exception(number) {
                Some(n) => *r.exceptions.entry(n).or_default() += 1,
                None => r.other_exceptions += 1,
            },
            P::Overflow => r.overflows += 1,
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
        assert_eq!(r.atoms(), 17);
        assert!(r.atoms_are_instructions);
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

    #[test]
    fn analyzes_etmv4_packets() {
        use crate::etmv4::{Address, AddressKind, Packet as P};
        let addr = |value, kind| P::Address {
            address: Address { value, thumb: true },
            kind,
            context: None,
        };
        let exc = |number| P::Exception {
            number,
            address_interp: 1,
            fault_pending: false,
        };
        let packets = [
            P::ASync,
            addr(0x10, AddressKind::Short { bits: 8 }), // before any full address
            addr(0x1000_0140, AddressKind::Long32),
            exc(15),
            exc(0x208), // IRQ8
            exc(0x18),  // debug halt: no vector
            addr(0x1000_014A, AddressKind::Short { bits: 8 }),
            P::Atoms {
                count: 3,
                executed: 0b101,
            },
            P::Overflow,
        ];
        let r = analyze_v4(&packets);
        assert!(!r.atoms_are_instructions);
        assert_eq!((r.executed, r.condition_failed), (2, 1));
        assert_eq!(r.isyncs, vec![0x1000_0140]);
        assert_eq!(r.unknown_branches, 1);
        assert_eq!(r.branches(), 2);
        assert_eq!(r.exceptions[&15], 1);
        assert_eq!(r.exceptions[&24], 1);
        assert_eq!(r.other_exceptions, 1);
        assert_eq!(r.overflows, 1);
    }
}
