//! Nested `rigsem run`: a run inside a running job executes inline under the parent's
//! reservation. See docs/DESIGN.md "Nested runs".
//!
//! A job queued behind capacity held by its own parent, which waits for it, is a deadlock; at
//! best the inner run is charged twice. The ledger is the proof, the environment only a hint:
//!
//! 1. Walk this process's parent chain (nearest first, at most `MAX_ANCESTORS` steps). The first
//!    ancestor that owns a running ticket (same PID and start time) is the parent job, whatever
//!    `RIGSEM_JOB` says.
//! 2. No ancestor owns a running ticket (the inner run was reparented away by a double fork or
//!    `setsid -f`, or the chain is longer than the walk): trust `RIGSEM_JOB` only when it parses,
//!    its owner is alive with the recorded, known start time and the ledger has that ticket
//!    running with that owner.
//!
//! Anything else (no variable, garbage, a dead or reused owner, a ticket that is not running,
//! no ledger) is not a parent job: the run reserves like any other.

use crate::config::Paths;
use crate::ledger::{Ledger, Ticket, TicketId, TicketState};
use crate::platform;
use crate::types::ProcId;
use std::ffi::OsString;

/// Environment variable the outer run gives its job: `<pid>:<start time>:<ticket id>:<kind>`.
pub const ENV_VAR: &str = "RIGSEM_JOB";

/// The job a nested run is inside.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParentJob {
    pub owner: ProcId,
    pub ticket: TicketId,
    pub kind: String,
}

impl ParentJob {
    pub fn encode(&self) -> String {
        format!("{}:{}:{}:{}", self.owner.pid, self.owner.start_time, self.ticket, self.kind)
    }

    pub fn parse(text: &str) -> Option<ParentJob> {
        let mut it = text.splitn(4, ':');
        let pid = it.next()?.parse().ok()?;
        let start_time = it.next()?.parse().ok()?;
        let ticket = it.next()?.parse().ok()?;
        let kind = it.next()?.to_string();
        Some(ParentJob { owner: ProcId { pid, start_time }, ticket, kind })
    }

    /// The variable for the job's environment (`LaunchOptions::env`).
    pub fn env(&self) -> (OsString, OsString) {
        (ENV_VAR.into(), self.encode().into())
    }

    fn of(t: &Ticket) -> ParentJob {
        ParentJob { owner: t.owner, ticket: t.id, kind: t.kind.clone() }
    }
}

/// The decision, separated from the machine so it can be tested. `ancestors` is this process's
/// parent chain, nearest first; `claim` the parsed `RIGSEM_JOB`; `is_alive` checks a process
/// with its start time.
pub fn decide(
    claim: Option<&ParentJob>,
    tickets: &[Ticket],
    ancestors: &[ProcId],
    is_alive: &dyn Fn(&ProcId) -> bool,
) -> Option<ParentJob> {
    let running = |t: &&Ticket| t.state == TicketState::Running;
    // 1. Inside a job by ancestry: the nearest job wins, even over a variable naming another job.
    if let Some(t) = ancestors.iter().find_map(|a| tickets.iter().filter(running).find(|t| t.owner == *a)) {
        return Some(ParentJob::of(t));
    }
    // 2. Reparented away from the job: the variable, if the ledger and the owner back it.
    let claim = claim?;
    if claim.owner.start_time == 0 || !is_alive(&claim.owner) {
        return None;
    }
    tickets.iter().filter(running).find(|t| t.id == claim.ticket && t.owner == claim.owner).map(ParentJob::of)
}

/// The job this process runs inside, or None.
pub fn current(paths: &Paths) -> Option<ParentJob> {
    let claim = std::env::var(ENV_VAR).ok().and_then(|v| ParentJob::parse(&v));
    let ledger = Ledger::open(&paths.db_file).ok()?;
    let tickets = ledger.tickets().ok()?;
    // Nothing runs, so there is nothing to be inside: skip the walk.
    if !tickets.iter().any(|t| t.state == TicketState::Running) {
        return None;
    }
    decide(claim.as_ref(), &tickets, &platform::ancestors(), &platform::is_alive)
}

