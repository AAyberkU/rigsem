//! Configuration (TOML) and file locations.
//!
//! Locations, in order of precedence:
//! - `RIGSEM_HOME`: both `config.toml` and `rigsem.db` live in this directory.
//! - Windows: `%APPDATA%\rigsem\config.toml` and `%LOCALAPPDATA%\rigsem\rigsem.db`.
//! - Elsewhere, macOS included: `$XDG_CONFIG_HOME/rigsem/config.toml` (or `~/.config`) and
//!   `$XDG_DATA_HOME/rigsem/rigsem.db` (or `~/.local/share`).
//!
//! A missing config file means all defaults. Unknown keys are rejected so typos surface.

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    pub ram: RamConfig,
    pub vram: VramConfig,
    pub cpu: CpuConfig,
    pub gpu: GpuConfig,
    pub power: PowerConfig,
    pub defaults: DefaultsConfig,
    pub history: HistoryConfig,
    pub queue: QueueConfig,
    pub sampling: SamplingConfig,
    pub hook: HookConfig,
    pub output: OutputConfig,
    pub linux: LinuxConfig,
    pub windows: WindowsConfig,
    pub macos: MacosConfig,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct RamConfig {
    /// Share of total RAM that new jobs may never take (the user's breathing room).
    pub margin_percent: f64,
    /// Pretend the machine has this much RAM (testing, or to cap rigsem below the real amount).
    pub total_override_mb: Option<u64>,
}

