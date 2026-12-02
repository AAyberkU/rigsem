//! `rigsem run`: plan, queue, start, measure, release, record.
//! See docs/DESIGN.md "Run lifecycle".

use crate::config::{Config, MacosQos, Paths, SamplingConfig};
use crate::format::{dur, gb, now_ms, truncate};
use crate::ledger::{AdmitOutcome, DedupeEnqueue, Event, Ledger, NewTicket, Original, OriginalState, TicketId, TicketState};
use crate::platform::{self, Job, LIMIT_EXIT_CODE, LaunchOptions, Probe};
use crate::types::{
    Declared, GpuClass, JobSample, LimitKind, LiveUsage, Plan, ProcId, Resources, RunRecord, SystemSnapshot,
};
use crate::{dedupe, format, nested, planner, shell};
use anyhow::Result;
use std::ffi::OsString;
use std::time::{Duration, Instant};

/// The wrapper reports live usage to the ledger this often.
const UPDATE_EVERY_MS: u64 = 2000;
/// CPU use may burst this far above the reservation before it counts as overuse.
const CPU_BURST_FACTOR: f64 = 1.5;
/// Memory overuse smaller than this (MiB) is noise, not worth a warning.
const WARN_SLACK_MB: u64 = 64;
/// Ticket command lines are cut to this many characters.
const MAX_COMMAND_CHARS: usize = 200;
/// How long to wait for the root to be reaped after its tree was stopped.
const REAP_WAIT: Duration = Duration::from_secs(5);
/// Lower bound for configured intervals, so a zero in the config cannot spin a core.
const MIN_INTERVAL_MS: u64 = 50;
/// Waits before the memory-only samples of a job's first moments (cumulative 50, 150, 350 and
/// 750 ms), as long as they come before the first full sample at `sampling.interval_ms`.
/// Without them a job shorter than the interval is only sampled after its exit, when its
/// processes are gone, and its run is learned as 0 MB.
const EARLY_SAMPLES_MS: [u64; 4] = [50, 100, 200, 400];

/// `--dedupe`: how long ledger calls may keep failing with a lock error (another process held
/// the write lock past the busy timeout) before a duplicate gives up and runs the job itself.
/// Without it a long lock would make every duplicate run the expensive job in parallel.
const DEDUPE_BUSY_CAP: Duration = Duration::from_secs(60);

#[derive(Debug, Clone, Default)]
pub struct RunArgs {
    pub kind: Option<String>,
    pub declared: Declared,
    /// Label of the caller (e.g. a Claude Code session id); stored on the ticket.
    pub session: Option<String>,
    /// No summary line at the end.
    pub quiet: bool,
    /// Windows: let the job's programs start children outside its job object (also on with
    /// `windows.allow_breakaway`).
    pub allow_breakaway: bool,
    /// macOS: scheduling of the job; overrides `macos.qos` for this job when set.
    pub qos: Option<MacosQos>,
    /// macOS: hold a power assertion while the job runs. `None` = `macos.keep_awake` (on by
    /// default); `Some(_)` = `--keep-awake` / `--no-keep-awake`, which wins over the config.
    pub keep_awake: Option<bool>,
    /// Windows: start the job's windows minimised without taking focus. `None` = use
    /// `windows.background_windows` (on by default), `Some(true)` = `--no-focus`,
    /// `Some(false)` = `--focus`.
    pub background_windows: Option<bool>,
    /// Share a run with an identical job that is queued or running (also on with
    /// `queue.dedupe`). See `follow_duplicate`.
    pub dedupe: bool,
    /// Stop the job after this many seconds of running (not of queueing); `None` = use
    /// `defaults.max_run_s`, `Some(0)` = no limit even when the config sets one.
    pub max_time_s: Option<u64>,
    pub program: OsString,
    pub args: Vec<OsString>,
}

/// Exit code of a job rigsem stopped at its maximum run time (the same as coreutils `timeout`).
pub const EXIT_TIMED_OUT: i32 = 124;

/// How long the job may run: the flag, else the config default; 0 = no limit.
fn run_limit_s(a: &RunArgs, cfg: &Config) -> Option<u64> {
    Some(a.max_time_s.unwrap_or(cfg.defaults.max_run_s)).filter(|s| *s > 0)
}

/// Run a job to completion and return the exit code rigsem itself should exit with
/// (the job's exit code; 1 when the job could not start; 124 when it was stopped at its
/// maximum run time).
pub fn run(a: RunArgs) -> Result<i32> {
    let paths = Paths::resolve()?;
    let cfg = load_config(&paths);
    let program_name = a.program.to_string_lossy().into_owned();
    let Some(program) = platform::resolve_program(&program_name) else {
        eprintln!("rigsem: error: program not found: {program_name}");
        return Ok(127);
    };
    // Inside a running job: no second reservation, the parent already holds one.
    if let Some(parent) = nested::current(&paths) {
        return run_inline(&parent, &program, &a);
    }
    let args: Vec<String> = a.args.iter().map(|s| s.to_string_lossy().into_owned()).collect();
    let kind = match &a.kind {
        Some(k) => planner::normalize_kind(k),
        None => planner::derive_kind(&program_name, &args),
    };

    let mut lease = Lease::open(&paths);
    let history = lease.history(&kind, cfg.history.window);
    let plan = planner::plan(&kind, &a.declared, &history, &cfg);
    if plan.resources.vram_mb > 0 {
        let limit = platform::gpu_working_set_limit_mb();
        if let Some(w) = format::vram_limit_warning(&kind, plan.resources.vram_mb, limit) {
            eprintln!("{w}");
        }
    }
    let ticket = NewTicket {
        owner: platform::current_process(),
        kind: kind.clone(),
        command: display_command(&program_name, &args),
        request: plan.resources,
        session: a.session.clone(),
    };

    if cfg.queue.dedupe || a.dedupe {
        // With the flag the user asked for it, so say why a job cannot be shared; with the
        // config key alone, run normally and quietly.
        if let Some(key) = dedupe_key(&kind, &a, a.dedupe)
            && let Some(code) = follow_duplicate(&mut lease, &ticket, &key, &cfg)
        {
            return Ok(code);
        }
    }

    let enqueued = Instant::now();
    let gpu_present = match acquire(&mut lease, &ticket, &cfg) {
        Ok(Admission { waited, gpu_present, idle_short }) => {
            let after = dur(millis(enqueued.elapsed()));
            match idle_short {
                Some(short) => {
                    eprintln!(
                        "rigsem: started {kind} after {after} although {short} (memory held by programs outside rigsem)"
                    );
                }
                None if waited => eprintln!("rigsem: started {kind} after {after}"),
                None => {}
            }
            gpu_present
        }
        Err(e) => {
            eprintln!("rigsem: warning: {e:#}; running {kind} without a reservation");
            lease.release();
            None
        }
    };
    let waited_ms = millis(enqueued.elapsed());
    let gpu_present = gpu_present.unwrap_or_else(listed_gpu);

    // Every process of the job knows which job it is inside (see `nested`). Passed to the child
    // only: rigsem's own environment stays untouched (other threads may read it).
    let env = lease
        .ticket
        .map(|id| nested::ParentJob { owner: platform::current_process(), ticket: id, kind: kind.clone() }.env());
    platform::ignore_ctrl_c();
    // Held until the job ends; every return below drops it, and the kernel drops it if we die.
    // Not for an inline nested run (the parent's assertion covers it) or a dedupe duplicate that
    // only waits: both returned above.
    let awake = hold_awake(&a, &cfg, &kind);
    let opts = LaunchOptions {
        reserve_threads: cfg.cpu.reserve_threads,
        systemd_scope: cfg.linux.scope_weights(),
        allow_breakaway: a.allow_breakaway || cfg.windows.allow_breakaway,
        background_qos: a.qos.unwrap_or(cfg.macos.qos) == MacosQos::Background,
        background_windows: a.background_windows.unwrap_or(cfg.windows.background_windows),
        memory_limit_mb: cfg.windows.memory_limit_mb(plan.resources.ram_mb),
        active_process_limit: cfg.windows.process_limit(),
        env: env.into_iter().collect(),
        ..LaunchOptions::default()
    };
    let mut job = match Job::spawn(&program, &a.args, &opts) {
        Ok(job) => job,
        Err(e) => {
            lease.release();
            // The platform's error already starts with "cannot start <program>".
            eprintln!("rigsem: error: {e:#}");
            return Ok(1);
        }
    };
    let started = Instant::now();
    let root = job.root();
    lease.update(&[root], &LiveUsage::default());

    let limit_s = run_limit_s(&a, &cfg);
    let limit = limit_s.map(Duration::from_secs);
    let (code, meter, warner, timed_out) = match monitor(&mut job, &mut lease, &plan, &cfg, gpu_present, started, limit) {
        Ok(done) => done,
        Err(e) => {
            lease.release();
            eprintln!("rigsem: error: lost track of {kind} (pid {}): {e:#}; it may still be running", root.pid);
            return Ok(1);
        }
    };
    // The job is over (also after a max-run-time stop): let the Mac sleep again.
    if let Some(awake) = awake {
        awake.release();
    }
    let wall_ms = millis(started.elapsed()).max(1);
    let managed = lease.ticket.is_some();

    // At most one stop reason: the one that fired first. A runaway limit that fired before the
    // deadline is still read by `kill_tree`, which stops watching for limits once it ends the job,
    // so a limit hit reported here always came first (see platform/windows/job.rs).
    let limit_hit = job.limit_hit();
    let timed_out = timed_out && limit_hit.is_none();
    let code = if limit_hit.is_some() {
        LIMIT_EXIT_CODE
    } else if timed_out {
        EXIT_TIMED_OUT
    } else {
        code
    };
    // Duplicates get the code this run exits with (124 or 125 for a stopped job), before the
    // ticket goes.
    lease.publish_result(code);
    lease.release();
    // The messages are facts the caller needs, so `--quiet` does not hide them.
    let stop_message = match limit_hit {
        Some(hit) => Some(limit_message(hit, &kind, &cfg, plan.resources.ram_mb)),
        None if timed_out => {
            Some(format!("{kind} hit the max run time {}, stopped", format::limit(limit_s.unwrap_or_default())))
        }
        None => None,
    };
    if let Some(message) = &stop_message {
        eprintln!("rigsem: {message}");
        lease.event(&kind, message);
    }
    let record = RunRecord { limit_hit, timed_out, ..run_record(&plan, &meter, &warner, &cfg, wall_ms, waited_ms, code) };
    lease.record(&record);
    if !a.quiet && cfg.output.summary {
        eprintln!("{}", summary(&record, &plan, managed));
    }
    // A warning, so `--quiet` does not hide it. Not for a run rigsem stopped: the stop message
    // already says why it is not learned from.
    if let Some(message) = unmeasured_warning(&record).filter(|_| stop_message.is_none()) {
        eprintln!("rigsem: warning: {message}");
        lease.event(&kind, &message);
    }
    Ok(code)
}

