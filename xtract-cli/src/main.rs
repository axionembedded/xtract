use anyhow::{Context, Result};
use clap::{Args, Parser, Subcommand};
use std::path::PathBuf;
use std::time::Duration;
use xtract::coresight::ComponentKind;
use xtract::cortex_m::PcSamplePeriod;
use xtract::discover::PathStatus;
use xtract::export::{self, Perfetto};
use xtract::itm::Timeline;
use xtract::probe::SwoSettings;
use xtract::probe::{self, ConnectOptions};
use xtract::profile::{self, Profile};
use xtract::sampler::{self, Limits, PcSample};
use xtract::swv::{self, SwvReport};
use xtract::symbols::SymbolTable;

/// Extract execution data from Cortex-M targets for host-side visualization.
#[derive(Parser)]
#[command(version)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// List connected debug probes.
    List,
    /// Show the target's debug and trace hardware and which capture paths work.
    Info {
        #[command(flatten)]
        target: TargetArgs,
    },
    /// Profile a running target by sampling its program counter over SWD.
    Sample {
        #[command(flatten)]
        target: TargetArgs,
        /// How long to sample, in seconds.
        #[arg(long, default_value_t = 5.0)]
        duration: f64,
        /// Stop after this many samples.
        #[arg(long)]
        max_samples: Option<usize>,
        #[command(flatten)]
        output: ProfileOutput,
    },
    /// Capture ITM/DWT trace over SWO: exception timing, ITM stimulus output
    /// and hardware PC samples.
    Swo {
        #[command(flatten)]
        target: TargetArgs,
        /// Trace clock in Hz: the core clock (HCLK) on Cortex-M.
        #[arg(long)]
        clock: u32,
        /// SWO baud rate; must divide --clock evenly.
        #[arg(long, default_value_t = 2_000_000)]
        baud: u32,
        /// Hardware PC sample period in cycles (64..=16384); 0 disables PC sampling.
        #[arg(long, default_value_t = 4096)]
        pc_interval: u32,
        /// How long to capture, in seconds.
        #[arg(long, default_value_t = 5.0)]
        duration: f64,
        /// Save the raw SWO bytes, for decoding later with --input.
        #[arg(long)]
        save_raw: Option<PathBuf>,
        /// Decode a saved raw SWO capture instead of capturing from a target.
        #[arg(long, conflicts_with = "save_raw")]
        input: Option<PathBuf>,
        /// Decode from the first byte instead of waiting for the first sync
        /// packet. Bytes before a sync can decode into bogus packets.
        #[arg(long)]
        no_sync_wait: bool,
        /// Write every decoded packet as JSON lines, with cycle timestamps.
        #[arg(long)]
        packets: Option<PathBuf>,
        #[command(flatten)]
        output: ProfileOutput,
    },
    /// Capture ETM instruction trace over SWO (with the TPIU formatter, so
    /// ITM data comes along) and summarize it.
    Etm(EtmArgs),
    /// Profile and time a target without a debug probe, from the PC samples
    /// and events its firmware streams over a UART with the xtract-target
    /// crate.
    Serial {
        /// Serial port, e.g. /dev/ttyACM0 or /dev/serial/by-id/... (a Nucleo's
        /// ST-LINK virtual COM port works).
        #[arg(long, required_unless_present = "input")]
        port: Option<String>,
        /// Baud rate the firmware sends at.
        #[arg(long, default_value_t = 115_200)]
        baud: u32,
        /// How long to capture, in seconds.
        #[arg(long, default_value_t = 5.0)]
        duration: f64,
        /// Save the raw bytes, for decoding later with --input.
        #[arg(long)]
        save_raw: Option<PathBuf>,
        /// Decode a saved capture instead of reading a port.
        #[arg(long, conflicts_with_all = ["port", "save_raw"])]
        input: Option<PathBuf>,
        /// Name an event ID in reports and exports, as ID=NAME (repeatable).
        #[arg(long = "event-name", value_parser = parse_event_name)]
        event_names: Vec<(u8, String)>,
        /// Write every event, with its time, as JSON lines.
        #[arg(long)]
        packets: Option<PathBuf>,
        #[command(flatten)]
        output: ProfileOutput,
    },
}

