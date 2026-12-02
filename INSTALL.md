# Install rigsem (guide for AI agents)

Follow these steps on Windows 10 or 11, on macOS (Apple Silicon; see "macOS" below) or on Linux (see "Linux" below). They need no admin rights. Tell the user in one or two
sentences what rigsem is first: a local queue that lets heavy jobs (builds, local AI models,
encodes) from several agents share the PC's CPU, RAM and VRAM without freezing it. It never kills
a job unless the user asks for a limit, and never throttles anything.

## 1. Check for an existing install

```powershell
rigsem --version
```

If it prints a version, skip to step 3.

## 2. Install the exe

Preferred (release build, SHA-256 verified):

```powershell
irm https://raw.githubusercontent.com/AAyberkU/rigsem/main/install.ps1 | iex
```

This puts `rigsem.exe` in `%LOCALAPPDATA%\Programs\rigsem` and adds the folder to the user
`PATH`. The current terminal does not see the new `PATH`. Either open a new terminal or run:

```powershell
$env:Path += ";$env:LOCALAPPDATA\Programs\rigsem"
```

Alternative, if Rust is installed: `cargo install rigsem`.

**macOS.** Preferred (release build, SHA-256 verified):

```sh
curl -fsSL https://raw.githubusercontent.com/AAyberkU/rigsem/main/install.sh | sh
```

This puts `rigsem` in `~/.local/bin`. If that folder is not on `PATH`, the script prints the line
to add (`export PATH="$HOME/.local/bin:$PATH"` in `~/.zshrc`); it does not edit shell files. For
the current terminal run that `export` line. The binary is for Apple Silicon; the Intel build is
untested. Alternative: install Rust with the official installer
(`curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh -s -- -y`; `-y` accepts the
defaults without prompting. Then open a new terminal or run `. "$HOME/.cargo/env"`) and run `cargo install rigsem`. Make sure `~/.cargo/bin` is on `PATH`. Use `cargo`, `rigsem doctor`
and `rigsem run -- echo hello` from the steps below; the PowerShell lines are Windows only.

**Linux.** Preferred (release build, SHA-256 verified), the same script as on macOS:

```sh
curl -fsSL https://raw.githubusercontent.com/AAyberkU/rigsem/main/install.sh | sh
```

It installs to `~/.local/bin` and prints the `PATH` line for `~/.bashrc` or `~/.zshrc` (for fish:
`fish_add_path ~/.local/bin`) when that folder is not on `PATH`. The binary needs glibc 2.35 or newer
(x86_64 or aarch64). On musl (Alpine) or older glibc the script stops and says so; then install Rust
(your distribution's `rustup` package, or <https://rustup.rs>, then `rustup default stable`) and run
`cargo install rigsem`; the bundled SQLite needs a C compiler (`gcc` or `clang`). Make sure `~/.cargo/bin` is on `PATH`. For NVIDIA VRAM the
proprietary driver's `libnvidia-ml.so.1` must be installed (it comes with the driver). The steps
below apply as on macOS.

## 3. Verify

```powershell
rigsem doctor
```

Expected: all checks `ok` (OS, CPUs, RAM, GPU adapters, GPU counters, job objects, config,
database). Report failures to the user. A missing GPU or unreadable GPU counters is not fatal:
rigsem then treats VRAM as RAM. If the user has an AMD or Intel GPU, ask them to share the
`rigsem doctor` output in a [platform report](https://github.com/AAyberkU/rigsem/issues/new?template=platform_support.yml).

Then a smoke test:

```powershell
rigsem run -- cmd /c echo hello
rigsem status
```

The first prints `hello` and a `rigsem: done ...` line. The second prints an idle capacity line.

## 4. Claude Code plugin (Claude Code only)

Ask the user to run these in Claude Code, or run them yourself in a shell:

```
claude plugin marketplace add AAyberkU/rigsem
claude plugin install rigsem@rigsem
```

Inside a session the equivalents are `/plugin marketplace add AAyberkU/rigsem` and
`/plugin install rigsem@rigsem`. Start a new session afterwards. The plugin adds the `rigsem`
skill and a hook that wraps known heavy commands automatically (in bypass-permissions mode; in
other modes it only reminds the agent, so it never approves a command on your behalf).

For other agents (Codex, Cursor, Kilo, OpenCode), append the block from
[docs/AGENTS-SNIPPET.md](docs/AGENTS-SNIPPET.md) to the project's or user's agent instructions
file (`AGENTS.md`, `CLAUDE.md`, `.cursorrules`).

## 5. Optional config

rigsem works without a config. Create the default file only if the user wants to change
something:

```powershell
rigsem config init
rigsem config path
```

Useful choices to offer: hold heavy GPU jobs while a game runs (`gpu.defer_for_games = true` and
`gpu.game_processes`), leave more RAM for the user (`ram.margin_percent`), wrap extra commands
(`hook.extra_patterns`). All keys: [docs/CONFIG.md](docs/CONFIG.md).

## Uninstall

On macOS delete `~/.local/bin/rigsem` (or run `cargo uninstall rigsem` if you installed with cargo) and delete `~/.config/rigsem` and `~/.local/share/rigsem`.
On Linux run `cargo uninstall rigsem` and delete `~/.config/rigsem` and `~/.local/share/rigsem`.
On Windows delete `%LOCALAPPDATA%\Programs\rigsem`, remove that folder from the user `PATH`, delete
`%APPDATA%\rigsem` and `%LOCALAPPDATA%\rigsem`, and run
`claude plugin uninstall rigsem@rigsem` if the plugin was installed. Ask the user before deleting.
