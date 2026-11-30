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

/// Every MEM-AP that has a debug base address: (AP index, ROM table base).
/// Only ADIv5 (APv1) addresses are listed.
pub fn memory_aps(session: &mut Session) -> Result<Vec<(u8, u64)>> {
    let interface = session.get_arm_interface()?;
    let mut found = Vec::new();
    for ap in interface.access_ports(DpAddress::Default)? {
        let Ok(index) = ap.ap_v1() else { continue };
        let Ok(mut memory) = interface.memory_interface(&ap) else {
            continue;
        };
        if let Ok(base) = memory.base_address()
            && base != 0
        {
            found.push((index, base & !0xFFF));
        }
    }
    Ok(found)
}

/// Memory through MEM-AP `ap` (APv1 index on the default debug port).
pub fn ap_memory(session: &mut Session, ap: u8) -> Result<ApMemory<'_>> {
    use probe_rs::architecture::arm::FullyQualifiedApAddress;
    let interface = session.get_arm_interface()?;
    let inner = interface.memory_interface(&FullyQualifiedApAddress::v1_with_default_dp(ap))?;
    Ok(ApMemory { inner })
}

/// [`crate::discover::discover`] through the first MEM-AP (the CPU's view),
/// plus the components behind every other MEM-AP. SoCs like the STM32H7 put
/// trace funnels and buffers on a separate debug AP.
pub fn discover_all(session: &mut Session) -> Result<crate::discover::Capabilities> {
    let aps = memory_aps(session)?;
    let &(cpu_ap, cpu_base) = aps
        .first()
        .ok_or_else(|| Error::Other("no MEM-AP with a debug base address".into()))?;
    let mut caps = {
        let mut mem = ap_memory(session, cpu_ap)?;
        crate::discover::discover(&mut mem, cpu_base)?
    };
    for c in &mut caps.components {
        c.ap = cpu_ap;
    }
    for &(ap, base) in &aps[1..] {
        let mut mem = ap_memory(session, ap)?;
        // A debug AP may be unpowered or unclocked; report what is reachable.
        let Ok(components) = crate::coresight::walk_rom_table_on_ap(&mut mem, base, ap) else {
            continue;
        };
        for c in components {
            let duplicate = caps.components.iter().any(|seen| {
                seen.id.base == c.id.base && seen.id.peripheral_id == c.id.peripheral_id
            });
            if !duplicate {
                caps.components.push(c);
            }
        }
    }
    Ok(caps)
}

/// SWO capture configuration.
#[derive(Debug, Clone, Copy)]
pub struct SwoSettings {
    /// TPIU clock in Hz; on Cortex-M this is normally the core clock (HCLK).
    pub trace_clock_hz: u32,
    /// SWO UART baud rate. Must divide `trace_clock_hz` evenly and be supported
    /// by the probe (ST-LINK/V2-1: up to 2 MHz).
    pub baud: u32,
    /// Hardware PC sampling period, or `None` to leave PC sampling off.
    pub pc_sampling: Option<crate::cortex_m::PcSamplePeriod>,
    /// Enable the TPIU formatter so several sources (ITM and ETM) can share
    /// SWO. The stream must then go through [`crate::tpiu::Deframer`].
    pub tpiu_formatting: bool,
}

/// Target registers SWO setup changes, saved so [`stop_swo`] can restore them.
#[derive(Debug, Clone, Copy)]
pub struct SwoRestore {
    demcr: u32,
    dwt_ctrl: u32,
    itm_tcr: u32,
    itm_ter: u32,
}

