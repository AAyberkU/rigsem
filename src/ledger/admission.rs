//! Pure admission logic: no I/O, fully unit-tested.
//! The rules are specified in docs/DESIGN.md "Admission".

use super::{Ticket, TicketState, WaitInfo};
use crate::config::{Config, PowerConfig};
use crate::types::{GpuClass, LiveUsage, PowerState, Resources, SystemSnapshot};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum Decision {
    Admit {
        exclusive: bool,
    },
    /// Admitted by the idle rule (`queue.idle_admit_s`): no rigsem job runs, the candidate is
    /// the oldest waiting ticket and has waited long enough, so it starts although the machine
    /// reports less free memory than it reserved. `short` says what was free, e.g.
    /// "only 3.1 GB RAM is free".
    AdmitIdle {
        short: String,
    },
    Wait(WaitInfo),
}

/// Capacity numbers derived from a snapshot and the config (all MiB / threads).
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct Capacity {
    /// Total RAM minus the margin.
    pub ram_usable_mb: u64,
    /// Available RAM minus the margin minus what running leases reserved but do not use yet.
    pub ram_free_now_mb: u64,
    /// Dedicated VRAM minus the margin (0 when there is no discrete GPU).
    pub vram_usable_mb: u64,
    pub vram_free_now_mb: u64,
    pub cpu_threads: u32,
    pub heavy_slots: u32,
    /// True when VRAM requests are charged to RAM (no GPU, or an integrated one).
    pub vram_is_ram: bool,
}

/// Memory one ticket is charged for, after folding VRAM into RAM when the GPU has none.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct Mem {
    ram: u64,
    vram: u64,
}

impl Mem {
    fn requested(r: &Resources, vram_is_ram: bool) -> Mem {
        Self::charge(r.ram_mb, r.vram_mb, vram_is_ram)
    }

    fn used(u: &LiveUsage, vram_is_ram: bool) -> Mem {
        Self::charge(u.ram_mb, u.vram_mb, vram_is_ram)
    }

    fn charge(ram: u64, vram: u64, vram_is_ram: bool) -> Mem {
        if vram_is_ram { Mem { ram: ram.saturating_add(vram), vram: 0 } } else { Mem { ram, vram } }
    }

    fn add(self, other: Mem) -> Mem {
        Mem { ram: self.ram.saturating_add(other.ram), vram: self.vram.saturating_add(other.vram) }
    }

    /// Reserved but not (yet) used: the part Windows still reports as available.
    fn unused_by(self, used: Mem) -> Mem {
        Mem { ram: self.ram.saturating_sub(used.ram), vram: self.vram.saturating_sub(used.vram) }
    }
}

/// Compute capacity. `running` are the Running tickets (their reservations and live usage).
pub fn capacity(snap: &SystemSnapshot, running: &[Ticket], cfg: &Config) -> Capacity {
    let vram_is_ram = snap.gpu.as_ref().is_none_or(|g| g.info.integrated);
    let unused = running.iter().fold(Mem::default(), |acc, t| {
        acc.add(Mem::requested(&t.request, vram_is_ram).unused_by(Mem::used(&t.usage, vram_is_ram)))
    });

    let ram_margin = percent_of(snap.ram_total_mb, cfg.ram.margin_percent);
    let ram_usable_mb = snap.ram_total_mb.saturating_sub(ram_margin);
    let ram_free_now_mb = snap.ram_available_mb.saturating_sub(ram_margin).saturating_sub(unused.ram);

    let (vram_usable_mb, vram_free_now_mb) = match snap.gpu.as_ref().filter(|_| !vram_is_ram) {
        Some(gpu) => {
            let total = gpu.info.dedicated_total_mb;
            let margin = percent_of(total, cfg.vram.margin_percent);
            let free = total.saturating_sub(gpu.dedicated_used_mb).saturating_sub(margin).saturating_sub(unused.vram);
            (total.saturating_sub(margin), free)
        }
        None => (0, 0),
    };

    Capacity {
        ram_usable_mb,
        ram_free_now_mb,
        vram_usable_mb,
        vram_free_now_mb,
        cpu_threads: cpu_threads(snap.logical_cpus, cfg.cpu.oversubscribe),
        heavy_slots: cfg.gpu.heavy_slots,
        vram_is_ram,
    }
}

