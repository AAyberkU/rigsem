//! Table-driven tests for `capacity` and `decide`.
//!
//! The reference machine: 10 GB RAM (10240 MiB), 16 logical CPUs, a discrete GPU with 10 GB
//! dedicated VRAM. With the default 5 % margins that is 512 MiB of margin each, so 9728 MiB
//! usable RAM and VRAM.

use super::*;
use crate::config::ThermalDefer;
use crate::ledger::{Ticket, TicketState, WaitInfo};
use crate::types::{GpuInfo, GpuSnapshot, LiveUsage, ProcId};

const GB: u64 = 1024;
const NOW: i64 = 10_000_000;

fn machine(ram_available: u64, vram_used: u64) -> SystemSnapshot {
    SystemSnapshot {
        ram_total_mb: 10 * GB,
        ram_available_mb: ram_available,
        logical_cpus: 16,
        gpu: Some(gpu(10 * GB, vram_used, false)),
        power: Default::default(),
    }
}

fn gpu(total: u64, used: u64, integrated: bool) -> GpuSnapshot {
    GpuSnapshot {
        info: GpuInfo {
            name: "Test GPU".into(),
            adapter_id: "luid_0x00000000_0x00000001".into(),
            dedicated_total_mb: total,
            integrated,
        },
        dedicated_used_mb: used,
    }
}

/// A machine with plenty of everything free.
fn idle() -> SystemSnapshot {
    machine(10 * GB, 0)
}

fn res(ram: u64, vram: u64, cpu: u32, gpu: GpuClass) -> Resources {
    Resources { ram_mb: ram, vram_mb: vram, cpu_threads: cpu, gpu }
}

fn small() -> Resources {
    res(GB, 0, 1, GpuClass::None)
}

fn waiting(id: i64, request: Resources, enqueued_at_ms: i64) -> Ticket {
    Ticket {
        id,
        owner: ProcId { pid: id as u32, start_time: 1 },
        kind: format!("job{id}"),
        command: format!("job{id}"),
        request,
        session: None,
        state: TicketState::Waiting,
        enqueued_at_ms,
        started_at_ms: None,
        job_procs: Vec::new(),
        usage: LiveUsage::default(),
        exclusive: false,
    }
}

/// A running ticket that already uses exactly what it reserved (no unused reservation).
fn running(id: i64, kind: &str, request: Resources) -> Ticket {
    let usage = LiveUsage { ram_mb: request.ram_mb, vram_mb: request.vram_mb, cpu_cores: 0.0, gpu_util_percent: 0.0 };
    running_using(id, kind, request, usage)
}

fn running_using(id: i64, kind: &str, request: Resources, usage: LiveUsage) -> Ticket {
    Ticket {
        kind: kind.into(),
        state: TicketState::Running,
        started_at_ms: Some(NOW - 1000),
        usage,
        ..waiting(id, request, NOW - 2000)
    }
}

fn usage(ram: u64, vram: u64) -> LiveUsage {
    LiveUsage { ram_mb: ram, vram_mb: vram, cpu_cores: 0.0, gpu_util_percent: 0.0 }
}

// ---------------------------------------------------------------------------------------------
// capacity

struct CapCase {
    name: &'static str,
    snap: SystemSnapshot,
    running: Vec<Ticket>,
    cfg: Config,
    expect: Capacity,
}

fn cap(
    ram_usable: u64,
    ram_free: u64,
    vram_usable: u64,
    vram_free: u64,
    cpu: u32,
    slots: u32,
    vram_is_ram: bool,
) -> Capacity {
    Capacity {
        ram_usable_mb: ram_usable,
        ram_free_now_mb: ram_free,
        vram_usable_mb: vram_usable,
        vram_free_now_mb: vram_free,
        cpu_threads: cpu,
        heavy_slots: slots,
        vram_is_ram,
    }
}

fn cfg_with(edit: impl FnOnce(&mut Config)) -> Config {
    let mut cfg = Config::default();
    edit(&mut cfg);
    cfg
}

#[test]
fn capacity_table() {
    let cases = vec![
        CapCase {
            name: "default margins, nothing running",
            snap: machine(6 * GB, GB),
            running: vec![],
            cfg: Config::default(),
            // RAM free: 6144 - 512. VRAM free: 10240 - 1024 used - 512.
            expect: cap(9728, 5632, 9728, 8704, 16, 1, false),
        },
        CapCase {
            name: "zero margins",
            snap: machine(6 * GB, GB),
            running: vec![],
            cfg: cfg_with(|c| {
                c.ram.margin_percent = 0.0;
                c.vram.margin_percent = 0.0;
            }),
            expect: cap(10240, 6144, 10240, 9216, 16, 1, false),
        },
        CapCase {
            name: "10 % margins",
            snap: machine(6 * GB, GB),
            running: vec![],
            cfg: cfg_with(|c| {
                c.ram.margin_percent = 10.0;
                c.vram.margin_percent = 10.0;
            }),
            expect: cap(9216, 5120, 9216, 8192, 16, 1, false),
        },
        CapCase {
            name: "margin above 100 % is clamped",
            snap: machine(6 * GB, 0),
            running: vec![],
            cfg: cfg_with(|c| c.ram.margin_percent = 250.0),
            expect: cap(0, 0, 9728, 9728, 16, 1, false),
        },
        CapCase {
            name: "unused reservation is subtracted from real free",
            snap: machine(6 * GB, 2 * GB),
            running: vec![running_using(1, "a", res(4 * GB, 4 * GB, 2, GpuClass::Light), usage(GB, GB))],
            cfg: Config::default(),
            // RAM: 6144 - 512 - (4096 - 1024). VRAM: 10240 - 2048 - 512 - (4096 - 1024).
            expect: cap(9728, 2560, 9728, 4608, 16, 1, false),
        },
        CapCase {
            name: "usage above the reservation does not add free memory",
            snap: machine(6 * GB, 2 * GB),
            running: vec![running_using(1, "a", res(GB, GB, 1, GpuClass::Light), usage(3 * GB, 3 * GB))],
            cfg: Config::default(),
            expect: cap(9728, 5632, 9728, 7680, 16, 1, false),
        },
        CapCase {
            name: "unused reservations of several leases add up",
            snap: machine(8 * GB, 0),
            running: vec![
                running_using(1, "a", res(2 * GB, 0, 1, GpuClass::None), usage(0, 0)),
                running_using(2, "b", res(3 * GB, 0, 1, GpuClass::None), usage(GB, 0)),
            ],
            cfg: Config::default(),
            // 8192 - 512 - 2048 - 2048.
            expect: cap(9728, 3584, 9728, 9728, 16, 1, false),
        },
        CapCase {
            name: "free saturates at zero",
            snap: machine(256, 10 * GB),
            running: vec![running_using(1, "a", res(4 * GB, 4 * GB, 1, GpuClass::Light), usage(0, 0))],
            cfg: Config::default(),
            expect: cap(9728, 0, 9728, 0, 16, 1, false),
        },
        CapCase {
            name: "no GPU: VRAM is RAM",
            snap: SystemSnapshot { gpu: None, ..machine(8 * GB, 0) },
            running: vec![running_using(1, "a", res(GB, 2 * GB, 1, GpuClass::Light), usage(512, 0))],
            cfg: Config::default(),
            // Unused = (1024 + 2048) - 512.
            expect: cap(9728, 8192 - 512 - 2560, 0, 0, 16, 1, true),
        },
        CapCase {
            name: "integrated GPU: VRAM is RAM, usage of both counts",
            snap: SystemSnapshot { gpu: Some(gpu(128, 64, true)), ..machine(8 * GB, 0) },
            running: vec![running_using(1, "a", res(GB, 2 * GB, 1, GpuClass::Light), usage(GB, GB))],
            cfg: Config::default(),
            expect: cap(9728, 8192 - 512 - GB, 0, 0, 16, 1, true),
        },
        CapCase {
            name: "CPU oversubscribe 1.5",
            snap: SystemSnapshot { logical_cpus: 12, ..idle() },
            running: vec![],
            cfg: cfg_with(|c| c.cpu.oversubscribe = 1.5),
            expect: cap(9728, 9728, 9728, 9728, 18, 1, false),
        },
        CapCase {
            name: "CPU oversubscribe floors",
            snap: SystemSnapshot { logical_cpus: 7, ..idle() },
            running: vec![],
            cfg: cfg_with(|c| c.cpu.oversubscribe = 0.5),
            expect: cap(9728, 9728, 9728, 9728, 3, 1, false),
        },
        CapCase {
            name: "CPU at least one thread",
            snap: SystemSnapshot { logical_cpus: 4, ..idle() },
            running: vec![],
            cfg: cfg_with(|c| c.cpu.oversubscribe = 0.1),
            expect: cap(9728, 9728, 9728, 9728, 1, 1, false),
        },
        CapCase {
            name: "CPU NaN oversubscribe still one thread",
            snap: idle(),
            running: vec![],
            cfg: cfg_with(|c| c.cpu.oversubscribe = f64::NAN),
            expect: cap(9728, 9728, 9728, 9728, 1, 1, false),
        },
        CapCase {
            name: "heavy slots from config",
            snap: idle(),
            running: vec![],
            cfg: cfg_with(|c| c.gpu.heavy_slots = 3),
            expect: cap(9728, 9728, 9728, 9728, 16, 3, false),
        },
    ];
    for case in cases {
        assert_eq!(capacity(&case.snap, &case.running, &case.cfg), case.expect, "{}", case.name);
    }
}

