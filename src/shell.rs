//! Just enough shell parsing to find the simple commands in a command line. Shared by the kind
//! deriver and the hook. It understands Bash quoting well and PowerShell/cmd quoting well enough
//! for that purpose; it is never used to execute anything.

use base64::Engine;
use base64::engine::general_purpose::STANDARD;

/// Characters a backslash escapes outside quotes. Any other backslash is kept literally, so
/// Windows paths like `C:\tools\ffmpeg.exe` survive.
const ESCAPABLE: &[char] =
    &[' ', '\t', '\'', '"', '\\', '$', '`', ';', '&', '|', '<', '>', '(', ')', '#', '*', '?', '[', ']', '{', '}', '!', '~'];

/// Leading words that do not name the program: shell keywords and transparent prefixes.
const KEYWORDS: &[&str] =
    &["if", "then", "else", "elif", "do", "while", "until", "!", "{", "}", "nohup", "exec", "command", "builtin"];

/// Split a command line into simple commands on `&&`, `||`, `;`, `|`, `&`, parentheses and
/// newlines, outside quotes. Redirections such as `2>&1` and `&>` are not separators.
/// Comments (`#` at the start of a word) are dropped. The body of a here-document (`<<EOF`,
/// `<<'EOF'`, `<<-EOF`: the lines after the operator's line, up to the delimiter) is input, not
/// commands, and is left out, unless a shell on that line reads it (`bash <<EOF`,
/// `cat <<EOF | sh`): then its lines are commands. `<<` inside `((...))` is a shift.
pub fn split_commands(cmd: &str) -> Vec<String> {
    split_commands_at(cmd, 0)
}

/// How deep here-documents read by a shell are split again (`bash <<A` holding `bash <<B` ...);
/// deeper bodies are skipped, so absurd nesting cannot overflow the stack.
const MAX_HEREDOC_DEPTH: u8 = 8;

fn split_commands_at(cmd: &str, depth: u8) -> Vec<String> {
    let chars: Vec<char> = cmd.chars().collect();
    let mut out = Vec::new();
    let mut cur = String::new();
    let (mut single, mut double) = (false, false);
    // Here-documents opened on the current line: (delimiter, strip leading tabs).
    let mut heredocs: Vec<(String, bool)> = Vec::new();
    // Open `((` of arithmetic, and where the current line starts.
    let (mut arith, mut line_start) = (0u32, 0usize);
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        let next = chars.get(i + 1).copied();
        if single {
            cur.push(c);
            single = c != '\'';
        } else if double {
            cur.push(c);
            if c == '\\' {
                if let Some(n) = next {
                    cur.push(n);
                    i += 1;
                }
            } else if c == '"' {
                double = false;
            }
        } else {
            match c {
                '\'' => {
                    single = true;
                    cur.push(c);
                }
                '"' => {
                    double = true;
                    cur.push(c);
                }
                '\\' => {
                    cur.push(c);
                    if let Some(n) = next {
                        cur.push(n);
                        i += 1;
                    }
                }
                '#' if cur.is_empty() || cur.ends_with(char::is_whitespace) => {
                    while i + 1 < chars.len() && chars[i + 1] != '\n' {
                        i += 1;
                    }
                }
                '<' if arith == 0 && next == Some('<') && chars.get(i + 2) != Some(&'<') && !cur.ends_with('<') => {
                    let (heredoc, end) = heredoc_operator(&chars, i);
                    cur.extend(&chars[i..end]);
                    heredocs.extend(heredoc);
                    i = end - 1;
                }
                '\n' if !heredocs.is_empty() => {
                    flush(&mut cur, &mut out);
                    let line: String = chars[line_start..i].iter().collect();
                    let (end, bodies) = skip_heredoc_bodies(&chars, i + 1, &mut heredocs);
                    if depth < MAX_HEREDOC_DEPTH && line_may_feed_a_shell(&line) {
                        for (a, b) in bodies {
                            out.extend(split_commands_at(&chars[a..b].iter().collect::<String>(), depth + 1));
                        }
                    }
                    i = end - 1;
                    line_start = end;
                }
                '(' if next == Some('(') => {
                    flush(&mut cur, &mut out);
                    arith += 1;
                    i += 1;
                }
                ')' if next == Some(')') && arith > 0 => {
                    flush(&mut cur, &mut out);
                    arith -= 1;
                    i += 1;
                }
                '\n' => {
                    flush(&mut cur, &mut out);
                    line_start = i + 1;
                }
                '\r' | ';' | '(' | ')' => flush(&mut cur, &mut out),
                '&' if next == Some('&') => {
                    flush(&mut cur, &mut out);
                    i += 1;
                }
                '&' if next == Some('>') || cur.ends_with(['>', '<']) => cur.push(c),
                '&' => flush(&mut cur, &mut out),
                '|' => {
                    flush(&mut cur, &mut out);
                    if matches!(next, Some('|' | '&')) {
                        i += 1;
                    }
                }
                _ => cur.push(c),
            }
        }
        i += 1;
    }
    flush(&mut cur, &mut out);
    out
}

