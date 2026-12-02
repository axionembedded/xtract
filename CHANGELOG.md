# Changelog

All notable changes to xtract (the `xtract` library, the `xtract-cli`
command and the `xtract-target` firmware crate). The format follows
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and the crates follow
[Semantic Versioning](https://semver.org/) (before 1.0, a minor version bump may
break the API).

## [Unreleased]

Nothing is released yet. Everything below is on `main`.

### Added

- A Rust rewrite of the earlier C prototype, as a host-side library and
  command-line tool that reach the target through a debug probe (probe-rs) and
  need no code on the target.
- `xtract info`: walks the CoreSight ROM tables behind every memory access port
  and reports the debug and trace hardware and which capture paths work.
- `xtract sample`: statistical PC sampling by polling `DWT_PCSR` over SWD, with
  ELF symbolization; works on any Cortex-M with a DWT, including Cortex-M0+.
- `xtract swo`: ITM and DWT trace over SWO, with exception timing, ITM
  stimulus port output and hardware PC samples timed in core cycles.
- `xtract etm`: ETM instruction trace (ETMv3 and ETMv4 decoders) captured into
  an on-chip trace buffer (TMC configured as ETF or ETB) or over SWO through
  the TPIU formatter, with saved captures decodable later with `--input`.
- Exports: Perfetto timelines (`--perfetto`), decoded packets as JSON lines
  (`--packets`), speedscope and folded-stack profiles, and raw captures
  (`--save-raw`).
  ITM overflows are process-wide markers in the Perfetto timeline, so they
  appear inside the firmware's track group rather than on a separate unnamed
  track.
- Test firmware with known answers (`firmware/profile-demo`) for the
  NUCLEO-F411RE, NUCLEO-L031K6 and NUCLEO-H753ZI.
- Profiling without a debug probe: the `xtract-target` crate (`no_std`) samples
  the PC from a timer interrupt in the firmware and streams the samples over a
  UART, and `xtract serial` reads them from a serial port (such as a Nucleo's
  ST-LINK virtual COM port) into the same profiles and exports as
  `xtract sample`. Samples are timed by the target's sampling period, and
  samples the target dropped because the UART couldn't keep up are counted.
  profile-demo's `uart` builds (`cargo f411re-uart` and so on) use it.
- Timestamped events over a UART: `xtract_target::event(id, value)` and
  `begin`/`end`/`span` mark points in time and spans in core clock cycles
  (`DWT_CYCCNT` on Cortex-M3 and up, or a firmware-supplied counter), from any
  context. `xtract serial` prints per-ID counts, intervals and span durations,
  puts events on the Perfetto timeline next to the PC samples, and writes them
  as JSON lines with `--packets`. Event IDs are named with `--event-name`.
- `xtract-target` documents every public item and enforces it with
  `#![deny(missing_docs)]`. Every `unsafe` block must carry a `SAFETY` comment
  (`clippy::undocumented_unsafe_blocks`), and `xtract_target::protocol`, which
  the host shares, contains no `unsafe` code at all (`#![forbid(unsafe_code)]`).

### Known limitations

- `xtract serial` has run on the NUCLEO-F411RE and NUCLEO-L031K6. The
  NUCLEO-H753ZI wiring in profile-demo's `uart` build is untested.

- The on-chip trace buffer and ETMv4 capture paths (written for the
  STM32H7) have run only against simulated registers, not hardware.
- On STM32F4 the ETM produces output only on the parallel trace port, so ETM
  capture there needs a trace probe and a package with trace pins.