// ---------------------------------------------------------------------------------------------
// decide

#[derive(Debug)]
enum Expect {
    Admit { exclusive: bool },
    Wait { position: u32, total: u32, reasons: &'static [&'static str] },
}

struct Case {
    name: &'static str,
    snap: SystemSnapshot,
    cfg: Config,
    running: Vec<Ticket>,
    /// Waiting tickets in queue order; the candidate is the one with `candidate` as id.
    queue: Vec<Ticket>,
    candidate: i64,
    game: Option<&'static str>,
    expect: Expect,
}

impl Default for Case {
    fn default() -> Self {
        Case {
            name: "",
            snap: idle(),
            cfg: Config::default(),
            running: vec![],
            queue: vec![waiting(1, small(), NOW)],
            candidate: 1,
            game: None,
            expect: Expect::Admit { exclusive: false },
        }
    }
}

fn run(case: &Case) -> Decision {
    let candidate = case.queue.iter().find(|t| t.id == case.candidate).expect("candidate in queue");
    decide(candidate, &case.queue, &case.running, &case.snap, case.game, &case.cfg, NOW)
}

fn check(case: &Case) {
    let got = run(case);
    let want = match &case.expect {
        Expect::Admit { exclusive } => Decision::Admit { exclusive: *exclusive },
        Expect::Wait { position, total, reasons } => Decision::Wait(WaitInfo {
            position: *position,
            waiting_total: *total,
            reasons: reasons.iter().map(|r| r.to_string()).collect(),
        }),
    };
    assert_eq!(got, want, "case: {}", case.name);
}

fn only(id: i64, request: Resources) -> Vec<Ticket> {
    vec![waiting(id, request, NOW)]
}

const fn wait1(reasons: &'static [&'static str]) -> Expect {
    Expect::Wait { position: 1, total: 1, reasons }
}