/// The `<<` operator at `chars[at]`: its delimiter (quotes removed) with whether `<<-` strips
/// leading tabs, and the index after the delimiter word. A delimiter must start with a letter,
/// `_` or a quote, so the shift in `$((1<<4))` is not taken for one.
fn heredoc_operator(chars: &[char], at: usize) -> (Option<(String, bool)>, usize) {
    let mut j = at + 2;
    let strip_tabs = chars.get(j) == Some(&'-');
    if strip_tabs {
        j += 1;
    }
    while chars.get(j).is_some_and(|c| *c == ' ' || *c == '\t') {
        j += 1;
    }
    let starts_word = chars.get(j).is_some_and(|c| c.is_alphabetic() || matches!(c, '_' | '\'' | '"' | '\\'));
    if !starts_word {
        return (None, at + 2);
    }
    let mut delim = String::new();
    while let Some(&c) = chars.get(j) {
        match c {
            '\'' | '"' => {
                j += 1;
                while let Some(&q) = chars.get(j) {
                    j += 1;
                    if q == c {
                        break;
                    }
                    delim.push(q);
                }
                continue;
            }
            '\\' => {
                if let Some(&n) = chars.get(j + 1) {
                    delim.push(n);
                }
                j += 2;
                continue;
            }
            c if c.is_whitespace() || matches!(c, ';' | '|' | '&' | '<' | '>' | '(' | ')') => break,
            c => delim.push(c),
        }
        j += 1;
    }
    let end = j.min(chars.len());
    ((!delim.is_empty()).then_some((delim, strip_tabs)), end)
}

/// Skip the bodies of `heredocs` (in order) starting at `start`, the first line after the
/// operators' line. Returns the index of the first line after the last delimiter line, and the
/// range of each body (without its delimiter line).
fn skip_heredoc_bodies(chars: &[char], start: usize, heredocs: &mut Vec<(String, bool)>) -> (usize, Vec<(usize, usize)>) {
    let mut pos = start.min(chars.len());
    let mut bodies = Vec::new();
    for (delim, strip_tabs) in heredocs.drain(..) {
        let body_start = pos;
        let mut body_end = chars.len();
        while pos < chars.len() {
            let end = chars[pos..].iter().position(|&c| c == '\n').map_or(chars.len(), |p| pos + p);
            let line: String = chars[pos..end].iter().collect();
            let line = line.trim_end_matches('\r');
            let line = if strip_tabs { line.trim_start_matches('\t') } else { line };
            let line_start = pos;
            pos = (end + 1).min(chars.len());
            if line == delim {
                body_end = line_start;
                break;
            }
        }
        bodies.push((body_start, body_end.max(body_start)));
    }
    (pos, bodies)
}

/// Could a shell on this line read a here-document of the line as its script? Any shell word
/// on the line counts (`bash <<EOF`, `cat <<EOF | sh`, `timeout 600 bash`, `/usr/bin/env bash`,
/// `docker exec -i c bash`, `ssh host sh -s`, `su user`, `sudo -i`, `"$SHELL"`), so the body is
/// skipped only when the line clearly feeds it to something else (`cat > file`, `tee`,
/// `python3 -`): for anything else rigsem keeps reading the body as commands, as it always did.
fn line_may_feed_a_shell(line: &str) -> bool {
    split_commands(line).iter().any(|seg| {
        let ws = words(seg);
        let sudo_shell = ws.first().is_some_and(|w| program_stem(w) == "sudo")
            && ws.iter().any(|w| matches!(w.as_str(), "-i" | "-s" | "--login" | "--shell"));
        sudo_shell
            || ws.iter().any(|w| {
                matches!(program_stem(w).as_str(), "bash" | "sh" | "zsh" | "dash" | "ksh" | "fish" | "su")
                    || w.contains("$SHELL")
                    || w.contains("${SHELL}")
            })
    })
}

fn flush(cur: &mut String, out: &mut Vec<String>) {
    let t = cur.trim();
    if !t.is_empty() {
        out.push(t.to_string());
    }
    cur.clear();
}

struct Token {
    text: String,
    quoted: bool,
}

/// Split one simple command into words, removing quotes and escapes, and dropping
/// redirections (`> out.txt`, `2>&1`, `<in`) and standalone braces.
pub fn words(segment: &str) -> Vec<String> {
    let tokens = without_ps_assignment(tokenize(segment));
    let mut out = Vec::new();
    let mut skip_next = false;
    for t in tokens {
        if skip_next {
            skip_next = false;
            continue;
        }
        if !t.quoted {
            if let Some(needs_target) = redirection(&t.text) {
                skip_next = needs_target;
                continue;
            }
            if t.text == "{" || t.text == "}" {
                continue;
            }
        }
        out.push(t.text);
    }
    out
}

