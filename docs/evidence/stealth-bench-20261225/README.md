# Stealth bench for v1.7.4 (2026-12-25)

Release check from AGENTS.md, "Stealth first". #995 changes the probe that runs
in the page before a click, so `scripts/stealth-bench.sh` applies to v1.7.4.

| Mode | Result |
| --- | --- |
| `--launch` | PASS: 8 of 8 checks, exit 0 ([launch.log](launch.log)) |
| relay | NOT_RUN |

This is not a full pass. The last line of `launch.log`, "all checks passed",
covers the `--launch` checks only.

## `--launch`

- Command: `scripts/stealth-bench.sh --launch`, with `CHROME_USE` set to the
  binary below.
- Binary: 1.7.4 release build of commit
  `9f89e08efb4c252ab25467b413fcc9f1ba388d4d`, macOS arm64, SHA-256
  `d2ae3e230f10df50b425fa689597177427ab49d73694e8fdfaaeaa5c973a2aad`. It was
  built for this check and is not the published release asset.
- Browser: the installed Google Chrome, headed, on a remote Mac with macOS 27.0
  and an unlocked desktop.
- `launch.log` is the script's output without color codes, followed by its exit
  code.

## Relay: why it did not run

- On the Mac used for `--launch`, the extension is installed (0.5.109) but its
  relay did not connect within 15 s. Waking it means clicking the extension or
  reloading it in a person's own Chrome, which was not done.
- On the build host, the screen was locked and chrome-use found no Chrome
  profile with the extension.
- A third Mac could not be reached over SSH.

The coordinating session decided to release without the relay half. Its reasons,
from reading the code and not from a relay run: both modes use the same click
probe, and the relay part of #996 only reads the browser's tab list when a
session closes, which pages cannot see.

Also NOT_RUN: comparing `Object.getOwnPropertyNames(window)` before and after.
