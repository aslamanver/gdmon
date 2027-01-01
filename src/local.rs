//! The local side: scanning, and careful changes to files.

use crate::error::{check_stop, Error, Result};
use crate::paths::{hex, ignored, join, key_of, name_of, parent_of, random_hex, temp_name, Entries, Entry, Kind};
use std::cell::RefCell;
use chrono::{Local as Clock, NaiveDateTime};
use md5::{Digest, Md5};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use crate::system::{self, patiently, place, stamp, Stamp};
use std::fs::{self, File, Metadata};
use std::io::{ErrorKind, Read};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, SystemTime};
use tempfile::NamedTempFile;

/// Most threads used for reading files; more would only hog the computer.
const READERS: usize = 4;

pub fn md5_of(path: &Path) -> Result<String> {
    thread_local!(static BUFFER: RefCell<Vec<u8>> = RefCell::new(vec![0; 1 << 16]));
    BUFFER.with_borrow_mut(|buffer| {
        let (mut file, mut hash) = (File::open(path)?, Md5::new());
        loop {
            check_stop()?;
            match file.read(buffer)? {
                0 => return Ok(hex(&hash.finalize())),
                n => hash.update(&buffer[..n]),
            }
        }
    })
}

/// Read a file that must not change meanwhile.
fn md5_steady(path: &Path, before: Stamp) -> Result<String> {
    let value = md5_of(path)?;
    if stamp(path, &fs::symlink_metadata(path)?)? != before {
        return Err(Error::changed("file is still being written"));
    }
    Ok(value)
}

/// Drive has nothing like them, and a copy of what they point to would come back
/// as a normal file.
pub const SYMLINK: &str = "symlinks are not synced";

fn special(meta: &Metadata) -> Error {
    Error::item(if meta.file_type().is_symlink() { SYMLINK } else { "special files are not synced" })
}

#[derive(Default)]
pub struct Scan {
    pub entries: Entries,
    /// Items that cannot be synced, and why.
    pub held: BTreeMap<String, String>,
    /// Files still being written.
    pub busy: BTreeSet<String>,
    pub skipped: BTreeSet<String>,
}

pub struct Local {
    pub root: PathBuf,
    recovery: PathBuf,
    pub settle: Duration,
    /// Remove unfinished downloads of a program that was killed.
    pub tidy: bool,
    identity: (u64, u64),
    hashes: HashMap<Stamp, String>,
    /// Spelling of items that cannot be synced, for messages.
    pub names: HashMap<String, String>,
}

impl Local {
    pub fn new(root: &Path, recovery: &Path, settle: Duration) -> Result<Self> {
        let now = stamp(root, &fs::metadata(root)?)?;
        Ok(Local {
            root: root.into(), recovery: recovery.into(), settle, tidy: false, identity: (now.0, now.1),
            hashes: HashMap::new(), names: HashMap::new(),
        })
    }

    /// Return a path inside the root, refusing to pass through symlinks.
    pub fn path(&self, rel: &str) -> Result<PathBuf> {
        let mut walk = self.root.clone();
        for part in parent_of(rel).split('/').filter(|p| !p.is_empty()) {
            walk.push(part);
            if !walk.symlink_metadata().is_ok_and(|m| m.is_dir()) {
                return Err(Error::item(format!("local folder is unavailable: {}", parent_of(rel))));
            }
        }
        Ok(place(&self.root, rel))
    }

    fn md5(&mut self, path: &Path, stamp: Stamp) -> Result<String> {
        if let Some(known) = self.hashes.get(&stamp) {
            return Ok(known.clone());
        }
        let value = md5_steady(path, stamp)?;
        self.hashes.insert(stamp, value.clone());
        Ok(value)
    }

