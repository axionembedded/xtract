# xtract

A free, open-source tool and Rust library for extracting execution data from Arm Cortex-M targets so it can be visualized on the host after the code has run.

xtract talks to the target through a debug probe (via [probe-rs](https://probe.rs)). It doesn't need any code on the target. Without a probe, firmware that uses the small `xtract-target` crate can stream PC samples and timestamped events over a UART instead.

## What works today

| Capture path | Status | Needs |
|---|---|---|
| PC sampling over SWD (`DWT_PCSR`) | Working | Any SWD probe; Cortex-M with DWT PCSR |
| Trace capability discovery | Working | Any SWD probe |
| ITM/DWT over SWO | Working | Probe with SWO capture (ST-LINK/V2-1 and later); ARMv7-M or later |
| ETM instruction trace (ETMv3, ETMv4) | Decoders working; capture depends on the chip | An on-chip trace buffer (e.g. STM32H7), or a parallel trace probe and trace pins |
| PC sampling and timestamped events over a UART (no probe) | Working | `xtract-target` in the firmware, a timer and a UART; any Cortex-M |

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

`xtract etm` programs the ETM (ETMv3 on Cortex-M3/M4, ETMv4 on Cortex-M7 and ARMv8-M) and captures its output into one of two sinks:

- `--sink buffer`: the on-chip trace buffer (a CoreSight TMC configured as ETF/ETB). This needs no trace probe. The target runs for `--duration` seconds, then xtract stops trace and reads the buffer over SWD. The buffer is circular, so it holds the most recent trace: 4 KB on an STM32H7.
- `--sink swo`: SWO through the TPIU formatter, with the ITM alongside. This needs `--clock`. By default the ETMv3 stalls the core rather than dropping trace when SWO can't keep up.
- `--sink auto` (the default) uses the buffer when the target has one.

The report gives atom counts, exception entries and branch targets. In ETMv3 an atom is one instruction; in ETMv4 it's one branch-type element. With `--branch-output`, every taken branch carries its address, so function call counts come out without disassembling the firmware. xtract restores every register it touched: ETM, TMC, trace funnels and DEMCR.

```sh
xtract etm --probe <serial> --chip STM32H753ZITx --elf firmware.elf --branch-output   # on-chip buffer
xtract etm --probe <serial> --chip <chip> --sink swo --clock <hz> --elf firmware.elf
xtract etm --input capture.bin --elf firmware.elf                       # TPIU stream from any capture tool
xtract etm --input buffer.bin --frame-aligned --etm-regs CR,IDR,CCER    # ETMv3 buffer dump
xtract etm --input etm.bin --unformatted --etm4-regs IDR0,IDR1,IDR2,IDR8,CONFIGR      # raw ETMv4 stream
```

On an STM32H7, pass `--chip` (for example `STM32H753ZITx`). probe-rs only enables the H7's debug clock domains when it knows the chip, and the trace buffer and funnels are unreachable without them.

Whether ETM capture works depends on the chip:

- On STM32F4, the ETM only produces output when DBGMCU `TRACE_MODE` selects the synchronous (parallel) trace port, and that turns SWO off. ETM therefore needs a parallel trace probe on these chips. `xtract etm` explains this when the ETM stream is empty.
- The NUCLEO-F411RE's 64-pin STM32F411RE has no trace port pins, so its ETM can't be captured at all.
- Chips with a TMC-based on-chip trace buffer (such as the STM32H7's 4 KB ETF) can capture without a trace probe using `--sink buffer`. This hasn't been run on real hardware yet. Plain CoreSight ETBs aren't supported yet.

Both decoders were checked against Arm's OpenCSD test snapshots:

- ETMv3: TC2, three Cortex-A7 ETMs, about 19,500 packets with no invalid ones.
- ETMv4: Cortex-M7 and ARMv8-M SVC traces matched OpenCSD's packet listings exactly, and a Cortex-M33 NMI trace decoded cleanly.

### Without a debug probe

`xtract serial` profiles and times a target that has no debug session, from data the firmware sends over a UART. The firmware uses the `xtract-target` crate (`no_std`, ARMv6-M and later):

- **PC samples.** A timer interrupt records the PC it interrupted. `xtract_target::pc_sampler!` defines the handler.
- **Events.**
  - `xtract_target::event(id, value)` marks a point in time.
  - `begin(id)`/`end(id)` (or `span(id, || ...)`) mark spans.
  - Both are timestamped in core cycles, from `DWT_CYCCNT` on Cortex-M3 and up, or from a counter the firmware supplies on Cortex-M0/M0+.
  - They can be sent from any context, including interrupt handlers.
- **Transport.**
  - Everything is encoded into checksummed frames and queued in a 512-byte buffer, which the UART's transmit interrupt drains. `xtract_target::stm32::Usart` drives STM32 USARTs.
  - Nothing blocks. When the UART falls behind, whole frames are dropped and xtract reports how many samples and events were lost.
- **Setup.** The firmware sets up the clocks, pins and vectors. `firmware/profile-demo/src/uart.rs` is a complete example for three Nucleo boards.

```sh
cd firmware/profile-demo && cargo f411re-uart      # flash target/f411re-uart/.../profile-demo
xtract serial --port /dev/serial/by-id/usb-STMicroelectronics_STM32_STLink_<serial>-if02 \
    --elf target/f411re-uart/thumbv7em-none-eabihf/release/profile-demo --duration 30 \
    --event-name 0=work_heavy --event-name 1=work_medium --event-name 2=work_light \
    --event-name 3=second --event-name 4=cal_10 --event-name 5=cal_20 --event-name 6=cal_30 \
    --perfetto timeline.json --packets events.jsonl
```

```
Target: CPUID 0x410fc241, 16000000 Hz core clock, sampling every 16001 cycles (999.9 Hz), cycle timestamps
29.86 s of target time: 29856 samples (0 dropped, 0.0%), 5514 events (0 dropped), 0 bad frames

 samples       %  function
   14587  48.86%  profile_demo::work_heavy
    9745  32.64%  profile_demo::work_medium
    4893  16.39%  profile_demo::work_light
  ... 7 more

  id  event               count interval (cyc)        dur min     dur mean      dur max   mean (us)
   0  work_heavy            457      1046240.5          62781      65817.7        68659     4113.61
   1  work_medium           457      1046240.4          43442      44911.4        47520     2806.96
   2  work_light            457      1046240.5          22567      23132.4        25353     1445.77
   3  second                 30     16000000.0              -            -            -           -  last value 30000
   4  cal_10                457      1046240.4           1271       1275.0         1500       79.69
   5  cal_20                457      1046240.4           1369       1372.5         1598       85.78
   6  cal_30                457      1046240.4           1468       1472.5         1697       92.03
```

The event table reports per event ID:

- the count;
- the mean interval between occurrences;
- span durations (min, mean and max) in core cycles;
- the last value of instant events.

Spans include any interrupts that land in them. The `cal_*` spans run with interrupts masked, so they take the same number of cycles every time; the occasional +227 cycles is a periodic header being queued.

- On a Nucleo, the ST-LINK's virtual COM port carries the UART. The ST-LINK only acts as a USB serial adapter there; nothing attaches to the debug port. Any 3.3 V USB-UART adapter works too.
- At 115200 baud the link carries about 1,900 samples per second (about 6 bytes per sample), or about 800 events per second (13 to 17 bytes each).
- In Perfetto, PC samples and events share one timeline. Each event ID gets a track, with spans as slices and instant events as markers carrying their value. `--packets` writes every event with its cycle count and time as JSON lines.
- The sampler only sees code it can interrupt, so give its timer the highest priority. Handlers at the same or a higher priority never appear in the profile.
- Times are target time in core cycles, from the timestamps (or, without them, the sample number times the sampling period). `--save-raw` and `--input` save and decode captures, and `--perfetto`, `--speedscope` and `--folded` work as with `sample`.

### Exports

| Flag | Commands | Format | Open with |
|---|---|---|---|
| `--perfetto out.json` | `sample`, `serial`, `swo`, `etm` (ITM part) | Chrome trace-event JSON with tracks for exceptions (nested spans), the function each PC sample landed in, ITM port 0 text lines, other ITM port writes, and overflows | [ui.perfetto.dev](https://ui.perfetto.dev), `chrome://tracing` |
| `--packets out.jsonl` | `swo`, `etm`, `serial` | One JSON object per decoded packet: `{"stream", "ticks", "seconds", "packet": {"type", "data"}}` for ITM, `{"stream", "index", "packet"}` for ETM, `{"stream", "cycles", "seconds", "id", "name", "kind", "value"}` for `xtract-target` events | `jq`, pandas, scripts |
| `--speedscope out.json` | `sample`, `serial`, `swo` | Time-ordered sampled profile | [speedscope.app](https://www.speedscope.app) |
| `--folded out.txt` | `sample`, `serial`, `swo` | Folded stacks (`function count`) | flamegraph.pl, inferno, speedscope |
| `--save-raw out.bin` | `serial`, `swo`, `etm` | The bytes as captured (UART stream, ITM stream, TPIU frames, or trace buffer contents) | xtract `--input`, OpenCSD, orbuculum |

ETM packets carry no time in the current capture setups, so ETM data goes to `--packets` but not onto the Perfetto timeline.

```sh
jq -c 'select(.packet.type == "Exception")' out.jsonl | head
```

### Choosing between `sample` and `swo`

- `sample` works on any Cortex-M with a DWT, including Cortex-M0+. The host polls the PC about 1,700 times a second over an ST-LINK, at irregular intervals.
- `swo` PC samples are taken by the hardware every N cycles, so there are more of them and they carry cycle-exact timestamps. Because they're strictly periodic, they can alias with periodic interrupts. For example, sampling every 8192 cycles against a 16000-cycle SysTick only ever lands on 125 distinct SysTick phases, so the handler shows up at either 0% or 0.8%. Choose an interval that doesn't share large factors with your interrupt periods, or cross-check with `sample`.
- If `swo` reports overflows, the ITM dropped packets because SWO couldn't keep up. Raise `--pc-interval`. Exception periods are computed only from intervals that don't span an overflow.

Both are statistical: they show where time goes, not exact control flow.

## Layout

- `xtract/`: the library. Hardware access goes through the `TargetMemory` trait; probe-rs support is behind the default `probe` feature.
- `xtract-cli/`: the `xtract` command.
- `xtract-target/`: the `no_std` firmware crate for probe-less sampling, and the wire format it shares with the host.
- `firmware/profile-demo/`: test firmware with known answers (3:2:1 time split, 1 kHz SysTick, ITM output), used to check results against hardware.

### Test firmware

The firmware is a separate Cargo workspace with one build alias per board:

```sh
cd firmware/profile-demo
cargo f411re    # NUCLEO-F411RE -> target/f411re/thumbv7em-none-eabihf/release/profile-demo
cargo l031k6    # NUCLEO-L031K6 -> target/l031k6/thumbv6m-none-eabi/release/profile-demo
cargo h753zi    # NUCLEO-H753ZI -> target/h753zi/thumbv7em-none-eabihf/release/profile-demo
```

Each alias has a `-uart` variant (`cargo f411re-uart` and so on, output under `target/<board>-uart/`) that also streams PC samples and events over the ST-LINK virtual COM port for `xtract serial`. It samples at 1 kHz (500 Hz on the L031) and leaves the ITM alone. The events have known answers:

- **IDs 0–2:** spans around the three work functions, every 8th loop.
- **ID 3:** an event from SysTick every 1000 ticks, so exactly `CPU_HZ` cycles apart.
- **IDs 4–6:** calibration spans of 10, 20 and 30 loop iterations with interrupts masked, each a constant number of cycles.

Flash the ELF with any tool, for example `probe-rs download --chip <chip> <elf>` or OpenOCD's `program <elf> verify reset exit`. Then pass the same ELF to xtract's `--elf`.

## License

MIT
