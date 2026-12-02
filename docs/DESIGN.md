# rigsem design

rigsem is a local resource semaphore for AI coding agents. Heavy jobs (builds, level generation,
local AI models, video encodes) run through `rigsem run`. Each job reserves CPU threads, RAM and
VRAM; when the machine is full the job waits in a queue until enough is free. rigsem never rejects,
suspends or throttles a job: overuse only produces a warning, and the measured peak is remembered
so the next job of the same kind reserves the real number. rigsem never kills a job unless you ask
for a limit; limits are opt-in and off by default. Today there are two: a
maximum run time on every platform (`--max-time`, `defaults.max_run_s`; see "Maximum run time")
and the Windows runaway limits, which end a job that leaks memory or forks without end (see
"Runaway limits").

The primary users are AI agents (Claude Code, Codex, Cursor, ...). Humans install it and can look
at `rigsem status`. Output is short and factual so it costs agents few tokens; every command also
has `--json`.

## Principles

1. **Soft.** rigsem never kills a job unless you ask for a limit, and never suspends, caps or
   refuses one on its own. Waiting in the queue is the only lever. A limit is always opt-in and
   off by default (today: the maximum run time and the Windows runaway limits); without one,
   nothing is ever stopped.
2. **Never reject.** A request larger than the machine runs alone instead of waiting forever.
3. **No stale locks.** A lease belongs to a live process; dead owners are cleaned up by whoever
   looks next.
4. **Learn.** Plans come from measured history first, the caller's estimate second, safe defaults
   last.
5. **Cheap.** No resident daemon. A single static exe; idle cost is zero; a running job costs one
   small wrapper process that samples once a second.
6. **Fail open.** The Claude Code hook never blocks a tool call because rigsem failed.

## Architecture

```
agent / human ──> rigsem run [--ram 4G ...] -- <cmd>      (wrapper process, one per job)
                     │ plan (history ▸ declared ▸ defaults)
                     │ enqueue ticket ─┐
                     │ poll every 1 s  ├──> rigsem.db  (SQLite, WAL; shared by all rigsem processes)
                     │ admitted? ──────┘
                     │ spawn <cmd> in a Job Object (Windows) or with nice +10 (macOS, Linux), low I/O priority
                     │ sample tree every 1 s (GPU every 2 s), update ticket usage, warn on overuse
                     └ child exits → release ticket, store RunRecord, print one summary line,
                       exit with the child's exit code
```

Modules:

| Path | Role |
| --- | --- |
| `src/types.rs`, `src/config.rs`, `src/main.rs`, `src/platform/mod.rs` | shared types, config, API contract |
| `src/platform/windows/` | Windows: snapshot, job objects, sampling, process identity |
| `src/platform/macos/` | macOS: sysctl and Mach memory, libproc sampling, nice and I/O policy |
| `src/platform/linux/` | Linux: /proc and cgroup memory, /proc tree sampling, NVML and DRM fdinfo GPU, nice, ioprio and affinity, optional systemd scope |
| `src/platform/unsupported.rs` | stub for other OSes |
| `src/ledger/` | SQLite ledger, admission rules |
| `src/planner.rs`, `src/runner.rs`, `src/hook.rs`, `src/cli.rs` | kinds, plans, run lifecycle, hook, commands |
| `.claude-plugin/`, `hooks/`, `skills/`, docs, CI | Claude Code plugin, skill, AGENTS snippet, docs, CI |

Units: memory is MiB (`u64`) internally and shown as GB with one decimal (1 GB = 1024 MiB). CPU is
logical threads. Times are Unix milliseconds (`i64`).

## Platform layer (Windows)

Contract: the commented list in `src/platform/mod.rs`; the compiler checks it.

- **Process identity.** `ProcId { pid, start_time }` where `start_time` is the creation FILETIME
  from `GetProcessTimes`. `is_alive` opens the process with
  `PROCESS_QUERY_LIMITED_INFORMATION`, checks `GetExitCodeProcess == STILL_ACTIVE` and that the
  creation time matches (PID reuse). Access denied for a live process counts as alive only when
  the creation time cannot be read; prefer correctness: if OpenProcess fails with access denied,
  treat as alive.
- **Snapshot.**
  - RAM: `GlobalMemoryStatusEx` (`ullTotalPhys`, `ullAvailPhys`). `ram.total_override_mb`
    replaces the total (and caps available at the override).
  - CPUs: logical processor count of the current processor group set (`GetActiveProcessorCount(ALL_PROCESSOR_GROUPS)`).
  - GPU: enumerate adapters with DXGI (`CreateDXGIFactory1`, `EnumAdapters1`), skip software
    adapters (`DXGI_ADAPTER_FLAG_SOFTWARE`, "Microsoft Basic Render Driver"). Pick
    `vram.adapter` by name substring if set, else the adapter with the most
    `DedicatedVideoMemory`. `integrated` = dedicated memory < 512 MiB (an iGPU/APU reports a
    small carve-out). `adapter_id` = `format!("luid_0x{:08x}_0x{:08x}", high, low)`, which is how
    PDH names GPU counter instances (`pid_<pid>_luid_0x..._0x..._phys_0_...`).
  - GPU used: PDH counter `\GPU Adapter Memory(<adapter_id>_phys_0)\Dedicated Usage` (bytes);
    if the exact instance is missing, sum instances starting with `adapter_id`.
    `vram.total_override_mb` replaces the total.
  - Measured on the maintainer's RTX 5060 Ti (driver 621.01): NVML/nvidia-smi per-process memory
    is N/A under WDDM, but the PDH counters below work (a 3 GiB CUDA tensor showed 3436 MiB
    dedicated for that PID, 3D engine 97 %). Vendor-neutral, so AMD and Intel work the same way.
  - Keep PDH queries open inside `Probe` (and inside `Job` for its own counters); collect with
    `PdhCollectQueryData`; use the English counter names with `PdhAddEnglishCounterW` so
    localized Windows works.
- **Game detection** (`Probe::detect_game`, only called when `gpu.defer_for_games` is on):
  a process whose image name matches `gpu.game_processes` (case-insensitive, Toolhelp snapshot);
  else, if `gpu.game_gpu_threshold_percent > 0`, a process not in `exclude` whose
  `\GPU Engine(*engtype_3D)\Utilization Percentage` on the selected adapter reaches the threshold.
  Utilization counters need two collections; keep the query open between calls and return None
  on the first call.
- **Job::spawn.** Create a job object (unnamed). Limits: `JOB_OBJECT_LIMIT_PRIORITY_CLASS` with
  `BELOW_NORMAL_PRIORITY_CLASS` when `below_normal`; `JOB_OBJECT_LIMIT_AFFINITY` when
  `reserve_threads > 0` (all logical threads minus the highest `reserve_threads`, never fewer than
  one). Breakaway is not allowed by default, so every descendant stays in the job and job
  accounting covers the whole tree. Reason: Git Bash (MSYS, `msys-2.0.dll`) checks the job and,
  when it allows breakaway, starts every program it runs with `CREATE_BREAKAWAY_FROM_JOB`. With
  `"$BASH" -c "pnpm ... > log 2>&1"` (also `&`, `|`, `;` or `cd x && ...`), bash forks, the forked
  child starts the `sh` shim of pnpm, npm or npx outside the job and exits within milliseconds,
  so the descendant tracking below cannot link the work to a tracked parent. rigsem 0.3.0, which
  allowed breakaway, measured only the idle root bash for such jobs (about 10 MB and 0.00 cores
  for minutes) and learned plans of 0.1 GB and 1 CPU from it. Trade-off: a program that always
  asks for `CREATE_BREAKAWAY_FROM_JOB` now fails to start its child with access denied. The
  opt-in `windows.allow_breakaway` (config) or `rigsem run --allow-breakaway` (one job) adds
  `JOB_OBJECT_LIMIT_BREAKAWAY_OK`; such children are then followed by the descendant tracking
  below, and Git Bash runs everything outside the job again. These limits are set through
  `JobObjectExtendedLimitInformation` (the basic class rejects the breakaway flag). Never set
  kill-on-close, silent breakaway or CPU-rate limits, and memory or process-count limits only
  when the runaway limits below are configured. Start the
  child with `std::process::Command` (inherited stdio, cwd, env) and creation flags
  `CREATE_SUSPENDED | BELOW_NORMAL_PRIORITY_CLASS`, assign it to the job
  (`AssignProcessToJobObject`; nested jobs are fine on Windows 8+), apply memory priority
  (`SetProcessInformation(ProcessMemoryPriority, MEMORY_PRIORITY_LOW)`) and I/O priority
  (`NtSetInformationProcess(ProcessIoPriority = 33, IoPriorityVeryLow = 0)`; ignore failure),
  then resume the main thread (`NtResumeProcess`). With `background_windows` (on by default;
  off with `windows.background_windows = false` or `rigsem run --focus`) the root is started with
  `CreateProcessW` instead, because std cannot set `wShowWindow`: `STARTUPINFO` flags
  `STARTF_USESHOWWINDOW | STARTF_USESTDHANDLES` and `wShowWindow = SW_SHOWMINNOACTIVE`. The
  first window the root shows then opens minimised and inactive; rigsem does not touch windows
  afterwards. Everything else matches the std start, because this path runs for nearly every
  Windows job: the same application name and command line (std's quoting, unit for unit), the
  same creation flags plus `CREATE_UNICODE_ENVIRONMENT`, inheritable copies of rigsem's standard
  handles (closed once the child has its own), handle inheritance on, the same directory and
  console, and an environment block built like std's for `LaunchOptions.env` (inherited
  environment plus `RIGSEM_JOB`, names compared without regard to case). The job object, limits,
  completion port, priorities and resume then follow as above while the child is still
  suspended. Batch files, bare names and names where std would pick `<name>.exe` instead, NULs,
  and standard handles that cannot be copied use the std start, and a failing `CreateProcessW`
  falls back to it too (fail open). If assigning fails, resume anyway and keep
  running without the job (log nothing; sampling then covers only the root via a fallback).
  `.cmd`/`.bat` programs: Rust's `Command` runs them through cmd.exe with safe quoting.