#[test]
fn decide_resources_table() {
    let cases = vec![
        Case { name: "small job on an idle machine", ..Case::default() },
        Case {
            name: "zero request always fits",
            snap: machine(0, 10 * GB),
            queue: only(1, res(0, 0, 0, GpuClass::None)),
            running: vec![running(9, "big", res(9 * GB, 9 * GB, 16, GpuClass::None))],
            ..Case::default()
        },
        Case {
            name: "RAM exactly filling the usable total fits",
            queue: only(1, res(9728, 0, 1, GpuClass::None)),
            ..Case::default()
        },
        Case {
            name: "RAM blocked by the ledger sum",
            running: vec![running(9, "a", res(8 * GB, 0, 1, GpuClass::None))],
            queue: only(1, res(2 * GB, 0, 1, GpuClass::None)),
            expect: wait1(&["RAM: needs 2.0 GB, 1.5 GB free"]),
            ..Case::default()
        },
        Case {
            name: "RAM blocked by real free memory (other programs)",
            // 3277 MiB free after the margin = 3.2 GB.
            snap: machine(3277 + 512, 0),
            queue: only(1, res(8 * GB, 0, 1, GpuClass::None)),
            expect: wait1(&["RAM: needs 8.0 GB, 3.2 GB free"]),
            ..Case::default()
        },
        Case {
            name: "RAM blocked by a fresh lease that has not allocated yet",
            snap: machine(8 * GB, 0),
            running: vec![running_using(9, "a", res(4 * GB, 0, 1, GpuClass::None), usage(0, 0))],
            queue: only(1, res(4 * GB, 0, 1, GpuClass::None)),
            // Ledger: 9728 - 4096 = 5632 free, but real: 8192 - 512 - 4096 = 3584.
            expect: wait1(&["RAM: needs 4.0 GB, 3.5 GB free"]),
            ..Case::default()
        },
        Case {
            name: "VRAM blocked by real free memory",
            // 10240 - 6758 - 512 = 2970 MiB = 2.9 GB.
            snap: machine(10 * GB, 6758),
            queue: only(1, res(GB, 6 * GB, 1, GpuClass::Light)),
            expect: wait1(&["VRAM: needs 6.0 GB, 2.9 GB free"]),
            ..Case::default()
        },
        Case {
            name: "VRAM blocked by the ledger sum",
            running: vec![running(9, "a", res(GB, 8 * GB, 1, GpuClass::Light))],
            queue: only(1, res(GB, 2 * GB, 1, GpuClass::Light)),
            expect: wait1(&["VRAM: needs 2.0 GB, 1.5 GB free"]),
            ..Case::default()
        },
        Case {
            name: "VRAM fits beside a lease",
            running: vec![running(9, "a", res(GB, 4 * GB, 1, GpuClass::Light))],
            queue: only(1, res(GB, 4 * GB, 1, GpuClass::Light)),
            ..Case::default()
        },
        Case {
            name: "integrated GPU: VRAM request charged to RAM, no VRAM check",
            snap: SystemSnapshot { gpu: Some(gpu(128, 128, true)), ..machine(5000 + 512, 0) },
            queue: only(1, res(2 * GB, 4 * GB, 1, GpuClass::Light)),
            expect: wait1(&["RAM: needs 6.0 GB, 4.9 GB free"]),
            ..Case::default()
        },
        Case {
            name: "integrated GPU: fits when RAM covers RAM + VRAM",
            snap: SystemSnapshot { gpu: Some(gpu(128, 128, true)), ..machine(8 * GB, 0) },
            queue: only(1, res(2 * GB, 4 * GB, 1, GpuClass::Light)),
            ..Case::default()
        },
        Case {
            name: "no GPU: VRAM request charged to RAM",
            snap: SystemSnapshot { gpu: None, ..machine(8 * GB, 0) },
            running: vec![running(9, "a", res(GB, 3 * GB, 1, GpuClass::Light))],
            queue: only(1, res(GB, 2 * GB, 1, GpuClass::Light)),
            // Ledger: 9728 - 4096 = 5632; real: 8192 - 512 = 7680 (the lease uses what it holds).
            ..Case::default()
        },
        Case {
            name: "no GPU: ledger sum includes VRAM of running leases",
            snap: SystemSnapshot { gpu: None, ..idle() },
            running: vec![running(9, "a", res(GB, 6 * GB, 1, GpuClass::Light))],
            queue: only(1, res(GB, 2 * GB, 1, GpuClass::Light)),
            // 9728 - 7168 = 2560 free; needs 3072.
            expect: wait1(&["RAM: needs 3.0 GB, 2.5 GB free"]),
            ..Case::default()
        },
        Case {
            name: "CPU blocked",
            snap: SystemSnapshot { logical_cpus: 12, ..idle() },
            running: vec![running(9, "a", res(GB, 0, 8, GpuClass::None))],
            queue: only(1, res(GB, 0, 8, GpuClass::None)),
            expect: wait1(&["CPU: needs 8 threads, 4 free"]),
            ..Case::default()
        },
        Case {
            name: "CPU singular thread",
            running: vec![running(9, "a", res(GB, 0, 16, GpuClass::None))],
            queue: only(1, res(GB, 0, 1, GpuClass::None)),
            expect: wait1(&["CPU: needs 1 thread, 0 free"]),
            ..Case::default()
        },
        Case {
            name: "CPU oversubscribe lets the job in",
            snap: SystemSnapshot { logical_cpus: 8, ..idle() },
            cfg: cfg_with(|c| c.cpu.oversubscribe = 1.5),
            running: vec![running(9, "a", res(GB, 0, 8, GpuClass::None))],
            queue: only(1, res(GB, 0, 4, GpuClass::None)),
            ..Case::default()
        },
        Case {
            name: "heavy slot busy",
            running: vec![running(9, "python:train.py", res(GB, GB, 1, GpuClass::Heavy))],
            queue: only(1, res(GB, GB, 1, GpuClass::Heavy)),
            expect: wait1(&["GPU: heavy slot busy (python:train.py)"]),
            ..Case::default()
        },
        Case {
            name: "two heavy slots, one busy",
            cfg: cfg_with(|c| c.gpu.heavy_slots = 2),
            running: vec![running(9, "python:train.py", res(GB, GB, 1, GpuClass::Heavy))],
            queue: only(1, res(GB, GB, 1, GpuClass::Heavy)),
            ..Case::default()
        },
        Case {
            name: "two heavy slots, both busy",
            cfg: cfg_with(|c| c.gpu.heavy_slots = 2),
            running: vec![
                running(8, "ollama:run:llama3", res(GB, GB, 1, GpuClass::Heavy)),
                running(9, "python:train.py", res(GB, GB, 1, GpuClass::Heavy)),
            ],
            queue: only(1, res(GB, GB, 1, GpuClass::Heavy)),
            expect: wait1(&["GPU: heavy slot busy (ollama:run:llama3, python:train.py)"]),
            ..Case::default()
        },
        Case {
            name: "light GPU job ignores heavy slots",
            running: vec![running(9, "python:train.py", res(GB, GB, 1, GpuClass::Heavy))],
            queue: only(1, res(GB, GB, 1, GpuClass::Light)),
            ..Case::default()
        },
        Case {
            name: "light running jobs do not take heavy slots",
            running: vec![running(9, "ffmpeg", res(GB, GB, 1, GpuClass::Light))],
            queue: only(1, res(GB, GB, 1, GpuClass::Heavy)),
            ..Case::default()
        },
        Case {
            name: "game defers a heavy job",
            game: Some("GTA5.exe"),
            queue: only(1, res(GB, GB, 1, GpuClass::Heavy)),
            expect: wait1(&["GPU: waiting while a game runs (GTA5.exe)"]),
            ..Case::default()
        },
        Case {
            name: "game does not defer a light job",
            game: Some("GTA5.exe"),
            queue: only(1, res(GB, GB, 1, GpuClass::Light)),
            ..Case::default()
        },
        Case { name: "game does not defer a CPU job", game: Some("GTA5.exe"), ..Case::default() },
        Case {
            name: "every blocking resource gets a reason, in a fixed order",
            snap: SystemSnapshot { logical_cpus: 4, ..machine(GB + 512, 9 * GB) },
            game: Some("GTA5.exe"),
            running: vec![running(9, "python:train.py", res(512, 512, 4, GpuClass::Heavy))],
            queue: only(1, res(2 * GB, 2 * GB, 2, GpuClass::Heavy)),
            expect: wait1(&[
                "RAM: needs 2.0 GB, 1.0 GB free",
                "VRAM: needs 2.0 GB, 0.5 GB free",
                "CPU: needs 2 threads, 0 free",
                "GPU: heavy slot busy (python:train.py)",
                "GPU: waiting while a game runs (GTA5.exe)",
            ]),
            ..Case::default()
        },
    ];
    for case in &cases {
        check(case);
    }
}

