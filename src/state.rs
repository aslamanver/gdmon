//! What both sides last agreed on. Shares its format with the earlier Python version.

use crate::config::Direction;
use crate::error::Result;
use crate::paths::{key_of, keys_under, rekey, Entries, Entry, Kind};
use crate::system::private;
use rusqlite::{params, Connection, OpenFlags};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::fs::File;
use std::io::{ErrorKind, Read, Seek, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// The file with the state.
pub const STATE: &str = "state.sqlite3";

/// Longest time that finished work may wait to be written.
const BURST: Duration = Duration::from_millis(250);

pub struct State {
    /// None during a preview: changes then stay in memory.
    conn: Option<Connection>,
    /// When the open transaction began.
    begun: Option<Instant>,
    pub entries: Entries,
    /// Which way the last sync went.
    pub direction: Direction,
    /// Drive IDs of what was left alone because of an earlier direction, or because of
    /// both, and is not changed now without asking.
    pub asked: HashMap<String, Direction>,
}

fn insert(conn: &Connection, key: &str, e: &Entry) -> rusqlite::Result<usize> {
    let kind = if e.kind == Kind::Dir { "dir" } else { "file" };
    conn.prepare_cached("INSERT OR REPLACE INTO baseline VALUES (?,?,?,?,?,?)")?
        .execute(params![key, e.rel, kind, e.md5, e.id, e.ino.to_string()])
}

fn load(conn: &Connection) -> rusqlite::Result<Entries> {
    let mut query = conn.prepare("SELECT key, rel, kind, md5, id, ino FROM baseline")?;
    let rows = query.query_map([], |row| {
        let kind = if row.get::<_, String>(2)? == "dir" { Kind::Dir } else { Kind::File };
        let ino = row.get::<_, String>(5)?.parse().unwrap_or(0);
        Ok((row.get(0)?, Entry { rel: row.get(1)?, kind, md5: row.get(3)?, id: row.get(4)?, ino, size: 0 }))
    })?;
    rows.collect()
}

/// The direction, stored under an empty ID, and what is to be asked about.
fn load_directions(conn: &Connection) -> rusqlite::Result<(Direction, HashMap<String, Direction>)> {
    let known = conn.prepare("SELECT 1 FROM sqlite_master WHERE name='directions'")?.exists([])?;
    if !known {
        return Ok(Default::default()); // from an earlier version
    }
    let mut query = conn.prepare("SELECT id, direction FROM directions")?;
    let rows = query.query_map([], |row| Ok((row.get(0)?, Direction::named(&row.get::<_, String>(1)?).unwrap_or_default())))?;
    let mut asked: HashMap<String, Direction> = rows.collect::<rusqlite::Result<_>>()?;
    Ok((asked.remove("").unwrap_or_default(), asked))
}

fn differs(last: &str, now: &str) -> bool {
    !last.is_empty() && last != now
}

/// Remembers what a local folder was last synced with, and keeps two programs from
/// syncing the same local folder.
pub struct Target {
    file: PathBuf,
}

impl Target {
    pub fn new(file: PathBuf) -> Target {
        Target { file }
    }

    /// Write down which folder this is, for `syncing`. The sync works without it too.
    pub fn name(&self, folder: &str) {
        let file = self.file.with_extension(FOLDER);
        if std::fs::read_to_string(&file).is_ok_and(|known| known == folder) {
            return;
        }
        if let Ok(mut file) = private(File::options().write(true).create(true).truncate(true)).open(file) {
            let _ = file.write_all(folder.as_bytes());
        }
    }

    /// Was it synced with something else the last time? What both sides had in common
    /// before that is out of date: files that are missing now were perhaps deleted
    /// for the sake of the other one, and must not be deleted here too.
    pub fn is_new(&self, identity: &str) -> bool {
        std::fs::read_to_string(&self.file).is_ok_and(|last| differs(&last, identity))
    }

    /// Start with this one, whose state is in this folder. None if another program syncs
    /// this local folder. The result must be kept until the end.
    pub fn begin(&self, identity: &str, state: &Path) -> Result<Option<File>> {
        let mut file = private(File::options().read(true).write(true).create(true).truncate(false)).open(&self.file)?;
        if file.try_lock().is_err() {
            return Ok(None);
        }
        // Through this file, because Windows lets nobody else read it now.
        let mut last = String::new();
        if file.read_to_string(&mut last).is_ok() && differs(&last, identity) {
            for name in [STATE, "state.sqlite3-journal"] {
                match std::fs::remove_file(state.join(name)) {
                    Err(e) if e.kind() != ErrorKind::NotFound => return Err(e.into()),
                    _ => {}
                }
            }
        }
        // Only now: if we are stopped before this, it is done again.
        file.set_len(0)?;
        file.rewind()?;
        file.write_all(identity.as_bytes())?;
        Ok(Some(file))
    }
}

/// The end of the name of the file that says which folder a `Target` is for.
const FOLDER: &str = "folder";

/// The local folders that are being synced right now, by any GDMon of this user. None
/// for one whose name is not known.
pub fn syncing(states: &Path) -> Result<Vec<Option<String>>> {
    let files = match std::fs::read_dir(states) {
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
        files => files?,
    };
    let mut found = Vec::new();
    for file in files {
        let path = file?.path();
        if path.extension().is_some_and(|end| end == "target") && File::options().write(true).open(&path)?.try_lock().is_err() {
            found.push(std::fs::read_to_string(path.with_extension(FOLDER)).ok().filter(|name| !name.is_empty()));
        }
    }
    found.sort();
    Ok(found)
}

impl State {
    pub fn open(path: &Path, writable: bool) -> Result<Self> {
        if writable {
            let conn = Connection::open(path)?;
            conn.execute(
                "CREATE TABLE IF NOT EXISTS baseline(\
                 key TEXT PRIMARY KEY, rel TEXT, kind TEXT, md5 TEXT, id TEXT, ino TEXT)", [])?;
            let (entries, (direction, asked)) = (load(&conn)?, load_directions(&conn)?);
            return Ok(State { conn: Some(conn), begun: None, entries, direction, asked });
        }
        let (entries, (direction, asked)) = if path.exists() {
            let conn = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
            (load(&conn)?, load_directions(&conn)?)
        } else {
            Default::default()
        };
        Ok(State { conn: None, begun: None, entries, direction, asked })
    }

    /// Record which way we sync now, and what to ask about, at the same time.
    pub fn set_direction(&mut self, direction: Direction, asked: HashMap<String, Direction>) -> Result<()> {
        if (direction, &asked) == (self.direction, &self.asked) {
            return Ok(());
        }
        (self.direction, self.asked) = (direction, asked);
        if let Some(conn) = &self.conn {
            conn.execute("CREATE TABLE IF NOT EXISTS directions(id TEXT PRIMARY KEY, direction TEXT)", [])?;
        }
        let rows: Vec<(String, Direction)> = std::iter::once((String::new(), direction))
            .chain(self.asked.iter().map(|(id, d)| (id.clone(), *d))).collect();
        self.write(|conn| {
            conn.execute("DELETE FROM directions", [])?;
            let mut query = conn.prepare_cached("INSERT INTO directions VALUES (?,?)")?;
            rows.iter().try_for_each(|(id, d)| query.execute(params![id, d.name()]).map(|_| ()))
        })?;
        self.flush()
    }

    /// Changes made in quick succession share a transaction, which is far
    /// cheaper than one each. Losing the last few in a crash is harmless: both
    /// sides then hold the same thing, which the next start simply notices.
    fn write(&mut self, work: impl FnOnce(&Connection) -> rusqlite::Result<()>) -> Result<()> {
        let Some(conn) = &self.conn else { return Ok(()) };
        if self.begun.is_none() {
            conn.execute_batch("BEGIN")?;
            self.begun = Some(Instant::now());
        }
        work(conn)?;
        if self.begun.is_some_and(|t| t.elapsed() > BURST) { self.flush() } else { Ok(()) }
    }

    /// Write everything to disk. Call before waiting for anything.
    pub fn flush(&mut self) -> Result<()> {
        if let (Some(conn), Some(_)) = (&self.conn, self.begun.take()) {
            conn.execute_batch("COMMIT")?;
        }
        Ok(())
    }

    pub fn put(&mut self, entry: Entry) -> Result<()> {
        let key = key_of(&entry.rel);
        self.write(|conn| insert(conn, &key, &entry).map(|_| ()))?;
        self.entries.insert(key, entry);
        Ok(())
    }

    pub fn forget(&mut self, key: &str) -> Result<()> {
        self.delete(&[key.to_string()])
    }

    pub fn forget_tree(&mut self, key: &str) -> Result<()> {
        self.delete(&keys_under(&self.entries, key))
    }

    fn delete(&mut self, keys: &[String]) -> Result<()> {
        self.write(|conn| remove(conn, keys))?;
        for key in keys {
            self.entries.remove(key);
        }
        Ok(())
    }

    pub fn rename(&mut self, old_key: &str, new_rel: &str) -> Result<()> {
        let old = keys_under(&self.entries, old_key);
        rekey(&mut self.entries, old_key, new_rel);
        let new: Vec<(String, Entry)> = keys_under(&self.entries, &key_of(new_rel)).into_iter()
            .map(|k| { let e = self.entries[&k].clone(); (k, e) }).collect();
        self.write(|conn| {
            remove(conn, &old)?;
            new.iter().try_for_each(|(key, entry)| insert(conn, key, entry).map(|_| ()))
        })
    }
}

impl Drop for State {
    fn drop(&mut self) {
        let _ = self.flush();
    }
}

fn remove(conn: &Connection, keys: &[String]) -> rusqlite::Result<()> {
    let mut query = conn.prepare_cached("DELETE FROM baseline WHERE key=?")?;
    keys.iter().try_for_each(|key| query.execute([key]).map(|_| ()))
}

/// Name of the state folder for one local folder, Drive folder and account.
///
/// This equals what the earlier Python version computes, so that both programs share the
/// saved state and the lock when given the same --state-dir.
pub fn identity(root: &str, folder_id: &str, user_id: &str) -> String {
    let json = format!("[{}, {}, {}]", python_json(root), python_json(folder_id), python_json(user_id));
    crate::paths::hex(&Sha256::digest(json.as_bytes()))[..24].to_string()
}

fn python_json(text: &str) -> String {
    let mut out = String::from("\"");
    for c in text.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\u{8}' => out.push_str("\\b"),
            '\u{c}' => out.push_str("\\f"),
            ' '..='~' => out.push(c),
            _ => c.encode_utf16(&mut [0; 2]).iter().for_each(|u| out.push_str(&format!("\\u{u:04x}"))),
        }
    }
    out + "\""
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn another_target_begins_anew() {
        let home = tempfile::tempdir().unwrap();
        let (target, state) = (Target::new(home.path().join("x.target")), home.path().join(STATE));
        for (identity, new) in [("a", false), ("a", false), ("b", true), ("a", true), ("a", false)] {
            std::fs::write(&state, "x").unwrap();
            assert_eq!(target.is_new(identity), new, "{identity}");
            let held = target.begin(identity, home.path()).unwrap().unwrap();
            assert_eq!(state.exists(), !new);
            assert!(!target.is_new(identity) && target.begin("c", home.path()).unwrap().is_none(), "one at a time");
            drop(held);
            assert!(!target.is_new(identity), "the one that was refused changed nothing");
        }
    }

    #[test]
    fn says_what_is_being_synced() {
        let home = tempfile::tempdir().unwrap();
        assert!(syncing(&home.path().join("none")).unwrap().is_empty());
        let targets = ["a", "b", "c"].map(|name| Target::new(home.path().join(format!("{name}.target"))));
        targets[0].name("/old name");
        targets[0].name("/one");
        targets[2].name("/three");
        let mut held: Vec<File> = targets.iter().map(|t| t.begin("x", home.path()).unwrap().unwrap()).collect();
        assert_eq!(syncing(home.path()).unwrap(), [None, Some("/one".into()), Some("/three".into())]);
        held.remove(0);
        assert_eq!(syncing(home.path()).unwrap(), [None, Some("/three".into())]);
        held.clear();
        assert!(syncing(home.path()).unwrap().is_empty());
    }

    #[test]
    fn identity_matches_python() {
        // hashlib.sha256(json.dumps([root, folder, user]).encode()).hexdigest()[:24]
        assert_eq!(super::python_json("/a \"é😀\\\u{7f}"), r#""/a \"\u00e9\ud83d\ude00\\\u007f""#);
        assert_eq!(super::identity("/tmp/caf\u{e9}", "F", "1"), "96c195cb32c683096f78ef01");
    }
}