    /// Return the current entry at rel, if any.
    pub fn look(&mut self, rel: &str) -> Result<Option<Entry>> {
        let path = self.path(rel)?;
        let meta = match path.symlink_metadata() {
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
            other => other?,
        };
        if !meta.is_dir() && !meta.is_file() {
            return Err(special(&meta));
        }
        let stamp = stamp(&path, &meta)?;
        if meta.is_dir() {
            return Ok(Some(Entry { ino: system::folder_id(&path, stamp.1), ..Entry::dir(rel) }));
        }
        let md5 = self.md5(&path, stamp)?;
        Ok(Some(Entry { ino: stamp.1, size: stamp.2, ..Entry::file(rel, md5) }))
    }

    /// Was this file changed so recently that it may still be being written?
    pub fn is_fresh(&self, rel: &str) -> bool {
        let changed = place(&self.root, rel).metadata().and_then(|m| m.modified());
        changed.is_ok_and(|t| t.elapsed().is_ok_and(|age| age < self.settle))
    }

    pub fn scan(&mut self, patterns: &[String]) -> Result<Scan> {
        let meta = self.root.symlink_metadata()
            .map_err(|e| Error::fatal(format!("Local folder is unavailable: {e}")))?;
        let now = stamp(&self.root, &meta)?;
        if (now.0, now.1) != self.identity {
            return Err(Error::fatal("The local folder was replaced while syncing; stopping to be safe"));
        }
        self.names.clear();
        let (mut scan, mut unread) = (Scan::default(), Vec::new());
        // Keep only the checksums of files that still exist.
        let known = std::mem::take(&mut self.hashes);
        let walked = self.visit("", "", patterns, &known, &mut scan, &mut unread);
        if walked.is_err() {
            self.hashes = known;
            return walked.map(|_| scan);
        }
        drop(known);
        for ((key, stamp), answer) in unread.iter().zip(self.read_all(&scan.entries, &unread)) {
            match answer {
                Ok(md5) => {
                    scan.entries.get_mut(key).unwrap().md5.clone_from(&md5);
                    self.hashes.insert(*stamp, md5);
                }
                Err(error) => {
                    let entry = scan.entries.remove(key).unwrap();
                    self.unusable(key, &entry.rel, error, &mut scan)?;
                }
            }
        }
        Ok(scan)
    }

    /// Read new and changed files, a few at a time.
    fn read_all(&self, entries: &Entries, unread: &[(String, Stamp)]) -> Vec<Result<String>> {
        let read = |(key, stamp): &(String, Stamp)| md5_steady(&place(&self.root, &entries[key].rel), *stamp);
        let threads = std::thread::available_parallelism().map_or(1, usize::from).min(READERS).min(unread.len() / 8);
        if threads < 2 {
            return unread.iter().map(read).collect();
        }
        let (next, done) = (Mutex::new(unread.iter().enumerate()), Mutex::new(Vec::with_capacity(unread.len())));
        std::thread::scope(|scope| {
            for _ in 0..threads {
                scope.spawn(|| loop {
                    let Some((at, item)) = next.lock().unwrap().next() else { return };
                    let answer = read(item);
                    done.lock().unwrap().push((at, answer));
                });
            }
        });
        let mut done = done.into_inner().unwrap();
        done.sort_unstable_by_key(|(at, _)| *at);
        done.into_iter().map(|(_, answer)| answer).collect()
    }

    /// Record why an item cannot be used in this pass.
    fn unusable(&mut self, key: &str, rel: &str, error: Error, scan: &mut Scan) -> Result<()> {
        let reason = match error {
            Error::Stopped => return Err(Error::Stopped),
            Error::Changed(_) => {
                scan.busy.insert(key.into());
                return Ok(());
            }
            Error::Io(e) if e.kind() == ErrorKind::NotFound => return Ok(()),
            Error::Io(e) => format!("cannot read: {e}"),
            other => other.to_string(),
        };
        self.names.insert(key.into(), rel.into());
        scan.held.insert(key.into(), reason);
        Ok(())
    }

