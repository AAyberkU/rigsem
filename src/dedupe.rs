//! Opt-in dedupe of identical concurrent runs (`rigsem run --dedupe`).
//! See docs/DESIGN.md "Dedupe". This module only builds the job key; the ledger stores it.

use std::path::Path;
use std::process::{Command, Stdio};

/// Which commit of which repository a job runs on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TreeIdentity {
    /// Repository root as git reports it.
    pub root: String,
    /// Full commit hash of HEAD.
    pub head: String,
}

/// Why a job has no key: it runs normally, without sharing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NoShare {
    /// The directory is not in a git repository with a commit, or git cannot be run.
    NoGit,
    /// The working tree has uncommitted changes or untracked files (ignored files do not count).
    Dirty,
}

impl NoShare {
    pub fn reason(self) -> &'static str {
        match self {
            NoShare::NoGit => "the directory is not in a git repository (or git is not available)",
            NoShare::Dirty => "the working tree has uncommitted changes",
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
/// `git status --porcelain`. Clean means an empty status.
pub fn parse_identity(rev_parse: &str, status: &str) -> Result<TreeIdentity, NoShare> {
    let mut lines = rev_parse.lines().map(str::trim).filter(|l| !l.is_empty());
    let (Some(root), Some(head)) = (lines.next(), lines.next()) else { return Err(NoShare::NoGit) };
    if !status.trim().is_empty() {
        return Err(NoShare::Dirty);
    }
    Ok(TreeIdentity { root: root.to_string(), head: head.to_string() })
}

/// Identity of the tree at `dir`, or the reason there is none.
pub fn tree_identity(dir: &Path) -> Result<TreeIdentity, NoShare> {
    let rev_parse = git(dir, &["rev-parse", "--show-toplevel", "HEAD"]).ok_or(NoShare::NoGit)?;
    let status = git(dir, &["status", "--porcelain"]).ok_or(NoShare::NoGit)?;
    parse_identity(&rev_parse, &status)
}

/// Run git in `dir` and return its stdout; None when git is missing or fails. It never takes
/// the index lock, so it cannot disturb the agents that work in the same repository.
fn git(dir: &Path, args: &[&str]) -> Option<String> {
    let out = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .env("GIT_OPTIONAL_LOCKS", "0")
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    out.status.success().then(|| String::from_utf8_lossy(&out.stdout).into_owned())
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
        assert_eq!(parse_identity("/work/app\na1b2c3\n", " M src/lib.rs\n"), Err(NoShare::Dirty));
        assert_eq!(parse_identity("/work/app\na1b2c3\n", "?? notes.txt\n"), Err(NoShare::Dirty));
    }

    #[test]
    fn missing_git_output_does_not_share() {
        assert_eq!(parse_identity("", ""), Err(NoShare::NoGit));
        assert_eq!(parse_identity("/work/app\n", ""), Err(NoShare::NoGit));
        assert!(!NoShare::NoGit.reason().is_empty());
        assert!(!NoShare::Dirty.reason().is_empty());
    }

    #[test]
    fn a_directory_outside_any_repository_does_not_share() {
        // The temp directory is not in a repository on a normal machine; if it is, there is
        // nothing to assert.
        let dir = std::env::temp_dir().join(format!("rigsem-dedupe-nogit-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let in_repo = git(&dir, &["rev-parse", "--show-toplevel"]).is_some();
        if !in_repo {
            assert_eq!(tree_identity(&dir), Err(NoShare::NoGit));
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}
