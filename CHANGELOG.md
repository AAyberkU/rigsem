# Changelog

All notable changes to this project are documented here. The format follows
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and the project uses
[Semantic Versioning](https://semver.org/). Until 1.0, command output, flags and the config format
may change between minor versions; every such change is listed here.

## [Unreleased]

### Fixed

- The skill now gives the right limit for a foreground Bash call in Claude Code: 2 minutes by default,
  10 at most.

## [0.4.0] - 2026-12-02

Opt-in limits and nested runs by @Bilaxten (#11-#15, #20-#23), Linux GPU measurement, hook and
install fixes by @KkelebekK (#16-#19, #24-#37). rigsem now kills a job only when you ask for a
limit (`--max-time`, Windows runaway limits); on Windows job windows open minimised and on macOS
the Mac stays awake while a job runs, both on by default with opt-outs.

### Added

- Linux: GPU use of jobs on Intel's `xe` driver (integrated GPUs). xe reports per-client engine
  use in GPU cycles (`drm-cycles-<e>` over the GPU timestamp `drm-total-cycles-<e>`, divided by
  `drm-engine-capacity-<e>`) and memory per region; before, an xe job's GPU % was unmeasured and
  its GPU memory 0. On an integrated xe GPU `gtt` counts as GPU memory; the evicted `system`
  region and the firmware's `stolen` memory do not. When no other client on the GPU is readable
  as the job starts, a job's first GPU sample is unmeasured. Discrete Intel GPUs are still not
  listed; the `vram0`/`vram1` parsing is ready for when they are. amdgpu and i915 read as before.
  Written from the kernel's drm-usage-stats documentation; not tested on Intel hardware.
- Optional maximum run time, by @Bilaxten in #15: `rigsem run --max-time <duration>` (for
  example `30m`, `2h`, `1h30m`; a bare number means seconds) and `[defaults] max_run_s`
  (seconds, `0` = no limit, the default) stop a job that runs too long, so a hung job (a test
  waiting on a dead server, a browser that never exits) no longer holds its reservation and
  blocks the queue. It is opt-in: rigsem never kills a job unless you ask for a limit, and
  without either setting no job is ever stopped. The clock starts when the job is admitted, not
  when it was queued. At the limit the whole process tree is stopped: on Linux and macOS it gets
  SIGTERM and up to 5 seconds to exit, then SIGKILL for whatever is left; on Windows
  `TerminateJobObject` ends it at once. rigsem prints `rigsem: <kind> hit the max run time 30m,
  stopped` and exits 124 like coreutils `timeout`. `--max-time 0` lifts a configured limit for
  one job.
- The ledger marks such a run `timed_out` and the planner does not learn from it (as for an
  unmeasured run); `rigsem history` shows `timed out` (`"timed_out": true` in JSON).
- Linux testing by @KkelebekK found that a fully detached daemon (double fork plus `setsid`)
  survives the stop, also inside a systemd scope, that the limit is gone when rigsem itself is
  killed, and that the job got no chance to clean up. The SIGTERM grace period addresses the
  last; the first two are documented as known limits (DESIGN.md, "Maximum run time").
- Nested `rigsem run` by @Bilaxten in #11: a run inside a running job (a test script or build
  script that calls `rigsem run`, or a hook-wrapped command that wraps its own heavy steps) now
  runs inline under the parent's reservation instead of asking for a second one. On a full machine
  the inner job used to queue behind capacity held by its own parent, which waits for it: a
  deadlock. The parent job is found in the ledger: the nearest ancestor process that owns a
  running ticket. A run reparented away from its job (double fork, `setsid -f`) is recognised by
  `RIGSEM_JOB` (owner process, ticket, kind), which the job's processes inherit; it is trusted
  only while its owner is alive with the same start time and still holds that running ticket, so
  a forged or stale variable is ignored. The inner run prints `rigsem: inside job <kind>, running
  inline under its reservation`, passes the exit code through, lets Ctrl+C reach the program as a
  normal run does, and records no history row. The PreToolUse hook no longer wraps a command when
  it already runs inside a rigsem job.
- Windows: opt-in runaway limits by @Bilaxten in #12, off by default, for a job that leaks memory
  or forks without end (a package manager that commits tens of GB and freezes the PC, a fork
  bomb). `[windows]` `memory_limit_factor` (the job may commit this many times its RAM reservation, `0` = off),
  `memory_limit_min_mb` (floor, default 2048), `memory_limit_max_mb` (absolute ceiling, also on its
  own) and `active_process_limit` (`0` = off) set job-object limits on the whole tree. When one is
  hit rigsem ends the job, prints one line (`rigsem: stopped <kind>: its processes reached the job
  memory limit of 8.0 GB (reservation 2.0 GB x 4); raise windows.memory_limit_factor (0 turns it
  off)`, also with `--quiet`) and exits with code 125. `rigsem history` marks the run `stopped
  (memory limit)` or `stopped (processes limit)` (`"limit_hit"` in JSON) and the planner does not
  learn from it. Like the maximum run time they are opt-in: these config keys (no command-line
  flag) are the request. The limits cover the job object only: processes that left it are not
  limited. Linux and macOS have no such limits yet. With both a maximum run time and a runaway
  limit set, the one that fires first is reported: exit 124 and `timed_out`, or exit 125 and
  `limit_hit`, never both.
- Opt-in dedupe of identical concurrent runs, by @Bilaxten in #13: `rigsem run --dedupe` (and
  `[queue] dedupe = true` for every run), off by default. When an identical job is already queued
  or running, rigsem does not start it again: it prints `rigsem: same job already running (pid N,
  started 2m10s ago), waiting for its result`, waits without a ticket or a reservation, and exits
  with the original's exit code. "Identical" means the same kind, program, arguments and
  directory, in a git repository with a clean working tree on the same commit; environment
  variables, `--ram`, `--cpu` and `--session` are not compared. With uncommitted changes,
  untracked files (a job's own outputs outside `.gitignore` count) or no git the job runs
  normally, and with the flag rigsem names the actual cause and the first path. Only the exit
  code is shared, never the output: a duplicate that needs it reruns without `--dedupe` or reads
  the first caller's log. A ledger locked past the busy timeout is retried for up to 60 s
  instead of making the duplicates run the job in parallel. A nested run stays inline and never
  dedupes. The ledger schema moves to version 2 (a `dedupe_key` column and a `dedupe_results`
  table); an older rigsem refuses it and runs its jobs without a reservation. Linux testing and
  review notes by @KkelebekK (lock retry, the reason text, untracked outputs) are addressed.
- Windows: job windows open minimised without taking focus, by @Bilaxten in #14. Agents run
  programs that open windows (a document export, an app under test, Unity, a headed browser), and
  each such window used to jump to the front while the person at the PC was typing. rigsem now
  starts a job's root process with `STARTF_USESHOWWINDOW` and `SW_SHOWMINNOACTIVE` in its
  `STARTUPINFO`, so the first window it shows opens minimised and inactive. The pull request made
  it opt-in; the maintainer made it the default on Windows. `rigsem run --focus` opens one job's
  windows normally (for an app or game shown to the user, or a window that must render or be in
  the foreground), and `[windows] background_windows = false` turns it off for every job;
  `--no-focus` is accepted and forces it on. Console programs and the terminal rigsem runs in
  are unaffected: the job shares that console, its standard handles, working directory and
  environment, and gets the same command line as before. Batch files (`.bat`, `.cmd`) start the
  normal way, without the hint, as does any program the hint cannot be set for. Windows applies
  the hint only to the first window of the started process, so later windows, GUI programs it
  starts, and programs that ignore the hint or activate themselves can still come to the front.
  Minimised windows may not render (browsers throttle hidden windows). No effect on macOS and
  Linux.
- macOS: keep the Mac awake while a job runs, by @Bilaxten in #20: rigsem holds a
  `PreventUserIdleSystemSleep` power assertion while a job runs, so the Mac does not idle-sleep in
  the middle of it. It is on by default (`[macos] keep_awake = true`; the PR proposed it opt-in,
  the maintainer changed the default to on, since a user who leaves a long job running wants it
  finished). `keep_awake = false` turns it off for every job, `rigsem run --no-keep-awake` for one
  job, and `--keep-awake` forces it on (the last of the two flags wins). Only idle system sleep is
  prevented: the display may still sleep, and closing the lid still sleeps. A job that hangs keeps
  an open Mac awake, also on battery, until it ends; `--max-time` or `keep_awake = false` are the
  remedies. The assertion is listed by `pmset -g assertions` as `rigsem: <kind>`, released when
  the job ends (also after a `--max-time` stop or a failed start) and dropped by the kernel if
  rigsem dies. A nested run that runs inline and a `--dedupe` duplicate that only waits hold no
  assertion of their own. `rigsem doctor` reports whether power assertions can be created.
- macOS: opt-in power rules, by @Bilaxten in #21: `[power]` rules hold new jobs in the queue while
  the Mac is not in shape for heavy work: `defer_on_thermal` (`"moderate"`, `"heavy"` or
  `"trapping"` thermal pressure), `min_battery_percent` (on battery below this charge) and
  `defer_in_low_power_mode`. The queue line and `rigsem status` (also `--json`) say why, e.g.
  `power: thermal pressure heavy`. Running jobs are never touched, an unreadable value never holds a
  job, and nothing is read or held unless a rule is on. Read without Objective-C: libSystem notify
  keys and IOKit power sources. `rigsem doctor` reports the thermal level, power source, battery
  charge and Low Power Mode. Windows and Linux ignore the keys.
- macOS: GPU working-set limit, by @Bilaxten in #22: the limit (the most unified memory the GPU can
  use) is shown in `rigsem status` (`vram.working_set_limit_mb` in `--json`) and `rigsem doctor`.
  When a job's VRAM request is above it, `rigsem run` and `rigsem plan` print one warning; the job
  still runs and RAM charging is unchanged. The value is `iogpu.wired_limit_mb` when set, else
  Metal's `recommendedMaxWorkingSetSize`, read through the Objective-C runtime (system `Metal` and
  `objc` libraries, no new crate).
