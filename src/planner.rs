//! Job kinds and plans: what a job is called and how much it reserves. Pure logic.
//! See docs/DESIGN.md "Kinds" and "Planning".

use crate::config::{Config, default_hook_patterns};
use crate::shell::{self, program_stem};
use crate::types::{Declared, GpuClass, Plan, PlanSource, Resources, RunRecord};
use regex::Regex;
use std::sync::OnceLock;

/// Kinds are cut to this many characters.
const MAX_KIND_CHARS: usize = 80;
/// How deep shell wrappers (`bash -c "cmd /c ..."`) are unwrapped.
const MAX_DEPTH: u8 = 3;
/// Plans round memory up to a multiple of this (MiB).
const ROUND_MB: u64 = 64;
/// Upper bound for a planned CPU reservation; admission clamps it further.
const MAX_CPU: u32 = 1024;
/// Mean GPU utilisation (%) from which a run counts as using the GPU.
const GPU_USE_PERCENT: f32 = 5.0;

/// Runs shorter than this (ms) are always learned (see `measured_almost_nothing`).
const UNMEASURED_MIN_WALL_MS: u64 = 60_000;
/// Peak RAM (MiB) below which a longer run measured almost nothing. A Git Bash or cmd.exe
/// root on its own is about 5-12 MiB.
const UNMEASURED_MAX_RAM_MB: u64 = 32;
/// Mean cores below which a longer run measured almost nothing.
const UNMEASURED_MAX_CORES: f32 = 0.05;

/// Tools whose subcommand words name the job (`cargo build`, `npm run build`).
const SUBCOMMAND_TOOLS: &[&str] = &[
    "cargo",
    "npm",
    "pnpm",
    "yarn",
    "dotnet",
    "go",
    "git",
    "docker",
    "podman",
    "kubectl",
    "helm",
    "terraform",
    "gradle",
    "gradlew",
    "mvn",
    "mvnw",
    "make",
    "mingw32-make",
    "nmake",
    "pip",
    "pip3",
    "uv",
    "poetry",
    "conda",
    "mamba",
    "rustup",
    "flutter",
    "dart",
    "zig",
    "swift",
    "bazel",
    "vite",
    "next",
    "nx",
    "turbo",
    "tauri",
];

/// Commands that only set the scene; a kind prefers any other command of the line.
const TRIVIAL: &[&str] =
    &["cd", "pushd", "popd", "export", "set", "source", ".", "echo", "true", "false", ":", "set-location", "sl"];

/// Not the work either, when written bare (`./test` is a program): tests (`[ -f x ]`, `[[ ]]`,
/// `test`, `read` in `while read`), the shell words that open a simple command once the line
/// is split (`for f in ...`, `case x in`, `done`, `fi`, `esac`), and the flow and setup of a
/// script (`|| exit 1`, `|| continue`, `sleep 1` in a wait loop, `local x`).
const SHELL_WORDS: &[&str] = &[
    "[", "[[", "]]", "test", "read", "for", "select", "case", "done", "fi", "esac", "exit", "return", "continue", "break",
    "shift", "wait", "trap", "sleep", "local", "declare", "typeset", "readonly", "unset",
];

/// `i+=2`, `n*=3`, `x-=1` (arithmetic in a `for ((...))` header).
fn compound_assignment(w: &str) -> bool {
    w.split_once('=').is_some_and(|(lhs, _)| {
        let name = lhs.trim_end_matches(['+', '-', '*', '/', '%']);
        name.len() + 1 == lhs.len()
            && name.chars().next().is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
            && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
    })
}

/// A piece of a line that is not a command: the rest of a `[[ a && b ]]` test after the split
/// (`-f b ]]`, `$x == b ]]`), or a part of a C-style `for ((i=0; i<3; i++))` header.
fn is_test_or_arithmetic_piece(w: &[String]) -> bool {
    let first = w[0].as_str();
    let step = first
        .strip_suffix("++")
        .or_else(|| first.strip_suffix("--"))
        .or_else(|| first.strip_prefix("++"))
        .or_else(|| first.strip_prefix("--"));
    first.starts_with('-')
        || first.contains(['<', '>'])
        || w.last().is_some_and(|l| l == "]]")
        || (w.len() == 1 && step.is_some_and(|v| !v.is_empty() && v.chars().all(|c| c.is_alphanumeric() || c == '_')))
        || (w.len() == 1 && compound_assignment(first))
}

/// Derive a stable kind from a command line, e.g.
/// `cargo build --release` -> "cargo:build", `python tools/gen_level.py --n 3` -> "python:gen_level.py",
/// `C:\x\ffmpeg.exe -i a.mp4 b.webm` -> "ffmpeg", `bash -c "npm run build && x"` -> "npm:run:build".
pub fn derive_kind(program: &str, args: &[String]) -> String {
    let words: Vec<String> = std::iter::once(program.to_string()).chain(args.iter().cloned()).collect();
    kind_of(&words, 0)
}

/// Same as `derive_kind` for a whole shell command string, with the default heavy patterns.
/// The hook uses `kind_from_shell_with` and the configured patterns.
#[allow(dead_code, reason = "public contract; the hook calls kind_from_shell_with")]
pub fn derive_kind_from_shell(command: &str) -> String {
    kind_from_shell_with(command, default_regexes())
}

/// `derive_kind_from_shell` with the configured heavy patterns (compiled by `anchored`).
pub fn kind_from_shell_with(command: &str, heavy: &[Regex]) -> String {
    kind_from_shell_at(command, heavy, 0)
}

/// Lower-case, whitespace replaced by `_`, at most 80 characters.
pub fn normalize_kind(raw: &str) -> String {
    let k: String = raw
        .trim()
        .chars()
        .map(|c| if c.is_whitespace() { '_' } else { c })
        .flat_map(char::to_lowercase)
        .take(MAX_KIND_CHARS)
        .collect();
    if k.is_empty() { "unknown".to_string() } else { k }
}

/// Compile hook patterns anchored at the start, case-insensitive. Invalid patterns are skipped
/// (`rigsem doctor` reports them).
pub fn anchored(patterns: &[String]) -> Vec<Regex> {
    patterns.iter().filter_map(|p| Regex::new(&format!("(?i)^(?:{p})")).ok()).collect()
}

fn default_regexes() -> &'static [Regex] {
    static RE: OnceLock<Vec<Regex>> = OnceLock::new();
    RE.get_or_init(|| anchored(&default_hook_patterns()))
}

/// The simple commands of a shell line as word lists: prefixes stripped, shell wrappers
/// (`bash -c`, `cmd /c`, `pwsh -Command`) replaced by the commands of their script.
pub fn simple_commands(command: &str) -> Vec<Vec<String>> {
    simple_commands_at(command, 0)
}

fn simple_commands_at(command: &str, depth: u8) -> Vec<Vec<String>> {
    let mut out = Vec::new();
    for seg in shell::split_commands(command) {
        push_simple(&mut out, &shell::words(&seg), depth);
    }
    out
}

/// Add one simple command. A shell wrapper adds the commands of its script instead; the
/// commands `find -exec` runs come before the `find` (they are the work, `find` only lists).
fn push_simple(out: &mut Vec<Vec<String>>, words: &[String], depth: u8) {
    let ws = shell::strip_prefixes(words);
    if ws.is_empty() {
        return;
    }
    if depth < MAX_DEPTH {
        if let Some(script) = shell::shell_script(ws) {
            out.extend(simple_commands_at(&script, depth + 1));
            return;
        }
        for exec in find_exec_commands(ws) {
            push_simple(out, exec, depth + 1);
        }
    }
    out.push(ws.to_vec());
}

/// The commands of `find ... -exec cmd {} ;` (also `-execdir`, `-ok`, `-okdir`; ended by `;`
/// or `+`, which reach here unquoted from `\;` and `';'`).
fn find_exec_commands(ws: &[String]) -> Vec<&[String]> {
    let mut out = Vec::new();
    if program_stem(&ws[0]) != "find" {
        return out;
    }
    let mut i = 1;
    while i < ws.len() {
        if matches!(ws[i].as_str(), "-exec" | "-execdir" | "-ok" | "-okdir") {
            let start = i + 1;
            let end = ws[start..].iter().position(|w| w == ";" || w == "+").map_or(ws.len(), |p| start + p);
            if end > start {
                out.push(&ws[start..end]);
            }
            i = end + 1;
        } else {
            i += 1;
        }
    }
    out
}