#[derive(Args)]
struct EtmArgs {
    #[command(flatten)]
    target: TargetArgs,
    /// Where trace goes: `buffer` is the on-chip trace buffer (TMC/ETF; no
    /// trace probe needed, keeps the most recent trace), `swo` is SWO through
    /// the TPIU formatter. `auto` picks the buffer if the target has one.
    #[arg(long, value_enum, default_value_t = Sink::Auto)]
    sink: Sink,
    /// Trace clock in Hz (the core clock, HCLK). Required for SWO; also
    /// used to time ITM data.
    #[arg(long)]
    clock: Option<u32>,
    /// SWO baud rate; must divide --clock evenly.
    #[arg(long, default_value_t = 2_000_000)]
    baud: u32,
    /// How long to capture (SWO) or to let the target run before reading
    /// the buffer, in seconds.
    #[arg(long, default_value_t = 2.0)]
    duration: f64,
    /// Let the ETM drop trace when its FIFO fills instead of stalling the
    /// core. The core then runs at full speed but the trace has gaps.
    #[arg(long)]
    no_stall: bool,
    /// Emit an address for every taken branch, so function calls can be
    /// counted without disassembling the firmware. Uses more bandwidth.
    #[arg(long)]
    branch_output: bool,
    /// Save the raw TPIU stream, for decoding later with --input.
    #[arg(long)]
    save_raw: Option<PathBuf>,
    /// Decode a saved raw TPIU stream (from xtract or another capture tool)
    /// instead of capturing from a target.
    #[arg(long, conflicts_with = "save_raw")]
    input: Option<PathBuf>,
    /// With --input: the file is frame-aligned formatter data with no syncs
    /// (an ETB/TMC buffer dump) rather than a TPIU stream.
    #[arg(long, requires = "input")]
    frame_aligned: bool,
    /// With --input: the file is the ETM's own byte stream, without
    /// formatter frames (a single-source capture).
    #[arg(long, requires = "input", conflicts_with = "frame_aligned")]
    unformatted: bool,
    /// With --input: the ETM's ETMCR,ETMIDR,ETMCCER register values (hex),
    /// which set the packet format. Defaults to a Cortex-M4 ETM as xtract
    /// configures it.
    #[arg(long, requires = "input", value_parser = parse_etm_regs)]
    etm_regs: Option<xtract::etmv3::Config>,
    /// With --input, for an ETMv4 stream: TRCIDR0,TRCIDR1,TRCIDR2,TRCIDR8,TRCCONFIGR
    /// (hex), which set the packet format.
    #[arg(long, requires = "input", conflicts_with = "etm_regs", value_parser = parse_etm4_regs)]
    etm4_regs: Option<xtract::etm4::Registers>,
    /// ETM trace ID in the TPIU stream.
    #[arg(long, default_value_t = 2)]
    etm_id: u8,
    /// ITM trace ID in the TPIU stream (used with --input; read from the
    /// target when capturing).
    #[arg(long, default_value_t = 13)]
    itm_id: u8,
    /// Firmware ELF, for function names.
    #[arg(long)]
    elf: Option<PathBuf>,
    /// Number of functions to print.
    #[arg(long, default_value_t = 20)]
    top: usize,
    /// Write every decoded ETM packet (and ITM packet, with times) as JSON lines.
    #[arg(long)]
    packets: Option<PathBuf>,
    /// Write a Perfetto timeline of the ITM data captured alongside the ETM
    /// (SWO sink). ETM packets carry no time, so they are not on it.
    #[arg(long)]
    perfetto: Option<PathBuf>,
}

#[derive(Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
enum Sink {
    Auto,
    Swo,
    Buffer,
}

#[derive(Args)]
struct ProfileOutput {
    /// Firmware ELF, for function names.
    #[arg(long)]
    elf: Option<PathBuf>,
    /// Number of functions to print.
    #[arg(long, default_value_t = 20)]
    top: usize,
    /// Write folded stacks (flamegraph.pl, inferno, speedscope).
    #[arg(long)]
    folded: Option<PathBuf>,
    /// Write a speedscope JSON profile (open at https://www.speedscope.app).
    #[arg(long)]
    speedscope: Option<PathBuf>,
    /// Write a Perfetto timeline (Chrome trace-event JSON; open at
    /// https://ui.perfetto.dev). With `swo` it also shows exceptions and ITM data.
    #[arg(long)]
    perfetto: Option<PathBuf>,
}

impl ProfileOutput {
    /// Name for the trace's process in exports: the ELF's file name.
    fn trace_name(&self) -> String {
        trace_name(self.elf.as_deref())
    }

    fn symbols(&self) -> Result<Option<SymbolTable>> {
        let Some(path) = &self.elf else {
            return Ok(None);
        };
        let data = std::fs::read(path).with_context(|| format!("reading {}", path.display()))?;
        let table = SymbolTable::from_elf(&data)?;
        if table.is_empty() {
            eprintln!("warning: ELF has no function symbols; reporting raw addresses");
        }
        Ok(Some(table))
    }

    /// Print the flat profile and write any requested export files.
    fn report(&self, samples: &[PcSample], symbols: Option<&SymbolTable>) -> Result<()> {
        let profile = Profile::build(samples, symbols);
        println!("{:>8} {:>7}  function", "samples", "%");
        for entry in profile.entries.iter().take(self.top) {
            println!(
                "{:>8} {:>6.2}%  {}",
                entry.samples,
                profile.percent(entry),
                entry.name
            );
        }
        if profile.entries.len() > self.top {
            println!("  ... {} more", profile.entries.len() - self.top);
        }

        if let Some(path) = &self.folded {
            std::fs::write(path, profile.to_folded())?;
            eprintln!("Wrote {}", path.display());
        }
        if let Some(path) = &self.speedscope {
            let json = profile::to_speedscope(samples, symbols, &self.trace_name());
            std::fs::write(path, json.to_string())?;
            eprintln!(
                "Wrote {} (open at https://www.speedscope.app)",
                path.display()
            );
        }
        Ok(())
    }
}

#[derive(Args)]
struct TargetArgs {
    /// Probe serial number. Required when several probes are connected.
    #[arg(long)]
    probe: Option<String>,
    /// probe-rs chip name, e.g. STM32F411RETx or Cortex-M4. When omitted,
    /// auto-detection is tried, then a generic Cortex-M target.
    #[arg(long)]
    chip: Option<String>,
    /// SWD clock in kHz.
    #[arg(long)]
    speed: Option<u32>,
    /// Assert reset while attaching.
    #[arg(long)]
    connect_under_reset: bool,
}