- macOS: opt-in background band, by @Bilaxten in #23: `[macos] qos = "background"` (default
  `"default"`) and `rigsem run --qos background|default` put a job and everything it starts in the
  system background band (`setpriority(PRIO_DARWIN_PROCESS, 0, PRIO_DARWIN_BG)`), the closest macOS
  has to `cpu.reserve_threads`. The job then only gets CPU that nothing else wants and its I/O is
  throttled hard, so it runs much slower: about 10 to 20 times slower in measurements (5 to 9 % of
  its normal speed on a mostly idle Mac); use it only for work nobody waits for. `rigsem doctor`
  shows the setting.

### Fixed

- macOS and Linux: an empty or relative `XDG_CONFIG_HOME`/`XDG_DATA_HOME` was used as given, so
  with `XDG_DATA_HOME=` the database was `./rigsem/rigsem.db` in whatever directory rigsem ran
  in, a separate queue per project. Such values are now ignored, as the XDG spec says.
- macOS and Linux: without `HOME`, `rigsem run` did not start the job ("HOME is not set") even
  with both XDG variables set. `HOME` is now only needed when an XDG variable is not usable, and
  when it is missing, empty or relative the home directory comes from the user database.
- `install.sh` replaced a working rigsem with a binary that cannot run and still exited 0
  ("rigsem: installed  at ..."). This happens on Raspberry Pi OS 32-bit on a Pi 4 or 5, whose
  64-bit kernel reports `aarch64`. The script now runs the downloaded binary before it replaces
  anything; when it does not run, nothing is installed, the script exits 1 and says so (and
  names a 32-bit userland when that is the reason).