/// Decide whether `candidate` (a Waiting ticket) may start.
/// `queue` = all Waiting tickets in queue order (includes the candidate).
/// `running` = all Running tickets. `game` = name of a running game when the config defers
/// heavy GPU jobs for games (None otherwise).
pub fn decide(
    candidate: &Ticket,
    queue: &[Ticket],
    running: &[Ticket],
    snap: &SystemSnapshot,
    game: Option<&str>,
    cfg: &Config,
    now_ms: i64,
) -> Decision {
    let cap = capacity(snap, running, cfg);
    let req = &candidate.request;
    let oversized = oversized_parts(req, &cap);
    let mut reasons = Vec::new();
    let mut blocks = Vec::new();

    if oversized.is_empty() {
        if let Some(lone) = running.iter().find(|t| t.exclusive) {
            reasons.push(format!("exclusive: {} runs alone", lone.kind));
        }
        blocks = fit_reasons(req, running, &cap);
        reasons.extend(blocks.iter().map(|b| b.text.clone()));
    } else if !running.is_empty() {
        reasons.push(format!(
            "exclusive: larger than the machine ({}); runs alone once nothing else runs ({} running)",
            oversized.join(", "),
            running.len()
        ));
    }
    if let Some(game) = game.filter(|_| req.gpu == GpuClass::Heavy) {
        reasons.push(format!("GPU: waiting while a game runs ({game})"));
    }

    let place = QueuePlace::of(candidate, queue, now_ms, cfg.queue.starvation_s, |older| {
        blocked_only_by_gpu(older, running, &cap, game, cfg)
    });
    // Opt-in power rules hold every new job, whatever it needs; nothing else is worth saying then.
    let hold = power_hold(&snap.power, &cfg.power);
    if !hold.is_empty() {
        return Decision::Wait(WaitInfo { position: place.position, waiting_total: place.waiting_total, reasons: hold });
    }
    if place.held {
        reasons.push(format!("queue: {} first", count(place.older, "older job", "older jobs")));
    } else if reasons.is_empty() && place.older > 0 {
        let env = Env::new(candidate, snap, game, cfg, now_ms);
        let first = fits_first(candidate, &queue[..place.older], running, &env);
        if first > 0 {
            let verb = if first == 1 { "fits" } else { "fit" };
            reasons.push(format!("queue: {} {verb} first", count(first, "older job", "older jobs")));
        }
    }

    // Only real free memory is short (no other reason): memory held by programs outside
    // rigsem must not keep the oldest job waiting forever while nothing of rigsem runs.
    let only_real_memory = !blocks.is_empty()
        && reasons.len() == blocks.len()
        && blocks.iter().all(|b| b.real_memory)
        && ledger_fits(req, running, &cap);
    if only_real_memory && idle_admit(candidate, running, place.older == 0, cfg, now_ms) {
        return Decision::AdmitIdle { short: short_memory(&blocks) };
    }

    if reasons.is_empty() {
        Decision::Admit { exclusive: !oversized.is_empty() }
    } else {
        Decision::Wait(WaitInfo { position: place.position, waiting_total: place.waiting_total, reasons })
    }
}

/// Why the power rules (`[power]`) hold new jobs now, one reason per rule that applies. Empty
/// when none is on or the machine reports nothing: an unknown value never holds a job.
pub fn power_hold(power: &PowerState, cfg: &PowerConfig) -> Vec<String> {
    let mut reasons = Vec::new();
    let hot = cfg.defer_on_thermal.threshold_level().zip(power.thermal_level).filter(|(min, level)| level >= min);
    if let Some((_, level)) = hot {
        reasons.push(format!("power: thermal pressure {}", PowerState::thermal_name(level)));
    }
    let low = power
        .battery_percent
        .filter(|p| cfg.min_battery_percent > 0 && power.on_battery == Some(true) && *p < cfg.min_battery_percent);
    if let Some(pct) = low {
        reasons.push(format!("power: on battery {pct} % (below {} %)", cfg.min_battery_percent));
    }
    if cfg.defer_in_low_power_mode && power.low_power_mode == Some(true) {
        reasons.push("power: Low Power Mode is on".to_string());
    }
    reasons
}