/// Configure the target and probe for ITM/DWT trace over SWO and start capturing.
///
/// probe-rs sets up the TPIU, the probe's SWO receiver, the ITM (local
/// timestamps, all stimulus ports) and DWT exception trace, plus vendor pin
/// muxing when the chip is known (e.g. STM32 DBGMCU TRACE_IOEN). xtract adds
/// PC sampling on top.
pub fn start_swo(session: &mut Session, settings: &SwoSettings) -> Result<SwoRestore> {
    use crate::{cortex_m, itm};
    use probe_rs::architecture::arm::SwoConfig;
    use probe_rs::architecture::arm::component::TraceSink;

    let SwoSettings {
        trace_clock_hz,
        baud,
        pc_sampling,
        tpiu_formatting,
    } = *settings;
    if baud == 0 || trace_clock_hz % baud != 0 {
        return Err(Error::Other(format!(
            "SWO baud {baud} must divide the trace clock {trace_clock_hz} Hz evenly"
        )));
    }

    let restore = {
        let (mut mem, _) = system_memory(session)?;
        SwoRestore {
            demcr: mem.read_u32(cortex_m::DEMCR)?,
            dwt_ctrl: mem.read_u32(cortex_m::DWT_CTRL)?,
            itm_tcr: mem.read_u32(itm::TCR)?,
            itm_ter: mem.read_u32(itm::TER)?,
        }
    };

    let config = SwoConfig::new(trace_clock_hz)
        .set_baud(baud)
        .set_continuous_formatting(tpiu_formatting);
    session.setup_tracing(0, TraceSink::Swo(config))?;

    if let Some(period) = pc_sampling {
        let (mut mem, _) = system_memory(session)?;
        let ctrl = mem.read_u32(cortex_m::DWT_CTRL)?;
        mem.write_u32(cortex_m::DWT_CTRL, period.apply(ctrl))?;
    }
    Ok(restore)
}

/// The ITM's trace ID in a formatted TPIU stream (ITM_TCR.TraceBusID).
pub fn itm_trace_id(session: &mut Session) -> Result<u8> {
    let (mut mem, _) = system_memory(session)?;
    Ok(((mem.read_u32(crate::itm::TCR)? >> 16) & 0x7F) as u8)
}

/// SWO bytes received since the last call (waits up to about 10 ms).
pub fn read_swo(session: &mut Session) -> Result<Vec<u8>> {
    Ok(session.read_trace_data()?)
}

/// Stop SWO capture and put the ITM, DWT and DEMCR back as they were.
pub fn stop_swo(session: &mut Session, restore: SwoRestore) -> Result<()> {
    use crate::{coresight, cortex_m, itm};
    {
        let (mut mem, _) = system_memory(session)?;
        mem.write_u32(itm::LAR, coresight::LAR_UNLOCK)?;
        mem.write_u32(itm::TCR, restore.itm_tcr)?;
        mem.write_u32(itm::TER, restore.itm_ter)?;
        mem.write_u32(cortex_m::DWT_CTRL, restore.dwt_ctrl)?;
        mem.write_u32(cortex_m::DEMCR, restore.demcr)?;
    }
    session.get_arm_interface()?.disable_swo()?;
    Ok(())
}

/// An ETM capture in progress: SWO with the TPIU formatter carrying both the
/// ETM and ITM streams.
#[derive(Debug, Clone, Copy)]
pub struct EtmCapture {
    swo: SwoRestore,
    etm: crate::etm::Restore,
    etm_base: u64,
    /// Trace ID of the ITM stream in the TPIU frames.
    pub itm_id: u8,
    /// Trace ID of the ETM stream in the TPIU frames.
    pub etm_id: u8,
    /// Packet format settings for [`crate::etmv3::Decoder`].
    pub decoder: crate::etmv3::Config,
}

/// Start ETM instruction trace over SWO.
///
/// The TPIU formatter is always enabled (ETM cannot share SWO otherwise),
/// whatever `swo.tpiu_formatting` says.
pub fn start_etm(
    session: &mut Session,
    swo: &SwoSettings,
    etm: &crate::etm::Settings,
) -> Result<EtmCapture> {
    use crate::coresight::{ComponentKind, walk_rom_table};
    use crate::etm as regs;

    let (etm_base, ccr, idr, ccer) = {
        let (mut mem, rom) = system_memory(session)?;
        let components = walk_rom_table(&mut mem, rom)?;
        let base = components
            .iter()
            .find(|c| c.id.kind() == ComponentKind::Etm)
            .map(|c| c.id.base)
            .ok_or_else(|| Error::Other("target has no ETM".into()))?;
        // ETM registers read as zero until DEMCR.TRCENA is set.
        crate::cortex_m::with_trace_enabled(&mut mem, |mem| {
            Ok((
                base,
                mem.read_u32(base + regs::CCR)?,
                mem.read_u32(base + regs::IDR)?,
                mem.read_u32(base + regs::CCER)?,
            ))
        })?
    };
    let id = crate::etm::EtmId(idr);
    if id.major() != 3 {
        return Err(Error::Other(format!("{id} is not supported (ETMv3 only)")));
    }
    if etm.stall && ccr & regs::CCR_FIFOFULL == 0 {
        return Err(Error::Other(
            "this ETM cannot stall the processor (no FIFOFULL logic); disable stalling".into(),
        ));
    }

    let swo_settings = SwoSettings {
        tpiu_formatting: true,
        ..*swo
    };
    let swo_restore = start_swo(session, &swo_settings)?;
    let itm_id = itm_trace_id(session)?;
    if itm_id == etm.trace_id {
        stop_swo(session, swo_restore)?;
        return Err(Error::Other(format!(
            "ETM trace ID {} is already used by the ITM",
            etm.trace_id
        )));
    }

    let started = {
        let (mut mem, _) = system_memory(session)?;
        crate::etm::start(&mut mem, etm_base, etm)
    };
    let etm_restore = match started {
        Ok(r) => r,
        Err(e) => {
            stop_swo(session, swo_restore)?;
            return Err(e);
        }
    };

    Ok(EtmCapture {
        swo: swo_restore,
        etm: etm_restore,
        etm_base,
        itm_id,
        etm_id: etm.trace_id,
        decoder: {
            let mut cr = regs::CR_ETM_ENABLE;
            if etm.branch_output {
                cr |= regs::CR_BRANCH_OUTPUT;
            }
            crate::etmv3::Config::from_registers(cr, idr, ccer)
        },
    })
}

