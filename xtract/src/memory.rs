use crate::Result;

/// 32-bit access to the target's memory map.
///
/// Everything in xtract that touches hardware goes through this trait, so
/// discovery and sampling can be tested against a fake memory map and can run
/// over any transport (probe-rs, a GDB server, a target-side agent).
pub trait TargetMemory {
    fn read_u32(&mut self, address: u64) -> Result<u32>;
    fn write_u32(&mut self, address: u64, value: u32) -> Result<()>;
}

impl<T: TargetMemory + ?Sized> TargetMemory for &mut T {
    fn read_u32(&mut self, address: u64) -> Result<u32> {
        (**self).read_u32(address)
    }

    fn write_u32(&mut self, address: u64, value: u32) -> Result<()> {
        (**self).write_u32(address, value)
    }
}

#[cfg(test)]
pub(crate) mod fake {
    use super::TargetMemory;
    use crate::{Error, Result};
    use std::collections::HashMap;

    /// Sparse memory map for tests. Unmapped reads fail like a bus fault would.
    #[derive(Default)]
    pub struct FakeMemory {
        pub words: HashMap<u64, u32>,
        /// Values returned by successive reads of one address, before falling
        /// back to `words`.
        pub sequences: HashMap<u64, Vec<u32>>,
    }

    impl FakeMemory {
        pub fn set(&mut self, address: u64, value: u32) -> &mut Self {
            self.words.insert(address, value);
            self
        }
    }

    impl TargetMemory for FakeMemory {
        fn read_u32(&mut self, address: u64) -> Result<u32> {
            if let Some(seq) = self.sequences.get_mut(&address)
                && !seq.is_empty()
            {
                return Ok(seq.remove(0));
            }
            self.words.get(&address).copied().ok_or(Error::Memory {
                address,
                message: "unmapped".into(),
            })
        }

        fn write_u32(&mut self, address: u64, value: u32) -> Result<()> {
            self.words.insert(address, value);
            Ok(())
        }
    }
}