/// The idle rule: no rigsem job runs, the candidate is the oldest waiting ticket and it has
/// waited longer than `queue.idle_admit_s` (0 disables).
fn idle_admit(candidate: &Ticket, running: &[Ticket], oldest: bool, cfg: &Config, now_ms: i64) -> bool {
    let limit_ms = i64::try_from(cfg.queue.idle_admit_s.saturating_mul(1000)).unwrap_or(i64::MAX);
    cfg.queue.idle_admit_s > 0 && running.is_empty() && oldest && now_ms.saturating_sub(candidate.enqueued_at_ms) > limit_ms
}

/// What the checks of one decision share.
struct Env<'a> {
    snap: &'a SystemSnapshot,
    game: Option<&'a str>,
    /// False when `game` is None only because nobody looked: games are detected for heavy-GPU
    /// candidates, so for other candidates a game may run while `gpu.defer_for_games` is on.
    game_known: bool,
    cfg: &'a Config,
    now_ms: i64,
}

impl<'a> Env<'a> {
    fn new(candidate: &Ticket, snap: &'a SystemSnapshot, game: Option<&'a str>, cfg: &'a Config, now_ms: i64) -> Self {
        let game_known = game.is_some() || candidate.request.gpu == GpuClass::Heavy || !cfg.gpu.defer_for_games;
        Env { snap, game, game_known, cfg, now_ms }
    }
}

/// FIFO for jobs that fit: the older waiting tickets that would start right now (same rules,
/// the candidate's snapshot) are reserved virtually, in queue order. Returns how many were
/// reserved when the candidate no longer fits after them, else 0.
fn fits_first(candidate: &Ticket, older: &[Ticket], running: &[Ticket], env: &Env) -> usize {
    let mut sim = running.to_vec();
    let mut still_waiting: Vec<&Ticket> = Vec::new();
    for (i, t) in older.iter().enumerate() {
        match starts_now(t, i == 0, &still_waiting, &sim, env) {
            Some(exclusive) => sim.push(Ticket { exclusive, usage: LiveUsage::default(), ..t.clone() }),
            None => still_waiting.push(t),
        }
    }
    let reserved = sim.len() - running.len();
    if reserved == 0 || starts_now(candidate, false, &[], &sim, env).is_some() { 0 } else { reserved }
}

/// Would waiting ticket `t` start now beside `running`? Some(exclusive) when it would.
/// `oldest`: no older ticket waits (the idle rule may apply). `older_waiting`: the older
/// tickets that stay waiting (a starved one may hold `t`).
fn starts_now(t: &Ticket, oldest: bool, older_waiting: &[&Ticket], running: &[Ticket], env: &Env) -> Option<bool> {
    let cap = capacity(env.snap, running, env.cfg);
    let req = &t.request;
    if req.gpu == GpuClass::Heavy && (env.game.is_some() || !env.game_known) {
        return None;
    }
    let exclusive = !oversized_parts(req, &cap).is_empty();
    if exclusive {
        if !running.is_empty() {
            return None;
        }
    } else {
        if running.iter().any(|r| r.exclusive) {
            return None;
        }
        let blocks = fit_reasons(req, running, &cap);
        let idle = !blocks.is_empty()
            && blocks.iter().all(|b| b.real_memory)
            && ledger_fits(req, running, &cap)
            && idle_admit(t, running, oldest, env.cfg, env.now_ms);
        if !blocks.is_empty() && !idle {
            return None;
        }
    }
    let held = held_by_starved(t, older_waiting.iter().copied(), env.now_ms, env.cfg.queue.starvation_s, |o| {
        blocked_only_by_gpu(o, running, &cap, env.game, env.cfg)
    });
    (!held).then_some(exclusive)
}

/// "only 3.1 GB RAM is free", "only 3.1 GB RAM and 2.0 GB VRAM are free".
fn short_memory(blocks: &[Block]) -> String {
    let parts: Vec<String> = blocks.iter().map(|b| format!("{} GB {}", gb(b.free_mb), b.resource)).collect();
    format!("only {} {} free", parts.join(" and "), if parts.len() == 1 { "is" } else { "are" })
}

pub fn reserved_total(tickets: &[Ticket]) -> Resources {
    tickets.iter().filter(|t| t.state == TicketState::Running).fold(Resources::default(), |acc, t| Resources {
        ram_mb: acc.ram_mb.saturating_add(t.request.ram_mb),
        vram_mb: acc.vram_mb.saturating_add(t.request.vram_mb),
        cpu_threads: acc.cpu_threads.saturating_add(t.request.cpu_threads),
        gpu: max_gpu(acc.gpu, t.request.gpu),
    })
}