fn tokenize(s: &str) -> Vec<Token> {
    let chars: Vec<char> = s.chars().collect();
    let mut out = Vec::new();
    let mut cur = String::new();
    let (mut in_tok, mut quoted) = (false, false);
    let (mut single, mut double) = (false, false);
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        let next = chars.get(i + 1).copied();
        if single {
            if c == '\'' {
                single = false;
            } else {
                cur.push(c);
            }
        } else if double {
            match (c, next) {
                ('\\', Some('"' | '\\' | '$' | '`')) => {
                    cur.push(next.unwrap_or_default());
                    i += 1;
                }
                ('\\', Some('\n')) => i += 1,
                ('"', _) => double = false,
                _ => cur.push(c),
            }
        } else if c == '\\' && next == Some('\n') {
            // Line continuation: nothing, not even a word boundary.
            i += 1;
        } else if c.is_whitespace() {
            if in_tok {
                out.push(Token { text: std::mem::take(&mut cur), quoted });
                in_tok = false;
                quoted = false;
            }
        } else {
            in_tok = true;
            match (c, next) {
                ('\'', _) => {
                    single = true;
                    quoted = true;
                }
                ('"', _) => {
                    double = true;
                    quoted = true;
                }
                ('\\', Some(n)) if ESCAPABLE.contains(&n) => {
                    cur.push(n);
                    i += 1;
                }
                _ => cur.push(c),
            }
        }
        i += 1;
    }
    if in_tok {
        out.push(Token { text: cur, quoted });
    }
    out
}

/// If `tok` is a redirection, return whether its target is the next word.
fn redirection(tok: &str) -> Option<bool> {
    let rest = tok.trim_start_matches(|c: char| c.is_ascii_digit() || c == '&');
    if !rest.starts_with(['>', '<']) {
        return None;
    }
    let target = rest.trim_start_matches(['>', '<', '&', '|']);
    Some(target.is_empty())
}

/// `NAME=value` (a leading environment assignment).
/// A PowerShell assignment at the start of a simple command: `$var = <value>` is setup and
/// leaves no words; `$var = <command> ...` leaves the command (`$out = cargo build 2>&1`). Also
/// `$var=...` in one word and the other assignment operators. The right side is a value when it
/// is quoted, a number, a variable, `@(...)`, `(...)` or `[...]`; the quotes are still known here.
/// POSIX `$CC -o x a.c` is not an assignment.
fn without_ps_assignment(mut tokens: Vec<Token>) -> Vec<Token> {
    const OPS: &[&str] = &["??=", "+=", "-=", "*=", "/=", "%=", "="];
    // `$env:X="1"` is one token, quoted for its value part.
    let Some(first) = tokens.first().filter(|t| t.text.starts_with('$')) else { return tokens };
    // The operator around the first `=`: `=`, `+=`, ..., `??=`.
    let split_op = |text: &str| {
        let eq = text.find('=')?;
        let before = &text[..eq];
        let prefix = if before.ends_with("??") { 2 } else { usize::from(before.ends_with(['+', '-', '*', '/', '%'])) };
        Some((eq - prefix, prefix + 1))
    };
    // `$x = ...`, `$x =...`, `$x=...`: the variable, then what follows the operator.
    let (var, rest_of_first) = match split_op(&first.text) {
        Some((at, len)) if !first.text[at + len..].starts_with('=') => {
            (first.text[..at].to_string(), Some(first.text[at + len..].to_string()))
        }
        Some(_) => return tokens, // `$x==3` compares
        None => (first.text.clone(), None),
    };
    if !ps_variable(&var) {
        return tokens;
    }
    let first_quoted = first.quoted;
    let mut rhs: Vec<Token> = match rest_of_first {
        Some(rest) => {
            let mut v = tokens.split_off(1);
            if !rest.is_empty() {
                v.insert(0, Token { text: rest, quoted: first_quoted });
            }
            v
        }
        None => {
            let Some(op_token) = tokens.get(1).filter(|t| !t.quoted) else { return tokens };
            let Some(op) = OPS.iter().find(|op| op_token.text.starts_with(**op)) else { return tokens };
            let rest = op_token.text[op.len()..].to_string();
            if rest.starts_with('=') {
                return tokens; // `$x == 3` compares
            }
            let mut v = tokens.split_off(2);
            if !rest.is_empty() {
                v.insert(0, Token { text: rest, quoted: false });
            }
            v
        }
    };
    let is_value = |t: &Token| {
        t.quoted || t.text.starts_with(|c: char| c.is_ascii_digit() || matches!(c, '$' | '@' | '(' | '[' | '-' | '+'))
    };
    if rhs.first().is_none_or(is_value) {
        rhs.clear();
    }
    rhs
}