impl TargetArgs {
    fn connect(&self) -> Result<probe::probe_rs::Session> {
        let options = ConnectOptions {
            probe: self.probe.clone(),
            chip: self.chip.clone(),
            speed_khz: self.speed,
            under_reset: self.connect_under_reset,
        };
        let (session, generic) = probe::connect(&options).context("attaching to target")?;
        if generic {
            eprintln!(
                "note: chip not detected; attached as generic {} (pass --chip to name it)",
                probe::GENERIC_CHIP
            );
        }
        Ok(session)
    }
}

fn main() -> Result<()> {
    match Cli::parse().command {
        Command::List => list(),
        Command::Info { target } => info(&target),
        Command::Sample {
            target,
            duration,
            max_samples,
            output,
        } => {
            let limits = Limits {
                duration: Duration::from_secs_f64(duration),
                max_samples,
            };
            sample(&target, limits, &output)
        }
        Command::Swo {
            target,
            clock,
            baud,
            pc_interval,
            duration,
            save_raw,
            input,
            no_sync_wait,
            packets,
            output,
        } => {
            let settings = SwoSettings {
                trace_clock_hz: clock,
                baud,
                pc_sampling: (pc_interval > 0).then(|| PcSamplePeriod::nearest(pc_interval)),
                tpiu_formatting: false,
            };
            let duration = Duration::from_secs_f64(duration);
            let sync_wait = !no_sync_wait;
            let files = SwoFiles {
                save_raw,
                input,
                packets,
            };
            swo(&target, settings, duration, sync_wait, files, &output)
        }
        Command::Etm(args) => etm(&args),
        Command::Serial {
            port,
            baud,
            duration,
            save_raw,
            input,
            event_names,
            packets,
            output,
        } => {
            let raw = match (input, port) {
                (Some(path), _) => {
                    std::fs::read(&path).with_context(|| format!("reading {}", path.display()))?
                }
                (None, Some(port)) => {
                    capture_serial(&port, baud, Duration::from_secs_f64(duration))?
                }
                (None, None) => unreachable!("clap requires --port or --input"),
            };
            if let Some(path) = save_raw {
                std::fs::write(&path, &raw)?;
                eprintln!("Wrote {}", path.display());
            }
            let names: std::collections::BTreeMap<u8, String> = event_names.into_iter().collect();
            serial(&raw, &names, packets.as_deref(), &output)
        }
    }
}

fn capture_serial(port: &str, baud: u32, duration: Duration) -> Result<Vec<u8>> {
    let mut serial = serialport::new(port, baud)
        .timeout(Duration::from_millis(100))
        .open()
        .with_context(|| format!("opening {port}"))?;
    // Drop data from before the port was opened: the OS buffer, and what a
    // USB-serial bridge (such as the ST-LINK) held while nobody was reading,
    // which arrives in a burst right after opening. Otherwise the capture
    // starts with stale samples, followed by a gap that looks like drops.
    serial.clear(serialport::ClearBuffer::Input)?;
    let mut buf = [0u8; 4096];
    let read = |serial: &mut Box<dyn serialport::SerialPort>, buf: &mut [u8]| match serial.read(buf)
    {
        Ok(n) => Ok(n),
        Err(e) if e.kind() == std::io::ErrorKind::TimedOut => Ok(0),
        Err(e) => Err(e).with_context(|| format!("reading {port}")),
    };
    let warmup = std::time::Instant::now();
    while warmup.elapsed() < Duration::from_millis(250) {
        read(&mut serial, &mut buf)?;
    }
    eprintln!(
        "Reading {port} at {baud} baud for {:.1} s...",
        duration.as_secs_f64()
    );
    let start = std::time::Instant::now();
    let mut raw = Vec::new();
    while start.elapsed() < duration {
        let n = read(&mut serial, &mut buf)?;
        raw.extend_from_slice(&buf[..n]);
    }
    Ok(raw)
}

fn serial(
    raw: &[u8],
    names: &std::collections::BTreeMap<u8, String>,
    packets_file: Option<&std::path::Path>,
    output: &ProfileOutput,
) -> Result<()> {
    use xtract::serial::{Decoder, EventRecord, SerialCapture};
    let symbols = output.symbols()?;
    let mut decoder = Decoder::new();
    let mut records = Vec::new();
    decoder.feed(raw, &mut records);
    let stats = decoder.stats();
    let Some(capture) = SerialCapture::from_records(&records) else {
        anyhow::bail!(
            "no xtract-target header in {} bytes ({} frames, {} bad); check --baud \
             and that the firmware runs xtract-target (it sends a header about once \
             a second)",
            raw.len(),
            stats.frames,
            stats.bad_frames
        );
    };
    let name = |id: u8| {
        names
            .get(&id)
            .cloned()
            .unwrap_or_else(|| format!("event {id}"))
    };
    let h = &capture.header;
    let sampling = if h.sample_period == 0 {
        "no PC sampling".to_string()
    } else {
        format!(
            "sampling every {} cycles ({:.1} Hz)",
            h.sample_period,
            capture.sample_hz()
        )
    };
    eprintln!(
        "Target: CPUID {:#010x}, {} Hz core clock, {sampling}, {}",
        h.cpuid,
        h.clock_hz,
        if h.has_timestamps() {
            "cycle timestamps"
        } else {
            "no timestamps (events unavailable)"
        }
    );
    let total = capture.samples.len() as u64 + capture.dropped_samples;
    eprintln!(
        "{:.2} s of target time: {} samples ({} dropped, {:.1}%), {} events ({} dropped), \
         {} bad frames\n",
        capture.span().as_secs_f64(),
        capture.samples.len(),
        capture.dropped_samples,
        100.0 * capture.dropped_samples as f64 / total.max(1) as f64,
        capture.events.len(),
        capture.dropped_events,
        stats.bad_frames,
    );
    if capture.restarted {
        eprintln!("warning: the target restarted during the capture; decoded up to the restart\n");
    }

    if !capture.samples.is_empty() {
        output.report(&capture.samples, symbols.as_ref())?;
    }
    if !capture.events.is_empty() {
        print_events(
            &xtract::serial::summarize_events(&capture.events),
            &name,
            h.clock_hz,
        );
    }
    if let Some(path) = &output.perfetto {
        let mut perfetto = Perfetto::new(&output.trace_name());
        perfetto.add_pc_samples(
            &capture.samples,
            symbols.as_ref(),
            "PC samples (target timer)",
        );
        perfetto.add_events(&capture.events, name);
        write_perfetto(path, &perfetto)?;
    }
    if let Some(path) = packets_file {
        write_packets(
            path,
            capture
                .events
                .iter()
                .map(|e| EventRecord::new(e, name(e.id))),
        )?;
    }
    Ok(())
}

