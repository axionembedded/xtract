//! CoreSight component identification and ROM table walking.
//!
//! Every CoreSight (and Cortex-M "generic IP") component occupies a 4 KB block
//! whose last 48 bytes hold the peripheral and component ID registers. ROM
//! tables list the base addresses of other components, so walking them from the
//! MEM-AP base address finds all the debug and trace hardware on a target.

use crate::{Result, TargetMemory};
use std::collections::HashSet;
use std::fmt;

const PIDR4: u64 = 0xFD0;
const PIDR0: u64 = 0xFE0;
const CIDR0: u64 = 0xFF0;
const DEVTYPE: u64 = 0xFCC;
const DEVARCH: u64 = 0xFBC;

const DEVARCH_PRESENT: u32 = 1 << 20;

/// Value written to a component's Lock Access Register (offset 0xFB0) to
/// unlock its programming registers.
pub const LAR_UNLOCK: u32 = 0xC5AC_CE55;
const ARM_JEP106: Jep106 = Jep106 {
    continuation: 4,
    code: 0x3B,
};
const ST_JEP106: Jep106 = Jep106 {
    continuation: 0,
    code: 0x20,
};

/// Maximum ROM table entries (ARM IHI 0029: 960 for a 4 KB class 0x1 table).
const MAX_ROM_ENTRIES: u64 = 960;
const MAX_DEPTH: usize = 8;

/// JEP106 manufacturer code of a component's designer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Jep106 {
    pub continuation: u8,
    pub code: u8,
}

impl fmt::Display for Jep106 {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match *self {
            ARM_JEP106 => f.write_str("Arm"),
            ST_JEP106 => f.write_str("STMicroelectronics"),
            Jep106 { continuation, code } => write!(f, "JEP106 {continuation}:{code:#04x}"),
        }
    }
}

/// Component class from CIDR1.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ComponentClass {
    GenericVerification,
    RomTable,
    CoreSight,
    PeripheralTestBlock,
    GenericIp,
    PrimeCell,
    Unknown(u8),
}

impl From<u8> for ComponentClass {
    fn from(class: u8) -> Self {
        match class {
            0x0 => Self::GenericVerification,
            0x1 => Self::RomTable,
            0x9 => Self::CoreSight,
            0xB => Self::PeripheralTestBlock,
            0xE => Self::GenericIp,
            0xF => Self::PrimeCell,
            other => Self::Unknown(other),
        }
    }
}

/// What a component is, as far as trace capture is concerned.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ComponentKind {
    RomTable,
    /// System Control Space (contains CPUID, DEMCR, NVIC...).
    Scs,
    /// Data Watchpoint and Trace unit.
    Dwt,
    /// Flash Patch and Breakpoint unit (BPU on ARMv6-M).
    Fpb,
    /// Instrumentation Trace Macrocell.
    Itm,
    /// Trace Port Interface Unit: parallel trace port and/or SWO.
    Tpiu,
    /// Embedded Trace Macrocell (processor instruction trace source).
    Etm,
    /// Embedded Trace Buffer (on-chip trace RAM).
    Etb,
    /// Trace Memory Controller (ETB/ETF/ETR configurations).
    Tmc,
    /// Micro Trace Buffer (Cortex-M0+/M23/M33 branch trace into SRAM).
    Mtb,
    /// Cross Trigger Interface.
    Cti,
    /// Trace funnel (merges trace streams).
    Funnel,
    Unknown,
}

impl ComponentKind {
    /// A sink that stores trace on-chip, readable after a run without a trace probe.
    pub fn is_on_chip_buffer(self) -> bool {
        matches!(self, Self::Etb | Self::Tmc | Self::Mtb)
    }
}

impl fmt::Display for ComponentKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let s = match self {
            Self::RomTable => "ROM table",
            Self::Scs => "SCS (System Control Space)",
            Self::Dwt => "DWT (Data Watchpoint and Trace)",
            Self::Fpb => "FPB/BPU (breakpoints)",
            Self::Itm => "ITM (Instrumentation Trace Macrocell)",
            Self::Tpiu => "TPIU (Trace Port Interface Unit)",
            Self::Etm => "ETM (Embedded Trace Macrocell)",
            Self::Etb => "ETB (Embedded Trace Buffer)",
            Self::Tmc => "TMC (Trace Memory Controller)",
            Self::Mtb => "MTB (Micro Trace Buffer)",
            Self::Cti => "CTI (Cross Trigger Interface)",
            Self::Funnel => "Trace funnel",
            Self::Unknown => "unknown",
        };
        f.write_str(s)
    }
}