#[test]
fn decide_exclusive_table() {
    let huge_ram = res(12 * GB, 0, 1, GpuClass::None);
    let cases = vec![
        Case {
            name: "RAM larger than usable runs alone on an empty ledger",
            queue: only(1, huge_ram),
            expect: Expect::Admit { exclusive: true },
            ..Case::default()
        },
        Case {
            name: "exclusive admission ignores real free memory",
            snap: machine(GB, 10 * GB),
            queue: only(1, huge_ram),
            expect: Expect::Admit { exclusive: true },
            ..Case::default()
        },
        Case {
            name: "VRAM larger than usable runs alone",
            queue: only(1, res(GB, 10 * GB, 1, GpuClass::Light)),
            expect: Expect::Admit { exclusive: true },
            ..Case::default()
        },
        Case {
            name: "CPU larger than the thread budget runs alone",
            queue: only(1, res(GB, 0, 32, GpuClass::None)),
            expect: Expect::Admit { exclusive: true },
            ..Case::default()
        },
        Case {
            name: "integrated GPU: RAM + VRAM larger than usable RAM runs alone",
            snap: SystemSnapshot { gpu: Some(gpu(128, 0, true)), ..idle() },
            queue: only(1, res(6 * GB, 6 * GB, 1, GpuClass::Light)),
            expect: Expect::Admit { exclusive: true },
            ..Case::default()
        },
        Case {
            name: "heavy job with zero heavy slots runs alone",
            cfg: cfg_with(|c| c.gpu.heavy_slots = 0),
            queue: only(1, res(GB, GB, 1, GpuClass::Heavy)),
            expect: Expect::Admit { exclusive: true },
            ..Case::default()
        },
        Case {
            name: "oversized job waits for running jobs",
            running: vec![running(8, "a", small()), running(9, "b", small())],
            queue: only(1, huge_ram),
            expect: wait1(&[
                "exclusive: larger than the machine (RAM 12.0 GB > 9.5 GB usable); runs alone once nothing else runs (2 running)",
            ]),
            ..Case::default()
        },
        Case {
            name: "oversized on several resources lists each",
            running: vec![running(9, "a", small())],
            queue: only(1, res(12 * GB, 12 * GB, 20, GpuClass::Light)),
            expect: wait1(&[
                "exclusive: larger than the machine (RAM 12.0 GB > 9.5 GB usable, VRAM 12.0 GB > 9.5 GB usable, \
                 CPU 20 threads > 16); runs alone once nothing else runs (1 running)",
            ]),
            ..Case::default()
        },
        Case {
            name: "game rule still applies to an exclusive heavy job",
            game: Some("GTA5.exe"),
            queue: only(1, res(12 * GB, GB, 1, GpuClass::Heavy)),
            expect: wait1(&["GPU: waiting while a game runs (GTA5.exe)"]),
            ..Case::default()
        },
        Case {
            name: "nothing else starts while an exclusive job runs",
            running: vec![Ticket { exclusive: true, ..running(9, "big", huge_ram) }],
            queue: only(1, res(0, 0, 1, GpuClass::None)),
            expect: wait1(&["exclusive: big runs alone"]),
            ..Case::default()
        },
        Case {
            name: "exclusive running job plus a real shortage gives both reasons",
            running: vec![Ticket { exclusive: true, ..running(9, "big", huge_ram) }],
            queue: only(1, res(GB, 0, 1, GpuClass::None)),
            expect: wait1(&["exclusive: big runs alone", "RAM: needs 1.0 GB, 0.0 GB free"]),
            ..Case::default()
        },
    ];
    for case in &cases {
        check(case);
    }
}

#[test]
fn decide_order_table() {
    let starve_ms = 300 * 1000;
    let blocked = res(20 * GB, 0, 1, GpuClass::None);
    let cases = vec![
        Case {
            name: "oldest ticket is admitted",
            queue: vec![waiting(1, small(), NOW - 10), waiting(2, small(), NOW)],
            candidate: 1,
            ..Case::default()
        },
        Case {
            name: "backfill: younger job jumps an older one that is not starved",
            running: vec![running(9, "a", small())],
            queue: vec![waiting(1, blocked, NOW - 1000), waiting(2, small(), NOW)],
            candidate: 2,
            ..Case::default()
        },
        Case {
            name: "backfill allowed exactly at the starvation limit",
            running: vec![running(9, "a", small())],
            queue: vec![waiting(1, blocked, NOW - starve_ms), waiting(2, small(), NOW)],
            candidate: 2,
            ..Case::default()
        },
        Case {
            name: "backfill blocked once an older job starved",
            running: vec![running(9, "a", small())],
            queue: vec![waiting(1, blocked, NOW - starve_ms - 1), waiting(2, small(), NOW)],
            candidate: 2,
            expect: Expect::Wait { position: 2, total: 2, reasons: &["queue: 1 older job first"] },
            ..Case::default()
        },
        Case {
            name: "any starved older job holds the queue",
            queue: vec![
                waiting(1, small(), NOW - 10),
                waiting(2, blocked, NOW - starve_ms - 5),
                waiting(3, small(), NOW),
                waiting(4, small(), NOW),
            ],
            candidate: 3,
            expect: Expect::Wait { position: 3, total: 4, reasons: &["queue: 2 older jobs first"] },
            ..Case::default()
        },
        Case {
            name: "a starved younger job does not hold an older one",
            queue: vec![waiting(1, small(), NOW), waiting(2, small(), NOW - starve_ms - 5)],
            candidate: 1,
            ..Case::default()
        },
        Case {
            name: "starvation 0 means strict FIFO",
            cfg: cfg_with(|c| c.queue.starvation_s = 0),
            queue: vec![waiting(1, blocked, NOW - 1), waiting(2, small(), NOW)],
            candidate: 2,
            expect: Expect::Wait { position: 2, total: 2, reasons: &["queue: 1 older job first"] },
            ..Case::default()
        },
        Case {
            name: "the oldest ticket is never held by the queue",
            cfg: cfg_with(|c| c.queue.starvation_s = 0),
            queue: vec![waiting(1, small(), NOW - starve_ms * 10), waiting(2, small(), NOW)],
            candidate: 1,
            ..Case::default()
        },
        Case {
            name: "resource and queue reasons together, with position",
            running: vec![running(9, "a", res(9 * GB, 0, 1, GpuClass::None))],
            queue: vec![
                waiting(1, blocked, NOW - starve_ms - 1),
                waiting(2, small(), NOW),
                waiting(3, res(2 * GB, 0, 1, GpuClass::None), NOW),
            ],
            candidate: 3,
            expect: Expect::Wait {
                position: 3,
                total: 3,
                reasons: &["RAM: needs 2.0 GB, 0.5 GB free", "queue: 2 older jobs first"],
            },
            ..Case::default()
        },
        Case {
            name: "starved older job also holds an exclusive candidate",
            queue: vec![waiting(1, small(), NOW - starve_ms - 1), waiting(2, blocked, NOW)],
            candidate: 2,
            expect: Expect::Wait { position: 2, total: 2, reasons: &["queue: 1 older job first"] },
            ..Case::default()
        },
    ];
    for case in &cases {
        check(case);
    }
}

