//! What differs between operating systems. The rest of the program is the same everywhere.

#[cfg(unix)]
mod unix;
#[cfg(unix)]
pub use unix::*;
#[cfg(windows)]
mod windows;
#[cfg(windows)]
pub use windows::*;

/// Tells one state of a file from another: disk, number on that disk, size, and when the
/// contents and anything else about it were changed last.
pub type Stamp = (u64, u64, u64, i64, i64, i64, i64);

/// Do something with a file that another program may be using at this moment. Windows
/// refuses that, so it tries again for a third of a second; elsewhere once is enough.
pub fn patiently<T>(mut act: impl FnMut() -> std::io::Result<T>) -> std::io::Result<T> {
    let mut wait = 10;
    loop {
        match act() {
            Err(e) if in_use(&e) && wait <= 160 => std::thread::sleep(std::time::Duration::from_millis(wait)),
            other => return other,
        }
        wait *= 2;
    }
}

/// Put a finished file in its place, instead of the one that may be there. Without `replace`
/// that one stays, and the result is false. If it fails, the unfinished one is removed.
pub fn put(file: tempfile::NamedTempFile, path: &std::path::Path, replace: bool) -> std::io::Result<bool> {
    let mut file = Some(file);
    let done = patiently(|| {
        let file_now = file.take().expect("kept below");
        let done = if replace { file_now.persist(path) } else { file_now.persist_noclobber(path) };
        done.map(drop).map_err(|e| {
            file = Some(e.file);
            e.error
        })
    });
    match done {
        Err(e) if !replace && e.kind() == std::io::ErrorKind::AlreadyExists => Ok(false),
        other => other.map(|()| true),
    }
}

/// Why Windows cannot have a file with this name, although other systems can.
pub fn refused_by_windows(name: &str) -> bool {
    let first = name.split('.').next().unwrap_or(name).trim_end_matches(' ').to_ascii_uppercase();
    let device = matches!(first.as_str(), "CON" | "PRN" | "AUX" | "NUL")
        || first.strip_prefix("COM").or(first.strip_prefix("LPT")).is_some_and(|n| matches!(n, "0" | "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "¹" | "²" | "³"));
    device || name.ends_with(['.', ' ']) || name.contains(|c: char| c < ' ' || matches!(c, '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*'))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_that_windows_refuses() {
        for name in ["a:b.txt", "what?", "a|b", "\"x\"", "a\\b", "a*", "<a>", "tab\there", "end.", "end ", "CON", "con.txt", "Aux", "nul.tar.gz", "COM1", "lpt9.log", "COM²"] {
            assert!(refused_by_windows(name), "{name}");
        }
        for name in ["a.txt", ".env", "console", "COM", "COM10", "com1x", "aux-in", "a b", " a", "a..b", "é", "日本", "a'b", "a&b"] {
            assert!(!refused_by_windows(name), "{name}");
        }
    }

    #[test]
    fn programs_that_have_ended() {
        assert!(!has_ended(std::process::id()));
        let mut other = std::process::Command::new(if cfg!(windows) { "hostname" } else { "true" })
            .stdout(std::process::Stdio::null()).spawn().unwrap();
        other.wait().unwrap();
        let id = other.id();
        drop(other);
        assert!(has_ended(id));
    }
}
