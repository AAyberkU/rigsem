//! Pure admission logic: no I/O, fully unit-tested. OWNER: core agent.
//! The rules are specified in docs/DESIGN.md "Admission".

use super::{Ticket, WaitInfo};
use crate::config::Config;
use crate::types::{Resources, SystemSnapshot};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum Decision {
    Admit { exclusive: bool },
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

/// Compute capacity. `running` are the Running tickets (their reservations and live usage).
pub fn capacity(_snap: &SystemSnapshot, _running: &[Ticket], _cfg: &Config) -> Capacity {
    todo!("core: admission::capacity")
}

/// Decide whether `candidate` (a Waiting ticket) may start.
/// `queue` = all Waiting tickets in queue order (includes the candidate).
/// `running` = all Running tickets. `game` = name of a running game when the config defers
/// heavy GPU jobs for games (None otherwise).
pub fn decide(
    _candidate: &Ticket,
    _queue: &[Ticket],
    _running: &[Ticket],
    _snap: &SystemSnapshot,
    _game: Option<&str>,
    _cfg: &Config,
    _now_ms: i64,
) -> Decision {
    todo!("core: admission::decide")
}

pub fn reserved_total(_tickets: &[Ticket]) -> Resources {
    todo!("core: admission::reserved_total")
}
