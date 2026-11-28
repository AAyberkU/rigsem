# Changelog

All notable changes to this project are documented here. The format follows
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and the project uses
[Semantic Versioning](https://semver.org/). Until 1.0, command output, flags and the config format
may change between minor versions; every such change is listed here.

## [0.1.0] - Unreleased

First release.

### Added

- `rigsem run`: reserve CPU threads, RAM and VRAM, wait in a queue when the machine is full, run
  the job at Below Normal CPU, low memory and low I/O priority, and print one summary line.
- Learning planner: reservations come from the 90th-percentile peak of the last runs of the same
  kind (times 1.2), then from `--ram`, `--vram`, `--cpu`, `--gpu` estimates, then from defaults.
- Soft by design: jobs are never killed, suspended, throttled or rejected. Overuse and VRAM spill
  only print warnings. A request larger than the machine runs alone.
- Queue: FIFO with backfill and a starvation limit, a heavy GPU slot (default 1), and optional
  holding of heavy GPU jobs while a game runs.
- Shared SQLite ledger with liveness checks, so there is no daemon and no stale lock.
- Commands: `status`, `plan`, `history`, `forget`, `doctor`, `config path|show|init`, and `--json`
  output for read commands.
- Windows platform layer: job objects, Direct3D (DXGI) adapter discovery, GPU memory and engine
  counters (vendor-neutral, so AMD and Intel GPUs are expected to work), integrated-GPU handling.
- Claude Code plugin: `rigsem` skill, `PreToolUse` hook that wraps known heavy Bash and
  PowerShell commands in bypass-permissions mode (and only suggests `rigsem run` in other modes), and `SessionStart` / `SubagentStart` hooks that add a one-line load summary.
- `install.ps1`, release builds for x86_64 and aarch64 Windows, CI.
- Stub platform module for other operating systems (compiles, reports "not supported yet").
