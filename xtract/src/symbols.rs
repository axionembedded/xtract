//! Map code addresses to function names using an ELF symbol table.

use crate::{Error, Result};
use object::{Object, ObjectSymbol, SymbolKind};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Symbol {
    /// Demangled name, without the Rust hash suffix.
    pub name: String,
    /// Start address, with the Thumb bit cleared.
    pub address: u32,
    pub size: u32,
}

impl Symbol {
    fn contains(&self, pc: u32) -> bool {
        pc >= self.address && pc - self.address < self.size
    }
}

/// Function symbols sorted by address.
#[derive(Debug, Clone, Default)]
pub struct SymbolTable {
    symbols: Vec<Symbol>,
}

impl SymbolTable {
    pub fn new(mut symbols: Vec<Symbol>) -> Self {
        symbols.retain(|s| s.size > 0);
        symbols.sort_by_key(|s| (s.address, std::cmp::Reverse(s.size)));
        symbols.dedup_by_key(|s| s.address);
        Self { symbols }
    }

    /// Read the function symbols of a firmware ELF file.
    pub fn from_elf(data: &[u8]) -> Result<Self> {
        let file = object::File::parse(data).map_err(|e| Error::Elf(e.to_string()))?;
        let symbols = file
            .symbols()
            .filter(|s| s.kind() == SymbolKind::Text && s.size() > 0)
            .filter_map(|s| {
                let raw = s.name().ok()?;
                Some(Symbol {
                    name: format!("{:#}", rustc_demangle::demangle(raw)),
                    address: (s.address() as u32) & !1,
                    size: s.size() as u32,
                })
            })
            .collect();
        Ok(Self::new(symbols))
    }

    pub fn len(&self) -> usize {
        self.symbols.len()
    }

    pub fn is_empty(&self) -> bool {
        self.symbols.is_empty()
    }

    /// The function containing `pc`.
    pub fn lookup(&self, pc: u32) -> Option<&Symbol> {
        let after = self.symbols.partition_point(|s| s.address <= pc);
        let candidate = self.symbols.get(after.checked_sub(1)?)?;
        candidate.contains(pc).then_some(candidate)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sym(name: &str, address: u32, size: u32) -> Symbol {
        Symbol {
            name: name.into(),
            address,
            size,
        }
    }

    #[test]
    fn looks_up_containing_function() {
        let table = SymbolTable::new(vec![
            sym("b", 0x200, 0x10),
            sym("a", 0x100, 0x20),
            sym("empty", 0x150, 0),
        ]);
        assert_eq!(table.len(), 2);
        assert_eq!(table.lookup(0x100).unwrap().name, "a");
        assert_eq!(table.lookup(0x11F).unwrap().name, "a");
        assert!(table.lookup(0x120).is_none(), "gap between functions");
        assert_eq!(table.lookup(0x20F).unwrap().name, "b");
        assert!(table.lookup(0x210).is_none());
        assert!(table.lookup(0x0FF).is_none());
    }

    #[test]
    fn rejects_non_elf() {
        assert!(SymbolTable::from_elf(b"not an elf").is_err());
    }
}
