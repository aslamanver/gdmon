//! Paths, entries and ignore patterns.

use crate::error::{Error, Result};
use crate::system::has_ended;
use std::collections::BTreeMap;
use std::path::Path;
use tempfile::NamedTempFile;
use unicode_normalization::UnicodeNormalization;

pub const TEMP_PREFIX: &str = ".gdmon-";

/// A file that is put in its place once it is complete. Its name tells which program
/// is writing it: ".gdmon-1234-aB3xYz".
pub fn temp_file(folder: &Path) -> std::io::Result<NamedTempFile> {
    tempfile::Builder::new().prefix(&format!("{TEMP_PREFIX}{}-", std::process::id())).tempfile_in(folder)
}

/// Whether this is the name of such a file, and whether its program has ended without
/// removing it, because it was killed or the computer was switched off.
pub fn temp_name(name: &str) -> Option<bool> {
    let (id, random) = name.strip_prefix(TEMP_PREFIX)?.split_once('-')?;
    let ours = !id.is_empty() && id.bytes().all(|b| b.is_ascii_digit())
        && random.len() == 6 && random.bytes().all(|b| b.is_ascii_alphanumeric());
    let id = id.parse::<u32>().ok().filter(|id| ours && (1..=i32::MAX as u32).contains(id))?;
    Some(has_ended(id))
}
pub const IGNORE_FILE: &str = ".driveignore";

