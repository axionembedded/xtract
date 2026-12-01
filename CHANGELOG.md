# Changelog

All notable changes to xtract (the `xtract` library and the `xtract-cli`
command). The format follows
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
- Test firmware with known answers (`firmware/profile-demo`) for the
  NUCLEO-F411RE, NUCLEO-L031K6 and NUCLEO-H753ZI.

### Known limitations

- The on-chip trace buffer and ETMv4 capture paths (written for the
  STM32H7) have run only against simulated registers, not hardware.
- On STM32F4 the ETM produces output only on the parallel trace port, so ETM
  capture there needs a trace probe and a package with trace pins.