fn print_events(
    summary: &[xtract::serial::EventSummary],
    name: &dyn Fn(u8) -> String,
    clock_hz: u32,
) {
    let us = |cycles: f64| cycles * 1e6 / f64::from(clock_hz.max(1));
    println!(
        "\n{:>4}  {:<16} {:>8} {:>14}   {:>12} {:>12} {:>12}  {:>10}",
        "id", "event", "count", "interval (cyc)", "dur min", "dur mean", "dur max", "mean (us)"
    );
    for s in summary {
        let interval = s.interval.map_or("-".into(), |i| format!("{:.1}", i.mean));
        let (min, mean, max, mean_us) = match s.duration {
            Some(d) => (
                d.min.to_string(),
                format!("{:.1}", d.mean),
                d.max.to_string(),
                format!("{:.2}", us(d.mean)),
            ),
            None => ("-".into(), "-".into(), "-".into(), "-".into()),
        };
        let mut extra = String::new();
        if let Some(v) = s.last_value {
            extra += &format!("  last value {v}");
        }
        if s.unmatched > 0 {
            extra += &format!("  {} unmatched", s.unmatched);
        }
        println!(
            "{:>4}  {:<16} {:>8} {:>14}   {:>12} {:>12} {:>12}  {:>10}{extra}",
            s.id,
            name(s.id),
            s.instants + s.spans,
            interval,
            min,
            mean,
            max,
            mean_us
        );
    }
}

fn parse_event_name(s: &str) -> Result<(u8, String), String> {
    let (id, name) = s
        .split_once('=')
        .ok_or_else(|| format!("expected ID=NAME, got {s:?}"))?;
    let id = id
        .trim()
        .parse()
        .map_err(|e| format!("bad event ID {id:?}: {e}"))?;
    Ok((id, name.to_string()))
}

fn list() -> Result<()> {
    let probes = probe::list_probes();
    if probes.is_empty() {
        println!("No debug probes found.");
    }
    for p in probes {
        println!("{}", probe::describe_probe(&p));
    }
    Ok(())
}

fn info(target: &TargetArgs) -> Result<()> {
    let mut session = target.connect()?;
    let chip = &session.target().name;
    if chip != probe::GENERIC_CHIP {
        println!("Chip:   {chip}");
    }
    let caps = probe::discover_all(&mut session)?;
    let multi_ap = caps
        .components
        .iter()
        .any(|c| c.ap != caps.components[0].ap);

    if let Some(cpu) = caps.cpu {
        println!("Core:   {cpu}");
    }
    println!("\nCoreSight components:");
    let mut last_ap = None;
    for c in &caps.components {
        if multi_ap && last_ap != Some(c.ap) {
            println!("  AP {}:", c.ap);
            last_ap = Some(c.ap);
        }
        let indent = "  ".repeat(c.depth + 1 + usize::from(multi_ap));
        let designer = c.id.designer().map_or("?".into(), |d| d.to_string());
        println!(
            "{indent}{:#010x}  {}  [{designer} part {:#05x}]",
            c.id.base,
            c.id.kind(),
            c.id.part()
        );
    }

    if let Some(dwt) = caps.dwt {
        println!(
            "\nDWT: {} comparators, cycle counter: {}, trace packets: {}",
            dwt.comparators,
            yes_no(dwt.cycle_counter),
            yes_no(dwt.trace_packets)
        );
    }
    if let Some(etm) = caps.etm {
        println!("ETM: {etm}");
    }
    if !caps
        .components
        .iter()
        .any(|c| c.id.kind().is_on_chip_buffer())
    {
        println!("On-chip trace buffer: none");
    }

    println!("\nCapture paths:");
    for path in caps.capture_paths() {
        let mark = match path.status {
            PathStatus::Available => "+",
            PathStatus::NeedsHardware => "~",
            PathStatus::Unavailable => "-",
        };
        println!(
            "  {mark} {:<24} {}: {}",
            path.name, path.status, path.detail
        );
    }
    if caps.has(ComponentKind::Etm) && caps.etm.is_none() {
        println!("\nNote: ETM listed in ROM table but its ID register could not be read.");
    }
    Ok(())
}