/// Format MiB as GB with one decimal (1 GB = 1024 MiB), e.g. 3277 -> "3.2".
pub fn gb(mb: u64) -> String {
    format!("{:.1}", mb as f64 / 1024.0)
}

/// The parts of a request that exceed what the machine can ever free, e.g.
/// "RAM 40.0 GB > 30.4 GB usable". Empty when the request can fit some day.
fn oversized_parts(req: &Resources, cap: &Capacity) -> Vec<String> {
    let mem = Mem::requested(req, cap.vram_is_ram);
    let mut parts = Vec::new();
    if mem.ram > cap.ram_usable_mb {
        parts.push(format!("RAM {} GB > {} GB usable", gb(mem.ram), gb(cap.ram_usable_mb)));
    }
    if !cap.vram_is_ram && mem.vram > cap.vram_usable_mb {
        parts.push(format!("VRAM {} GB > {} GB usable", gb(mem.vram), gb(cap.vram_usable_mb)));
    }
    if req.cpu_threads > cap.cpu_threads {
        parts.push(format!("CPU {} > {}", count(req.cpu_threads as usize, "thread", "threads"), cap.cpu_threads));
    }
    if req.gpu == GpuClass::Heavy && cap.heavy_slots == 0 {
        parts.push("heavy GPU with 0 heavy slots".to_string());
    }
    parts
}

/// One resource the candidate does not fit into right now.
struct Block {
    /// "RAM", "VRAM", "CPU" or "GPU".
    resource: &'static str,
    text: String,
    /// What is free of this resource (MiB; memory only).
    free_mb: u64,
    /// A memory check that fails on what the machine really has free.
    real_memory: bool,
}

/// One reason per resource the candidate does not fit into right now. "Free" is the smaller
/// of what the ledger has not handed out and what the machine really has free.
fn fit_reasons(req: &Resources, running: &[Ticket], cap: &Capacity) -> Vec<Block> {
    let mem = Mem::requested(req, cap.vram_is_ram);
    let reserved = reserved_mem(running, cap.vram_is_ram);
    let mut blocks = Vec::new();

    let ram_free = cap.ram_usable_mb.saturating_sub(reserved.ram).min(cap.ram_free_now_mb);
    if mem.ram > ram_free {
        blocks.push(Block {
            resource: "RAM",
            text: format!("RAM: needs {} GB, {} GB free", gb(mem.ram), gb(ram_free)),
            free_mb: ram_free,
            real_memory: mem.ram > cap.ram_free_now_mb,
        });
    }
    let vram_free = cap.vram_usable_mb.saturating_sub(reserved.vram).min(cap.vram_free_now_mb);
    if !cap.vram_is_ram && mem.vram > vram_free {
        blocks.push(Block {
            resource: "VRAM",
            text: format!("VRAM: needs {} GB, {} GB free", gb(mem.vram), gb(vram_free)),
            free_mb: vram_free,
            real_memory: mem.vram > cap.vram_free_now_mb,
        });
    }
    let cpu_reserved = running.iter().fold(0u32, |acc, t| acc.saturating_add(t.request.cpu_threads));
    let cpu_free = cap.cpu_threads.saturating_sub(cpu_reserved);
    if req.cpu_threads > cpu_free {
        blocks.push(Block {
            resource: "CPU",
            text: format!("CPU: needs {}, {cpu_free} free", count(req.cpu_threads as usize, "thread", "threads")),
            free_mb: 0,
            real_memory: false,
        });
    }
    if req.gpu == GpuClass::Heavy {
        let heavy: Vec<&str> =
            running.iter().filter(|t| t.request.gpu == GpuClass::Heavy).map(|t| t.kind.as_str()).collect();
        if heavy.len() >= cap.heavy_slots as usize {
            blocks.push(Block {
                resource: "GPU",
                text: format!("GPU: heavy slot busy ({})", heavy.join(", ")),
                free_mb: 0,
                real_memory: false,
            });
        }
    }
    blocks
}

/// What the running leases reserved in total.
fn reserved_mem(running: &[Ticket], vram_is_ram: bool) -> Mem {
    running.iter().fold(Mem::default(), |acc, t| acc.add(Mem::requested(&t.request, vram_is_ram)))
}