/// The power assertion for this job, when asked for. Fail open: one warning, the job runs anyway.
fn hold_awake(a: &RunArgs, cfg: &Config, kind: &str) -> Option<platform::KeepAwake> {
    if !cfg.macos.wants_keep_awake(a.keep_awake) {
        return None;
    }
    platform::KeepAwake::acquire(kind)
        .map_err(|e| eprintln!("rigsem: warning: cannot keep the Mac awake: {e:#}; running {kind} anyway"))
        .ok()
}

/// The line printed when rigsem stopped a job at an opt-in runaway limit (`windows.*`).
fn limit_message(hit: LimitKind, kind: &str, cfg: &Config, reserved_mb: u64) -> String {
    let w = &cfg.windows;
    match hit {
        LimitKind::Memory => {
            let limit = w.memory_limit_mb(reserved_mb).unwrap_or(0);
            let (basis, knob) = if w.memory_limit_max_mb > 0 && limit == w.memory_limit_max_mb {
                ("windows.memory_limit_max_mb".to_string(), "windows.memory_limit_max_mb")
            } else if limit == w.memory_limit_min_mb && (reserved_mb as f64 * w.memory_limit_factor) < limit as f64 {
                ("windows.memory_limit_min_mb".to_string(), "windows.memory_limit_min_mb")
            } else {
                (format!("reservation {} GB x {}", gb(reserved_mb), w.memory_limit_factor), "windows.memory_limit_factor")
            };
            format!(
                "stopped {kind}: its processes reached the job memory limit of {} GB ({basis}); raise {knob} (0 turns it off)",
                gb(limit)
            )
        }
        LimitKind::Processes => format!(
            "stopped {kind}: more than {} processes were active in the job; raise windows.active_process_limit (0 turns it off)",
            w.active_process_limit
        ),
    }
}

/// A run inside a running job: start the program as a plain child of this process, under the
/// parent's reservation. No ticket, no lock, no history row (the parent's measurement already
/// covers this work), no priority changes (the job's own are inherited). Exit code passes through.
/// Ctrl+C reaches the child as in a normal run: rigsem survives it and reports the child's exit.
fn run_inline(parent: &nested::ParentJob, program: &std::path::Path, a: &RunArgs) -> Result<i32> {
    eprintln!("rigsem: inside job {}, running inline under its reservation", parent.kind);
    platform::ignore_ctrl_c();
    let (key, value) = parent.env();
    let status = match platform::plain_command(program, &a.args).env(key, value).status() {
        Ok(s) => s,
        Err(e) => {
            eprintln!("rigsem: error: cannot start {}: {e}", a.program.to_string_lossy());
            return Ok(1);
        }
    };
    Ok(exit_code(status))
}

/// The exit code of a finished child; a signal death is 128 + the signal, like a shell reports it.
fn exit_code(status: std::process::ExitStatus) -> i32 {
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        if let Some(sig) = status.signal() {
            return 128 + sig;
        }
    }
    status.code().unwrap_or(1)
}

/// The warning for a run the planner will not learn from (`planner::measured_almost_nothing`).
fn unmeasured_warning(r: &RunRecord) -> Option<String> {
    planner::measured_almost_nothing(r).then(|| {
        format!("{} measured almost nothing in {}; not learned (its work may run outside the job)", r.kind, dur(r.wall_ms))
    })
}

fn load_config(paths: &Paths) -> Config {
    Config::load(&paths.config_file).unwrap_or_else(|e| {
        eprintln!("rigsem: warning: {e:#}; using defaults");
        Config::default()
    })
}

/// The waits of `EARLY_SAMPLES_MS` that end before `interval`.
fn early_waits(interval: Duration) -> impl Iterator<Item = Duration> {
    let interval = millis(interval);
    EARLY_SAMPLES_MS
        .into_iter()
        .scan(0, |sum, d| {
            *sum += d;
            Some((d, *sum))
        })
        .take_while(move |&(_, sum)| sum < interval)
        .map(|(d, _)| Duration::from_millis(d))
}

fn millis(d: Duration) -> u64 {
    u64::try_from(d.as_millis()).unwrap_or(u64::MAX)
}

/// The command line shown in `rigsem status`: the script of a shell wrapper, else argv.
fn display_command(program: &str, args: &[String]) -> String {
    let words: Vec<String> = std::iter::once(program.to_string()).chain(args.iter().cloned()).collect();
    let text = shell::shell_script(&words).unwrap_or_else(|| words.join(" "));
    truncate(text.trim(), MAX_COMMAND_CHARS)
}