fn sample(target: &TargetArgs, limits: Limits, output: &ProfileOutput) -> Result<()> {
    let symbols = output.symbols()?;
    let mut session = target.connect()?;
    let (mut mem, _) = probe::system_memory(&mut session)?;
    eprintln!("Sampling for {:.1} s...", limits.duration.as_secs_f64());
    let run = sampler::sample_pcs(&mut mem, limits)?;
    eprintln!(
        "{} samples in {:.2} s ({:.0} reads/s), {} reads with core not running\n",
        run.samples.len(),
        run.elapsed.as_secs_f64(),
        run.rate_hz(),
        run.not_sampled
    );
    output.report(&run.samples, symbols.as_ref())?;
    if let Some(path) = &output.perfetto {
        let mut perfetto = Perfetto::new(&output.trace_name());
        perfetto.add_pc_samples(&run.samples, symbols.as_ref(), "PC samples (host-polled)");
        write_perfetto(path, &perfetto)?;
    }
    Ok(())
}

/// Files the `swo` command reads or writes besides the profile outputs.
struct SwoFiles {
    save_raw: Option<PathBuf>,
    input: Option<PathBuf>,
    packets: Option<PathBuf>,
}

fn swo(
    target: &TargetArgs,
    settings: SwoSettings,
    duration: Duration,
    sync_wait: bool,
    files: SwoFiles,
    output: &ProfileOutput,
) -> Result<()> {
    let SwoFiles {
        save_raw,
        input,
        packets: packets_file,
    } = files;
    let symbols = output.symbols()?;
    let raw = match input {
        Some(path) => {
            std::fs::read(&path).with_context(|| format!("reading {}", path.display()))?
        }
        None => capture_swo(target, &settings, duration, sync_wait)?,
    };
    if let Some(path) = save_raw {
        std::fs::write(&path, &raw)?;
        eprintln!("Wrote {}", path.display());
    }

    let mut timeline = if sync_wait {
        Timeline::after_sync()
    } else {
        Timeline::new()
    };
    let mut packets = Vec::new();
    timeline.feed(&raw, &mut packets);
    // Packets after the last timestamp have no known time; drop them.
    timeline.finish();
    let decoder = timeline.decoder();
    if !decoder.is_synced() {
        anyhow::bail!(
            "no sync packet in {} bytes of SWO data; check --clock and --baud, \
             or pass --no-sync-wait",
            raw.len()
        );
    }
    if decoder.skipped_bytes() > 0 {
        eprintln!(
            "Skipped {} bytes before the first sync packet",
            decoder.skipped_bytes()
        );
    }
    let hz = f64::from(settings.trace_clock_hz);
    let report = swv::analyze(&packets, hz);
    print_swv(&report, hz, raw.len());

    if let Some(period) = settings.pc_sampling {
        println!(
            "\nPC samples (hardware, every {} cycles): {} running, {} sleeping\n",
            period.cycles(),
            report.pc_samples.len(),
            report.sleep_samples
        );
        output.report(&report.pc_samples, symbols.as_ref())?;
    }
    if let Some(path) = &packets_file {
        write_packets(path, export::ItmRecord::from_timed(&packets, hz))?;
    }
    if let Some(path) = &output.perfetto {
        let mut perfetto = Perfetto::new(&output.trace_name());
        perfetto.add_swv(&packets, hz);
        perfetto.add_pc_samples(
            &report.pc_samples,
            symbols.as_ref(),
            "PC samples (hardware)",
        );
        write_perfetto(path, &perfetto)?;
    }
    Ok(())
}

/// How long to wait for the first sync packet. The DWT emits one every 2^24
/// cycles at most, which is about 1 s at 16 MHz.
const SYNC_TIMEOUT: Duration = Duration::from_secs(5);

/// Capture SWO bytes. With `sync_wait`, `duration` counts from the first sync
/// packet, since earlier bytes will be discarded.
fn capture_swo(
    target: &TargetArgs,
    settings: &SwoSettings,
    duration: Duration,
    sync_wait: bool,
) -> Result<Vec<u8>> {
    let mut session = target.connect()?;
    if session.target().name == probe::GENERIC_CHIP {
        eprintln!(
            "warning: with a generic target, vendor SWO pin setup (e.g. STM32 TRACE_IOEN) \
             is skipped; pass --chip if no data arrives"
        );
    }
    let restore = probe::start_swo(&mut session, settings).context("starting SWO")?;
    eprintln!(
        "Capturing SWO at {} baud for {:.1} s...",
        settings.baud,
        duration.as_secs_f64()
    );
    let start = std::time::Instant::now();
    let mut synced_at = (!sync_wait).then_some(start);
    let mut raw = Vec::new();
    let result = loop {
        match synced_at {
            Some(t) if t.elapsed() >= duration => break Ok(()),
            None if start.elapsed() >= SYNC_TIMEOUT => break Ok(()),
            _ => {}
        }
        match probe::read_swo(&mut session) {
            Ok(data) => {
                // Search only the new bytes plus enough overlap for a split sync.
                let from = raw.len().saturating_sub(5);
                raw.extend_from_slice(&data);
                if synced_at.is_none() && xtract::itm::find_sync(&raw[from..]).is_some() {
                    synced_at = Some(std::time::Instant::now());
                }
            }
            Err(e) => break Err(e),
        }
    };
    // Restore the target even if reading failed.
    probe::stop_swo(&mut session, restore).context("stopping SWO")?;
    result.context("reading SWO")?;
    Ok(raw)
}

