//! Connection setup and the forward-only schema migrations (`PRAGMA user_version`).

use anyhow::{Context, Result, bail};
use rusqlite::{Connection, ErrorCode, TransactionBehavior};
use std::time::{Duration, Instant};

const BUSY_TIMEOUT: Duration = Duration::from_millis(5000);

/// Migration `i` takes the schema from version `i` to `i + 1`. Append only; never edit a
/// released migration.
const MIGRATIONS: &[&str] = &[
    // 1: tickets, run history, events.
    "CREATE TABLE tickets (
        id             INTEGER PRIMARY KEY AUTOINCREMENT,
        owner_pid      INTEGER NOT NULL,
        owner_start    INTEGER NOT NULL,
        kind           TEXT    NOT NULL,
        command        TEXT    NOT NULL,
        request_json   TEXT    NOT NULL,
        session        TEXT,
        state          TEXT    NOT NULL CHECK (state IN ('waiting', 'running')),
        enqueued_at    INTEGER NOT NULL,
        started_at     INTEGER,
        job_procs_json TEXT    NOT NULL DEFAULT '[]',
        usage_json     TEXT    NOT NULL,
        exclusive      INTEGER NOT NULL DEFAULT 0
    );
    CREATE INDEX tickets_state ON tickets (state, id);

    CREATE TABLE runs (
        id          INTEGER PRIMARY KEY AUTOINCREMENT,
        kind        TEXT    NOT NULL,
        finished_at INTEGER NOT NULL,
        record_json TEXT    NOT NULL
    );
    CREATE INDEX runs_kind_finished ON runs (kind, finished_at DESC, id DESC);

    CREATE TABLE events (
        id      INTEGER PRIMARY KEY AUTOINCREMENT,
        at      INTEGER NOT NULL,
        kind    TEXT    NOT NULL,
        ticket  INTEGER,
        message TEXT    NOT NULL
    );
    CREATE INDEX events_at ON events (at DESC, id DESC);",
    // 2: opt-in dedupe of identical concurrent runs (`rigsem run --dedupe`).
    "ALTER TABLE tickets ADD COLUMN dedupe_key TEXT;
    CREATE INDEX tickets_dedupe ON tickets (dedupe_key);

    CREATE TABLE dedupe_results (
        ticket_id   INTEGER PRIMARY KEY,
        exit_code   INTEGER NOT NULL,
        finished_at INTEGER NOT NULL
    );",
];

/// The schema version this build writes.
pub const LATEST_VERSION: i64 = MIGRATIONS.len() as i64;

/// Pragmas every connection needs. The busy timeout comes first so that switching to WAL
/// waits for other processes instead of failing.
pub fn configure(conn: &Connection) -> Result<()> {
    conn.busy_timeout(BUSY_TIMEOUT).context("cannot set busy timeout")?;
    enable_wal(conn)?;
    conn.pragma_update(None, "synchronous", "NORMAL").context("cannot set synchronous mode")?;
    Ok(())
}

/// Switching a fresh file to WAL can fail with SQLITE_BUSY at once (without consulting the
/// busy handler) while another process does the same, so retry until the busy timeout.
/// The pragma returns the resulting mode; a file system without WAL support keeps its old
/// mode, which still works (with less concurrency), so the result is not checked.
fn enable_wal(conn: &Connection) -> Result<()> {
    let deadline = Instant::now() + BUSY_TIMEOUT;
    loop {
        match conn.pragma_update_and_check(None, "journal_mode", "WAL", |row| row.get::<_, String>(0)) {
            Ok(_) => return Ok(()),
            Err(e) if is_busy(&e) && Instant::now() < deadline => std::thread::sleep(Duration::from_millis(10)),
            Err(e) => return Err(e).context("cannot enable WAL journal mode"),
        }
    }
}

pub(super) fn is_busy(e: &rusqlite::Error) -> bool {
    matches!(e.sqlite_error_code(), Some(ErrorCode::DatabaseBusy | ErrorCode::DatabaseLocked))
}

pub fn user_version(conn: &Connection) -> Result<i64> {
    conn.pragma_query_value(None, "user_version", |row| row.get(0)).context("cannot read schema version")
}

/// Bring the schema up to `LATEST_VERSION`. Safe when several processes open a fresh file at
/// once: the version is re-read inside an immediate (write-locked) transaction.
pub fn migrate(conn: &mut Connection) -> Result<()> {
    if user_version(conn)? == LATEST_VERSION {
        return Ok(());
    }
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate).context("cannot lock ledger for migration")?;
    let version = user_version(&tx)?;
    if !(0..=LATEST_VERSION).contains(&version) {
        bail!("ledger schema version {version} is not supported by this rigsem (latest {LATEST_VERSION}); upgrade rigsem");
    }
    for (index, sql) in MIGRATIONS.iter().enumerate().skip(version as usize) {
        tx.execute_batch(sql).with_context(|| format!("schema migration to version {} failed", index + 1))?;
    }
    tx.pragma_update(None, "user_version", LATEST_VERSION).context("cannot write schema version")?;
    tx.commit().context("cannot commit schema migration")?;
    Ok(())
}