#[test]
fn candidate_missing_from_queue_counts_as_last() {
    let queue = vec![waiting(1, small(), NOW), waiting(2, small(), NOW)];
    let candidate = waiting(3, res(20 * GB, 0, 1, GpuClass::None), NOW);
    let running = vec![running(9, "a", small())];
    let got = decide(&candidate, &queue, &running, &idle(), None, &Config::default(), NOW);
    match got {
        Decision::Wait(info) => {
            assert_eq!((info.position, info.waiting_total), (3, 3));
        }
        other => panic!("expected Wait, got {other:?}"),
    }
}

#[test]
fn reserved_total_sums_running_requests_only() {
    let tickets = vec![
        running(1, "a", res(GB, 2 * GB, 4, GpuClass::Light)),
        running(2, "b", res(3 * GB, 0, 2, GpuClass::None)),
        waiting(3, res(100 * GB, 100 * GB, 64, GpuClass::Heavy), NOW),
    ];
    assert_eq!(reserved_total(&tickets), res(4 * GB, 2 * GB, 6, GpuClass::Light));

    let with_heavy = vec![running(1, "a", res(GB, 0, 1, GpuClass::Heavy)), running(2, "b", small())];
    assert_eq!(reserved_total(&with_heavy).gpu, GpuClass::Heavy);
    assert_eq!(reserved_total(&[]), Resources::default());
}

#[test]
fn gb_formats_one_decimal() {
    let cases = [(0, "0.0"), (1024, "1.0"), (3277, "3.2"), (2970, "2.9"), (1536, "1.5"), (8 * 1024, "8.0"), (51, "0.0")];
    for (mb, want) in cases {
        assert_eq!(gb(mb), want, "{mb} MiB");
    }
}

// ---------------------------------------------------------------------------------------------
// starvation and the GPU-only exemption

const STARVED: i64 = NOW - 3_000 * 1000;

#[test]
fn starved_heavy_gpu_ticket_blocked_on_ram_holds_a_cpu_job() {
    // A heavy-GPU job (8 GB RAM + 2 GB VRAM) has waited 10x the starvation limit, blocked on RAM
    // because CPU-only jobs keep taking it. A new CPU-only job must be held for it.
    let starved = waiting(1, res(8 * GB, 2 * GB, 1, GpuClass::Heavy), STARVED);
    let cpu_job = waiting(2, res(2 * GB, 0, 1, GpuClass::None), NOW);
    let busy = [running(9, "cargo:build", res(3 * GB, 0, 4, GpuClass::None))];
    let queue = [starved.clone(), cpu_job.clone()];
    let cfg = Config::default();
    assert!(matches!(decide(&starved, &queue, &busy, &idle(), None, &cfg, NOW), Decision::Wait(_)));
    let d = decide(&cpu_job, &queue, &busy, &idle(), None, &cfg, NOW);
    assert_eq!(
        d,
        Decision::Wait(WaitInfo { position: 2, waiting_total: 2, reasons: vec!["queue: 1 older job first".into()] })
    );
}

#[test]
fn starved_heavy_gpu_ticket_waiting_only_for_the_gpu_lets_a_cpu_job_pass() {
    let cfg = Config::default();
    let gpu_job = res(2 * GB, 2 * GB, 1, GpuClass::Heavy);
    let starved = waiting(1, gpu_job, STARVED);
    let cpu_job = waiting(2, res(2 * GB, 0, 1, GpuClass::None), NOW);
    let queue = [starved.clone(), cpu_job.clone()];

    // Heavy slot busy: the starved job waits for the slot only.
    let slot_busy = [running(9, "train", res(GB, GB, 1, GpuClass::Heavy))];
    assert!(matches!(decide(&starved, &queue, &slot_busy, &idle(), None, &cfg, NOW), Decision::Wait(_)));
    assert_eq!(decide(&cpu_job, &queue, &slot_busy, &idle(), None, &cfg, NOW), Decision::Admit { exclusive: false });

    // A candidate that needs VRAM or the heavy slot is still held.
    for needs_gpu in [res(GB, 512, 1, GpuClass::Light), res(GB, 0, 1, GpuClass::Heavy)] {
        let c = waiting(2, needs_gpu, NOW);
        let q = [starved.clone(), c.clone()];
        let d = decide(&c, &q, &slot_busy, &idle(), None, &cfg, NOW);
        assert!(matches!(&d, Decision::Wait(w) if w.reasons.iter().any(|r| r.starts_with("queue:"))), "{d:?}");
    }

    // Slot busy and RAM short: not GPU-only, so the CPU job is held.
    let both = [running(9, "train", res(8 * GB, GB, 1, GpuClass::Heavy))];
    assert!(matches!(decide(&cpu_job, &queue, &both, &idle(), None, &cfg, NOW), Decision::Wait(_)));
}

#[test]
fn starved_heavy_gpu_ticket_waiting_for_a_game_lets_a_cpu_job_pass() {
    let starved = waiting(1, res(2 * GB, 2 * GB, 1, GpuClass::Heavy), STARVED);
    let cpu_job = waiting(2, small(), NOW);
    let queue = [starved.clone(), cpu_job.clone()];
    let games = cfg_with(|c| c.gpu.defer_for_games = true);
    assert!(matches!(decide(&starved, &queue, &[], &idle(), Some("GTA5.exe"), &games, NOW), Decision::Wait(_)));
    // The game is known (a heavy candidate looked) or only implied by defer_for_games.
    for game in [Some("GTA5.exe"), None] {
        assert_eq!(decide(&cpu_job, &queue, &[], &idle(), game, &games, NOW), Decision::Admit { exclusive: false });
    }
    // Without game deferral a heavy ticket that fits is about to start: keep FIFO.
    let d = decide(&cpu_job, &queue, &[], &idle(), None, &Config::default(), NOW);
    assert!(matches!(d, Decision::Wait(_)), "{d:?}");
}

#[test]
fn starved_oversized_or_cpu_short_heavy_ticket_holds_a_cpu_job() {
    let cfg = cfg_with(|c| c.gpu.defer_for_games = true);
    let cpu_job = waiting(2, small(), NOW);
    let busy = [running(9, "a", res(GB, 0, 12, GpuClass::None))];
    for starved_req in [
        res(2 * GB, 20 * GB, 1, GpuClass::Heavy), // larger than the GPU: exclusive
        res(2 * GB, GB, 8, GpuClass::Heavy),      // CPU short
    ] {
        let starved = waiting(1, starved_req, STARVED);
        let queue = [starved, cpu_job.clone()];
        let d = decide(&cpu_job, &queue, &busy, &idle(), None, &cfg, NOW);
        assert!(matches!(&d, Decision::Wait(w) if w.reasons == ["queue: 1 older job first"]), "{starved_req:?}: {d:?}");
    }
}