/// Trace bytes plus what is needed to decode them.
struct Captured {
    raw: Vec<u8>,
    /// `raw` is the ETM stream itself, with no formatter frames.
    unformatted: bool,
    /// Frame-aligned buffer contents rather than a TPIU stream with syncs.
    frame_aligned: bool,
    etm_id: u8,
    itm_id: Option<u8>,
    format: probe::EtmFormat,
}

fn etm(args: &EtmArgs) -> Result<()> {
    use xtract::{etm_stats, etmv3, etmv4};

    let symbols = match &args.elf {
        Some(path) => Some(SymbolTable::from_elf(
            &std::fs::read(path).with_context(|| format!("reading {}", path.display()))?,
        )?),
        None => None,
    };

    let captured = match &args.input {
        Some(path) => Captured {
            raw: std::fs::read(path).with_context(|| format!("reading {}", path.display()))?,
            unformatted: args.unformatted,
            frame_aligned: args.frame_aligned,
            etm_id: args.etm_id,
            itm_id: Some(args.itm_id),
            format: match args.etm4_regs {
                Some(regs) => probe::EtmFormat::V4(regs),
                None => probe::EtmFormat::V3(args.etm_regs.unwrap_or_default()),
            },
        },
        None => capture_etm(args)?,
    };
    if let Some(path) = &args.save_raw {
        std::fs::write(path, &captured.raw)?;
        eprintln!("Wrote {}", path.display());
    }

    let streams = if captured.unformatted {
        println!("ETM stream: {} bytes (unformatted)", captured.raw.len());
        std::collections::BTreeMap::from([(captured.etm_id, captured.raw.clone())])
    } else {
        deframe(&captured)?
    };
    let etm_bytes = streams.get(&captured.etm_id).map_or(&[][..], Vec::as_slice);
    // JSON-lines records, rendered per ETM version and written after the ITM
    // records are known.
    let mut etm_lines: Vec<String> = Vec::new();
    let (report, synced, skipped) = match captured.format {
        probe::EtmFormat::V3(config) => {
            let mut decoder = etmv3::Decoder::new(config);
            let mut packets = Vec::new();
            decoder.feed(etm_bytes, &mut packets);
            if args.packets.is_some() {
                etm_lines = json_lines(export::EtmRecord::from_packets(&packets))?;
            }
            (
                etm_stats::analyze(&packets),
                decoder.is_synced(),
                decoder.skipped_bytes(),
            )
        }
        probe::EtmFormat::V4(r) => {
            let config = etmv4::Config::from_registers(r.idr0, r.idr1, r.idr2, r.idr8, r.configr);
            let mut decoder = etmv4::Decoder::new(config);
            let mut packets = Vec::new();
            decoder.feed(etm_bytes, &mut packets);
            if args.packets.is_some() {
                etm_lines = json_lines(export::EtmRecord::from_packets(&packets))?;
            }
            (
                etm_stats::analyze_v4(&packets),
                decoder.is_synced(),
                decoder.skipped_bytes(),
            )
        }
    };
    if !synced {
        if etm_bytes.is_empty() && args.input.is_none() && !captured.frame_aligned {
            anyhow::bail!(
                "the ETM sent no data. Some chips only route ETM output to the parallel \
                 trace port: on STM32F4 the ETM stays silent unless DBGMCU TRACE_MODE \
                 selects synchronous trace, which disables SWO. Capturing ETM on such \
                 chips needs a parallel trace probe or an on-chip trace buffer."
            );
        }
        anyhow::bail!("no ETM A-sync in {} bytes of ETM data", etm_bytes.len());
    }

    let atoms = if report.atoms_are_instructions {
        format!(
            "{} instructions ({} executed, {} condition failed)",
            report.atoms(),
            report.executed,
            report.condition_failed
        )
    } else {
        format!(
            "{} branch-type elements ({} taken, {} not taken)",
            report.atoms(),
            report.executed,
            report.condition_failed
        )
    };
    println!(
        "\nETM: {atoms}, {} branch addresses, {} sync points; skipped {skipped} bytes before A-sync",
        report.branches(),
        report.isyncs.len(),
    );
    let kinds: Vec<_> = report
        .packets
        .iter()
        .map(|(k, n)| format!("{k} {n}"))
        .collect();
    println!("  packets: {}", kinds.join(", "));
    if let Some(n) = report.packets.get("Invalid") {
        println!("  warning: {n} invalid packets; the decode may be misaligned");
    }
    if report.overflows > 0 {
        println!("  warning: {} overflows; trace was lost", report.overflows);
    }
    let name = |addr: u32| -> String {
        symbols.as_ref().and_then(|s| s.lookup(addr)).map_or_else(
            || format!("{addr:#010x}"),
            |s| format!("{addr:#010x} {}", s.name),
        )
    };
    if let Some(&first) = report.isyncs.first() {
        println!("  first sync point at {}", name(first));
    }
    if !report.exceptions.is_empty() || report.other_exceptions > 0 {
        let mut list: Vec<_> = report
            .exceptions
            .iter()
            .map(|(n, c)| format!("{} x{c}", swv::exception_name(*n)))
            .collect();
        if report.other_exceptions > 0 {
            list.push(format!("other x{}", report.other_exceptions));
        }
        println!("  exception entries: {}", list.join(", "));
    }

    if let Some(symbols) = &symbols {
        let entries = report.function_entries(symbols);
        if !entries.is_empty() {
            println!(
                "\nFunction entries (branches to a function's first instruction){}:",
                if args.branch_output || args.input.is_some() {
                    ""
                } else {
                    "; direct calls appear only with --branch-output"
                }
            );
            println!("{:>10}  function", "entries");
            for (name, count) in entries.iter().take(args.top) {
                println!("{count:>10}  {name}");
            }
        }
    }

    let itm_stream = captured.itm_id.and_then(|id| streams.get(&id));
    let mut itm_packets = Vec::new();
    let hz = args.clock.map(f64::from);
    if let (Some(itm), Some(hz)) = (itm_stream, hz) {
        let mut timeline = Timeline::after_sync();
        timeline.feed(itm, &mut itm_packets);
        timeline.finish();
        if timeline.decoder().is_synced() {
            println!("\nITM (same capture):");
            print_swv(&swv::analyze(&itm_packets, hz), hz, itm.len());
        }
    }

    if let Some(path) = &args.packets {
        let mut lines = etm_lines;
        if let Some(hz) = hz {
            lines.extend(json_lines(export::ItmRecord::from_timed(&itm_packets, hz))?);
        }
        let mut text = lines.join("\n");
        text.push('\n');
        std::fs::write(path, text).with_context(|| format!("writing {}", path.display()))?;
        eprintln!("Wrote {}", path.display());
    }
    if let Some(path) = &args.perfetto {
        match hz {
            Some(hz) if !itm_packets.is_empty() => {
                let mut perfetto = Perfetto::new(&trace_name(args.elf.as_deref()));
                perfetto.add_swv(&itm_packets, hz);
                write_perfetto(path, &perfetto)?;
            }
            _ => eprintln!(
                "Not writing {}: no timed ITM data (needs the SWO sink and --clock); \
                 ETM packets carry no time",
                path.display()
            ),
        }
    }
    Ok(())
}

