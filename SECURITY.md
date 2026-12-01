# Security Policy

## Reporting a vulnerability

Please report security issues privately through GitHub's private vulnerability
reporting: open the repository's **Security** tab and choose **Report a
vulnerability** (or go to
<https://github.com/axionembedded/xtract/security/advisories/new>). Do not open a
public issue for a suspected vulnerability.

Include what you can of:

- the affected command, decoder or module, and the xtract commit or release;
- the target chip and debug probe, if hardware is involved;
- a minimal reproducer (a raw capture saved with `--save-raw`, a firmware ELF,
  or the exact command line) and what goes wrong.

xtract is maintained by one person, so responses are best effort. You can expect
an acknowledgement within a week and an assessment once the report has been
reproduced. Fixes land on `main` and ship in the next release, and the advisory
credits the reporter unless they prefer otherwise.

## Supported versions

Security fixes go to `main` and the latest release. Older releases are not
patched.

## Scope

In scope: the trace and ELF parsing in the `xtract` library and command-line
tool, which read untrusted input (raw SWO, TPIU and trace buffer captures, and
firmware ELF files); for example a capture that makes a decoder panic, hang or
read out of bounds. Also in scope: xtract leaving a target in an unexpected
state, for example trace registers it changed and did not restore.

Out of scope: the test firmware under `firmware/`, which is a demonstration
rather than hardened code, and the behaviour of probe-rs or the debug probe
itself (please report those upstream). Reports about them are still welcome as
ordinary issues.