/// `$x`, `$env:PATH`, `$global:n` (a PowerShell variable, optionally with a scope).
fn ps_variable(w: &str) -> bool {
    let Some(name) = w.strip_prefix('$') else { return false };
    let name = match name.split_once(':') {
        Some((scope, rest))
            if ["env", "global", "script", "local", "private"].iter().any(|s| scope.eq_ignore_ascii_case(s)) =>
        {
            rest
        }
        Some(_) => return false,
        None => name,
    };
    let mut chars = name.chars();
    chars.next().is_some_and(|c| c.is_ascii_alphabetic() || c == '_') && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// `NAME=value` (a leading environment assignment).
pub fn is_assignment(w: &str) -> bool {
    let Some((name, _)) = w.split_once('=') else { return false };
    let mut chars = name.chars();
    chars.next().is_some_and(|c| c.is_ascii_alphabetic() || c == '_') && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// A command that runs the rest of its words as another command (`sudo make`, `timeout 600 make`).
struct Wrapper {
    name: &'static str,
    /// Options whose value is the next word (`sudo -u bob`); joined forms (`-ubob`,
    /// `--user=bob`) are one word and need no entry.
    value_options: &'static [&'static str],
    /// A positional argument before the command, as `timeout`'s duration. When the word after
    /// the options does not look like one, the line is not using the wrapper form (Windows
    /// `timeout /t 5`), and the word stays the program.
    positional: Option<fn(&str) -> bool>,
}

const WRAPPERS: &[Wrapper] = &[
    Wrapper {
        name: "sudo",
        value_options: &[
            "-u",
            "--user",
            "-g",
            "--group",
            "--host",
            "-p",
            "--prompt",
            "-C",
            "--close-from",
            "-D",
            "--chdir",
            "-r",
            "--role",
            "-t",
            "--type",
            "-T",
            "--command-timeout",
            "-U",
            "--other-user",
            "-R",
            "--chroot",
        ],
        positional: None,
    },
    Wrapper { name: "env", value_options: &["-u", "--unset", "-C", "--chdir"], positional: None },
    Wrapper { name: "time", value_options: &["-o", "--output", "-f", "--format"], positional: None },
    Wrapper { name: "nice", value_options: &["-n", "--adjustment"], positional: None },
    Wrapper { name: "timeout", value_options: &["-s", "--signal", "-k", "--kill-after"], positional: Some(is_duration) },
    Wrapper { name: "gtimeout", value_options: &["-s", "--signal", "-k", "--kill-after"], positional: Some(is_duration) },
    Wrapper {
        name: "ionice",
        value_options: &["-c", "--class", "-n", "--classdata", "-p", "--pid", "-P", "--pgid", "-u", "--uid"],
        positional: None,
    },
    Wrapper { name: "taskset", value_options: &[], positional: Some(is_cpu_list) },
    Wrapper { name: "stdbuf", value_options: &["-i", "--input", "-o", "--output", "-e", "--error"], positional: None },
    Wrapper { name: "caffeinate", value_options: &["-t", "-w"], positional: None },
    Wrapper {
        name: "xargs",
        value_options: &[
            "-a",
            "--arg-file",
            "-d",
            "--delimiter",
            "-E",
            "-I",
            "-L",
            "--max-lines",
            "-n",
            "--max-args",
            "-P",
            "--max-procs",
            "-s",
            "--max-chars",
            "--process-slot-var",
        ],
        positional: None,
    },
];

/// `600`, `1.5`, `10m`, `2h` (coreutils `timeout`).
fn is_duration(w: &str) -> bool {
    let n = w.strip_suffix(['s', 'm', 'h', 'd']).unwrap_or(w);
    !n.is_empty() && n.chars().all(|c| c.is_ascii_digit() || c == '.') && n.parse::<f64>().is_ok()
}

/// A `taskset` mask or CPU list: `0x3`, `f`, `0-3,8`, `0-8:2`.
fn is_cpu_list(w: &str) -> bool {
    !w.is_empty() && w.chars().all(|c| c.is_ascii_hexdigit() || matches!(c, ',' | '-' | ':' | 'x' | 'X'))
}

/// Drop leading assignments, shell keywords and wrapper commands with their options
/// (`sudo -u bob`, `env -i`, `time -p`, `nice -n 5`, `timeout -k 5 600`, `ionice -c3`,
/// `taskset -c 0-3`, `stdbuf -oL`, `caffeinate -i`, `xargs -P4 -I{}`).
pub fn strip_prefixes(w: &[String]) -> &[String] {
    let mut i = 0;
    while let Some(word) = w.get(i) {
        let s = word.as_str();
        if is_assignment(s) || KEYWORDS.contains(&s) {
            i += 1;
            continue;
        }
        let Some(wrapper) = WRAPPERS.iter().find(|x| x.name == s) else { break };
        let mut j = i + 1;
        while let Some(a) = w.get(j) {
            if a == "--" {
                j += 1;
                break;
            }
            // A lone `-` is an option too (`env -` is `env -i`).
            if !a.starts_with('-') {
                break;
            }
            j += if wrapper.value_options.contains(&a.as_str()) { 2 } else { 1 };
        }
        if let Some(looks_right) = wrapper.positional {
            match w.get(j) {
                Some(a) if looks_right(a) => j += 1,
                _ => break,
            }
        }
        i = j;
    }
    &w[i.min(w.len())..]
}

/// File name of a program path, lower-cased, without `.exe`/`.cmd`/`.bat`/`.com`.
pub fn program_stem(p: &str) -> String {
    let base = p.rsplit(['/', '\\']).next().unwrap_or(p).to_lowercase();
    for ext in [".exe", ".cmd", ".bat", ".com"] {
        if let Some(stem) = base.strip_suffix(ext).filter(|s| !s.is_empty()) {
            return stem.to_string();
        }
    }
    base
}

/// The script of a shell wrapper: `bash|sh -c <script>`, `cmd /c <script>`,
/// `powershell|pwsh [...] -Command <script>` or `-EncodedCommand <base64>`.
pub fn shell_script(words: &[String]) -> Option<String> {
    let (first, args) = words.split_first()?;
    match program_stem(first).as_str() {
        "bash" | "sh" | "zsh" | "dash" | "ksh" => posix_c_script(args),
        "cmd" => {
            let pos = args.iter().position(|a| a.eq_ignore_ascii_case("/c") || a.eq_ignore_ascii_case("/k"))?;
            non_empty(args[pos + 1..].join(" "))
        }
        "powershell" | "pwsh" => {
            for (i, a) in args.iter().enumerate() {
                if is_ps_param(a, "command") {
                    return non_empty(args[i + 1..].join(" "));
                }
                if is_ps_param(a, "encodedcommand") || a.eq_ignore_ascii_case("-ec") {
                    return args.get(i + 1).and_then(|b| decode_ps(b));
                }
            }
            None
        }
        _ => None,
    }
}

fn non_empty(s: String) -> Option<String> {
    (!s.trim().is_empty()).then_some(s)
}

/// The script of `sh [options] -c <script>`. Options end at the first word that is not one
/// (`bash build.sh -c release` runs `build.sh` with the arguments `-c release`), `-c` may come in
/// a cluster (`-lc`, `-ec`), `-o`/`+o`/`-O`/`+O`, `--rcfile`/`--init-file` and zsh's
/// `--emulate` take the next word, and the script is the first word after the options
/// (`bash -c -e 'make'`).
fn posix_c_script(args: &[String]) -> Option<String> {
    let mut has_c = false;
    let mut i = 0;
    while let Some(a) = args.get(i) {
        if a == "--" || a == "-" {
            i += 1;
            break;
        }
        if let Some(long) = a.strip_prefix("--") {
            i += if matches!(long, "rcfile" | "init-file" | "emulate") { 2 } else { 1 };
            continue;
        }
        let Some(cluster) = a.strip_prefix('-').or_else(|| a.strip_prefix('+')) else { break };
        if cluster.is_empty() || !cluster.chars().all(|c| c.is_ascii_alphabetic()) {
            break;
        }
        has_c |= a.starts_with('-') && cluster.contains('c');
        i += if cluster.contains(['o', 'O']) { 2 } else { 1 };
    }
    if has_c { args.get(i).cloned() } else { None }
}

/// PowerShell accepts any unambiguous prefix of a parameter name, with `-` or `/`.
pub fn is_ps_param(arg: &str, name: &str) -> bool {
    let Some(p) = arg.strip_prefix('-').or_else(|| arg.strip_prefix('/')) else { return false };
    let p = p.to_ascii_lowercase();
    !p.is_empty() && name.starts_with(&p)
}

/// Encode a PowerShell script for `-EncodedCommand` (base64 of UTF-16LE).
pub fn encode_ps(script: &str) -> String {
    let bytes: Vec<u8> = script.encode_utf16().flat_map(u16::to_le_bytes).collect();
    STANDARD.encode(bytes)
}

pub fn decode_ps(b64: &str) -> Option<String> {
    let bytes = STANDARD.decode(b64.trim()).ok()?;
    if bytes.len() % 2 != 0 {
        return None;
    }
    let units: Vec<u16> = bytes.as_chunks::<2>().0.iter().map(|c| u16::from_le_bytes(*c)).collect();
    String::from_utf16(&units).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn w(s: &str) -> Vec<String> {
        words(s)
    }

    #[test]
    fn splits_on_operators_outside_quotes() {
        assert_eq!(
            split_commands("cd x && cargo build || echo 'a && b'; ls | wc"),
            ["cd x", "cargo build", "echo 'a && b'", "ls", "wc"]
        );
        assert_eq!(split_commands("a\nb\r\nc"), ["a", "b", "c"]);
        assert_eq!(split_commands(r#"echo "x;y" ; z"#), [r#"echo "x;y""#, "z"]);
    }

    #[test]
    fn here_document_bodies_are_not_commands() {
        let sp = split_commands;
        assert_eq!(sp("cat > NOTES.md <<'EOF'\n## Build\ncargo build --release\nEOF\nls"), ["cat > NOTES.md <<'EOF'", "ls"]);
        assert_eq!(sp("cat <<EOF > a.txt && make\nmake -j8\nEOF"), ["cat <<EOF > a.txt", "make"]);
        assert_eq!(
            sp("python3 - <<\"PY\"\nimport os; os.system('make')\nPY\ncargo test"),
            ["python3 - <<\"PY\"", "cargo test"]
        );
        // <<- strips leading tabs from the delimiter line; an unquoted body may hold a lone quote.
        assert_eq!(
            sp("if true; then\n\tcat <<-END\n\tdon't run make\n\tEND\nfi; go build"),
            ["if true", "then", "cat <<-END", "fi", "go build"]
        );
        // Two on one line, read in order; CRLF line ends.
        assert_eq!(sp("paste <<A <<B\r\n1\r\nA\r\n2\r\nB\r\nnpm test"), ["paste <<A <<B", "npm test"]);
        // An unterminated body runs to the end.
        assert_eq!(sp("cat <<EOF\ncargo build"), ["cat <<EOF"]);
        // Not here-documents: a here-string, an arithmetic shift, `<<` inside quotes.
        assert_eq!(sp("grep x <<< \"$v\"\nmake"), ["grep x <<< \"$v\"", "make"]);
        assert_eq!(sp("echo $((1<<4))\nmake"), ["echo $", "1<<4", "make"]);
        assert_eq!(sp("echo '<<EOF'\nmake"), ["echo '<<EOF'", "make"]);
        // A shift by a variable inside arithmetic, also with spaces and in a C-style for.
        assert_eq!(sp("n=$((1<<shift))\ncargo build"), ["n=$", "1<<shift", "cargo build"]);
        assert_eq!(sp("echo $(( 1 << bits ))\nmake"), ["echo $", "1 << bits", "make"]);
        // A body that a shell on the operator's line reads is commands; the delimiter is not.
        assert_eq!(sp("bash <<'EOF'\nset -e\ncargo build\nEOF\nls"), ["bash <<'EOF'", "set -e", "cargo build", "ls"]);
        assert_eq!(sp("cat <<EOF | sh\ncargo test\nEOF"), ["cat <<EOF", "sh", "cargo test"]);
        assert_eq!(sp("sh -s -- x <<EOF\nmake\nEOF"), ["sh -s -- x <<EOF", "make"]);
        // Any shell on the line may read it: kept as commands (as before this change).
        assert_eq!(sp("timeout 600 bash <<'EOF'\ncargo build\nEOF"), ["timeout 600 bash <<'EOF'", "cargo build"]);
        assert_eq!(sp("sudo -u bob bash <<EOF\nmake -j8\nEOF"), ["sudo -u bob bash <<EOF", "make -j8"]);
        assert_eq!(sp("/usr/bin/env bash <<EOF\nmake\nEOF"), ["/usr/bin/env bash <<EOF", "make"]);
        assert_eq!(sp("zsh --emulate sh <<EOF\nmake\nEOF"), ["zsh --emulate sh <<EOF", "make"]);
        assert_eq!(sp("docker exec -i c bash <<EOF\nmake\nEOF"), ["docker exec -i c bash <<EOF", "make"]);
        assert_eq!(sp("ssh pi sh -s <<EOF\nmake\nEOF"), ["ssh pi sh -s <<EOF", "make"]);
        assert_eq!(sp("sudo -i <<EOF\nmake\nEOF"), ["sudo -i <<EOF", "make"]);
        assert_eq!(sp("\"$SHELL\" <<EOF\nmake\nEOF"), ["\"$SHELL\" <<EOF", "make"]);
        // No shell on the line: input to a file or another program, skipped.
        assert_eq!(sp("cat > build.sh <<EOF\nmake\nEOF"), ["cat > build.sh <<EOF"]);
        assert_eq!(sp("tee run.sh <<EOF\nmake\nEOF"), ["tee run.sh <<EOF"]);
        assert_eq!(sp("python3 - <<EOF\nmake = 1\nEOF"), ["python3 - <<EOF"]);
    }

    #[test]
    fn deeply_nested_here_documents_do_not_overflow() {
        let nested = |n: usize| {
            let open: String = (0..n).map(|i| format!("bash <<D{i}\n")).collect();
            let close: String = (0..n).rev().map(|i| format!("D{i}\n")).collect();
            format!("{open}cargo build\n{close}")
        };
        assert!(split_commands(&nested(3)).contains(&"cargo build".to_string()));
        // Far deeper than any real line: the innermost bodies are skipped, nothing overflows.
        assert!(!split_commands(&nested(5000)).contains(&"cargo build".to_string()));
    }

    #[test]
    fn redirections_are_not_separators() {
        assert_eq!(split_commands("cargo build 2>&1 | tail -5"), ["cargo build 2>&1", "tail -5"]);
        assert_eq!(split_commands("make &> log &"), ["make &> log"]);
        assert_eq!(split_commands("a |& b"), ["a", "b"]);
    }

    #[test]
    fn comments_and_subshells() {
        assert_eq!(split_commands("cargo build # don't stop\nnext"), ["cargo build", "next"]);
        assert_eq!(split_commands("(cd x && make)"), ["cd x", "make"]);
        assert_eq!(split_commands("a#b"), ["a#b"]);
    }

    #[test]
    fn words_remove_quotes_and_redirections() {
        assert_eq!(w(r#"python "my script.py" 'a b' c\ d"#), ["python", "my script.py", "a b", "c d"]);
        assert_eq!(w("cargo build 2>&1 > out.txt --release"), ["cargo", "build", "--release"]);
        assert_eq!(w(r#"echo ">" x"#), ["echo", ">", "x"]);
        assert_eq!(w(r"C:\tools\ffmpeg.exe -i a"), [r"C:\tools\ffmpeg.exe", "-i", "a"]);
        assert_eq!(w(r#"echo "a\"b" '$x'"#), ["echo", "a\"b", "$x"]);
        assert_eq!(w("cargo build \\\n --release"), ["cargo", "build", "--release"]);
        assert_eq!(w("{ make }"), ["make"]);
    }

    #[test]
    fn strips_prefixes() {
        let v = w("FOO=1 BAR=x sudo -E env -i X=2 time -p nice -n 5 cargo build");
        assert_eq!(strip_prefixes(&v), ["cargo", "build"]);
        let v = w("if cargo test");
        assert_eq!(strip_prefixes(&v), ["cargo", "test"]);
        let v = w("env");
        assert!(strip_prefixes(&v).is_empty());
    }

    #[test]
    fn strips_wrapper_options_that_take_a_value() {
        let s = |line: &str| strip_prefixes(&w(line)).to_vec();
        assert_eq!(s("sudo -u bob cargo build"), ["cargo", "build"]);
        assert_eq!(s("sudo --user bob -E make -j8"), ["make", "-j8"]);
        assert_eq!(s("sudo -ubob make"), ["make"]);
        assert_eq!(s("sudo -- make"), ["make"]);
        assert_eq!(s("env -u HOME -C /tmp X=1 cargo test"), ["cargo", "test"]);
        assert_eq!(s("time -o t.txt -f %e make"), ["make"]);
        assert_eq!(s("nice -5 make"), ["make"]);
        assert_eq!(s("nice --adjustment 5 make"), ["make"]);
        assert_eq!(s("timeout 600 cargo build"), ["cargo", "build"]);
        assert_eq!(s("timeout -k 5 -s KILL 10m cargo test"), ["cargo", "test"]);
        assert_eq!(s("timeout --signal=INT 1.5h ./train.sh"), ["./train.sh"]);
        assert_eq!(s("gtimeout 300 make"), ["make"]);
        assert_eq!(s("ionice -c3 make"), ["make"]);
        assert_eq!(s("ionice -c 2 -n 7 make"), ["make"]);
        assert_eq!(s("taskset -c 0-3,8 make"), ["make"]);
        assert_eq!(s("taskset 0x3 make"), ["make"]);
        assert_eq!(s("stdbuf -oL cargo test"), ["cargo", "test"]);
        assert_eq!(s("stdbuf -o L -e 0 cargo test"), ["cargo", "test"]);
        assert_eq!(s("caffeinate -i -t 3600 make"), ["make"]);
        assert_eq!(s("sudo timeout 600 nice -n 5 make"), ["make"]);
        assert_eq!(s("env - PATH=/usr/bin make -j8"), ["make", "-j8"]);
        assert_eq!(s("xargs -P4 -I{} ffmpeg -i {} {}.webm"), ["ffmpeg", "-i", "{}", "{}.webm"]);
        assert_eq!(s("xargs -0 -n 1 -P 8 cargo build -p"), ["cargo", "build", "-p"]);
        // Not the wrapper form: the word stays the program.
        assert_eq!(s("timeout /t 5 /nobreak"), ["timeout", "/t", "5", "/nobreak"]);
        assert_eq!(s("timeout --help"), ["timeout", "--help"]);
        // `taskset -p` changes another process and runs no command: nothing is left.
        assert_eq!(s("taskset -p 1234"), Vec::<String>::new());
    }

    #[test]
    fn program_stems() {
        assert_eq!(program_stem(r"C:\Program Files\nodejs\npm.CMD"), "npm");
        assert_eq!(program_stem("/usr/bin/python3"), "python3");
        assert_eq!(program_stem("ffmpeg.exe"), "ffmpeg");
        assert_eq!(program_stem("gen.py"), "gen.py");
        assert_eq!(program_stem(".exe"), ".exe");
    }

    #[test]
    fn unwraps_shells() {
        let s = |v: &[&str]| shell_script(&v.iter().map(|x| x.to_string()).collect::<Vec<_>>());
        assert_eq!(s(&["bash", "-lc", "make all"]).as_deref(), Some("make all"));
        assert_eq!(s(&["/usr/bin/sh", "-o", "pipefail", "-c", "x"]).as_deref(), Some("x"));
        assert_eq!(s(&["bash", "build.sh"]), None);
        // `-c` after the script file is the script's own argument.
        assert_eq!(s(&["bash", "build.sh", "-c", "release"]), None);
        assert_eq!(s(&["bash", "./train.sh", "-c", "cfg/big.yaml"]), None);
        // Options after `-c` come before the script.
        assert_eq!(s(&["bash", "-c", "-e", "cargo build"]).as_deref(), Some("cargo build"));
        assert_eq!(s(&["bash", "-euo", "pipefail", "-c", "make"]).as_deref(), Some("make"));
        assert_eq!(s(&["bash", "+o", "histexpand", "-O", "extglob", "-c", "make"]).as_deref(), Some("make"));
        assert_eq!(s(&["bash", "--norc", "--rcfile", "x.rc", "-lc", "make"]).as_deref(), Some("make"));
        assert_eq!(s(&["sh", "-c", "--", "make"]).as_deref(), Some("make"));
        assert_eq!(s(&["zsh", "--emulate", "sh", "-c", "cargo build"]).as_deref(), Some("cargo build"));
        assert_eq!(s(&["sh", "-c"]), None);
        assert_eq!(s(&["sh", "-e", "script.sh"]), None);
        assert_eq!(s(&["cmd.exe", "/d", "/C", "npm", "run", "build"]).as_deref(), Some("npm run build"));
        assert_eq!(s(&["pwsh", "-NoProfile", "-c", "cargo", "test"]).as_deref(), Some("cargo test"));
        let enc = encode_ps("dotnet build 'x y'");
        assert_eq!(s(&["powershell.exe", "-NoProfile", "-EncodedCommand", &enc]).as_deref(), Some("dotnet build 'x y'"));
        assert_eq!(s(&["pwsh", "-ExecutionPolicy", "Bypass", "-File", "x.ps1"]), None);
    }

    #[test]
    fn ps_encoding_round_trips() {
        let script = "Write-Output \"ünïcödé\" 'q' $env:PATH `n";
        assert_eq!(decode_ps(&encode_ps(script)).as_deref(), Some(script));
        assert_eq!(decode_ps("not base64!"), None);
    }

    #[test]
    fn ps_params() {
        assert!(is_ps_param("-Command", "command"));
        assert!(is_ps_param("-c", "command"));
        assert!(is_ps_param("/com", "command"));
        assert!(!is_ps_param("-ConfigurationName", "command"));
        assert!(is_ps_param("-e", "encodedcommand"));
        assert!(!is_ps_param("-ExecutionPolicy", "encodedcommand"));
        assert!(!is_ps_param("-", "command"));
    }

    #[test]
    fn assignments() {
        assert!(is_assignment("RUST_LOG=debug"));
        assert!(is_assignment("_X="));
        assert!(!is_assignment("--x=1"));
        assert!(!is_assignment("1A=2"));
        assert!(!is_assignment("plain"));
    }

    #[test]
    fn strips_powershell_assignments() {
        let s = |line: &str| strip_prefixes(&w(line)).to_vec();
        assert!(s(r#"$env:RUST_LOG="debug""#).is_empty());
        assert!(s(r#"$env:CUDA_VISIBLE_DEVICES = "0""#).is_empty());
        assert!(s("$x = 5").is_empty());
        assert!(s(r#"$env:PATH += ";C:\x""#).is_empty());
        assert!(s("$n++").len() == 1, "not an assignment");
        assert_eq!(s("$out = cargo build --release"), ["cargo", "build", "--release"]);
        assert_eq!(s("$global:r = npm run build"), ["npm", "run", "build"]);
        // A command on the right is kept; a value (quoted, number, variable) is not.
        assert_eq!(s("$log = make 2>&1"), ["make"]);
        assert!(s(r#"$x = "make""#).is_empty());
        assert_eq!(s("$out=cargo build"), ["cargo", "build"]);
        assert_eq!(s("$x =cargo build"), ["cargo", "build"]);
        assert!(s("$x = 5 + 3").is_empty());
        assert!(s(r#"$exe = "C:\tools\ffmpeg" + ".exe""#).is_empty());
        assert!(s("$ErrorActionPreference = 'Stop'").is_empty());
        assert!(s("$y = $x").is_empty());
        assert!(s("$a = @(1, 2)").is_empty());
        assert_eq!(s(r"$r = .\gen.exe -n 3"), [r".\gen.exe", "-n", "3"]);
        // POSIX: a command in a variable, not an assignment.
        assert_eq!(s("$CC -o x a.c"), ["$CC", "-o", "x", "a.c"]);
        assert_eq!(s("$foo:bar = 1"), ["$foo:bar", "=", "1"]);
        // A comparison is not an assignment.
        assert_eq!(s("$x == 3"), ["$x", "==", "3"]);
        assert_eq!(s("$x==3"), ["$x==3"]);
    }
}
