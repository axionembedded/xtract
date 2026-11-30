# xtract

A free, open-source tool and Rust library for extracting execution data from Arm Cortex-M targets so it can be visualized on the host after the code has run.

xtract talks to the target through a debug probe (via [probe-rs](https://probe.rs)). It doesn't need any code on the target.

## What works today

| Capture path | Status | Needs |
|---|---|---|
| PC sampling over SWD (`DWT_PCSR`) | Working | Any SWD probe; Cortex-M with DWT PCSR |
| Trace capability discovery | Working | Any SWD probe |
| ITM/DWT over SWO | Working | Probe with SWO capture (ST-LINK/V2-1 and later); ARMv7-M or later |
| ETM instruction trace (ETMv3) | Decoder working; capture depends on the chip | A parallel trace probe and trace pins, or an on-chip trace buffer |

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

Capture ITM/DWT trace over SWO (exception timing, ITM stimulus output, hardware PC samples):

```sh
xtract swo --probe <serial> --chip STM32F411RETx --clock 16000000 \
    --elf firmware.elf --duration 5 --save-raw capture.bin
xtract swo --input capture.bin --clock 16000000 --elf firmware.elf   # decode offline
```

- `--clock` is the core clock (HCLK) in Hz; it sets the SWO baud prescaler and converts timestamps to time.
- `--baud` defaults to 2 MHz, the ST-LINK/V2-1 maximum. It must divide `--clock` evenly.
- `--pc-interval` sets the hardware PC sample period in cycles (64 to 16384; 0 turns PC sampling off).
- Pass `--chip` for SWO: probe-rs only routes the SWO pin (for example STM32's `TRACE_IOEN`) when it knows the chip.
- Decoding starts at the first sync packet, which the DWT emits every 2^24 cycles (about 1 s at 16 MHz). The capture timer starts there.
- xtract restores the ITM, DWT and DEMCR registers afterwards.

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

Example `swo` on the same firmware, which also takes a 1 kHz SysTick and writes to ITM ports 0 and 1:

```
exception       entries   per sec   period (cyc)   mean (cyc)  max (cyc)
SysTick            2990     999.8        16000.0         16.1        379

port     writes   period (cyc)   last value
1           398       120356.6        31887

ITM port 0 text:
  ticks 237072
  ticks 238073
```

### ETM instruction trace

`xtract etm` programs the ETM and captures its output, together with the ITM, through the TPIU formatter over SWO. It decodes ETMv3 packets (Cortex-M3/M4): instruction counts from atoms, exception entries, and branch targets. With `--branch-output`, every taken branch carries its address, so function call counts come out without disassembling the firmware. By default the ETM stalls the core rather than dropping trace when the port can't keep up.

```sh
xtract etm --probe <serial> --chip <chip> --clock <hz> --elf firmware.elf --branch-output
xtract etm --input capture.bin --elf firmware.elf                       # TPIU stream from any capture tool
xtract etm --input buffer.bin --frame-aligned --etm-regs CR,IDR,CCER    # ETB/TMC buffer dump
```

Whether ETM capture works depends on the chip:

- On STM32F4, the ETM only produces output when DBGMCU `TRACE_MODE` selects the synchronous (parallel) trace port, and that turns SWO off. ETM therefore needs a parallel trace probe on these chips. `xtract etm` explains this when the ETM stream is empty.
- The NUCLEO-F411RE's 64-pin STM32F411RE has no trace port pins, so its ETM can't be captured at all.
- Chips with an on-chip trace buffer (ETB, or a TMC configured as ETB/ETF) can capture without a trace probe. Buffer readout isn't implemented yet; dumps can be decoded with `--frame-aligned`.

The decoder was checked against real ETMv3 trace from Arm's OpenCSD test snapshots (TC2: three Cortex-A7 ETMs). It decoded about 19,500 packets with no invalid ones.

### Choosing between `sample` and `swo`

- `sample` works on any Cortex-M with a DWT, including Cortex-M0+. The host polls the PC about 1,700 times a second over an ST-LINK, at irregular intervals.
- `swo` PC samples are taken by the hardware every N cycles, so there are more of them and they carry cycle-exact timestamps. Because they're strictly periodic, they can alias with periodic interrupts. For example, sampling every 8192 cycles against a 16000-cycle SysTick only ever lands on 125 distinct SysTick phases, so the handler shows up at either 0% or 0.8%. Choose an interval that doesn't share large factors with your interrupt periods, or cross-check with `sample`.
- If `swo` reports overflows, the ITM dropped packets because SWO couldn't keep up. Raise `--pc-interval`. Exception periods are computed only from intervals that don't span an overflow.

Both are statistical: they show where time goes, not exact control flow.

## Layout

- `xtract/`: the library. Hardware access goes through the `TargetMemory` trait; probe-rs support is behind the default `probe` feature.
- `xtract-cli/`: the `xtract` command.
- `firmware/profile-demo/`: test firmware with known answers (3:2:1 time split, 1 kHz SysTick, ITM output), used to check results against hardware.

## License

MIT
