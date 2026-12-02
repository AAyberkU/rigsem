//! The shared ledger: one SQLite file (WAL) that every `rigsem` process opens. There is no
//! daemon; tickets, leases and history live here, and admission happens inside one
//! `BEGIN IMMEDIATE` transaction so two waiting processes can never both take the last slot.
//! See docs/DESIGN.md "Ledger" and "Admission".

pub mod admission;
mod rows;
mod schema;
#[cfg(test)]
mod tests;

use crate::config::Config;
use crate::types::{LiveUsage, ProcId, Resources, RunRecord, SystemSnapshot};
use admission::Decision;
use anyhow::{Context, Result, bail};
use rusqlite::{Connection, TransactionBehavior, params};
use serde::{Deserialize, Serialize};
use std::path::Path;

pub type TicketId = i64;

/// History kept per kind (newest runs win).
pub const MAX_RUNS_PER_KIND: u32 = 50;
/// Events kept in total (newest win).
pub const MAX_EVENTS: u32 = 200;
/// How long the exit code of a `--dedupe` job stays readable for its duplicates. A duplicate
/// reads it within one poll after the ticket goes, so this only has to outlast that.
pub const DEDUPE_RESULT_KEEP_MS: i64 = 3_600_000;
/// Stored command lines are cut to this many characters.
pub const MAX_COMMAND_CHARS: usize = 200;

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
    /// Admitted by the idle rule although real free memory is short; `short` says what was
    /// free, e.g. "only 3.1 GB RAM is free".
    AdmittedIdle {
        short: String,
    },
    Waiting(WaitInfo),
}