- A very large `history.headroom` (for example `1e30`) made the RAM plan wrap around to 64 MiB
  (and panicked in debug builds) instead of staying very large. Plans now saturate at 1 EiB,
  which the existing "larger than the machine, runs alone" rule handles.
- Linux: `rigsem run -- ./some-directory` exited 1 with "Permission denied" instead of 127
  "program not found", which DESIGN describes and macOS does. A path that is a directory is now
  not a program.
- A program that cannot start printed its reason twice:
  `rigsem: error: cannot start ./x: cannot start ./x: Permission denied`. Now once.
- A job shorter than `sampling.interval_ms` (1 s by default) was only sampled after it exited,
  when none of its processes were left, so it was learned as 0 MB of RAM and the next run of its
  kind reserved 64 MiB, however much it really used. Its memory is now also read at 50, 150, 350
  and 750 ms. Example: a 0.4 s job holding a 200 MB buffer was learned as 0 MB, now 200 MB.
- `bash build.sh -c release` was read as `bash -c release`: a `-c` anywhere in the arguments
  made the next word the script, so the kind was `release` (`bash ./train.sh -c cfg/big.yaml`
  gave `big.yaml`). Like the shell, rigsem now reads options only up to the first other word,
  so these are `bash:build.sh` and `bash:train.sh`. Options after `-c` are skipped as well:
  `bash -c -e 'cargo build'` is `cargo:build` and seen by the hook (was kind `-e`).