/// Identification registers of one component.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ComponentId {
    /// Base address of the component's 4 KB block.
    pub base: u64,
    pub class: ComponentClass,
    /// PIDR0..PIDR7 combined (bits 0..63).
    pub peripheral_id: u64,
    /// DEVTYPE, for CoreSight-class components.
    pub devtype: Option<u8>,
    /// DEVARCH, for CoreSight-class components that implement it.
    pub devarch: Option<u32>,
}

impl ComponentId {
    pub fn part(&self) -> u16 {
        (self.peripheral_id & 0xFFF) as u16
    }

    pub fn revision(&self) -> u8 {
        ((self.peripheral_id >> 20) & 0xF) as u8
    }

    /// Designer, if the ID uses a JEP106 code (it always should).
    pub fn designer(&self) -> Option<Jep106> {
        let uses_jep106 = (self.peripheral_id >> 19) & 1 == 1;
        uses_jep106.then_some(Jep106 {
            continuation: ((self.peripheral_id >> 32) & 0xF) as u8,
            code: ((self.peripheral_id >> 12) & 0x7F) as u8,
        })
    }

    pub fn kind(&self) -> ComponentKind {
        if self.class == ComponentClass::RomTable {
            return ComponentKind::RomTable;
        }
        if self.designer() == Some(ARM_JEP106)
            && let Some(kind) = arm_part_kind(self.part())
        {
            return kind;
        }
        if let Some(devarch) = self.devarch
            && let Some(kind) = devarch_kind(devarch)
        {
            return kind;
        }
        if let Some(devtype) = self.devtype {
            return devtype_kind(devtype);
        }
        ComponentKind::Unknown
    }
}

/// Known Arm part numbers. Covers Cortex-M0/M0+/M3/M4/M7 components and the
/// common SoC-600/400 trace components.
fn arm_part_kind(part: u16) -> Option<ComponentKind> {
    use ComponentKind::*;
    Some(match part {
        0x000 | 0x008 | 0x00C => Scs,
        0x001 => Itm,
        0x002 | 0x00A => Dwt,
        0x003 | 0x00B | 0x00E => Fpb,
        0x4C0 | 0x4C3 | 0x4C4 | 0x4C7 => RomTable,
        0x906 => Cti,
        0x907 => Etb,
        0x908 => Funnel,
        0x912 | 0x914 | 0x923 | 0x9A1 => Tpiu,
        0x924 | 0x925 | 0x975 => Etm,
        0x932 => Mtb,
        0x961 => Tmc,
        _ => return None,
    })
}

/// DEVARCH architecture IDs from Arm (ARMv8-M components report these).
fn devarch_kind(devarch: u32) -> Option<ComponentKind> {
    let architect = devarch >> 21;
    if devarch & DEVARCH_PRESENT == 0 || architect != 0x23B {
        return None;
    }
    use ComponentKind::*;
    Some(match devarch & 0xFFFF {
        0x0AF7 => RomTable,
        0x1A01 => Itm,
        0x1A02 => Dwt,
        0x1A03 => Fpb,
        0x1A14 => Cti,
        0x4A13 => Etm,
        _ => return None,
    })
}

/// CoreSight DEVTYPE: bits [3:0] major type, bits [7:4] sub type.
fn devtype_kind(devtype: u8) -> ComponentKind {
    use ComponentKind::*;
    match (devtype & 0xF, devtype >> 4) {
        (0x1, 0x1) => Tpiu,
        (0x1, 0x2) => Etb,
        (0x1, 0x3) => Mtb,
        (0x2, 0x1) => Funnel,
        (0x2, 0x3) => Tmc,
        (0x3, 0x1) => Etm,
        (0x4, 0x1) => Cti,
        _ => Unknown,
    }
}

/// A component found while walking ROM tables.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Component {
    pub id: ComponentId,
    /// Nesting depth: 0 for the top-level ROM table.
    pub depth: usize,
    /// Index of the MEM-AP the component is reached through. SoCs such as
    /// the STM32H7 put the CPU's components and the system trace components
    /// (funnels, trace buffers) behind different access ports.
    pub ap: u8,
}

