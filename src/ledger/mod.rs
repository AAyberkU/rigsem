//! The shared ledger: one SQLite file (WAL) that every `rigsem` process opens. There is no
//! daemon; tickets, leases and history live here, and admission happens inside one
//! `BEGIN IMMEDIATE` transaction so two waiting processes can never both take the last slot.
//! OWNER: core agent. See docs/DESIGN.md "Ledger" and "Admission".

pub mod admission;

use crate::config::Config;
use crate::types::{LiveUsage, ProcId, Resources, RunRecord, SystemSnapshot};
use anyhow::Result;
use serde::{Deserialize, Serialize};
use std::path::Path;

pub type TicketId = i64;

/// A job asking for resources.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct NewTicket {
    /// The `rigsem run` process that owns the ticket.
    pub owner: ProcId,
    pub kind: String,
    /// Command line for display, truncated to 200 characters.
    pub command: String,
    pub request: Resources,
    /// Who asked: e.g. the Claude Code session id from the hook, or None.
    pub session: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TicketState {
    Waiting,
    Running,
}

/// A ticket as stored.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Ticket {
    pub id: TicketId,
    pub owner: ProcId,
    pub kind: String,
    pub command: String,
    pub request: Resources,
    pub session: Option<String>,
    pub state: TicketState,
    pub enqueued_at_ms: i64,
    pub started_at_ms: Option<i64>,
    /// Processes of the running job (root and members) as last reported by the wrapper.
    pub job_procs: Vec<ProcId>,
    /// Latest measured usage (running tickets only).
    pub usage: LiveUsage,
    /// True when the request is larger than the machine can ever free; such a ticket runs
    /// alone (it waits until nothing else holds a lease).
    pub exclusive: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WaitInfo {
    /// 1-based position among waiting tickets.
    pub position: u32,
    pub waiting_total: u32,
    /// Human-readable reasons, one per blocking resource, e.g.
    /// "VRAM: needs 6.0 GB, 3.1 GB free".
    pub reasons: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum AdmitOutcome {
    Admitted,
    Waiting(WaitInfo),
}

/// A stored warning (overuse, spill, ...), shown by `rigsem status`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Event {
    pub at_ms: i64,
    pub kind: String,
    pub ticket: Option<TicketId>,
    pub message: String,
}

/// Per-kind summary for `rigsem history`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct KindSummary {
    pub kind: String,
    pub runs: u32,
    pub last_finished_at_ms: i64,
}

pub struct Ledger {}

impl Ledger {
    /// Open (creating directories, the file and the schema as needed). Sets WAL mode and a
    /// busy timeout so concurrent rigsem processes wait instead of failing.
    pub fn open(_path: &Path) -> Result<Ledger> {
        todo!("core: Ledger::open")
    }

    /// Add a waiting ticket at the back of the queue.
    pub fn enqueue(&mut self, _t: &NewTicket) -> Result<TicketId> {
        todo!("core: Ledger::enqueue")
    }

    /// In one immediate transaction: drop stale tickets (see `cleanup_stale`), then decide
    /// with `admission::decide` whether ticket `id` may start now. On admission the ticket
    /// becomes Running with started_at set.
    pub fn try_admit(
        &mut self,
        _id: TicketId,
        _snap: &SystemSnapshot,
        _game: Option<&str>,
        _cfg: &Config,
        _now_ms: i64,
        _alive: &dyn Fn(&ProcId) -> bool,
    ) -> Result<AdmitOutcome> {
        todo!("core: Ledger::try_admit")
    }

    /// The wrapper reports the job's processes and current usage (every few seconds).
    pub fn update_running(&mut self, _id: TicketId, _procs: &[ProcId], _usage: &LiveUsage) -> Result<()> {
        todo!("core: Ledger::update_running")
    }

    /// Remove a ticket (job ended, or the wrapper gave up waiting).
    pub fn release(&mut self, _id: TicketId) -> Result<()> {
        todo!("core: Ledger::release")
    }

    /// Remove tickets whose owner is dead and (for running ones) whose job processes are all
    /// dead too. Returns how many were removed.
    pub fn cleanup_stale(&mut self, _alive: &dyn Fn(&ProcId) -> bool) -> Result<usize> {
        todo!("core: Ledger::cleanup_stale")
    }

    /// All tickets, running first, then waiting in queue order.
    pub fn tickets(&self) -> Result<Vec<Ticket>> {
        todo!("core: Ledger::tickets")
    }

    pub fn record_run(&mut self, _r: &RunRecord) -> Result<()> {
        todo!("core: Ledger::record_run")
    }

    /// Most recent runs of a kind, newest first.
    pub fn runs_for_kind(&self, _kind: &str, _limit: u32) -> Result<Vec<RunRecord>> {
        todo!("core: Ledger::runs_for_kind")
    }

    pub fn kinds(&self) -> Result<Vec<KindSummary>> {
        todo!("core: Ledger::kinds")
    }

    /// Delete the history of a kind. Returns the number of runs removed.
    pub fn forget(&mut self, _kind: &str) -> Result<usize> {
        todo!("core: Ledger::forget")
    }

    /// Keeps the newest 200 events.
    pub fn add_event(&mut self, _e: &Event) -> Result<()> {
        todo!("core: Ledger::add_event")
    }

    /// Newest first.
    pub fn recent_events(&self, _limit: u32) -> Result<Vec<Event>> {
        todo!("core: Ledger::recent_events")
    }
}

/// Sum of the requests of running tickets (what the ledger has handed out).
pub fn reserved_total(tickets: &[Ticket]) -> Resources {
    admission::reserved_total(tickets)
}