- **Runaway limits (opt-in).** `LaunchOptions { memory_limit_mb, active_process_limit }` come
  from `windows.memory_limit_mb(plan.ram_mb)` and `windows.process_limit()`; both default to
  None and then nothing below happens. Set `JOB_OBJECT_LIMIT_JOB_MEMORY` (`JobMemoryLimit`, in
  bytes: the private memory all processes of the job have committed together, whether it sits in
  RAM or in the page file; not the working set the reservation is learned from) and
  `JOB_OBJECT_LIMIT_ACTIVE_PROCESS` (`ActiveProcessLimit`) through
  `JobObjectExtendedLimitInformation`, together with the other limits. The system makes
  the commit or the process creation fail by itself. To report it, associate the job with an I/O
  completion port (`JobObjectAssociateCompletionPortInformation`; created only when a limit is
  set; if that fails the limits still hold, only the message is lost). `wait_timeout` then waits
  in slices of 100 ms and, with `sample` and `limit_hit`, reads the port with a zero timeout:
  `JOB_OBJECT_MSG_JOB_MEMORY_LIMIT` (10) gives `LimitKind::Memory`,
  `JOB_OBJECT_MSG_ACTIVE_PROCESS_LIMIT` (3) gives `LimitKind::Processes`. On the first message
  the job calls `TerminateJobObject(job, 125)`, because a program that catches a failed
  allocation or a failed spawn would otherwise go on or retry forever. Besides `kill_tree` at a
  maximum run time, this is the only place rigsem kills a job, and only because the user asked
  for the limit; when both are configured, the one that fired first is reported (see "Maximum
  run time"). The limits cover only the
  job object: processes outside it (breakaway with `allow_breakaway`, packaged apps, the adopted
  descendants) are neither limited nor ended. Processes that outlive the root stay in the
  job and keep its limits after rigsem exits, but nobody reads the port any more, so a hit then
  only fails the allocation or the process start. On macOS, Linux and the stub `limit_hit` always
  returns None.
- **Job::sample.** `QueryInformationJobObject`:
  `JobObjectBasicAccountingInformation` (total user + kernel time → `cpu_time_ms`),
  `JobObjectExtendedLimitInformation.PeakJobMemoryUsed` (→ `peak_commit_mb`),
  `JobObjectBasicProcessIdList` (members). For each member: working set
  (`GetProcessMemoryInfo`), creation time (for `ProcId`), and newly seen members get memory and
  I/O priority applied once. With `with_gpu`: per member PID, sum
  `\GPU Process Memory(pid_<pid>_<adapter>*)\Dedicated Usage` and `Shared Usage`, and take the
  highest per-engine `\GPU Engine(pid_<pid>_*<adapter>*)\Utilization Percentage` summed over
  members (cap 100). Use wildcard counters and filter instance names by prefix `pid_<pid>_`.
- **Descendants outside the job.** Some launchers start the real program outside the job (for
  example the Microsoft Store Python launcher, whose interpreter lands in the package's own job),
  and with breakaway allowed a program's children can leave it too. `sample()` therefore also
  follows descendants of tracked processes by parent PID (Toolhelp snapshot at most every 2 s),
  samples them like members, and sets Below Normal, memory and I/O priority on them directly. A
  descendant whose parent already exited is not found this way.
- **Job::wait_timeout.** `WaitForSingleObject` on the root process handle; exit code via
  `GetExitCodeProcess`. rigsem tracks the root only: when the root exits the job is done
  (orphaned grandchildren keep running and are not tracked further).
- **resolve_program.** Names containing a path separator or a drive are used as given (adding
  PATHEXT extensions if the file has none and does not exist). Otherwise search PATH entries in
  order, trying the name itself (if it has an extension) and then each PATHEXT extension. Do not
  search the current directory first. MSYS-style paths like `/usr/bin/bash` are converted by Git
  Bash before rigsem sees them.
- **ignore_ctrl_c.** `SetConsoleCtrlHandler` with a handler routine that returns TRUE for
  `CTRL_C_EVENT` and `CTRL_BREAK_EVENT` (close, logoff and shutdown keep the default). The child
  shares the console and gets the event itself; rigsem keeps waiting, records the run and exits
  with the child's code. Never `SetConsoleCtrlHandler(NULL, TRUE)`: that ignore flag is inherited
  by the child, which then can no longer be stopped with Ctrl+C.
- **doctor.** Checks: OS version, logical CPUs, RAM, each GPU adapter found (name, dedicated
  VRAM, integrated), PDH GPU adapter counter readable, PDH per-process GPU counter readable (both
  GPU counter checks are skipped, as ok, when no GPU was found), job objects usable (create one),
  rigsem.db location writable (the CLI adds this).

## Platform layer (macOS)

Same contract as Windows, implemented in `src/platform/macos/` with the `libc` crate (libproc,
sysctl, Mach and signal calls; no other dependency). Apple Silicon is tested; Intel builds but is
untested.

- **Process identity.** `ProcId { pid, start_time }` where `start_time` is `pbi_start_tvsec` and
  `pbi_start_tvusec` from `proc_pidinfo(PROC_PIDTBSDINFO)`, in microseconds since the Unix epoch.
  `is_alive` is true only when the process exists, is not a zombie and its start time matches
  (PID reuse). A start time of 0 means "unknown": only the PID is checked.
- **Snapshot.**
  - RAM total: `sysctl hw.memsize`. Available is what a new job can take without making macOS
    compress or swap. Rule (`probe::available_bytes`):
    `free + purgeable + min(inactive, file_backed)` pages (`host_statistics64(HOST_VM_INFO64)`:
    `free_count`, `purgeable_count`, `inactive_count`, `external_page_count`) times the page size,
    minus swap growth (`vm.swapusage`, `xsw_usage.used`, now minus the lowest of the last 5
    snapshots, so a jump stays visible for several queue polls), capped at
    `kern.memorystatus_level` percent of RAM. Only the probe of a waiting job lives long enough to
    see growth; one-off reads (`rigsem status`, `rigsem doctor`) count none. Why: plain free +
    inactive (the psutil definition) counts idle app memory, which the kernel can only win back by
    compressing or swapping it; it showed 9.5 GB available on a 24 GB Mac that was already
    swapping. Free, purgeable and file-backed inactive pages (cache) are the pages that come back
    at no cost to running programs. The level cap follows the kernel's own view when pressure
    rises, and swap that grew means pages are gone for good. There is no extra reserve: admission
    keeps `ram.margin_percent` free, as on Windows. It needs only sysctl and `host_statistics64`
    (no process walk; the host port is taken once). `ram.total_override_mb` works as on Windows.
  - CPUs: `sysctl hw.logicalcpu`.
  - GPU: on Apple Silicon one adapter, named after `machdep.cpu.brand_string` plus " GPU", with
    `adapter_id` `apple-unified`, `dedicated_total_mb` 0 and `integrated` true. Admission then
    charges VRAM requests to RAM, which is correct for unified memory. On Intel Macs there is no
    GPU entry (it could be discrete and this layer does not tell); VRAM is still charged to RAM.
  - GPU working-set limit (`src/platform/macos/gpu_limit.rs`): the GPU cannot use all unified
    memory. The limit is `sysctl iogpu.wired_limit_mb` when non-zero, else Metal's
    `MTLDevice.recommendedMaxWorkingSetSize` (measured on an M5 Pro with 24 GB: 18186 MB, 74.0 % of
    RAM). There is no sysctl or IOKit property for the default and Apple documents no formula, so
    rigsem asks Metal: `MTLCreateSystemDefaultDevice` and `objc_msgSend` through the system `Metal`
    framework and `objc` library (no crate; the device is released). Read once per process, only on
    Apple Silicon; any failure gives unknown and nothing is shown (fail open). It is display and
    warning only: `rigsem status` and `doctor` show it, `--json` has `vram.working_set_limit_mb`, and
    when a job's VRAM request (declared or learned) is above it `run` and `plan` print one line
    `rigsem: <kind> asks for X GB VRAM, the GPU can use at most Y GB on this Mac (iogpu.wired_limit_mb)`.
    The job still runs; admission and RAM charging do not change.
  - GPU used: IOKit, no root (`src/platform/macos/gpu.rs`, linked against the IOKit and
    CoreFoundation frameworks, no extra crate). `IOServiceGetMatchingServices` on `IOAccelerator`,
    then `IORegistryEntryCreateCFProperty("PerformanceStatistics")` gives `In use system memory`
    (bytes), which fills `dedicated_used_mb` for display only. Admission ignores it for an integrated
    GPU (VRAM counts as RAM), so it is not charged twice. Per-job VRAM stays 0 (a job's GPU memory is
    already in its footprint). When IOKit fails, the value is 0 and nothing is printed (fail open).
  - GPU busy % of a job is per process. Every process that uses the GPU holds `AGXDeviceUserClient`
    objects (children of the accelerator in the `IOService` plane; a class match does not find them)
    with `IOUserClientCreator` = `pid 609, WindowServer` and `AppUsage`, an array of dictionaries
    with `accumulatedGPUTime` in nanoseconds. One walk sums that per creator PID
    (`gpu::gpu_time_by_pid`, about 0.1-3 ms). Clients that open or close during the walk invalidate
    its iterators (`IOIteratorIsValid`); such a walk may have ended early, so it gives no value.
    `Job::sample(with_gpu)` sums the delta of the job's members since the last counted sample and
    divides by the wall time, capped at 100. A live member missing from one walk keeps its last
    value, so its GPU time is not counted twice when it shows up again. The driver adds to the
    counter in chunks every few seconds, so a window in which a member holds a client but the
    counter did not move is "no information" (NaN, skipped by the runner) and the next change is
    averaged over the whole time since the previous one. Members without any client read 0 %.
    When the machine has no such clients (Intel/AMD Macs, other class names) the value is NaN.
    A run with no finite GPU sample (no clients, or a job too short for the driver to flush any GPU
    time) is recorded with `gpu_measured = false`: its GPU class is not learned, planning uses the
    class it ran with (see Planning). A job's GPU % never includes the desktop or other programs.
- **Game detection.** A running process whose name (`pbi_name`, `.exe` ignored, case-insensitive)
  matches `gpu.game_processes`. Else, if `gpu.game_gpu_threshold_percent > 0`, a process that is not
  in `exclude`, not rigsem itself and not `WindowServer`, whose GPU time over a window of at least
  5 s is at least that share of the wall time; the busiest wins. The window is that long because
  the driver flushes GPU time in chunks every few seconds. The first check only takes the baseline;
  until a window closes nothing is found by GPU time, and the verdict of a closed window holds
  until the next one closes, while that process lives. A PID that was not in the previous walk is
  not judged (the walk may have missed it), and the new baseline keeps the earlier value of
  running PIDs the walk missed. One walk per closed window; a failed or invalidated walk keeps the
  old baseline. Without GPU clients only names count.
- **Job::spawn.** `std::process::Command` (inherited stdio, cwd, env). Between `fork` and `exec`
  the child calls `setpriority(PRIO_PROCESS, 0, 10)` when `below_normal` and
  `setiopolicy_np(IOPOL_TYPE_DISK, IOPOL_SCOPE_PROCESS, IOPOL_UTILITY)` when `low_io_priority`.
  Both are inherited by everything the job starts. The utility I/O policy only yields to other
  work under load. With `background_qos` (`macos.qos = "background"`, `rigsem run --qos
  background`; off by default) it also calls `setpriority(PRIO_DARWIN_PROCESS, 0, PRIO_DARWIN_BG)`,
  what `taskpolicy -b` does: the job and everything it starts join the system background band
  (base priority 4, readable with `proc_pidinfo(PROC_PIDTASKINFO)`), which survives `exec`. It
  gets the CPU only when nothing else wants it, so it runs about 10 to 20 times slower than at
  nice +10 (measured even on a mostly idle Mac), and its disk and network I/O is throttled hard.
  It is a trade for a machine you work on; leave it off for a job you wait for. Admission is unchanged: a background job still
  reserves its threads. An inline nested run inherits the band from its parent job (its own
  `--qos` is ignored), and at the maximum run time a job in the band gets the same SIGTERM grace
  period, though with little CPU on a busy Mac it may not finish cleaning up before the SIGKILL.
  There is no pre-`exec` equivalent of a QoS clamp (`taskpolicy -c`; the
  `posix_spawn` attribute is private and `Command` cannot set it), so no `utility` level exists.
  Failures are ignored (fail open); if the nice value or the band did not stick, rigsem
  prints one warning line each. `low_memory_priority` and `reserve_threads` are ignored: macOS has no
  per-process memory priority an unprivileged process may set, and no thread affinity. There are
  no job objects and no cgroups; the child stays in rigsem's process group. A `SIGCHLD` that
  rigsem inherited as ignored is reset to the default before the spawn: with it ignored, exited
  children are reaped automatically and `wait4` could not read the exit code.
- **Job::sample.** The tree is found by parent PID (`proc_listallpids`, `proc_pidinfo`) from the
  root. Processes seen once stay tracked after they are reparented to launchd, so a daemonized
  grandchild is still measured while it lives. Per member `proc_pid_rusage(RUSAGE_INFO_V2)` gives
  `ri_phys_footprint` (summed into `working_set_mb`; the running peak of the sum is
  `peak_commit_mb`) and user + system time in Mach ticks, converted with `mach_timebase_info`.
  `cpu_time_ms` is the sum of the last seen CPU time of every member that ever lived, or the
  `wait4` resource usage of the root when that is larger, so short-lived children are not lost.
- **Job::wait_timeout.** Non-blocking `wait4(WNOHANG)` every 20 ms. A normal exit gives its code,
  a death by signal gives 128 + signal, like a shell.
- **resolve_program.** A name with a `/` is used as given unless it is missing or a directory
  (exit 127). Otherwise search `PATH` in order for a regular file with an execute bit. The current
  directory is not searched.
- **ignore_ctrl_c.** `signal(SIGINT, SIG_IGN)`. An ignored signal survives `exec`, so the child
  (of `Job::spawn` and of `plain_command`, the nested-run child) resets SIGINT to the default
  between `fork` and `exec` (unless rigsem itself was started with
  SIGINT ignored, for example as a background job of a non-interactive shell; the child then
  inherits that). The child is in the terminal's foreground group and gets Ctrl+C itself.
- **Keep awake (on by default).** `macos.keep_awake` (default `true`), per job `rigsem run
  --keep-awake` / `--no-keep-awake` (the last one given wins, and the flag wins over the key;
  `src/platform/macos/awake.rs`). After admission and before the spawn, the wrapper creates one IOKit power assertion of type
  `PreventUserIdleSystemSleep` (`IOPMAssertionCreateWithName`, level on, name `rigsem: <kind>`),
  linked directly against IOKit and CoreFoundation like the GPU reader. It is a guard value:
  dropped when the job ends and on every early return, which calls `IOPMAssertionRelease`. A
  rigsem that is killed cannot leak it, because the kernel drops the assertions of a dead process.
  Only system idle sleep is prevented: the display may sleep, and sleep the user asks for (lid,
  Apple menu, power button) still happens. A job that hangs keeps an open Mac awake, also on
  battery, until it ends; the remedies are a maximum run time (`--max-time`,
  `defaults.max_run_s`) or `keep_awake = false`. It is on by default because a user who leaves a
  long job running wants it finished, and the guard ends with the job. Failure to create it prints one warning line and the job runs anyway
  (fail open). A nested run that runs inline and a `--dedupe` duplicate that only waits hold no
  assertion of their own (they return before it is taken; the parent's or the original's covers
  the work when that one holds one). A job stopped at its maximum run time releases it once the
  tree is stopped. Ignored on Windows and Linux (macOS only).
- **doctor.** Checks: macOS version and chip, logical CPUs, RAM, the GPU entry, process
  measurement (`proc_pid_rusage` on rigsem itself), the priority settings, the GPU working-set limit (informational), and whether the IOKit
  GPU counters and the per-process GPU time are readable (informational: unavailable only means a
  job's GPU load is unmeasured), whether a power assertion can be created (informational,
  `keep-awake`), and the power state: `thermal` (the pressure level now) and `power`
  (power source, battery charge, Low Power Mode), also informational.
- **Power state** (`src/platform/macos/power.rs`, only read while a `[power]` rule is on, filling
  `SystemSnapshot.power`; no Objective-C, no subprocess). Thermal pressure: libSystem
  `notify_register_check("com.apple.system.thermalpressurelevel")` and `notify_get_state`, values of
  `OSThermalPressureLevel` on macOS (0 nominal, 1 moderate, 2 heavy, 3 trapping, 4 sleeping; they
  map to `ProcessInfo.thermalState` nominal, fair, serious, critical). Power source: IOKit
  `IOPSCopyPowerSourcesInfo` and `IOPSGetProvidingPowerSourceType` ("Battery Power" or "AC Power");
  charge: `Current Capacity` over `Max Capacity` of the `InternalBattery` entry of
  `IOPSCopyPowerSourcesList`, in percent. Low Power Mode: the notify key
  `com.apple.system.lowpowermode` (0 or 1) that powerd keeps current and that backs
  `ProcessInfo.isLowPowerModeEnabled`; the key is not documented by Apple (it is also what the
  `NSProcessInfoPowerStateDidChangeNotification` machinery uses), so a value other than 0 or 1 counts
  as unknown. `pmset -g` is not used: it would be a subprocess per poll, and it only shows the
  stored setting. Each field that cannot be read is None and never holds a job.

## Platform layer (Linux)

Same contract, implemented in `src/platform/linux/` with the `libc` crate only. It only reads,
except with `linux.systemd_scope`, where the user's systemd creates a scope with low weights for
the job; nothing kills, stops or caps a process, except the opt-in maximum run time (see
"Maximum run time"). Tested on x86_64
(CachyOS, kernel 7.3, cgroup v2, NVIDIA RTX 4070 Laptop with the proprietary 620 driver plus an
AMD Radeon 780M APU).

- **Process identity.** `ProcId { pid, start_time }` where `start_time` is field 22 of
  `/proc/<pid>/stat` (clock ticks since boot). `is_alive` is true only when the process exists,
  is not a zombie and its start time matches. When `/proc` hides the process (`hidepid`),
  `kill(pid, 0)` decides, and only for a start time of 0 ("unknown"). The stat file is read as
  bytes and decoded lossily: the kernel cuts `comm` to 15 bytes, possibly inside a multi-byte
  character, and such a process must not drop out of sampling.
- **Snapshot.**
  - RAM: `MemTotal` and `MemAvailable` from `/proc/meminfo` (the kernel's own estimate of what a
    new program can take without swapping). The huge page pool for hugetlbfs is taken out of
    `MemTotal` (`Hugetlb`, or `HugePages_Total × Hugepagesize` before Linux 4.16): ordinary
    allocations cannot use it, and `MemAvailable` already leaves it out. When rigsem runs inside
    a cgroup v2 with a limit (a container, or a systemd unit or scope with `MemoryMax`/`MemoryHigh`),
    total and available are lowered to the tightest limit on its cgroup path, the root of the cgroup mount included
    (inside a container with its own cgroup namespace the path is `/` and the container's limit
    is in that root; a host's real root has no limit file), available being the limit minus
    `memory.current` minus inactive file cache. Jobs start in that cgroup, so that is their room.
    The limit applies after the pool is taken out (the memory controller does not charge hugetlb
    pages by default). `ram.total_override_mb` works as on Windows: it replaces the total as given.
  - CPUs: `available_parallelism` (rigsem's affinity mask and cgroup CPU quota).
  - GPU: NVIDIA GPUs through NVML, AMD and Intel through DRM sysfs (`/sys/class/drm/card*`).
    `adapter_id` is `pci-<slot>`. The default is a discrete adapter before an integrated one,
    then the one with the most dedicated memory; `vram.adapter` picks by name.
    - NVIDIA: `libnvidia-ml.so.1` is loaded at run time with `dlopen` (no build dependency; when
      it is missing there is simply no NVIDIA entry). Name, total and used memory from
      `nvmlDeviceGetMemoryInfo`; NVML's `busId`, normalised to the sysfs form, gives the slot.
    - NVML sessions: `nvmlInit` opens every NVIDIA device file (about 15 ms) and NVML keeps them
      open until `nvmlShutdown`, which keeps a GPU from runtime-suspending. When a GPU uses
      runtime power management (its `power/control` is `auto`, the laptop default), every query
      is its own short session, so the GPU can suspend between them. When every NVIDIA GPU has
      it off (`on`), one session stays open for the life of the process, so a waiting job's
      queue poll (every 1 s) and a running job's GPU sample (every 2 s) cost a query instead of
      an init and a shutdown.
    - AMD (amdgpu): `mem_info_vram_total` and `mem_info_vram_used` in sysfs. The name is the
      board's `product_name` in sysfs when the driver fills it, else the entry for device and
      revision in libdrm's `/usr/share/libdrm/amdgpu.ids`, else `AMD GPU 1002:<device>`. An APU
      is told apart with the `AMDGPU_INFO_DEV_INFO` ioctl on the render node, opened read-only
      (`AMDGPU_IDS_FLAGS_FUSION`), else by less than 512 MB of VRAM. An APU counts as integrated,
      so VRAM requests are charged to RAM.
    - Intel integrated GPUs (i915, xe at `00:02.0`) are listed as integrated with no dedicated
      memory. Discrete Intel GPUs are not listed yet.
    - DRM fdinfo per client (`/proc/<pid>/fdinfo/<fd>` of open `/dev/dri` files), after the
      kernel's `Documentation/gpu/drm-usage-stats.rst`; keys rigsem does not use are ignored.
      Memory per region: `drm-resident-<region>`, else the deprecated `drm-memory-<region>`
      (older amdgpu), else `drm-total-<region>`. VRAM is `vram` (amdgpu), `vram0` and `vram1`
      (xe). GTT is `gtt` (amdgpu, xe; system memory mapped for the GPU), counted only on an
      integrated adapter. Not counted: `cpu` (amdgpu) and `system` (xe), which hold buffers not
      mapped for the GPU (TTM's system placement: evicted); xe's `stolen`, memory the firmware
      reserves (outside `MemTotal` on an integrated GPU) that only the kernel allocates from;
      `memory` (panfrost, msm); i915's `system0`, `local0`, `stolen-*` (i915 per-job memory reads
      0, as in 0.3). Busy: `drm-engine-<e>` in ns (amdgpu, i915) over the wall time since the
      previous sample. xe reports `drm-cycles-<e>` (busy cycles) and `drm-total-cycles-<e>` (the
      device's GPU timestamp, the same for every client): per client the busy cycles since the
      previous sample over the timestamp's advance times `drm-engine-capacity-<e>` (engines in the
      class, 1 without the key, 0 read as 1), summed per class over the clients, busiest class,
      capped at 100. The tracker keeps the device's newest timestamp per class from every sample;
      a job's tracker starts with one read from the first readable client on the device when the
      job starts (only the device's own `/dev/dri` nodes are read). A client seen for the first
      time counts its cycles from 0 against that timestamp, so a job's first window is measured.
      When no client on the device was readable at the start (only the compositor, which this user
      cannot read, or none), the job's first client only gives the baseline: its first window is
      NaN and a job shorter than two GPU samples (`sampling.gpu_interval_ms`, 2 s by default) gets
      no GPU %. A known client missing a class in one sample (xe prints no cycles when it cannot
      wake an engine) only gives the baseline and keeps its previous counts. A busy cycle count
      lower than before is held at the larger value until the driver catches up; a timestamp that
      did not advance measures nothing, one that went back (reset) starts a new baseline. An
      engine with a ns time ignores its cycles (panfrost, msm report both); cycles without
      `drm-total-cycles-<e>` (`drm-maxfreq-<e>` instead) are not used. With ns times
      `drm-engine-capacity-<e>` (i915's video engines) is not applied, as in 0.3: a class's summed
      time over the wall time is capped at 100, so one of two busy video engines reads 100 % on
      i915 and 50 % on xe. Busy % is NaN when nothing is measurable. xe
      support follows the kernel documentation and nvtop; it has not been run on Intel hardware.
    - A laptop dGPU that is asleep is not queried: its `power/runtime_status` is `suspended`, or
      `suspending`, `resuming` or `error` (querying it mid-transition could wake it again). Only
      `active`, `unsupported` or no such file (no runtime power management) count as awake.
      rigsem does not call NVML while the NVIDIA GPU is asleep: when every NVIDIA display device in `/sys/bus/pci/devices` (vendor
      `0x10de`, class `0x03xxxx`) is suspended, the adapter is listed from sysfs as
      `NVIDIA GPU 10DE:<device>` with its memory unknown. It stays the default; until a snapshot
      finds it awake and reads its name and memory through NVML, it is left out of the snapshot,
      so VRAM requests count as RAM (unless `vram.total_override_mb` is set). The state is checked
      just before each NVML use; a GPU that suspends right after that check can still be woken
      once. Verified on an RTX 4070 Laptop GPU (RTD3): `status`, `run`, `status --json` and
      `doctor` leave a suspended GPU suspended.
    - A job started while the NVIDIA GPU sleeps: on Linux the runner also samples the GPU when
      the snapshot left it out but `list_gpus` lists it. A sample taken while the GPU sleeps is
      "not measured" (`gpu_asleep`, busy NaN, no NVML call) unless the job's previous GPU sample
      was a finite measurement; then it is a measured 0 % (nothing can be using a sleeping GPU,
      and the 0 % covers no time of unknown use). The runner restarts its GPU clock at each
      `gpu_asleep` sample, so the first measurement after a job's CUDA or Vulkan work wakes the
      GPU is weighted only by the time since the last sleeping check (NVML is asked only for
      samples from then on), not by the time since the job began. A job during which the GPU
      never wakes is recorded with `gpu_measured = false`.
- **Game detection.** A running process whose `comm` (or, for names cut to 15 bytes, the file
  name of argv[0], also a Windows path under Wine or Proton) matches `gpu.game_processes`,
  case-insensitive, `.exe` ignored. Else, with `gpu.game_gpu_threshold_percent > 0`, the busiest
  process that is not in `exclude`, not rigsem and not the desktop (Xorg, Xwayland, KWin, GNOME
  Shell and other compositors) whose GPU busy share since the previous check reaches the
  threshold: per-process utilisation from NVML, or DRM fdinfo engine time on AMD and Intel (the
  first DRM check takes a baseline and measures over a 500 ms window, so a game that is already
  running is found at once).
- **Job::spawn.** `std::process::Command` (inherited stdio, cwd, env). Between `fork` and `exec`
  the child sets, when asked: nice +10 (`setpriority`; never below rigsem's own nice), I/O class
  best-effort level 7 (`ioprio_set`; the idle class could starve, and a rigsem already in the idle
  class keeps it), and with `cpu.reserve_threads` the highest-numbered allowed CPUs are left out
  of the child's affinity (`sched_setaffinity`; programs may widen it again). All are inherited by
  the tree. The I/O level only has an effect with the BFQ I/O scheduler; with none, mq-deadline or
  kyber (NVMe disks default to none) the job's disk I/O is not lowered. A `SIGCHLD` that rigsem
  inherited as ignored is reset to the default before the spawn, as on macOS. Failures are
  ignored (fail open); if the nice value did not stick, rigsem prints one warning line.
  `low_memory_priority` is ignored: the only per-process knob Linux offers an unprivileged
  process is `oom_score_adj`, which picks who gets killed, so it stays untouched.
  The child stays in rigsem's process group. The scheduler weighs nice only against processes in
  the same CPU group: with the cpu cgroup controller on (systemd's default) that is the cgroup the
  agent runs in, with autogroup and no controller it is the session. `doctor` says which.
- **systemd scope (`linux.systemd_scope`, off by default).** The job gets a transient scope of its
  own, `rigsem-<pid>-<start time>.scope` in `background.slice`, with `CPUWeight` and optionally
  `IOWeight` (`linux.cpu_weight`, `linux.io_weight`), so it yields to every other group in the
  user session and not only to its own. Only weights: no `CPUQuota`, `MemoryMax`, `MemoryHigh` or
  `TasksMax` beyond the manager's default. How:
  - The child blocks between `fork` and `exec` on a close-on-exec pipe (the gate), after sending
    its PID on a second pipe. A helper thread in rigsem calls the user manager's
    `StartTransientUnit` with `PIDs=[pid]`, `Slice`, the weights, `Description` and
    `CollectMode=inactive-or-failed` through `busctl --user` (part of systemd; no D-Bus library
    needed), waits until `/proc/<pid>/cgroup` shows the scope (at most 2 s) and opens the gate. The
    job's first instruction already runs in the scope and everything it starts inherits it. The
    child waits at the gate with `poll` against a `CLOCK_MONOTONIC` deadline: after 5 s it runs
    anyway, whatever busctl or D-Bus do, and rigsem does not wait for a helper that is still busy
    (the job counts as running without a scope; a late answer may still move it).
    `systemd-run --scope` was not used: it would sit between rigsem and the job until its `exec`,
    and when it cannot reach the bus it exits without running the job, with an exit code rigsem
    could not tell from the job's own.
  - The job stays rigsem's direct child in rigsem's process group, so exit code, Ctrl+C, tree
    sampling, `ProcId` and the queue work as without a scope. nice +10 and the I/O level still
    apply inside the scope.
  - The scope is not tied to rigsem (no `AddRef`, no controller): it stays while any process of the
    job lives, also after rigsem exits or is killed, and systemd removes it once it is empty. It is
    not tied to the agent's unit either: stopping that unit (`systemctl --user stop`, or systemd
    stopping an app's scope) kills the processes in its cgroup, and without the scope the job is
    one of them; with the scope the job survives.
  - Used only when PID 1 is the host's systemd (`/proc/1/cgroup` is exactly `0::/init.scope`; the
    PID the child sends is the one in rigsem's PID namespace, so in a private PID namespace that
    sees the host's cgroups and bus the user manager would move an unrelated process), rigsem runs
    under `user@<uid>.service` (its own cgroup path says so; a login session's `session-N.scope`
    from SSH or a text console does not count), a session bus is set
    (`DBUS_SESSION_BUS_ADDRESS` or `$XDG_RUNTIME_DIR/bus`), `busctl` is on `PATH`, and no cgroup
    from below `user@<uid>.service` down to rigsem's own, nor `background.slice`, has
    `memory.max`, `memory.high`, `memory.swap.max`, `cpu.max` or `io.max` set, or a non-empty
    `cpuset.cpus` or `cpuset.mems`: moving the job must neither take it out of a limit or cpuset
    (`systemd-run -p MemoryMax=4G -- rigsem run ...`) nor put it under one. `pids.max` does not
    count; every unit gets the manager's `DefaultTasksMax`.
    Otherwise the job silently starts as without the setting. If the call fails or the move does
    not show up in time, rigsem prints one warning line and the job starts with nice only.
  - systemd-oomd watches the user slices per cgroup; in its own scope a job is judged on its own
    instead of together with the agent's scope. rigsem sets nothing for oomd.
  - A weight needs its controller: when the cpu or io controller is not yet on under
    `user@<uid>.service`, the first scope makes systemd enable it on the way down to
    `background.slice`, and from then on the desktop's other groups are scheduled by weight too.
- **Job::sample.** The tree is found by parent PID in `/proc` from the root. Processes seen once
  stay tracked after they are reparented, so a daemonized grandchild is measured while it lives.
  Memory is the summed PSS of the live members (`/proc/<pid>/smaps_rollup`, so pages shared
  inside the tree count once; RSS from `statm` when smaps is unreadable), its running peak is
  `peak_commit_mb`. CPU time counts every member that ever lived (`utime + stime` and the reaped
  children's `cutime + cstime` from `/proc/<pid>/stat`) without counting a child twice once its
  parent has reaped it, and the root's `wait4` resource usage when it exited. A process that
  vanishes in the same sampling interval as its parent is folded too when that parent folds
  (a chain like make → sh → gcc → as ending between two samples reaches the surviving ancestor's
  children time in full); an orphan reaped by init in that same interval cannot be told apart and
  is left out. With `with_gpu`:
  NVIDIA per-process memory from the compute and graphics process lists
  (`nvmlDeviceGetComputeRunningProcesses_v3`, `..GraphicsRunningProcesses_v3`; drivers before
  R510, such as the 470 legacy branch, only have `_v2`, which fills the same
  `nvmlProcessInfo_v2_t`) and per-process
  utilisation (`nvmlDeviceGetProcessUtilization`, busiest of SM, encoder and decoder); AMD and
  Intel from DRM fdinfo of the members' open `/dev/dri` files (VRAM regions, plus GTT on an
  integrated GPU; busiest `drm-engine-*` time over the wall time, or on xe busiest
  `drm-cycles-*` over `drm-total-cycles-*`; see GPU above). Busy % is NaN when it cannot be
  measured. When the members' GPU memory cannot be read (NVML does not start, or has neither
  process list), the sample sets `vram_unmeasured` instead of reporting 0 VRAM; a
  runtime-suspended GPU is used by nobody and reads a measured 0.
- **Job::wait_timeout.** Non-blocking `wait4(WNOHANG)` every 20 ms. A normal exit gives its code,
  a death by signal gives 128 + signal.
- **resolve_program.** As on macOS: a name with a `/` is used as given, else `PATH` in order for a
  regular file with an execute bit.
- **ignore_ctrl_c.** As on macOS: `SIGINT` ignored in rigsem, reset to the default in the child
  unless rigsem itself started with it ignored.
- **doctor.** Checks: kernel and distribution, CPUs, RAM (and the cgroup limit when there is one),
  every GPU entry, NVML (driver version and whether per-process memory is readable; not queried
  while the NVIDIA GPU is runtime-suspended), how a job's GPU load is measured, process
  measurement, the priority settings and the I/O scheduler of the disk holding the current
  directory (the I/O priority needs BFQ; when the disk cannot be told, a note says so), and
  whether a systemd scope can be used (asking the user manager for its version). On a systemd
  desktop with `linux.systemd_scope` off it suggests turning it on, naming the CPU group nice
  ranks jobs in now (or, with no cpu controller on rigsem's path, that autogroup or plain nice
  decides). Never a failure.

## Ledger

SQLite at `Paths::db_file`, `journal_mode=WAL`, `busy_timeout=5000`, `synchronous=NORMAL`.
Schema version in `PRAGMA user_version`; migrations are forward-only. Tables (suggested):

- `tickets(id INTEGER PRIMARY KEY, owner_pid, owner_start, kind, command, request_json, session,
  state, enqueued_at, started_at, job_procs_json, usage_json, exclusive)`.
- `runs(id, kind, finished_at, record_json)` with an index on `(kind, finished_at DESC)`; keep the
  newest 50 runs per kind.
- `events(id, at, kind, ticket, message)`; keep the newest 200.
- Schema 2 (dedupe): `tickets.dedupe_key TEXT` (indexed, NULL for ordinary jobs) and
  `dedupe_results(ticket_id PRIMARY KEY, exit_code, finished_at)`; results older than one hour
  are dropped whenever a new one is written. The migration runs in place on the first open by
  a build that knows it. An older rigsem refuses a version 2 file ("upgrade rigsem") and runs
  its jobs without a reservation, as for any unknown schema.

Liveness: a Waiting ticket is stale when its owner is dead. A Running ticket is stale when its
owner is dead and every `job_procs` entry is dead (an orphaned job keeps its lease while it runs).
`try_admit` runs `cleanup_stale` first, inside the same `BEGIN IMMEDIATE` transaction.

## Admission

`decide(candidate, queue, running, snap, game, cfg, now)`:

1. **Capacity** (`capacity`):
   - `ram_margin = total_ram * ram.margin_percent / 100`.
   - `ram_usable = total_ram - ram_margin`.
   - `unused_reserved_ram = Σ over running of max(0, request.ram - usage.ram)` (reserved but not
     yet used memory; Windows still counts it as available).
   - `ram_free_now = available_ram - ram_margin - unused_reserved_ram` (saturating at 0).
   - VRAM the same way with `dedicated_total`, `dedicated_used` and `vram.margin_percent`, when a
     discrete GPU exists. With no GPU or an integrated GPU, `vram_is_ram = true`: VRAM requests
     are added to the RAM request and VRAM checks are skipped.
   - `cpu_threads = floor(logical_cpus * cpu.oversubscribe)`, at least 1.
   - `heavy_slots = gpu.heavy_slots`.
2. **Fit.** The candidate fits when all hold:
   - Ledger: `Σ running.request.ram + req.ram <= ram_usable`; same for VRAM with
     `vram_usable`; `Σ running.request.cpu + req.cpu <= cpu_threads`; heavy GPU:
     `count(running heavy) < heavy_slots`.
   - Real: `req.ram <= ram_free_now`; `req.vram <= vram_free_now`.
   - Game: a heavy-GPU candidate does not fit while `game` is Some.
3. **Exclusive.** If the request alone exceeds a usable total (`req.ram > ram_usable`,
   `req.vram > vram_usable`, `req.cpu > cpu_threads`), it can never fit. Such a ticket is admitted
   with `exclusive = true` when `running` is empty (game rule still applies), and while an
   exclusive ticket runs nothing else is admitted.
4. **Order.** Strict FIFO with backfill: the candidate is admitted if it fits and either
   (a) it is the oldest waiting ticket, or (b) no older waiting ticket has waited longer than
   `queue.starvation_s` (younger jobs may jump older ones that do not fit yet, until an old one
   starves; then the queue holds for it). One exception: a starved older ticket does not hold a
   candidate that needs no GPU (`gpu != heavy` and `vram == 0`) when the older ticket's only
   blocking reasons are GPU rules: the heavy slot is busy and/or a game runs. An older ticket that
   is oversized (exclusive), waits behind an exclusive job, or is short of RAM, VRAM or CPU always
   holds the queue. Its reasons are computed with the same capacity and fit checks. Games are only
   detected for heavy-GPU candidates; for other candidates a heavy older ticket that fits
   everything else counts as waiting for a game when `gpu.defer_for_games` is on.
   Older jobs that fit go first: each wrapper decides on its own snapshot, so without this a
   younger job could start before an older one of the same size only because its snapshot showed
   a little more free memory. Before admitting the candidate, the older waiting tickets that
   would start right now (same snapshot, the capacity, fit, exclusive, idle, heavy-slot and game
   rules, and the starvation hold among themselves) are reserved virtually, in queue order. The
   candidate is admitted only if it still fits after those reservations; otherwise it waits with
   `queue: 1 older job fits first`. Older tickets that do not fit now (including oversized ones
   while anything runs, and heavy ones that wait for the slot or a game) reserve nothing, so
   backfill past them still works. Games are only detected for heavy-GPU candidates; for other
   candidates a heavy older ticket reserves nothing while `gpu.defer_for_games` is on. A starved
   older ticket gives the starvation reason above instead.
5. **Idle rule.** Memory held by programs outside rigsem must not make the queue wait forever.
   When no rigsem job runs, the candidate is the oldest waiting ticket and it has waited longer
   than `queue.idle_admit_s` (default 600; 0 disables), it is admitted even though the real
   checks (`req.ram <= ram_free_now`, `req.vram <= vram_free_now`) fail. The ledger, CPU,
   heavy-slot and game rules still apply; oversized tickets already start through the exclusive
   rule. The decision is `AdmitIdle`, and the runner prints
   `rigsem: started <kind> after 10m0s although only 3.1 GB RAM is free (memory held by programs
   outside rigsem)`.
6. **Power rules** (`power_hold`, opt-in `[power]`, read from `snap.power`; macOS only, see the
   macOS platform layer). Checked after the order rules and before anything can admit: while a rule
   holds, the candidate waits, whatever it needs and even if the idle rule would start it. The
   reasons are then only the power ones, `power: thermal pressure heavy` (level at or above
   `defer_on_thermal`), `power: on battery 18 % (below 20 %)` (on battery and charge below
   `min_battery_percent`; AC power never holds), `power: Low Power Mode is on`, and the position
   stays the candidate's. Running jobs are never touched, only new admissions wait. An unknown reading
   (not macOS, unreadable key, no battery) never holds. Unlike a game, the hold applies to every job.
   There is no maximum wait, as for games; the reason is in the queue line and in `rigsem status`.
7. **Wait info.** Position (1-based among waiting tickets), total waiting, and one reason per
   blocking check, e.g. `RAM: needs 8.0 GB, 3.2 GB free`, `VRAM: needs 6.0 GB, 2.9 GB free`,
   `CPU: needs 8 threads, 4 free`, `GPU: heavy slot busy (python:train.py)`,
   `GPU: waiting while a game runs (GTA5.exe)`, `queue: 2 older jobs first`,
   `queue: 2 older jobs fit first`, `power: thermal pressure heavy`.

## Dedupe

Opt-in sharing of one run between identical concurrent jobs, for the case where several agents
start the same long job (a full test suite on one commit) and the machine would run it N times.
Off by default; `rigsem run --dedupe` or `queue.dedupe = true` turns it on. Nothing changes for a
run without it.

**Key** (`dedupe::job_key`): kind, current directory, git repository root, full HEAD hash,
program as typed and every argument, each prefixed with its length so two different jobs can
never produce one text. The directory is canonicalised (`std::fs::canonicalize`), so one
directory reached through another letter case, an 8.3 short name, a junction or a symlink gives
one key; when that fails the path is used as it is, which can only miss a share. Only the
command line and the tree count: environment variables, stdin and the declared resources
(`--ram`, `--vram`, `--cpu`, `--gpu`, `--override`) and `--session` are not part of the key, so
`FOO=a` and `FOO=b` with the same command share one run. Use `--kind` (part of the key) to keep
two such jobs apart.

**Tree identity** (`dedupe::tree_identity`): `git rev-parse --show-toplevel HEAD`, then
`git status --porcelain --untracked-files=normal --no-renames`, both with `GIT_OPTIONAL_LOCKS=0`
(no index lock, so the agents working in the repository are not disturbed) and
`GIT_TERMINAL_PROMPT=0`. `normal` lists an untracked directory once, whatever
`status.showUntrackedFiles` says. Each git call is killed after `dedupe::GIT_TIMEOUT` (10 s);
`git status` in a very large working tree with many untracked files can be slow, and dedupe
must not hold a job up for long. There is no key, and the job runs normally, when:

- the program or an argument or the directory is not valid Unicode (a lossy key could join two
  different jobs);
- the directory is not in a git repository with a commit;
- git cannot be started, fails, or takes longer than the timeout;
- the status is not empty: uncommitted changes (staged or not) or untracked files. Ignored
  files do not count.

A job without a key is never shared, because rigsem cannot tell whether two runs see the same
files. With the flag rigsem prints one line with the actual cause and the first path git listed:
`rigsem: dedupe off, running normally: the working tree has untracked files (first: out.txt)`
(or `uncommitted changes`, or both); with the config key alone it stays quiet.

A job's own untracked outputs count too: a test suite that writes `report.xml` or a build that
writes `dist/` outside `.gitignore` makes the tree dirty, and every later `--dedupe` caller on
that tree runs normally. Projects that want dedupe should gitignore their build and test
artifacts.

**Flow** (`runner::follow_duplicate`), before the normal enqueue. A nested run (see "Nested
runs") is decided first and runs inline: it never enqueues, so it never becomes an original
or a duplicate. This matters when a job calls the same command again (a script that runs
`rigsem run --dedupe` on the command that started it): following its own parent would wait
forever.

1. `Ledger::enqueue_or_find(ticket, key)`: in one `BEGIN IMMEDIATE` transaction drop stale
   tickets, then return the oldest live ticket with this key, waiting or running, or enqueue
   this job's ticket with the key. Two callers can never both enqueue.
2. Found: print `rigsem: same job already running (pid 1234, started 2m10s ago), waiting for its
   result` (`already queued (pid N, queued X ago)` while the original still waits). The
   duplicate has no ticket and reserves nothing. Every `queue.poll_ms` it asks
   `Ledger::original_state(ticket)`: `Pending` while the ticket exists (after dropping stale
   tickets), `Finished(code)` when the ticket is gone and a `dedupe_results` row exists,
   `Lost` otherwise. It prints `still waiting` lines like a queued job.
3. `Finished(code)`: print `rigsem: same job finished (exit 3) after 2m10s; its output went to
   the first caller` and exit with `code`, whatever it is (124, 125, 130, a Windows NTSTATUS,
   ...). No run is recorded.
4. `Lost` (the original's wrapper and job died, it failed to start, or the ledger failed it):
   print `rigsem: same job ended without a result; running <kind> here` and start again at
   step 1, which usually makes this job the new original.
5. The original, when its job ends, calls `Ledger::record_dedupe_result` before `release`, so
   a duplicate never sees a missing ticket without a result. It records the code rigsem itself
   exits with: 124 when `--max-time` stopped the job, 125 when a runaway limit did. A lock error there is retried
   like below.

**Ledger errors.** A lock error (SQLITE_BUSY or SQLITE_LOCKED: another process held the write
lock past the 5 s busy timeout, `Ledger::is_busy`) is usually transient. Failing open at once
would make every duplicate start the expensive job in parallel, so the duplicate (in steps 1
and 2) and the original (in step 5) retry it every `queue.poll_ms` (250 ms for the original)
until lock errors have lasted `DEDUPE_BUSY_CAP` (60 s) in a row. Any other ledger error, or a
lock that outlasts the cap, fails open as everywhere else: the duplicate prints a warning and
runs the job itself.

**Output is not shared.** rigsem does not capture the job's stdout and stderr; they belong to
whoever started it. A duplicate gets only the exit code, never the job's output: no test names,
no failure details, no build log. A caller that needs the output (for example the details of a
failing test) must rerun without `--dedupe` or read it where the first caller wrote it (a log
file, its terminal). Teeing the output into a log under `RIGSEM_HOME` for duplicates to read
would change how every platform starts a job; it is a possible follow-up, not part of this
feature.

**Out of scope.** Caching a finished result across time (a repeat on the same commit after the
first run ended starts again), sharing between different commits, and comparing environment
variables.

## Kinds

A kind names "the same job" across runs. `--kind` wins; otherwise `derive_kind`:

- Program = file stem of argv[0], lower-cased, without `.exe`/`.cmd`/`.bat`.
- Shell wrappers are unwrapped: `bash|sh [options] -c <script>` (only a `-c` among the
  options before the first other word; `bash build.sh -c release` passes `-c` to `build.sh`),
  `cmd /c <script>`,
  `powershell|pwsh [-NoProfile] -Command <script>` → derive from the first heavy-looking simple
  command of the script, else its first command that does the work (not `cd`, `echo`, `export`
  and the like, not a test such as `[ -f x ]`, `[[ a && b ]]` or `while read`, not the
  `for f in ...`, `for ((...))` or `case x in` part of a loop, not `exit`, `continue`, `sleep`
  and other script flow), else its first simple command.
- `find ... -exec|-execdir|-ok|-okdir <cmd> ;` (or `+`): the command it runs counts as a simple
  command of its own, before the `find`, for the kind and for the hook's heavy patterns.
- Interpreters take the script file name: `python|python3|py|node|deno|bun|ruby|perl [flags]
  <file>` → `python:gen_level.py`; `python -m module` → `python:-m:module`; `uv run <x>`,
  `npx <x>`, `pnpm exec <x>` → `npx:<x>`.
- Tools with subcommands keep the subcommand words that are not flags and not paths, up to two:
  `cargo build --release` → `cargo:build`, `npm run build` → `npm:run:build`,
  `dotnet test x.sln` → `dotnet:test`, `ollama run llama3:8b` → `ollama:run:llama3:8b`
  (model names matter for ollama/llama-* tools: keep the first non-flag argument after the
  subcommand).
  Global options before the subcommand are left out for the tools the hook also reads that way
  (`npm --prefix web run build` → `npm:run:build`, `docker compose -f dev.yml build` →
  `docker:compose:build`).
- Everything else → program name only (`ffmpeg`).
- Kinds are at most 80 characters, lowercase, whitespace replaced by `_`.

## Planning

`plan(kind, declared, history, cfg)` with history newest first, limited to `history.window`.

Unmeasured runs are left out first (`measured_almost_nothing`): a run of at least 60 s with a
peak RAM under 32 MiB, under 0.05 cores on average, a peak VRAM under 64 MiB and no measured GPU
use (mean utilisation under 5 %, or not measured). Such a run most likely did its work outside
the job: a program that left the job object, or a client whose server does the work. A Git Bash
or cmd.exe root alone is about 5-12 MiB. The rule reads only stored fields, so runs recorded
before it existed are covered without a migration. A job that really is that small for that
long loses only its learned plan: it keeps the declared values or the defaults, never a plan of
almost zero. Runs rigsem stopped are left out as well: at their maximum run time (`timed_out`) or
at a runaway limit (`limit_hit`); together these are `ignored_by_planner`. The rest of this
section talks about the remaining runs.

- `--override`: use declared values; missing ones fall back to history, then defaults.
  Source `override`.
- History present (≥ 1 run): `ram = p90(peak_ram_mb) * headroom`,
  `vram = p90(peak_vram_mb) * headroom` (0 when the p90 is below 64 MiB; a run with
  `vram_measured = false` counts with `max(peak_vram_mb, planned.vram_mb)`),
  `cpu = ceil(p90(avg_cores) * headroom)` clamped to 1..logical (use 1..=1024 here; the admission
  clamps exclusive), `gpu = Heavy if most runs were gpu_heavy, else Light if p90 vram > 0 or any
  avg_gpu_util >= 5, else None`. A run with `gpu_measured = false` votes with its `planned.gpu`
  instead (heavy counts as gpu_heavy, light or heavy as GPU use). p90 = sorted ascending, index
  `ceil(0.9 n) - 1`. Round MiB up to a multiple of 64. Source `history`. Declared values are
  ignored (measured beats guessed).
- No history, something declared: declared values; missing RAM → `defaults.ram_mb`, missing CPU
  → `defaults.cpu_threads`, missing VRAM → 0, missing GPU class → `Heavy` if VRAM > 0 else
  `None`. Source `declared`.
- Nothing: defaults. Source `default`.

## Run lifecycle (`rigsem run`)

1. Load config and paths; open the ledger; resolve the program (exit 127 with a clear message if
   not found). Check for a parent job (see "Nested runs"); inside one, run the program inline
   and skip steps 2 to 8 (and dedupe: an inline run never enqueues or waits for a duplicate).
   Derive kind; plan. With `--dedupe` (or `queue.dedupe`): look for an identical queued or
   running job first (see "Dedupe"); a duplicate waits for it and exits with its code.
2. Enqueue the ticket (owner = this process). Loop: `Probe::snapshot` (on macOS it also reads the
   power state when a `[power]` rule is on), game detection if enabled
   and the request is heavy GPU (exclude PIDs of running tickets), `try_admit`. On Waiting print
   once to stderr: `rigsem: queued <kind> (position 2 of 3): VRAM: needs 6.0 GB, 2.9 GB free`;
   then every `queue.notify_every_s` print `rigsem: still waiting (2m10s): <reasons>`. Sleep
   `queue.poll_ms`. If the wrapper gets an error while waiting, release the ticket and run the
   job anyway with a warning (fail open: rigsem must not make work impossible).
3. Admitted: if it waited, print `rigsem: started <kind> after 2m10s` (with the idle rule:
   `... although only 3.1 GB RAM is free (memory held by programs outside rigsem)`). `ignore_ctrl_c`;
   `Job::spawn` with `LaunchOptions { reserve_threads: cfg.cpu.reserve_threads, allow_breakaway:
   --allow-breakaway || cfg.windows.allow_breakaway, background_windows: --focus/--no-focus
   else cfg.windows.background_windows, memory_limit_mb, active_process_limit, env:
   [RIGSEM_JOB], background_qos: (--qos or cfg.macos.qos) == background, .. }` (see "Nested
   runs" and "Runaway limits").
4. Sampling loop: `wait_timeout(sampling.interval_ms)`; on timeout `sample(with_gpu)` where
   with_gpu is true every `gpu_interval_ms` (and only when a GPU exists: in the last queue
   snapshot; on Linux also when `list_gpus` lists one the snapshot left out). Track peaks: working
   set, commit, VRAM dedicated and shared, peak cores = Δcpu_time / Δwall per window, GPU
   utilisation time-weighted mean (a NaN sample is skipped and the next finite one covers the
   time since the last; a `gpu_asleep` sample also restarts that clock). Every ~2 s
   `update_running(procs, usage)`. Before the first full sample, memory-only samples
   (`sample(false)`, peaks of working set and commit) at 50, 150, 350 and 750 ms after the start,
   those that come before `interval_ms`: a job shorter than the interval would otherwise be
   sampled only after its exit, with no live process, and be learned as 0 MB. They leave CPU and
   GPU alone (windows that short would be noise).
5. Runaway limit (Windows, only when configured): after the job ended, `Job::limit_hit` says
   whether a limit stopped it. If so, print `rigsem: stopped <kind>: its processes reached the job
   memory limit of 8.0 GB (reservation 2.0 GB x 4); raise windows.memory_limit_factor (0 turns it
   off)` or `rigsem: stopped <kind>: more than 50 processes were active in the job; raise
   windows.active_process_limit (0 turns it off)` (also with `--quiet`), add an event, record the
   run with `limit_hit` set and exit code 125 (`LIMIT_EXIT_CODE`), also when the job's own exit code
   was different. The record's peaks end where the limit cut the job off, so the planner leaves it
   out like an unmeasured run. Older records have no `limit_hit` and read as None.
6. Overuse: the first time a measured value exceeds its reservation by more than
   `warn_tolerance_percent` (RAM: working set vs ram_mb; VRAM: dedicated vs vram_mb; CPU: window
   cores vs cpu_threads * 1.5 to absorb bursts), print once per resource:
   `rigsem: warning: <kind> uses 6.1 GB RAM, reserved 4.0 GB (no action taken; recorded for next
   time)` and add an event. Spill: shared GPU memory above `spill_warn_mb` → one warning
   `... spilled 0.9 GB of VRAM into system RAM (runs slower)`.
7. Exit: final sample if possible, `release`, `record_run` (avg_cores = cpu_time / wall,
   gpu_heavy = avg_gpu_util >= heavy_threshold_percent, gpu_measured = at least one finite GPU
   sample, vram_measured = no GPU sample with `vram_unmeasured` (stored only when false), overuse
   flag), and unless `--quiet` or
   `output.summary = false` print one line:
   `rigsem: done <kind> in 42s (exit 0): RAM 2.3 GB, CPU 5.1 cores, VRAM 1.2 GB, GPU 71% heavy;
   reserved RAM 2.0 GB, CPU 4, VRAM 2.0 GB (from history)`. Omit GPU parts when unused. When the
   planner will not learn from the run (see Planning), print one more line, also with `--quiet`,
   and add it as an event: `rigsem: warning: <kind> measured almost nothing in 7m53s; not learned
   (its work may run outside the job)`.
8. Exit with the child's exit code. Errors before the child starts: exit 1 with
   `rigsem: error: ...` (except program not found: 127). A job rigsem stopped exits 124 at its
   maximum run time (see below) or 125 at a runaway limit (step 5).

### Maximum run time

A hung job (a test waiting on a dead server, a browser that never exits) would hold its
reservation forever and block the queue behind it. `rigsem run --max-time <DURATION>` or the
config default `defaults.max_run_s` (seconds, `0` = no limit; the flag wins, `--max-time 0`
switches a configured limit off for one job) bounds the run:

- Durations are `90` (seconds), `45s`, `30m`, `2h`, `1d`, fractions (`1.5h`) and sums
  (`1h30m`).
- The clock starts when the job is admitted (the child has started), not when it was queued.
  Waiting in the queue has no limit.
- At the limit rigsem stops the whole tree through `Job::kill_tree`:
  - Linux and macOS: SIGTERM to the root, its descendants and the earlier members that are still
    alive (found by parent PID as in `sample`; signals are sent per PID, oldest first, because
    the child stays in rigsem's process group and has no group of its own). rigsem then waits up
    to 5 s (a constant, no config key) for that tree to exit, scanning every 50 ms; every process
    signalled once stays a victim, so a child reparented after its parent exited is still found.
    Whatever is left, including processes started during the grace period, gets SIGKILL,
    repeated until none is left. A job that handles SIGTERM can clean up; one that exits quickly
    ends the stop early.
  - Windows: `TerminateJobObject` at once (plus a terminate of descendants that left the job
    object, see above), with no grace period. Windows has no reliable graceful signal for a
    console job: the job shares rigsem's console and has no process group of its own (so that
    Ctrl+C reaches it), so a generated Ctrl+C or Ctrl+Break event would also hit every other
    process on that console, such as the user's terminal and rigsem's caller.
  - Other systems (the stub): the root process is killed; its children are not reached.
- Known limits:
  - Linux and macOS: a process that fully detaches from the job (double fork plus `setsid`, so it
    is reparented to init or a subreaper before any sample saw it) is in neither the parent-PID
    tree nor the earlier members. It is not found and keeps running, and rigsem still reports the
    job as stopped. This holds also with `linux.systemd_scope = true`: the scope still holds such
    a process, but rigsem does not kill through the scope (`cgroup.kill`, `KillUnit`) yet.
    Windows job objects do not have this gap: without breakaway (the default) no process can
    leave the job, however it detaches. With breakaway allowed, a descendant that left the job is
    found only by the parent-PID tracking above, with the same gap.
  - If rigsem itself is killed (for example by an agent's own tool timeout), the limit goes with
    it and the job keeps running.
  - The run time includes the stop: `wall_ms` of a stopped run is the limit plus the time the
    tree took to exit (at most the 5 s grace period plus the SIGKILL rounds on Linux and macOS).
- rigsem prints `rigsem: <kind> hit the max run time 30m, stopped` (also with `--quiet`), adds it
  as an event, prints the summary line as `rigsem: stopped <kind> in ...`, and exits **124**,
  the exit code of coreutils `timeout`, whatever the job's own code was.
- The run is stored with `timed_out: true` and exit code 124. The planner leaves it out like an
  unmeasured run: what a stuck job used says nothing about what the work needs.
  `rigsem history` marks it `timed out` (JSON: `"timed_out": true`).
- With a Windows runaway limit also configured, at most one stop reason is reported: the one
  that fired first. `kill_tree` reads the job's completion port before it ends the job and stops
  reading it afterwards, so a limit hit already queued wins (exit 125, `limit_hit` set,
  `timed_out` false), and nothing the dying tree reports later counts as a limit hit (exit 124,
  `timed_out` true, no `limit_hit`).

The ledger is opened per operation or kept open; either is fine, but never hold a write
transaction while sleeping.

## Nested runs

A `rigsem run` started by a program that already runs inside a job (a test script that calls
`rigsem run`, a build script, a hook-wrapped `pytest` that wraps its own heavy steps) must not
ask for a second reservation. On a full machine the inner job would queue behind capacity held by
its own parent, which waits for it: a deadlock; on a free machine it would at least be charged
twice.

- The outer run gives its job `RIGSEM_JOB=<pid>:<start time>:<ticket id>:<kind>` (its own
  process, its running ticket and kind) through `LaunchOptions::env`; rigsem's own environment
  is not changed. Nothing is set when the run has no ticket (fail open).
- The ledger decides, `RIGSEM_JOB` is only a hint. Before planning, an inner `rigsem run` reads
  the tickets; when none is running it is not nested. Otherwise:
  1. **Ancestry.** It walks its own parent chain, nearest first (`platform::ancestors`: `/proc`
     on Linux, libproc on macOS, one Toolhelp snapshot on Windows). The first ancestor that owns
     a running ticket, with the same PID and start time, is the parent job, whatever
     `RIGSEM_JOB` says or whether it is set at all. A child of job A that carries the variable
     of an unrelated job B therefore runs under A, never under B. The walk ends at a parent that
     is unknown or has exited, whose start time no longer matches (PID reuse), on Windows at a
     parent created after its child (Windows keeps a dead parent's PID, which may be reused), and
     after `MAX_ANCESTORS` (64) steps.
  2. **Reparented runs.** When no ancestor owns a running ticket, the inner run may have been
     reparented away from its job: a double fork (`( rigsem run … & )`), `setsid -f rigsem run
     …`, an intermediate process that exited (Windows), or a chain deeper than 64 steps. Then
     `RIGSEM_JOB` is trusted when it parses, its owner's start time is known (not 0), the owner
     is alive with that start time, and the ledger has that ticket running with that owner.
  3. Anything else is not a parent job and the run reserves like any other: no variable,
     garbage, an owner that is dead or whose PID now belongs to another process, a ticket that
     is waiting or gone, no ledger, or an unsupported system (no ancestry; `is_alive` cannot
     confirm another process).
- Rule 2 trusts any process that carries a live job's variable, including one that copied it
  on purpose. That is accepted: rigsem coordinates cooperating programs of one user and cannot
  stop a program that bypasses it anyway; the variable is only honoured while that job runs, and
  the work is then charged to it. Rule 1 makes sure inheritance never moves a run from its real
  job to another one.
- A trusted inner run prints `rigsem: inside job <kind>, running inline under its reservation`
  (the kind from the ledger), starts the program as a plain child (`platform::plain_command`)
  with inherited stdio and environment plus `RIGSEM_JOB` of the parent job, and exits with its
  exit code (128 + signal on Unix). Ctrl+C behaves as in a normal run: rigsem calls
  `ignore_ctrl_c`, and the child gets the default SIGINT action back on macOS and Linux (an
  ignored signal survives `exec`) and receives the console event on Windows (the handler routine
  is not inherited). It takes no ticket, takes no lock, changes no priorities (the job's are
  inherited) and records no history row: the outer run's measurement already includes this
  work, and a second row would count it twice and teach the inner kind a plan that is not its
  own. `--kind`, `--ram`, `--dedupe` and the other flags are ignored (`queue.dedupe` too). Program not found is still exit 127.
- The hook (`rigsem hook pretooluse`) stays silent when the tool call itself runs inside a job
  (same rules), so it does not wrap a command that the parent job already covers. It checks only
  when `RIGSEM_JOB` is set, so a tool call outside any job does not open the ledger.

## Commands

All read commands accept `--json`. Text output is compact (agents read it).

- `rigsem run [--kind K] [--ram SIZE] [--vram SIZE] [--cpu N] [--gpu none|light|heavy]
  [--override] [--session S] [--quiet] [--allow-breakaway] [--max-time DURATION] [--dedupe]
  [--focus|--no-focus] [--keep-awake|--no-keep-awake] -- <program> [args...]`.
  `--allow-breakaway` (Windows, ignored elsewhere) allows breakaway for this job only (see
  Job::spawn). `--max-time` bounds the run time (see "Maximum run time"). `--dedupe` shares
  one run between identical concurrent jobs (see Dedupe).
  `--focus` (Windows, ignored elsewhere) turns `windows.background_windows` (on by default) off
  for this job: its `STARTUPINFO` carries no show-window hint. `--no-focus` forces it on; the
  last of the two wins (see Job::spawn).
  `--keep-awake` / `--no-keep-awake` (macOS, ignored elsewhere) force the power assertion on or
  off for this job (see Keep awake).
- `rigsem status [--json]`: capacity line, running jobs (id, kind, age, reserved vs used, pid),
  waiting jobs (id, kind, waited, reasons), last 5 warnings. Example:
  ```
  rigsem: RAM 14.2 GB free of 31.6 (reserved 6.0) | VRAM 9.8 GB free of 15.9 (reserved 4.0) | CPU 8/12 reserved | heavy GPU 1/1
  running  #12 cargo:build       2m31s  RAM 2.1/2.4 GB  CPU 4  pid 1234
  waiting  #13 python:train.py   1m02s  VRAM: needs 8.0 GB, 5.1 GB free
  ```
  When nothing runs: `rigsem: idle | RAM 20.1 GB free of 31.6 | VRAM 14.2 GB free of 15.9 | CPU 12 threads`.
- `rigsem plan [run flags] -- <program> [args]`: kind, plan, source, and whether it would start
  now (with reasons), without running anything.
- `rigsem history [KIND] [--json]`: kinds with run counts; with KIND, its recent runs and the
  current plan. Runs the planner leaves out are marked `unmeasured` (JSON: `"unmeasured": true`);
  when rigsem stopped them at their maximum run time, `timed out` (JSON: `"timed_out": true`); when
  a runaway limit stopped them, `stopped (memory limit)` or `stopped (processes limit)` (JSON:
  `"limit_hit": "memory"` or `"processes"`). A run carries at most one of these marks.
- `rigsem forget KIND`: delete a kind's history.
- `rigsem doctor [--json]`: platform checks plus config path, db path writable, config valid,
  `rigsem` on PATH.
- `rigsem config path|show|init`: `init` writes the commented default config if none exists.
- `rigsem hook pretooluse|context`: Claude Code hook entry points (stdin JSON → stdout JSON).
- `rigsem --version`.

## Claude Code hook

Installed by the plugin (`hooks/hooks.json`). Verified 2026-11-28 with Claude Code: a PreToolUse
command hook can return `permissionDecision: "allow"` with `updatedInput` (the whole
`tool_input` with `command` replaced) and the tool runs the rewritten command; `additionalContext`
reaches the model. Hook input carries `session_id`, `tool_name`, `tool_input.command`, `cwd`,
`permission_mode`.

`rigsem hook pretooluse`:

- Ignore anything but `tool_name` `Bash` (if `hook.wrap_bash`) and `PowerShell` (if
  `hook.wrap_powershell`).
- Do nothing on systems other than Windows, macOS and Linux (no working `rigsem run` there).
- Do nothing when the hook itself runs inside a rigsem job (see "Nested runs").
- Do nothing if a simple command of the line runs `rigsem` itself (program file stem `rigsem`,
  also inside `bash -c` and similar wrappers; a path such as `C:\work\rigsem` elsewhere in the
  line does not count), the command matches `hook.ignore_patterns`, or it is not
  heavy. `is_heavy`: split the command into simple commands on `&&`, `||`, `;`, `|`, newlines
  (respecting quotes; the body of a here-document is input and is skipped, unless a shell word
  appears on its line, as in `bash <<EOF`, `cat <<EOF | sh` or `ssh host sh -s <<EOF`), strip
  leading `VAR=value` assignments and wrapper commands with their options (`sudo -u bob`,
  `time -p`, `env -i`, `nice -n 5`, `timeout 600`, `ionice -c3`, `taskset -c 0-3`, `stdbuf -oL`,
  `caffeinate -i`, `xargs -P4`), and test each pattern anchored at the start (`^(?:pattern)`)
  case-insensitively. For `cargo`, `npm`, `pnpm`, `yarn`, `bun`, `go`, `docker`, `podman`, `make`, `git` and `gradle` a second text without the global options before the subcommand is tested too (with their values, a cargo `+toolchain`, yarn's `workspace <name>` and the options of `docker compose`), so `pnpm --filter web build` matches `pnpm\s+build` while `npm --prefix build install` does not.
- Kind = `derive_kind_from_shell(command)`.
- Permission mode: rewriting with `allow` would skip the user's prompt for the whole command line
  (e.g. `cargo build && rm -rf x`). So the hook rewrites only when `permission_mode` is
  `bypassPermissions`. In every other mode it returns only `additionalContext` suggesting
  `rigsem run --kind <kind> -- <command>` and leaves the call and its permission flow untouched.
- Bash rewrite: `rigsem run --kind '<kind>' [--session '<session_id>'] -- "$BASH" -c ' <command>'`
  with single quotes escaped as `'\''`. The leading space stops Git Bash (MSYS) from converting a
  script that starts with `/` or `name=/path` into a Windows path. (`$BASH` is Git Bash's own path; the MSYS layer converts
  it to a Windows path for rigsem. Plain `bash` could resolve to WSL's bash.exe.) The job object
  allows no breakaway by default, so everything the script runs, `sh` shims such as pnpm's
  included, stays in the job and is measured (see Job::spawn).
- On macOS and Linux the Bash tool may run zsh, where `$BASH` is unset, so the shell word is
  `"${BASH:-$([ -n "${ZSH_VERSION-}" ] && echo zsh || echo sh)}"`: bash when the tool runs bash, zsh
  when it runs zsh, `sh` otherwise. The script is the same single-quoted `' <command>'`. Shell
  functions and aliases of the outer shell are not visible inside it, as on Windows.
- PowerShell rewrite: `& rigsem run --kind '<kind>' [--session '<id>'] -- (Get-Process -Id $PID).Path
  -NoProfile -NonInteractive -Command '<runner>'`, where the runner is
  `. ([scriptblock]::Create([Text.Encoding]::Unicode.GetString([Convert]::FromBase64String('<b64>')) +
  [char]10 + '$rigsemOk = $?')); if ($rigsemOk) { exit 0 } elseif ($LASTEXITCODE) { exit $LASTEXITCODE }
  else { exit 1 }` (single quotes doubled inside the outer single-quoted string; `<b64>` is the
  base64 of the UTF-16LE command). The outer argument contains no double quotes, so Windows
  PowerShell 5.1 and PowerShell 7 pass it to rigsem identically. Not `-EncodedCommand`: it makes
  PowerShell write CLIXML error records to a redirected stderr. Exit code: `exit N` in the
  script wins; otherwise 0 when the last statement succeeded, else the native exit code when a
  program failed (plain `-Command` would report 1), else 1. `$?` is captured inside the script
  because it does not survive the scriptblock call.
- A rewritten command longer than 30000 characters is not used (Windows command lines end at
  32767): the hook returns nothing and the call runs unchanged.
- Output: `{"hookSpecificOutput":{"hookEventName":"PreToolUse","permissionDecision":"allow",
  "updatedInput":{...original tool_input with command replaced...},"additionalContext":"rigsem:
  this command runs through rigsem (kind <kind>); it may wait in the queue while the PC is busy."}}`.
  Return `allow` only when rewriting (an unchanged call gets no output, so normal permission
  rules apply).
- Known limitation: the wrapped command runs in a child shell, so a `cd` inside it does not
  change the agent's working directory for later commands.

`rigsem hook context` (SessionStart, SubagentStart; only if `hook.session_context`): print
`{"hookSpecificOutput":{"hookEventName":"<event from input>","additionalContext":"<line>"}}`
with one line under 300 characters, e.g. `rigsem: heavy commands run through "rigsem run" (see the
rigsem skill). Now: 2 running, 1 waiting; RAM 12.3 GB free, VRAM 9.8 GB free.`

Both entry points: any error → print nothing, exit 0. This includes argument errors: when
parsing fails and the first argument is `hook` (for example a newer plugin calls a subcommand an
older exe lacks), rigsem exits 0 silently, because exit 2 from a PreToolUse hook blocks the tool
call. Target run time under 30 ms.

## Out of scope for 0.1

Other operating systems (the stub fails open: `rigsem run` runs the job as a plain child process
without a reservation, prints one warning line and exits with the child's code), an MCP server, killing or throttling beyond the limits the user asks for, GPU clock
or power control, multi-GPU reservations (one adapter is managed), a GUI. Runaway limits exist for Windows only; Linux
(cgroup `memory.max`, `pids.max`) and macOS are follow-ups.
