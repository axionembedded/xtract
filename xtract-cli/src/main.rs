use anyhow::{Context, Result};
use clap::{Args, Parser, Subcommand};
use std::path::PathBuf;
use std::time::Duration;
use xtract::coresight::ComponentKind;
use xtract::cortex_m::PcSamplePeriod;
use xtract::discover::{self, PathStatus};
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
        #[command(flatten)]
        output: ProfileOutput,
    },
    /// Capture ETM instruction trace over SWO (with the TPIU formatter, so
    /// ITM data comes along) and summarize it.
    Etm(EtmArgs),
}

#[derive(Args)]
struct EtmArgs {
    #[command(flatten)]
    target: TargetArgs,
    /// Trace clock in Hz: the core clock (HCLK) on Cortex-M.
    #[arg(long)]
    clock: u32,
    /// SWO baud rate; must divide --clock evenly.
    #[arg(long, default_value_t = 2_000_000)]
    baud: u32,
    /// How long to capture, in seconds.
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
    /// With --input: the ETM's ETMCR,ETMIDR,ETMCCER register values (hex),
    /// which set the packet format. Defaults to a Cortex-M4 ETM as xtract
    /// configures it.
    #[arg(long, requires = "input", value_parser = parse_etm_regs)]
    etm_regs: Option<xtract::etmv3::Config>,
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
}

impl ProfileOutput {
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
            let name = self
                .elf
                .as_ref()
                .and_then(|p| p.file_name())
                .map_or("xtract".into(), |n| n.to_string_lossy().into_owned());
            let json = profile::to_speedscope(samples, symbols, &name);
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
            swo(
                &target, settings, duration, sync_wait, save_raw, input, &output,
            )
        }
        Command::Etm(args) => etm(&args),
    }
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
    let (mut mem, rom_base) = probe::system_memory(&mut session)?;
    let caps = discover::discover(&mut mem, rom_base)?;

    if let Some(cpu) = caps.cpu {
        println!("Core:   {cpu}");
    }
    println!("\nCoreSight components (ROM table at {rom_base:#010x}):");
    for c in &caps.components {
        let indent = "  ".repeat(c.depth + 1);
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
    output.report(&run.samples, symbols.as_ref())
}

