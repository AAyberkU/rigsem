//! Opt-in dedupe of identical concurrent runs (`rigsem run --dedupe`).
//! See docs/DESIGN.md "Dedupe". This module only builds the job key; the ledger stores it.

use std::io::Read;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

/// A git call that takes longer than this is given up on (killed); the job then runs normally.
/// `git status` lists untracked files, which can take seconds in a very large working tree.
pub const GIT_TIMEOUT: Duration = Duration::from_secs(10);

/// Which commit of which repository a job runs on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TreeIdentity {
    /// Repository root as git reports it.
    pub root: String,
    /// Full commit hash of HEAD.
    pub head: String,
}

/// Why a job has no key: it runs normally, without sharing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NoShare {
    /// The directory is not in a git repository, or the repository has no commit.
    NoRepo,
    /// git is not installed or cannot be started.
    NoGit,
    /// git did not answer within `GIT_TIMEOUT`.
    GitSlow,
    /// `git status` failed although `git rev-parse` worked.
    StatusFailed,
    /// The working tree is not clean (ignored files do not count). `first` is the first path
    /// git listed, to show what to commit, stash or add to `.gitignore`.
    Dirty { changed: bool, untracked: bool, first: String },
    /// The directory or an argument is not valid Unicode, so the key could not be exact.
    NotUnicode,
}

impl NoShare {
    pub fn reason(&self) -> String {
        match self {
            NoShare::NoRepo => "the directory is not in a git repository with a commit".into(),
            NoShare::NoGit => "git cannot be run".into(),
            NoShare::GitSlow => format!("git took longer than {}s", GIT_TIMEOUT.as_secs()),
            NoShare::StatusFailed => "git status failed".into(),
            NoShare::NotUnicode => "the directory or an argument is not valid Unicode".into(),
            NoShare::Dirty { changed, untracked, first } => {
                let what = match (changed, untracked) {
                    (true, true) => "uncommitted changes and untracked files",
                    (false, true) => "untracked files",
                    _ => "uncommitted changes",
                };
                format!("the working tree has {what} (first: {first})")
            }
        }
    }
}

/// The key of a job: two jobs share a run only when this text is equal. It holds the kind, the
/// exact program and arguments, the directory and the tree identity. Every part is prefixed
/// with its length, so no two different jobs can write the same text.
pub fn job_key(kind: &str, program: &str, args: &[String], cwd: &str, tree: &TreeIdentity) -> String {
    let mut key = String::from("v1");
    let parts = [kind, cwd, tree.root.as_str(), tree.head.as_str(), program];
    for part in parts.into_iter().chain(args.iter().map(String::as_str)) {
        key.push('\u{1f}');
        key.push_str(&part.chars().count().to_string());
        key.push(':');
        key.push_str(part);
    }
    key
}

/// Read the tree identity from the output of `git rev-parse --show-toplevel HEAD` and
/// `git status --porcelain`. Clean means an empty status; `??` lines are untracked files.
pub fn parse_identity(rev_parse: &str, status: &str) -> Result<TreeIdentity, NoShare> {
    let mut lines = rev_parse.lines().map(str::trim).filter(|l| !l.is_empty());
    let (Some(root), Some(head)) = (lines.next(), lines.next()) else { return Err(NoShare::NoRepo) };
    let entries: Vec<&str> = status.lines().map(|l| l.trim_end_matches('\r')).filter(|l| !l.trim().is_empty()).collect();
    if let Some(first) = entries.first() {
        let untracked = entries.iter().any(|l| l.starts_with("??"));
        let changed = entries.iter().any(|l| !l.starts_with("??"));
        let first = first.get(3..).unwrap_or(first).trim().to_string();
        return Err(NoShare::Dirty { changed, untracked, first });
    }
    Ok(TreeIdentity { root: root.to_string(), head: head.to_string() })
}