/// The ledger connection and this job's ticket. Dropping it releases the ticket, so every
/// early return gives the lease back.
struct Lease {
    ledger: Option<Ledger>,
    ticket: Option<TicketId>,
    /// The ticket carries a dedupe key, so duplicates wait for this job's exit code.
    shared: bool,
}

impl Lease {
    /// Fail open: without a ledger the job still runs, just without a reservation.
    fn open(paths: &Paths) -> Lease {
        let ledger = Ledger::open(&paths.db_file)
            .map_err(|e| eprintln!("rigsem: warning: ledger unavailable ({e:#}); running without a reservation"))
            .ok();
        Lease { ledger, ticket: None, shared: false }
    }

    fn history(&self, kind: &str, window: u32) -> Vec<RunRecord> {
        let Some(ledger) = &self.ledger else { return Vec::new() };
        ledger.runs_for_kind(kind, window).unwrap_or_else(|e| {
            eprintln!("rigsem: warning: cannot read history: {e:#}");
            Vec::new()
        })
    }

    fn update(&mut self, procs: &[ProcId], usage: &LiveUsage) {
        if let (Some(ledger), Some(id)) = (self.ledger.as_mut(), self.ticket) {
            // Live usage is advisory; a failed update is retried on the next tick.
            let _ = ledger.update_running(id, procs, usage);
        }
    }

    fn event(&mut self, kind: &str, message: &str) {
        if let Some(ledger) = self.ledger.as_mut() {
            let e = Event { at_ms: now_ms(), kind: kind.to_string(), ticket: self.ticket, message: message.to_string() };
            let _ = ledger.add_event(&e);
        }
    }

    fn record(&mut self, r: &RunRecord) {
        if let Some(ledger) = self.ledger.as_mut()
            && let Err(e) = ledger.record_run(r)
        {
            eprintln!("rigsem: warning: cannot record the run: {e:#}");
        }
    }

    /// Leave the exit code for the duplicates of a `--dedupe` job, before the ticket goes. A
    /// locked ledger is retried (`DEDUPE_BUSY_CAP`): the duplicates would otherwise run again.
    fn publish_result(&mut self, code: i32) {
        let (true, Some(ledger), Some(id)) = (self.shared, self.ledger.as_mut(), self.ticket) else { return };
        let mut busy = BusyRetry::new(DEDUPE_BUSY_CAP);
        loop {
            match ledger.record_dedupe_result(id, code, now_ms()) {
                Ok(()) => return,
                Err(e) if busy.retry(&e) => std::thread::sleep(Duration::from_millis(250)),
                Err(e) => {
                    // The duplicates then run the job themselves.
                    eprintln!("rigsem: warning: cannot share the result of ticket #{id}: {e:#}");
                    return;
                }
            }
        }
    }

    fn release(&mut self) {
        if let (Some(ledger), Some(id)) = (self.ledger.as_mut(), self.ticket.take())
            && let Err(e) = ledger.release(id)
        {
            eprintln!("rigsem: warning: cannot release ticket #{id}: {e:#}");
        }
    }
}

impl Drop for Lease {
    fn drop(&mut self) {
        self.release();
    }
}

struct Admission {
    /// The job had to wait at least once.
    waited: bool,
    /// Whether the job's GPU is sampled (`gpu_present`), when known.
    gpu_present: Option<bool>,
    /// Started by the idle rule although real free memory was short, e.g.
    /// "only 3.1 GB RAM is free".
    idle_short: Option<String>,
}

/// Enqueue the ticket and poll until the ledger admits it. Any error is returned so the
/// caller can fail open. No transaction is held while sleeping: each call is its own.
fn acquire(lease: &mut Lease, t: &NewTicket, cfg: &Config) -> Result<Admission> {
    let Lease { ledger, ticket, .. } = lease;
    let Some(ledger) = ledger.as_mut() else {
        return Ok(Admission { waited: false, gpu_present: None, idle_short: None });
    };
    // A `--dedupe` job was enqueued by `follow_duplicate` already.
    let id = match *ticket {
        Some(id) => id,
        None => ledger.enqueue(t)?,
    };
    *ticket = Some(id);
    let mut probe = Probe::new(cfg)?;
    let defer_for_games = cfg.gpu.defer_for_games && t.request.gpu == GpuClass::Heavy;
    let poll = Duration::from_millis(cfg.queue.poll_ms.max(MIN_INTERVAL_MS));
    let notify_every = Duration::from_secs(cfg.queue.notify_every_s);
    let start = Instant::now();
    let mut last_note: Option<Instant> = None;
    loop {
        let snap = probe.snapshot()?;
        let game = if defer_for_games { probe.detect_game(&rigsem_pids(ledger)?)? } else { None };
        match ledger.try_admit(id, &snap, game.as_deref(), cfg, now_ms(), &platform::is_alive)? {
            AdmitOutcome::Admitted => {
                let gpu_present = Some(gpu_present(&snap, LISTED_GPU_COUNTS, listed_gpu));
                return Ok(Admission { waited: last_note.is_some(), gpu_present, idle_short: None });
            }
            AdmitOutcome::AdmittedIdle { short } => {
                let gpu_present = Some(gpu_present(&snap, LISTED_GPU_COUNTS, listed_gpu));
                return Ok(Admission { waited: last_note.is_some(), gpu_present, idle_short: Some(short) });
            }
            AdmitOutcome::Waiting(info) => {
                let reasons =
                    if info.reasons.is_empty() { "waiting for capacity".to_string() } else { info.reasons.join("; ") };
                match last_note {
                    None => {
                        eprintln!(
                            "rigsem: queued {} (position {} of {}): {reasons}",
                            t.kind, info.position, info.waiting_total
                        );
                        last_note = Some(Instant::now());
                    }
                    Some(at) if !notify_every.is_zero() && at.elapsed() >= notify_every => {
                        eprintln!("rigsem: still waiting ({}): {reasons}", dur(millis(start.elapsed())));
                        last_note = Some(Instant::now());
                    }
                    Some(_) => {}
                }
            }
        }
        std::thread::sleep(poll);
    }
}

/// Linux leaves a sleeping NVIDIA dGPU out of the snapshot until it wakes (its memory size is
/// unknown until then), and a job that starts GPU work wakes it. Windows and macOS put every GPU
/// they list in the snapshot.
const LISTED_GPU_COUNTS: bool = cfg!(target_os = "linux");

fn listed_gpu() -> bool {
    platform::list_gpus().is_ok_and(|g| !g.is_empty())
}

/// Whether the job's GPU is sampled: the snapshot shows a GPU, or, with `listed_counts` (Linux),
/// `listed()` finds one that the snapshot left out.
fn gpu_present(snap: &SystemSnapshot, listed_counts: bool, listed: impl FnOnce() -> bool) -> bool {
    snap.gpu.is_some() || (listed_counts && listed())
}

/// The dedupe key of this job, or None when it cannot be shared. `say` prints why (one line).
fn dedupe_key(kind: &str, a: &RunArgs, say: bool) -> Option<String> {
    let cwd = std::env::current_dir().ok()?;
    let key: Result<String, dedupe::NoShare> = (|| {
        // Lossy text could make two different jobs look alike, so non-Unicode jobs never share.
        let words: Option<Vec<String>> =
            std::iter::once(&a.program).chain(&a.args).map(|w| w.to_str().map(str::to_string)).collect();
        let words = words.ok_or(dedupe::NoShare::NotUnicode)?;
        let tree = dedupe::tree_identity(&cwd)?;
        // One directory reached through another spelling (letter case, an 8.3 short name, a
        // junction or symlink) gives one key. Without it the key is only more conservative.
        let dir = std::fs::canonicalize(&cwd).unwrap_or_else(|_| cwd.clone());
        let dir = dir.to_str().ok_or(dedupe::NoShare::NotUnicode)?;
        Ok(dedupe::job_key(kind, &words[0], &words[1..], dir, &tree))
    })();
    match key {
        Ok(key) => Some(key),
        Err(why) => {
            if say {
                eprintln!("rigsem: dedupe off, running normally: {}", why.reason());
            }
            None
        }
    }
}