/// Does one simple command (as words) match a heavy pattern? The program is reduced to its
/// file stem first, so `C:\x\cargo.exe build` matches `cargo\s+build`. For tools whose
/// global options come before the subcommand, the line is also tried without them, so
/// `pnpm --filter web build` and `cargo +nightly -q test` match like `pnpm build` and
/// `cargo test`.
pub fn matches_heavy(words: &[String], heavy: &[Regex]) -> bool {
    let Some((first, rest)) = words.split_first() else { return false };
    let stem = program_stem(first);
    let text = std::iter::once(stem.clone()).chain(rest.iter().cloned()).collect::<Vec<_>>().join(" ");
    if heavy.iter().any(|r| r.is_match(&text)) {
        return true;
    }
    let Some(bare) = without_leading_options(&stem, rest) else { return false };
    let bare = std::iter::once(stem).chain(bare).collect::<Vec<_>>().join(" ");
    heavy.iter().any(|r| r.is_match(&bare))
}

/// Global options of these tools that take the next word as their value; written before the
/// subcommand they would hide it from a pattern such as `pnpm\s+build`.
const LEADING_VALUE_OPTIONS: &[(&str, &[&str])] = &[
    ("cargo", &["--manifest-path", "--config", "-Z", "--color", "-C", "--lockfile-path", "--target-dir"]),
    (
        "npm",
        &["--prefix", "-C", "-w", "--workspace", "--loglevel", "--cache", "--registry", "--userconfig", "--globalconfig"],
    ),
    ("pnpm", &["-C", "--dir", "-F", "--filter", "--loglevel", "--reporter", "--store-dir", "--registry", "--config"]),
    (
        "yarn",
        &[
            "--cwd",
            "--modules-folder",
            "--cache-folder",
            "--global-folder",
            "--link-folder",
            "--mutex",
            "--network-timeout",
            "--registry",
            "--use-yarnrc",
        ],
    ),
    ("bun", &["--cwd", "-F", "--filter", "--config", "-c"]),
    ("go", &["-C"]),
    (
        "docker",
        &["--context", "-c", "-H", "--host", "--config", "-l", "--log-level", "--tlscacert", "--tlscert", "--tlskey"],
    ),
    ("podman", &["--connection", "-c", "--url", "--root", "--runroot", "--log-level"]),
    // Not `-j`/`-l`: their value is optional (`make -j all`), and a bare count is no target anyway.
    ("make", &["-C", "--directory", "-f", "--file", "--makefile", "-I", "--include-dir", "-o", "--old-file", "-W"]),
    ("mingw32-make", &["-C", "--directory", "-f", "--file", "--makefile", "-I", "--include-dir", "-o", "--old-file", "-W"]),
    ("git", &["-C", "-c", "--git-dir", "--work-tree", "--namespace"]),
    (
        "gradle",
        &[
            "-p",
            "--project-dir",
            "-b",
            "--build-file",
            "-c",
            "--settings-file",
            "-g",
            "--gradle-user-home",
            "-I",
            "--init-script",
        ],
    ),
    (
        "gradlew",
        &[
            "-p",
            "--project-dir",
            "-b",
            "--build-file",
            "-c",
            "--settings-file",
            "-g",
            "--gradle-user-home",
            "-I",
            "--init-script",
        ],
    ),
];

/// Options of `docker compose` (before its subcommand) that take a value.
const COMPOSE_VALUE_OPTIONS: &[&str] =
    &["-f", "--file", "-p", "--project-name", "--project-directory", "--env-file", "--profile", "--ansi", "--progress"];

/// The arguments of one of the tools above without the options before its subcommand (and
/// before `docker compose`'s subcommand), a `+toolchain` of cargo, and yarn's `workspace <name>`.
/// None for other programs or when nothing was removed.
fn without_leading_options<'a>(prog: &str, args: &'a [String]) -> Option<impl Iterator<Item = String> + 'a> {
    let (_, values) = LEADING_VALUE_OPTIONS.iter().find(|(p, _)| *p == prog)?;
    let skip = |args: &[String], mut i: usize, values: &[&str]| {
        while let Some(a) = args.get(i) {
            if a == "--" || !a.starts_with(['-', '+']) {
                break;
            }
            i += if values.contains(&a.as_str()) { 2 } else { 1 };
        }
        i
    };
    let mut kept: Vec<usize> = Vec::new();
    let mut i = skip(args, 0, values);
    if prog == "yarn" && args.get(i).is_some_and(|a| a == "workspace") {
        i += 2;
    }
    if prog == "docker" && args.get(i).is_some_and(|a| a == "compose") {
        kept.push(i);
        i = skip(args, i + 1, COMPOSE_VALUE_OPTIONS);
    }
    kept.extend(i..args.len());
    (kept.len() < args.len()).then(|| kept.into_iter().map(move |k| args[k].clone()))
}

fn kind_from_shell_at(command: &str, heavy: &[Regex], depth: u8) -> String {
    let cmds = simple_commands_at(command, depth);
    let chosen = cmds
        .iter()
        .find(|w| matches_heavy(w, heavy))
        .or_else(|| {
            cmds.iter().find(|w| {
                !TRIVIAL.contains(&program_stem(&w[0]).as_str())
                    && !SHELL_WORDS.contains(&w[0].as_str())
                    && !is_test_or_arithmetic_piece(w)
            })
        })
        .or_else(|| cmds.first());
    match chosen {
        Some(words) => kind_of(words, MAX_DEPTH),
        None => "shell".to_string(),
    }
}

fn kind_of(words: &[String], depth: u8) -> String {
    let words = shell::strip_prefixes(words);
    if words.is_empty() {
        return "unknown".to_string();
    }
    if depth < MAX_DEPTH
        && let Some(script) = shell::shell_script(words)
    {
        return kind_from_shell_at(&script, default_regexes(), depth + 1);
    }
    // `rigsem run -- find . -exec ffmpeg ... ;` (no shell): the command `find` runs is the work,
    // the heavy-looking one when there are several, as in a shell line.
    let execs = if depth < MAX_DEPTH { find_exec_commands(words) } else { Vec::new() };
    if let Some(exec) = execs.iter().find(|e| matches_heavy(e, default_regexes())).or(execs.first()) {
        return kind_of(exec, depth + 1);
    }
    normalize_kind(&raw_kind(words, depth))
}

fn raw_kind(words: &[String], depth: u8) -> String {
    let prog = canonical_program(&words[0]);
    let args = &words[1..];
    if let Some(i) = runner_target(&prog, args) {
        let target = canonical_program(&args[i]);
        if depth < MAX_DEPTH && is_interpreter(&target) {
            return kind_of(&args[i..], depth + 1);
        }
        return format!("npx:{target}");
    }
    match prog.as_str() {
        p if is_interpreter(p) => interpreter_kind(p, args),
        "deno" | "bun" => match without_leading_options(&prog, args) {
            Some(bare) => deno_bun_kind(&prog, &bare.collect::<Vec<_>>()),
            None => deno_bun_kind(&prog, args),
        },
        "powershell" | "pwsh" => ps_file_kind(&prog, args),
        "cmake" => cmake_kind(args),
        "ollama" => ollama_kind(args),
        p if p.starts_with("llama-") || p.starts_with("whisper") => model_kind(p, args),
        p if SUBCOMMAND_TOOLS.contains(&p) => match without_leading_options(p, args) {
            Some(bare) => subcommand_kind(p, &bare.collect::<Vec<_>>()),
            None => subcommand_kind(p, args),
        },
        _ => prog,
    }
}

/// `python3`, `py`, `python3.12` all count as `python`.
fn canonical_program(word: &str) -> String {
    let stem = program_stem(word);
    let is_python = stem == "py"
        || stem == "pyw"
        || stem.strip_prefix("python").is_some_and(|v| v.chars().all(|c| c.is_ascii_digit() || c == '.' || c == 'w'));
    if is_python {
        "python".to_string()
    } else if stem == "nodejs" {
        "node".to_string()
    } else {
        stem
    }
}

fn is_interpreter(p: &str) -> bool {
    matches!(p, "python" | "node" | "ruby" | "perl" | "bash" | "sh" | "zsh")
}

