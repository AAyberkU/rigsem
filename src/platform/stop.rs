//! Stopping a job's process tree on Linux and macOS when it reaches its maximum run time
//! (`rigsem run --max-time`): SIGTERM to the whole tree, up to `GRACE` for it to exit, then
//! SIGKILL to whatever is left, repeated until nothing is left. The platform supplies the scan
//! (which processes belong to the tree) and the signal call, so the sequence itself is shared
//! and tested without real processes.

use crate::types::ProcId;
use anyhow::Result;
use std::collections::HashSet;
use std::time::{Duration, Instant};

/// How long the tree gets to exit after SIGTERM before SIGKILL.
pub(super) const GRACE: Duration = Duration::from_secs(5);
/// How often the tree is scanned during the grace period.
const GRACE_POLL: Duration = Duration::from_millis(50);
/// Rounds of SIGKILL, and the pause between them: a member may fork between scan and signal.
const KILL_ROUNDS: usize = 8;
const KILL_POLL: Duration = Duration::from_millis(25);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Signal {
    /// Ask the process to exit (SIGTERM).
    Term,
    /// End it (SIGKILL).
    Kill,
}

/// Stop the tree. `scan(known)` returns the live, non-zombie processes of the tree, seeded by the
/// platform's own members plus `known` (every process signalled so far, so one whose parent
/// exited during the grace period and that was reparented is still found). Only the processes
/// of the first scan get SIGTERM; processes that appear later (a cleanup handler's helpers) are
/// left alone until the SIGKILL phase. Returns as soon as a scan finds nothing.
///
/// Each round signals the oldest process first: a parent starts before its children, so a shell
/// gets the signal before the child it waits for can exit and let it run on.
pub(super) fn stop_tree(
    grace: Duration,
    mut scan: impl FnMut(&HashSet<ProcId>) -> HashSet<ProcId>,
    mut send: impl FnMut(ProcId, Signal),
) -> Result<()> {
    let mut known: HashSet<ProcId> = HashSet::new();
    let first = scan(&known);
    if first.is_empty() {
        return Ok(());
    }
    for id in oldest_first(&first) {
        send(id, Signal::Term);
    }
    known.extend(first);
    let deadline = Instant::now() + grace;
    loop {
        let now = Instant::now();
        if now >= deadline {
            break;
        }
        std::thread::sleep(GRACE_POLL.min(deadline - now));
        let left = scan(&known);
        if left.is_empty() {
            return Ok(());
        }
        known.extend(left);
    }
    for _ in 0..KILL_ROUNDS {
        let left = scan(&known);
        if left.is_empty() {
            return Ok(());
        }
        for id in oldest_first(&left) {
            send(id, Signal::Kill);
        }
        known.extend(left);
        std::thread::sleep(KILL_POLL);
    }
    let left = scan(&known);
    anyhow::ensure!(left.is_empty(), "{} process(es) survived SIGKILL", left.len());
    Ok(())
}

/// By start time, then PID (a start time of 0, unknown, comes first).
fn oldest_first(set: &HashSet<ProcId>) -> Vec<ProcId> {
    let mut v: Vec<ProcId> = set.iter().copied().collect();
    v.sort_unstable_by_key(|id| (id.start_time, id.pid));
    v
}

