//! Ledger tests on real SQLite files under the system temp directory.

use super::*;
use crate::types::{GpuClass, GpuInfo, GpuSnapshot, PlanSource};
use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Barrier};

const GB: u64 = 1024;
const NOW: i64 = 1_800_000_000_000;

/// A unique directory under the temp dir, removed on drop.
struct TempDb {
    dir: PathBuf,
}

impl TempDb {
    fn new() -> TempDb {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let unique =
            format!("rigsem-ledger-test-{}-{}-{}", std::process::id(), now_ms(), NEXT.fetch_add(1, Ordering::Relaxed));
        TempDb { dir: std::env::temp_dir().join(unique) }
    }

    /// Nested on purpose: `open` must create missing parents.
    fn path(&self) -> PathBuf {
        self.dir.join("nested").join("rigsem.db")
    }

    fn open(&self) -> Ledger {
        Ledger::open(&self.path()).expect("open ledger")
    }
}

impl Drop for TempDb {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn proc(pid: u32) -> ProcId {
    ProcId { pid, start_time: 133_000_000_000_000_000 + u64::from(pid) }
}

fn new_ticket(pid: u32, kind: &str, request: Resources) -> NewTicket {
    NewTicket { owner: proc(pid), kind: kind.into(), command: format!("{kind} --flag"), request, session: None }
}

/// Enqueue at the fixed test time, so the starvation rule only fires where a test wants it.
fn push(ledger: &mut Ledger, t: NewTicket) -> TicketId {
    ledger.enqueue_at(&t, NOW).expect("enqueue")
}

fn res(ram: u64, vram: u64, cpu: u32, gpu: GpuClass) -> Resources {
    Resources { ram_mb: ram, vram_mb: vram, cpu_threads: cpu, gpu }
}

/// 10 GB RAM, 16 threads, 10 GB discrete GPU, all free.
fn snap() -> SystemSnapshot {
    SystemSnapshot {
        ram_total_mb: 10 * GB,
        ram_available_mb: 10 * GB,
        logical_cpus: 16,
        gpu: Some(GpuSnapshot {
            info: GpuInfo {
                name: "Test GPU".into(),
                adapter_id: "luid_0x00000000_0x00000001".into(),
                dedicated_total_mb: 10 * GB,
                integrated: false,
            },
            dedicated_used_mb: 0,
        }),
        power: Default::default(),
    }
}

fn all_alive(_: &ProcId) -> bool {
    true
}

fn admit(ledger: &mut Ledger, id: TicketId) -> AdmitOutcome {
    ledger.try_admit(id, &snap(), None, &Config::default(), NOW, &all_alive).expect("try_admit")
}

fn record(kind: &str, finished_at_ms: i64) -> RunRecord {
    RunRecord {
        kind: kind.into(),
        finished_at_ms,
        wall_ms: 42_000,
        waited_ms: 1_000,
        exit_code: Some(0),
        planned: res(2 * GB, GB, 4, GpuClass::Light),
        plan_source: PlanSource::History,
        peak_ram_mb: 2300,
        peak_commit_mb: 2500,
        avg_cores: 5.1,
        peak_cores: 7.5,
        peak_vram_mb: 1200,
        peak_vram_shared_mb: 0,
        avg_gpu_util: 71.0,
        gpu_heavy: true,
        gpu_measured: true,
        vram_measured: true,
        overuse: false,
        limit_hit: None,
        timed_out: false,
    }
}

fn event(at_ms: i64, message: &str) -> Event {
    Event { at_ms, kind: "overuse".into(), ticket: Some(7), message: message.into() }
}

// ---------------------------------------------------------------------------------------------
// open and schema

#[test]
fn open_creates_parents_schema_and_wal() {
    let db = TempDb::new();
    let ledger = db.open();
    assert!(db.path().exists());
    assert_eq!(schema::user_version(&ledger.conn).unwrap(), schema::LATEST_VERSION);
    let mode: String = ledger.conn.pragma_query_value(None, "journal_mode", |r| r.get(0)).unwrap();
    assert_eq!(mode.to_lowercase(), "wal");
    let sync: i64 = ledger.conn.pragma_query_value(None, "synchronous", |r| r.get(0)).unwrap();
    assert_eq!(sync, 1, "synchronous = NORMAL");
    let busy: i64 = ledger.conn.pragma_query_value(None, "busy_timeout", |r| r.get(0)).unwrap();
    assert_eq!(busy, 5000);
}

#[test]
fn reopen_keeps_data() {
    let db = TempDb::new();
    let id = db.open().enqueue(&new_ticket(1, "cargo:build", res(GB, 0, 2, GpuClass::None))).unwrap();
    let tickets = db.open().tickets().unwrap();
    assert_eq!(tickets.len(), 1);
    assert_eq!(tickets[0].id, id);
}

#[test]
fn newer_schema_is_refused() {
    let db = TempDb::new();
    {
        let ledger = db.open();
        ledger.conn.pragma_update(None, "user_version", schema::LATEST_VERSION + 1).unwrap();
    }
    let err = Ledger::open(&db.path()).err().expect("newer schema must fail");
    assert!(format!("{err:#}").contains("upgrade rigsem"), "{err:#}");
}

// ---------------------------------------------------------------------------------------------
// tickets

#[test]
fn enqueue_round_trips_every_field() {
    let db = TempDb::new();
    let mut ledger = db.open();
    let t = NewTicket {
        session: Some("session-1".into()),
        ..new_ticket(42, "python:train.py", res(3 * GB, 2 * GB, 4, GpuClass::Heavy))
    };
    let id = ledger.enqueue_at(&t, NOW - 5).unwrap();
    let got = ledger.tickets().unwrap();
    assert_eq!(
        got,
        vec![Ticket {
            id,
            owner: t.owner,
            kind: t.kind.clone(),
            command: t.command.clone(),
            request: t.request,
            session: t.session.clone(),
            state: TicketState::Waiting,
            enqueued_at_ms: NOW - 5,
            started_at_ms: None,
            job_procs: vec![],
            usage: LiveUsage::default(),
            exclusive: false,
        }]
    );
}

#[test]
fn enqueue_uses_the_clock_and_truncates_long_commands() {
    let db = TempDb::new();
    let mut ledger = db.open();
    let before = now_ms();
    let long = NewTicket { command: "é".repeat(500), ..new_ticket(1, "x", res(GB, 0, 1, GpuClass::None)) };
    ledger.enqueue(&long).unwrap();
    let t = &ledger.tickets().unwrap()[0];
    assert_eq!(t.command.chars().count(), MAX_COMMAND_CHARS);
    assert!(t.enqueued_at_ms >= before && t.enqueued_at_ms <= now_ms());
}

#[test]
fn ticket_ids_are_never_reused() {
    let db = TempDb::new();
    let mut ledger = db.open();
    let first = push(&mut ledger, new_ticket(1, "a", res(GB, 0, 1, GpuClass::None)));
    ledger.release(first).unwrap();
    let second = push(&mut ledger, new_ticket(1, "a", res(GB, 0, 1, GpuClass::None)));
    assert!(second > first);
}

#[test]
fn admit_update_release_lifecycle() {
    let db = TempDb::new();
    let mut ledger = db.open();
    let id = push(&mut ledger, new_ticket(1, "cargo:build", res(2 * GB, 0, 4, GpuClass::None)));
    assert_eq!(admit(&mut ledger, id), AdmitOutcome::Admitted);

    let t = &ledger.tickets().unwrap()[0];
    assert_eq!((t.state, t.started_at_ms, t.exclusive), (TicketState::Running, Some(NOW), false));

    let procs = [proc(1), proc(2), proc(3)];
    let usage = LiveUsage { ram_mb: 1500, vram_mb: 12, cpu_cores: 3.5, gpu_util_percent: 4.0 };
    ledger.update_running(id, &procs, &usage).unwrap();
    let t = &ledger.tickets().unwrap()[0];
    assert_eq!(t.job_procs, procs.to_vec());
    assert_eq!(t.usage, usage);

    // A second try_admit on a running ticket is harmless.
    assert_eq!(admit(&mut ledger, id), AdmitOutcome::Admitted);

    ledger.release(id).unwrap();
    assert!(ledger.tickets().unwrap().is_empty());
    ledger.release(id).expect("releasing twice is fine");
}

#[test]
fn update_running_sanitizes_non_finite_numbers() {
    let db = TempDb::new();
    let mut ledger = db.open();
    let id = push(&mut ledger, new_ticket(1, "a", res(GB, 0, 1, GpuClass::None)));
    admit(&mut ledger, id);
    let usage = LiveUsage { ram_mb: 1, vram_mb: 2, cpu_cores: f32::NAN, gpu_util_percent: f32::INFINITY };
    ledger.update_running(id, &[], &usage).unwrap();
    let t = &ledger.tickets().unwrap()[0];
    assert_eq!(t.usage, LiveUsage { ram_mb: 1, vram_mb: 2, cpu_cores: 0.0, gpu_util_percent: 0.0 });
}

#[test]
fn update_running_requires_a_running_ticket() {
    let db = TempDb::new();
    let mut ledger = db.open();
    let id = push(&mut ledger, new_ticket(1, "a", res(GB, 0, 1, GpuClass::None)));
    assert!(ledger.update_running(id, &[], &LiveUsage::default()).is_err(), "waiting ticket");
    assert!(ledger.update_running(id + 100, &[], &LiveUsage::default()).is_err(), "missing ticket");
}

#[test]
fn try_admit_unknown_ticket_is_an_error() {
    let db = TempDb::new();
    let mut ledger = db.open();
    let err = ledger.try_admit(99, &snap(), None, &Config::default(), NOW, &all_alive).unwrap_err();
    assert!(err.to_string().contains("#99"), "{err}");
}

#[test]
fn try_admit_waits_with_position_and_reasons() {
    let db = TempDb::new();
    let mut ledger = db.open();
    let big = ledger.enqueue_at(&new_ticket(1, "big", res(8 * GB, 0, 1, GpuClass::None)), NOW).unwrap();
    assert_eq!(admit(&mut ledger, big), AdmitOutcome::Admitted);
    let second = ledger.enqueue_at(&new_ticket(2, "second", res(4 * GB, 0, 1, GpuClass::None)), NOW).unwrap();
    let third = ledger.enqueue_at(&new_ticket(3, "third", res(GB, 0, 1, GpuClass::None)), NOW).unwrap();

    assert_eq!(
        admit(&mut ledger, second),
        AdmitOutcome::Waiting(WaitInfo {
            position: 1,
            waiting_total: 2,
            reasons: vec!["RAM: needs 4.0 GB, 1.5 GB free".into()]
        })
    );
    // Backfill: the small third job jumps the second one.
    assert_eq!(admit(&mut ledger, third), AdmitOutcome::Admitted);
    let states: Vec<_> = ledger.tickets().unwrap().iter().map(|t| (t.id, t.state)).collect();
    assert_eq!(states, vec![(big, TicketState::Running), (third, TicketState::Running), (second, TicketState::Waiting)]);
}

#[test]
fn try_admit_holds_the_queue_for_a_starved_ticket() {
    let db = TempDb::new();
    let mut ledger = db.open();
    let big = ledger.enqueue_at(&new_ticket(1, "big", res(8 * GB, 0, 1, GpuClass::None)), NOW).unwrap();
    admit(&mut ledger, big);
    let old = ledger.enqueue_at(&new_ticket(2, "old", res(4 * GB, 0, 1, GpuClass::None)), NOW - 301_000).unwrap();
    let young = ledger.enqueue_at(&new_ticket(3, "young", res(GB, 0, 1, GpuClass::None)), NOW).unwrap();
    assert!(matches!(admit(&mut ledger, old), AdmitOutcome::Waiting(_)));
    assert_eq!(
        admit(&mut ledger, young),
        AdmitOutcome::Waiting(WaitInfo { position: 2, waiting_total: 2, reasons: vec!["queue: 1 older job first".into()] })
    );
}

#[test]
fn exclusive_flag_is_stored_and_blocks_others() {
    let db = TempDb::new();
    let mut ledger = db.open();
    let huge = push(&mut ledger, new_ticket(1, "huge", res(50 * GB, 0, 1, GpuClass::None)));
    assert_eq!(admit(&mut ledger, huge), AdmitOutcome::Admitted);
    assert!(ledger.tickets().unwrap()[0].exclusive);

    let small = push(&mut ledger, new_ticket(2, "small", res(0, 0, 1, GpuClass::None)));
    assert_eq!(
        admit(&mut ledger, small),
        AdmitOutcome::Waiting(WaitInfo {
            position: 1,
            waiting_total: 1,
            reasons: vec!["exclusive: huge runs alone".into()]
        })
    );
}

#[test]
fn try_admit_passes_the_game_through() {
    let db = TempDb::new();
    let mut ledger = db.open();
    let id = push(&mut ledger, new_ticket(1, "python:train.py", res(GB, GB, 1, GpuClass::Heavy)));
    let got = ledger.try_admit(id, &snap(), Some("GTA5.exe"), &Config::default(), NOW, &all_alive).unwrap();
    assert_eq!(
        got,
        AdmitOutcome::Waiting(WaitInfo {
            position: 1,
            waiting_total: 1,
            reasons: vec!["GPU: waiting while a game runs (GTA5.exe)".into()]
        })
    );
}

#[test]
fn tickets_list_running_by_start_then_waiting_by_enqueue_order() {
    let db = TempDb::new();
    let mut ledger = db.open();
    let r = res(GB, 0, 1, GpuClass::None);
    let w1 = push(&mut ledger, new_ticket(1, "w1", r));
    let a = push(&mut ledger, new_ticket(2, "a", r));
    let w2 = push(&mut ledger, new_ticket(3, "w2", r));
    let b = push(&mut ledger, new_ticket(4, "b", r));
    // Start b before a; w1 and w2 are only queued.
    let cfg = Config::default();
    ledger.try_admit(b, &snap(), None, &cfg, NOW, &all_alive).unwrap();
    ledger.try_admit(a, &snap(), None, &cfg, NOW + 10, &all_alive).unwrap();
    let order: Vec<_> = ledger.tickets().unwrap().iter().map(|t| t.id).collect();
    assert_eq!(order, vec![b, a, w1, w2]);
}

// ---------------------------------------------------------------------------------------------
// stale cleanup

#[test]
fn cleanup_stale_follows_owner_and_job_liveness() {
    let db = TempDb::new();
    let mut ledger = db.open();
    let r = res(GB, 0, 1, GpuClass::None);
    // Owners 1..=5; dead: 2 (waiting), 3 (running, job dead), 4 (running, job alive), 5 (running, no procs).
    let alive_waiting = push(&mut ledger, new_ticket(1, "alive-waiting", r));
    let dead_waiting = push(&mut ledger, new_ticket(2, "dead-waiting", r));
    let dead_job = push(&mut ledger, new_ticket(3, "dead-job", r));
    let orphan = push(&mut ledger, new_ticket(4, "orphan", r));
    let no_procs = push(&mut ledger, new_ticket(5, "no-procs", r));
    let alive_running = push(&mut ledger, new_ticket(6, "alive-running", r));
    for id in [dead_job, orphan, no_procs, alive_running] {
        assert_eq!(admit(&mut ledger, id), AdmitOutcome::Admitted);
    }
    ledger.update_running(dead_job, &[proc(30), proc(31)], &LiveUsage::default()).unwrap();
    ledger.update_running(orphan, &[proc(40), proc(41)], &LiveUsage::default()).unwrap();
    ledger.update_running(alive_running, &[proc(60)], &LiveUsage::default()).unwrap();

    let dead: HashSet<u32> = [2, 3, 30, 31, 4, 40, 5, 60].into_iter().collect();
    let alive = |p: &ProcId| !dead.contains(&p.pid) && p.start_time == proc(p.pid).start_time;
    assert_eq!(ledger.cleanup_stale(&alive).unwrap(), 3);

    let left: HashSet<_> = ledger.tickets().unwrap().iter().map(|t| t.id).collect();
    assert_eq!(left, [alive_waiting, orphan, alive_running].into_iter().collect());
    assert!(!left.contains(&dead_waiting));
}

#[test]
fn pid_reuse_counts_as_dead() {
    let db = TempDb::new();
    let mut ledger = db.open();
    push(&mut ledger, new_ticket(7, "a", res(GB, 0, 1, GpuClass::None)));
    // Same PID, different start time: the original owner is gone.
    let alive = |p: &ProcId| p.pid == 7 && p.start_time == 1;
    assert_eq!(ledger.cleanup_stale(&alive).unwrap(), 1);
}

#[test]
fn orphaned_running_job_keeps_its_lease_until_its_processes_end() {
    let db = TempDb::new();
    let mut ledger = db.open();
    let job = push(&mut ledger, new_ticket(1, "job", res(8 * GB, 0, 1, GpuClass::None)));
    admit(&mut ledger, job);
    ledger.update_running(job, &[proc(10)], &LiveUsage { ram_mb: 8 * GB, ..LiveUsage::default() }).unwrap();
    let next = push(&mut ledger, new_ticket(2, "next", res(4 * GB, 0, 1, GpuClass::None)));

    // The wrapper (pid 1) died, its child (pid 10) still runs: the lease stays, next waits.
    let owner_dead = |p: &ProcId| p.pid != 1;
    let got = ledger.try_admit(next, &snap(), None, &Config::default(), NOW, &owner_dead).unwrap();
    assert!(matches!(got, AdmitOutcome::Waiting(_)), "{got:?}");
    assert_eq!(ledger.tickets().unwrap().len(), 2);

    // Once the child ends too, the next poll cleans the lease up and admits.
    let both_dead = |p: &ProcId| p.pid != 1 && p.pid != 10;
    let got = ledger.try_admit(next, &snap(), None, &Config::default(), NOW, &both_dead).unwrap();
    assert_eq!(got, AdmitOutcome::Admitted);
    let left: Vec<_> = ledger.tickets().unwrap().iter().map(|t| t.id).collect();
    assert_eq!(left, vec![next]);
}

#[test]
fn stale_waiting_tickets_do_not_hold_the_queue() {
    let db = TempDb::new();
    let mut ledger = db.open();
    let blocker = push(&mut ledger, new_ticket(1, "blocker", res(8 * GB, 0, 1, GpuClass::None)));
    admit(&mut ledger, blocker);
    ledger.enqueue_at(&new_ticket(2, "starved-but-dead", res(8 * GB, 0, 1, GpuClass::None)), NOW - 1_000_000).unwrap();
    let young = ledger.enqueue_at(&new_ticket(3, "young", res(GB, 0, 1, GpuClass::None)), NOW).unwrap();
    let got = ledger.try_admit(young, &snap(), None, &Config::default(), NOW, &|p: &ProcId| p.pid != 2).unwrap();
    assert_eq!(got, AdmitOutcome::Admitted);
}

// ---------------------------------------------------------------------------------------------
// history

#[test]
fn runs_round_trip_newest_first_with_limit() {
    let db = TempDb::new();
    let mut ledger = db.open();
    for (i, at) in [NOW - 30, NOW - 10, NOW - 20].into_iter().enumerate() {
        ledger.record_run(&RunRecord { wall_ms: i as u64, ..record("cargo:build", at) }).unwrap();
    }
    ledger.record_run(&record("ffmpeg", NOW)).unwrap();

    let runs = ledger.runs_for_kind("cargo:build", 10).unwrap();
    let times: Vec<_> = runs.iter().map(|r| r.finished_at_ms).collect();
    assert_eq!(times, vec![NOW - 10, NOW - 20, NOW - 30]);
    assert_eq!(runs[0], RunRecord { wall_ms: 1, ..record("cargo:build", NOW - 10) });
    assert_eq!(ledger.runs_for_kind("cargo:build", 2).unwrap().len(), 2);
    assert!(ledger.runs_for_kind("nothing", 10).unwrap().is_empty());
}

#[test]
fn runs_recorded_before_gpu_measured_read_as_measured() {
    let mut old = serde_json::to_value(record("a", NOW)).unwrap();
    old.as_object_mut().unwrap().remove("gpu_measured");
    let old: RunRecord = serde_json::from_value(old).unwrap();
    assert!(old.gpu_measured);
    let db = TempDb::new();
    let mut ledger = db.open();
    ledger.record_run(&RunRecord { gpu_measured: false, ..record("a", NOW) }).unwrap();
    assert!(!ledger.runs_for_kind("a", 1).unwrap()[0].gpu_measured);
}

#[test]
fn vram_measured_is_written_only_when_false() {
    // Records stay as they were where VRAM is always measured (Windows, macOS, most Linux).
    let measured = serde_json::to_value(record("a", NOW)).unwrap();
    assert!(measured.get("vram_measured").is_none());
    let back: RunRecord = serde_json::from_value(measured).unwrap();
    assert!(back.vram_measured);
    let db = TempDb::new();
    let mut ledger = db.open();
    ledger.record_run(&RunRecord { vram_measured: false, ..record("a", NOW) }).unwrap();
    assert!(!ledger.runs_for_kind("a", 1).unwrap()[0].vram_measured);
}

#[test]
fn limit_hit_is_stored_and_old_records_read_as_none() {
    let mut old = serde_json::to_value(record("a", NOW)).unwrap();
    assert!(old.as_object_mut().unwrap().remove("limit_hit").is_none(), "None is not written");
    let old: RunRecord = serde_json::from_value(old).unwrap();
    assert_eq!(old.limit_hit, None);
    let db = TempDb::new();
    let mut ledger = db.open();
    ledger.record_run(&RunRecord { limit_hit: Some(crate::types::LimitKind::Processes), ..record("a", NOW) }).unwrap();
    assert_eq!(ledger.runs_for_kind("a", 1).unwrap()[0].limit_hit, Some(crate::types::LimitKind::Processes));
}

#[test]
fn record_run_sanitizes_non_finite_numbers() {
    let db = TempDb::new();
    let mut ledger = db.open();
    let r = RunRecord { avg_cores: f32::NAN, peak_cores: f32::NEG_INFINITY, avg_gpu_util: f32::NAN, ..record("a", NOW) };
    ledger.record_run(&r).unwrap();
    let got = &ledger.runs_for_kind("a", 1).unwrap()[0];
    assert_eq!((got.avg_cores, got.peak_cores, got.avg_gpu_util), (0.0, 0.0, 0.0));
}

#[test]
fn history_keeps_the_newest_50_runs_per_kind() {
    let db = TempDb::new();
    let mut ledger = db.open();
    for i in 0..55 {
        ledger.record_run(&record("a", NOW + i)).unwrap();
    }
    for i in 0..3 {
        ledger.record_run(&record("b", NOW + i)).unwrap();
    }
    let a = ledger.runs_for_kind("a", 100).unwrap();
    assert_eq!(a.len(), MAX_RUNS_PER_KIND as usize);
    assert_eq!(a.first().unwrap().finished_at_ms, NOW + 54);
    assert_eq!(a.last().unwrap().finished_at_ms, NOW + 5);
    assert_eq!(ledger.runs_for_kind("b", 100).unwrap().len(), 3);
}

#[test]
fn kinds_and_forget() {
    let db = TempDb::new();
    let mut ledger = db.open();
    ledger.record_run(&record("old", NOW - 100)).unwrap();
    ledger.record_run(&record("new", NOW - 50)).unwrap();
    ledger.record_run(&record("new", NOW)).unwrap();
    assert_eq!(
        ledger.kinds().unwrap(),
        vec![
            KindSummary { kind: "new".into(), runs: 2, last_finished_at_ms: NOW },
            KindSummary { kind: "old".into(), runs: 1, last_finished_at_ms: NOW - 100 },
        ]
    );
    assert_eq!(ledger.forget("new").unwrap(), 2);
    assert_eq!(ledger.forget("new").unwrap(), 0);
    assert_eq!(ledger.kinds().unwrap().len(), 1);
    assert!(ledger.runs_for_kind("new", 10).unwrap().is_empty());
}

// ---------------------------------------------------------------------------------------------
// events

#[test]
fn events_round_trip_newest_first() {
    let db = TempDb::new();
    let mut ledger = db.open();
    ledger.add_event(&event(NOW - 2, "first")).unwrap();
    ledger.add_event(&Event { ticket: None, ..event(NOW, "third") }).unwrap();
    ledger.add_event(&event(NOW - 1, "second")).unwrap();
    let got = ledger.recent_events(10).unwrap();
    let messages: Vec<_> = got.iter().map(|e| e.message.as_str()).collect();
    assert_eq!(messages, vec!["third", "second", "first"]);
    assert_eq!(got[0], Event { ticket: None, ..event(NOW, "third") });
    assert_eq!(ledger.recent_events(1).unwrap().len(), 1);
}

#[test]
fn events_keep_the_newest_200() {
    let db = TempDb::new();
    let mut ledger = db.open();
    for i in 0..230 {
        ledger.add_event(&event(NOW + i, &format!("e{i}"))).unwrap();
    }
    let got = ledger.recent_events(1000).unwrap();
    assert_eq!(got.len(), MAX_EVENTS as usize);
    assert_eq!(got.first().unwrap().message, "e229");
    assert_eq!(got.last().unwrap().message, "e30");
}

// ---------------------------------------------------------------------------------------------
// concurrency

#[test]
fn concurrent_admission_admits_exactly_one() {
    const THREADS: u32 = 8;
    let db = TempDb::new();
    let path = db.path();
    let barrier = Arc::new(Barrier::new(THREADS as usize));
    let handles: Vec<_> = (0..THREADS)
        .map(|i| {
            let path = path.clone();
            let barrier = Arc::clone(&barrier);
            std::thread::spawn(move || -> Result<AdmitOutcome> {
                // Every thread opens the (possibly brand new) file itself, like separate processes.
                barrier.wait();
                let prepared = Ledger::open(&path).and_then(|mut ledger| {
                    // 6 GB each on a machine with 9.5 GB usable: room for exactly one.
                    let t = new_ticket(100 + i, "race", res(6 * GB, 0, 1, GpuClass::None));
                    let id = ledger.enqueue_at(&t, NOW)?;
                    Ok((ledger, id))
                });
                // Reached even on failure, so one broken thread cannot deadlock the others.
                barrier.wait();
                let (mut ledger, id) = prepared?;
                ledger.try_admit(id, &snap(), None, &Config::default(), NOW, &all_alive)
            })
        })
        .collect();
    let outcomes: Vec<_> =
        handles.into_iter().map(|h| h.join().expect("thread panicked").expect("ledger call failed")).collect();
    let admitted = outcomes.iter().filter(|o| **o == AdmitOutcome::Admitted).count();
    assert_eq!(admitted, 1, "{outcomes:?}");

    let ledger = Ledger::open(&path).unwrap();
    let running = ledger.tickets().unwrap().iter().filter(|t| t.state == TicketState::Running).count();
    assert_eq!(running, 1);
}

const DEAD: u32 = 900;

fn dedupe_ticket(pid: u32) -> NewTicket {
    new_ticket(pid, "dedupe", res(GB, 0, 1, GpuClass::None))
}

fn enqueue_keyed(ledger: &mut Ledger, pid: u32, key: &str) -> DedupeEnqueue {
    ledger.enqueue_or_find(&dedupe_ticket(pid), key, NOW, &all_alive).expect("enqueue_or_find")
}

#[test]
fn dedupe_second_caller_finds_the_first() {
    let db = TempDb::new();
    let mut ledger = db.open();
    let DedupeEnqueue::Enqueued(first) = enqueue_keyed(&mut ledger, 1, "key-a") else { panic!("first must enqueue") };
    // While the first still waits for admission, the second already finds it.
    match enqueue_keyed(&mut ledger, 2, "key-a") {
        DedupeEnqueue::Duplicate(o) => {
            assert_eq!(o.ticket, first);
            assert_eq!(o.owner, proc(1));
            assert_eq!(o.state, TicketState::Waiting);
            assert_eq!(o.since_ms, NOW);
        }
        other => panic!("expected a duplicate: {other:?}"),
    }
    assert_eq!(ledger.tickets().unwrap().len(), 1, "a duplicate adds no ticket");

    // Once running, the duplicate sees it running since its start time.
    assert_eq!(admit(&mut ledger, first), AdmitOutcome::Admitted);
    let DedupeEnqueue::Duplicate(o) = enqueue_keyed(&mut ledger, 3, "key-a") else { panic!("expected a duplicate") };
    assert_eq!((o.ticket, o.state, o.since_ms), (first, TicketState::Running, NOW));
}

#[test]
fn dedupe_other_key_enqueues_its_own_ticket() {
    let db = TempDb::new();
    let mut ledger = db.open();
    let DedupeEnqueue::Enqueued(a) = enqueue_keyed(&mut ledger, 1, "key-a") else { panic!() };
    let DedupeEnqueue::Enqueued(b) = enqueue_keyed(&mut ledger, 2, "key-b") else { panic!() };
    assert_ne!(a, b);
    assert_eq!(ledger.tickets().unwrap().len(), 2);
}

#[test]
fn tickets_without_a_key_never_match() {
    let db = TempDb::new();
    let mut ledger = db.open();
    push(&mut ledger, dedupe_ticket(1));
    assert!(matches!(enqueue_keyed(&mut ledger, 2, ""), DedupeEnqueue::Enqueued(_)));
    assert!(matches!(enqueue_keyed(&mut ledger, 3, "key-a"), DedupeEnqueue::Enqueued(_)));
}

#[test]
fn dedupe_stale_original_is_not_followed() {
    let db = TempDb::new();
    let mut ledger = db.open();
    let DedupeEnqueue::Enqueued(first) = enqueue_keyed(&mut ledger, DEAD, "key-a") else { panic!() };
    let dead_owner = |p: &ProcId| p.pid != DEAD;
    let got = ledger.enqueue_or_find(&dedupe_ticket(2), "key-a", NOW, &dead_owner).unwrap();
    let DedupeEnqueue::Enqueued(second) = got else { panic!("a dead owner's ticket must not be followed: {got:?}") };
    assert_ne!(first, second);
    let ids: Vec<_> = ledger.tickets().unwrap().iter().map(|t| t.id).collect();
    assert_eq!(ids, [second]);
}

#[test]
fn original_state_pending_finished_lost() {
    let db = TempDb::new();
    let mut ledger = db.open();
    let DedupeEnqueue::Enqueued(id) = enqueue_keyed(&mut ledger, 1, "key-a") else { panic!() };
    assert_eq!(ledger.original_state(id, &all_alive).unwrap(), OriginalState::Pending);

    ledger.record_dedupe_result(id, 7, NOW).unwrap();
    assert_eq!(ledger.original_state(id, &all_alive).unwrap(), OriginalState::Pending, "ticket still there");
    ledger.release(id).unwrap();
    assert_eq!(ledger.original_state(id, &all_alive).unwrap(), OriginalState::Finished(7));
    // Every duplicate can read it.
    assert_eq!(ledger.original_state(id, &all_alive).unwrap(), OriginalState::Finished(7));

    // Released without a result (wrapper gave up): lost.
    let DedupeEnqueue::Enqueued(other) = enqueue_keyed(&mut ledger, 2, "key-b") else { panic!() };
    ledger.release(other).unwrap();
    assert_eq!(ledger.original_state(other, &all_alive).unwrap(), OriginalState::Lost);
}

#[test]
fn original_state_lost_when_the_owner_died() {
    let db = TempDb::new();
    let mut ledger = db.open();
    let DedupeEnqueue::Enqueued(id) = enqueue_keyed(&mut ledger, DEAD, "key-a") else { panic!() };
    let dead_owner = |p: &ProcId| p.pid != DEAD;
    assert_eq!(ledger.original_state(id, &dead_owner).unwrap(), OriginalState::Lost);
}

#[test]
fn dedupe_results_are_trimmed_after_an_hour() {
    let db = TempDb::new();
    let mut ledger = db.open();
    ledger.record_dedupe_result(1, 3, NOW).unwrap();
    ledger.record_dedupe_result(2, 4, NOW + DEDUPE_RESULT_KEEP_MS + 1).unwrap();
    assert_eq!(ledger.original_state(1, &all_alive).unwrap(), OriginalState::Lost, "old result dropped");
    assert_eq!(ledger.original_state(2, &all_alive).unwrap(), OriginalState::Finished(4));
}

#[test]
fn a_ledger_from_before_dedupe_migrates_in_place() {
    let db = TempDb::new();
    drop(db.open());
    // Pretend the file was written by the previous release: schema 1 has no dedupe column.
    {
        let conn = Connection::open(db.path()).unwrap();
        conn.execute_batch(
            "DROP INDEX tickets_dedupe; ALTER TABLE tickets DROP COLUMN dedupe_key; DROP TABLE dedupe_results;",
        )
        .unwrap();
        conn.pragma_update(None, "user_version", 1).unwrap();
    }
    let mut ledger = db.open();
    assert!(matches!(enqueue_keyed(&mut ledger, 1, "key-a"), DedupeEnqueue::Enqueued(_)));
}

#[test]
fn concurrent_callers_with_one_key_enqueue_once() {
    const THREADS: u32 = 8;
    let db = TempDb::new();
    let path = db.path();
    drop(db.open());
    let barrier = Arc::new(Barrier::new(THREADS as usize));
    let handles: Vec<_> = (0..THREADS)
        .map(|i| {
            let path = path.clone();
            let barrier = Arc::clone(&barrier);
            std::thread::spawn(move || {
                let mut ledger = Ledger::open(&path).unwrap();
                barrier.wait();
                ledger.enqueue_or_find(&dedupe_ticket(100 + i), "key-race", NOW, &all_alive).unwrap()
            })
        })
        .collect();
    let outcomes: Vec<_> = handles.into_iter().map(|h| h.join().unwrap()).collect();
    let enqueued = outcomes.iter().filter(|o| matches!(o, DedupeEnqueue::Enqueued(_))).count();
    assert_eq!(enqueued, 1, "{outcomes:?}");
    assert_eq!(Ledger::open(&path).unwrap().tickets().unwrap().len(), 1);
}

#[test]
fn lock_errors_are_told_apart_from_other_errors() {
    use anyhow::Context as _;
    let busy = |code| {
        let e = rusqlite::Error::SqliteFailure(rusqlite::ffi::Error::new(code), None);
        Err::<(), _>(e).context("cannot lock the ledger for writing").unwrap_err()
    };
    assert!(Ledger::is_busy(&busy(rusqlite::ffi::SQLITE_BUSY)));
    assert!(Ledger::is_busy(&busy(rusqlite::ffi::SQLITE_LOCKED)));
    assert!(!Ledger::is_busy(&busy(rusqlite::ffi::SQLITE_CORRUPT)));
    assert!(!Ledger::is_busy(&anyhow::anyhow!("database is locked")), "only the SQLite code counts");
}
