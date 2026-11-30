# xtract

A free, open-source tool and Rust library for extracting execution data from Arm Cortex-M targets so it can be visualized on the host after the code has run.

xtract talks to the target through a debug probe (via [probe-rs](https://probe.rs)). It doesn't need any code on the target.

## What works today

| Capture path | Status | Needs |
|---|---|---|
| PC sampling over SWD (`DWT_PCSR`) | Working | Any SWD probe; Cortex-M with DWT PCSR |
| Trace capability discovery | Working | Any SWD probe |
| ITM/DWT over SWO | Planned | Probe with SWO capture (ST-LINK/V2-1 and later) |
| ETM instruction trace | Planned | On-chip trace buffer (ETB/TMC), or a parallel trace probe |

Tested on NUCLEO-F411RE (Cortex-M4) and NUCLEO-L031K6 (Cortex-M0+) through their on-board ST-LINK/V2-1.

## Usage

```sh
cargo install --path xtract-cli      # or: cargo run --release -- <args>

xtract list                           # connected probes
xtract info --probe <serial>          # what trace hardware the target has
xtract sample --probe <serial> --elf firmware.elf --duration 5 \
    --speedscope profile.json --folded profile.folded
```

- `--probe` is needed only when more than one probe is connected.
- `--chip` takes a probe-rs chip name (for example `STM32F411RETx`). When omitted, xtract tries auto-detection, then falls back to a generic Cortex-M target, which is enough for everything xtract does.

Example `info` on a NUCLEO-F411RE:

```
Capture paths:
  ~ ETM instruction trace    needs extra hardware: ETM present but no on-chip buffer: ...
  + ITM/DWT over SWO         available: ...
  + PC sampling over SWD     available: ...
```

Example `sample` on the bundled test firmware, which spends time in a 3:2:1 ratio:

```
 samples       %  function
    4162  50.07%  profile_demo::work_heavy
    2761  33.21%  profile_demo::work_medium
    1390  16.72%  profile_demo::work_light
```

Open the `--speedscope` output at <https://www.speedscope.app> for a timeline. The `--folded` output works with `flamegraph.pl` and `inferno`.

PC sampling is statistical: the host polls the PC about 1,700 times a second over an ST-LINK. It shows where time goes, not the exact control flow.

## Layout

- `xtract/`: the library. Hardware access goes through the `TargetMemory` trait; probe-rs support is behind the default `probe` feature.
- `xtract-cli/`: the `xtract` command.
- `firmware/profile-demo/`: test firmware with a known time split, used to check profiles against hardware.

## License

MIT