/// Render records as JSON lines.
fn json_lines<T: serde::Serialize>(records: impl IntoIterator<Item = T>) -> Result<Vec<String>> {
    records
        .into_iter()
        .map(|r| serde_json::to_string(&r).map_err(Into::into))
        .collect()
}

/// Split a formatted capture into per-source streams, printing a summary.
fn deframe(captured: &Captured) -> Result<std::collections::BTreeMap<u8, Vec<u8>>> {
    use xtract::tpiu;
    let mut deframer = if captured.frame_aligned {
        tpiu::Deframer::frame_aligned()
    } else {
        tpiu::Deframer::new()
    };
    let mut bytes = Vec::new();
    deframer.feed(&captured.raw, &mut bytes);
    let stats = deframer.stats();
    let streams = tpiu::split_by_id(&bytes);
    println!(
        "{} {} bytes, {} frames{}",
        if captured.frame_aligned {
            "Buffer:"
        } else {
            "TPIU:"
        },
        captured.raw.len(),
        stats.frames,
        if captured.frame_aligned {
            String::new()
        } else {
            format!(
                ", {} full syncs ({} bytes before the first)",
                stats.full_syncs, stats.unsynced_bytes
            )
        }
    );
    for (id, stream) in &streams {
        let what = if *id == captured.etm_id {
            " (ETM)"
        } else if Some(*id) == captured.itm_id {
            " (ITM)"
        } else {
            ""
        };
        println!("  ID {id}{what}: {} bytes", stream.len());
    }
    if stats.frames == 0 {
        anyhow::bail!(
            "no formatter frames in the capture; is the formatter enabled? \
             (use --frame-aligned for ETB/TMC buffer dumps)"
        );
    }

    Ok(streams)
}

fn trace_name(elf: Option<&std::path::Path>) -> String {
    elf.and_then(|p| p.file_name())
        .map_or("xtract".into(), |n| n.to_string_lossy().into_owned())
}

fn write_perfetto(path: &std::path::Path, perfetto: &Perfetto) -> Result<()> {
    std::fs::write(path, perfetto.to_json().to_string())
        .with_context(|| format!("writing {}", path.display()))?;
    eprintln!("Wrote {} (open at https://ui.perfetto.dev)", path.display());
    Ok(())
}

fn write_packets<T: serde::Serialize>(
    path: &std::path::Path,
    records: impl IntoIterator<Item = T>,
) -> Result<()> {
    let file =
        std::fs::File::create(path).with_context(|| format!("creating {}", path.display()))?;
    let mut out = std::io::BufWriter::new(file);
    export::write_json_lines(records, &mut out)?;
    std::io::Write::flush(&mut out)?;
    eprintln!("Wrote {}", path.display());
    Ok(())
}

fn parse_hex_list(s: &str) -> Result<Vec<u32>, String> {
    s.split(',')
        .map(|v| u32::from_str_radix(v.trim().trim_start_matches("0x"), 16))
        .collect::<Result<_, _>>()
        .map_err(|e| e.to_string())
}

fn parse_etm_regs(s: &str) -> Result<xtract::etmv3::Config, String> {
    match parse_hex_list(s)?.as_slice() {
        [cr, idr, ccer] => Ok(xtract::etmv3::Config::from_registers(*cr, *idr, *ccer)),
        _ => Err("expected three hex values: ETMCR,ETMIDR,ETMCCER".into()),
    }
}

