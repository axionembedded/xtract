# AGENTS.md

Guidance for coding agents working in this repository. `CLAUDE.md` imports this
file, so there is one source of truth; edit this file, not the shim.

## What this is

xtract extracts execution data (trace, PC samples) from Arm Cortex-M targets through a debug probe, so it can be visualized on the host after the code has run. It runs entirely on the host through probe-rs and needs no target-side code. For targets without a probe attached, the `xtract-target` firmware crate streams PC samples and timestamped events over a UART to `xtract serial`. It is a Rust rewrite of an earlier C prototype; the C code (ETMv3/ETB register headers, STM32CubeIDE example) is in git history before the rewrite.

## Commands

Host workspace (root `Cargo.toml`: crates `xtract`, `xtract-cli` and `xtract-target`; `xtract-target` is `no_std` but its protocol and ring buffer are tested on the host):

```sh
cargo build
cargo test                              # all unit tests; no hardware needed
cargo test -p xtract coresight::        # one module's tests
cargo test -p xtract walks_f411         # one test by name
cargo clippy --all-targets && cargo fmt
./target/debug/xtract list | info | sample | swo ...
cargo run -p xtract --example itm_dump -- capture.bin [exception]   # debug a raw SWO capture
cargo run -p xtract --example etm_decode -- <file> <tpiu|frames|raw> <id> <CR> <IDR> <CCER>   # ETM packet stats
```

`cargo test` does not relink `target/debug/xtract`; run `cargo build` before testing the CLI on hardware.

Test firmware is a separate workspace, cross-compiled (aliases in `firmware/profile-demo/.cargo/config.toml`):

```sh
cd firmware/profile-demo
cargo f411re    # -> target/f411re/thumbv7em-none-eabihf/release/profile-demo
cargo l031k6    # -> target/l031k6/thumbv6m-none-eabi/release/profile-demo
cargo h753zi    # -> target/h753zi/thumbv7em-none-eabihf/release/profile-demo (no board yet)
cargo f411re-uart   # also l031k6-uart, h753zi-uart: PC samples over the ST-LINK VCP -> target/<board>-uart/...
```

Read a `-uart` build with `xtract serial --port /dev/serial/by-id/usb-STMicroelectronics_STM32_STLink_<probe serial>-if02 --elf <elf>`.