/// Send `sig` to one process. The caller's scan checked the start time just before, so the PID
/// is the process it tracked (a reused PID has another start time).
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(super) fn send(id: ProcId, sig: Signal) {
    let sig = match sig {
        Signal::Term => libc::SIGTERM,
        Signal::Kill => libc::SIGKILL,
    };
    // SAFETY: plain syscall with no memory arguments.
    unsafe { libc::kill(id.pid as libc::pid_t, sig) };
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::collections::HashMap;

    fn p(pid: u32) -> ProcId {
        ProcId { pid, start_time: 1 }
    }

    /// A fake process table: each process has a parent and whether it exits on SIGTERM.
    struct Fake {
        /// pid -> (ppid, exits on TERM)
        alive: HashMap<u32, (u32, bool)>,
        sent: Vec<(u32, Signal)>,
    }

    impl Fake {
        fn new(procs: &[(u32, u32, bool)]) -> RefCell<Fake> {
            RefCell::new(Fake { alive: procs.iter().map(|&(pid, ppid, t)| (pid, (ppid, t))).collect(), sent: Vec::new() })
        }
    }

    /// The tree under root 10 plus every live known process and its descendants.
    fn scan(f: &RefCell<Fake>, known: &HashSet<ProcId>) -> HashSet<ProcId> {
        let f = f.borrow();
        let mut out: HashSet<u32> = known.iter().map(|k| k.pid).filter(|pid| f.alive.contains_key(pid)).collect();
        if f.alive.contains_key(&10) {
            out.insert(10);
        }
        loop {
            let new: Vec<u32> = f
                .alive
                .iter()
                .filter(|(pid, (pp, _))| out.contains(pp) && !out.contains(pid))
                .map(|(pid, _)| *pid)
                .collect();
            if new.is_empty() {
                break;
            }
            out.extend(new);
        }
        out.into_iter().map(p).collect()
    }

    fn send(f: &RefCell<Fake>, id: ProcId, sig: Signal) {
        let mut f = f.borrow_mut();
        f.sent.push((id.pid, sig));
        let exits = f.alive.get(&id.pid).is_some_and(|(_, on_term)| sig == Signal::Kill || *on_term);
        if exits {
            f.alive.remove(&id.pid);
            // Orphans are reparented to init (pid 1), outside the tree.
            for (pp, _) in f.alive.values_mut() {
                if *pp == id.pid {
                    *pp = 1;
                }
            }
        }
    }

    fn kinds(f: &RefCell<Fake>, sig: Signal) -> Vec<u32> {
        let mut v: Vec<u32> = f.borrow().sent.iter().filter(|(_, s)| *s == sig).map(|(pid, _)| *pid).collect();
        v.sort_unstable();
        v
    }

    #[test]
    fn a_tree_that_exits_on_term_gets_no_kill_and_no_grace_wait() {
        let f = Fake::new(&[(10, 5, true), (11, 10, true), (12, 11, true)]);
        let t = Instant::now();
        stop_tree(Duration::from_secs(30), |k| scan(&f, k), |id, s| send(&f, id, s)).unwrap();
        assert!(t.elapsed() < Duration::from_secs(5), "waited {:?}", t.elapsed());
        assert_eq!(kinds(&f, Signal::Term), [10, 11, 12]);
        assert!(kinds(&f, Signal::Kill).is_empty());
        assert!(f.borrow().alive.is_empty());
    }

    #[test]
    fn processes_that_ignore_term_are_killed_after_the_grace_even_when_reparented() {
        // 11 ignores TERM; its parent 10 exits on TERM, so 11 is reparented to init and only the
        // remembered set still finds it.
        let f = Fake::new(&[(10, 5, true), (11, 10, false), (12, 11, false)]);
        let grace = Duration::from_millis(200);
        let t = Instant::now();
        stop_tree(grace, |k| scan(&f, k), |id, s| send(&f, id, s)).unwrap();
        assert!(t.elapsed() >= grace);
        assert_eq!(kinds(&f, Signal::Term), [10, 11, 12]);
        assert_eq!(kinds(&f, Signal::Kill), [11, 12]);
        assert!(f.borrow().alive.is_empty());
    }

    #[test]
    fn parents_are_signalled_before_their_children() {
        let set = HashSet::from([
            ProcId { pid: 7, start_time: 30 },
            ProcId { pid: 9, start_time: 10 },
            ProcId { pid: 8, start_time: 20 },
            ProcId { pid: 3, start_time: 20 },
        ]);
        let pids: Vec<u32> = oldest_first(&set).iter().map(|id| id.pid).collect();
        assert_eq!(pids, [9, 3, 8, 7]);
    }

    #[test]
    fn an_empty_tree_is_left_alone() {
        let f = Fake::new(&[(99, 1, true)]);
        stop_tree(GRACE, |k| scan(&f, k), |id, s| send(&f, id, s)).unwrap();
        assert!(f.borrow().sent.is_empty());
    }

    #[test]
    fn a_survivor_is_an_error() {
        let calls = RefCell::new(0);
        let err = stop_tree(
            Duration::ZERO,
            |_| HashSet::from([p(10)]),
            |_, _| {
                *calls.borrow_mut() += 1;
            },
        )
        .unwrap_err();
        assert!(err.to_string().contains("1 process(es) survived SIGKILL"), "{err}");
        assert_eq!(*calls.borrow(), 1 + KILL_ROUNDS);
    }
}