// ---------------------------------------------------------------------------------------------
// idle admission (`queue.idle_admit_s`)

const IDLE_LIMIT_MS: i64 = 600 * 1000;

/// 3.5 GB available; with the 0.5 GB margin 3.0 GB is really free, 9.5 GB usable.
fn crowded() -> SystemSnapshot {
    machine(3 * GB + 512, 0)
}

#[test]
fn idle_rule_admits_the_oldest_job_when_only_real_memory_is_short() {
    let cfg = Config::default();
    let job = waiting(1, res(4 * GB, 0, 1, GpuClass::None), NOW - IDLE_LIMIT_MS - 1);
    let queue = [job.clone()];
    assert_eq!(
        decide(&job, &queue, &[], &crowded(), None, &cfg, NOW),
        Decision::AdmitIdle { short: "only 3.0 GB RAM is free".into() }
    );

    // RAM and VRAM both short (the GPU has 1.5 GB of its 10 GB free).
    let gpu = waiting(1, res(4 * GB, 2 * GB, 1, GpuClass::Light), NOW - IDLE_LIMIT_MS - 1);
    let snap = machine(3 * GB + 512, 8 * GB);
    assert_eq!(
        decide(&gpu, std::slice::from_ref(&gpu), &[], &snap, None, &cfg, NOW),
        Decision::AdmitIdle { short: "only 3.0 GB RAM and 1.5 GB VRAM are free".into() }
    );
}

#[test]
fn idle_rule_does_not_apply_otherwise() {
    let job_req = res(4 * GB, 0, 1, GpuClass::None);
    let old = NOW - IDLE_LIMIT_MS - 1;
    let ram_reason = "RAM: needs 4.0 GB, 3.0 GB free";
    let wait = |position, total, reasons: &[&str]| {
        Decision::Wait(WaitInfo { position, waiting_total: total, reasons: reasons.iter().map(|r| r.to_string()).collect() })
    };

    // Not waited long enough (the limit itself is not enough either).
    let fresh = waiting(1, job_req, NOW - IDLE_LIMIT_MS);
    assert_eq!(
        decide(&fresh, std::slice::from_ref(&fresh), &[], &crowded(), None, &Config::default(), NOW),
        wait(1, 1, &[ram_reason])
    );

    // Disabled.
    let job = waiting(1, job_req, old);
    let off = cfg_with(|c| c.queue.idle_admit_s = 0);
    assert_eq!(decide(&job, std::slice::from_ref(&job), &[], &crowded(), None, &off, NOW), wait(1, 1, &[ram_reason]));

    // A rigsem job runs (it uses what it reserved).
    let busy = [running(9, "a", res(GB, 0, 1, GpuClass::None))];
    assert!(matches!(
        decide(&job, std::slice::from_ref(&job), &busy, &crowded(), None, &Config::default(), NOW),
        Decision::Wait(_)
    ));

    // Not the oldest waiting job.
    let older = waiting(1, res(9 * GB, 0, 1, GpuClass::None), NOW - 10);
    let second = waiting(2, job_req, old);
    let queue = [older, second.clone()];
    assert_eq!(decide(&second, &queue, &[], &crowded(), None, &Config::default(), NOW), wait(2, 2, &[ram_reason]));

    // The game rule still applies.
    let heavy = waiting(1, res(4 * GB, GB, 1, GpuClass::Heavy), old);
    let d = decide(&heavy, std::slice::from_ref(&heavy), &[], &crowded(), Some("GTA5.exe"), &Config::default(), NOW);
    assert_eq!(d, wait(1, 1, &[ram_reason, "GPU: waiting while a game runs (GTA5.exe)"]));
}

// ---------------------------------------------------------------------------------------------
// FIFO for jobs that fit: older tickets that would start now are reserved first

