//! Program lookup like a shell: PATH entries in order, PATHEXT extensions, no current directory.

use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};

const DEFAULT_PATHEXT: &str = ".COM;.EXE;.BAT;.CMD";

/// Find an executable the way a shell would. Names with a directory or drive part are used as
/// given (with PATHEXT extensions tried when that file does not exist and the name has no
/// extension). Bare names are searched in each PATH entry, in order.
pub fn resolve_program(name: &str) -> Option<PathBuf> {
    resolve_in(name, std::env::var_os("PATH").as_deref(), std::env::var_os("PATHEXT").as_deref())
}

fn resolve_in(name: &str, path: Option<&OsStr>, pathext: Option<&OsStr>) -> Option<PathBuf> {
    if name.is_empty() {
        return None;
    }
    let exts = extensions(pathext);
    let given = Path::new(name);
    if has_location(name) {
        if is_file_like(given) {
            return Some(given.to_path_buf());
        }
        return if given.extension().is_none() { with_extensions(given, &exts).find(|p| is_file_like(p)) } else { None };
    }
    std::env::split_paths(path?).filter(|dir| !dir.as_os_str().is_empty()).find_map(|dir| {
        let base = dir.join(name);
        let as_is = base.extension().is_some().then(|| base.clone());
        as_is.into_iter().chain(with_extensions(&base, &exts)).find(|p| is_file_like(p))
    })
}

/// Lower-cased PATHEXT entries such as ".exe" (lower case keeps resolved names tidy; the file
/// system is case-insensitive anyway).
fn extensions(pathext: Option<&OsStr>) -> Vec<String> {
    let raw = pathext.and_then(OsStr::to_str).filter(|s| !s.trim().is_empty()).unwrap_or(DEFAULT_PATHEXT);
    raw.split(';').map(str::trim).filter(|e| e.len() > 1 && e.starts_with('.')).map(str::to_ascii_lowercase).collect()
}

fn with_extensions<'a>(base: &'a Path, exts: &'a [String]) -> impl Iterator<Item = PathBuf> + 'a {
    exts.iter().map(move |ext| {
        let mut s = OsString::from(base.as_os_str());
        s.push(ext);
        PathBuf::from(s)
    })
}

/// A path separator or a drive (`C:`) means the caller named a location.
fn has_location(name: &str) -> bool {
    name.contains(['\\', '/']) || name.as_bytes().get(1) == Some(&b':')
}

/// An existing non-directory. App execution aliases (WindowsApps\python.exe and friends) are
/// reparse points whose target cannot be opened as a file, so fall back to the link itself.
fn is_file_like(p: &Path) -> bool {
    match std::fs::metadata(p) {
        Ok(m) => m.is_file(),
        Err(_) => std::fs::symlink_metadata(p).is_ok_and(|m| !m.is_dir()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn same(a: &Path, b: &str) -> bool {
        a.to_string_lossy().eq_ignore_ascii_case(b)
    }

    #[test]
    fn finds_cmd_on_path() {
        let found = resolve_program("cmd").expect("cmd on PATH");
        let windir = std::env::var("SystemRoot").unwrap_or_else(|_| r"C:\Windows".into());
        assert!(same(&found, &format!(r"{windir}\System32\cmd.exe")), "{}", found.display());
    }

    #[test]
    fn cmd_shim_resolves_in_path_order() {
        let base = std::env::temp_dir().join(format!("rigsem-resolve-{}", std::process::id()));
        let (first, second) = (base.join("a"), base.join("b"));
        std::fs::create_dir_all(&first).unwrap();
        std::fs::create_dir_all(&second).unwrap();
        std::fs::write(second.join("rigsemshim.cmd"), "@exit /b 0\r\n").unwrap();
        std::fs::write(second.join("plain"), "").unwrap();
        let path = std::env::join_paths([&first, &second]).unwrap();
        let ext = OsStr::new(".COM;.EXE;.BAT;.CMD");

        let found = resolve_in("rigsemshim", Some(&path), Some(ext)).expect("shim");
        assert!(same(&found, &second.join("rigsemshim.cmd").to_string_lossy()));
        assert!(resolve_in("rigsemshim.cmd", Some(&path), Some(ext)).is_some());
        // Extensionless files on PATH are not programs.
        assert!(resolve_in("plain", Some(&path), Some(ext)).is_none());
        // Explicit locations are used as given, with PATHEXT added when needed.
        let explicit = second.join("rigsemshim");
        assert!(resolve_in(&explicit.to_string_lossy(), None, Some(ext)).is_some());
        assert!(resolve_in("missing-program-xyz", Some(&path), Some(ext)).is_none());

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn location_detection() {
        assert!(has_location(r"C:\x\y.exe"));
        assert!(has_location("C:y"));
        assert!(has_location("./x"));
        assert!(!has_location("cargo"));
        assert!(resolve_in("", None, None).is_none());
    }
}