/// For `npx X`, `bunx X`, `uvx X`, `uv run X`, `pnpm exec|dlx X`, `yarn dlx X`: index of X.
fn runner_target(prog: &str, args: &[String]) -> Option<usize> {
    const VALUE_FLAGS: &[&str] = &["-p", "--package", "--with", "--python", "--project", "--directory", "--from"];
    let start = match prog {
        "npx" | "bunx" | "uvx" => 0,
        "uv" | "pnpm" | "yarn" => {
            let i = first_positional(args, VALUE_FLAGS)?;
            let sub = args[i].as_str();
            let ok = matches!((prog, sub), ("uv", "run") | ("pnpm", "exec" | "dlx") | ("yarn", "dlx"));
            if !ok {
                return None;
            }
            i + 1
        }
        _ => return None,
    };
    first_positional(&args[start.min(args.len())..], VALUE_FLAGS).map(|i| i + start)
}

/// Index of the first argument that is not a flag (or a flag's value).
fn first_positional(args: &[String], value_flags: &[&str]) -> Option<usize> {
    let mut i = 0;
    while let Some(a) = args.get(i) {
        if a == "--" {
            return (i + 1 < args.len()).then_some(i + 1);
        }
        if !a.starts_with('-') {
            return Some(i);
        }
        i += if value_flags.contains(&a.as_str()) { 2 } else { 1 };
    }
    None
}

/// `python [flags] gen.py` -> `python:gen.py`; `python -m mod` -> `python:-m:mod`;
/// `python -c ...` -> `python:-c`.
fn interpreter_kind(prog: &str, args: &[String]) -> String {
    let (value_flags, code_flags): (&[&str], &[&str]) = match prog {
        "python" => (&["-X", "-W", "-Q"], &["-c"]),
        "node" => (
            &["-r", "--require", "--import", "--loader", "--experimental-loader", "-C", "--conditions"],
            &["-e", "--eval", "-p", "--print"],
        ),
        "ruby" => (&["-I", "-r"], &["-e"]),
        "perl" => (&["-I", "-M"], &["-e", "-E"]),
        _ => (&["-o", "-O"], &["-c"]),
    };
    let mut i = 0;
    while let Some(a) = args.get(i) {
        if prog == "python" && a.starts_with("-m") {
            let module = if a.len() > 2 { Some(&a[2..]) } else { args.get(i + 1).map(String::as_str) };
            return match module {
                Some(m) => format!("python:-m:{m}"),
                None => "python:-m".to_string(),
            };
        }
        if code_flags.contains(&a.as_str()) {
            return format!("{prog}:{a}");
        }
        if a == "--" {
            i += 1;
            break;
        }
        if !a.starts_with('-') {
            break;
        }
        i += if value_flags.contains(&a.as_str()) { 2 } else { 1 };
    }
    match args.get(i) {
        Some(script) => format!("{prog}:{}", file_name(script)),
        None => prog.to_string(),
    }
}

/// `deno run -A main.ts` / `bun x.ts` -> `deno:main.ts` / `bun:x.ts`; else like a subcommand tool.
fn deno_bun_kind(prog: &str, args: &[String]) -> String {
    let Some(i) = first_positional(args, &[]) else { return prog.to_string() };
    if looks_like_file(&args[i]) {
        return format!("{prog}:{}", file_name(&args[i]));
    }
    if args[i] == "run" {
        let rest = &args[i + 1..];
        if let Some(j) = first_positional(rest, &[]).filter(|&j| looks_like_file(&rest[j])) {
            return format!("{prog}:{}", file_name(&rest[j]));
        }
    }
    subcommand_kind(prog, args)
}

fn ps_file_kind(prog: &str, args: &[String]) -> String {
    match args.iter().position(|a| shell::is_ps_param(a, "file")).and_then(|i| args.get(i + 1)) {
        Some(f) => format!("{prog}:{}", file_name(f)),
        None => prog.to_string(),
    }
}

fn cmake_kind(args: &[String]) -> String {
    if args.iter().any(|a| a == "--build") {
        "cmake:build".to_string()
    } else if args.iter().any(|a| a == "--install") {
        "cmake:install".to_string()
    } else {
        "cmake".to_string()
    }
}

/// `ollama run llama3.2:8b "hi"` -> `ollama:run:llama3.2:8b` (the model name matters).
fn ollama_kind(args: &[String]) -> String {
    let Some(i) = first_positional(args, &[]) else { return "ollama".to_string() };
    let rest = &args[i + 1..];
    match first_positional(rest, &[]) {
        Some(j) => format!("ollama:{}:{}", args[i], rest[j]),
        None => format!("ollama:{}", args[i]),
    }
}

/// `llama-cli -m models/q4.gguf ...` -> `llama-cli:q4.gguf`.
fn model_kind(prog: &str, args: &[String]) -> String {
    let model =
        args.iter().position(|a| matches!(a.as_str(), "-m" | "--model" | "-hf" | "--hf-repo")).and_then(|i| args.get(i + 1));
    match model {
        Some(m) => format!("{prog}:{}", file_name(m)),
        None => prog.to_string(),
    }
}

/// Up to two subcommand words: leading flags are skipped, then collection stops at the first
/// word that is a flag, a path, a number, an assignment or a quoted phrase.
fn subcommand_kind(prog: &str, args: &[String]) -> String {
    let mut parts = vec![prog.to_string()];
    for a in args {
        if a == "--" {
            break;
        }
        let is_word = !a.starts_with(['-', '+'])
            && !a.contains(['/', '\\', '.', '='])
            && !a.contains(char::is_whitespace)
            && !a.chars().all(|c| c.is_ascii_digit());
        if is_word {
            parts.push(a.clone());
            if parts.len() == 3 {
                break;
            }
        } else if parts.len() > 1 {
            break;
        }
    }
    parts.join(":")
}

fn looks_like_file(a: &str) -> bool {
    a.contains(['/', '\\', '.'])
}

fn file_name(p: &str) -> String {
    p.rsplit(['/', '\\']).next().unwrap_or(p).to_lowercase()
}

/// A run of a minute or more that measured almost nothing: under 32 MiB of RAM, under 0.05
/// cores on average and no GPU use. Its work most likely ran outside the job (on Windows, a
/// program that left the job object), so the planner does not learn from it: a plan built from
/// it would reserve almost nothing for a job that may need gigabytes. A job that really is
/// that small for that long only loses its learned plan and keeps the declared or default one.
/// Checked on the stored fields, so runs recorded by older versions are covered too.
pub fn measured_almost_nothing(r: &RunRecord) -> bool {
    r.wall_ms >= UNMEASURED_MIN_WALL_MS
        && r.peak_ram_mb < UNMEASURED_MAX_RAM_MB
        && r.avg_cores < UNMEASURED_MAX_CORES
        && r.peak_vram_mb < ROUND_MB
        && !(r.gpu_measured && r.avg_gpu_util >= GPU_USE_PERCENT)
}

/// A run the planner does not learn from: one rigsem stopped at its maximum run time (it
/// shows how far a hung job got, not what the work needs), one rigsem stopped at a runaway
/// limit (`limit_hit`: its peaks end where the limit cut it off) or one that measured almost
/// nothing.
pub fn ignored_by_planner(r: &RunRecord) -> bool {
    r.timed_out || r.limit_hit.is_some() || measured_almost_nothing(r)
}

/// Build the plan from the declaration, the kind's recent runs (newest first) and the config.
/// Runs the planner ignores (`ignored_by_planner`: timed out, stopped at a runaway limit, or
/// measured almost nothing) are left out; when no other run is in the window, the plan comes
/// from the declaration or the defaults.
pub fn plan(kind: &str, declared: &Declared, history: &[RunRecord], cfg: &Config) -> Plan {
    let window = (cfg.history.window.max(1) as usize).min(history.len());
    let history: Vec<&RunRecord> = history[..window].iter().filter(|r| !ignored_by_planner(r)).collect();
    let measured = (!history.is_empty()).then(|| from_history(&history, cfg.history.headroom));
    let n = history.len() as u32;
    let anything_declared =
        declared.ram_mb.is_some() || declared.vram_mb.is_some() || declared.cpu_threads.is_some() || declared.gpu.is_some();

    let (resources, source, runs_used) = if declared.override_history {
        let (r, used) = overridden(declared, measured, cfg);
        (r, PlanSource::Override, if used { n } else { 0 })
    } else if let Some(m) = measured {
        (m, PlanSource::History, n)
    } else if anything_declared {
        (from_declared(declared, cfg), PlanSource::Declared, 0)
    } else {
        (from_declared(&Declared::default(), cfg), PlanSource::Default, 0)
    };
    Plan { kind: kind.to_string(), resources, source, runs_used }
}

