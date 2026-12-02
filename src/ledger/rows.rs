//! Row mapping and the queries shared by several ledger operations.

use super::{MAX_COMMAND_CHARS, NewTicket, Original, Ticket, TicketId, TicketState, truncate_chars};
use crate::types::{LiveUsage, ProcId, RunRecord};
use anyhow::{Context, Result};
use rusqlite::types::Type;
use rusqlite::{Connection, OptionalExtension, Row, params};
use serde::Serialize;
use serde::de::DeserializeOwned;

const TICKET_SELECT: &str = "SELECT id, owner_pid, owner_start, kind, command, request_json, session, state,
            enqueued_at, started_at, job_procs_json, usage_json, exclusive
     FROM tickets
     ORDER BY state = 'waiting', COALESCE(started_at, 0), id";

/// All tickets, running first (by start time), then waiting in insertion order.
pub fn load_tickets(conn: &Connection) -> Result<Vec<Ticket>> {
    let mut stmt = conn.prepare_cached(TICKET_SELECT).context("cannot query tickets")?;
    let tickets =
        stmt.query_map([], ticket_from_row)?.collect::<rusqlite::Result<Vec<_>>>().context("cannot read tickets")?;
    Ok(tickets)
}

/// A waiting ticket is stale when its owner is dead; a running one when its owner and every
/// job process are dead (an orphaned job keeps its lease while it runs).
pub fn is_stale(t: &Ticket, alive: &dyn Fn(&ProcId) -> bool) -> bool {
    if alive(&t.owner) {
        return false;
    }
    match t.state {
        TicketState::Waiting => true,
        TicketState::Running => !t.job_procs.iter().any(alive),
    }
}

/// Delete stale tickets; the caller supplies the transaction.
pub fn delete_stale(conn: &Connection, alive: &dyn Fn(&ProcId) -> bool) -> Result<usize> {
    let mut removed = 0;
    for t in load_tickets(conn)?.iter().filter(|t| is_stale(t, alive)) {
        removed += conn
            .execute("DELETE FROM tickets WHERE id = ?1", [t.id])
            .with_context(|| format!("cannot remove stale ticket #{}", t.id))?;
    }
    Ok(removed)
}

/// Add a waiting ticket, with the dedupe key of a `--dedupe` job when there is one.
pub fn insert_ticket(conn: &Connection, t: &NewTicket, key: Option<&str>, enqueued_at_ms: i64) -> Result<TicketId> {
    let command = truncate_chars(&t.command, MAX_COMMAND_CHARS);
    conn.execute(
        "INSERT INTO tickets
             (owner_pid, owner_start, kind, command, request_json, session, state, enqueued_at, usage_json, dedupe_key)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, 'waiting', ?7, ?8, ?9)",
        params![
            t.owner.pid,
            start_to_sql(t.owner.start_time),
            t.kind,
            command,
            to_json(&t.request)?,
            t.session,
            enqueued_at_ms,
            to_json(&LiveUsage::default())?,
            key,
        ],
    )
    .with_context(|| format!("cannot enqueue ticket for {}", t.kind))?;
    Ok(conn.last_insert_rowid())
}

/// The oldest ticket (waiting or running) that carries `key`.
pub fn find_by_key(conn: &Connection, key: &str) -> Result<Option<Original>> {
    conn.query_row(
        "SELECT id, owner_pid, owner_start, state, enqueued_at, started_at FROM tickets
         WHERE dedupe_key = ?1 ORDER BY id LIMIT 1",
        [key],
        |row| {
            let state = state_column(row, 3)?;
            let enqueued: i64 = row.get(4)?;
            let started: Option<i64> = row.get(5)?;
            Ok(Original {
                ticket: row.get(0)?,
                owner: ProcId { pid: row.get(1)?, start_time: start_from_sql(row.get(2)?) },
                state,
                since_ms: started.unwrap_or(enqueued),
            })
        },
    )
    .optional()
    .context("cannot look up the dedupe key")
}

pub fn ticket_exists(conn: &Connection, id: TicketId) -> Result<bool> {
    conn.query_row("SELECT 1 FROM tickets WHERE id = ?1", [id], |_| Ok(()))
        .optional()
        .map(|found| found.is_some())
        .context("cannot look up the ticket")
}

pub fn dedupe_result(conn: &Connection, id: TicketId) -> Result<Option<i32>> {
    conn.query_row("SELECT exit_code FROM dedupe_results WHERE ticket_id = ?1", [id], |row| row.get(0))
        .optional()
        .context("cannot read the dedupe result")
}

fn ticket_from_row(row: &Row<'_>) -> rusqlite::Result<Ticket> {
    Ok(Ticket {
        id: row.get(0)?,
        owner: ProcId { pid: row.get(1)?, start_time: start_from_sql(row.get(2)?) },
        kind: row.get(3)?,
        command: row.get(4)?,
        request: json_column(row, 5)?,
        session: row.get(6)?,
        state: state_column(row, 7)?,
        enqueued_at_ms: row.get(8)?,
        started_at_ms: row.get(9)?,
        job_procs: json_column(row, 10)?,
        usage: json_column(row, 11)?,
        exclusive: row.get(12)?,
    })
}

fn state_column(row: &Row<'_>, idx: usize) -> rusqlite::Result<TicketState> {
    let text: String = row.get(idx)?;
    match text.as_str() {
        "waiting" => Ok(TicketState::Waiting),
        "running" => Ok(TicketState::Running),
        other => Err(conversion_error(idx, format!("unknown ticket state {other:?}").into())),
    }
}

pub fn json_column<T: DeserializeOwned>(row: &Row<'_>, idx: usize) -> rusqlite::Result<T> {
    let text: String = row.get(idx)?;
    serde_json::from_str(&text).map_err(|e| conversion_error(idx, Box::new(e)))
}

fn conversion_error(idx: usize, err: Box<dyn std::error::Error + Send + Sync>) -> rusqlite::Error {
    rusqlite::Error::FromSqlConversionFailure(idx, Type::Text, err)
}

pub fn to_json<T: Serialize + ?Sized>(value: &T) -> Result<String> {
    serde_json::to_string(value).context("cannot encode ledger value as JSON")
}

/// FILETIME ticks fit in i64 for the next 27,000 years; the cast keeps every bit either way.
pub fn start_to_sql(start_time: u64) -> i64 {
    start_time as i64
}

fn start_from_sql(value: i64) -> u64 {
    value as u64
}

/// serde_json writes NaN and infinity as `null`, which cannot be read back into a float, so
/// non-finite measurements are stored as 0.
fn finite(x: f32) -> f32 {
    if x.is_finite() { x } else { 0.0 }
}

pub fn finite_usage(u: &LiveUsage) -> LiveUsage {
    LiveUsage { cpu_cores: finite(u.cpu_cores), gpu_util_percent: finite(u.gpu_util_percent), ..*u }
}

pub fn finite_record(r: &RunRecord) -> RunRecord {
    RunRecord {
        avg_cores: finite(r.avg_cores),
        peak_cores: finite(r.peak_cores),
        avg_gpu_util: finite(r.avg_gpu_util),
        ..r.clone()
    }
}