#[test]
fn decide_fits_first_table() {
    let gb4 = res(4 * GB, 0, 1, GpuClass::None);
    let starve_ms = 300 * 1000;
    // 4.5 GB really free beside a 4 GB lease that uses what it holds (ledger: 5.5 GB free).
    let boundary = machine(5 * GB, 0);
    let lease = || vec![running(9, "a", gb4)];
    let heavy_old = res(6 * GB, 2 * GB, 1, GpuClass::Heavy);
    let defer = || cfg_with(|c| c.gpu.defer_for_games = true);
    let cases = vec![
        Case {
            name: "equal size at the boundary: the old job is admitted",
            snap: boundary.clone(),
            running: lease(),
            queue: vec![waiting(1, gb4, NOW - 1000), waiting(2, gb4, NOW)],
            candidate: 1,
            ..Case::default()
        },
        Case {
            name: "equal size at the boundary: the young job waits for the old one",
            snap: boundary.clone(),
            running: lease(),
            queue: vec![waiting(1, gb4, NOW - 1000), waiting(2, gb4, NOW)],
            candidate: 2,
            expect: Expect::Wait { position: 2, total: 2, reasons: &["queue: 1 older job fits first"] },
            ..Case::default()
        },
        Case {
            name: "backfill: the old job does not fit, the young one does",
            snap: boundary.clone(),
            running: lease(),
            queue: vec![waiting(1, res(5 * GB, 0, 1, GpuClass::None), NOW - 1000), waiting(2, gb4, NOW)],
            candidate: 2,
            ..Case::default()
        },
        Case {
            name: "both fit together",
            snap: boundary.clone(),
            running: lease(),
            queue: vec![
                waiting(1, res(3 * GB, 0, 1, GpuClass::None), NOW - 1000),
                waiting(2, res(GB, 0, 1, GpuClass::None), NOW),
            ],
            candidate: 2,
            ..Case::default()
        },
        Case {
            name: "the CPU budget is reserved too",
            queue: vec![
                waiting(1, res(GB, 0, 10, GpuClass::None), NOW - 1000),
                waiting(2, res(GB, 0, 10, GpuClass::None), NOW),
            ],
            candidate: 2,
            expect: Expect::Wait { position: 2, total: 2, reasons: &["queue: 1 older job fits first"] },
            ..Case::default()
        },
        Case {
            name: "several older jobs fit and together leave too little",
            queue: vec![
                waiting(1, gb4, NOW - 30),
                waiting(2, gb4, NOW - 20),
                waiting(3, gb4, NOW - 10), // does not fit after the first two
                waiting(4, res(2 * GB, 0, 1, GpuClass::None), NOW),
            ],
            candidate: 4,
            expect: Expect::Wait { position: 4, total: 4, reasons: &["queue: 2 older jobs fit first"] },
            ..Case::default()
        },
        Case {
            name: "several older jobs fit and a small job still backfills past one that does not",
            queue: vec![
                waiting(1, gb4, NOW - 30),
                waiting(2, gb4, NOW - 20),
                waiting(3, gb4, NOW - 10),
                waiting(4, res(GB, 0, 1, GpuClass::None), NOW),
            ],
            candidate: 4,
            ..Case::default()
        },
        Case {
            name: "a shortage of its own is the only reason",
            snap: boundary.clone(),
            running: lease(),
            queue: vec![waiting(1, gb4, NOW - 1000), waiting(2, res(5 * GB, 0, 1, GpuClass::None), NOW)],
            candidate: 2,
            expect: Expect::Wait { position: 2, total: 2, reasons: &["RAM: needs 5.0 GB, 4.5 GB free"] },
            ..Case::default()
        },
        // Starvation.
        Case {
            name: "a starved old job that fits gives the starvation reason only",
            snap: boundary.clone(),
            running: lease(),
            queue: vec![waiting(1, gb4, NOW - starve_ms - 1), waiting(2, gb4, NOW)],
            candidate: 2,
            expect: Expect::Wait { position: 2, total: 2, reasons: &["queue: 1 older job first"] },
            ..Case::default()
        },
        // Exclusive.
        Case {
            name: "an oversized old job starts alone on an empty ledger, so the young one waits",
            queue: vec![waiting(1, res(12 * GB, 0, 1, GpuClass::None), NOW - 1000), waiting(2, small(), NOW)],
            candidate: 2,
            expect: Expect::Wait { position: 2, total: 2, reasons: &["queue: 1 older job fits first"] },
            ..Case::default()
        },
        Case {
            name: "an oversized old job cannot start while jobs run: backfill",
            running: vec![running(9, "a", small())],
            queue: vec![waiting(1, res(12 * GB, 0, 1, GpuClass::None), NOW - 1000), waiting(2, small(), NOW)],
            candidate: 2,
            ..Case::default()
        },
        // Heavy GPU and games.
        Case {
            name: "an old heavy job takes the heavy slot first",
            queue: vec![
                waiting(1, res(GB, GB, 1, GpuClass::Heavy), NOW - 1000),
                waiting(2, res(GB, GB, 1, GpuClass::Heavy), NOW),
            ],
            candidate: 2,
            expect: Expect::Wait { position: 2, total: 2, reasons: &["queue: 1 older job fits first"] },
            ..Case::default()
        },
        Case {
            name: "an old heavy job that fits holds RAM a CPU job needs",
            queue: vec![waiting(1, heavy_old, NOW - 1000), waiting(2, gb4, NOW)],
            candidate: 2,
            expect: Expect::Wait { position: 2, total: 2, reasons: &["queue: 1 older job fits first"] },
            ..Case::default()
        },
        Case {
            name: "an old heavy job behind a busy heavy slot is passed",
            running: vec![running(9, "train", res(GB, GB, 1, GpuClass::Heavy))],
            queue: vec![waiting(1, heavy_old, NOW - 1000), waiting(2, gb4, NOW)],
            candidate: 2,
            ..Case::default()
        },
        Case {
            name: "an old heavy job waiting for a game is passed",
            game: Some("GTA5.exe"),
            queue: vec![waiting(1, heavy_old, NOW - 1000), waiting(2, gb4, NOW)],
            candidate: 2,
            ..Case::default()
        },
        Case {
            name: "with game deferral a CPU job cannot know about games and passes an old heavy job",
            cfg: defer(),
            queue: vec![waiting(1, heavy_old, NOW - 1000), waiting(2, gb4, NOW)],
            candidate: 2,
            ..Case::default()
        },
        Case {
            name: "with game deferral a heavy candidate knows there is no game",
            cfg: defer(),
            queue: vec![
                waiting(1, res(GB, GB, 1, GpuClass::Heavy), NOW - 1000),
                waiting(2, res(GB, GB, 1, GpuClass::Heavy), NOW),
            ],
            candidate: 2,
            expect: Expect::Wait { position: 2, total: 2, reasons: &["queue: 1 older job fits first"] },
            ..Case::default()
        },
    ];
    for case in &cases {
        check(case);
    }
}

#[test]
fn fits_first_skips_an_older_job_held_by_a_starved_one() {
    // The heavy slot is busy, so the starved heavy job waits only for the GPU. It holds the
    // light GPU job (which needs VRAM) but not the CPU job; the light job therefore does not
    // start and must not hold the CPU job either.
    let slot_busy = [running(9, "train", res(GB, GB, 1, GpuClass::Heavy))];
    let snap = machine(5 * GB + 512, 0); // 5 GB really free
    let light = waiting(2, res(4 * GB, 512, 1, GpuClass::Light), NOW - 1000);
    let cpu_job = waiting(3, res(4 * GB, 0, 1, GpuClass::None), NOW);
    let cfg = Config::default();
    let decide_cpu = |heavy_enqueued: i64| {
        let heavy = waiting(1, res(2 * GB, 2 * GB, 1, GpuClass::Heavy), heavy_enqueued);
        let queue = [heavy, light.clone(), cpu_job.clone()];
        decide(&cpu_job, &queue, &slot_busy, &snap, None, &cfg, NOW)
    };
    assert_eq!(decide_cpu(STARVED), Decision::Admit { exclusive: false });
    // Not starved: the light job is about to start, so the CPU job waits for it.
    assert_eq!(
        decide_cpu(NOW - 2000),
        Decision::Wait(WaitInfo { position: 3, waiting_total: 3, reasons: vec!["queue: 1 older job fits first".into()] })
    );
}

#[test]
fn fits_first_counts_an_old_job_the_idle_rule_would_start() {
    // Nothing of rigsem runs and 3.0 GB is really free. The old 4 GB job has waited past
    // `queue.idle_admit_s`, so it starts at its next poll; the young 2 GB job waits for it.
    // With the defaults such a job has also starved (600 s > 300 s) and the starvation reason
    // wins, so a long starvation limit isolates the idle rule here.
    let patient = cfg_with(|c| c.queue.starvation_s = 3600);
    let young = waiting(2, res(2 * GB, 0, 1, GpuClass::None), NOW);
    let go = |old_enqueued: i64, cfg: &Config| {
        let queue = [waiting(1, res(4 * GB, 0, 1, GpuClass::None), old_enqueued), young.clone()];
        decide(&young, &queue, &[], &crowded(), None, cfg, NOW)
    };
    let fits_first =
        Decision::Wait(WaitInfo { position: 2, waiting_total: 2, reasons: vec!["queue: 1 older job fits first".into()] });
    assert_eq!(go(NOW - IDLE_LIMIT_MS - 1, &patient), fits_first);
    let starved =
        Decision::Wait(WaitInfo { position: 2, waiting_total: 2, reasons: vec!["queue: 1 older job first".into()] });
    assert_eq!(go(NOW - IDLE_LIMIT_MS - 1, &Config::default()), starved);
    // Not due yet, or the idle rule is off: the old job does not start, so the young one may.
    assert_eq!(go(NOW - IDLE_LIMIT_MS, &patient), Decision::Admit { exclusive: false });
    let off = cfg_with(|c| {
        c.queue.starvation_s = 3600;
        c.queue.idle_admit_s = 0;
    });
    assert_eq!(go(NOW - IDLE_LIMIT_MS - 1, &off), Decision::Admit { exclusive: false });
}