/// Whether this file or folder, which may not exist yet, is or would be in that folder.
pub fn is_inside(path: &Path, folder: &Path) -> bool {
    path.starts_with(folder) || path.ancestors().find_map(|p| p.canonicalize().ok()).is_some_and(|p| p.starts_with(folder))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Kind {
    File,
    Dir,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Entry {
    /// Path as spelled on that side.
    pub rel: String,
    pub kind: Kind,
    /// Empty for folders.
    pub md5: String,
    /// Drive file ID (remote and baseline entries).
    pub id: String,
    /// Inode (local and baseline entries).
    pub ino: u64,
    pub size: u64,
}

impl Entry {
    pub fn dir(rel: impl Into<String>) -> Self {
        Entry { rel: rel.into(), kind: Kind::Dir, md5: String::new(), id: String::new(), ino: 0, size: 0 }
    }
    pub fn file(rel: impl Into<String>, md5: impl Into<String>) -> Self {
        Entry { kind: Kind::File, md5: md5.into(), ..Entry::dir(rel) }
    }
    pub fn content(&self) -> (Kind, &str) {
        (self.kind, &self.md5)
    }
}

/// Entries by path key.
pub type Entries = BTreeMap<String, Entry>;

/// Identify a path regardless of letter case or Unicode spelling.
pub fn key_of(rel: &str) -> String {
    if rel.is_ascii() {
        return rel.to_ascii_lowercase(); // the same result, much faster
    }
    let composed: String = rel.nfc().collect();
    caseless::default_case_fold_str(&composed).nfc().collect()
}

pub fn parent_of(path: &str) -> &str {
    path.rfind('/').map_or("", |i| &path[..i])
}

pub fn name_of(path: &str) -> &str {
    path.rfind('/').map_or(path, |i| &path[i + 1..])
}

/// Final name in one Unicode spelling, but with its letter case kept.
pub fn base_name(rel: &str) -> String {
    if rel.is_ascii() {
        return name_of(rel).into();
    }
    name_of(rel).nfc().collect()
}

pub fn join(parent: &str, name: &str) -> String {
    if parent.is_empty() { name.to_string() } else { format!("{parent}/{name}") }
}

pub fn ancestors(key: &str) -> impl Iterator<Item = &str> {
    std::iter::successors(Some(parent_of(key)), |k| Some(parent_of(k))).take_while(|k| !k.is_empty())
}

pub fn under(key: &str, top: &str) -> bool {
    key.strip_prefix(top).is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
}

pub fn depth(key: &str) -> usize {
    key.matches('/').count()
}

pub fn keys_under(entries: &Entries, top: &str) -> Vec<String> {
    // Keys below "a" lie between "a/" and "a0", because '0' follows '/'.
    let below = entries.range(format!("{top}/")..format!("{top}0"));
    entries.get_key_value(top).into_iter().chain(below).map(|(k, _)| k.clone()).collect()
}

/// Move an entry and everything below it to a new path.
pub fn rekey(entries: &mut Entries, old_key: &str, new_rel: &str) {
    let skip = depth(old_key) + 1;
    let moved: Vec<Entry> =
        keys_under(entries, old_key).iter().filter_map(|k| entries.remove(k)).collect();
    for mut e in moved {
        let rest: Vec<&str> = e.rel.split('/').skip(skip).collect();
        let rel = if rest.is_empty() { new_rel.to_string() } else { format!("{new_rel}/{}", rest.join("/")) };
        e.rel = rel;
        entries.insert(key_of(&e.rel), e);
    }
}

/// Move an entry and everything below it to another key. `rel` is its new path on
/// that side, or None if it stays where it is there.
pub fn shift(entries: &mut Entries, old_key: &str, new_key: &str, rel: Option<&str>) {
    let Some(top) = entries.get(old_key).map(|e| e.rel.clone()) else { return };
    let moved: Vec<(String, Entry)> =
        keys_under(entries, old_key).into_iter().filter_map(|k| entries.remove(&k).map(|e| (k, e))).collect();
    for (key, mut e) in moved {
        if let (Some(rel), Some(rest)) = (rel, e.rel.strip_prefix(&top)) {
            e.rel = format!("{rel}{rest}");
        }
        entries.insert(format!("{new_key}{}", &key[old_key.len()..]), e);
    }
}

/// Shell-style matching: `*`, `?`, `[abc]`, `[!abc]`. `*` also matches `/`.
pub fn glob(pattern: &str, text: &str) -> bool {
    if !pattern.contains(['*', '?', '[']) {
        return pattern == text;
    }
    if pattern.is_ascii() && text.is_ascii() {
        return glob_slice(pattern.as_bytes(), text.as_bytes());
    }
    glob_slice::<char>(&pattern.chars().collect::<Vec<_>>(), &text.chars().collect::<Vec<_>>())
}

fn glob_slice<T: Copy + PartialOrd + From<u8>>(p: &[T], t: &[T]) -> bool {
    let any = T::from(b'*');
    let (mut pi, mut ti) = (0, 0);
    let mut star: Option<(usize, usize)> = None;
    while ti < t.len() {
        if pi < p.len() && p[pi] == any {
            star = Some((pi, ti));
            pi += 1;
        } else if let Some(next) = match_one(p, pi, t[ti]) {
            pi = next;
            ti += 1;
        } else if let Some((sp, st)) = star {
            star = Some((sp, st + 1));
            pi = sp + 1;
            ti = st + 1;
        } else {
            return false;
        }
    }
    p[pi..].iter().all(|&c| c == any)
}

/// Match one character; return where the pattern continues.
fn match_one<T: Copy + PartialOrd + From<u8>>(p: &[T], at: usize, c: T) -> Option<usize> {
    let first = *p.get(at)?;
    if first == T::from(b'?') {
        return Some(at + 1);
    }
    if first != T::from(b'[') {
        return (first == c).then_some(at + 1);
    }
    let negate = p.get(at + 1) == Some(&T::from(b'!'));
    let start = at + 1 + negate as usize;
    let Some(len) = p.iter().skip(start + 1).position(|&x| x == T::from(b']')) else {
        return (first == c).then_some(at + 1); // no closing bracket: literal
    };
    let set = &p[start..start + 1 + len];
    let (mut i, mut found) = (0, false);
    while i < set.len() {
        if i + 2 < set.len() && set[i + 1] == T::from(b'-') {
            found |= set[i] <= c && c <= set[i + 2];
            i += 3;
        } else {
            found |= set[i] == c;
            i += 1;
        }
    }
    (found != negate).then_some(start + len + 2)
}

/// Is this path, given as a key, ignored? The last pattern that fits decides.
pub fn ignored(key: &str, patterns: &[String]) -> bool {
    let name = name_of(key);
    let fits = |p: &str| glob(p, name) || (name.len() < key.len() && glob(p, key));
    patterns.iter().rev().find_map(|p| match p.strip_prefix('!') {
        Some(p) => fits(p).then_some(false),
        None => fits(p).then_some(true),
    }).unwrap_or(false)
}

/// The text of the .driveignore file. None if there is no such file.
pub fn read_rules(root: &Path) -> Result<Option<String>> {
    let path = root.join(IGNORE_FILE);
    match path.symlink_metadata() {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Ok(meta) if !meta.is_file() => {
            return Err(Error::fatal(format!("{IGNORE_FILE} must be an ordinary file")));
        }
        _ => {}
    }
    match std::fs::read_to_string(&path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        text => text.map(Some).map_err(|e| Error::fatal(format!("Cannot read {IGNORE_FILE}: {e}"))),
    }
}

/// The patterns in a .driveignore file, one per line.
pub fn rules_in(text: &str) -> impl Iterator<Item = &str> {
    text.trim_start_matches('\u{feff}').lines().map(str::trim).filter(|line| !line.is_empty() && !line.starts_with('#'))
}

/// All patterns, the most important last: those of .driveignore, then `extra`, then our
/// own. Unfinished downloads must never be uploaded. The settings and the rules
/// belong to this computer: nobody who can write to the Drive folder may change
/// them, or secret files could be uploaded.
pub fn all_patterns(rules: &str, extra: &[String]) -> Vec<String> {
    let own = [format!("{TEMP_PREFIX}*"), crate::config::FILE.into(), IGNORE_FILE.into()];
    rules_in(rules).chain(extra.iter().chain(&own).map(String::as_str)).filter_map(|line| {
        let (not, name) = line.strip_prefix('!').map_or(("", line), |rest| ("!", rest));
        let name = name.trim().trim_matches('/');
        (!name.is_empty()).then(|| format!("{not}{}", key_of(name)))
    }).collect()
}

/// Random bytes, good enough for keys.
pub fn random<const N: usize>() -> Result<[u8; N]> {
    let mut buffer = [0u8; N];
    fill(&mut buffer)?;
    Ok(buffer)
}

/// Random hexadecimal text.
pub fn random_hex(bytes: usize) -> Result<String> {
    let mut buffer = vec![0u8; bytes];
    fill(&mut buffer)?;
    Ok(hex(&buffer))
}

fn fill(buffer: &mut [u8]) -> Result<()> {
    getrandom::fill(buffer).map_err(|e| Error::fatal(format!("no random data: {e}")))
}

pub fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn globbing() {
        for (p, t) in [("*.log", "a.log"), ("a*b*c", "a--b-b-c"), ("?x", "éx"), ("[a-c]1", "b1"), ("[!a]1", "b1"),
                       ("[]]", "]"), ("[x", "[x"), (".env.*", ".env.local"), ("*", ""), ("a/*", "a/b/c")] {
            assert!(glob(p, t), "{p} should match {t}");
        }
        for (p, t) in [("*.log", "a.logs"), ("[!a]1", "a1"), ("?", ""), (".env", ".envrc"), ("[a-c]1", "d1")] {
            assert!(!glob(p, t), "{p} should not match {t}");
        }
    }

    #[test]
    fn the_last_pattern_that_fits_decides() {
        let all = |rules: &str, extra: &[&str]| all_patterns(rules, &extra.iter().map(|p| p.to_string()).collect::<Vec<_>>());
        for (rules, extra, key, expected) in [
            ("node_modules\n", vec![], "a/node_modules", true),
            ("node_modules/\n", vec!["!node_modules"], "node_modules", false),
            ("node_modules", vec!["!Node_Modules/", "node_modules"], "node_modules", true),
            ("!a.log\n*.log", vec![], "a.log", true), ("*.log\n!a.log", vec![], "a.log", false), ("*.log\n!a.log", vec![], "b.log", true),
            ("# x\n!\n/", vec!["", "! "], "x", false), ("*\n!docs/a", vec![], "docs/a", false),
            ("!.drive\n!.driveignore", vec!["!.drive*", "!.gdmon-1"], ".drive", true),
            ("", vec!["!.drive*"], ".driveignore", true), ("", vec!["!.gdmon*"], "a/.gdmon-1", true),
        ] {
            assert_eq!(ignored(key, &all(rules, &extra)), expected, "{rules:?} {extra:?} {key}");
        }
    }

    #[test]
    fn finds_keys_below() {
        let m: Entries = ["a", "a-b", "a/x", "a/x/y", "a0", "ab", "b"].map(|k| (k.to_string(), Entry::dir(k))).into();
        assert_eq!(keys_under(&m, "a"), ["a", "a/x", "a/x/y"]);
        assert_eq!(keys_under(&m, "a/x"), ["a/x", "a/x/y"]);
        assert!(keys_under(&m, "c").is_empty());
    }

    #[test]
    fn keys() {
        assert_eq!(key_of("Src/Main.RS"), "src/main.rs");
        assert_eq!(key_of("Cafe\u{301}/STRASSE"), key_of("café/straße"));
        assert!(under("a/b", "a") && under("a", "a") && !under("ab", "a"));
        assert_eq!(ancestors("a/b/c").collect::<Vec<_>>(), ["a/b", "a"]);
    }

    #[test]
    fn rekeying_moves_the_subtree() {
        let mut m = Entries::new();
        for rel in ["D", "D/X", "D/X/y", "Dz"] {
            m.insert(key_of(rel), Entry::dir(rel));
        }
        rekey(&mut m, "d", "New/E");
        assert_eq!(m.values().map(|e| e.rel.as_str()).collect::<Vec<_>>(), ["Dz", "New/E", "New/E/X", "New/E/X/y"]);
    }
}