/// Stop the ETM and SWO, restoring the registers both changed.
pub fn stop_etm(session: &mut Session, capture: EtmCapture) -> Result<()> {
    let etm_result = {
        let (mut mem, _) = system_memory(session)?;
        crate::etm::stop(&mut mem, capture.etm_base, capture.etm)
    };
    // Restore SWO/ITM/DWT even if the ETM did not stop cleanly.
    stop_swo(session, capture.swo)?;
    etm_result
}

/// Funnels that only feed SWO and must stay disabled when SWO isn't being
/// read: with nothing draining SWO, its backpressure can stall the trace bus
/// (see probe-rs's STM32H7 sequence).
const SWO_ONLY_FUNNELS: &[u64] = &[
    0xE00E_4000, // STM32H7 SWTF
];

/// Packet format information for decoding a captured ETM stream.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EtmFormat {
    V3(crate::etmv3::Config),
    V4(crate::etm4::Registers),
}

#[derive(Debug, Clone, Copy)]
enum EtmRestore {
    V3(crate::etm::Restore),
    V4(crate::etm4::Restore),
}

/// An ETM capture into an on-chip trace buffer (TMC as ETF/ETB), started by
/// [`start_etm_buffer`].
#[derive(Debug, Clone)]
pub struct BufferCapture {
    cpu_ap: u8,
    etm_base: u64,
    etm: EtmRestore,
    tmc_ap: u8,
    tmc_base: u64,
    tmc: crate::tmc::Restore,
    funnels: Vec<(u8, u64, u32)>,
    demcr: u32,
    /// Buffer size in bytes: at most this much of the most recent trace is kept.
    pub buffer_bytes: u32,
    pub etm_id: u8,
    pub format: EtmFormat,
}

/// ETM capture settings for an on-chip buffer.
#[derive(Debug, Clone, Copy)]
pub struct BufferSettings {
    pub trace_id: u8,
    /// Emit an address for every taken branch.
    pub branch_output: bool,
}

