---
name: Bug report
about: Create a report to help us improve
title: ''
labels: ''
assignees: ''

---

**Describe the bug**
A clear and concise description of what the bug is.

**To reproduce**
The `xtract` command you ran, with its full output:

```
xtract ...
```

**Expected behavior**
A clear and concise description of what you expected to happen.

**Target and probe (please complete the following information):**
 - Chip and board: [e.g. STM32F411RE on NUCLEO-F411RE]
 - Debug probe: [e.g. on-board ST-LINK/V2-1, J-Link]
 - Output of `xtract info --probe <serial> --chip <chip>`
 - Core clock, if using SWO: [e.g. 16 MHz]

**Host (please complete the following information):**
 - OS: [e.g. Ubuntu 24.04]
 - xtract version or commit: [e.g. 0.1.0, 0f500e2]

**Captures**
If the problem is in decoding, attach the raw capture (`--save-raw`) and the
firmware ELF if you can share them; both make the problem reproducible without
your hardware.

**Additional context**
Add any other context about the problem here.
