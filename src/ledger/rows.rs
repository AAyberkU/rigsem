//! Row mapping and the queries shared by several ledger operations.

use super::{Ticket, TicketState};
use crate::types::{LiveUsage, ProcId, RunRecord};
use anyhow::{Context, Result};
use rusqlite::types::Type;
use rusqlite::{Connection, Row};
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