/// Declared values over history over defaults. Returns whether history filled any field.
fn overridden(d: &Declared, m: Option<Resources>, cfg: &Config) -> (Resources, bool) {
    let base = from_declared(&Declared::default(), cfg);
    let fallback = m.unwrap_or(base);
    let vram_mb = d.vram_mb.unwrap_or(fallback.vram_mb);
    let r = Resources {
        ram_mb: d.ram_mb.unwrap_or(fallback.ram_mb),
        vram_mb,
        cpu_threads: d.cpu_threads.unwrap_or(fallback.cpu_threads).max(1),
        gpu: d.gpu.unwrap_or(match m {
            Some(m) => m.gpu,
            None => gpu_for_vram(vram_mb),
        }),
    };
    let filled = d.ram_mb.is_none() || d.vram_mb.is_none() || d.cpu_threads.is_none() || d.gpu.is_none();
    (r, m.is_some() && filled)
}

fn from_declared(d: &Declared, cfg: &Config) -> Resources {
    let vram_mb = d.vram_mb.unwrap_or(0);
    Resources {
        ram_mb: d.ram_mb.unwrap_or(cfg.defaults.ram_mb),
        vram_mb,
        cpu_threads: d.cpu_threads.unwrap_or(cfg.defaults.cpu_threads).max(1),
        gpu: d.gpu.unwrap_or(gpu_for_vram(vram_mb)),
    }
}

fn gpu_for_vram(vram_mb: u64) -> GpuClass {
    if vram_mb > 0 { GpuClass::Heavy } else { GpuClass::None }
}

fn from_history(h: &[&RunRecord], headroom: f64) -> Resources {
    let headroom = headroom.max(0.0);
    let ram_p90 = p90(h.iter().map(|r| r.peak_ram_mb).collect(), u64::cmp);
    // A run whose GPU memory could not be read counts with at least the VRAM it was planned with.
    let vram_p90 = p90(
        h.iter().map(|r| if r.vram_measured { r.peak_vram_mb } else { r.peak_vram_mb.max(r.planned.vram_mb) }).collect(),
        u64::cmp,
    );
    let cores_p90 = p90(h.iter().map(|r| r.avg_cores).collect(), f32::total_cmp);
    // A run whose GPU load was not measured votes with the class it was planned with.
    let heavy_runs =
        h.iter().filter(|r| if r.gpu_measured { r.gpu_heavy } else { r.planned.gpu == GpuClass::Heavy }).count();
    let gpu_used =
        h.iter().any(|r| if r.gpu_measured { r.avg_gpu_util >= GPU_USE_PERCENT } else { r.planned.gpu != GpuClass::None });
    let gpu = if heavy_runs * 2 > h.len() {
        GpuClass::Heavy
    } else if vram_p90 > 0 || gpu_used {
        GpuClass::Light
    } else {
        GpuClass::None
    };
    let cpu = (f64::from(cores_p90) * headroom).ceil();
    Resources {
        ram_mb: round_up(scale(ram_p90, headroom)).max(ROUND_MB),
        vram_mb: if vram_p90 < ROUND_MB { 0 } else { round_up(scale(vram_p90, headroom)) },
        cpu_threads: if cpu.is_finite() { (cpu as u32).clamp(1, MAX_CPU) } else { 1 },
        gpu,
    }
}

/// 90th percentile: sorted ascending, index `ceil(0.9 n) - 1`. Empty input gives the default.
fn p90<T: Copy + Default>(mut v: Vec<T>, cmp: impl FnMut(&T, &T) -> std::cmp::Ordering) -> T {
    v.sort_by(cmp);
    let idx = (v.len() * 9).div_ceil(10).saturating_sub(1);
    v.get(idx).copied().unwrap_or_default()
}

fn scale(mb: u64, factor: f64) -> u64 {
    (mb as f64 * factor).ceil() as u64
}

/// The largest plan in MiB (1 EiB): far above any machine, and small enough that sums of a few
/// reservations cannot overflow.
const MAX_PLAN_MB: u64 = 1 << 40;

/// Up to a multiple of `ROUND_MB`, at most `MAX_PLAN_MB`. A huge value (from a huge
/// `history.headroom`) stays huge instead of wrapping to 0 and becoming 64 MiB.
fn round_up(mb: u64) -> u64 {
    mb.div_ceil(ROUND_MB).saturating_mul(ROUND_MB).min(MAX_PLAN_MB)
}

/// Parse sizes like "4G", "4GB", "512M", "1.5g", "800mb"; a bare number means GiB.
pub fn parse_size_mb(s: &str) -> Result<u64, String> {
    let err = || format!("invalid size '{s}' (use e.g. 4G, 1.5G or 512M)");
    let t = s.trim().to_ascii_lowercase();
    let split = t.find(|c: char| !(c.is_ascii_digit() || c == '.')).unwrap_or(t.len());
    let (num, unit) = t.split_at(split);
    let value: f64 = num.parse().map_err(|_| err())?;
    let factor = match unit.trim() {
        "" | "g" | "gb" | "gib" => 1024.0,
        "m" | "mb" | "mib" => 1.0,
        "t" | "tb" | "tib" => 1024.0 * 1024.0,
        "k" | "kb" | "kib" => 1.0 / 1024.0,
        _ => return Err(err()),
    };
    let mb = (value * factor).ceil();
    if !mb.is_finite() || mb < 0.0 || mb > u64::MAX as f64 {
        return Err(err());
    }
    Ok(mb as u64)
}

/// Parse a duration in seconds: "90", "45s", "30m", "2h", "1d", "1.5h" or a mix such as
/// "1h30m". A bare number means seconds (like `timeout`). `0` is allowed and means no limit.
pub fn parse_duration_s(s: &str) -> Result<u64, String> {
    let err = || format!("invalid duration '{s}' (use e.g. 90s, 30m, 2h or 1h30m; 0 means no limit)");
    let t = s.trim().to_ascii_lowercase();
    if t.is_empty() {
        return Err(err());
    }
    let mut total = 0.0_f64;
    let mut parts = 0;
    let mut rest = t.as_str();
    while !rest.is_empty() {
        let split = rest.find(|c: char| !(c.is_ascii_digit() || c == '.')).unwrap_or(rest.len());
        let (num, tail) = rest.split_at(split);
        let value: f64 = num.parse().map_err(|_| err())?;
        let unit_end = tail.find(|c: char| c.is_ascii_digit() || c == '.').unwrap_or(tail.len());
        let (unit, next) = tail.split_at(unit_end);
        let factor = match unit.trim() {
            "" | "s" | "sec" | "secs" => 1.0,
            "m" | "min" | "mins" => 60.0,
            "h" | "hr" | "hrs" => 3600.0,
            "d" | "day" | "days" => 86_400.0,
            _ => return Err(err()),
        };
        // A bare number is only valid on its own: "1h30" (or "0h30") is a typo.
        if unit.is_empty() && parts > 0 {
            return Err(err());
        }
        parts += 1;
        total += value * factor;
        rest = next;
    }
    let secs = total.ceil();
    if !secs.is_finite() || secs < 0.0 || secs > 3.0e9 {
        return Err(err());
    }
    Ok(secs as u64)
}

