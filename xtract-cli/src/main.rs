use anyhow::{Context, Result};
use clap::{Args, Parser, Subcommand};
use std::path::PathBuf;
use std::time::Duration;
use xtract::coresight::ComponentKind;
use xtract::discover::{self, PathStatus};
use xtract::probe::{self, ConnectOptions};
use xtract::profile::{self, Profile};
use xtract::sampler::{self, Limits};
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
        /// Firmware ELF, for function names.
        #[arg(long)]
        elf: Option<PathBuf>,
        /// How long to sample, in seconds.
        #[arg(long, default_value_t = 5.0)]
        duration: f64,
        /// Stop after this many samples.
        #[arg(long)]
        max_samples: Option<usize>,
        /// Number of functions to print.
        #[arg(long, default_value_t = 20)]
        top: usize,
        /// Write folded stacks (flamegraph.pl, inferno, speedscope).
        #[arg(long)]
        folded: Option<PathBuf>,
        /// Write a speedscope JSON profile (open at https://www.speedscope.app).
        #[arg(long)]
        speedscope: Option<PathBuf>,
    },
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
            elf,
            duration,
            max_samples,
            top,
            folded,
            speedscope,
        } => {
            let limits = Limits {
                duration: Duration::from_secs_f64(duration),
                max_samples,
            };
            sample(&target, elf, limits, top, folded, speedscope)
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

fn sample(
    target: &TargetArgs,
    elf: Option<PathBuf>,
    limits: Limits,
    top: usize,
    folded: Option<PathBuf>,
    speedscope: Option<PathBuf>,
) -> Result<()> {
    let symbols = elf
        .as_ref()
        .map(|path| -> Result<SymbolTable> {
            let data =
                std::fs::read(path).with_context(|| format!("reading {}", path.display()))?;
            Ok(SymbolTable::from_elf(&data)?)
        })
        .transpose()?;
    if symbols.as_ref().is_some_and(SymbolTable::is_empty) {
        eprintln!("warning: ELF has no function symbols; reporting raw addresses");
    }

    let mut session = target.connect()?;
    let (mut mem, _) = probe::system_memory(&mut session)?;
    eprintln!("Sampling for {:.1} s...", limits.duration.as_secs_f64());
    let run = sampler::sample_pcs(&mut mem, limits)?;
    let symbols = symbols.as_ref();

    eprintln!(
        "{} samples in {:.2} s ({:.0} reads/s), {} reads with core not running",
        run.samples.len(),
        run.elapsed.as_secs_f64(),
        run.rate_hz(),
        run.not_sampled
    );
    let profile = Profile::build(&run.samples, symbols);
    println!("\n{:>8} {:>7}  function", "samples", "%");
    for entry in profile.entries.iter().take(top) {
        println!(
            "{:>8} {:>6.2}%  {}",
            entry.samples,
            profile.percent(entry),
            entry.name
        );
    }
    if profile.entries.len() > top {
        println!("  ... {} more", profile.entries.len() - top);
    }

    if let Some(path) = folded {
        std::fs::write(&path, profile.to_folded())?;
        eprintln!("Wrote {}", path.display());
    }
    if let Some(path) = speedscope {
        let name = elf
            .as_ref()
            .and_then(|p| p.file_name())
            .map_or("xtract".into(), |n| n.to_string_lossy().into_owned());
        let json = profile::to_speedscope(&run.samples, symbols, &name);
        std::fs::write(&path, json.to_string())?;
        eprintln!(
            "Wrote {} (open at https://www.speedscope.app)",
            path.display()
        );
    }
    Ok(())
}

fn yes_no(b: bool) -> &'static str {
    if b { "yes" } else { "no" }
}
