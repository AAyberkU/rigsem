//! `rigsem run`: plan, queue, start, measure, release, record. OWNER: CLI agent.
//! See docs/DESIGN.md "Run lifecycle".

use crate::types::Declared;
use anyhow::Result;
use std::ffi::OsString;

#[derive(Debug, Clone, Default)]
pub struct RunArgs {
    pub kind: Option<String>,
    pub declared: Declared,
    /// Label of the caller (e.g. a Claude Code session id); stored on the ticket.
    pub session: Option<String>,
    /// No summary line at the end.
    pub quiet: bool,
    pub program: OsString,
    pub args: Vec<OsString>,
}

/// Run a job to completion and return the exit code rigsem itself should exit with
/// (the job's exit code; 1 when the job could not start).
pub fn run(_a: RunArgs) -> Result<i32> {
    todo!("cli: runner::run")
}