pub fn parse_gpu_class(s: &str) -> Result<GpuClass, String> {
    match s.trim().to_ascii_lowercase().as_str() {
        "none" => Ok(GpuClass::None),
        "light" => Ok(GpuClass::Light),
        "heavy" => Ok(GpuClass::Heavy),
        _ => Err(format!("invalid GPU class '{s}' (use none, light or heavy)")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn k(cmd: &[&str]) -> String {
        let args: Vec<String> = cmd[1..].iter().map(|s| s.to_string()).collect();
        derive_kind(cmd[0], &args)
    }

    #[test]
    fn huge_headroom_saturates_instead_of_wrapping() {
        assert_eq!(round_up(1), ROUND_MB);
        assert_eq!(round_up(u64::MAX), MAX_PLAN_MB);
        assert_eq!(round_up(scale(200, 1e30)), MAX_PLAN_MB);
    }

    #[test]
    fn durations_parse() {
        let ok = |s: &str| parse_duration_s(s).unwrap();
        assert_eq!(ok("90"), 90);
        assert_eq!(ok("45s"), 45);
        assert_eq!(ok("30m"), 1800);
        assert_eq!(ok("2h"), 7200);
        assert_eq!(ok("1d"), 86_400);
        assert_eq!(ok("1.5h"), 5400);
        assert_eq!(ok("1h30m"), 5400);
        assert_eq!(ok(" 30M "), 1800);
        assert_eq!(ok("0"), 0);
        assert_eq!(ok("0.2s"), 1);
        for bad in ["", "m", "soon", "-5m", "5x", "1h30", "0h30", "1..5h", "99999999999999d"] {
            assert!(parse_duration_s(bad).is_err(), "{bad} should be rejected");
        }
    }

    #[test]
    fn timed_out_runs_are_not_learned() {
        let real = run(800, 0, 1.0, 0.0, false);
        let stuck = RunRecord { timed_out: true, wall_ms: 1_800_000, ..run(9000, 0, 6.0, 0.0, false) };
        assert!(ignored_by_planner(&stuck));
        assert!(!ignored_by_planner(&real));
        let d = Declared { ram_mb: Some(2048), ..Default::default() };
        // Only timed-out runs: the declaration, never the hung job's numbers.
        let p = plan("k", &d, &[stuck.clone(), stuck.clone()], &cfg());
        assert_eq!((p.source, p.runs_used), (PlanSource::Declared, 0));
        assert_eq!(p.resources.ram_mb, 2048);
        // Mixed: only the real run counts.
        let p = plan("k", &Declared::default(), &[stuck.clone(), real, stuck], &cfg());
        assert_eq!((p.source, p.runs_used), (PlanSource::History, 1));
        assert!(p.resources.ram_mb < 2000, "{:?}", p.resources);
    }

    #[test]
    fn kinds_of_build_tools() {
        assert_eq!(k(&["cargo", "build", "--release"]), "cargo:build");
        assert_eq!(k(&["cargo", "+nightly", "test", "-p", "foo"]), "cargo:test");
        assert_eq!(k(&["npm", "run", "build"]), "npm:run:build");
        assert_eq!(k(&["npm.cmd", "run", "build:prod", "--", "--watch"]), "npm:run:build:prod");
        assert_eq!(k(&["C:\\Program Files\\nodejs\\npm.CMD", "test"]), "npm:test");
        assert_eq!(k(&["dotnet", "test", "x.sln"]), "dotnet:test");
        assert_eq!(k(&["go", "test", "./..."]), "go:test");
        assert_eq!(k(&["make", "-j", "8", "all"]), "make:all");
        assert_eq!(k(&["docker", "compose", "build", "web"]), "docker:compose:build");
        assert_eq!(k(&["./gradlew", "assembleDebug"]), "gradlew:assembledebug");
        assert_eq!(k(&["git", "commit", "-m", "a message"]), "git:commit");
        assert_eq!(k(&["cmake", "--build", "build", "--config", "Release"]), "cmake:build");
        assert_eq!(k(&["cmake", "-S", ".", "-B", "build"]), "cmake");
    }

    #[test]
    fn kinds_of_plain_programs() {
        assert_eq!(k(&["C:\\x\\ffmpeg.exe", "-i", "a.mp4", "b.webm"]), "ffmpeg");
        assert_eq!(k(&["/usr/bin/ffmpeg", "-i", "a.mp4"]), "ffmpeg");
        assert_eq!(k(&["MSBuild.exe", "x.sln", "/t:Build"]), "msbuild");
        assert_eq!(k(&["build.bat"]), "build");
        assert_eq!(k(&["pytest", "tests/"]), "pytest");
        assert_eq!(k(&[""]), "unknown");
    }

    #[test]
    fn kinds_of_interpreters() {
        assert_eq!(k(&["python", "tools/gen_level.py", "--n", "3"]), "python:gen_level.py");
        assert_eq!(k(&["python3", "-u", "Train.py"]), "python:train.py");
        assert_eq!(k(&["C:\\Python312\\python.exe", "-X", "utf8", "C:\\work\\gen.py"]), "python:gen.py");
        assert_eq!(k(&["py", "-3.12", "x.py"]), "python:x.py");
        assert_eq!(k(&["python", "-m", "pytest", "-x"]), "python:-m:pytest");
        assert_eq!(k(&["python", "-mpip", "install", "x"]), "python:-m:pip");
        assert_eq!(k(&["python", "-c", "print(1)"]), "python:-c");
        assert_eq!(k(&["python"]), "python");
        assert_eq!(k(&["node", "--max-old-space-size=4096", "node_modules/.bin/vite", "build"]), "node:vite");
        assert_eq!(k(&["node", "-r", "ts-node/register", "src/x.ts"]), "node:x.ts");
        assert_eq!(k(&["node", "-e", "1"]), "node:-e");
        assert_eq!(k(&["ruby", "x.rb"]), "ruby:x.rb");
        assert_eq!(k(&["perl", "-e", "print"]), "perl:-e");
        assert_eq!(k(&["bash", "build.sh"]), "bash:build.sh");
        assert_eq!(k(&["deno", "run", "-A", "main.ts"]), "deno:main.ts");
        assert_eq!(k(&["bun", "run", "build"]), "bun:run:build");
        assert_eq!(k(&["bun", "scripts/x.ts"]), "bun:x.ts");
        assert_eq!(k(&["pwsh", "-NoProfile", "-File", "C:\\s\\Build.ps1"]), "pwsh:build.ps1");
    }

    #[test]
    fn kinds_of_runners() {
        assert_eq!(k(&["npx", "tsc", "-p", "."]), "npx:tsc");
        assert_eq!(k(&["npx", "--yes", "vite", "build"]), "npx:vite");
        assert_eq!(k(&["pnpm", "exec", "jest"]), "npx:jest");
        assert_eq!(k(&["pnpm", "dlx", "create-vite"]), "npx:create-vite");
        assert_eq!(k(&["uv", "run", "train.py"]), "npx:train.py");
        assert_eq!(k(&["uv", "run", "--with", "torch", "python", "train.py"]), "python:train.py");
        assert_eq!(k(&["uv", "sync"]), "uv:sync");
        assert_eq!(k(&["pnpm", "build"]), "pnpm:build");
    }

    #[test]
    fn kinds_of_model_tools() {
        assert_eq!(k(&["ollama", "run", "llama3:8b", "hello there"]), "ollama:run:llama3:8b");
        assert_eq!(k(&["ollama.exe", "pull", "Qwen2.5:7B"]), "ollama:pull:qwen2.5:7b");
        assert_eq!(k(&["ollama", "serve"]), "ollama:serve");
        assert_eq!(k(&["llama-cli", "-m", "models\\Q4.gguf", "-p", "hi"]), "llama-cli:q4.gguf");
        assert_eq!(k(&["whisper-cli.exe", "-m", "ggml-large.bin", "a.wav"]), "whisper-cli:ggml-large.bin");
        assert_eq!(k(&["llama-server"]), "llama-server");
    }

    #[test]
    fn kinds_unwrap_shells() {
        assert_eq!(k(&["bash", "-c", "npm run build && x"]), "npm:run:build");
        assert_eq!(k(&["C:\\Program Files\\Git\\bin\\bash.exe", "-lc", "cd app && cargo build"]), "cargo:build");
        assert_eq!(k(&["cmd", "/c", "msbuild", "x.sln"]), "msbuild");
        assert_eq!(k(&["pwsh", "-NoProfile", "-Command", "dotnet build; echo ok"]), "dotnet:build");
        let enc = shell::encode_ps("cd x; ffmpeg -i a b");
        assert_eq!(k(&["powershell.exe", "-NoProfile", "-NonInteractive", "-EncodedCommand", &enc]), "ffmpeg");
        assert_eq!(k(&["bash", "-c", "bash -c 'sh -c \"go build\"'"]), "go:build");
        assert_eq!(k(&["env", "RUST_LOG=1", "cargo", "check"]), "cargo:check");
        assert_eq!(k(&["sudo", "-E", "docker", "build", "."]), "docker:build");
    }

    #[test]
    fn kinds_from_shell_lines() {
        let s = derive_kind_from_shell;
        assert_eq!(s("cargo build --release 2>&1 | tail -20"), "cargo:build");
        assert_eq!(s("cd C:/work/game && RUST_LOG=info cargo test -q"), "cargo:test");
        assert_eq!(s("git status && npm run build"), "npm:run:build");
        assert_eq!(s("cd x && ./run.sh"), "run.sh");
        assert_eq!(s("ls -la"), "ls");
        assert_eq!(s("cd x"), "cd");
        assert_eq!(s(""), "shell");
        assert_eq!(s("python 'my tools/Gen Level.py' --n 3"), "python:gen_level.py");
        assert_eq!(s("echo 'cargo build' && ls"), "ls");
        assert_eq!(s("for f in *.mp4; do ffmpeg -i \"$f\" \"out/$f\"; done"), "ffmpeg");
        assert_eq!(s("& 'C:\\Program Files\\dotnet\\dotnet.exe' build x.sln"), "dotnet:build");
        assert_eq!(s("if cargo test; then echo ok; fi"), "cargo:test");
        assert_eq!(s("bash -c \"cd x && make -j8\""), "make");
    }

    #[test]
    fn find_exec_runs_are_seen() {
        let s = derive_kind_from_shell;
        assert_eq!(s("find . -name '*.mp4' -exec ffmpeg -i {} {}.webm \\;"), "ffmpeg");
        assert_eq!(s("find src -name '*.png' -execdir magick {} {}.webp ';'"), "magick");
        assert_eq!(s("find . -name '*.blend' -exec blender -b {} -a +"), "blender");
        assert_eq!(s("find . -type f -exec sh -c 'cd \"$(dirname \"$1\")\" && make' _ {} \\;"), "make");
        assert_eq!(s("find . -name '*.o' -delete"), "find");
        assert_eq!(s("find . -exec"), "find");
        let re = anchored(&default_hook_patterns());
        let heavy = |c: &str| simple_commands(c).iter().any(|w| matches_heavy(w, &re));
        assert!(heavy("find . -name '*.mp4' -exec ffmpeg -i {} {}.webm \\;"));
        assert!(heavy("find . -name Cargo.toml -execdir cargo build \\; -print"));
        assert!(!heavy("find . -name '*.mp4' -exec ls -l {} +"));
        // Without a shell (`rigsem run -- find ...`) too.
        assert_eq!(k(&["find", ".", "-name", "*.mp4", "-exec", "ffmpeg", "-i", "{}", "{}.webm", ";"]), "ffmpeg");
        assert_eq!(k(&["find", ".", "-name", "*.o", "-delete"]), "find");
        let two = ["find", ".", "-exec", "echo", "{}", ";", "-exec", "ffmpeg", "-i", "{}", "{}.webm", ";"];
        assert_eq!(k(&two), "ffmpeg");
        assert_eq!(s("find . -exec echo {} \\; -exec ffmpeg -i {} {}.webm \\;"), "ffmpeg");
        // Windows find.exe searches text; it has no -exec.
        assert_eq!(s("find \"error\" log.txt"), "find");
    }

    #[test]
    fn kinds_skip_tests_and_shell_control_words() {
        let s = derive_kind_from_shell;
        assert_eq!(s("if [ -d out ]; then ./render.sh; fi"), "render.sh");
        assert_eq!(s("[ -f scene.blend ] && ./bake.sh"), "bake.sh");
        assert_eq!(s("[[ -n $X ]] && ./gen.sh"), "gen.sh");
        assert_eq!(s("test -d out && ./gen.sh"), "gen.sh");
        assert_eq!(s("for f in *.png; do magick \"$f\" \"$f.webp\"; done"), "magick");
        assert_eq!(s("while read -r f; do magick \"$f\" x.webp; done < list.txt"), "magick");
        assert_eq!(s("case $1 in build) ./b.sh;; esac"), "b.sh");
        assert_eq!(k(&["sh", "-c", "if [ -d out ]; then ./render.sh; fi"]), "render.sh");
        // With nothing else on the line the first command still names it.
        assert_eq!(s("[ -f x ]"), "[");
        assert_eq!(s("for i in 1 2; do echo $i; done"), "for");
        // A program that is only named like one still counts.
        assert_eq!(s("cd build && ./test --all"), "test");
        // `[[ ]]` with `&&`/`||` inside, guards, wait loops and C-style for headers.
        assert_eq!(s("[[ -f a && -f b ]] && ./gen.sh"), "gen.sh");
        assert_eq!(s("[[ $x == a || $x == b ]] && ./gen.sh"), "gen.sh");
        assert_eq!(s("if [[ -n $A && -n $B ]]; then ./gen.sh; fi"), "gen.sh");
        assert_eq!(s("[ -f out/a ] || exit 1; ./gen.sh"), "gen.sh");
        assert_eq!(s("for f in a b; do test -f $f || continue; ./gen.sh $f; done"), "gen.sh");
        assert_eq!(s("while [ -f lock ]; do sleep 1; done; ./gen.sh"), "gen.sh");
        assert_eq!(s("for ((i=0;i<3;i++)); do ./r.sh $i; done"), "r.sh");
        assert_eq!(s("for ((i=0;i<n;i+=2)); do ./r.sh $i; done"), "r.sh");
        // Real programs with such characters still count.
        assert_eq!(s("g++ -O2 x.cpp"), "g++");
        assert_eq!(s("cd x && g++ main.cpp"), "g++");
    }

    #[test]
    fn kinds_are_normalized() {
        assert_eq!(normalize_kind("  My Kind\tX "), "my_kind_x");
        assert_eq!(normalize_kind(&"a".repeat(200)).chars().count(), 80);
        assert_eq!(normalize_kind(""), "unknown");
        assert_eq!(k(&["ollama", "run", &"M".repeat(100)]).len(), 80);
    }

    #[test]
    fn heavy_matching_skips_options_before_the_subcommand() {
        let re = anchored(&default_hook_patterns());
        let heavy = |s: &str| matches_heavy(&shell::words(s), &re);
        for c in [
            "pnpm --filter web build",
            "pnpm -C web build",
            "pnpm --filter=web -r test",
            "npm --prefix web run build",
            "npm -w web test",
            "yarn --cwd web build",
            "yarn workspace web build",
            "bun --cwd web run build",
            "cargo +nightly build",
            "cargo -q test",
            "cargo --manifest-path a/Cargo.toml test --release",
            "cargo +nightly -Z build-std build",
            "go -C svc build ./...",
            "docker --context remote build .",
            "docker compose -f dev.yml build web",
            "docker compose --project-directory x -p demo build",
        ] {
            assert!(heavy(c), "{c}");
        }
        for c in [
            "npm --prefix build install",
            "pnpm -C test install",
            "cargo --version",
            "cargo +nightly fmt",
            "yarn workspace build add react",
            "docker compose -f build.yml up",
            "docker --context build ps",
            "go -C test vet",
            "git -C build status",
            "npm -C build install",
            "npm --cache test ci",
            "yarn --modules-folder build install",
            "docker --tlscacert build ps",
        ] {
            assert!(!heavy(c), "{c}");
        }
        // The kind leaves them out as well, like `cd web && pnpm build` does.
        assert_eq!(derive_kind_from_shell("pnpm --filter web build"), "pnpm:build");
        assert_eq!(derive_kind_from_shell("npm --prefix web run build"), "npm:run:build");
        assert_eq!(derive_kind_from_shell("yarn workspace web build"), "yarn:build");
        assert_eq!(derive_kind_from_shell("docker compose -f dev.yml build web"), "docker:compose:build");
        assert_eq!(derive_kind_from_shell("git pull && go -C svc build ./..."), "go:build");
        assert_eq!(derive_kind_from_shell("make -C build"), "make");
        assert_eq!(derive_kind_from_shell("make -C sub -j 8 all"), "make:all");
        assert_eq!(derive_kind_from_shell("make -j all"), "make:all");
        assert_eq!(derive_kind_from_shell("git -C repo status"), "git:status");
        assert_eq!(derive_kind_from_shell("./gradlew -p app assembleDebug"), "gradlew:assembledebug");
        assert_eq!(derive_kind_from_shell("podman --connection x build ."), "podman:build");
        assert_eq!(derive_kind_from_shell("bun --cwd web run build"), "bun:run:build");
        assert_eq!(derive_kind_from_shell("bun --filter web build"), "bun:build");
        assert_eq!(derive_kind_from_shell("bun --cwd web scripts/gen.ts"), "bun:gen.ts");
        assert!(without_leading_options("cargo", &shell::words("build --release")).is_none());
        assert!(without_leading_options("ffmpeg", &shell::words("-i a b")).is_none());
    }

    #[test]
    fn heavy_matching_uses_program_stem() {
        let re = anchored(&default_hook_patterns());
        let w = |s: &str| shell::words(s);
        assert!(matches_heavy(&w(r"C:\Users\x\.cargo\bin\cargo.exe build"), &re));
        assert!(matches_heavy(&w("/c/tools/ffmpeg -i a b"), &re));
        assert!(!matches_heavy(&w("echo cargo build"), &re));
        assert!(!matches_heavy(&[], &re));
    }

    fn run(ram: u64, vram: u64, cores: f32, util: f32, heavy: bool) -> RunRecord {
        RunRecord {
            kind: "k".into(),
            finished_at_ms: 0,
            wall_ms: 1000,
            waited_ms: 0,
            exit_code: Some(0),
            planned: Resources::default(),
            plan_source: PlanSource::Default,
            peak_ram_mb: ram,
            peak_commit_mb: ram,
            avg_cores: cores,
            peak_cores: cores,
            peak_vram_mb: vram,
            peak_vram_shared_mb: 0,
            avg_gpu_util: util,
            gpu_heavy: heavy,
            gpu_measured: true,
            vram_measured: true,
            overuse: false,
            limit_hit: None,
            timed_out: false,
        }
    }

    fn cfg() -> Config {
        Config::default()
    }

    #[test]
    fn p90_index() {
        assert_eq!(p90(vec![5u64], u64::cmp), 5);
        assert_eq!(p90((1..=10u64).collect(), u64::cmp), 9);
        assert_eq!(p90(vec![3u64, 1, 2, 5, 4], u64::cmp), 5);
        assert_eq!(p90((1..=20u64).rev().collect(), u64::cmp), 18);
        assert_eq!(p90(vec![2.0f32, 0.5, 1.0], f32::total_cmp), 2.0);
        assert_eq!(p90(Vec::<u64>::new(), u64::cmp), 0);
    }

    #[test]
    fn plan_from_defaults() {
        let p = plan("k", &Declared::default(), &[], &cfg());
        assert_eq!(p.source, PlanSource::Default);
        assert_eq!(p.resources, Resources { ram_mb: 1024, vram_mb: 0, cpu_threads: 1, gpu: GpuClass::None });
        assert_eq!(p.runs_used, 0);
        assert_eq!(p.kind, "k");
    }

    #[test]
    fn plan_from_declared() {
        let d = Declared { vram_mb: Some(6144), ..Default::default() };
        let p = plan("k", &d, &[], &cfg());
        assert_eq!(p.source, PlanSource::Declared);
        assert_eq!(p.resources, Resources { ram_mb: 1024, vram_mb: 6144, cpu_threads: 1, gpu: GpuClass::Heavy });
        let d = Declared { ram_mb: Some(4000), cpu_threads: Some(8), gpu: Some(GpuClass::Light), ..Default::default() };
        let p = plan("k", &d, &[], &cfg());
        assert_eq!(p.resources, Resources { ram_mb: 4000, vram_mb: 0, cpu_threads: 8, gpu: GpuClass::Light });
    }

    #[test]
    fn plan_from_history_beats_declared() {
        let h: Vec<RunRecord> = (1..=10).map(|i| run(i * 100, 0, i as f32 / 2.0, 0.0, false)).collect();
        let d = Declared { ram_mb: Some(99_999), cpu_threads: Some(64), ..Default::default() };
        let p = plan("k", &d, &h, &cfg());
        assert_eq!(p.source, PlanSource::History);
        assert_eq!(p.runs_used, 10);
        // p90 = 900 MiB * 1.2 = 1080 -> 1088; cores p90 = 4.5 * 1.2 = 5.4 -> 6.
        assert_eq!(p.resources, Resources { ram_mb: 1088, vram_mb: 0, cpu_threads: 6, gpu: GpuClass::None });
    }

    #[test]
    fn plan_history_window_and_gpu() {
        let mut h = vec![run(1000, 4000, 1.0, 80.0, true); 3];
        h.extend(vec![run(50_000, 0, 30.0, 0.0, false); 20]);
        let mut c = cfg();
        c.history.window = 3;
        let p = plan("k", &Declared::default(), &h, &c);
        assert_eq!(p.runs_used, 3);
        // 4000 * 1.2 = 4800 -> 4800 (multiple of 64).
        assert_eq!(p.resources, Resources { ram_mb: 1216, vram_mb: 4800, cpu_threads: 2, gpu: GpuClass::Heavy });

        let h = vec![run(100, 30, 0.01, 0.0, false), run(100, 0, 0.0, 0.0, true)];
        let p = plan("k", &Declared::default(), &h, &cfg());
        // Tiny VRAM: 0 reserved but Light; one heavy run of two is not "most".
        assert_eq!(p.resources, Resources { ram_mb: 128, vram_mb: 0, cpu_threads: 1, gpu: GpuClass::Light });

        let h = vec![run(0, 0, 0.0, 6.0, false)];
        let p = plan("k", &Declared::default(), &h, &cfg());
        assert_eq!(p.resources, Resources { ram_mb: 64, vram_mb: 0, cpu_threads: 1, gpu: GpuClass::Light });
    }

    /// A run without a GPU measurement (macOS without GPU clients, or too short for one sample)
    /// votes with the class it was planned with, not with its zero GPU numbers.
    #[test]
    fn unmeasured_runs_keep_their_planned_gpu_class() {
        let unmeasured = |planned: GpuClass| RunRecord {
            planned: Resources { gpu: planned, ..Resources::default() },
            gpu_measured: false,
            ..run(100, 0, 1.0, 0.0, false)
        };
        let class = |h: &[RunRecord]| plan("k", &Declared::default(), h, &cfg()).resources.gpu;
        assert_eq!(class(&[unmeasured(GpuClass::Heavy), unmeasured(GpuClass::Heavy)]), GpuClass::Heavy);
        assert_eq!(class(&[unmeasured(GpuClass::Light)]), GpuClass::Light);
        assert_eq!(class(&[unmeasured(GpuClass::None)]), GpuClass::None);
        // Mixed with measured runs: two heavy votes of three is most.
        let h = [unmeasured(GpuClass::Heavy), run(100, 0, 1.0, 90.0, true), run(100, 0, 1.0, 0.0, false)];
        assert_eq!(class(&h), GpuClass::Heavy);
        // One heavy vote of three is not most, but the planned class still counts as GPU use.
        let h = [unmeasured(GpuClass::Heavy), run(100, 0, 1.0, 0.0, false), run(100, 0, 1.0, 0.0, false)];
        assert_eq!(class(&h), GpuClass::Light);
        // A measured run that says "heavy" wins over the planned None of an unmeasured one.
        let h = [unmeasured(GpuClass::None), run(100, 0, 1.0, 90.0, true), run(100, 0, 1.0, 95.0, true)];
        assert_eq!(class(&h), GpuClass::Heavy);
        // The same numbers measured as 0 % teach None, as before.
        let measured_zero = RunRecord { gpu_measured: true, ..unmeasured(GpuClass::Heavy) };
        assert_eq!(class(&[measured_zero]), GpuClass::None);
    }

    /// A run whose GPU memory could not be read (NVML without process lists) teaches at least the
    /// VRAM it was planned with, never 0 from the unread value.
    #[test]
    fn unmeasured_vram_keeps_the_planned_vram() {
        let planned = Resources { vram_mb: 2048, gpu: GpuClass::Heavy, ..Resources::default() };
        let unread = |peak| RunRecord { planned, vram_measured: false, ..run(100, peak, 1.0, 90.0, true) };
        let vram = |h: &[RunRecord]| plan("k", &Declared::default(), h, &cfg()).resources.vram_mb;
        assert_eq!(vram(&[unread(0)]), vram(&[run(100, 2048, 1.0, 90.0, true)]));
        // What it did read still counts when it is more.
        assert_eq!(vram(&[unread(4096)]), vram(&[run(100, 4096, 1.0, 90.0, true)]));
        // Measured 0 still teaches 0.
        assert_eq!(vram(&[RunRecord { vram_measured: true, ..unread(0) }]), 0);
    }

    /// A run rigsem stopped at a runaway limit ends where the limit cut it off; its peak is no plan.
    #[test]
    fn runs_stopped_at_a_limit_are_not_learned() {
        let stopped = RunRecord { limit_hit: Some(crate::types::LimitKind::Memory), ..run(500, 0, 2.0, 0.0, false) };
        let fine = run(3000, 0, 2.0, 0.0, false);
        let c = Config { history: crate::config::HistoryConfig { headroom: 1.0, ..cfg().history }, ..cfg() };
        let ram = |h: &[RunRecord]| plan("k", &Declared::default(), h, &c).resources.ram_mb;
        assert!((3000..3100).contains(&ram(&[stopped.clone(), fine.clone()])));
        // Only stopped runs: the plan falls back to the defaults.
        let p = plan("k", &Declared::default(), &[stopped], &c);
        assert_eq!(p.source, PlanSource::Default);
        assert_eq!(p.resources.ram_mb, c.defaults.ram_mb);
    }

    /// What rigsem 0.3.0 recorded for `"$BASH" -c "pnpm exec ... > log 2>&1"` on Windows: only the
    /// idle root bash was measured.
    fn empty(wall_ms: u64) -> RunRecord {
        RunRecord { wall_ms, peak_commit_mb: 11, ..run(10, 0, 0.0001, 0.0, false) }
    }

    #[test]
    fn long_runs_that_measured_almost_nothing_are_not_learned() {
        assert!(measured_almost_nothing(&empty(60_000)));
        assert!(measured_almost_nothing(&empty(473_000)));
        // Short runs are learned as they are: a quick tool really is that small.
        assert!(!measured_almost_nothing(&empty(59_999)));
        let wall = |r: RunRecord| RunRecord { wall_ms: 120_000, ..r };
        assert!(measured_almost_nothing(&wall(run(31, 0, 0.049, 4.9, false))));
        // Any real use keeps the run: RAM, CPU, VRAM or a measured GPU load.
        assert!(!measured_almost_nothing(&wall(run(32, 0, 0.0, 0.0, false))));
        assert!(!measured_almost_nothing(&wall(run(10, 0, 0.05, 0.0, false))));
        assert!(!measured_almost_nothing(&wall(run(10, 64, 0.0, 0.0, false))));
        assert!(!measured_almost_nothing(&wall(run(10, 0, 0.0, 5.0, false))));
        // An unmeasured GPU load is no evidence of use.
        assert!(measured_almost_nothing(&RunRecord { gpu_measured: false, ..wall(run(10, 0, 0.0, 50.0, true)) }));

        // Only such runs in the window: the declaration or the defaults, never a zero plan.
        let h = vec![empty(473_000); 5];
        let p = plan("k", &Declared::default(), &h, &cfg());
        assert_eq!((p.source, p.runs_used), (PlanSource::Default, 0));
        assert_eq!(p.resources, Resources { ram_mb: 1024, vram_mb: 0, cpu_threads: 1, gpu: GpuClass::None });
        let d = Declared { ram_mb: Some(6144), cpu_threads: Some(4), gpu: Some(GpuClass::Light), ..Default::default() };
        let p = plan("k", &d, &h, &cfg());
        assert_eq!((p.source, p.runs_used), (PlanSource::Declared, 0));
        assert_eq!(p.resources, Resources { ram_mb: 6144, vram_mb: 0, cpu_threads: 4, gpu: GpuClass::Light });
        let o = Declared { ram_mb: Some(2048), override_history: true, ..Default::default() };
        let p = plan("k", &o, &h, &cfg());
        assert_eq!((p.source, p.runs_used), (PlanSource::Override, 0));
        assert_eq!(p.resources, Resources { ram_mb: 2048, vram_mb: 0, cpu_threads: 1, gpu: GpuClass::None });

        // Mixed with real runs: only the real ones count.
        let mut h = vec![empty(300_000); 8];
        h.extend([run(800, 0, 1.1, 0.0, false), run(1000, 0, 1.0, 0.0, false)]);
        let p = plan("k", &d, &h, &cfg());
        assert_eq!((p.source, p.runs_used), (PlanSource::History, 2));
        // p90 = 1000 MiB * 1.2 = 1200 -> 1216; cores 1.1 * 1.2 = 1.32 -> 2.
        assert_eq!(p.resources, Resources { ram_mb: 1216, vram_mb: 0, cpu_threads: 2, gpu: GpuClass::None });

        // A GPU job whose own process holds the VRAM is learned as before.
        let gpu = RunRecord { wall_ms: 600_000, ..run(20, 4000, 0.01, 90.0, true) };
        let p = plan("k", &Declared::default(), &[gpu], &cfg());
        assert_eq!(p.resources, Resources { ram_mb: 64, vram_mb: 4800, cpu_threads: 1, gpu: GpuClass::Heavy });
    }

    #[test]
    fn plan_override() {
        let h = vec![run(2000, 3000, 4.0, 90.0, true)];
        let d = Declared { ram_mb: Some(512), override_history: true, ..Default::default() };
        let p = plan("k", &d, &h, &cfg());
        assert_eq!(p.source, PlanSource::Override);
        assert_eq!(p.runs_used, 1);
        assert_eq!(p.resources, Resources { ram_mb: 512, vram_mb: 3648, cpu_threads: 5, gpu: GpuClass::Heavy });

        let d = Declared { vram_mb: Some(1024), override_history: true, ..Default::default() };
        let p = plan("k", &d, &[], &cfg());
        assert_eq!(p.runs_used, 0);
        assert_eq!(p.resources, Resources { ram_mb: 1024, vram_mb: 1024, cpu_threads: 1, gpu: GpuClass::Heavy });

        let d = Declared {
            ram_mb: Some(1),
            vram_mb: Some(0),
            cpu_threads: Some(2),
            gpu: Some(GpuClass::None),
            override_history: true,
        };
        let p = plan("k", &d, &h, &cfg());
        assert_eq!(p.runs_used, 0);
        assert_eq!(p.resources, Resources { ram_mb: 1, vram_mb: 0, cpu_threads: 2, gpu: GpuClass::None });
    }

    #[test]
    fn sizes() {
        assert_eq!(parse_size_mb("4G"), Ok(4096));
        assert_eq!(parse_size_mb("4GB"), Ok(4096));
        assert_eq!(parse_size_mb("4gib"), Ok(4096));
        assert_eq!(parse_size_mb("512M"), Ok(512));
        assert_eq!(parse_size_mb("1.5g"), Ok(1536));
        assert_eq!(parse_size_mb("800mb"), Ok(800));
        assert_eq!(parse_size_mb(" 2 "), Ok(2048));
        assert_eq!(parse_size_mb("0"), Ok(0));
        assert_eq!(parse_size_mb("1 GB"), Ok(1024));
        assert_eq!(parse_size_mb("1T"), Ok(1024 * 1024));
        assert_eq!(parse_size_mb("1500k"), Ok(2));
        assert_eq!(parse_size_mb(".5G"), Ok(512));
        for bad in ["", "G", "abc", "4X", "-1G", "1.2.3G", "1e9999"] {
            assert!(parse_size_mb(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn gpu_classes() {
        assert_eq!(parse_gpu_class("Heavy"), Ok(GpuClass::Heavy));
        assert_eq!(parse_gpu_class("light"), Ok(GpuClass::Light));
        assert_eq!(parse_gpu_class("none"), Ok(GpuClass::None));
        assert!(parse_gpu_class("max").is_err());
    }

    #[test]
    fn kinds_skip_powershell_assignments() {
        let s = derive_kind_from_shell;
        assert_eq!(s(r#"$env:RUST_LOG="debug"; python tools/gen.py"#), "python:gen.py");
        assert_eq!(s("$x = 5; ./tool.exe --n $x"), "tool");
        assert_eq!(s(r#"$env:PATH += ";C:\x"; ./build.ps1"#), "build.ps1");
        assert_eq!(s("$r = ./gen.exe -n 3"), "gen");
        assert_eq!(s("$x = 5 + 3; python tools/gen.py"), "python:gen.py");
        assert_eq!(s("$out=cargo build --release"), "cargo:build");
        let re = anchored(&default_hook_patterns());
        assert!(simple_commands("$out = cargo build --release 2>&1").iter().any(|w| matches_heavy(w, &re)));
        assert!(simple_commands("$log = make 2>&1").iter().any(|w| matches_heavy(w, &re)));
        assert!(!simple_commands(r#"$exe = "C:\tools\ffmpeg" + ".exe""#).iter().any(|w| matches_heavy(w, &re)));
    }
}