fn parse_etm4_regs(s: &str) -> Result<xtract::etm4::Registers, String> {
    match parse_hex_list(s)?.as_slice() {
        &[idr0, idr1, idr2, idr8, configr] => Ok(xtract::etm4::Registers {
            idr0,
            idr1,
            idr2,
            idr8,
            configr,
            traceidr: 0,
        }),
        _ => Err("expected five hex values: TRCIDR0,TRCIDR1,TRCIDR2,TRCIDR8,TRCCONFIGR".into()),
    }
}

/// Capture from the target into the chosen sink.
fn capture_etm(args: &EtmArgs) -> Result<Captured> {
    let mut session = args.target.connect()?;
    let use_buffer = match args.sink {
        Sink::Buffer => true,
        Sink::Swo => false,
        Sink::Auto => probe::discover_all(&mut session)?.has(xtract::coresight::ComponentKind::Tmc),
    };
    if use_buffer {
        capture_etm_buffer(args, &mut session)
    } else {
        capture_etm_swo(args, &mut session)
    }
}

fn capture_etm_buffer(args: &EtmArgs, session: &mut probe::probe_rs::Session) -> Result<Captured> {
    let settings = probe::BufferSettings {
        trace_id: args.etm_id,
        branch_output: args.branch_output,
    };
    let capture = probe::start_etm_buffer(session, &settings).context("starting ETM trace")?;
    eprintln!(
        "Tracing into the {}-byte on-chip buffer for {:.1} s (it keeps the most recent trace)...",
        capture.buffer_bytes, args.duration
    );
    std::thread::sleep(Duration::from_secs_f64(args.duration));
    let data = probe::stop_etm_buffer(session, &capture).context("reading the trace buffer")?;
    eprintln!(
        "Read {} bytes{}",
        data.data.len(),
        if data.wrapped {
            " (buffer wrapped: older trace was overwritten)"
        } else {
            ""
        }
    );
    Ok(Captured {
        raw: data.data,
        unformatted: false,
        frame_aligned: true,
        etm_id: capture.etm_id,
        itm_id: None,
        format: capture.format,
    })
}

fn capture_etm_swo(args: &EtmArgs, session: &mut probe::probe_rs::Session) -> Result<Captured> {
    let clock = args
        .clock
        .context("--clock is required to capture over SWO")?;
    let swo = SwoSettings {
        trace_clock_hz: clock,
        baud: args.baud,
        pc_sampling: None,
        tpiu_formatting: true,
    };
    let etm = xtract::etm::Settings {
        trace_id: args.etm_id,
        stall: !args.no_stall,
        branch_output: args.branch_output,
        ..Default::default()
    };
    let capture = probe::start_etm(session, &swo, &etm).context("starting ETM trace")?;
    eprintln!(
        "Capturing ETM over SWO at {} baud for {:.1} s{}...",
        args.baud,
        args.duration,
        if etm.stall {
            " (core stalls while the trace port catches up)"
        } else {
            ""
        }
    );
    let start = std::time::Instant::now();
    let mut raw = Vec::new();
    let result = loop {
        if start.elapsed().as_secs_f64() >= args.duration {
            break Ok(());
        }
        match probe::read_swo(session) {
            Ok(data) => raw.extend_from_slice(&data),
            Err(e) => break Err(e),
        }
    };
    probe::stop_etm(session, capture).context("stopping ETM trace")?;
    result.context("reading SWO")?;
    Ok(Captured {
        raw,
        unformatted: false,
        frame_aligned: false,
        etm_id: capture.etm_id,
        itm_id: Some(capture.itm_id),
        format: probe::EtmFormat::V3(capture.decoder),
    })
}

fn print_swv(report: &SwvReport, hz: f64, bytes: usize) {
    let seconds = report.span_ticks as f64 / hz;
    println!(
        "{bytes} bytes, {} packets over {seconds:.3} s of target time; \
         {} syncs, {} overflows, {} invalid",
        report.packets, report.syncs, report.overflows, report.invalid
    );
    if report.overflows > 0 {
        println!(
            "warning: ITM overflowed; raise --pc-interval or --baud to reduce dropped packets"
        );
    }

    if !report.exceptions.is_empty() {
        println!(
            "\n{:<14} {:>8} {:>9} {:>14} {:>12} {:>10}",
            "exception", "entries", "per sec", "period (cyc)", "mean (cyc)", "max (cyc)"
        );
        let fmt = |v: Option<f64>| v.map_or("-".into(), |v| format!("{v:.1}"));
        for e in &report.exceptions {
            println!(
                "{:<14} {:>8} {:>9.1} {:>14} {:>12} {:>10}",
                swv::exception_name(e.number),
                e.entries,
                e.entries as f64 / seconds.max(f64::EPSILON),
                fmt(e.mean_period_ticks()),
                fmt(e.mean_ticks()),
                e.max_ticks
            );
        }
    }

    if !report.ports.is_empty() {
        println!(
            "\n{:<6} {:>8} {:>14} {:>12}",
            "port", "writes", "period (cyc)", "last value"
        );
        for p in &report.ports {
            println!(
                "{:<6} {:>8} {:>14} {:>12}",
                p.port,
                p.writes,
                p.mean_period_ticks()
                    .map_or("-".into(), |v| format!("{v:.1}")),
                p.last_payload
            );
        }
    }

    if !report.text.is_empty() {
        println!("\nITM port 0 text:");
        for line in report.text.lines() {
            println!("  {line}");
        }
    }
}

fn yes_no(b: bool) -> &'static str {
    if b { "yes" } else { "no" }
}