/// Counts how long ledger calls have failed in a row with a lock error (`Ledger::is_busy`).
struct BusyRetry {
    since: Option<Instant>,
    cap: Duration,
}

impl BusyRetry {
    fn new(cap: Duration) -> BusyRetry {
        BusyRetry { since: None, cap }
    }

    /// Retry after this error? Only a lock error, and only until such errors have lasted `cap`.
    fn retry(&mut self, e: &anyhow::Error) -> bool {
        if !Ledger::is_busy(e) {
            return false;
        }
        self.since.get_or_insert_with(Instant::now).elapsed() < self.cap
    }

    /// A call succeeded: the next lock error starts a new count.
    fn ok(&mut self) {
        self.since = None;
    }
}

/// `--dedupe`: enqueue this job under its key, or, when an identical job is already queued or
/// running, wait for it and return its exit code (the caller then exits with it). None means
/// run the job here: the ticket is enqueued, or the ledger failed and the normal path decides.
/// A locked ledger is retried for up to `DEDUPE_BUSY_CAP` before that.
fn follow_duplicate(lease: &mut Lease, t: &NewTicket, key: &str, cfg: &Config) -> Option<i32> {
    let poll = Duration::from_millis(cfg.queue.poll_ms.max(MIN_INTERVAL_MS));
    let notify_every = Duration::from_secs(cfg.queue.notify_every_s);
    let mut busy = BusyRetry::new(DEDUPE_BUSY_CAP);
    loop {
        let ledger = lease.ledger.as_mut()?;
        let original = match ledger.enqueue_or_find(t, key, now_ms(), &platform::is_alive) {
            Err(e) if busy.retry(&e) => {
                std::thread::sleep(poll);
                continue;
            }
            Err(e) => {
                eprintln!("rigsem: warning: dedupe unavailable ({e:#}); running {} normally", t.kind);
                return None;
            }
            Ok(DedupeEnqueue::Enqueued(id)) => {
                lease.ticket = Some(id);
                lease.shared = true;
                return None;
            }
            Ok(DedupeEnqueue::Duplicate(original)) => original,
        };
        busy.ok();
        eprintln!("{}", duplicate_notice(&original, now_ms()));
        let start = Instant::now();
        let mut last_note = start;
        loop {
            match ledger.original_state(original.ticket, &platform::is_alive) {
                Ok(OriginalState::Pending) => busy.ok(),
                Ok(OriginalState::Finished(code)) => {
                    eprintln!(
                        "rigsem: same job finished (exit {code}) after {}; its output went to the first caller",
                        dur(millis(start.elapsed()))
                    );
                    return Some(code);
                }
                Ok(OriginalState::Lost) => {
                    eprintln!("rigsem: same job ended without a result; running {} here", t.kind);
                    break;
                }
                Err(e) if busy.retry(&e) => {}
                Err(e) => {
                    eprintln!("rigsem: warning: cannot follow the same job ({e:#}); running {} here", t.kind);
                    return None;
                }
            }
            if !notify_every.is_zero() && last_note.elapsed() >= notify_every {
                eprintln!("rigsem: still waiting ({}) for the same job", dur(millis(start.elapsed())));
                last_note = Instant::now();
            }
            std::thread::sleep(poll);
        }
    }
}

/// `rigsem: same job already running (pid 1234, started 2m10s ago), waiting for its result`.
fn duplicate_notice(o: &Original, now_ms: i64) -> String {
    let (state, verb) = match o.state {
        TicketState::Running => ("running", "started"),
        TicketState::Waiting => ("queued", "queued"),
    };
    let ago = dur(u64::try_from(now_ms.saturating_sub(o.since_ms)).unwrap_or(0));
    format!("rigsem: same job already {state} (pid {}, {verb} {ago} ago), waiting for its result", o.owner.pid)
}

/// PIDs of running rigsem jobs and their wrappers (never counted as games).
fn rigsem_pids(ledger: &Ledger) -> Result<Vec<u32>> {
    let tickets = ledger.tickets()?;
    Ok(tickets
        .iter()
        .filter(|t| t.state == TicketState::Running)
        .flat_map(|t| std::iter::once(t.owner.pid).chain(t.job_procs.iter().map(|p| p.pid)))
        .collect())
}

/// Wait for the job, sampling it on every timeout. Returns the exit code and the measurements.
fn monitor(
    job: &mut Job,
    lease: &mut Lease,
    plan: &Plan,
    cfg: &Config,
    gpu_present: bool,
    started: Instant,
    limit: Option<Duration>,
) -> Result<(i32, Meter, Warner, bool)> {
    let interval = Duration::from_millis(cfg.sampling.interval_ms.max(MIN_INTERVAL_MS));
    let gpu_every = cfg.sampling.gpu_interval_ms;
    let root = job.root();
    let mut meter = Meter::default();
    let mut warner = Warner::default();
    let mut last_gpu: Option<u64> = None;
    let mut last_update = 0;
    let mut timed_out = false;
    let mut early = early_waits(interval);
    // The first full sample still comes at `interval` after the start: the early waits are
    // taken off the first full wait.
    let mut full_wait = interval.saturating_sub(early_waits(interval).sum());
    let code = loop {
        let early_wait = early.next();
        let base = early_wait.unwrap_or(full_wait);
        // Wake exactly when the limit is reached, not at the next sampling tick.
        let wait = limit.map_or(base, |l| base.min(l.saturating_sub(started.elapsed())));
        if let Some(code) = job.wait_timeout(wait)? {
            break code;
        }
        if limit.is_some_and(|l| started.elapsed() >= l) {
            timed_out = true;
            break stop_tree(job, &plan.kind);
        }
        if early_wait.is_some() {
            // Memory only: CPU and GPU windows this short would be noise.
            if let Ok(sample) = job.sample(false) {
                meter.add_memory(&sample);
            }
            continue;
        }
        full_wait = interval;
        let t = millis(started.elapsed());
        let with_gpu = gpu_present && last_gpu.is_none_or(|g| t.saturating_sub(g) >= gpu_every);
        let Ok(sample) = job.sample(with_gpu) else { continue };
        if with_gpu {
            last_gpu = Some(t);
        }
        meter.add(&sample, t, with_gpu);
        warn(&mut warner, &meter, plan, cfg, lease);
        if t.saturating_sub(last_update) >= UPDATE_EVERY_MS {
            lease.update(&with_root(root, &sample.procs), &meter.live());
            last_update = t;
        }
    };
    // Job accounting keeps the CPU time and peak commit of exited processes.
    if let Ok(sample) = job.sample(false) {
        meter.add(&sample, millis(started.elapsed()), false);
        warn(&mut warner, &meter, plan, cfg, lease);
    }
    Ok((code, meter, warner, timed_out))
}

/// Stop the whole process tree of a job that reached its maximum run time (Linux and macOS:
/// SIGTERM, a grace period, then SIGKILL; Windows: at once). Returns the exit code the root
/// left with (the caller reports 124 either way).
fn stop_tree(job: &mut Job, kind: &str) -> i32 {
    if let Err(e) = job.kill_tree() {
        eprintln!("rigsem: warning: cannot stop {kind} completely: {e:#}; parts of it may still be running");
    }
    // Reaps the root; a few seconds are plenty once the tree is gone.
    job.wait_timeout(REAP_WAIT).ok().flatten().unwrap_or(EXIT_TIMED_OUT)
}

