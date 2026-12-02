# Configuration

rigsem works with no config file. Every key has a default. Unknown keys are rejected, so a typo
shows up as an error (`rigsem doctor` reports it).

## Where files live

| File | Windows | macOS, Linux and elsewhere |
| --- | --- | --- |
| Config | `%APPDATA%\rigsem\config.toml` | `$XDG_CONFIG_HOME/rigsem/config.toml` (or `~/.config/...`) |
| Database | `%LOCALAPPDATA%\rigsem\rigsem.db` | `$XDG_DATA_HOME/rigsem/rigsem.db` (or `~/.local/share/...`) |

macOS and Linux have no separate path: they use the XDG-style paths of the "elsewhere" column, so by default
`~/.config/rigsem/config.toml` and `~/.local/share/rigsem/rigsem.db`.

Set `RIGSEM_HOME` to put both files in one directory (`config.toml` and `rigsem.db`). This is
useful for tests or a portable setup. It takes precedence over everything else.

```powershell
rigsem config path     # where the config file is (or would be)
rigsem config show     # the effective config
rigsem config init     # write the default config if none exists
```

Memory values are in MiB (`_mb`). CPU values are logical threads.

## `[ram]`

| Key | Default | Meaning |
| --- | --- | --- |
| `margin_percent` | `5.0` | Share of total RAM that jobs may never take. Your breathing room. |
| `total_override_mb` | unset | Pretend the machine has this much RAM. Use it to cap rigsem below the real amount, or for tests. |

## `[vram]`