/// For the hook: is the tool call itself running inside a rigsem job? Only checked when
/// `RIGSEM_JOB` is set, so a hook call outside any job does not open the ledger.
pub fn inside_job() -> bool {
    std::env::var_os(ENV_VAR).is_some() && Paths::resolve().ok().and_then(|p| current(&p)).is_some()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::{LiveUsage, Resources};

    fn pid(n: u32) -> ProcId {
        ProcId { pid: n, start_time: 1000 + u64::from(n) }
    }

    fn ticket(id: TicketId, owner: ProcId, state: TicketState) -> Ticket {
        Ticket {
            id,
            owner,
            kind: "k".into(),
            command: "c".into(),
            request: Resources::default(),
            session: None,
            state,
            enqueued_at_ms: 0,
            started_at_ms: None,
            job_procs: Vec::new(),
            usage: LiveUsage::default(),
            exclusive: false,
        }
    }

    fn job(owner: ProcId, ticket: TicketId) -> ParentJob {
        ParentJob { owner, ticket, kind: "k".into() }
    }

    #[test]
    fn roundtrip_keeps_a_kind_with_colons() {
        let j = ParentJob { owner: pid(7), ticket: 42, kind: "cargo:build".into() };
        assert_eq!(ParentJob::parse(&j.encode()), Some(j));
    }

    #[test]
    fn garbage_does_not_parse() {
        for s in ["", "x", "1:2", "1:2:3", "a:2:3:k", "1:b:3:k", "1:2:c:k", "-1:2:3:k"] {
            assert_eq!(ParentJob::parse(s), None, "{s:?}");
        }
    }

    #[test]
    fn an_ancestor_with_a_running_ticket_is_the_parent() {
        let tickets = [ticket(3, pid(7), TicketState::Running)];
        // Found by the walk, with or without the variable.
        assert_eq!(decide(None, &tickets, &[pid(9), pid(7), pid(1)], &|_| true), Some(job(pid(7), 3)));
        assert_eq!(decide(Some(&job(pid(7), 3)), &tickets, &[pid(7)], &|_| false), Some(job(pid(7), 3)));
        // A waiting ticket holds nothing; a reused PID (other start time) is not the owner.
        assert_eq!(decide(None, &[ticket(3, pid(7), TicketState::Waiting)], &[pid(7)], &|_| true), None);
        assert_eq!(decide(None, &tickets, &[ProcId { start_time: 1, ..pid(7) }], &|_| true), None);
    }

    #[test]
    fn the_nearest_job_ancestor_wins_over_the_variable() {
        // A child of job A that carries the variable of an unrelated job B runs under A.
        let tickets = [ticket(1, pid(10), TicketState::Running), ticket(2, pid(20), TicketState::Running)];
        let claim_b = job(pid(20), 2);
        assert_eq!(decide(Some(&claim_b), &tickets, &[pid(11), pid(10), pid(1)], &|_| true), Some(job(pid(10), 1)));
        // Two jobs in the chain: the nearer one.
        assert_eq!(decide(None, &tickets, &[pid(20), pid(10)], &|_| true), Some(job(pid(20), 2)));
    }

    #[test]
    fn a_reparented_run_trusts_a_backed_variable() {
        // Double fork or setsid: no job in the chain, the variable names a live running job.
        let tickets = [ticket(3, pid(7), TicketState::Running)];
        let alive = |p: &ProcId| *p == pid(7);
        assert_eq!(decide(Some(&job(pid(7), 3)), &tickets, &[pid(1)], &alive), Some(job(pid(7), 3)));
        assert_eq!(decide(Some(&job(pid(7), 3)), &tickets, &[], &alive), Some(job(pid(7), 3)));
        // The kind comes from the ledger, not from the variable.
        let renamed = ParentJob { kind: "other".into(), ..job(pid(7), 3) };
        assert_eq!(decide(Some(&renamed), &tickets, &[], &alive), Some(job(pid(7), 3)));
    }

    #[test]
    fn a_stale_or_forged_variable_is_ignored() {
        let tickets = [ticket(3, pid(7), TicketState::Running)];
        let claim = job(pid(7), 3);
        // Owner dead, or its PID reused by a process with another start time.
        assert_eq!(decide(Some(&claim), &tickets, &[], &|_| false), None);
        // Unknown start time: nothing to prove the owner with.
        let unknown = ProcId { start_time: 0, ..pid(7) };
        assert_eq!(decide(Some(&job(unknown, 3)), &[ticket(3, unknown, TicketState::Running)], &[], &|_| true), None);
        // No such ticket, a ticket of another owner or start time, a ticket not running.
        assert_eq!(decide(Some(&claim), &[ticket(4, pid(7), TicketState::Running)], &[], &|_| true), None);
        assert_eq!(decide(Some(&claim), &[ticket(3, pid(8), TicketState::Running)], &[], &|_| true), None);
        let reused = ProcId { start_time: 1, ..pid(7) };
        assert_eq!(decide(Some(&claim), &[ticket(3, reused, TicketState::Running)], &[], &|_| true), None);
        assert_eq!(decide(Some(&claim), &[ticket(3, pid(7), TicketState::Waiting)], &[], &|_| true), None);
        assert_eq!(decide(Some(&claim), &[], &[], &|_| true), None);
        assert_eq!(decide(None, &tickets, &[], &|_| true), None);
    }

    #[test]
    fn own_process_is_not_its_own_ancestor() {
        let me = platform::current_process();
        assert!(!platform::ancestors().iter().any(|a| a.pid == me.pid));
    }

    #[cfg(any(windows, target_os = "macos", target_os = "linux"))]
    #[test]
    fn the_parent_chain_starts_at_the_parent_and_is_alive() {
        let chain = platform::ancestors();
        assert!(!chain.is_empty());
        assert!(chain.len() <= platform::MAX_ANCESTORS);
        #[cfg(unix)]
        assert_eq!(chain[0].pid, std::os::unix::process::parent_id());
        assert!(chain.iter().all(platform::is_alive), "{chain:?}");
    }
}