/// Identity of the tree at `dir`, or the reason there is none.
pub fn tree_identity(dir: &Path) -> Result<TreeIdentity, NoShare> {
    let rev_parse = git(dir, &["rev-parse", "--show-toplevel", "HEAD"]).map_err(|e| match e {
        GitError::Failed => NoShare::NoRepo,
        other => other.into(),
    })?;
    // `normal` lists an untracked directory once instead of every file in it, whatever
    // `status.showUntrackedFiles` says; no rename detection is needed to see a dirty tree.
    let status = git(dir, &["status", "--porcelain", "--untracked-files=normal", "--no-renames"]).map_err(|e| match e {
        GitError::Failed => NoShare::StatusFailed,
        other => other.into(),
    })?;
    parse_identity(&rev_parse, &status)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum GitError {
    /// git could not be started.
    Missing,
    /// git exited with an error.
    Failed,
    /// git did not finish within `GIT_TIMEOUT`; it was killed.
    TimedOut,
}

impl From<GitError> for NoShare {
    fn from(e: GitError) -> NoShare {
        match e {
            GitError::Missing => NoShare::NoGit,
            GitError::TimedOut => NoShare::GitSlow,
            GitError::Failed => NoShare::NoRepo,
        }
    }
}

/// Run git in `dir` and return its stdout. It never takes the index lock (so it cannot disturb
/// the agents that work in the same repository), never prompts, and is killed after
/// `GIT_TIMEOUT`.
fn git(dir: &Path, args: &[&str]) -> Result<String, GitError> {
    let mut child = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .env("GIT_OPTIONAL_LOCKS", "0")
        .env("GIT_TERMINAL_PROMPT", "0")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|_| GitError::Missing)?;
    // Read stdout on a thread so a large status cannot fill the pipe and stall git.
    let (tx, rx) = mpsc::channel();
    if let Some(mut stdout) = child.stdout.take() {
        std::thread::spawn(move || {
            let mut buf = Vec::new();
            let _ = stdout.read_to_end(&mut buf);
            let _ = tx.send(buf);
        });
    }
    let deadline = Instant::now() + GIT_TIMEOUT;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(5)),
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(GitError::TimedOut);
            }
        }
    };
    if !status.success() {
        return Err(GitError::Failed);
    }
    // A helper that git started may still hold the pipe; do not wait past the deadline for it.
    let remaining = deadline.saturating_duration_since(Instant::now()).max(Duration::from_millis(100));
    let out = rx.recv_timeout(remaining).map_err(|_| GitError::TimedOut)?;
    Ok(String::from_utf8_lossy(&out).into_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tree() -> TreeIdentity {
        TreeIdentity { root: "/work/app".into(), head: "a1b2c3".into() }
    }

    fn strs(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| s.to_string()).collect()
    }

    fn key(kind: &str, program: &str, args: &[&str], cwd: &str, tree: &TreeIdentity) -> String {
        job_key(kind, program, &strs(args), cwd, tree)
    }

    #[test]
    fn same_job_same_key() {
        let a = key("cargo:test", "cargo", &["test", "--all"], "/work/app", &tree());
        let b = key("cargo:test", "cargo", &["test", "--all"], "/work/app", &tree());
        assert_eq!(a, b);
    }

    #[test]
    fn any_difference_gives_another_key() {
        let base = key("cargo:test", "cargo", &["test"], "/work/app", &tree());
        assert_ne!(base, key("cargo:build", "cargo", &["test"], "/work/app", &tree()), "kind");
        assert_ne!(base, key("cargo:test", "cargo", &["test", "-q"], "/work/app", &tree()), "argv");
        assert_ne!(base, key("cargo:test", "cargo", &[], "/work/app", &tree()), "argv shorter");
        assert_ne!(base, key("cargo:test", "cargo.exe", &["test"], "/work/app", &tree()), "program");
        assert_ne!(base, key("cargo:test", "cargo", &["test"], "/work/app/sub", &tree()), "cwd");
        let other_commit = TreeIdentity { head: "d4e5f6".into(), ..tree() };
        assert_ne!(base, key("cargo:test", "cargo", &["test"], "/work/app", &other_commit), "commit");
        let other_root = TreeIdentity { root: "/work/other".into(), ..tree() };
        assert_ne!(base, key("cargo:test", "cargo", &["test"], "/work/app", &other_root), "repository");
    }

    #[test]
    fn argument_boundaries_cannot_collide() {
        let a = key("k", "p", &["a b", "c"], "/w", &tree());
        let b = key("k", "p", &["a", "b c"], "/w", &tree());
        let c = key("k", "p", &["a", "b", "c"], "/w", &tree());
        assert_ne!(a, b);
        assert_ne!(a, c);
        assert_ne!(b, c);
        // A separator inside an argument does not make it look like two.
        assert_ne!(key("k", "p", &["a\u{1f}1:b"], "/w", &tree()), key("k", "p", &["a", "b"], "/w", &tree()));
    }

    #[test]
    fn clean_tree_has_an_identity() {
        let id = parse_identity("/work/app\na1b2c3\n", "").unwrap();
        assert_eq!(id, tree());
        assert_eq!(parse_identity("/work/app\r\na1b2c3\r\n", "\n").unwrap(), tree());
    }

    #[test]
    fn dirty_tree_does_not_share() {
        let changed = parse_identity("/work/app\na1b2c3\n", " M src/lib.rs\n").unwrap_err();
        assert_eq!(changed, NoShare::Dirty { changed: true, untracked: false, first: "src/lib.rs".into() });
        assert_eq!(changed.reason(), "the working tree has uncommitted changes (first: src/lib.rs)");
        let untracked = parse_identity("/work/app\na1b2c3\n", "?? build-artifact.txt\n").unwrap_err();
        assert_eq!(untracked.reason(), "the working tree has untracked files (first: build-artifact.txt)");
        let both = parse_identity("/work/app\na1b2c3\n", "?? out/\r\nM  Cargo.toml\r\n").unwrap_err();
        assert_eq!(both.reason(), "the working tree has uncommitted changes and untracked files (first: out/)");
    }

    #[test]
    fn missing_git_output_does_not_share() {
        assert_eq!(parse_identity("", ""), Err(NoShare::NoRepo));
        assert_eq!(parse_identity("/work/app\n", ""), Err(NoShare::NoRepo));
        for why in [NoShare::NoRepo, NoShare::NoGit, NoShare::GitSlow, NoShare::StatusFailed, NoShare::NotUnicode] {
            assert!(!why.reason().is_empty());
        }
    }

    #[test]
    fn a_directory_outside_any_repository_does_not_share() {
        // The temp directory is not in a repository on a normal machine; if it is, there is
        // nothing to assert.
        let dir = std::env::temp_dir().join(format!("rigsem-dedupe-nogit-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        match git(&dir, &["rev-parse", "--show-toplevel"]) {
            Err(GitError::Failed) => assert_eq!(tree_identity(&dir), Err(NoShare::NoRepo)),
            Err(GitError::Missing) => assert_eq!(tree_identity(&dir), Err(NoShare::NoGit)),
            _ => {}
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}
