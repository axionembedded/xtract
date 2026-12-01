# GitHub Copilot Instructions for xtract

The instructions for every coding agent are in [`AGENTS.md`](../AGENTS.md) at the
repository root. Follow those; this file adds nothing to them.

The rules most often missed:

- Changes reach `main` through a pull request with the required checks green; never push to `main` directly.
- All target access goes through the `TargetMemory` trait, and code that changes target registers restores them afterwards.
- Code that touches hardware and has only run against `FakeMemory` says so until it has run on a board.
- Warnings are errors: `cargo fmt --all --check` and `cargo clippy --workspace --all-targets -- -D warnings` must pass.
