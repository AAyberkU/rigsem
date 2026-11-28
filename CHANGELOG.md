# Changelog

All notable changes to this project are documented here. The format follows
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and the project uses
[Semantic Versioning](https://semver.org/). Until 1.0, command output, flags and the config format
may change between minor versions; every such change is listed here.

## [Unreleased]

### Added

- macOS: the GPU % of a job is now its own GPU time (per-process, from the accelerator's IOKit user
  clients), not the machine-wide busy %. A CPU-only job next to a video or game is no longer
  learned as `gpu heavy`; where the clients do not exist the GPU class is left unmeasured.
  `gpu.game_gpu_threshold_percent` now works on macOS.
- macOS support (Apple Silicon tested, Intel untested): RAM and CPU measurement, process-tree
  sampling by PID plus start time, nice +10 and utility I/O priority, Ctrl+C passthrough, the Apple
  GPU as an integrated adapter (VRAM requests count as RAM), and the Claude Code hook. GPU busy %
  and GPU memory from IOKit (no root), available RAM that stops the queue before
  macOS swaps (free + purgeable + file cache, minus a 5 % reserve and swap growth, capped by
  `kern.memorystatus_level`), but no thread reservation (`cpu.reserve_threads`). CI runs fmt, clippy and
  tests on `macos-latest`.

## [0.1.0] - 2026-11-28

First release.

### Added

- `rigsem run`: reserve CPU threads, RAM and VRAM, wait in a queue when the machine is full, run
  the job at Below Normal CPU, low memory and low I/O priority, and print one summary line.
- Learning planner: reservations come from the 90th-percentile peak of the last runs of the same
  kind (times 1.2), then from `--ram`, `--vram`, `--cpu`, `--gpu` estimates, then from defaults.
- Soft by design: jobs are never killed, suspended, throttled or rejected. Overuse and VRAM spill
  only print warnings. A request larger than the machine runs alone.
- Queue: FIFO with backfill and a starvation limit, a heavy GPU slot (default 1), and optional
  holding of heavy GPU jobs while a game runs. A starved job holds younger ones unless it waits
  only for the GPU (heavy slot or game) and the younger job needs no GPU.
- `queue.idle_admit_s` (default 600): when no rigsem job runs, the oldest job starts after this
  long even if programs outside rigsem hold the RAM or VRAM it reserved, with a one-line note.
  `rigsem plan --json` reports it as `idle_admit`.
- Ctrl+C and Ctrl+Break reach the job, which decides for itself; rigsem keeps waiting, records
  the run and exits with the job's exit code.
- Job objects allow breakaway (not silent breakaway), so programs that start children with
  `CREATE_BREAKAWAY_FROM_JOB` still work; those children are followed by descendant tracking.
- Shared SQLite ledger with liveness checks, so there is no daemon and no stale lock.
- Commands: `status`, `plan`, `history`, `forget`, `doctor`, `config path|show|init`, and `--json`
  output for read commands.
- Windows platform layer: job objects, Direct3D (DXGI) adapter discovery, GPU memory and engine
  counters (vendor-neutral, so AMD and Intel GPUs are expected to work), integrated-GPU handling.
- Claude Code plugin: `rigsem` skill, `PreToolUse` hook that wraps known heavy Bash and
  PowerShell commands in bypass-permissions mode (and only suggests `rigsem run` in other modes), and `SessionStart` / `SubagentStart` hooks that add a one-line load summary.
  PowerShell commands run through `-Command` with the script in base64, so errors stay readable
  text and native exit codes come back. Commands that would grow beyond 30000 characters, and
  commands that already run `rigsem`, are left unchanged. `rigsem hook ...` exits 0 even on
  argument errors, so a newer plugin never blocks a tool call.
- `install.ps1` (keeps `%VAR%` entries of the user `PATH` and announces the change), release
  builds for x86_64 and aarch64 Windows, CI. Minimum Rust version 1.88.
- `rigsem doctor` skips the per-process GPU counter check when there is no GPU.
- Stub platform module for other operating systems: `rigsem run` runs the job without a
  reservation and exits with its exit code; the hook does nothing.