fn warn(warner: &mut Warner, meter: &Meter, plan: &Plan, cfg: &Config, lease: &mut Lease) {
    for w in warner.check(meter, &plan.resources, &plan.kind, &cfg.sampling) {
        if w.overuse {
            eprintln!("rigsem: warning: {} (no action taken; recorded for next time)", w.message);
        } else {
            eprintln!("rigsem: warning: {}", w.message);
        }
        lease.event(&plan.kind, &w.message);
    }
}

/// The root first, then the other members, without duplicates.
fn with_root(root: ProcId, procs: &[ProcId]) -> Vec<ProcId> {
    std::iter::once(root).chain(procs.iter().copied().filter(|p| *p != root)).collect()
}

/// Peaks and averages of a job's samples. Times are ms since the job started.
#[derive(Debug, Default)]
struct Meter {
    cur_ram_mb: u64,
    cur_vram_mb: u64,
    peak_ram_mb: u64,
    peak_commit_mb: u64,
    peak_vram_mb: u64,
    peak_shared_mb: u64,
    cpu_time_ms: u64,
    /// (time, cpu time) at the end of the last window.
    last_cpu: (u64, u64),
    window_cores: f32,
    peak_cores: f32,
    gpu_util: f32,
    /// Σ utilisation × ms, and the ms covered, for the time-weighted mean.
    gpu_weighted: f64,
    gpu_ms: u64,
    last_gpu_t: u64,
    /// A GPU sample could not read the job's GPU memory (its VRAM 0 was not a measurement).
    vram_unmeasured: bool,
}

impl Meter {
    /// Only the memory of a sample (the early samples of a job).
    fn add_memory(&mut self, s: &JobSample) {
        self.cur_ram_mb = s.working_set_mb;
        self.peak_ram_mb = self.peak_ram_mb.max(s.working_set_mb);
        self.peak_commit_mb = self.peak_commit_mb.max(s.peak_commit_mb);
    }

    fn add(&mut self, s: &JobSample, t_ms: u64, with_gpu: bool) {
        self.cur_ram_mb = s.working_set_mb;
        self.peak_ram_mb = self.peak_ram_mb.max(s.working_set_mb);
        self.peak_commit_mb = self.peak_commit_mb.max(s.peak_commit_mb);
        let (t0, c0) = self.last_cpu;
        if t_ms > t0 {
            let cores = s.cpu_time_ms.saturating_sub(c0) as f32 / (t_ms - t0) as f32;
            self.window_cores = cores;
            self.peak_cores = self.peak_cores.max(cores);
            self.last_cpu = (t_ms, s.cpu_time_ms.max(c0));
        }
        self.cpu_time_ms = self.cpu_time_ms.max(s.cpu_time_ms);
        if with_gpu {
            self.cur_vram_mb = s.vram_dedicated_mb;
            self.peak_vram_mb = self.peak_vram_mb.max(s.vram_dedicated_mb);
            self.peak_shared_mb = self.peak_shared_mb.max(s.vram_shared_mb);
            self.vram_unmeasured |= s.vram_unmeasured;
            if s.gpu_asleep {
                // A sleeping GPU (Linux laptop dGPU): not measured yet. The first measurement once
                // it wakes covers only the time from here, so it is weighted from here, not from
                // the start of the job.
                self.last_gpu_t = t_ms;
            } else if s.gpu_util_percent.is_finite() {
                // NaN = the platform cannot measure this job's GPU load now: leave the mean alone;
                // the next finite value covers the time since the last one.
                let dt = t_ms.saturating_sub(self.last_gpu_t);
                self.gpu_weighted += f64::from(s.gpu_util_percent) * dt as f64;
                self.gpu_ms += dt;
                self.gpu_util = s.gpu_util_percent;
                self.last_gpu_t = t_ms;
            }
        }
    }

    fn avg_gpu_util(&self) -> f32 {
        if self.gpu_ms == 0 { 0.0 } else { (self.gpu_weighted / self.gpu_ms as f64) as f32 }
    }

    fn avg_cores(&self, wall_ms: u64) -> f32 {
        self.cpu_time_ms as f32 / wall_ms.max(1) as f32
    }

    fn live(&self) -> LiveUsage {
        LiveUsage {
            ram_mb: self.cur_ram_mb,
            vram_mb: self.cur_vram_mb,
            cpu_cores: self.window_cores,
            gpu_util_percent: self.gpu_util,
        }
    }
}

struct Warning {
    message: String,
    /// Overuse of a reservation (as opposed to a spill notice).
    overuse: bool,
}

/// Remembers which warnings were already given (each at most once per run).
#[derive(Debug, Default)]
struct Warner {
    ram: bool,
    vram: bool,
    cpu: bool,
    spill: bool,
}

impl Warner {
    fn check(&mut self, m: &Meter, r: &Resources, kind: &str, s: &SamplingConfig) -> Vec<Warning> {
        let tol = 1.0 + s.warn_tolerance_percent.max(0.0) / 100.0;
        let mut out = Vec::new();
        if !self.ram && exceeds(m.peak_ram_mb, r.ram_mb, tol) {
            self.ram = true;
            let message = format!("{kind} uses {} GB RAM, reserved {} GB", gb(m.peak_ram_mb), gb(r.ram_mb));
            out.push(Warning { message, overuse: true });
        }
        if !self.vram && exceeds(m.peak_vram_mb, r.vram_mb, tol) {
            self.vram = true;
            let message = format!("{kind} uses {} GB VRAM, reserved {} GB", gb(m.peak_vram_mb), gb(r.vram_mb));
            out.push(Warning { message, overuse: true });
        }
        if !self.cpu && f64::from(m.window_cores) > f64::from(r.cpu_threads) * CPU_BURST_FACTOR * tol {
            self.cpu = true;
            let message = format!("{kind} uses {:.1} CPU cores, reserved {}", m.window_cores, r.cpu_threads);
            out.push(Warning { message, overuse: true });
        }
        if !self.spill && m.peak_shared_mb > s.spill_warn_mb {
            self.spill = true;
            let message = format!("{kind} spilled {} GB of VRAM into system RAM (runs slower)", gb(m.peak_shared_mb));
            out.push(Warning { message, overuse: false });
        }
        out
    }

    fn overuse(&self) -> bool {
        self.ram || self.vram || self.cpu
    }
}

fn exceeds(used_mb: u64, reserved_mb: u64, tolerance: f64) -> bool {
    used_mb as f64 > reserved_mb as f64 * tolerance && used_mb > reserved_mb + WARN_SLACK_MB
}

fn run_record(plan: &Plan, m: &Meter, w: &Warner, cfg: &Config, wall_ms: u64, waited_ms: u64, code: i32) -> RunRecord {
    let avg_gpu_util = m.avg_gpu_util();
    RunRecord {
        kind: plan.kind.clone(),
        finished_at_ms: now_ms(),
        wall_ms,
        waited_ms,
        exit_code: Some(code),
        planned: plan.resources,
        plan_source: plan.source,
        peak_ram_mb: m.peak_ram_mb,
        peak_commit_mb: m.peak_commit_mb,
        avg_cores: m.avg_cores(wall_ms),
        peak_cores: m.peak_cores,
        peak_vram_mb: m.peak_vram_mb,
        peak_vram_shared_mb: m.peak_shared_mb,
        avg_gpu_util,
        gpu_heavy: m.gpu_ms > 0 && avg_gpu_util >= cfg.gpu.heavy_threshold_percent,
        // Only finite GPU samples add to gpu_ms (see Meter::add).
        gpu_measured: m.gpu_ms > 0,
        vram_measured: !m.vram_unmeasured,
        overuse: w.overuse(),
        limit_hit: None,
        timed_out: false,
    }
}

