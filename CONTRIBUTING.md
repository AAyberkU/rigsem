# Contributing to rigsem

Thank you for helping. Bug reports, platform reports, docs fixes and code are all welcome.

**Own an AMD or Intel GPU, or a Linux or macOS machine?** You are who this project needs. The
maintainer develops on Windows with an NVIDIA GPU and cannot test other hardware. Even a
`rigsem doctor` output and one `rigsem run` summary line from your machine helps. Open a
[platform report](https://github.com/AAyberkU/rigsem/issues/new?template=platform_support.yml).

## Before you start

- For anything larger than a small fix, open an issue first so we can agree on the approach.
- Read [docs/DESIGN.md](docs/DESIGN.md). It is the spec: commands, output formats, admission rules.
- Keep the principles: rigsem never kills a job unless the user asks for a limit (opt-in, off by
  default), never throttles or rejects one, fails open, and keeps its output short.

## Build and test

You need Rust 1.85 or later (`rust-version` in `Cargo.toml`).

```powershell
git clone https://github.com/AAyberkU/rigsem
cd rigsem
cargo build
cargo test
cargo fmt --check
cargo clippy --all-targets -- -D warnings
```

CI runs the same checks on Windows, macOS and Linux. Tests that need Windows are gated with
`#[cfg(windows)]`. Use `RIGSEM_HOME` pointing at a temporary directory so tests never touch your
real config or database.

## Code layout

| Path | Role |
| --- | --- |
| `src/types.rs`, `src/config.rs`, `src/main.rs` | Shared types, config keys and defaults, entry point |
| `src/platform/mod.rs` | The contract every operating system module implements |
| `src/platform/windows/` | Windows: snapshot, job objects, sampling, process identity, doctor |
| `src/platform/macos/`, `src/platform/linux/` | macOS and Linux |
| `src/platform/unsupported.rs` | Stub that compiles on other systems |
| `src/ledger/` | SQLite ledger and admission rules |
| `src/planner.rs` | Kinds and plans (history, declared, defaults) |
| `src/runner.rs` | The `rigsem run` lifecycle |
| `src/hook.rs` | Claude Code hook entry points |
| `src/cli.rs` | Commands and flags |
| `.claude-plugin/`, `hooks/`, `skills/` | Claude Code plugin, marketplace, hook config and skill |

## Adding a platform

The rest of rigsem talks to the machine only through `src/platform/`. Windows, macOS and Linux
exist. To add another system (for example FreeBSD):

1. Create a sibling module, for example `src/platform/freebsd/`.
2. Implement every item in the commented list in `src/platform/mod.rs` (`Job::limit_hit` comes
   with a default for non-Windows platforms): `Probe`
   (`new`, `snapshot`, `detect_game`), `Job` (`spawn`, `root`, `wait_timeout`, `kill_tree`, `sample`),
   `current_process`, `is_alive`, `ancestors`, `plain_command`, `resolve_program`, `ignore_ctrl_c`,
   `list_gpus` and `doctor`.
3. Switch the `cfg` lines in `src/platform/mod.rs` so your module is used on your OS and
   `unsupported.rs` stays the fallback for the rest.
4. Keep it soft: lower priority only. Never freeze a job, and never kill or cap one unless the
   user asks for a limit: `Job::kill_tree` for a maximum run time, and the opt-in Windows runaway
   limits (`Job::limit_hit` answers `None` on platforms without them).

Linux is done in `src/platform/linux/`: `/proc` for memory, CPU time and the process tree,
`setpriority`, `ioprio_set` and `sched_setaffinity` for priority, NVML (via `dlopen`) and DRM fdinfo for
the GPU. It is the closest worked example for another Unix.

macOS is done in `src/platform/macos/` and is a worked example: `host_statistics64` and `proc_pidinfo`
for memory, `setpriority` and `setiopolicy_np` for priority. Unified memory means VRAM is RAM, which
the integrated-GPU path already handles.

## Testing on AMD and Intel GPUs

The Windows layer reads GPU memory through DXGI and the PDH counters
`GPU Adapter Memory`, `GPU Process Memory` and `GPU Engine`. These are vendor-neutral, but only
NVIDIA is tested. What we need from you:

- the output of `rigsem doctor`,
- the summary line of a GPU job (`rigsem run -- <your model or game benchmark>`),
- whether `VRAM` in that line is plausible, and whether `rigsem status` shows used VRAM.

## Pull requests

- One topic per pull request. Describe the problem and how you checked the fix.
- `cargo fmt`, `cargo clippy --all-targets -- -D warnings` and `cargo test` must pass.
- Add or update tests for logic changes (planner, admission, hook, config).
- Update [docs/DESIGN.md](docs/DESIGN.md) when behavior changes, [docs/CONFIG.md](docs/CONFIG.md)
  when a config key changes, and add a line to [CHANGELOG.md](CHANGELOG.md).
- Keep user-facing output short and factual: agents read it and pay for every token.
- Be kind and constructive in issues and reviews.

By contributing you agree that your work is released under the [MIT license](LICENSE).