/// Read the ID registers of the component at `base`.
///
/// Returns `Ok(None)` when the block does not carry a valid component ID
/// preamble.
pub fn read_component_id(mem: &mut impl TargetMemory, base: u64) -> Result<Option<ComponentId>> {
    let mut cidr = [0u8; 4];
    for (i, byte) in cidr.iter_mut().enumerate() {
        *byte = (mem.read_u32(base + CIDR0 + 4 * i as u64)? & 0xFF) as u8;
    }
    if cidr[0] != 0x0D || cidr[1] & 0x0F != 0 || cidr[2] != 0x05 || cidr[3] != 0xB1 {
        return Ok(None);
    }
    let class = ComponentClass::from(cidr[1] >> 4);

    let mut peripheral_id = 0u64;
    for i in 0..4u64 {
        let lo = mem.read_u32(base + PIDR0 + 4 * i)? & 0xFF;
        let hi = mem.read_u32(base + PIDR4 + 4 * i)? & 0xFF;
        peripheral_id |= u64::from(lo) << (8 * i);
        peripheral_id |= u64::from(hi) << (8 * (i + 4));
    }

    let (devtype, devarch) = if class == ComponentClass::CoreSight {
        let devtype = (mem.read_u32(base + DEVTYPE)? & 0xFF) as u8;
        let devarch = mem.read_u32(base + DEVARCH)?;
        (
            Some(devtype),
            (devarch & DEVARCH_PRESENT != 0).then_some(devarch),
        )
    } else {
        (None, None)
    };

    Ok(Some(ComponentId {
        base,
        class,
        peripheral_id,
        devtype,
        devarch,
    }))
}

/// Walk the ROM table at `base` and every table it references, depth first.
///
/// Entries whose component cannot be read are skipped rather than aborting the
/// walk, since vendors sometimes list components that are powered down.
pub fn walk_rom_table(mem: &mut impl TargetMemory, base: u64) -> Result<Vec<Component>> {
    walk_rom_table_on_ap(mem, base, 0)
}

/// [`walk_rom_table`] for a ROM table behind access port `ap`; the
/// components found are tagged with it.
pub fn walk_rom_table_on_ap(
    mem: &mut impl TargetMemory,
    base: u64,
    ap: u8,
) -> Result<Vec<Component>> {
    let mut found = Vec::new();
    let mut visited = HashSet::new();
    walk(mem, base & !0xFFF, 0, ap, &mut found, &mut visited)?;
    Ok(found)
}