- The hook missed heavy commands behind a wrapper other than `sudo`, `env`, `time` and `nice`:
  `timeout 600 cargo build`, `ionice -c3 make`, `taskset -c 0-3 make`, `stdbuf -oL cargo test`,
  `caffeinate -i make` and `ls *.mp4 | xargs -P4 -I{} ffmpeg -i {} {}.webm` were not seen as heavy and their kind was the wrapper's name
  (`timeout`). These wrappers are now passed over with their options, as `sudo` was.
- Wrapper options that take a value were read as the program: `sudo -u bob cargo build` gave
  kind `bob` and was not seen as heavy, `env -u VAR make` gave `var`, `time -o t.txt make` gave
  `t.txt`. The value is now skipped with its option.
- PowerShell assignments were taken as the program. `$env:RUST_LOG="debug"; python tools/gen.py`
  had kind `$env:rust_log=debug` and `$x = 5; ./tool.exe --n $x` had kind `$x`, so every such
  line shared one history. An assignment at the start of a command (`$x = 5`, `$env:X="1"`,
  `$env:PATH += ...`) is now passed over like `X=1` in POSIX shells; these give `python:gen.py`
  and `tool`. With a command on the right (`$out = cargo build 2>&1`, `$log = make`) the command
  counts, so the hook sees it as heavy; a quoted string, number or variable is a value.
- Here-document bodies were read as commands. An agent writing a file with
  `cat > NOTES.md <<'EOF'` whose text had a line `cargo build --release` got the heavy advice,
  and with `bypassPermissions` the file write ran through `rigsem run --kind cargo:build`, could
  wait in the queue, and taught `cargo:build` a run of almost nothing. The lines after a `<<`,
  `<<'EOF'` or `<<-EOF` operator, up to the delimiter, are now skipped when no shell appears on
  that line (`cat > file`, `tee`, `python3 -`). With any shell on it (`bash <<'EOF'`,
  `cat <<EOF | sh`, `timeout 600 bash`, `ssh host sh -s`, `sudo -i`) the body is still read as
  commands, as before. A here-string `<<<` and a shift inside `((...))` (`$((1<<n))`) are not
  here-documents.
