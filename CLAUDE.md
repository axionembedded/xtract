# CLAUDE.md

This file provides guidance to Claude Code (claude.ai/code) when working with code in this repository.

## What this is

xtract extracts execution data (trace, PC samples) from Arm Cortex-M targets through a debug probe, so it can be visualized on the host after the code has run. It runs entirely on the host through probe-rs and needs no target-side code. It is a Rust rewrite of an earlier C prototype; the C code (ETMv3/ETB register headers, STM32CubeIDE example) is in git history before the rewrite.

## Commands

Host workspace (root `Cargo.toml`: crates `xtract` and `xtract-cli`):

```sh
cargo build
cargo test                              # all unit tests; no hardware needed
cargo test -p xtract coresight::        # one module's tests
cargo test -p xtract walks_f411         # one test by name
cargo clippy --all-targets && cargo fmt
./target/debug/xtract list | info | sample ...
```

`cargo test` does not relink `target/debug/xtract`; run `cargo build` before testing the CLI on hardware.

Test firmware is a separate workspace, cross-compiled (aliases in `firmware/profile-demo/.cargo/config.toml`):

```sh
cd firmware/profile-demo
cargo f411re    # -> target/thumbv7em-none-eabihf/release/profile-demo
cargo l031k6    # -> target/thumbv6m-none-eabi/release/profile-demo
```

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
- Pipeline: `sampler::sample_pcs` (poll `DWT_PCSR`) → `symbols::SymbolTable::from_elf` (ELF function symbols, Thumb bit cleared, Rust names demangled) → `profile::Profile` / `to_folded` / `to_speedscope`.

## Hardware facts (verified on the boards)

- STM32F411 (Cortex-M4): ITM, DWT (cycle counter, PCSR), TPIU and ETMv3.5 at `0xE0041000`, but **no ETB or other on-chip trace buffer**. ETM data can only leave through the TPIU: a parallel trace port or SWO. The old C code's ETB at `0xE0051000` never existed.
- STM32L031 (Cortex-M0+): only SCS, DWT (2 comparators, PCSR works) and BPU. No ITM, SWO, ETM or MTB. ST's vendor ROM table at `0xF0000000` nests the Arm table at `0xE00FF000`.
- On ARMv6-M the DWT_CTRL `NO*` feature bits are reserved; `DwtInfo::decode` treats baseline cores as having none of those features.

## Validating profiles

`firmware/profile-demo` spends time in `work_heavy`/`work_medium`/`work_light` at 3:2:1, so samples should come out near 50/33/17%. The loop bound goes through `black_box` so every function's loop has the same instructions. Without that, M0+ codegen differed per function and skewed the expected split to 45/36/18. Check disassembly (`arm-none-eabi-objdump -d`) before blaming the sampler.

## Roadmap

Next: ITM/DWT over SWO on the F411 (probe-rs `Session::setup_tracing` / `read_trace_data` support ST-LINK SWO). Then ETM decode (ETMv3 packets, possibly ETM over SWO with TPIU formatting), and real ETM capture once a trace probe or a part with an on-chip buffer is available.