    fn visit(&mut self, prefix: &str, key_prefix: &str, patterns: &[String], known: &HashMap<Stamp, String>,
             scan: &mut Scan, unread: &mut Vec<(String, Stamp)>) -> Result<()> {
        check_stop()?;
        let folder = place(&self.root, prefix);
        let listing = fs::read_dir(&folder).and_then(|d| d.map(|e| e.map(|e| e.file_name())).collect());
        let mut names: Vec<std::ffi::OsString> = match listing {
            Ok(names) => names,
            Err(e) if prefix.is_empty() => {
                return Err(Error::fatal(format!("Cannot read the local folder: {e}")));
            }
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(()),
            Err(e) => {
                self.names.insert(key_prefix.into(), prefix.into());
                scan.held.insert(key_prefix.into(), format!("cannot read folder: {e}"));
                return Ok(());
            }
        };
        names.sort_unstable();
        for name in names {
            let Some(name) = name.to_str() else {
                let rel = join(prefix, &name.to_string_lossy());
                scan.held.insert(key_of(&rel), "the filename is not valid text".into());
                continue;
            };
            if let Some(left) = temp_name(name) {
                if left && self.tidy {
                    let _ = fs::remove_file(folder.join(name));
                }
                continue;
            }
            let key = join(key_prefix, &key_of(name));
            if ignored(&key, patterns) {
                scan.skipped.insert(join(prefix, name));
                continue;
            }
            let rel = join(prefix, name);
            if scan.entries.contains_key(&key) || scan.held.contains_key(&key) || scan.busy.contains(&key) {
                self.names.insert(key.clone(), rel);
                scan.held.insert(key, "local names differ only by letter case".into());
                continue;
            }
            let path = folder.join(name);
            // On Windows, all that is not in the listing has to be asked of the file itself.
            let (meta, stamp) = match path.symlink_metadata().and_then(|m| Ok((stamp(&path, &m)?, m))) {
                Ok((stamp, meta)) => (meta, stamp),
                Err(e) => {
                    self.unusable(&key, &rel, e.into(), scan)?;
                    continue;
                }
            };
            if meta.is_dir() {
                scan.entries.insert(key.clone(), Entry { ino: system::folder_id(&path, stamp.1), ..Entry::dir(rel.as_str()) });
                self.visit(&rel, &key, patterns, known, scan, unread)?;
            } else if !meta.is_file() {
                self.unusable(&key, &rel, special(&meta), scan)?;
            } else {
                let md5 = match known.get(&stamp) {
                    Some(md5) => {
                        self.hashes.insert(stamp, md5.clone());
                        md5.clone()
                    }
                    None if self.unsettled(&meta) => {
                        scan.busy.insert(key);
                        continue;
                    }
                    None => {
                        unread.push((key.clone(), stamp));
                        String::new()
                    }
                };
                scan.entries.insert(key, Entry { ino: stamp.1, size: stamp.2, ..Entry::file(rel, md5) });
            }
        }
        Ok(())
    }

    fn unsettled(&self, meta: &Metadata) -> bool {
        let age = meta.modified().ok().and_then(|t| SystemTime::now().duration_since(t).ok());
        age.is_some_and(|age| age < self.settle)
    }

    /// Fail unless rel still holds exactly what was planned for.
    pub fn expect(&mut self, entry: Option<&Entry>, rel: &str) -> Result<()> {
        if self.look(rel)?.as_ref().map(Entry::content) != entry.map(Entry::content) {
            return Err(Error::changed("local item changed"));
        }
        Ok(())
    }

    fn recovery_path(&self, rel: &str) -> Result<PathBuf> {
        let batch = format!("{}-{}", Clock::now().format("%Y%m%d-%H%M%S"), random_hex(4)?);
        let target = place(&self.recovery.join(batch), rel);
        system::private_folder(target.parent().unwrap())?;
        Ok(target)
    }

