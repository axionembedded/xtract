//! Target access through probe-rs.

use crate::{Error, Result, TargetMemory};
use probe_rs::architecture::arm::dp::DpAddress;
use probe_rs::architecture::arm::memory::ArmMemoryInterface;
use probe_rs::config::TargetSelector;
use probe_rs::probe::DebugProbeInfo;
use probe_rs::probe::list::Lister;
use probe_rs::{Permissions, Session};

pub use probe_rs;

/// Debug probes connected to this machine.
pub fn list_probes() -> Vec<DebugProbeInfo> {
    Lister::new().list_all()
}

#[derive(Debug, Clone, Default)]
pub struct ConnectOptions {
    /// Probe serial number, or a probe-rs selector (`VID:PID` or `VID:PID:SERIAL`).
    /// Required when more than one probe is connected.
    pub probe: Option<String>,
    /// probe-rs chip name (e.g. `STM32F411RETx`, or a generic core such as
    /// `Cortex-M4`). When omitted, probe-rs auto-detection is tried first, then
    /// [`GENERIC_CHIP`].
    pub chip: Option<String>,
    pub speed_khz: Option<u32>,
    /// Assert reset while attaching; needed if the firmware disabled SWD pins.
    pub under_reset: bool,
}

/// probe-rs target used when the chip is not given and cannot be detected.
///
/// xtract only reads and writes memory through the MEM-AP, which does not
/// depend on the core type, so the ARMv6-M generic target works on every
/// Cortex-M (verified on Cortex-M0+ and Cortex-M4).
pub const GENERIC_CHIP: &str = "Cortex-M0";

/// Attach to a target without halting it.
///
/// Returns the session and whether it fell back to [`GENERIC_CHIP`].
pub fn connect(options: &ConnectOptions) -> Result<(Session, bool)> {
    match &options.chip {
        Some(chip) => Ok((attach(options, TargetSelector::from(chip.as_str()))?, false)),
        None => match attach(options, TargetSelector::Auto) {
            Ok(session) => Ok((session, false)),
            Err(_) => Ok((attach(options, TargetSelector::from(GENERIC_CHIP))?, true)),
        },
    }
}

fn attach(options: &ConnectOptions, target: TargetSelector) -> Result<Session> {
    let mut probe = open_probe(options)?;
    if let Some(khz) = options.speed_khz {
        probe.set_speed(khz)?;
    }
    let session = if options.under_reset {
        probe.attach_under_reset(target, Permissions::default())?
    } else {
        probe.attach(target, Permissions::default())?
    };
    Ok(session)
}

fn open_probe(options: &ConnectOptions) -> Result<probe_rs::probe::Probe> {
    let probes = list_probes();
    let info = match &options.probe {
        Some(wanted) => probes
            .iter()
            .find(|p| p.serial_number.as_deref() == Some(wanted.as_str()))
            .cloned(),
        None => match probes.as_slice() {
            [one] => Some(one.clone()),
            [] => return Err(Error::Other("no debug probe found".into())),
            many => {
                let list: Vec<_> = many.iter().map(describe_probe).collect();
                return Err(Error::Other(format!(
                    "{} probes connected; pick one with --probe <serial>:\n  {}",
                    many.len(),
                    list.join("\n  ")
                )));
            }
        },
    };
    let probe = match (info, &options.probe) {
        (Some(info), _) => info.open()?,
        (None, Some(selector)) => {
            let selector: probe_rs::probe::DebugProbeSelector = selector
                .parse()
                .map_err(|e| Error::Other(format!("probe '{selector}' not found: {e}")))?;
            Lister::new().open(selector)?
        }
        (None, None) => unreachable!("handled above"),
    };
    Ok(probe)
}

pub fn describe_probe(p: &DebugProbeInfo) -> String {
    format!(
        "{} (serial {}, {:04x}:{:04x})",
        p.identifier,
        p.serial_number.as_deref().unwrap_or("none"),
        p.vendor_id,
        p.product_id
    )
}

/// Memory accessed through a MEM-AP. Reads do not halt the core.
pub struct ApMemory<'a> {
    inner: Box<dyn ArmMemoryInterface + 'a>,
}

impl TargetMemory for ApMemory<'_> {
    fn read_u32(&mut self, address: u64) -> Result<u32> {
        self.inner.read_word_32(address).map_err(|e| Error::Memory {
            address,
            message: e.to_string(),
        })
    }

    fn write_u32(&mut self, address: u64, value: u32) -> Result<()> {
        self.inner
            .write_word_32(address, value)
            .map_err(|e| Error::Memory {
                address,
                message: e.to_string(),
            })
    }
}

/// The first MEM-AP that has a debug base address, with that address (the
/// root ROM table).
pub fn system_memory(session: &mut Session) -> Result<(ApMemory<'_>, u64)> {
    let interface = session.get_arm_interface()?;
    let mut chosen = None;
    for ap in interface.access_ports(DpAddress::Default)? {
        let Ok(mut memory) = interface.memory_interface(&ap) else {
            continue;
        };
        if let Ok(base) = memory.base_address()
            && base != 0
        {
            chosen = Some((ap, base));
            break;
        }
    }
    let (ap, base) =
        chosen.ok_or_else(|| Error::Other("no MEM-AP with a debug base address".into()))?;
    let inner = interface.memory_interface(&ap)?;
    Ok((ApMemory { inner }, base & !0xFFF))
}