fn walk(
    mem: &mut impl TargetMemory,
    base: u64,
    depth: usize,
    ap: u8,
    found: &mut Vec<Component>,
    visited: &mut HashSet<u64>,
) -> Result<()> {
    if depth > MAX_DEPTH || !visited.insert(base) {
        return Ok(());
    }
    let id = match read_component_id(mem, base) {
        Ok(Some(id)) => id,
        Ok(None) | Err(_) if depth > 0 => return Ok(()),
        Ok(None) => {
            return Err(crate::Error::Other(format!(
                "no CoreSight component ID at ROM table base {base:#010x}"
            )));
        }
        Err(e) => return Err(e),
    };
    let is_table = id.kind() == ComponentKind::RomTable;
    found.push(Component { id, depth, ap });
    if !is_table {
        return Ok(());
    }

    for index in 0..MAX_ROM_ENTRIES {
        let entry = mem.read_u32(base + 4 * index)?;
        if entry == 0 {
            break;
        }
        if entry & 1 == 0 {
            continue; // Entry present in the table but component not present.
        }
        let offset = i64::from((entry & 0xFFFF_F000) as i32);
        let child = (base as i64).wrapping_add(offset) as u64 & 0xFFFF_FFFF;
        walk(mem, child, depth + 1, ap, found, visited)?;
    }
    Ok(())
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::memory::fake::FakeMemory;

    /// Write a component's ID registers. `pid` is PIDR0..7 combined.
    pub fn add_component(mem: &mut FakeMemory, base: u64, class: u8, pid: u64) {
        let cid = [0x0D, u32::from(class) << 4, 0x05, 0xB1];
        for (i, v) in cid.iter().enumerate() {
            mem.set(base + CIDR0 + 4 * i as u64, *v);
        }
        for i in 0..4u64 {
            mem.set(base + PIDR0 + 4 * i, ((pid >> (8 * i)) & 0xFF) as u32);
            mem.set(base + PIDR4 + 4 * i, ((pid >> (8 * (i + 4))) & 0xFF) as u32);
        }
        if class == 0x9 {
            mem.set(base + DEVARCH, 0);
        }
    }

    /// Memory map matching what a NUCLEO-F411RE reported (OpenOCD `dap info`).
    pub fn stm32f411() -> FakeMemory {
        let mut mem = FakeMemory::default();
        let rom = 0xE00F_F000;
        add_component(&mut mem, rom, 0x1, 0x0000_000A_0411);
        let entries = [
            0xFFF0_F003u32, // SCS  0xE000E000
            0xFFF0_2003,    // DWT  0xE0001000
            0xFFF0_3003,    // FPB  0xE0002000
            0xFFF0_1003,    // ITM  0xE0000000
            0xFFF4_1003,    // TPIU 0xE0040000
            0xFFF4_2003,    // ETM  0xE0041000
            0,
        ];
        for (i, e) in entries.iter().enumerate() {
            mem.set(rom + 4 * i as u64, *e);
        }
        add_component(&mut mem, 0xE000_E000, 0xE, 0x04_000B_B00C);
        add_component(&mut mem, 0xE000_1000, 0xE, 0x04_003B_B002);
        add_component(&mut mem, 0xE000_2000, 0xE, 0x04_002B_B003);
        add_component(&mut mem, 0xE000_0000, 0xE, 0x04_003B_B001);
        add_component(&mut mem, 0xE004_0000, 0x9, 0x04_000B_B9A1);
        mem.set(0xE004_0000 + DEVTYPE, 0x11);
        add_component(&mut mem, 0xE004_1000, 0x9, 0x04_000B_B925);
        mem.set(0xE004_1000 + DEVTYPE, 0x13);
        mem
    }

    /// Memory map matching what a NUCLEO-L031K6 reported: a vendor table at
    /// 0xF0000000 pointing at the Cortex-M0+ table, plus a not-present entry.
    pub fn stm32l031() -> FakeMemory {
        let mut mem = FakeMemory::default();
        let top = 0xF000_0000;
        add_component(&mut mem, top, 0x1, 0x0000_000A_0425);
        mem.set(top, 0xF00F_F003)
            .set(top + 4, 0x0020_0002)
            .set(top + 8, 0);
        let rom = 0xE00F_F000;
        add_component(&mut mem, rom, 0x1, 0x04_000B_B4C0);
        mem.set(rom, 0xFFF0_F003)
            .set(rom + 4, 0xFFF0_2003)
            .set(rom + 8, 0xFFF0_3003)
            .set(rom + 12, 0);
        add_component(&mut mem, 0xE000_E000, 0xE, 0x04_000B_B008);
        add_component(&mut mem, 0xE000_1000, 0xE, 0x04_000B_B00A);
        add_component(&mut mem, 0xE000_2000, 0xE, 0x04_000B_B00B);
        mem
    }

    #[test]
    fn walks_f411_rom_table() {
        let mut mem = stm32f411();
        let found = walk_rom_table(&mut mem, 0xE00F_F003).unwrap();
        let kinds: Vec<_> = found.iter().map(|c| (c.id.base, c.id.kind())).collect();
        use ComponentKind::*;
        assert_eq!(
            kinds,
            vec![
                (0xE00F_F000, RomTable),
                (0xE000_E000, Scs),
                (0xE000_1000, Dwt),
                (0xE000_2000, Fpb),
                (0xE000_0000, Itm),
                (0xE004_0000, Tpiu),
                (0xE004_1000, Etm),
            ]
        );
        assert_eq!(found[0].id.designer(), Some(ST_JEP106));
        assert_eq!(found[0].id.part(), 0x411);
        assert_eq!(found[6].id.designer(), Some(ARM_JEP106));
        assert!(found.iter().all(|c| !c.id.kind().is_on_chip_buffer()));
    }

    #[test]
    fn walks_nested_l031_rom_table_and_skips_absent_entries() {
        let mut mem = stm32l031();
        let found = walk_rom_table(&mut mem, 0xF000_0003).unwrap();
        let kinds: Vec<_> = found.iter().map(|c| (c.depth, c.id.kind())).collect();
        use ComponentKind::*;
        assert_eq!(
            kinds,
            vec![(0, RomTable), (1, RomTable), (2, Scs), (2, Dwt), (2, Fpb)]
        );
    }

    #[test]
    fn classifies_coresight_components_by_devtype_when_part_unknown() {
        let mut mem = FakeMemory::default();
        // Non-Arm designer, CoreSight class, DEVTYPE = trace buffer.
        add_component(
            &mut mem,
            0x1000,
            0x9,
            0x00_0000_0123 | (1 << 19) | (0x55 << 12),
        );
        mem.set(0x1000 + DEVTYPE, 0x21);
        let id = read_component_id(&mut mem, 0x1000).unwrap().unwrap();
        assert_eq!(id.kind(), ComponentKind::Etb);
        assert!(id.kind().is_on_chip_buffer());
    }

    #[test]
    fn missing_preamble_at_root_is_an_error() {
        let mut mem = FakeMemory::default();
        for i in 0..4 {
            mem.set(0x2000 + CIDR0 + 4 * i, 0);
        }
        assert!(walk_rom_table(&mut mem, 0x2000).is_err());
    }
}