fn swo(
    target: &TargetArgs,
    settings: SwoSettings,
    duration: Duration,
    sync_wait: bool,
    save_raw: Option<PathBuf>,
    input: Option<PathBuf>,
    output: &ProfileOutput,
) -> Result<()> {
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

fn etm(args: &EtmArgs) -> Result<()> {
    use xtract::{etm_stats, etmv3, tpiu};

    let symbols = match &args.elf {
        Some(path) => Some(SymbolTable::from_elf(
            &std::fs::read(path).with_context(|| format!("reading {}", path.display()))?,
        )?),
        None => None,
    };

    let (raw, etm_id, itm_id, config) = match &args.input {
        Some(path) => {
            let raw = std::fs::read(path).with_context(|| format!("reading {}", path.display()))?;
            let config = args.etm_regs.unwrap_or_default();
            (raw, args.etm_id, args.itm_id, config)
        }
        None => capture_etm(args)?,
    };
    if let Some(path) = &args.save_raw {
        std::fs::write(path, &raw)?;
        eprintln!("Wrote {}", path.display());
    }

    let mut deframer = if args.frame_aligned {
        tpiu::Deframer::frame_aligned()
    } else {
        tpiu::Deframer::new()
    };
    let mut bytes = Vec::new();
    deframer.feed(&raw, &mut bytes);
    let stats = deframer.stats();
    let streams = tpiu::split_by_id(&bytes);
    println!(
        "TPIU: {} bytes, {} frames, {} full syncs ({} bytes before the first)",
        raw.len(),
        stats.frames,
        stats.full_syncs,
        stats.unsynced_bytes
    );
    for (id, stream) in &streams {
        let what = if *id == etm_id {
            " (ETM)"
        } else if *id == itm_id {
            " (ITM)"
        } else {
            ""
        };
        println!("  ID {id}{what}: {} bytes", stream.len());
    }
    if stats.frames == 0 {
        anyhow::bail!(
            "no TPIU frames in the capture; is the formatter enabled? \
             (use --frame-aligned for ETB/TMC buffer dumps)"
        );
    }

    let etm_bytes = streams.get(&etm_id).map_or(&[][..], Vec::as_slice);
    let mut decoder = etmv3::Decoder::new(config);
    let mut packets = Vec::new();
    decoder.feed(etm_bytes, &mut packets);
    if !decoder.is_synced() {
        if etm_bytes.is_empty() && args.input.is_none() {
            anyhow::bail!(
                "the ETM sent no data. Some chips only route ETM output to the parallel \
                 trace port: on STM32F4 the ETM stays silent unless DBGMCU TRACE_MODE \
                 selects synchronous trace, which disables SWO. Capturing ETM on such \
                 chips needs a parallel trace probe."
            );
        }
        anyhow::bail!("no ETM A-sync in {} bytes of ETM data", etm_bytes.len());
    }
    let report = etm_stats::analyze(&packets);

    println!(
        "\nETM: {} instructions ({} executed, {} condition failed), \
         {} branch addresses, {} I-syncs; skipped {} bytes before A-sync",
        report.instructions(),
        report.executed,
        report.condition_failed,
        report.branches(),
        report.isyncs.len(),
        decoder.skipped_bytes()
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
    let name = |addr: u32| -> String {
        symbols.as_ref().and_then(|s| s.lookup(addr)).map_or_else(
            || format!("{addr:#010x}"),
            |s| format!("{addr:#010x} {}", s.name),
        )
    };
    if let Some(&first) = report.isyncs.first() {
        println!("  first I-sync at {}", name(first));
    }
    if !report.exceptions.is_empty() {
        let list: Vec<_> = report
            .exceptions
            .iter()
            .map(|(n, c)| format!("{} x{c}", swv::exception_name(*n)))
            .collect();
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

    if let Some(itm) = streams.get(&itm_id) {
        let mut timeline = Timeline::after_sync();
        let mut itm_packets = Vec::new();
        timeline.feed(itm, &mut itm_packets);
        timeline.finish();
        if timeline.decoder().is_synced() {
            println!("\nITM (same capture):");
            let hz = f64::from(args.clock);
            print_swv(&swv::analyze(&itm_packets, hz), hz, itm.len());
        }
    }
    Ok(())
}

fn parse_etm_regs(s: &str) -> Result<xtract::etmv3::Config, String> {
    let regs: Vec<u32> = s
        .split(',')
        .map(|v| u32::from_str_radix(v.trim().trim_start_matches("0x"), 16))
        .collect::<Result<_, _>>()
        .map_err(|e| e.to_string())?;
    match regs.as_slice() {
        [cr, idr, ccer] => Ok(xtract::etmv3::Config::from_registers(*cr, *idr, *ccer)),
        _ => Err("expected three hex values: ETMCR,ETMIDR,ETMCCER".into()),
    }
}

/// Capture ETM + ITM over SWO. Returns the raw TPIU stream, the ETM and ITM
/// trace IDs, and the ETM packet format.
fn capture_etm(args: &EtmArgs) -> Result<(Vec<u8>, u8, u8, xtract::etmv3::Config)> {
    let mut session = args.target.connect()?;
    let swo = SwoSettings {
        trace_clock_hz: args.clock,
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
    let capture = probe::start_etm(&mut session, &swo, &etm).context("starting ETM trace")?;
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
        match probe::read_swo(&mut session) {
            Ok(data) => raw.extend_from_slice(&data),
            Err(e) => break Err(e),
        }
    };
    probe::stop_etm(&mut session, capture).context("stopping ETM trace")?;
    result.context("reading SWO")?;
    Ok((raw, capture.etm_id, capture.itm_id, capture.decoder))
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
