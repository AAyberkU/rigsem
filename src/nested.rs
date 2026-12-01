//! Nested `rigsem run`: a run inside a running job executes inline under the parent's
//! reservation. See docs/DESIGN.md "Nested runs".
//!
//! A job queued behind capacity held by its own parent, which waits for it, is a deadlock; at
//! best the inner run is charged twice. So the outer run exports `RIGSEM_JOB` (its own process,
//! its ticket and its kind). An inner `rigsem run` trusts it only when all of this holds:
//! the variable parses, the owner process is alive with the recorded start time and is a real
//! ancestor of this process (parent chain), and the ledger still has that ticket running with
//! that owner. A forged or stale variable fails one of these and is ignored: the run then
//! reserves like any other.

use crate::config::Paths;
use crate::ledger::{Ledger, Ticket, TicketId, TicketState};
use crate::platform;
use crate::types::ProcId;

/// Environment variable the outer run sets: `<pid>:<start time>:<ticket id>:<kind>`.
pub const ENV_VAR: &str = "RIGSEM_JOB";

/// The job a nested run claims to be inside.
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
}

/// Export the job to everything the job starts. Called once, before the job is spawned.
pub fn export(job: &ParentJob) {
    // SAFETY: rigsem is single-threaded here (no thread has been started yet), so nobody reads
    // the environment while it changes.
    unsafe { std::env::set_var(ENV_VAR, job.encode()) };
}

/// The decision, separated from the machine so it can be tested: is the claim backed by a
/// running ticket of that owner, and is the owner a live ancestor?
pub fn verify(claim: &ParentJob, tickets: &[Ticket], is_ancestor: &dyn Fn(&ProcId) -> bool) -> bool {
    tickets.iter().any(|t| t.id == claim.ticket && t.state == TicketState::Running && t.owner == claim.owner)
        && is_ancestor(&claim.owner)
}

/// The verified job this process runs inside, or None (no variable, forged, stale, unverifiable).
pub fn current(paths: &Paths) -> Option<ParentJob> {
    let claim = ParentJob::parse(&std::env::var(ENV_VAR).ok()?)?;
    // Cheap checks first: the ancestor test walks the process tree.
    if !platform::is_alive(&claim.owner) {
        return None;
    }
    let ledger = Ledger::open(&paths.db_file).ok()?;
    let tickets = ledger.tickets().ok()?;
    verify(&claim, &tickets, &platform::is_ancestor).then_some(claim)
}

/// For the hook: is the tool call itself running inside a rigsem job?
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
    fn a_backed_live_ancestor_is_trusted() {
        let claim = ParentJob { owner: pid(7), ticket: 3, kind: "k".into() };
        let tickets = [ticket(3, pid(7), TicketState::Running)];
        assert!(verify(&claim, &tickets, &|_| true));
    }

    #[test]
    fn a_forged_claim_is_ignored() {
        let claim = ParentJob { owner: pid(7), ticket: 3, kind: "k".into() };
        // Not an ancestor (a variable copied into an unrelated process).
        assert!(!verify(&claim, &[ticket(3, pid(7), TicketState::Running)], &|_| false));
        // No ticket with that id.
        assert!(!verify(&claim, &[ticket(4, pid(7), TicketState::Running)], &|_| true));
        // Ticket of another owner (pid reuse, wrong start time).
        assert!(!verify(&claim, &[ticket(3, pid(8), TicketState::Running)], &|_| true));
        assert!(!verify(&claim, &[ticket(3, ProcId { start_time: 1, ..pid(7) }, TicketState::Running)], &|_| true));
        // Ticket not running: the parent holds no reservation.
        assert!(!verify(&claim, &[ticket(3, pid(7), TicketState::Waiting)], &|_| true));
        assert!(!verify(&claim, &[], &|_| true));
    }

    #[test]
    fn own_process_is_not_its_own_ancestor() {
        assert!(!platform::is_ancestor(&platform::current_process()));
    }

    #[test]
    fn a_stranger_pid_is_not_an_ancestor() {
        assert!(!platform::is_ancestor(&ProcId { pid: u32::MAX - 1, start_time: 5 }));
    }
}
