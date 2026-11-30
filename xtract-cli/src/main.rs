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
            };
            let duration = Duration::from_secs_f64(duration);
            let sync_wait = !no_sync_wait;
            swo(
                &target, settings, duration, sync_wait, save_raw, input, &output,
            )
        }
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