/// Start ETM trace into the target's on-chip trace buffer. No trace probe
/// is needed: the buffer is read back over SWD by [`stop_etm_buffer`].
///
/// Enables DEMCR.TRCENA, the TMC in circular mode with the formatter on,
/// every trace funnel input (except SWO-only funnels), then the ETM.
pub fn start_etm_buffer(session: &mut Session, settings: &BufferSettings) -> Result<BufferCapture> {
    use crate::coresight::ComponentKind;
    use crate::{cortex_m, etm, etm4, funnel, tmc};

    let caps = discover_all(session)?;
    let etm_c = caps
        .find(ComponentKind::Etm)
        .ok_or_else(|| Error::Other("target has no ETM".into()))?
        .clone();
    let tmc_c = caps
        .components
        .iter()
        .find(|c| c.id.kind() == ComponentKind::Tmc)
        .cloned()
        .ok_or_else(|| {
            let etb = caps.has(ComponentKind::Etb);
            Error::Other(if etb {
                "target has a CoreSight ETB; only TMC (ETF/ETB-configured) buffers are supported so far".into()
            } else {
                "target has no on-chip trace buffer (TMC)".into()
            })
        })?;
    let funnels: Vec<_> = caps
        .components
        .iter()
        .filter(|c| c.id.kind() == ComponentKind::Funnel && !SWO_ONLY_FUNNELS.contains(&c.id.base))
        .map(|c| (c.ap, c.id.base))
        .collect();

    // DEMCR.TRCENA powers the CPU trace components; keep it set while capturing.
    let demcr = {
        let mut mem = ap_memory(session, etm_c.ap)?;
        let demcr = mem.read_u32(cortex_m::DEMCR)?;
        mem.write_u32(cortex_m::DEMCR, demcr | cortex_m::DEMCR_TRCENA)?;
        demcr
    };

    let (tmc_restore, buffer_bytes) = {
        let mut mem = ap_memory(session, tmc_c.ap)?;
        match tmc::config_type(&mut mem, tmc_c.id.base)? {
            tmc::ConfigType::Etf | tmc::ConfigType::Etb => {}
            other => {
                return Err(Error::Other(format!(
                    "TMC at {:#010x} is configured as {other:?}; only ETF/ETB buffers are supported",
                    tmc_c.id.base
                )));
            }
        }
        let bytes = tmc::buffer_bytes(&mut mem, tmc_c.id.base)?;
        (tmc::start_circular(&mut mem, tmc_c.id.base)?, bytes)
    };

    let mut funnel_restore = Vec::new();
    for &(ap, base) in &funnels {
        let mut mem = ap_memory(session, ap)?;
        funnel_restore.push((ap, base, funnel::enable_all(&mut mem, base)?));
    }

    let (etm_restore, format) = {
        let mut mem = ap_memory(session, etm_c.ap)?;
        let base = etm_c.id.base;
        if etm4::is_etmv4(&mut mem, base)? {
            let s = etm4::Settings {
                trace_id: settings.trace_id,
                branch_broadcast: settings.branch_output,
                ..Default::default()
            };
            let (restore, regs) = etm4::start(&mut mem, base, &s)?;
            (EtmRestore::V4(restore), EtmFormat::V4(regs))
        } else {
            let s = etm::Settings {
                trace_id: settings.trace_id,
                stall: false,
                branch_output: settings.branch_output,
                ..Default::default()
            };
            let idr = mem.read_u32(base + etm::IDR)?;
            let ccer = mem.read_u32(base + etm::CCER)?;
            let restore = etm::start(&mut mem, base, &s)?;
            let cr = mem.read_u32(base + etm::CR)?;
            (
                EtmRestore::V3(restore),
                EtmFormat::V3(crate::etmv3::Config::from_registers(cr, idr, ccer)),
            )
        }
    };

    Ok(BufferCapture {
        cpu_ap: etm_c.ap,
        etm_base: etm_c.id.base,
        etm: etm_restore,
        tmc_ap: tmc_c.ap,
        tmc_base: tmc_c.id.base,
        tmc: tmc_restore,
        funnels: funnel_restore,
        demcr,
        buffer_bytes,
        etm_id: settings.trace_id,
        format,
    })
}

/// Stop the ETM, read the trace buffer and restore every register
/// [`start_etm_buffer`] changed. The data is frame-aligned formatter output
/// (decode with [`crate::tpiu::Deframer::frame_aligned`]).
pub fn stop_etm_buffer(
    session: &mut Session,
    capture: &BufferCapture,
) -> Result<crate::tmc::Capture> {
    use crate::{cortex_m, etm, etm4, funnel, tmc};

    let etm_result = {
        let mut mem = ap_memory(session, capture.cpu_ap)?;
        match capture.etm {
            EtmRestore::V3(r) => etm::stop(&mut mem, capture.etm_base, r),
            EtmRestore::V4(r) => etm4::stop(&mut mem, capture.etm_base, r),
        }
    };
    let data = {
        let mut mem = ap_memory(session, capture.tmc_ap)?;
        tmc::stop_and_read(&mut mem, capture.tmc_base, capture.tmc)
    };
    for &(ap, base, previous) in capture.funnels.iter().rev() {
        let mut mem = ap_memory(session, ap)?;
        funnel::restore(&mut mem, base, previous)?;
    }
    {
        let mut mem = ap_memory(session, capture.cpu_ap)?;
        mem.write_u32(cortex_m::DEMCR, capture.demcr)?;
    }
    etm_result?;
    data
}
