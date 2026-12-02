//! Placeholder for systems without a port yet. Compiles everywhere. Measuring the machine is
//! not supported (`Probe`, `list_gpus` return an error), but `Job` really runs the program, so
//! `rigsem run` fails open: the job runs without a reservation and rigsem exits with its exit
//! code. A Linux port replaces this with a real module (see CONTRIBUTING.md).

use super::{Check, LaunchOptions};
use crate::types::{GpuInfo, JobSample, ProcId, SystemSnapshot};
use anyhow::{Context, Result, bail};
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus};
use std::time::{Duration, Instant};

const MSG: &str = "rigsem supports only Windows and macOS so far; a port for this OS is welcome (see CONTRIBUTING.md)";

/// How often `wait_timeout` checks whether the child has exited.
const POLL: Duration = Duration::from_millis(20);

pub struct Probe;

impl Probe {
    pub fn new(_cfg: &crate::config::Config) -> Result<Probe> {
        bail!(MSG)
    }
    pub fn snapshot(&mut self) -> Result<SystemSnapshot> {
        bail!(MSG)
    }
    pub fn detect_game(&mut self, _exclude: &[u32]) -> Result<Option<String>> {
        bail!(MSG)
    }
}

/// A plain child process: no priorities, no tree measurement.
pub struct Job {
    child: Child,
    root: ProcId,
    exit_code: Option<i32>,
}

impl Job {
    /// Start `program args` with inherited stdio, cwd and environment plus `opts.env`; the other
    /// options are ignored.
    pub fn spawn(program: &Path, args: &[OsString], opts: &LaunchOptions) -> Result<Job> {
        let child = Command::new(program)
            .args(args)
            .envs(opts.env.iter().map(|(k, v)| (k, v)))
            .spawn()
            .with_context(|| format!("cannot start {}", program.display()))?;
        let root = ProcId { pid: child.id(), start_time: 0 };
        Ok(Job { child, root, exit_code: None })
    }

    pub fn root(&self) -> ProcId {
        self.root
    }

    /// Wait up to `timeout` for the child to exit; Some(exit code) when it has.
    pub fn wait_timeout(&mut self, timeout: Duration) -> Result<Option<i32>> {
        if self.exit_code.is_some() {
            return Ok(self.exit_code);
        }
        let deadline = Instant::now() + timeout;
        loop {
            if let Some(status) = self.child.try_wait().context("cannot wait for the job")? {
                self.exit_code = Some(exit_code(status));
                return Ok(self.exit_code);
            }
            let now = Instant::now();
            if now >= deadline {
                return Ok(None);
            }
            std::thread::sleep(POLL.min(deadline - now));
        }
    }

    /// Kill the child. Without a process-tree API here, only the root process is reached.
    pub fn kill_tree(&mut self) -> Result<()> {
        let _ = self.child.kill();
        Ok(())
    }

    /// Nothing is measured here; only the root process is reported.
    pub fn sample(&mut self, _with_gpu: bool) -> Result<JobSample> {
        Ok(JobSample { procs: vec![self.root], ..JobSample::default() })
    }
}

/// The exit code, or 128 + signal number for a child killed by a signal (like a shell).
fn exit_code(status: ExitStatus) -> i32 {
    if let Some(code) = status.code() {
        return code;
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        if let Some(signal) = status.signal() {
            return 128 + signal;
        }
    }
    1
}

pub fn current_process() -> ProcId {
    ProcId { pid: std::process::id(), start_time: 0 }
}

pub fn is_alive(p: &ProcId) -> bool {
    p.pid == std::process::id()
}

/// Ancestry cannot be read here: a nested run is recognised only through `RIGSEM_JOB`, and
/// `is_alive` cannot confirm another process, so nested runs keep the normal behaviour.
pub fn ancestors() -> Vec<ProcId> {
    Vec::new()
}

pub fn plain_command(program: &Path, args: &[OsString]) -> Command {
    let mut cmd = Command::new(program);
    cmd.args(args);
    cmd
}

pub fn resolve_program(name: &str) -> Option<PathBuf> {
    let p = Path::new(name);
    if p.components().count() > 1 {
        return p.exists().then(|| p.to_path_buf());
    }
    std::env::split_paths(&std::env::var_os("PATH")?).map(|d| d.join(name)).find(|c| c.is_file())
}

pub fn ignore_ctrl_c() {}

pub fn list_gpus() -> Result<Vec<GpuInfo>> {
    bail!(MSG)
}

pub fn doctor(_cfg: &crate::config::Config) -> Vec<Check> {
    vec![Check { name: "platform".into(), ok: false, detail: MSG.into() }]
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    fn job_runs_and_returns_the_exit_code() {
        let args: Vec<OsString> = vec!["-c".into(), "sleep 0.2; exit 3".into()];
        let mut job = Job::spawn(Path::new("/bin/sh"), &args, &LaunchOptions::default()).unwrap();
        assert_eq!(job.sample(true).unwrap().procs, vec![job.root()]);
        let mut code = None;
        for _ in 0..100 {
            code = job.wait_timeout(Duration::from_millis(100)).unwrap();
            if code.is_some() {
                break;
            }
        }
        assert_eq!(code, Some(3));
        assert_eq!(job.wait_timeout(Duration::ZERO).unwrap(), Some(3));
    }

    #[test]
    fn missing_program_is_an_error() {
        assert!(Job::spawn(Path::new("/nonexistent/rigsem-test"), &[], &LaunchOptions::default()).is_err());
    }
}
