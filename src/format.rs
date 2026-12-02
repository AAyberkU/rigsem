//! Compact text formatting shared by the commands: GB with one decimal, short durations.

use crate::types::{GpuClass, Plan, PlanSource, Resources};

/// MiB as GB with one decimal (1 GB = 1024 MiB), without the unit.
pub fn gb(mb: u64) -> String {
    format!("{:.1}", mb as f64 / 1024.0)
}

/// The one-line warning when a job asks for more VRAM than the GPU can use on this Mac (the Metal
/// working-set limit). Display only: the job still runs. None when nothing is wrong or unknown.
pub fn vram_limit_warning(kind: &str, vram_mb: u64, limit_mb: Option<u64>) -> Option<String> {
    let limit = limit_mb.filter(|&l| l > 0)?;
    (vram_mb > limit).then(|| {
        format!(
            "rigsem: {kind} asks for {} GB VRAM, the GPU can use at most {} GB on this Mac (iogpu.wired_limit_mb)",
            gb(vram_mb),
            gb(limit)
        )
    })
}

/// `0.4s`, `42s`, `2m10s`, `1h05m`.
pub fn dur(ms: u64) -> String {
    let s = ms / 1000;
    if s < 10 {
        let tenths = ms / 100;
        format!("{}.{}s", tenths / 10, tenths % 10)
    } else if s < 60 {
        format!("{s}s")
    } else if s < 3600 {
        format!("{}m{:02}s", s / 60, s % 60)
    } else {
        format!("{}h{:02}m", s / 3600, (s % 3600) / 60)
    }
}

/// A configured limit as typed: `45s`, `30m`, `2h`, `1h30m`, `1d`.
pub fn limit(secs: u64) -> String {
    let (d, h, m, s) = (secs / 86_400, secs % 86_400 / 3600, secs % 3600 / 60, secs % 60);
    let mut out = String::new();
    for (n, unit) in [(d, 'd'), (h, 'h'), (m, 'm'), (s, 's')] {
        if n > 0 {
            out.push_str(&format!("{n}{unit}"));
        }
    }
    if out.is_empty() { "0s".into() } else { out }
}

/// Time since `then_ms`, coarse: `40s`, `12m`, `3h`, `2d`.
pub fn ago(now_ms: i64, then_ms: i64) -> String {
    let s = (now_ms - then_ms).max(0) / 1000;
    match s {
        0..60 => format!("{s}s"),
        60..3600 => format!("{}m", s / 60),
        3600..86400 => format!("{}h", s / 3600),
        _ => format!("{}d", s / 86400),
    }
}

pub fn elapsed_ms(now_ms: i64, then_ms: i64) -> u64 {
    u64::try_from(now_ms - then_ms).unwrap_or(0)
}

pub fn gpu_class(g: GpuClass) -> &'static str {
    match g {
        GpuClass::None => "none",
        GpuClass::Light => "light",
        GpuClass::Heavy => "heavy",
    }
}

/// `from history, 5 runs` / `declared` / `default` / `override`.
pub fn source(p: &Plan) -> String {
    match p.source {
        PlanSource::History => format!("from history, {} run{}", p.runs_used, if p.runs_used == 1 { "" } else { "s" }),
        PlanSource::Declared => "declared".to_string(),
        PlanSource::Default => "default".to_string(),
        PlanSource::Override if p.runs_used > 0 => "override, rest from history".to_string(),
        PlanSource::Override => "override".to_string(),
    }
}

/// `RAM 2.0 GB, CPU 4, VRAM 2.0 GB, GPU heavy` (VRAM and GPU only when used).
pub fn resources(r: &Resources) -> String {
    let mut s = format!("RAM {} GB, CPU {}", gb(r.ram_mb), r.cpu_threads);
    if r.vram_mb > 0 {
        s.push_str(&format!(", VRAM {} GB", gb(r.vram_mb)));
    }
    if r.gpu != GpuClass::None {
        s.push_str(&format!(", GPU {}", gpu_class(r.gpu)));
    }
    s
}

/// Cut to at most `max` characters, marking the cut with "...".
pub fn truncate(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        return s.to_string();
    }
    let mut t: String = s.chars().take(max.saturating_sub(3)).collect();
    t.push_str("...");
    t
}

pub fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn limits() {
        assert_eq!(limit(0), "0s");
        assert_eq!(limit(2), "2s");
        assert_eq!(limit(1800), "30m");
        assert_eq!(limit(7200), "2h");
        assert_eq!(limit(5400), "1h30m");
        assert_eq!(limit(90_061), "1d1h1m1s");
    }

    #[test]
    fn gigabytes() {
        assert_eq!(gb(0), "0.0");
        assert_eq!(gb(1024), "1.0");
        assert_eq!(gb(2355), "2.3");
        assert_eq!(gb(32358), "31.6");
    }

    #[test]
    fn vram_limit_warning_decision() {
        let w = vram_limit_warning("llama:serve", 20480, Some(16384)).unwrap();
        assert_eq!(
            w,
            "rigsem: llama:serve asks for 20.0 GB VRAM, the GPU can use at most 16.0 GB on this Mac (iogpu.wired_limit_mb)"
        );
        // At the limit, below it, no VRAM asked, or an unknown limit: silent.
        assert_eq!(vram_limit_warning("k", 16384, Some(16384)), None);
        assert_eq!(vram_limit_warning("k", 4096, Some(16384)), None);
        assert_eq!(vram_limit_warning("k", 0, Some(16384)), None);
        assert_eq!(vram_limit_warning("k", 20480, None), None);
        assert_eq!(vram_limit_warning("k", 20480, Some(0)), None);
    }

    #[test]
    fn durations() {
        assert_eq!(dur(0), "0.0s");
        assert_eq!(dur(420), "0.4s");
        assert_eq!(dur(9_990), "9.9s");
        assert_eq!(dur(42_000), "42s");
        assert_eq!(dur(130_000), "2m10s");
        assert_eq!(dur(62_000), "1m02s");
        assert_eq!(dur(3_900_000), "1h05m");
        assert_eq!(ago(100_000, 60_000), "40s");
        assert_eq!(ago(0, 10), "0s");
        assert_eq!(ago(7_200_000, 0), "2h");
        assert_eq!(ago(200_000_000, 0), "2d");
        assert_eq!(elapsed_ms(5, 10), 0);
    }

    #[test]
    fn resources_text() {
        let r = Resources { ram_mb: 2048, vram_mb: 0, cpu_threads: 4, gpu: GpuClass::None };
        assert_eq!(resources(&r), "RAM 2.0 GB, CPU 4");
        let r = Resources { ram_mb: 2048, vram_mb: 6144, cpu_threads: 1, gpu: GpuClass::Heavy };
        assert_eq!(resources(&r), "RAM 2.0 GB, CPU 1, VRAM 6.0 GB, GPU heavy");
    }

    #[test]
    fn truncation() {
        assert_eq!(truncate("abc", 3), "abc");
        assert_eq!(truncate("abcdef", 5), "ab...");
    }
}