/// `rigsem: done cargo:build in 42s (exit 0): RAM 2.3 GB, CPU 5.1 cores, VRAM 1.2 GB, GPU 71% heavy;
/// reserved RAM 2.0 GB, CPU 4, VRAM 2.0 GB (from history, 3 runs)`
fn summary(r: &RunRecord, plan: &Plan, managed: bool) -> String {
    let code = r.exit_code.map_or_else(|| "?".to_string(), |c| c.to_string());
    let mut s = format!(
        "rigsem: {} {} in {} (exit {code}): RAM {} GB, CPU {:.1} cores",
        if r.timed_out || r.limit_hit.is_some() { "stopped" } else { "done" },
        r.kind,
        dur(r.wall_ms),
        gb(r.peak_ram_mb),
        r.avg_cores
    );
    if r.peak_vram_mb > 0 {
        s.push_str(&format!(", VRAM {} GB", gb(r.peak_vram_mb)));
    }
    if r.avg_gpu_util >= 0.5 {
        s.push_str(&format!(", GPU {:.0}%{}", r.avg_gpu_util, if r.gpu_heavy { " heavy" } else { "" }));
    }
    if managed {
        s.push_str(&format!("; reserved {} ({})", format::resources(&plan.resources), format::source(plan)));
    } else {
        s.push_str("; ran without a reservation");
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::PlanSource;

    fn sample(cpu_ms: u64, ws: u64, vram: u64, shared: u64, util: f32) -> JobSample {
        JobSample {
            procs: Vec::new(),
            cpu_time_ms: cpu_ms,
            working_set_mb: ws,
            peak_commit_mb: ws + 10,
            vram_dedicated_mb: vram,
            vram_shared_mb: shared,
            gpu_util_percent: util,
            vram_unmeasured: false,
            gpu_asleep: false,
        }
    }

    /// Tester note on #13: a ledger locked longer than the busy timeout made a duplicate give up
    /// and run the expensive job in parallel. It must wait the lock out and share the result.
    #[test]
    fn a_duplicate_waits_out_a_locked_ledger() {
        let dir = std::env::temp_dir().join(format!("rigsem-runner-busy-{}-{}", std::process::id(), now_ms()));
        let db = dir.join("rigsem.db");
        let ticket = NewTicket {
            owner: platform::current_process(),
            kind: "k".into(),
            command: "c".into(),
            request: Resources::default(),
            session: None,
        };
        let mut original = Ledger::open(&db).unwrap();
        let DedupeEnqueue::Enqueued(id) = original.enqueue_or_find(&ticket, "key", now_ms(), &platform::is_alive).unwrap()
        else {
            panic!("the first caller must enqueue");
        };
        let mut lease = Lease { ledger: Some(Ledger::open(&db).unwrap()), ticket: None, shared: false };

        // Another process holds the write lock past the busy timeout (5 s); later the original ends.
        let (locked, is_locked) = std::sync::mpsc::channel();
        let path = db.clone();
        let holder = std::thread::spawn(move || {
            let conn = rusqlite::Connection::open(&path).unwrap();
            conn.execute_batch("BEGIN IMMEDIATE").unwrap();
            locked.send(()).unwrap();
            std::thread::sleep(Duration::from_secs(7));
            conn.execute_batch("COMMIT").unwrap();
            // Let the duplicate find the original before it ends.
            std::thread::sleep(Duration::from_secs(1));
            original.record_dedupe_result(id, 7, now_ms()).unwrap();
            original.release(id).unwrap();
        });
        is_locked.recv().unwrap();
        let mut cfg = Config::default();
        cfg.queue.poll_ms = 50;
        let got = follow_duplicate(&mut lease, &ticket, "key", &cfg);
        holder.join().unwrap();
        assert_eq!(got, Some(7), "the duplicate shares the original's exit code");
        assert_eq!(lease.ticket, None, "the duplicate enqueued nothing");
        drop(lease);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn busy_retry_is_bounded_and_only_for_lock_errors() {
        let busy = || {
            let e = rusqlite::Error::SqliteFailure(rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_BUSY), None);
            anyhow::Error::new(e).context("cannot lock the ledger for writing")
        };
        let mut retry = BusyRetry::new(Duration::from_secs(60));
        assert!(retry.retry(&busy()));
        assert!(!retry.retry(&anyhow::anyhow!("no such table: tickets")), "other errors fail open at once");
        let mut expired = BusyRetry::new(Duration::ZERO);
        assert!(!expired.retry(&busy()), "past the cap the duplicate runs the job itself");
        expired.ok();
        assert!(expired.since.is_none());
    }

    #[test]
    fn duplicate_notice_names_the_original() {
        let owner = ProcId { pid: 1234, start_time: 1 };
        let running = Original { ticket: 5, owner, state: TicketState::Running, since_ms: 1_000_000 };
        assert_eq!(
            duplicate_notice(&running, 1_130_000),
            "rigsem: same job already running (pid 1234, started 2m10s ago), waiting for its result"
        );
        let waiting = Original { state: TicketState::Waiting, ..running };
        assert_eq!(
            duplicate_notice(&waiting, 1_042_000),
            "rigsem: same job already queued (pid 1234, queued 42s ago), waiting for its result"
        );
        // A clock that went backwards never prints a huge number.
        assert_eq!(
            duplicate_notice(&running, 0),
            "rigsem: same job already running (pid 1234, started 0.0s ago), waiting for its result"
        );
    }

    fn plan(r: Resources) -> Plan {
        Plan { kind: "k".into(), resources: r, source: PlanSource::History, runs_used: 3 }
    }

    #[test]
    fn unmeasured_vram_is_recorded_as_unmeasured() {
        let p = plan(Resources { ram_mb: 1024, vram_mb: 2048, cpu_threads: 1, gpu: GpuClass::Heavy });
        let unread = JobSample { vram_unmeasured: true, ..sample(0, 100, 0, 0, f32::NAN) };
        let mut m = Meter::default();
        // A sample without GPU reading says nothing about VRAM either way.
        m.add(&unread, 1000, false);
        m.add(&sample(0, 100, 300, 0, 10.0), 2000, true);
        assert!(run_record(&p, &m, &Warner::default(), &Config::default(), 2000, 0, 0).vram_measured);
        m.add(&unread, 3000, true);
        let rec = run_record(&p, &m, &Warner::default(), &Config::default(), 3000, 0, 0);
        assert!(!rec.vram_measured);
        assert_eq!(rec.peak_vram_mb, 300);
    }

    #[test]
    fn run_limit_prefers_the_flag_and_zero_means_none() {
        let mut cfg = Config::default();
        let with = |max_time_s| RunArgs { max_time_s, ..RunArgs::default() };
        assert_eq!(run_limit_s(&with(None), &cfg), None);
        assert_eq!(run_limit_s(&with(Some(1800)), &cfg), Some(1800));
        cfg.defaults.max_run_s = 600;
        assert_eq!(run_limit_s(&with(None), &cfg), Some(600));
        assert_eq!(run_limit_s(&with(Some(1800)), &cfg), Some(1800));
        // `--max-time 0` switches a configured limit off for this job.
        assert_eq!(run_limit_s(&with(Some(0)), &cfg), None);
    }

    #[test]
    fn timed_out_summary_says_stopped() {
        let p = plan(Resources::default());
        let mut rec = run_record(&p, &Meter::default(), &Warner::default(), &Config::default(), 2_000, 0, EXIT_TIMED_OUT);
        rec.timed_out = true;
        assert!(summary(&rec, &p, true).starts_with("rigsem: stopped k in 2.0s (exit 124)"), "{}", summary(&rec, &p, true));
        let mut rec = run_record(&p, &Meter::default(), &Warner::default(), &Config::default(), 2_000, 0, LIMIT_EXIT_CODE);
        rec.limit_hit = Some(LimitKind::Memory);
        assert!(summary(&rec, &p, true).starts_with("rigsem: stopped k in 2.0s (exit 125)"), "{}", summary(&rec, &p, true));
    }

    #[test]
    fn unmeasured_gpu_samples_leave_the_mean_alone() {
        let mut m = Meter::default();
        m.add(&sample(0, 100, 0, 0, f32::NAN), 1000, true);
        assert_eq!((m.gpu_ms, m.avg_gpu_util()), (0, 0.0));
        m.add(&sample(0, 100, 0, 0, 50.0), 3000, true);
        assert_eq!((m.gpu_ms, m.avg_gpu_util()), (3000, 50.0));
    }

    #[test]
    fn a_sleeping_gpu_is_measured_from_when_it_wakes() {
        let asleep = JobSample { gpu_asleep: true, ..sample(0, 100, 0, 0, f32::NAN) };
        let mut m = Meter::default();
        m.add(&asleep, 2000, true);
        m.add(&asleep, 4000, true);
        assert_eq!((m.gpu_ms, m.avg_gpu_util()), (0, 0.0));
        // Awake at 6000 ms: 80% over the 2000 ms since the last check, not over the whole 6000 ms.
        m.add(&sample(0, 100, 1500, 0, 80.0), 6000, true);
        assert_eq!((m.gpu_ms, m.avg_gpu_util(), m.peak_vram_mb), (2000, 80.0, 1500));
        // A CPU-only sample in between does not move the GPU clock.
        m.add(&sample(0, 100, 0, 0, 0.0), 7000, false);
        // Asleep again after it was awake is a measured 0% (see the Linux tracker).
        m.add(&sample(0, 100, 0, 0, 0.0), 8000, true);
        assert_eq!(m.gpu_ms, 4000);
        assert!((m.avg_gpu_util() - 40.0).abs() < 1e-4);
        let p = plan(Resources { ram_mb: 1024, cpu_threads: 1, gpu: GpuClass::Heavy, ..Resources::default() });
        assert!(run_record(&p, &m, &Warner::default(), &Config::default(), 8000, 0, 0).gpu_measured);

        // A GPU that never wakes during the job leaves its GPU use unmeasured.
        let mut never = Meter::default();
        never.add(&asleep, 2000, true);
        never.add(&asleep, 60_000, true);
        let rec = run_record(&p, &never, &Warner::default(), &Config::default(), 61_000, 0, 0);
        assert!(!rec.gpu_measured && !rec.gpu_heavy);
        assert_eq!(rec.avg_gpu_util, 0.0);
    }

    #[test]
    fn a_gpu_awake_without_a_value_then_asleep_stays_unmeasured() {
        // What the Linux tracker gives when the GPU wakes but NVML has no value, then sleeps again.
        let awake_nan = sample(0, 100, 0, 0, f32::NAN);
        let asleep = JobSample { gpu_asleep: true, ..sample(0, 100, 0, 0, f32::NAN) };
        let p = plan(Resources { ram_mb: 1024, cpu_threads: 1, gpu: GpuClass::Heavy, ..Resources::default() });
        let mut m = Meter::default();
        m.add(&asleep, 2000, true);
        m.add(&awake_nan, 4000, true);
        m.add(&awake_nan, 30_000, true);
        m.add(&asleep, 32_000, true);
        m.add(&asleep, 61_000, true);
        let rec = run_record(&p, &m, &Warner::default(), &Config::default(), 61_000, 0, 0);
        assert!(!rec.gpu_measured, "the heavy class is kept, not learned as 0 %");
        // After a measurement: the unknown stretch is dropped, not averaged in as 0 %.
        let mut m = Meter::default();
        m.add(&sample(0, 100, 900, 0, 90.0), 2000, true);
        m.add(&awake_nan, 20_000, true);
        m.add(&asleep, 22_000, true);
        m.add(&sample(0, 100, 900, 0, 90.0), 24_000, true);
        assert_eq!((m.gpu_ms, m.avg_gpu_util()), (4000, 90.0));
    }

    #[test]
    fn a_gpu_left_out_of_the_snapshot_is_sampled_on_linux_only() {
        let snap = |gpu: bool| SystemSnapshot {
            ram_total_mb: 16_000,
            ram_available_mb: 8000,
            logical_cpus: 8,
            gpu: gpu.then(|| crate::types::GpuSnapshot {
                info: crate::types::GpuInfo {
                    name: "g".into(),
                    adapter_id: "a".into(),
                    dedicated_total_mb: 8188,
                    integrated: false,
                },
                dedicated_used_mb: 0,
            }),
            power: Default::default(),
        };
        let unasked = || -> bool { panic!("list_gpus is not needed") };
        assert!(gpu_present(&snap(true), true, unasked));
        assert!(gpu_present(&snap(true), false, unasked));
        // Linux: a sleeping NVIDIA dGPU is listed but not in the snapshot.
        assert!(gpu_present(&snap(false), true, || true));
        assert!(!gpu_present(&snap(false), true, || false));
        // Windows and macOS: the snapshot decides, as before.
        assert!(!gpu_present(&snap(false), false, unasked));
        assert_eq!(LISTED_GPU_COUNTS, cfg!(target_os = "linux"));
    }

    #[test]
    fn early_samples_come_before_the_first_full_one() {
        let ms = |i: u64| early_waits(Duration::from_millis(i)).map(millis).collect::<Vec<_>>();
        assert_eq!(ms(1000), [50, 100, 200, 400]);
        assert_eq!(ms(300), [50, 100]);
        assert_eq!(ms(50), Vec::<u64>::new());
        // What is left of the interval for the first full wait.
        let left = |i: u64| millis(Duration::from_millis(i).saturating_sub(early_waits(Duration::from_millis(i)).sum()));
        assert_eq!((left(1000), left(300), left(50)), (250, 150, 50));
    }

    #[test]
    fn early_samples_only_count_memory() {
        let mut m = Meter::default();
        m.add_memory(&sample(900, 700, 600, 0, 99.0));
        assert_eq!((m.peak_ram_mb, m.cur_ram_mb, m.peak_commit_mb), (700, 700, 710));
        assert_eq!((m.cpu_time_ms, m.window_cores, m.peak_cores, m.peak_vram_mb, m.gpu_ms), (0, 0.0, 0.0, 0, 0));
        // The job then exits: the sample after its exit sees no live process, the peak stays.
        m.add(&sample(950, 0, 0, 0, 0.0), 400, false);
        assert_eq!((m.peak_ram_mb, m.cur_ram_mb, m.cpu_time_ms), (700, 0, 950));
    }

    #[test]
    fn meter_tracks_peaks_cores_and_gpu_mean() {
        let mut m = Meter::default();
        m.add(&sample(2000, 100, 0, 0, 0.0), 1000, false);
        assert_eq!(m.window_cores, 2.0);
        m.add(&sample(2500, 300, 500, 10, 90.0), 2000, true);
        assert_eq!(m.window_cores, 0.5);
        m.add(&sample(6500, 200, 900, 400, 10.0), 3000, true);
        assert_eq!(m.window_cores, 4.0);
        assert_eq!(m.peak_cores, 4.0);
        assert_eq!((m.peak_ram_mb, m.cur_ram_mb, m.peak_commit_mb), (300, 200, 310));
        assert_eq!((m.peak_vram_mb, m.peak_shared_mb, m.cur_vram_mb), (900, 400, 900));
        // 90% for the first 2000 ms, 10% for the next 1000 ms.
        assert!((m.avg_gpu_util() - (90.0 * 2.0 + 10.0) / 3.0).abs() < 1e-4);
        assert_eq!(m.avg_cores(3250), 2.0);
        let live = m.live();
        assert_eq!((live.ram_mb, live.vram_mb, live.cpu_cores, live.gpu_util_percent), (200, 900, 4.0, 10.0));
        // A sample at the same instant does not divide by zero.
        m.add(&sample(7000, 0, 0, 0, 0.0), 3000, false);
        assert_eq!(m.window_cores, 4.0);
        assert_eq!(m.cpu_time_ms, 7000);
        assert_eq!(Meter::default().avg_gpu_util(), 0.0);
    }

    #[test]
    fn warnings_fire_once_per_resource() {
        let r = Resources { ram_mb: 1024, vram_mb: 1024, cpu_threads: 2, gpu: GpuClass::Heavy };
        let s = SamplingConfig::default();
        let mut w = Warner::default();
        let mut m = Meter { peak_ram_mb: 1100, peak_vram_mb: 1100, window_cores: 3.2, ..Meter::default() };
        assert!(w.check(&m, &r, "k", &s).is_empty(), "within the 10% tolerance and CPU burst factor");
        m.peak_ram_mb = 6246;
        m.window_cores = 3.4;
        m.peak_shared_mb = 921;
        let got: Vec<String> = w.check(&m, &r, "k", &s).into_iter().map(|w| w.message).collect();
        assert_eq!(
            got,
            [
                "k uses 6.1 GB RAM, reserved 1.0 GB",
                "k uses 3.4 CPU cores, reserved 2",
                "k spilled 0.9 GB of VRAM into system RAM (runs slower)"
            ]
        );
        assert!(w.overuse());
        m.peak_vram_mb = 4096;
        let again: Vec<String> = w.check(&m, &r, "k", &s).into_iter().map(|w| w.message).collect();
        assert_eq!(again, ["k uses 4.0 GB VRAM, reserved 1.0 GB"]);
        assert!(w.check(&m, &r, "k", &s).is_empty());
    }

    #[test]
    fn tiny_overuse_is_noise() {
        assert!(!exceeds(40, 0, 1.1));
        assert!(exceeds(100, 0, 1.1));
        assert!(!exceeds(1100, 1024, 1.1));
        assert!(exceeds(1300, 1024, 1.1));
        let mut w = Warner::default();
        let spill = Meter { peak_shared_mb: 256, ..Meter::default() };
        let r = Resources { cpu_threads: 1, ram_mb: 1024, ..Resources::default() };
        assert!(w.check(&spill, &r, "k", &SamplingConfig::default()).is_empty());
        assert!(!w.overuse());
    }

    #[test]
    fn records_and_summaries() {
        let r = Resources { ram_mb: 2048, vram_mb: 2048, cpu_threads: 4, gpu: GpuClass::Heavy };
        let p = plan(r);
        let m = Meter {
            peak_ram_mb: 2355,
            peak_vram_mb: 1229,
            cpu_time_ms: 214_200,
            gpu_weighted: 71.0 * 42_000.0,
            gpu_ms: 42_000,
            ..Meter::default()
        };
        let rec = run_record(&p, &m, &Warner::default(), &Config::default(), 42_000, 5, 0);
        assert!(rec.gpu_heavy);
        assert!(rec.gpu_measured);
        assert!(!rec.overuse);
        assert_eq!(rec.waited_ms, 5);
        assert_eq!(
            summary(&rec, &p, true),
            "rigsem: done k in 42s (exit 0): RAM 2.3 GB, CPU 5.1 cores, VRAM 1.2 GB, GPU 71% heavy; \
             reserved RAM 2.0 GB, CPU 4, VRAM 2.0 GB, GPU heavy (from history, 3 runs)"
        );

        let cpu_only = Meter { peak_ram_mb: 512, cpu_time_ms: 500, ..Meter::default() };
        let p =
            Plan { source: PlanSource::Default, ..plan(Resources { ram_mb: 1024, cpu_threads: 1, ..Resources::default() }) };
        let rec = run_record(&p, &cpu_only, &Warner::default(), &Config::default(), 1000, 0, 3);
        assert!(!rec.gpu_heavy);
        // No GPU sample was taken, so the GPU class is not learned from this run.
        assert!(!rec.gpu_measured);
        assert_eq!(
            summary(&rec, &p, true),
            "rigsem: done k in 1.0s (exit 3): RAM 0.5 GB, CPU 0.5 cores; reserved RAM 1.0 GB, CPU 1 (default)"
        );
        assert_eq!(
            summary(&rec, &p, false),
            "rigsem: done k in 1.0s (exit 3): RAM 0.5 GB, CPU 0.5 cores; ran without a reservation"
        );
    }

    #[test]
    fn unmeasured_runs_warn() {
        let p = plan(Resources { ram_mb: 64, cpu_threads: 1, ..Resources::default() });
        // 7m53s with only an idle Git Bash root measured.
        let idle = Meter { peak_ram_mb: 10, peak_commit_mb: 11, cpu_time_ms: 40, ..Meter::default() };
        let rec = run_record(&p, &idle, &Warner::default(), &Config::default(), 473_000, 0, 0);
        assert_eq!(
            unmeasured_warning(&rec).as_deref(),
            Some("k measured almost nothing in 7m53s; not learned (its work may run outside the job)")
        );
        let short = run_record(&p, &idle, &Warner::default(), &Config::default(), 59_000, 0, 0);
        assert_eq!(unmeasured_warning(&short), None);
        let busy = Meter { cpu_time_ms: 400_000, ..idle };
        let rec = run_record(&p, &busy, &Warner::default(), &Config::default(), 473_000, 0, 0);
        assert_eq!(unmeasured_warning(&rec), None);
    }

    #[test]
    fn limit_hits_are_explained() {
        let mut cfg = Config::default();
        cfg.windows.memory_limit_factor = 4.0;
        cfg.windows.active_process_limit = 50;
        assert_eq!(
            limit_message(LimitKind::Memory, "npm:install", &cfg, 2048),
            "stopped npm:install: its processes reached the job memory limit of 8.0 GB (reservation 2.0 GB x 4); \
             raise windows.memory_limit_factor (0 turns it off)"
        );
        // The floor decides for a small reservation.
        assert_eq!(
            limit_message(LimitKind::Memory, "k", &cfg, 100),
            "stopped k: its processes reached the job memory limit of 2.0 GB (windows.memory_limit_min_mb); \
             raise windows.memory_limit_min_mb (0 turns it off)"
        );
        // The absolute cap decides when it is the lower one.
        cfg.windows.memory_limit_max_mb = 4096;
        assert_eq!(
            limit_message(LimitKind::Memory, "k", &cfg, 2048),
            "stopped k: its processes reached the job memory limit of 4.0 GB (windows.memory_limit_max_mb); \
             raise windows.memory_limit_max_mb (0 turns it off)"
        );
        assert_eq!(
            limit_message(LimitKind::Processes, "k", &cfg, 2048),
            "stopped k: more than 50 processes were active in the job; raise windows.active_process_limit (0 turns it off)"
        );
    }

    #[test]
    fn display_commands() {
        let s = |v: &[&str]| v.iter().map(|x| x.to_string()).collect::<Vec<_>>();
        assert_eq!(display_command("cargo", &s(&["build", "--release"])), "cargo build --release");
        assert_eq!(display_command("C:\\Git\\bin\\bash.exe", &s(&["-c", "cd x && make"])), "cd x && make");
        assert_eq!(display_command("x", &s(&[&"a".repeat(300)])).chars().count(), MAX_COMMAND_CHARS);
    }

    #[test]
    fn root_comes_first() {
        let p = |pid| ProcId { pid, start_time: 1 };
        assert_eq!(with_root(p(1), &[p(3), p(1), p(2)]), [p(1), p(3), p(2)]);
        assert_eq!(with_root(p(1), &[]), [p(1)]);
    }
}