- Kinds of shell lines: a test or a loop header was taken as the job.
  `if [ -d out ]; then ./render.sh; fi` was learned as kind `[` and
  `for f in *.png; do magick "$f" "$f.webp"; done` as `for`, so unrelated scripts shared one
  history. Tests (`[`, `[[`, `test`, `read`, and the rest of a `[[ a && b ]]` after the split),
  the shell words that open a split command (`for`, `select`, `case`, `done`, `fi`, `esac`), the
  parts of a C-style `for ((...))` header, and script flow (`exit`, `return`, `continue`,
  `break`, `sleep`, `wait`, `local`, ...) are now passed over like `cd` and `echo`; these give
  `render.sh` and `magick`, and `[ -f a ] || exit 1; ./gen.sh` gives `gen.sh`. Runs already learned under `[` or `for` stay there
  (`rigsem forget <kind>` removes them).
- The hook missed heavy commands run by `find -exec`:
  `find . -name '*.mp4' -exec ffmpeg -i {} {}.webm \;` was not seen as heavy and its kind was
  `find`. The command after `-exec`, `-execdir`, `-ok` or `-okdir` (up to `;` or `+`) now counts
  as a simple command of the line, so this gives kind `ffmpeg`, also for
  `rigsem run -- find ... -exec ffmpeg ... ;` without a shell.
- The hook missed heavy commands with options before the subcommand: `pnpm --filter web build`,
  `npm --prefix web run build`, `yarn workspace web build`, `cargo +nightly build`,
  `cargo --manifest-path a/Cargo.toml test`, `go -C svc build` and
  `docker compose -f dev.yml build` did not match the built-in patterns. For `cargo`, `npm`,
  `pnpm`, `yarn`, `bun`, `go`, `docker`, `podman`, `make`, `git` and
  `gradle` the patterns are now also tried without those
  options (configured `hook.patterns` too), and the kind leaves them out the same way:
  `npm --prefix web run build` is `npm:run:build` (was `npm:web:run`), as after `cd web`;
  `make -C build` is `make` (was `make:build`), `git -C repo status` is `git:status`.
- Linux: a GPU job started while the laptop's NVIDIA dGPU was runtime-suspended woke the GPU, but
  rigsem never measured its VRAM or GPU use. The queue snapshot leaves a sleeping NVIDIA GPU out
  (its memory size is unknown), so the runner did not sample the GPU at all; and while the GPU
  slept, a sample read as a measured 0 %. Now the job's GPU use counts as not measured until
  rigsem measures it with the GPU awake, and is measured from then on: the GPU mean is weighted
  only by the time after the GPU woke, not by the time it slept. A job during which the GPU never
  wakes is recorded as `gpu_measured: false`. rigsem still never wakes a sleeping GPU itself.
- Linux: a GPU that is `suspending`, `resuming` or in `error` (`power/runtime_status`) now counts
  as asleep like a `suspended` one, so NVML is not called on it mid-transition.
- Linux: `systemd_scope` works on a unified-cgroup host whose `/proc/1/cgroup` also lists a v1
  hierarchy with only network or perf controllers (for example `1:net_cls:/`, mounted by a VPN or
  container tool). Before, any extra line read as "PID 1 is not the host's systemd" and jobs got
  nice only. A real hybrid host (`name=systemd`, or cpu, memory, io, cpuset or pids on v1) still
  falls back to nice.
- Linux, Windows: `rigsem doctor` ignored `[vram] adapter` when marking the default GPU and
  describing how its load is measured; it now follows the config like a real run, and warns
  when the setting matches no GPU.
- Linux (AMD, Intel): the first game check of a process (a fresh `rigsem run`, `status`, `plan`)
  only took a baseline and saw no game, so a job could start next to a busy game. It now
  measures over about half a second.