// ---------------------------------------------------------------------------------------------
// power rules ([power])

fn with_power(power: PowerState) -> SystemSnapshot {
    SystemSnapshot { power, ..idle() }
}

fn thermal(level: u8) -> PowerState {
    PowerState { thermal_level: Some(level), ..Default::default() }
}

fn battery(percent: u8, on_battery: bool) -> PowerState {
    PowerState { on_battery: Some(on_battery), battery_percent: Some(percent), ..Default::default() }
}

fn thermal_cfg(level: ThermalDefer) -> PowerConfig {
    PowerConfig { defer_on_thermal: level, ..Default::default() }
}

#[test]
fn power_hold_thermal_levels() {
    let heavy = thermal_cfg(ThermalDefer::Heavy);
    assert!(power_hold(&thermal(0), &heavy).is_empty());
    assert!(power_hold(&thermal(1), &heavy).is_empty());
    assert_eq!(power_hold(&thermal(2), &heavy), ["power: thermal pressure heavy"]);
    assert_eq!(power_hold(&thermal(3), &heavy), ["power: thermal pressure trapping"]);
    assert_eq!(power_hold(&thermal(4), &heavy), ["power: thermal pressure sleeping"]);
    assert_eq!(power_hold(&thermal(1), &thermal_cfg(ThermalDefer::Moderate)), ["power: thermal pressure moderate"]);
    assert!(power_hold(&thermal(2), &thermal_cfg(ThermalDefer::Trapping)).is_empty());
    // Off never holds, and an unknown level never holds.
    assert!(power_hold(&thermal(4), &thermal_cfg(ThermalDefer::Off)).is_empty());
    assert!(power_hold(&PowerState::default(), &heavy).is_empty());
}

#[test]
fn power_hold_battery() {
    let cfg = PowerConfig { min_battery_percent: 20, ..Default::default() };
    assert_eq!(power_hold(&battery(18, true), &cfg), ["power: on battery 18 % (below 20 %)"]);
    assert!(power_hold(&battery(20, true), &cfg).is_empty());
    assert!(power_hold(&battery(90, true), &cfg).is_empty());
    // On AC power a low charge does not hold: the battery is charging.
    assert!(power_hold(&battery(5, false), &cfg).is_empty());
    // Unknown source or charge fails open; 0 turns the rule off.
    assert!(power_hold(&PowerState { battery_percent: Some(5), ..Default::default() }, &cfg).is_empty());
    assert!(power_hold(&PowerState { on_battery: Some(true), ..Default::default() }, &cfg).is_empty());
    assert!(power_hold(&battery(5, true), &PowerConfig::default()).is_empty());
}

#[test]
fn power_hold_low_power_mode_and_several_reasons() {
    let lpm = PowerState { low_power_mode: Some(true), ..Default::default() };
    let on = PowerConfig { defer_in_low_power_mode: true, ..Default::default() };
    assert_eq!(power_hold(&lpm, &on), ["power: Low Power Mode is on"]);
    assert!(power_hold(&lpm, &PowerConfig::default()).is_empty());
    assert!(power_hold(&PowerState { low_power_mode: Some(false), ..Default::default() }, &on).is_empty());

    let all =
        PowerConfig { defer_on_thermal: ThermalDefer::Moderate, min_battery_percent: 50, defer_in_low_power_mode: true };
    let state =
        PowerState { thermal_level: Some(2), on_battery: Some(true), battery_percent: Some(30), low_power_mode: Some(true) };
    assert_eq!(
        power_hold(&state, &all),
        ["power: thermal pressure heavy", "power: on battery 30 % (below 50 %)", "power: Low Power Mode is on"]
    );
}

#[test]
fn power_rules_hold_a_new_job_that_would_otherwise_start() {
    let job = waiting(1, small(), NOW);
    let queue = [job.clone()];
    let snap = with_power(thermal(2));

    // Nothing is on: the job starts whatever the machine reports.
    assert_eq!(decide(&job, &queue, &[], &snap, None, &Config::default(), NOW), Decision::Admit { exclusive: false });

    let cfg = cfg_with(|c| c.power.defer_on_thermal = ThermalDefer::Heavy);
    assert_eq!(
        decide(&job, &queue, &[], &snap, None, &cfg, NOW),
        Decision::Wait(WaitInfo { position: 1, waiting_total: 1, reasons: vec!["power: thermal pressure heavy".into()] })
    );
    // The condition clears: the same job starts.
    assert_eq!(decide(&job, &queue, &[], &with_power(thermal(1)), None, &cfg, NOW), Decision::Admit { exclusive: false });
}

#[test]
fn power_hold_keeps_position_and_never_touches_running_jobs() {
    let cfg = cfg_with(|c| c.power.min_battery_percent = 20);
    let snap = with_power(battery(15, true));
    let running = [running(1, "build", small())];
    let queue = [waiting(2, small(), NOW - 10), waiting(3, small(), NOW)];
    for (i, t) in queue.iter().enumerate() {
        assert_eq!(
            decide(t, &queue, &running, &snap, None, &cfg, NOW),
            Decision::Wait(WaitInfo {
                position: i as u32 + 1,
                waiting_total: 2,
                reasons: vec!["power: on battery 15 % (below 20 %)".into()]
            })
        );
    }
}

#[test]
fn power_hold_beats_the_idle_rule() {
    let cfg = cfg_with(|c| c.power.defer_in_low_power_mode = true);
    let job = waiting(1, res(4 * GB, 0, 1, GpuClass::None), NOW - IDLE_LIMIT_MS - 1);
    let queue = [job.clone()];
    let snap = SystemSnapshot { power: PowerState { low_power_mode: Some(true), ..Default::default() }, ..crowded() };
    assert!(matches!(decide(&job, &queue, &[], &snap, None, &cfg, NOW), Decision::Wait(_)));
    let calm = SystemSnapshot { power: PowerState::default(), ..snap };
    assert!(matches!(decide(&job, &queue, &[], &calm, None, &cfg, NOW), Decision::AdmitIdle { .. }));
}