/// The ledger part of the memory check: the request fits into what the running leases have
/// not reserved yet, whatever the machine reports as free.
fn ledger_fits(req: &Resources, running: &[Ticket], cap: &Capacity) -> bool {
    let mem = Mem::requested(req, cap.vram_is_ram);
    let reserved = reserved_mem(running, cap.vram_is_ram);
    mem.ram <= cap.ram_usable_mb.saturating_sub(reserved.ram)
        && (cap.vram_is_ram || mem.vram <= cap.vram_usable_mb.saturating_sub(reserved.vram))
}

/// Is a waiting ticket kept back only by GPU rules (the heavy slot is busy and/or a game
/// runs)? Oversized (exclusive) tickets and tickets short of RAM, VRAM or CPU never are.
fn blocked_only_by_gpu(t: &Ticket, running: &[Ticket], cap: &Capacity, game: Option<&str>, cfg: &Config) -> bool {
    if t.request.gpu != GpuClass::Heavy || !oversized_parts(&t.request, cap).is_empty() {
        return false;
    }
    if running.iter().any(|r| r.exclusive) {
        return false;
    }
    let blocks = fit_reasons(&t.request, running, cap);
    if blocks.iter().any(|b| b.resource != "GPU") {
        return false;
    }
    // Games are detected only for heavy-GPU candidates, so for any other candidate `game` is
    // None even while a game runs. A heavy ticket that fits everything else but still waits
    // while `defer_for_games` is on is then waiting for a game.
    !blocks.is_empty() || game.is_some() || cfg.gpu.defer_for_games
}

/// Where the candidate stands in the queue and whether a starved older ticket holds it back.
struct QueuePlace {
    position: u32,
    waiting_total: u32,
    older: usize,
    /// An older ticket has waited longer than `queue.starvation_s`: no backfill past it.
    held: bool,
}

impl QueuePlace {
    /// `gpu_only(older)`: an older waiting ticket is kept back only by GPU rules.
    fn of(
        candidate: &Ticket,
        queue: &[Ticket],
        now_ms: i64,
        starvation_s: u64,
        gpu_only: impl Fn(&Ticket) -> bool,
    ) -> QueuePlace {
        let index = queue.iter().position(|t| t.id == candidate.id);
        let older = &queue[..index.unwrap_or(queue.len())];
        let waiting_total = queue.len() + usize::from(index.is_none());
        let held = held_by_starved(candidate, older, now_ms, starvation_s, gpu_only);
        QueuePlace { position: to_u32(older.len() + 1), waiting_total: to_u32(waiting_total), older: older.len(), held }
    }
}

/// A starved older ticket holds `t`. Exception: `t` needs no GPU and the older ticket waits
/// only for the GPU (heavy slot or game); holding back a job that uses neither the slot nor
/// VRAM cannot help it.
fn held_by_starved<'a>(
    t: &Ticket,
    older: impl IntoIterator<Item = &'a Ticket>,
    now_ms: i64,
    starvation_s: u64,
    gpu_only: impl Fn(&Ticket) -> bool,
) -> bool {
    let starvation_ms = i64::try_from(starvation_s.saturating_mul(1000)).unwrap_or(i64::MAX);
    let needs_gpu = t.request.gpu == GpuClass::Heavy || t.request.vram_mb > 0;
    older.into_iter().any(|o| now_ms.saturating_sub(o.enqueued_at_ms) > starvation_ms && (needs_gpu || !gpu_only(o)))
}

fn cpu_threads(logical: u32, oversubscribe: f64) -> u32 {
    // `as` saturates and maps NaN to 0, so a broken config still yields at least one thread.
    ((f64::from(logical) * oversubscribe).floor() as u32).max(1)
}

fn percent_of(total: u64, percent: f64) -> u64 {
    let percent = if percent.is_nan() { 0.0 } else { percent.clamp(0.0, 100.0) };
    (total as f64 * percent / 100.0) as u64
}

fn max_gpu(a: GpuClass, b: GpuClass) -> GpuClass {
    let rank = |g: GpuClass| match g {
        GpuClass::None => 0,
        GpuClass::Light => 1,
        GpuClass::Heavy => 2,
    };
    if rank(b) > rank(a) { b } else { a }
}

fn count(n: usize, one: &str, many: &str) -> String {
    format!("{n} {}", if n == 1 { one } else { many })
}

fn to_u32(n: usize) -> u32 {
    u32::try_from(n).unwrap_or(u32::MAX)
}

#[cfg(test)]
#[path = "admission_tests.rs"]
mod tests;