Flash with OpenOCD (`probe-rs` CLI isn't installed). Use `stlink-dap.cfg` with `dapdirect_swd`: the default HLA transport can't do AP-level operations.

```sh
openocd -f interface/stlink-dap.cfg -c "adapter serial <SERIAL>" -c "transport select dapdirect_swd" \
  -f target/stm32f4x.cfg -c "program <elf> verify reset exit"     # stm32l0.cfg for the L031
```

## Architecture

- All hardware access goes through `TargetMemory` (`xtract/src/memory.rs`): 32-bit reads and writes on the target's memory map. Hardware logic (ROM table walking, discovery, sampling) is generic over it, so it's unit tested against `memory::fake::FakeMemory`. The fake memory maps in `coresight::tests::{stm32f411, stm32l031}` reproduce what the real boards reported; keep them in sync with hardware findings.
- `probe.rs` (feature `probe`, default) is the only probe-rs-specific code. `system_memory` finds the first MEM-AP with a debug base address and returns an `ApMemory` plus the root ROM table address. MEM-AP reads don't halt the core. Without `--chip`, `connect` tries probe-rs auto-detect (fails for STM32), then attaches as generic `Cortex-M0`. That works on any Cortex-M, because xtract only uses MEM-AP memory access.
- `discover.rs` combines the ROM table walk (`coresight.rs`), CPUID/DWT (`cortex_m.rs`) and the ETM ID (`etm.rs`) into `Capabilities::capture_paths()`. Component kinds are identified first by Arm part number, then by DEVARCH, then by CoreSight DEVTYPE.
- Anything that needs DWT/ETM registers wraps its work in `cortex_m::with_trace_enabled`, which sets DEMCR.TRCENA and restores it afterwards. Discovery and sampling must not leave target state changed.
- Host PC sampling: `sampler::sample_pcs` (poll `DWT_PCSR`) → `symbols::SymbolTable::from_elf` (ELF function symbols, Thumb bit cleared, Rust names demangled) → `profile::Profile` / `to_folded` / `to_speedscope`. The SWO path feeds hardware PC samples into the same `Profile`.
- SWO: `probe::start_swo` uses probe-rs `setup_tracing` (probe receiver, TPIU, ITM, DWT exception trace, vendor pin mux) and then adds PC sampling via `cortex_m::PcSamplePeriod`. It saves DEMCR, DWT_CTRL, ITM_TCR and ITM_TER for `stop_swo` to restore. The TPIU and the STM32 DBGMCU `TRACE_IOEN` setting are left configured. Raw bytes go to `itm::Timeline` (wraps `itm::Decoder`), then to `swv::analyze`.
- ETM pipeline: raw bytes → `tpiu::Deframer` (`new()` waits for a full sync `FF FF FF 7F` and is used for SWO and trace ports; `frame_aligned()` is for ETB/TMC dumps) → `tpiu::split_by_id` → `etmv3::Decoder` (waits for A-sync; packet format from `etmv3::Config::from_registers(ETMCR, ETMIDR, ETMCCER)`) → `etm_stats::analyze`. `probe::start_etm` = `start_swo` with the formatter + `etm::start` (ETMv3 programming sequence with stall, saves and restores registers). ETMv3 atoms are **per instruction**, not per branch. Turning atoms into an instruction trace needs a Thumb-2 decoder plus the ELF; that's not written yet.
- ETMv4 (Cortex-M7, ARMv8-M) has a parallel set of modules: `etm4` (registers and programming) and `etmv4` (packet decoder). `etmv4::Config::from_registers(TRCIDR0, TRCIDR1, TRCIDR2, TRCIDR8, TRCCONFIGR)`; `etm_stats::analyze_v4`. In ETMv4 an atom is a P0 (branch-type) element, not an instruction. ETMv4 exception "numbers" are ETM types: use `etmv4::cortex_m_exception` (IRQ0–7 = 16–23, IRQn ≥ 8 = 0x200 + n, 0x18–0x1A = debug halt / lazy FP / lockup).
- On-chip buffer path (`probe::start_etm_buffer`/`stop_etm_buffer`):
  1. `discover_all` walks every MEM-AP's ROM table. Components carry `ap`; access them with `probe::ap_memory(session, ap)`.
  2. Set DEMCR.TRCENA.
  3. `tmc::start_circular` (formatter on).
  4. `funnel::enable_all` on every funnel except `SWO_ONLY_FUNNELS`: the H7 SWTF must stay off when SWO isn't read, or backpressure stalls the trace bus.
  5. Start the ETM (`etm` or `etm4`, chosen by DEVARCH).
  6. Stop restores everything in reverse order. TMC data is frame-aligned, so use `Deframer::frame_aligned`.
- The ETMv4 decoder was written by a subagent from OpenCSD and checked against `v7m_svc_vector` and `v8m_svc_vector` `.ppl` listings (exact), plus `nmi_partial_exec`. The packet quirks it copied from OpenCSD are documented in `etmv4.rs`.
- The ETM decoder is written from Arm's OpenCSD (`decoder/source/etmv3/trc_pkt_proc_etmv3_impl.cpp`, BSD-3). orbuculum's `traceDecoder_etm35.c` has bugs (8-bit info byte tested against 32-bit masks, unshifted standard-format address bytes), so don't use it as the reference.
- Exports live in `export.rs`. JSON lines (`ItmRecord`, `EtmRecord`) serialize the packet enums directly: they derive `serde::Serialize` with `#[serde(tag = "type", content = "data")]`, so adding a packet variant changes the JSON schema. `Perfetto` builds Chrome trace-event JSON; times are µs from the first packet, with tracks as fixed `tid`s.
- Probe-less capture: `xtract-target` (firmware, `no_std`) and `xtract::serial` (host) share `xtract_target::protocol` (version 2).
  - **Frames.** Each is `COBS(kind, payload, Fletcher-16) 0x00`:
    - a header (CPUID, clock, sample period, timestamp flag) about every 128 frames;
    - batches of 8 PCs, with a sequence number counting sampling interrupts and the first sample's timestamp;
    - events: a `u16` sequence number, timestamp, ID, instant/begin/end, and a value for instants.
  - **Timestamps.** They are 32-bit core cycle counts, which the host unwraps (signed deltas, so a sample batch older than the last event is fine). Sequence gaps are drops. A sample sequence number going backwards means the target restarted, and decoding stops there.
  - **Sampler.** `pc_sampler!` emits an assembly trampoline (ARMv6-M compatible) that picks MSP or PSP from EXC_RETURN and tail-calls Rust with the stacked frame (PC is word 6).
  - **Queueing.**
    - Every frame is queued inside a PRIMASK critical section: the producers are the sampler plus `event`/`begin`/`end` from any context.
    - The UART interrupt consumes from the ring lock-free (atomic load and store only, since ARMv6-M has no CAS).
    - The header is encoded once in `start` and only copied after that. Encoding it in the critical section put about 1,500 cycles into whichever span it landed in.
  - **Format changes** mean bumping `protocol::VERSION`.
  - **Lints.** The crate denies `missing_docs` and `clippy::undocumented_unsafe_blocks`, and `protocol` forbids `unsafe_code`. Host clippy compiles the Arm-only code out and profile-demo's clippy doesn't lint its dependencies, so CI's firmware job also runs `cargo clippy -p xtract-target --target <thumb target>`.
- profile-demo's `uart` feature turns on cortex-m-rt's `device` feature and defines `__INTERRUPTS` itself (no PAC); `build.rs` writes an empty `device.x`. TIM2 samples at `CPU_HZ / SAMPLE_HZ + 1` cycles, one more than a multiple of the SysTick period, so it doesn't alias with SysTick. Timestamps come from `DWT_CYCCNT` on the F411 and H753, and on the L031 from SysTick (ticks times the period, plus how far the counter has gone down, counting a pending wrap).
- `itm::Decoder::after_sync()` discards bytes until the first sync pattern. Captures start with TPIU-reconfiguration noise and mid-packet bytes, which decode into plausible phantom packets (fake stimulus ports, a fake PendSV), so don't decode before sync by default. `Timeline::finish()` returns packets after the last timestamp instead of timing them, because their time is unknown.

## Hardware facts

Verified on the boards unless a bullet says otherwise.

- STM32F411 (Cortex-M4): ITM, DWT (cycle counter, PCSR), TPIU and ETMv3.5 at `0xE0041000`, but **no ETB or other on-chip trace buffer**. ETM data can only leave through the TPIU: a parallel trace port or SWO. The old C code's ETB at `0xE0051000` never existed.
- STM32L031 (Cortex-M0+): only SCS, DWT (2 comparators, PCSR works) and BPU. No ITM, SWO, ETM or MTB. ST's vendor ROM table at `0xF0000000` nests the Arm table at `0xE00FF000`.
- On ARMv6-M the DWT_CTRL `NO*` feature bits are reserved; `DwtInfo::decode` treats baseline cores as having none of those features.
- SWO on the F411 works through the Nucleo's ST-LINK/V2-1 at 2 MHz baud with a 16 MHz HSI clock.
  - **Local timestamps on this Cortex-M4 read one tick short.** (sum of LTS deltas + number of LTS packets) between SysTick entries equals the 16000-cycle reload exactly. Without that, the period read 15993. `itm::LTS_EXTRA_TICKS` adds 1 per LTS. If another core disagrees, measure it the same way with `itm_dump`, using `profile-demo` with SysTick before changing it.
  - The ITM also emits global timestamp packets (probe-rs sets GTSFREQ).
  - With `--pc-interval 4096`, about one overflow per second occurs. At 8192 there are none.
- ETM on the F411:
  - ETMv3.5, FIFOFULL (stall) supported, no ETM address comparators, alternative branch encoding.
  - **The ETM is silent while DBGMCU_CR.TRACE_MODE = async (SWO).** Setting a synchronous mode (`0xA7`/`0xE7`) made it emit, but the TPIU then stops driving SWO. So ETM over SWO is not possible on STM32F4, even though the TPIU formatter does run over SWO: ITM arrives framed on ID 13, and SysTick timing checks out exactly.
  - The 64-pin F411RE has no PE2–PE6 trace pins (from ST's LQFP64 pinout as remembered; not checked against the datasheet), so this board can't capture ETM even with a probe.
  - TPIU full syncs over SWO are rare (about 1 per second), so frame decode starts late.
- **ITM, TPIU and DEMCR settings survive a system reset** (debug power domain). A stale ITM setup from an earlier debug session, with nothing draining SWO, made profile-demo's ITM writes crawl, so `main` took 80% of the samples. Clearing the ITM enable underneath firmware that was already polling a stimulus port hung it until reset. The `uart` build therefore skips the ITM writes. A power cycle clears all of this.
- Nucleo ST-LINK virtual COM ports: USART2 on PA2 (AF7) on the F411RE, USART2 on PA2 (AF4) on the L031K6, USART3 on PD8 (AF7) on the H753ZI (the H753 one is from UM2407, untested). The ST-LINK buffers VCP data while the port is closed and delivers it in a burst on open, so `xtract serial` discards the first 250 ms.
- `xtract serial` on the boards (115200 baud): the F411 at 1 kHz gives the 3:2:1 split exactly, 0 drops, and target time that matches wall time. SysTick shows up at 0.07% once its priority is below the sampler's. The UART interrupt never shows up on the F411: it's started by the sampler and clocked from the same 16 MHz, so it phase-locks with the sampling interrupt. On the L031 (500 Hz, 2.1 MHz MSI) the UART interrupt takes 11% of the samples.
- `xtract serial` events on the boards (30 s captures):
  - **SysTick event (ID 3), every 1000 ticks.**
    - L031: exactly 2,097,000 cycles apart, 29 of 29.
    - F411: exactly 16,000,000 cycles apart, 26 of 29, with an exact mean. The outliers, ±1,800 cycles, happen when a masked calibration span delays SysTick.
  - **Calibration spans (IDs 4–6, interrupts masked).**
    - F411: exactly 1273, 1371 and 1470 cycles in 99% of cases; the rest are +227, a header copy.
    - L031: within about ±10 cycles of 1491, 1611 and 1735 (its timestamp code takes data-dependent paths).
  - **The masking limit, learned the hard way.**
    - The L031's SysTick timestamp loses a whole period (±2,097 cycles) if interrupts stay masked for longer than one SysTick period, because a second wrap can't be seen.
    - On the M0+ the begin and end events alone cost about 1,400 cycles inside the masked window, so the calibration loops are only 10, 20 and 30 iterations.
  - **Work spans (IDs 0–2)** include the sampler, SysTick and the UART interrupts sending bytes queued by the previous span, so they are near 3:2:1 but not exact.
- Measure xtract-target's real overhead with the probe, whose `DWT_PCSR` polling isn't tied to the target clock: run `xtract sample` while `xtract serial` reads the VCP. The ST-LINK serves SWD and the VCP at the same time without disturbing either. On the F411 `uart` build at 1 kHz, the probe saw 4.6% outside the work functions (1.85% in the USART interrupt, 0.86% in frame encoding, the rest in the sampler and SysTick), while `xtract serial` showed 0.17%.
- STM32H7 (from probe-rs's `vendor/st/sequences/stm32h7.rs`; no board yet):
  - Debug components are on AP2: DBGMCU `0xE00E1000`, SWTF `0xE00E4000`, CSTF (feeds ETF + TPIU) `0xE00F3000`. CPU components (ETM `0xE0041000`) are on AP0.
  - probe-rs enables the D1/D3 debug clocks and TRACECK on attach only when the chip is known, so pass `--chip`.
  - The ETF is 4 KB. The NUCLEO-H743ZI2 is obsolete; the NUCLEO-H753ZI (same RM0433 silicon plus crypto) is the board to use.
  - None of the H7 path (TMC, funnels, ETMv4 programming, multi-AP discovery) has run on hardware yet; it's tested only against `FakeMemory`.
- Validation data: OpenCSD's `decoder/tests/snapshots/TC2/cstrace.bin` is a frame-aligned ETB dump. It holds ETMv3 (Cortex-A7, cycle-accurate, standard branch encoding, 64-bit timestamps) on IDs 0x10–0x12, with register values in `device_*.ini`. All three decode with zero invalid packets. Building OpenCSD (third-party code) to diff against its packet lister needs the maintainer's go-ahead first.

## Validating profiles

`firmware/profile-demo` spends time in `work_heavy`/`work_medium`/`work_light` at 3:2:1, so samples should come out near 50/33/17%. It also runs SysTick at 1 kHz (period `CPU_HZ/1000` cycles, so exactly 16000 on the F411 and a sharp check for SWO timing), and on the F411 writes the loop count to ITM port 1 and `ticks N` text to port 0 about once a second. The ITM writes check TCR.ITMENA and TER first, so they cost nothing without a debugger. The loop bound goes through `black_box` so every function's loop has the same instructions. Without that, M0+ codegen differed per function and skewed the expected split to 45/36/18. Check disassembly (`arm-none-eabi-objdump -d`) before blaming the sampler.

## Roadmap

Next:
- Probe-less capture, the next steps:
  - ITM/DWT over SWO into a USB-UART adapter. The firmware programs the TPIU, or on the H7 the ST SWO component and SWTF. This needs an adapter.
  - Dumping the H7's ETF over a UART.
  - Event names sent by the firmware, instead of `--event-name`.
  - A dithered sampling period, to stop the sampler phase-locking with its own UART interrupt.
- Bring up the H7 path on a NUCLEO-H753ZI (the maintainer is getting one).
- Instruction-level reconstruction: a Thumb-2 decoder, then walking atoms through the ELF code. OpenCSD's ETMv4 snapshots include code bytes and expected instruction ranges.
- Plain CoreSight ETB readout.

## Hard rules

### Workflow

- `main` is PR-gated: branch, push, open a PR, wait for the required checks, squash-merge, delete the branch. Never push to `main` directly, even though admins can bypass the protection.
- Branch protection names the required checks by their literal CI job name: `Format`, `Clippy`, `Test`, `Library without probe-rs`, `Firmware (f411re)`, `Firmware (l031k6)`, `Firmware (h753zi)` (`.github/workflows/ci.yml`). Renaming or adding a required job blocks every merge until the protection rule is updated. Never skip a required job with `paths-ignore` or a job-level `if:`; an unreported required check blocks the PR forever. Guard steps on the `changes` job's output instead, as the existing jobs do.
- Actions are pinned by commit SHA with a `# vN` comment; Dependabot keeps them current.
- Python tooling goes in a venv, never the system Python and never `pip install --break-system-packages`. One-off analysis scripts run with `python3 -I`.

### Gates and checks

- **A new CI gate or check must be shown to fail before it is trusted:** plant the defect it exists to catch and confirm it is reported.
- A green check or a zero exit status is not evidence that something happened: confirm the result directly. For trace code that means the known answers from `profile-demo`: the 3:2:1 split, the exact 16000-cycle SysTick period on the F411, the ITM text and port values.
- Code that touches target registers and has only run against `FakeMemory` must say so (in the doc comment, commit message and PR) until it has run on hardware.
- Boards on the bench can be reflashed by other work. If SWO is garbled or every sample is `[unknown]`, check what is in flash before debugging xtract.

### Rust version and dependencies

- The MSRV is `rust-version` in the root `Cargo.toml` (1.89, set by probe-rs 0.32), and CI's Test job runs the tests on it. Raise it only when a dependency or a language feature needs it, and say why in the commit; the declared version must be one CI has tested.
- Firmware builds never use `RUSTFLAGS`: it would replace `.cargo/config.toml`'s `-Tlink.x`. CI fails the firmware build on any `warning` line in its log instead.

### Changelog

- Every user-visible change adds an entry under `## [Unreleased]` in `CHANGELOG.md` (Keep a Changelog), in the same PR.

### Style

- `cargo fmt` defaults; clippy with `-D warnings` (CI enforces both).
- Public-facing text (release notes, commit messages, PR bodies, docs) is full prose.

## Before pushing

| Change touches | Run |
|---|---|
| Anything | `cargo fmt --all --check`, `cargo clippy --workspace --all-targets -- -D warnings`, `cargo test --workspace` |
| `xtract/` public API or doc comments | `RUSTDOCFLAGS="-D warnings" cargo doc -p xtract --no-deps` |
| `xtract/` outside `probe.rs` | `cargo test -p xtract --no-default-features` |
| `Cargo.toml` dependencies or newer language features | `cargo +1.89 test --workspace` (the MSRV) |
| `firmware/` or `xtract-target/` | `cargo f411re`, `cargo l031k6`, `cargo h753zi` and their `-uart` variants, and clippy for each with `-- -D warnings`; `cargo clippy -p xtract-target --target thumbv6m-none-eabi -- -D warnings` (and `thumbv7em-none-eabihf`) |
| Code that drives hardware (`probe.rs`, `sampler`, SWO, ETM, TMC, funnel, `xtract-target`) | Run it on the boards against `profile-demo` (the `-uart` build for `xtract-target`) and check the known answers above |
| A packet decoder | The OpenCSD snapshot tests (part of `cargo test`) must still match exactly |