| Key | Default | Meaning |
| --- | --- | --- |
| `margin_percent` | `5.0` | Share of dedicated VRAM that jobs may never take (desktop, browser, games). |
| `total_override_mb` | unset | Pretend the GPU has this much VRAM. |
| `adapter` | unset | Pick the GPU whose name contains this text (case-insensitive). Default: the discrete adapter with the most dedicated memory. The selected adapter decides both the reservation and what is measured (a job's VRAM and GPU load, game detection); on a machine with a dGPU and an iGPU the default is the dGPU, so work running on the iGPU is not measured until you pick it with `adapter` (e.g. `"radeon"`). `rigsem doctor` marks the selected adapter. |

With no GPU, or an integrated one, VRAM requests are added to the RAM request.

## `[cpu]`

| Key | Default | Meaning |
| --- | --- | --- |
| `oversubscribe` | `1.0` | Jobs may reserve up to `logical CPUs * oversubscribe` threads in total. Use `1.5` to allow more parallel work than cores. |
| `reserve_threads` | `0` | Keep this many of the highest-numbered logical threads out of every job's affinity. `0` lets jobs use every thread (they already run at Below Normal). No effect on macOS, which has no thread affinity. On Linux it sets the job's starting affinity (`sched_setaffinity`); programs in the job may widen it again. |

## `[gpu]`

| Key | Default | Meaning |
| --- | --- | --- |
| `heavy_slots` | `1` | How many heavy GPU jobs may run at once. |
| `heavy_threshold_percent` | `60.0` | A kind whose measured mean GPU utilisation reaches this counts as heavy. |
| `defer_for_games` | `false` | Hold heavy GPU jobs in the queue while a game runs. |
| `game_processes` | `[]` | Process names that count as a running game, for example `["GTA5.exe", "eldenring.exe"]`. On macOS use the process name (`.exe` is ignored), for example `["Cyberpunk2077"]`. On Linux the process name or, for Wine and Proton games, the `.exe` name (both case-insensitive). |
| `game_gpu_threshold_percent` | `40.0` | Also treat any non-rigsem process whose 3D-engine use reaches this as a game. `0` turns this detection off. Only used when `defer_for_games` is on. On macOS the process's GPU time (IOKit, per process) over a window of at least 5 s is used (the driver counts GPU time in chunks of a few seconds); the first check only takes a baseline, so a game is found by GPU time at the earliest after 5 s, and the window server never counts. On Linux the per-process GPU busy share from NVML (NVIDIA) or DRM fdinfo engine time (AMD, Intel; the first check takes a baseline and measures over about half a second (two scans of all processes), so a one-off command is that much slower); the X server and compositors never count. |

## `[power]`

Opt-in rules that hold new jobs in the queue while the machine is not in shape for heavy work. Only
macOS reads them (the Mac's own thermal and power state); Windows and Linux ignore the keys, and
`rigsem doctor` there does not report a power state. Everything is off by default, and nothing is
read from the system while every rule is off. A held job waits like any queued job: `rigsem run`
prints the reason (`power: thermal pressure heavy`, `power: on battery 18 % (below 20 %)`,
`power: Low Power Mode is on`), and `rigsem status` shows it (also in `--json`, where `power` holds the
readings). Jobs that already run are never touched. A reading that cannot be taken never holds a
job. The rules apply to every new job, with or without a GPU, and they also hold a job the idle rule
would start. There is no time limit: a job waits until the condition clears, or until you stop it.

| Key | Default | Meaning |
| --- | --- | --- |
| `defer_on_thermal` | `"off"` | Hold new jobs while the thermal pressure macOS reports is at this level or higher: `"off"`, `"moderate"`, `"heavy"` or `"trapping"`. `"heavy"` is the usual choice: the chip is already throttled and more work slows everything down. The levels are the ones of the system's `com.apple.system.thermalpressurelevel` notification (nominal, moderate, heavy, trapping; `ProcessInfo.thermalState` calls them nominal, fair, serious, critical). |
| `min_battery_percent` | `0` | Hold new jobs while the Mac runs on battery and the charge is below this percent. On AC power nothing is held. `0` turns the rule off. A Mac without a battery never holds. |
| `defer_in_low_power_mode` | `false` | Hold new jobs while Low Power Mode is on. |


The reservation for a job with no history and no estimate, and the optional run time limit.

| Key | Default | Meaning |
| --- | --- | --- |
| `ram_mb` | `1024` | RAM to reserve. |
| `cpu_threads` | `1` | CPU threads to reserve. |
| `max_run_s` | `0` | Stop a job that runs longer than this many seconds, counted from when it starts (time in the queue does not count). rigsem stops the whole process tree (Linux and macOS: SIGTERM, up to 5 s to exit, then SIGKILL; Windows: `TerminateJobObject` at once), prints `rigsem: <kind> hit the max run time ..., stopped` and exits 124. `0` = no limit, which is the only behavior without this key. `rigsem run --max-time 30m` overrides it for one job (`--max-time 0` lifts it). A stopped run is not learned by the planner. Known gaps: on Linux and macOS a process that fully detached from the job (double fork plus `setsid`) is not found and keeps running, also with `linux.systemd_scope`; if rigsem itself is killed, the limit is gone. See DESIGN.md, "Maximum run time". |

## `[history]`

| Key | Default | Meaning |
| --- | --- | --- |
| `window` | `10` | How many recent runs of a kind the planner looks at. |
| `headroom` | `1.2` | Plans reserve the 90th-percentile peak times this factor. |

## `[queue]`

| Key | Default | Meaning |
| --- | --- | --- |
| `poll_ms` | `1000` | How often a waiting job re-checks the queue. |
| `starvation_s` | `300` | After the oldest waiting job has waited this long, younger jobs may no longer pass it. |
| `notify_every_s` | `60` | While waiting, print a progress line this often. `0` prints only the first line. |
| `idle_admit_s` | `600` | When no rigsem job runs and the oldest waiting job has waited this long, start it even though the machine reports less free RAM or VRAM than it reserved (memory held by programs outside rigsem). The CPU, heavy-GPU-slot and game rules still apply. The job prints a note when it starts this way. `0` disables. |
| `dedupe` | `false` | Same as `rigsem run --dedupe` on every run: a run identical to one that is already queued or running waits for it and exits with its exit code instead of starting again. Identical means the same kind, program, arguments and directory in a git repository with a clean working tree on the same commit (see [DESIGN.md](DESIGN.md), "Dedupe"). Only the exit code is shared, never the output. With the config key alone a job that cannot be shared runs without a message; with the flag rigsem says why. |

## `[sampling]`

| Key | Default | Meaning |
| --- | --- | --- |
| `interval_ms` | `1000` | How often a running job is measured. Its memory is also read a few times in its first 750 ms (those before `interval_ms`), so a shorter job is measured too. |
| `gpu_interval_ms` | `2000` | GPU counters cost more, so they are read less often. |
| `warn_tolerance_percent` | `10.0` | Usage above the reservation by more than this share triggers a warning. |
| `spill_warn_mb` | `256` | Shared GPU memory (spill into system RAM) above this triggers a warning. |

## `[hook]`

Controls the Claude Code hook (`rigsem hook pretooluse`).

| Key | Default | Meaning |
| --- | --- | --- |
| `patterns` | built-in list | Regexes for heavy commands. Each is matched case-insensitively at the start of one simple command (text between `&&`, `\|\|`, `;`, `\|` and newlines), after optional `VAR=value` and wrapper commands with their options (`sudo`, `time`, `env`, `nice`, `timeout`, `ionice`, `taskset`, `stdbuf`, `caffeinate`, `xargs`). For `cargo`, `npm`, `pnpm`, `yarn`, `bun`, `go`, `docker`, `podman`, `make`, `git` and `gradle` it is also tried with the global options before the subcommand left out (`pnpm --filter web build` as `pnpm build`, `cargo +nightly test` as `cargo test`). Setting this replaces the built-in list. |
| `extra_patterns` | `[]` | Added to `patterns` without replacing the defaults. Use this one. |
| `ignore_patterns` | `[]` | Commands matching any of these are never wrapped. |
| `wrap_bash` | `true` | Wrap commands of the Bash tool. |
| `wrap_powershell` | `true` | Wrap commands of the PowerShell tool. |
| `session_context` | `true` | Add a one-line state summary at session and subagent start. |

The built-in list covers `cargo`, `msbuild`, `dotnet`, `cmake --build`, `ninja`/`make`, `npm`/`pnpm`/
`yarn`/`bun` build and test, `tsc`/`vite`/`webpack`, `gradle`/`mvn`, `go build|test`, `pytest`,
Python scripts named like `train`, `generate` or `render`, `ollama`, `llama-*`, `whisper`,
`ffmpeg`, Godot, Unity and Unreal batch modes, Blender background mode and `docker build`. See
`rigsem config show` for the exact list.

## `[output]`

| Key | Default | Meaning |
| --- | --- | --- |
| `summary` | `true` | Print the one-line summary on stderr when a job ends. `--quiet` also hides it. |

## `[linux]`

Ignored on Windows and macOS.

| Key | Default | Meaning |
| --- | --- | --- |
| `systemd_scope` | `false` | Start each job in its own transient systemd user scope in `background.slice`, with the weights below. With the cpu cgroup controller on, nice +10 only ranks a job against the processes in the agent's own CPU group (for example `app.slice`); the desktop in `session.slice` and apps in other groups get no benefit. The scope lowers the job against the whole user session. Only weights are set, never a quota or a memory limit. It is used only where rigsem runs under the systemd user manager (`user@<uid>.service`) with a session bus and `busctl`, PID 1 is the host's systemd (`/proc/1/cgroup` is `0::/init.scope`, so rigsem is not in a PID namespace of its own), and no cgroup between rigsem and the user manager, and not `background.slice`, has a memory, swap, CPU or I/O limit or a `cpuset.cpus`/`cpuset.mems` restriction (the job would leave or enter it). Elsewhere (servers, containers, WSL, SSH and text-console logins, a `systemd-run -p MemoryMax=...` wrapper) jobs silently run with nice only. Turning it on can make systemd enable the cpu and io controllers under `user@<uid>.service`, which changes how the rest of the desktop is scheduled too. `rigsem doctor` says which applies and, on a systemd desktop, suggests turning it on. |
| `cpu_weight` | `10` | `CPUWeight` of the scope, 1 to 10000 (systemd's default is 100, `background.slice` itself has 30). Out-of-range values are clamped when a job starts; `rigsem config show` prints the value as written. |
| `io_weight` | `10` | `IOWeight` of the scope, 1 to 10000. `0` leaves it unset. Values above 10000 are clamped like `cpu_weight`. Like the I/O priority, it only has an effect with an I/O scheduler that honours weights (BFQ). |

## `[windows]`

Ignored on macOS and Linux.

| Key | Default | Meaning |
| --- | --- | --- |
| `allow_breakaway` | `false` | Let programs in a job start children outside its job object (`CREATE_BREAKAWAY_FROM_JOB`). Off, every descendant stays in the job and is measured; a program that always asks for breakaway fails to start its child with "access denied". On, such programs work, but their children may go unmeasured, and Git Bash then starts every program it runs outside the job: `"$BASH" -c "pnpm ... > log 2>&1"` measures almost nothing (a run of a minute or more is then not learned). Prefer `rigsem run --allow-breakaway` for the one job that needs it. |
| `background_windows` | `true` | Start every job with `STARTF_USESHOWWINDOW` and `SW_SHOWMINNOACTIVE` in its `STARTUPINFO`, so GUI programs a job runs (a document export, an app under test, a headed browser) open minimised and do not take focus from the person at the PC. `false` turns it off for every job; `rigsem run --focus` turns it off for one job (an app or game shown to the user, a headed browser or game that must render on screen, anything that needs the foreground window), and `--no-focus` forces it on. Minimised windows may not render: browsers, for example, throttle hidden windows. Limits: Windows applies the hint only to the first window the started process shows (it is the default of that process's first `ShowWindow` call), and a program that starts another GUI process does not pass the hint on; programs that ignore it, show their window another way (for example `SW_SHOWNORMAL` to a window they already created, or by activating it) or are not a plain executable still come to the front. Console programs and the terminal you run rigsem in are unaffected: the job shares that console. Batch files (`.bat`, `.cmd`) are started the normal way, without the hint, as are programs the hint cannot be set for. rigsem does not move or minimise windows later. |

Runaway limits, both **off by default**. Like `defaults.max_run_s` they are limits you ask for;
without them rigsem stops no job for its memory or process count. These
keys are machine-wide settings with no command-line flag. With one on, the job object caps the whole process tree (every descendant is in it, see `allow_breakaway`),
which protects the PC from a leak or a fork bomb in a build, install or test run that grows until
the machine freezes. When a limit is hit, the system refuses the allocation or the new process,
rigsem ends the rest of the job, prints one line (it also shows with `--quiet`) and exits with code
`125`:

```
rigsem: stopped npm:install: its processes reached the job memory limit of 8.0 GB (reservation 2.0 GB x 4); raise windows.memory_limit_factor (0 turns it off)
rigsem: stopped k: more than 50 processes were active in the job; raise windows.active_process_limit (0 turns it off)
```

`rigsem history` marks such a run `stopped (memory limit)` (JSON: `"limit_hit": "memory"` or
`"processes"`), and the planner does not learn from it, because its peaks end where the limit cut
the job off. The next run of the kind keeps the same reservation, so raise the limit or declare a
larger `--ram`. With a maximum run time (`defaults.max_run_s`, `--max-time`) also set, the limit
that fires first is the one reported: exit 124 and `timed out`, or exit 125 and `stopped (...
limit)`, never both.

| Key | Default | Meaning |
| --- | --- | --- |
| `memory_limit_factor` | `0.0` | The whole job may commit at most this many times its RAM reservation. `0` turns the limit off. The limit counts committed private memory (what the processes allocated, whether it sits in RAM or in the page file), not the working set the reservation is learned from. Commit is usually well above the working set (much more for CUDA and other GPU programs), so start with `3` or more. |
| `memory_limit_min_mb` | `2048` | The factor limit is never lower than this, so a job with a small reservation (a first run with the 1 GB default) is not stopped. |
| `memory_limit_max_mb` | `0` | Absolute ceiling for every job. `0` means none. It also works alone, with `memory_limit_factor = 0`, and it wins over the floor. |
| `active_process_limit` | `0` | At most this many processes may be alive in the job at once. `0` turns the limit off. Build tools start many short-lived processes, so pick a number well above what your normal jobs use (a few hundred). |

The memory limit is `max(reservation x factor, memory_limit_min_mb)`, then at most
`memory_limit_max_mb` when that is set. For example `memory_limit_factor = 4` with a 2 GB
reservation gives 8 GB, and with a 100 MB reservation gives the 2 GB floor. If rigsem cannot create
or assign the job object, the job runs without the limits (fail open).

The limits hold only inside the job object. Processes that leave it (children started with
breakaway when `allow_breakaway` is on, packaged Microsoft Store apps) are neither limited nor
stopped, although rigsem still measures them. A process that outlives the job's main program (a
build server or daemon) stays in the job object and keeps its limits after rigsem exits; rigsem
no longer watches it, so a hit then only makes that allocation or process start fail.

## `[macos]`

Ignored on Windows and Linux.

| Key | Default | Meaning |
| --- | --- | --- |
| `keep_awake` | `true` | Hold an IOKit power assertion (`PreventUserIdleSystemSleep`) while a job runs, so macOS does not idle-sleep the system in the middle of a build or encode. It only prevents idle system sleep: the display may still sleep, and closing the lid, the Apple menu or the power button still put the Mac to sleep. The assertion exists only between the job's start and its end and is listed by `pmset -g assertions` as `rigsem: <kind>`. A job that hangs therefore keeps an open Mac awake, also on battery, until it ends: set a maximum run time (`defaults.max_run_s`, `--max-time`) or turn this off. `false` turns it off for every job; `rigsem run --no-keep-awake` turns it off for one job and `--keep-awake` on (the flag wins over this key). If the assertion cannot be created, rigsem prints one warning and runs the job anyway. A nested run that runs inline and a `--dedupe` duplicate that only waits take none of their own. |
| `qos` | `"default"` | `"default"`: jobs run at nice +10 with the utility I/O policy. `"background"`: jobs also join the system background band (`setpriority(PRIO_DARWIN_PROCESS, 0, PRIO_DARWIN_BG)`, as `taskpolicy -b`), so a long build leaves the CPU to the apps you work in. Warning: the job then only gets CPU nobody else wants, so it runs about 10 to 20 times slower, even on a mostly idle Mac (measured: a 15-thread CPU job ran at 5 to 9 % of its normal speed on a Mac that was 70 to 85 % idle, and 15 parallel compiles took 23 times longer), and its disk I/O is throttled. Admission still reserves the job's threads. `rigsem run --qos background` (or `--qos default`) sets it for one job. There is no `utility` level: macOS has no way to set a QoS clamp between `fork` and `exec`. |

## Example

A gaming PC that shares its GPU with games, where agents may use more threads than cores
(`[windows]` shows the runaway limits as an opt-in):

```toml
[ram]
margin_percent = 10.0

[vram]
margin_percent = 10.0

[cpu]
oversubscribe = 1.5
reserve_threads = 2

[gpu]
heavy_slots = 1
defer_for_games = true
game_processes = ["GTA5.exe", "eldenring.exe"]

[power]
defer_on_thermal = "heavy"
min_battery_percent = 20

[defaults]
ram_mb = 2048

[queue]
notify_every_s = 120

[hook]
extra_patterns = ['mytool\s+bake\b']
ignore_patterns = ['^cargo\s+check\b']

[windows]
memory_limit_factor = 4.0
memory_limit_max_mb = 24000
active_process_limit = 400
```