impl Default for RamConfig {
    fn default() -> Self {
        Self { margin_percent: 5.0, total_override_mb: None }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct VramConfig {
    /// Share of dedicated VRAM that new jobs may never take (desktop, browser, games).
    pub margin_percent: f64,
    pub total_override_mb: Option<u64>,
    /// Pick the adapter whose name contains this text (case-insensitive). Default: the
    /// discrete adapter with the most dedicated memory.
    pub adapter: Option<String>,
}

impl Default for VramConfig {
    fn default() -> Self {
        Self { margin_percent: 5.0, total_override_mb: None, adapter: None }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct CpuConfig {
    /// Jobs may reserve up to logical_cpus * oversubscribe threads in total.
    pub oversubscribe: f64,
    /// Keep this many logical threads (the highest-numbered ones) out of every job's affinity.
    /// 0 = jobs may use every thread; they already run at Below Normal priority.
    pub reserve_threads: u32,
}

impl Default for CpuConfig {
    fn default() -> Self {
        Self { oversubscribe: 1.0, reserve_threads: 0 }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct GpuConfig {
    /// How many heavy-GPU jobs may run at the same time.
    pub heavy_slots: u32,
    /// A kind whose measured mean GPU utilisation reaches this is heavy.
    pub heavy_threshold_percent: f32,
    /// Hold heavy-GPU jobs in the queue while a game runs.
    pub defer_for_games: bool,
    /// Process names (e.g. "GTA5.exe") that count as a running game.
    pub game_processes: Vec<String>,
    /// Also treat any process outside rigsem whose 3D-engine use reaches this as a game.
    /// 0 disables the automatic detection.
    pub game_gpu_threshold_percent: f32,
}

impl Default for GpuConfig {
    fn default() -> Self {
        Self {
            heavy_slots: 1,
            heavy_threshold_percent: 60.0,
            defer_for_games: false,
            game_processes: Vec::new(),
            game_gpu_threshold_percent: 40.0,
        }
    }
}

/// Thermal pressure at which new jobs wait (`power.defer_on_thermal`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ThermalDefer {
    #[default]
    Off,
    Moderate,
    Heavy,
    Trapping,
}

impl ThermalDefer {
    /// The lowest macOS thermal pressure level (0-4) that holds new jobs; None when off.
    pub fn threshold_level(self) -> Option<u8> {
        match self {
            ThermalDefer::Off => None,
            ThermalDefer::Moderate => Some(1),
            ThermalDefer::Heavy => Some(2),
            ThermalDefer::Trapping => Some(3),
        }
    }
}

/// Opt-in rules that hold new jobs in the queue while the machine is not in shape for heavy
/// work. Only macOS reads them; other systems ignore them. Running jobs are never touched.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct PowerConfig {
    /// New jobs wait while the thermal pressure is at this level or higher.
    pub defer_on_thermal: ThermalDefer,
    /// New jobs wait while the Mac runs on battery below this charge. 0 turns the rule off.
    pub min_battery_percent: u8,
    /// New jobs wait while Low Power Mode is on.
    pub defer_in_low_power_mode: bool,
}

impl Default for PowerConfig {
    fn default() -> Self {
        Self { defer_on_thermal: ThermalDefer::Off, min_battery_percent: 0, defer_in_low_power_mode: false }
    }
}

impl PowerConfig {
    /// Is any rule on? When not, the power state is never read.
    pub fn active(&self) -> bool {
        self.defer_on_thermal != ThermalDefer::Off || self.min_battery_percent > 0 || self.defer_in_low_power_mode
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct DefaultsConfig {
    /// Reservation for a job with no history and no estimate.
    pub ram_mb: u64,
    pub cpu_threads: u32,
    /// Stop a job that runs longer than this many seconds, counted from its start (not from
    /// the queue). `0` = no limit. `rigsem run --max-time` overrides it.
    pub max_run_s: u64,
}

impl Default for DefaultsConfig {
    fn default() -> Self {
        Self { ram_mb: 1024, cpu_threads: 1, max_run_s: 0 }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct HistoryConfig {
    /// How many recent runs of a kind the planner looks at.
    pub window: u32,
    /// Plans reserve the 90th-percentile peak times this factor.
    pub headroom: f64,
}

impl Default for HistoryConfig {
    fn default() -> Self {
        Self { window: 10, headroom: 1.2 }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct QueueConfig {
    /// How often a waiting job re-checks the queue.
    pub poll_ms: u64,
    /// After the oldest waiting job has waited this long, younger jobs may no longer jump it.
    pub starvation_s: u64,
    /// While waiting, print a progress line this often (0 = only the first line).
    pub notify_every_s: u64,
    /// When no rigsem job runs and the oldest waiting job has waited this long, start it even
    /// though the machine reports less free RAM/VRAM than it reserved (memory held by programs
    /// outside rigsem). The CPU, heavy-GPU-slot and game rules still apply. 0 disables.
    pub idle_admit_s: u64,
    /// Same as `rigsem run --dedupe` on every run: a run identical to one that is queued or
    /// running waits for that run's exit code instead of starting again.
    pub dedupe: bool,
}

impl Default for QueueConfig {
    fn default() -> Self {
        Self { poll_ms: 1000, starvation_s: 300, notify_every_s: 60, idle_admit_s: 600, dedupe: false }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct SamplingConfig {
    pub interval_ms: u64,
    /// GPU counters cost more; sample them less often.
    pub gpu_interval_ms: u64,
    /// Usage above the reservation by more than this share triggers a warning.
    pub warn_tolerance_percent: f64,
    /// Shared (spilled) GPU memory above this many MiB triggers a warning.
    pub spill_warn_mb: u64,
}

impl Default for SamplingConfig {
    fn default() -> Self {
        Self { interval_ms: 1000, gpu_interval_ms: 2000, warn_tolerance_percent: 10.0, spill_warn_mb: 256 }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct HookConfig {
    /// Regexes; a shell command that contains a match (as a whole command, see hook.rs) is
    /// wrapped in `rigsem run`. Replacing this list replaces the defaults.
    pub patterns: Vec<String>,
    /// Added to `patterns` without replacing the defaults.
    pub extra_patterns: Vec<String>,
    /// Commands matching any of these are never wrapped.
    pub ignore_patterns: Vec<String>,
    pub wrap_bash: bool,
    pub wrap_powershell: bool,
    /// Add a one-line state summary at session and subagent start.
    pub session_context: bool,
}

impl Default for HookConfig {
    fn default() -> Self {
        Self {
            patterns: default_hook_patterns(),
            extra_patterns: Vec::new(),
            ignore_patterns: Vec::new(),
            wrap_bash: true,
            wrap_powershell: true,
            session_context: true,
        }
    }
}

/// Commands that are usually heavy. Each regex is matched against one simple command
/// (the text between `&&`, `||`, `;`, `|` and newlines), anchored at its start after
/// optional `VAR=value` assignments.
pub fn default_hook_patterns() -> Vec<String> {
    [
        r"cargo\s+(build|test|bench|run|clippy|check|nextest|install)\b",
        r"(msbuild|MSBuild)(\.exe)?\b",
        r"dotnet\s+(build|test|publish|run|pack)\b",
        r"cmake\s+--build\b",
        r"(ninja|make|mingw32-make)(\.exe)?(\s|$)",
        r"(npm|pnpm|yarn|bun)\s+(run\s+)?(build|test|bench)\b",
        r"npx\s+(tsc|vite\s+build|webpack|next\s+build|jest|vitest)\b",
        r"(tsc|vite\s+build|webpack)(\s|$)",
        r"(gradle|gradlew|mvn)(\.bat|\.cmd)?\s",
        r"go\s+(build|test)\b",
        r"(python|python3|py|uv\s+run|pytest)(\.exe)?\s.*\b(train|finetune|generate|render|transcribe|whisper|diffus|infer|bench)",
        r"pytest(\.exe)?(\s|$)",
        r"ollama(\.exe)?\s+(run|create|pull)\b",
        r"(llama-cli|llama-server|llama-bench|whisper-cli|whisper)(\.exe)?\s",
        r"ffmpeg(\.exe)?\s",
        r"(godot|Godot)[\w.\-]*\s.*--(export|headless)",
        r"(Unity|Unity\.exe)\s.*-batchmode",
        r"UnrealEditor-Cmd(\.exe)?\s",
        r"blender(\.exe)?\s.*(-b|--background)\b",
        r"docker\s+(build|compose\s+build)\b",
    ]
    .iter()
    .map(|s| s.to_string())
    .collect()
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct OutputConfig {
    /// Print a one-line summary on stderr when a job ends.
    pub summary: bool,
}

impl Default for OutputConfig {
    fn default() -> Self {
        Self { summary: true }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct LinuxConfig {
    /// Start each job in its own transient systemd user scope in `background.slice`, with a low
    /// `CPUWeight` (and `IOWeight`), so it yields to the whole desktop and not only to the
    /// processes in the agent's own CPU group. Falls back to plain nice where no systemd user
    /// manager is reachable. Ignored on Windows and macOS.
    pub systemd_scope: bool,
    /// `CPUWeight` of the scope, 1 to 10000 (systemd's default is 100).
    pub cpu_weight: u32,
    /// `IOWeight` of the scope, 1 to 10000; 0 leaves it unset.
    pub io_weight: u32,
}

impl Default for LinuxConfig {
    fn default() -> Self {
        Self { systemd_scope: false, cpu_weight: 10, io_weight: 10 }
    }
}

impl LinuxConfig {
    /// The scope weights when the scope is on, clamped to systemd's range.
    pub fn scope_weights(&self) -> Option<crate::platform::ScopeWeights> {
        // io_weight 0 stays 0 (unset); any other value is at least 1 already.
        let io = self.io_weight.min(10_000);
        self.systemd_scope.then(|| crate::platform::ScopeWeights { cpu: self.cpu_weight.clamp(1, 10_000), io })
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct WindowsConfig {
    /// Let programs in a job start children outside its job object with
    /// `CREATE_BREAKAWAY_FROM_JOB`. Off: such a program fails with "access denied", but every
    /// descendant stays in the job and is measured. On: Git Bash (MSYS) starts every program it
    /// runs outside the job, so those jobs measure almost nothing. `rigsem run --allow-breakaway`
    /// turns it on for one job. Ignored on macOS and Linux.
    pub allow_breakaway: bool,
    /// Start the job's root process with `STARTF_USESHOWWINDOW` and `SW_SHOWMINNOACTIVE`, so the
    /// first window it shows opens minimised and without taking focus from the person using the
    /// PC. On by default; `false` turns it off for every job, and `rigsem run --focus` turns it
    /// off for one job. Ignored on macOS and Linux.
    pub background_windows: bool,
    /// Opt-in runaway limit: the whole job (every process in it) may commit at most this many
    /// times its RAM reservation. `0` turns the limit off (the default). See `memory_limit_mb`.
    pub memory_limit_factor: f64,
    /// Floor of the factor limit in MiB, so a small reservation does not get a tiny ceiling.
    pub memory_limit_min_mb: u64,
    /// Absolute ceiling in MiB, also on its own (with the factor off). `0` means none. It wins
    /// over the floor.
    pub memory_limit_max_mb: u64,
    /// Opt-in runaway limit: at most this many processes may be alive in the job at once.
    /// `0` turns the limit off (the default).
    pub active_process_limit: u32,
}

impl Default for WindowsConfig {
    fn default() -> Self {
        Self {
            allow_breakaway: false,
            background_windows: true,
            memory_limit_factor: 0.0,
            memory_limit_min_mb: 2048,
            memory_limit_max_mb: 0,
            active_process_limit: 0,
        }
    }
}

impl WindowsConfig {
    /// The job memory ceiling in MiB for a job that reserves `reserved_mb` of RAM, or None
    /// when no memory limit is configured: `reserved * factor`, at least `memory_limit_min_mb`,
    /// then at most `memory_limit_max_mb` (which also works alone).
    pub fn memory_limit_mb(&self, reserved_mb: u64) -> Option<u64> {
        let factor = (self.memory_limit_factor.is_finite() && self.memory_limit_factor > 0.0)
            .then(|| ((reserved_mb as f64 * self.memory_limit_factor).ceil() as u64).max(self.memory_limit_min_mb));
        match (factor, self.memory_limit_max_mb) {
            (limit, 0) => limit,
            (Some(limit), max) => Some(limit.min(max)),
            (None, max) => Some(max),
        }
    }

    /// The active process ceiling, or None when it is off.
    pub fn process_limit(&self) -> Option<u32> {
        (self.active_process_limit > 0).then_some(self.active_process_limit)
    }
}

/// How a macOS job is scheduled beyond nice +10 (`macos.qos`, `rigsem run --qos`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum MacosQos {
    /// nice +10 and the utility I/O policy only.
    #[default]
    Default,
    /// Also put the job in the system's background band (`setpriority(PRIO_DARWIN_PROCESS, 0,
    /// PRIO_DARWIN_BG)`, what `taskpolicy -b` does): the job leaves the CPU to everything else
    /// and its disk and network I/O is throttled hard.
    Background,
}

impl MacosQos {
    pub fn parse(s: &str) -> Result<MacosQos, String> {
        match s.to_ascii_lowercase().as_str() {
            "default" => Ok(MacosQos::Default),
            "background" => Ok(MacosQos::Background),
            _ => Err(format!("unknown QoS `{s}`: use default or background")),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct MacosConfig {
    /// Hold a power assertion (`PreventUserIdleSystemSleep`) while a job runs, so the Mac does not
    /// idle-sleep in the middle of it. On by default. The display may still sleep. `rigsem run
    /// --no-keep-awake` turns it off for one job, `--keep-awake` on. Ignored on Windows and Linux.
    pub keep_awake: bool,
    /// `default` (nice +10, utility I/O) or `background` (also the system background band: the
    /// job runs about 10 to 20 times slower, and its I/O is throttled). `rigsem run --qos` sets it
    /// for one job. Ignored on Windows and Linux.
    pub qos: MacosQos,
}

impl Default for MacosConfig {
    fn default() -> Self {
        Self { keep_awake: true, qos: MacosQos::Default }
    }
}

impl MacosConfig {
    /// Whether a job keeps the machine awake: the per-run flag (`--keep-awake` /
    /// `--no-keep-awake`) when given, else the config key. Always false off macOS.
    pub fn wants_keep_awake(&self, flag: Option<bool>) -> bool {
        cfg!(target_os = "macos") && flag.unwrap_or(self.keep_awake)
    }
}

/// Resolved file locations.
#[derive(Debug, Clone, PartialEq)]
pub struct Paths {
    pub config_file: PathBuf,
    pub db_file: PathBuf,
}

impl Paths {
    pub fn resolve() -> Result<Paths> {
        if let Some(home) = std::env::var_os("RIGSEM_HOME").filter(|v| !v.is_empty()) {
            let home = PathBuf::from(home);
            return Ok(Paths { config_file: home.join("config.toml"), db_file: home.join("rigsem.db") });
        }
        if cfg!(windows) {
            let roaming = std::env::var_os("APPDATA").context("APPDATA is not set")?;
            let local = std::env::var_os("LOCALAPPDATA").context("LOCALAPPDATA is not set")?;
            Ok(Paths {
                config_file: PathBuf::from(roaming).join("rigsem").join("config.toml"),
                db_file: PathBuf::from(local).join("rigsem").join("rigsem.db"),
            })
        } else {
            let var = |name: &str| std::env::var_os(name).map(PathBuf::from);
            xdg_paths(var("XDG_CONFIG_HOME"), var("XDG_DATA_HOME"), || {
                // An absolute HOME, else the user database; a relative HOME as the last resort
                // (rigsem used it before), so the job still runs.
                var("HOME")
                    .filter(|h| h.is_absolute())
                    .or_else(passwd_home)
                    .or_else(|| var("HOME").filter(|h| !h.as_os_str().is_empty()))
            })
        }
    }
}

/// The home directory in the user database (`getpwuid_r`), whatever HOME says.
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn passwd_home() -> Option<PathBuf> {
    use std::ffi::{CStr, OsStr};
    use std::os::unix::ffi::OsStrExt;
    let mut buf = vec![0 as libc::c_char; 16 * 1024];
    // SAFETY: zeroed passwd is a valid out-value; `buf` outlives the call and the use of `pw_dir`.
    let mut pwd: libc::passwd = unsafe { std::mem::zeroed() };
    let mut result: *mut libc::passwd = std::ptr::null_mut();
    // SAFETY: every pointer is valid for the call and `buf.len()` is its size.
    let rc = unsafe { libc::getpwuid_r(libc::getuid(), &mut pwd, buf.as_mut_ptr(), buf.len(), &mut result) };
    if rc != 0 || result.is_null() || pwd.pw_dir.is_null() {
        return None;
    }
    // SAFETY: on success `pw_dir` points to a NUL-terminated string inside `buf`.
    let dir = unsafe { CStr::from_ptr(pwd.pw_dir) };
    Some(PathBuf::from(OsStr::from_bytes(dir.to_bytes()))).filter(|p| p.is_absolute())
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn passwd_home() -> Option<PathBuf> {
    std::env::home_dir()
}

/// macOS and Linux: `$XDG_CONFIG_HOME/rigsem/config.toml` and `$XDG_DATA_HOME/rigsem/rigsem.db`,
/// else under `~/.config` and `~/.local/share`. The XDG spec says to ignore an empty or relative
/// value; taking it would put the database in whatever directory rigsem runs in, a different
/// one per project. The home directory is only needed when an XDG variable is not usable.
fn xdg_paths(config: Option<PathBuf>, data: Option<PathBuf>, home: impl Fn() -> Option<PathBuf>) -> Result<Paths> {
    let usable = |p: Option<PathBuf>| p.filter(|p| p.is_absolute());
    let under_home = |rel: &[&str]| -> Result<PathBuf> {
        let home = home().context("HOME is not set and no home directory was found")?;
        Ok(rel.iter().fold(home, |p, part| p.join(part)))
    };
    let config = match usable(config) {
        Some(p) => p,
        None => under_home(&[".config"])?,
    };
    let data = match usable(data) {
        Some(p) => p,
        None => under_home(&[".local", "share"])?,
    };
    Ok(Paths { config_file: config.join("rigsem").join("config.toml"), db_file: data.join("rigsem").join("rigsem.db") })
}

impl Config {
    /// Load the config file, or defaults when it does not exist.
    pub fn load(path: &Path) -> Result<Config> {
        match std::fs::read_to_string(path) {
            Ok(text) => Self::parse(&text).with_context(|| format!("invalid config {}", path.display())),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Config::default()),
            Err(e) => Err(e).with_context(|| format!("cannot read config {}", path.display())),
        }
    }

    pub fn parse(text: &str) -> Result<Config> {
        Ok(toml::from_str(text)?)
    }

    /// The default config as commented TOML, for `rigsem config init`.
    pub fn default_toml() -> String {
        let body = toml::to_string_pretty(&Config::default()).unwrap_or_default();
        format!(
            "# rigsem configuration. Delete a key to get its default back.\n\
             # Reference: https://github.com/AAyberkU/rigsem/blob/main/docs/CONFIG.md\n\n{body}"
        )
    }

    /// All hook patterns in effect (patterns + extra_patterns).
    pub fn hook_patterns(&self) -> Vec<String> {
        self.hook.patterns.iter().chain(self.hook.extra_patterns.iter()).cloned().collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn xdg_paths_ignore_empty_and_relative_values() {
        let p = |s: &str| Some(PathBuf::from(s));
        let home = || p("/home/u");
        let both = xdg_paths(p("/x/cfg"), p("/x/data"), home).unwrap();
        assert_eq!(both.config_file, PathBuf::from("/x/cfg/rigsem/config.toml"));
        assert_eq!(both.db_file, PathBuf::from("/x/data/rigsem/rigsem.db"));
        // XDG_CONFIG_HOME= and XDG_DATA_HOME=rel: the defaults under the home directory.
        let bad = xdg_paths(p(""), p("rel"), home).unwrap();
        assert_eq!(bad.config_file, PathBuf::from("/home/u/.config/rigsem/config.toml"));
        assert_eq!(bad.db_file, PathBuf::from("/home/u/.local/share/rigsem/rigsem.db"));
        // Without a home directory, usable XDG variables are enough...
        assert_eq!(xdg_paths(p("/x/cfg"), p("/x/data"), || None).unwrap(), both);
        // ...and without them it is an error.
        assert!(xdg_paths(None, p("/x/data"), || None).is_err());
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn the_user_database_has_an_absolute_home() {
        assert!(passwd_home().is_some_and(|h| h.is_absolute()));
    }

    #[test]
    fn empty_file_is_defaults() {
        assert_eq!(Config::parse("").unwrap(), Config::default());
    }

    #[test]
    fn partial_override_keeps_other_defaults() {
        let c = Config::parse("[ram]\nmargin_percent = 7.5\n").unwrap();
        assert_eq!(c.ram.margin_percent, 7.5);
        assert_eq!(c.vram, VramConfig::default());
    }

    #[test]
    fn unknown_key_is_an_error() {
        assert!(Config::parse("[ram]\nmargn_percent = 1\n").is_err());
    }

    #[test]
    fn default_toml_round_trips() {
        assert_eq!(Config::parse(&Config::default_toml()).unwrap(), Config::default());
    }

    #[test]
    fn idle_admit_default_and_override() {
        assert_eq!(Config::default().queue.idle_admit_s, 600);
        assert!(Config::default_toml().contains("idle_admit_s = 600"));
        assert_eq!(Config::parse("[queue]\nidle_admit_s = 0\n").unwrap().queue.idle_admit_s, 0);
    }

    #[test]
    fn dedupe_is_off_by_default() {
        assert!(!Config::default().queue.dedupe);
        assert!(Config::default_toml().contains("dedupe = false"));
        assert!(Config::parse("[queue]\ndedupe = true\n").unwrap().queue.dedupe);
    }

    #[test]
    fn max_run_default_and_override() {
        assert_eq!(Config::default().defaults.max_run_s, 0);
        assert!(Config::default_toml().contains("max_run_s = 0"));
        let c = Config::parse(
            "[defaults]
max_run_s = 1800
",
        )
        .unwrap();
        assert_eq!((c.defaults.max_run_s, c.defaults.ram_mb), (1800, 1024));
    }

    #[test]
    fn systemd_scope_is_off_by_default() {
        let c = Config::default();
        assert!(!c.linux.systemd_scope);
        assert_eq!(c.linux.scope_weights(), None);
        let text = Config::default_toml();
        assert!(text.contains("[linux]\nsystemd_scope = false\ncpu_weight = 10\nio_weight = 10\n"), "{text}");
        let on = Config::parse("[linux]\nsystemd_scope = true\n").unwrap();
        assert_eq!(on.linux.scope_weights(), Some(crate::platform::ScopeWeights { cpu: 10, io: 10 }));
        let edge = Config::parse("[linux]\nsystemd_scope = true\ncpu_weight = 0\nio_weight = 0\n").unwrap();
        assert_eq!(edge.linux.scope_weights(), Some(crate::platform::ScopeWeights { cpu: 1, io: 0 }));
        let big = Config::parse("[linux]\nsystemd_scope = true\ncpu_weight = 99999\nio_weight = 99999\n").unwrap();
        assert_eq!(big.linux.scope_weights(), Some(crate::platform::ScopeWeights { cpu: 10_000, io: 10_000 }));
        assert!(Config::parse("[linux]\ncpu_quota = 10\n").is_err());
    }

    #[test]
    fn breakaway_is_off_by_default() {
        let c = Config::default();
        assert!(!c.windows.allow_breakaway);
        let text = Config::default_toml();
        assert!(text.contains("[windows]\nallow_breakaway = false\n"), "{text}");
        assert!(Config::parse("[windows]\nallow_breakaway = true\n").unwrap().windows.allow_breakaway);
        assert!(Config::parse("[windows]\nbreakaway = true\n").is_err());
    }

    #[test]
    fn macos_qos_is_default_and_parses() {
        let c = Config::default();
        assert_eq!(c.macos.qos, MacosQos::Default);
        let text = Config::default_toml();
        assert!(text.contains("[macos]\nkeep_awake = true\nqos = \"default\"\n"), "{text}");
        assert_eq!(Config::parse("[macos]\nqos = \"background\"\n").unwrap().macos.qos, MacosQos::Background);
        assert!(Config::parse("[macos]\nqos = \"utility\"\n").is_err());
        assert!(Config::parse("[macos]\nbackground = true\n").is_err());
        assert_eq!(MacosQos::parse("Background"), Ok(MacosQos::Background));
        assert_eq!(MacosQos::parse("default"), Ok(MacosQos::Default));
        assert!(MacosQos::parse("fast").is_err());
    }

    #[test]
    fn power_rules_are_off_by_default() {
        let c = Config::default();
        assert_eq!(c.power, PowerConfig::default());
        assert!(!c.power.active());
        let text = Config::default_toml();
        assert!(
            text.contains("[power]\ndefer_on_thermal = \"off\"\nmin_battery_percent = 0\ndefer_in_low_power_mode = false\n"),
            "{text}"
        );
    }

    #[test]
    fn power_rules_parse() {
        let c = Config::parse(
            "[power]\ndefer_on_thermal = \"heavy\"\nmin_battery_percent = 20\ndefer_in_low_power_mode = true\n",
        )
        .unwrap();
        assert!(c.power.active());
        assert_eq!(c.power.defer_on_thermal.threshold_level(), Some(2));
        assert_eq!(c.power.min_battery_percent, 20);
        assert!(c.power.defer_in_low_power_mode);
        assert_eq!(
            Config::parse("[power]\ndefer_on_thermal = \"moderate\"\n").unwrap().power.defer_on_thermal.threshold_level(),
            Some(1)
        );
        assert_eq!(
            Config::parse("[power]\ndefer_on_thermal = \"trapping\"\n").unwrap().power.defer_on_thermal.threshold_level(),
            Some(3)
        );
        assert!(Config::parse("[power]\nmin_battery_percent = 20\n").unwrap().power.active());
        assert!(Config::parse("[power]\ndefer_on_thermal = \"serious\"\n").is_err());
        assert!(Config::parse("[power]\nmin_battery_percent = 300\n").is_err());
        assert!(Config::parse("[power]\ndefer_on_heat = true\n").is_err());
    }

    #[test]
    fn keep_awake_is_on_by_default() {
        let c = Config::default();
        assert!(c.macos.keep_awake);
        let text = Config::default_toml();
        assert!(text.contains("[macos]\nkeep_awake = true\n"), "{text}");
        assert!(!Config::parse("[macos]\nkeep_awake = false\n").unwrap().macos.keep_awake);
        assert!(Config::parse("[queue]\n").unwrap().macos.keep_awake);
        assert!(Config::parse("[macos]\nawake = true\n").is_err());
        // The decision: the flag wins over the config, and only on macOS.
        let on = cfg!(target_os = "macos");
        assert_eq!(c.macos.wants_keep_awake(None), on);
        assert_eq!(c.macos.wants_keep_awake(Some(true)), on);
        assert!(!c.macos.wants_keep_awake(Some(false)));
        let cfg_off = MacosConfig { keep_awake: false, ..MacosConfig::default() };
        assert!(!cfg_off.wants_keep_awake(None));
        assert_eq!(cfg_off.wants_keep_awake(Some(true)), on);
        assert!(!cfg_off.wants_keep_awake(Some(false)));
    }

    #[test]
    fn background_windows_is_on_by_default() {
        let c = Config::default();
        assert!(c.windows.background_windows);
        let text = Config::default_toml();
        assert!(text.contains("[windows]\nallow_breakaway = false\nbackground_windows = true\n"), "{text}");
        assert!(Config::parse("[windows]\n").unwrap().windows.background_windows);
        assert!(!Config::parse("[windows]\nbackground_windows = false\n").unwrap().windows.background_windows);
        assert!(Config::parse("[windows]\nno_focus = true\n").is_err());
    }

    #[test]
    fn runaway_limits_are_off_by_default() {
        let c = Config::default();
        assert_eq!(c.windows.memory_limit_mb(8192), None);
        assert_eq!(c.windows.process_limit(), None);
        let text = Config::default_toml();
        for line in [
            "allow_breakaway = false",
            "memory_limit_factor = 0.0",
            "memory_limit_min_mb = 2048",
            "memory_limit_max_mb = 0",
            "active_process_limit = 0",
        ] {
            assert!(text.contains(&format!("{line}\n")), "{line}: {text}");
        }
        let w =
            Config::parse("[windows]\nmemory_limit_factor = 4\nmemory_limit_max_mb = 16000\nactive_process_limit = 50\n")
                .unwrap()
                .windows;
        assert_eq!((w.memory_limit_factor, w.memory_limit_max_mb, w.process_limit()), (4.0, 16000, Some(50)));
        assert!(Config::parse("[windows]\nmemory_limit = 4\n").is_err());
    }

    #[test]
    fn memory_limit_is_factor_floor_and_cap() {
        let w = |factor: f64, min: u64, max: u64| WindowsConfig {
            memory_limit_factor: factor,
            memory_limit_min_mb: min,
            memory_limit_max_mb: max,
            ..WindowsConfig::default()
        };
        // Factor of the reservation.
        assert_eq!(w(4.0, 2048, 0).memory_limit_mb(2048), Some(8192));
        assert_eq!(w(1.5, 0, 0).memory_limit_mb(1001), Some(1502));
        // The floor lifts a small reservation.
        assert_eq!(w(4.0, 2048, 0).memory_limit_mb(100), Some(2048));
        // The cap wins over factor and floor.
        assert_eq!(w(4.0, 2048, 0).memory_limit_mb(10_000), Some(40_000));
        assert_eq!(w(4.0, 2048, 16_000).memory_limit_mb(10_000), Some(16_000));
        assert_eq!(w(4.0, 2048, 1000).memory_limit_mb(100), Some(1000));
        // The cap works alone; factor 0, negative or not a number is off.
        assert_eq!(w(0.0, 2048, 8000).memory_limit_mb(100), Some(8000));
        assert_eq!(w(0.0, 2048, 0).memory_limit_mb(100), None);
        assert_eq!(w(-1.0, 2048, 0).memory_limit_mb(100), None);
        assert_eq!(w(f64::NAN, 2048, 0).memory_limit_mb(100), None);
    }

    #[test]
    fn default_patterns_compile() {
        for p in default_hook_patterns() {
            regex::Regex::new(&p).unwrap();
        }
    }
}