- Linux: CPU time was counted twice when a process and its parent ended between two samples (a
  build chain such as make → sh → gcc → cc1): the child's last seen time was added on top of the
  ancestor's children time, which already held it. A 6-file `make -j1` measured 1.6 average and
  4.3 peak cores instead of 1.0, warned of CPU overuse and taught the planner too much CPU.
- Linux: NVIDIA drivers without the `_v3` process lists (before R510, such as the 470 legacy
  branch) measured every job's VRAM as 0, and the planner learned 0 VRAM. rigsem now falls back to
  the `_v2` lists, which fill the same struct. When a job's GPU memory still cannot be read, the
  run is recorded with `vram_measured: false` and planning keeps at least the VRAM it was planned
  with.
- Linux: total RAM included the huge page pool reserved for hugetlbfs (`vm.nr_hugepages`), which
  jobs cannot use. It is now taken out (`Hugetlb` in `/proc/meminfo`), before the cgroup limit.

## [0.3.1] - 2026-11-30

Windows measurement fix: Git Bash jobs stay in the job object (#10).

### Fixed

- Windows: jobs run through Git Bash measured almost nothing. The job object allowed breakaway,
  so Git Bash (MSYS) started every program it ran outside the job. With
  `"$BASH" -c "pnpm ... > log 2>&1"` (also `&`, `|`, `;`, `cd x && ...`, and the hook's own Bash
  rewrite) bash forks and the forked child's `sh` shim and everything below it ran unseen:
  about 10 MB and 0.00 cores for runs of minutes, learned as plans of 0.1 GB and 1 CPU that
  replaced the agent's estimate. Job objects no longer allow breakaway, so the whole tree stays
  in the job and is measured.
- A run of a minute or more that measured almost nothing (under 32 MiB RAM, under 0.05 cores on
  average, no VRAM or GPU use) no longer shapes its kind's plan; the plan falls back to the
  declared values or the defaults. This also covers such runs already in the history. rigsem
  prints `rigsem: warning: <kind> measured almost nothing in <time>; not learned (its work may
  run outside the job)` at the end of such a run (also with `--quiet`), and `rigsem history`
  marks it `unmeasured` (`"unmeasured": true` in JSON).

### Added

- Windows: `[windows] allow_breakaway` (default `false`) and `rigsem run --allow-breakaway` (one
  job) bring back breakaway for a program that always starts children with
  `CREATE_BREAKAWAY_FROM_JOB` and now fails with "access denied". Those children are followed by
  the descendant tracking, and Git Bash again runs everything outside the job.

## [0.3.0] - 2026-11-29

Linux support by @KkelebekK (#6, #8, #9), with testing and Windows test fixes by @Bilaxten (#7).

### Added

- Linux support by @KkelebekK in #6 (x64, tested on CachyOS with NVIDIA and an AMD APU): RAM from `MemAvailable`, capped
  by rigsem's cgroup v2 memory limit (also inside a container with its own cgroup namespace);
  process-tree sampling from `/proc` by PID plus start time, with PSS memory; nice +10, best-effort
  I/O level 7 (only effective with the BFQ I/O scheduler; `rigsem doctor` names the scheduler) and
  `cpu.reserve_threads` through the child's affinity; Ctrl+C passthrough; NVIDIA VRAM and GPU % per
  process through NVML (loaded at run time, no build dependency; one session is kept open when the
  GPU has runtime power management off); AMD (named from sysfs or libdrm's `amdgpu.ids`) and Intel
  through DRM sysfs and fdinfo; rigsem does not call NVML while the NVIDIA GPU is runtime-suspended,
  so it does not wake a sleeping laptop dGPU (its VRAM is unknown meanwhile; verified on an RTX 4070 Laptop GPU); game detection by name (Wine and Proton `.exe` names too) or per-process GPU use;
  the Claude Code hook. `low_memory_priority` has no Linux equivalent and is ignored. CI runs fmt,
  clippy and tests on `ubuntu-latest`.
- Linux release archives (`x86_64-unknown-linux-gnu`, `aarch64-unknown-linux-gnu`), built against
  glibc 2.35 on Ubuntu 22.04 runners (a static musl binary could not load NVML); the release job
  fails if the binary needs a newer glibc. `install.sh` installs them on Linux and stops with a
  `cargo install rigsem` hint on musl or glibc older than 2.35; it prints the `PATH` hint for
  `~/.bashrc` on Linux and for fish.

- Linux: `[linux] systemd_scope` (off by default) starts each job in its own transient systemd user
  scope in `background.slice` with `CPUWeight=10` and `IOWeight=10` (`linux.cpu_weight`,
  `linux.io_weight`), so the job yields to the whole desktop and not only to the agent's own CPU
  group. Only weights, no quota or memory limit; the job stays rigsem's child, so exit code,
  Ctrl+C, measurement and the queue are unchanged, and it outlives rigsem like before. The job
  waits at most 5 s for the user manager, then starts anyway. Without a reachable systemd user
  manager (servers, containers, WSL, SSH), in a PID namespace of its own, or when rigsem runs
  under a memory, CPU, I/O or cpuset limit the job would leave, jobs silently keep plain nice.
  `rigsem doctor` reports it and suggests it on a systemd desktop. `docs/research/load_test.py`
  runs the Linux load test.

### Fixed

- macOS: a job's exit code is kept when rigsem was started with `SIGCHLD` ignored (the ignored
  signal is reset to the default before the job starts).
- Windows tests no longer assume the maintainer's GPU or that Git's `usr/bin` is on `PATH`, and the
  process-tree sampling test has a longer window.
- Two end-to-end tests no longer depend on how much RAM is free or on a fast first queue poll.

## [0.2.1] - 2026-11-29

macOS release archives and installer by @Bilaxten in #5.

### Added

- macOS release archives (`rigsem-aarch64-apple-darwin.tar.gz`, and an untested
  `rigsem-x86_64-apple-darwin.tar.gz`, each with a `.sha256` file) and `install.sh`, a `curl | sh`
  installer that checks the SHA-256 and installs `rigsem` into `~/.local/bin`.

### Fixed

- `install.ps1` upgrades while a job is running (the running `rigsem.exe` is moved aside), and
  hashes and unzips with .NET so it also works when started from another PowerShell version.

## [0.2.0] - 2026-11-29

macOS support, contributed by @Bilaxten in #4.

### Added

- macOS support (Apple Silicon tested, Intel untested): RAM and CPU measurement, process-tree
  sampling by PID plus start time, nice +10 and the utility I/O policy, Ctrl+C passthrough, and the
  Claude Code hook (zsh, bash and sh). The Apple GPU is an integrated adapter: VRAM requests count
  as RAM. Available RAM counts only what macOS can free without compressing or swapping (free +
  purgeable + file cache, minus recent swap growth, capped by `kern.memorystatus_level`);
  `ram.margin_percent` applies as on Windows. A job's GPU % is its own GPU time per process, read
  from the accelerator's IOKit user clients without root, so a video or game next to a CPU-only
  job does not make it `gpu heavy`; `gpu.game_gpu_threshold_percent` uses the same counters. There
  is no thread reservation (`cpu.reserve_threads`). CI runs fmt, clippy and tests on
  `macos-latest`.
- Run history records whether a run's GPU load was measured (`gpu_measured`). A run without a GPU
  measurement (a very short job, or a Mac without per-process GPU counters) keeps the GPU class it
  was planned with instead of teaching None. Older records count as measured.

### Fixed

- Queue order near a capacity limit: a younger job no longer starts before an older job that
  fits right now only because its own snapshot showed a little more free memory. Older jobs that
  would start are reserved first, in queue order; the younger job waits with
  `queue: 1 older job fits first`. Backfill past older jobs that do not fit is unchanged.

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