    /// Put a finished download in place, keeping a copy of the old file.
    pub fn replace_file(&mut self, rel: &str, download: NamedTempFile, old: Option<&Entry>) -> Result<Entry> {
        let path = self.path(rel)?;
        self.expect(old, rel)?;
        if old.is_some() {
            fs::copy(&path, self.recovery_path(rel)?)?;
        }
        system::permit(download.path(), old.map(|_| path.as_path()))?;
        let protected = old.and_then(|_| system::unprotect(&path));
        let done = system::put(download, &path, true);
        if let Some(as_before) = protected {
            let _ = fs::set_permissions(&path, as_before);
        }
        done?;
        self.look(rel)?.ok_or_else(|| Error::changed("local file disappeared"))
    }

    pub fn delete(&mut self, entry: &Entry) -> Result<()> {
        let path = self.path(&entry.rel)?;
        self.expect(Some(entry), &entry.rel)?;
        if entry.kind == Kind::File {
            let target = self.recovery_path(&entry.rel)?;
            return match patiently(|| fs::rename(&path, &target)) {
                Err(e) if e.kind() == ErrorKind::CrossesDevices => {
                    fs::copy(&path, &target)?;
                    Ok(fs::remove_file(&path)?)
                }
                other => Ok(other?),
            };
        }
        let names: Vec<_> = fs::read_dir(&path)?.map(|e| e.map(|e| e.file_name())).collect::<std::io::Result<_>>()?;
        if names.iter().any(|n| n != ".DS_Store") {
            return Err(Error::item("folder kept: it still contains local files that are not synced"));
        }
        for name in names {
            patiently(|| fs::remove_file(path.join(&name)))?;
        }
        Ok(patiently(|| fs::remove_dir(&path))?)
    }

    pub fn rename(&self, old_rel: &str, new_rel: &str) -> Result<()> {
        let (source, target) = (self.path(old_rel)?, self.path(new_rel)?);
        let which = |path: &Path| path.symlink_metadata().and_then(|m| stamp(path, &m)).map(|s| (s.0, s.1));
        let from = which(&source)?;
        // On a case-insensitive disk the "other" name can be the same file.
        if which(&target).is_ok_and(|to| to != from) {
            return Err(Error::changed("local destination appeared"));
        }
        Ok(patiently(|| fs::rename(&source, &target))?)
    }

    pub fn mkdir(&mut self, rel: &str) -> Result<Entry> {
        match fs::create_dir(self.path(rel)?) {
            Err(e) if e.kind() == ErrorKind::AlreadyExists => return Err(Error::changed("local item appeared")),
            other => other?,
        }
        self.look(rel)?.ok_or_else(|| Error::changed("local folder disappeared"))
    }

    /// Delete recovery copies older than this many days. 0 keeps them forever.
    pub fn clean_recovery(&self, days: u32) {
        let Ok(batches) = fs::read_dir(&self.recovery) else { return };
        for batch in batches.flatten().filter(|_| days > 0) {
            let name = batch.file_name();
            let made = name.to_str().and_then(|n| n.get(..15))
                .and_then(|n| NaiveDateTime::parse_from_str(n, "%Y%m%d-%H%M%S").ok());
            // Anything without our timestamp is not ours to delete.
            if made.is_some_and(|made| (Clock::now().naive_local() - made).num_days() >= i64::from(days)) {
                let _ = fs::remove_dir_all(batch.path());
            }
        }
    }
}

/// "notes.txt" -> "notes (local copy 2026-01-31 120000).txt"
pub fn copy_name(rel: &str, kind: Kind) -> String {
    let name = name_of(rel);
    let dot = if kind == Kind::File { name.rfind('.').filter(|&i| i > 0) } else { None };
    let (stem, suffix) = name.split_at(dot.unwrap_or(name.len()));
    let time = Clock::now().format("%Y-%m-%d %H%M%S");
    join(parent_of(rel), &format!("{stem} (local copy {time}){suffix}"))
}
