# Instructions for AI agents working on this repository

This file is for coding agents that change rigsem itself. To use rigsem, follow
`skills/rigsem/SKILL.md`; to install it for a user, follow `INSTALL.md`.

## What this is

rigsem is a local resource semaphore for AI coding agents on Windows, macOS and Linux: `rigsem run` reserves CPU,
RAM and VRAM, queues when the PC is full, runs the job at Below Normal priority and remembers its
measured usage. Read `docs/DESIGN.md` (the spec) before changing behavior.

## Commands

Run from the repository root:

```powershell
cargo build
cargo test
cargo fmt --check
cargo clippy --all-targets -- -D warnings
```

Set `RIGSEM_HOME` to a temporary directory when you run the binary or tests, so your real config
and database stay untouched. Run heavy cargo commands through `rigsem run` when it is installed,
with the program directly after `--` (`rigsem run --kind k -- cargo test`), never wrapped in a shell.

After `cargo publish`, run `cargo clean -p rigsem` once: otherwise cargo may keep building the
packaged copy of the published source instead of `src` and silently run a stale binary.

## Layout and ownership

| Path | Role |
| --- | --- |
| `src/types.rs`, `src/config.rs`, `src/main.rs`, `src/platform/mod.rs` | Shared types, config, API contract. Change only with a reason; every module depends on them. |
| `src/platform/windows/` | Windows implementation. |
| `src/platform/macos/` | macOS implementation (libproc, sysctl, Mach). |
| `src/platform/linux/` | Linux implementation (/proc, cgroup v2 reads, NVML via dlopen, DRM fdinfo, optional systemd user scope). |
| `src/platform/unsupported.rs` | Stub for other systems. Must always compile. |
| `src/ledger/` | SQLite ledger and admission rules. |
| `src/planner.rs`, `src/runner.rs`, `src/hook.rs`, `src/cli.rs` | Kinds, plans, run lifecycle, hook, commands. |
| `.claude-plugin/`, `hooks/`, `skills/`, `install.ps1`, `.github/`, docs | Plugin, skill, install and CI. |

## Invariants

- **Never kill a job unless the user asks for a limit; never suspend, throttle or reject one.**
  No kill-on-close and no limit the user did not ask for. Waiting in the queue is the only lever.
  Overuse only warns. Limits are opt-in and off by default: no flag and no config key means
  nothing is ever stopped. Today there are two: the maximum run time on every platform
  (`--max-time`, `defaults.max_run_s`; exit 124), which stops the job's tree, and the Windows
  runaway limits (`windows.memory_limit_*`, `windows.active_process_limit`; exit 125); with none
  configured the job object carries no memory or process-count limit.
- **Fail open.** If the ledger or the platform layer fails, the job runs anyway with a warning.
  The hook prints nothing and exits 0 on any error.
- **No stale locks.** A lease belongs to a live process (PID plus start time).
- **Never hold a write transaction while sleeping.**
- **Keep output short.** One fact per line, prefix `rigsem:`, stderr for rigsem's own messages.
  Do not add chatty output. Every read command keeps its `--json` form.
- **The non-Windows build must compile.** Gate Windows-only tests with `#[cfg(windows)]`, macOS-only tests with `#[cfg(target_os = "macos")]` and Linux-only tests with `#[cfg(target_os = "linux")]`.
- **Config keys:** adding one means updating `src/config.rs`, `docs/CONFIG.md` and the default
  TOML test. Unknown keys stay an error.

## Rules for changes

- Keep `docs/DESIGN.md`, `docs/CONFIG.md`, `README.md`, `skills/rigsem/SKILL.md` and the hook
  behavior in agreement. Add a `CHANGELOG.md` line for user-visible changes.
- Commit, push, tag or publish only when the maintainer asks or has given standing permission.
- In shell commands delete only literal paths, never a bare variable expansion.
- Write documentation in English, in short concrete sentences, with consistent terms: job, kind,
  reservation, queue, lease.