/// The job a duplicate waits for (`Ledger::enqueue_or_find`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Original {
    pub ticket: TicketId,
    /// The `rigsem run` process that owns the original's ticket.
    pub owner: ProcId,
    pub state: TicketState,
    /// When the original started, or was enqueued while it still waits.
    pub since_ms: i64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum DedupeEnqueue {
    /// No identical job is queued or running: this caller's ticket was added.
    Enqueued(TicketId),
    /// An identical job is queued or running: nothing was added.
    Duplicate(Original),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum OriginalState {
    /// Still queued or running.
    Pending,
    /// Finished and left this exit code.
    Finished(i32),
    /// Gone without a result (its wrapper died, or the ledger failed); run the job yourself.
    Lost,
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

pub struct Ledger {
    conn: Connection,
}

impl Ledger {
    /// Open (creating directories, the file and the schema as needed). Sets WAL mode and a
    /// busy timeout so concurrent rigsem processes wait instead of failing.
    pub fn open(path: &Path) -> Result<Ledger> {
        if let Some(dir) = path.parent().filter(|d| !d.as_os_str().is_empty()) {
            std::fs::create_dir_all(dir).with_context(|| format!("cannot create directory {}", dir.display()))?;
        }
        let mut conn = Connection::open(path).with_context(|| format!("cannot open ledger {}", path.display()))?;
        schema::configure(&conn).with_context(|| format!("cannot configure ledger {}", path.display()))?;
        schema::migrate(&mut conn).with_context(|| format!("cannot prepare ledger {}", path.display()))?;
        Ok(Ledger { conn })
    }

    /// Add a waiting ticket at the back of the queue.
    pub fn enqueue(&mut self, t: &NewTicket) -> Result<TicketId> {
        self.enqueue_at(t, now_ms())
    }

    /// `enqueue` with an explicit enqueue time (the queue order is still insertion order;
    /// the time only feeds the starvation rule and the "waited" display).
    pub fn enqueue_at(&mut self, t: &NewTicket, enqueued_at_ms: i64) -> Result<TicketId> {
        rows::insert_ticket(&self.conn, t, None, enqueued_at_ms)
    }

    /// `enqueue` for `--dedupe`: in one immediate transaction, drop stale tickets, then either
    /// report the live ticket that carries the same `key` (and add nothing) or add this
    /// caller's ticket with that key. Two callers with one key can never both enqueue.
    pub fn enqueue_or_find(
        &mut self,
        t: &NewTicket,
        key: &str,
        now_ms: i64,
        alive: &dyn Fn(&ProcId) -> bool,
    ) -> Result<DedupeEnqueue> {
        let tx = self.write_tx()?;
        rows::delete_stale(&tx, alive)?;
        if let Some(original) = rows::find_by_key(&tx, key)? {
            tx.commit().context("cannot commit ledger cleanup")?;
            return Ok(DedupeEnqueue::Duplicate(original));
        }
        let id = rows::insert_ticket(&tx, t, Some(key), now_ms)?;
        tx.commit().context("cannot commit enqueue")?;
        Ok(DedupeEnqueue::Enqueued(id))
    }

    /// What became of the job a duplicate waits for. Drops stale tickets first, so an original
    /// whose wrapper and job are dead reads as `Lost`, not as `Pending` forever.
    pub fn original_state(&mut self, ticket: TicketId, alive: &dyn Fn(&ProcId) -> bool) -> Result<OriginalState> {
        let tx = self.write_tx()?;
        rows::delete_stale(&tx, alive)?;
        let state = if rows::ticket_exists(&tx, ticket)? {
            OriginalState::Pending
        } else {
            match rows::dedupe_result(&tx, ticket)? {
                Some(code) => OriginalState::Finished(code),
                None => OriginalState::Lost,
            }
        };
        tx.commit().context("cannot commit ledger cleanup")?;
        Ok(state)
    }

    /// Leave the exit code of a `--dedupe` job for its duplicates. Call it before `release`,
    /// so there is no moment where the ticket is gone and the result is not there yet.
    /// Results older than `DEDUPE_RESULT_KEEP_MS` are dropped.
    pub fn record_dedupe_result(&mut self, ticket: TicketId, exit_code: i32, now_ms: i64) -> Result<()> {
        let tx = self.write_tx()?;
        tx.execute(
            "INSERT OR REPLACE INTO dedupe_results (ticket_id, exit_code, finished_at) VALUES (?1, ?2, ?3)",
            params![ticket, exit_code, now_ms],
        )
        .context("cannot record the dedupe result")?;
        tx.execute("DELETE FROM dedupe_results WHERE finished_at < ?1", [now_ms - DEDUPE_RESULT_KEEP_MS])
            .context("cannot trim dedupe results")?;
        tx.commit().context("cannot commit the dedupe result")?;
        Ok(())
    }

    /// In one immediate transaction: drop stale tickets (see `cleanup_stale`), then decide
    /// with `admission::decide` whether ticket `id` may start now. On admission the ticket
    /// becomes Running with started_at set. A ticket that already runs reports Admitted.
    pub fn try_admit(
        &mut self,
        id: TicketId,
        snap: &SystemSnapshot,
        game: Option<&str>,
        cfg: &Config,
        now_ms: i64,
        alive: &dyn Fn(&ProcId) -> bool,
    ) -> Result<AdmitOutcome> {
        let tx = self.write_tx()?;
        rows::delete_stale(&tx, alive)?;
        let tickets = rows::load_tickets(&tx)?;
        let Some(candidate) = tickets.iter().find(|t| t.id == id) else {
            bail!("ticket #{id} is not in the ledger (released or cleaned up)");
        };
        if candidate.state == TicketState::Running {
            tx.commit().context("cannot commit ledger cleanup")?;
            return Ok(AdmitOutcome::Admitted);
        }
        let (running, queue): (Vec<Ticket>, Vec<Ticket>) =
            tickets.iter().cloned().partition(|t| t.state == TicketState::Running);
        let decision = admission::decide(candidate, &queue, &running, snap, game, cfg, now_ms);
        let (exclusive, outcome) = match decision {
            Decision::Admit { exclusive } => (exclusive, AdmitOutcome::Admitted),
            Decision::AdmitIdle { short } => (false, AdmitOutcome::AdmittedIdle { short }),
            Decision::Wait(info) => {
                tx.commit().context("cannot commit admission")?;
                return Ok(AdmitOutcome::Waiting(info));
            }
        };
        tx.execute(
            "UPDATE tickets SET state = 'running', started_at = ?2, exclusive = ?3 WHERE id = ?1",
            params![id, now_ms, exclusive],
        )
        .with_context(|| format!("cannot start ticket #{id}"))?;
        tx.commit().context("cannot commit admission")?;
        Ok(outcome)
    }

    /// The wrapper reports the job's processes and current usage (every few seconds).
    /// Fails when the ticket is not running (released, cleaned up or never admitted).
    pub fn update_running(&mut self, id: TicketId, procs: &[ProcId], usage: &LiveUsage) -> Result<()> {
        let changed = self
            .conn
            .execute(
                "UPDATE tickets SET job_procs_json = ?2, usage_json = ?3 WHERE id = ?1 AND state = 'running'",
                params![id, rows::to_json(procs)?, rows::to_json(&rows::finite_usage(usage))?],
            )
            .with_context(|| format!("cannot update ticket #{id}"))?;
        if changed == 0 {
            bail!("ticket #{id} is not running");
        }
        Ok(())
    }

    /// Remove a ticket (job ended, or the wrapper gave up waiting). Removing a ticket that is
    /// already gone is not an error.
    pub fn release(&mut self, id: TicketId) -> Result<()> {
        self.conn
            .execute("DELETE FROM tickets WHERE id = ?1", [id])
            .with_context(|| format!("cannot release ticket #{id}"))?;
        Ok(())
    }

    /// Remove tickets whose owner is dead and (for running ones) whose job processes are all
    /// dead too. Returns how many were removed.
    pub fn cleanup_stale(&mut self, alive: &dyn Fn(&ProcId) -> bool) -> Result<usize> {
        let tx = self.write_tx()?;
        let removed = rows::delete_stale(&tx, alive)?;
        tx.commit().context("cannot commit ledger cleanup")?;
        Ok(removed)
    }

    /// All tickets, running first (by start), then waiting in queue order.
    pub fn tickets(&self) -> Result<Vec<Ticket>> {
        rows::load_tickets(&self.conn)
    }

    /// Store a finished run; keeps the newest `MAX_RUNS_PER_KIND` runs of its kind.
    pub fn record_run(&mut self, r: &RunRecord) -> Result<()> {
        let record = rows::finite_record(r);
        let tx = self.write_tx()?;
        tx.execute(
            "INSERT INTO runs (kind, finished_at, record_json) VALUES (?1, ?2, ?3)",
            params![record.kind, record.finished_at_ms, rows::to_json(&record)?],
        )
        .with_context(|| format!("cannot record run of {}", record.kind))?;
        tx.execute(
            "DELETE FROM runs WHERE kind = ?1 AND id NOT IN
                 (SELECT id FROM runs WHERE kind = ?1 ORDER BY finished_at DESC, id DESC LIMIT ?2)",
            params![record.kind, MAX_RUNS_PER_KIND],
        )
        .context("cannot trim run history")?;
        tx.commit().context("cannot commit run record")?;
        Ok(())
    }

    /// Most recent runs of a kind, newest first.
    pub fn runs_for_kind(&self, kind: &str, limit: u32) -> Result<Vec<RunRecord>> {
        let mut stmt = self
            .conn
            .prepare("SELECT record_json FROM runs WHERE kind = ?1 ORDER BY finished_at DESC, id DESC LIMIT ?2")
            .context("cannot query run history")?;
        let records = stmt
            .query_map(params![kind, limit], |row| rows::json_column(row, 0))?
            .collect::<rusqlite::Result<Vec<RunRecord>>>()
            .with_context(|| format!("cannot read run history of {kind}"))?;
        Ok(records)
    }

    /// Every kind with history, most recently finished first.
    pub fn kinds(&self) -> Result<Vec<KindSummary>> {
        let mut stmt = self
            .conn
            .prepare(
                "SELECT kind, COUNT(*), MAX(finished_at) FROM runs
                 GROUP BY kind ORDER BY MAX(finished_at) DESC, kind",
            )
            .context("cannot query kinds")?;
        let kinds = stmt
            .query_map([], |row| Ok(KindSummary { kind: row.get(0)?, runs: row.get(1)?, last_finished_at_ms: row.get(2)? }))?
            .collect::<rusqlite::Result<Vec<_>>>()
            .context("cannot read kinds")?;
        Ok(kinds)
    }

    /// Delete the history of a kind. Returns the number of runs removed.
    pub fn forget(&mut self, kind: &str) -> Result<usize> {
        self.conn
            .execute("DELETE FROM runs WHERE kind = ?1", [kind])
            .with_context(|| format!("cannot forget history of {kind}"))
    }

    /// Keeps the newest 200 events.
    pub fn add_event(&mut self, e: &Event) -> Result<()> {
        let tx = self.write_tx()?;
        tx.execute(
            "INSERT INTO events (at, kind, ticket, message) VALUES (?1, ?2, ?3, ?4)",
            params![e.at_ms, e.kind, e.ticket, e.message],
        )
        .context("cannot add event")?;
        tx.execute(
            "DELETE FROM events WHERE id NOT IN (SELECT id FROM events ORDER BY at DESC, id DESC LIMIT ?1)",
            [MAX_EVENTS],
        )
        .context("cannot trim events")?;
        tx.commit().context("cannot commit event")?;
        Ok(())
    }

    /// Newest first.
    pub fn recent_events(&self, limit: u32) -> Result<Vec<Event>> {
        let mut stmt = self
            .conn
            .prepare("SELECT at, kind, ticket, message FROM events ORDER BY at DESC, id DESC LIMIT ?1")
            .context("cannot query events")?;
        let events = stmt
            .query_map([limit], |row| {
                Ok(Event { at_ms: row.get(0)?, kind: row.get(1)?, ticket: row.get(2)?, message: row.get(3)? })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()
            .context("cannot read events")?;
        Ok(events)
    }

    /// Is this error from another process holding the ledger lock past the busy timeout
    /// (SQLITE_BUSY or SQLITE_LOCKED)? Such an error usually goes away on its own.
    pub fn is_busy(e: &anyhow::Error) -> bool {
        e.chain().any(|cause| cause.downcast_ref::<rusqlite::Error>().is_some_and(schema::is_busy))
    }

    /// A write transaction that takes the lock up front, so it waits on the busy timeout
    /// instead of failing later with a stale WAL snapshot.
    fn write_tx(&mut self) -> Result<rusqlite::Transaction<'_>> {
        self.conn.transaction_with_behavior(TransactionBehavior::Immediate).context("cannot lock the ledger for writing")
    }
}

/// Sum of the requests of running tickets (what the ledger has handed out).
pub fn reserved_total(tickets: &[Ticket]) -> Resources {
    admission::reserved_total(tickets)
}

/// Current Unix time in milliseconds (0 if the clock is before 1970).
pub fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
}

fn truncate_chars(text: &str, max: usize) -> &str {
    match text.char_indices().nth(max) {
        Some((end, _)) => &text[..end],
        None => text,
    }
}
