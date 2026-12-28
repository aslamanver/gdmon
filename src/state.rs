//! What both sides last agreed on. Shares its format with gdrive_sync.py.

use crate::error::Result;
use crate::paths::{key_of, keys_under, rekey, Entries, Entry, Kind};
use rusqlite::{params, Connection, OpenFlags};
use sha2::{Digest, Sha256};
use std::path::Path;
use std::time::{Duration, Instant};

/// Longest time that finished work may wait to be written.
const BURST: Duration = Duration::from_millis(250);

pub struct State {
    /// None during a preview: changes then stay in memory.
    conn: Option<Connection>,
    /// When the open transaction began.
    begun: Option<Instant>,
    pub entries: Entries,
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

impl State {
    pub fn open(path: &Path, writable: bool) -> Result<Self> {
        if writable {
            let conn = Connection::open(path)?;
            conn.execute(
                "CREATE TABLE IF NOT EXISTS baseline(\
                 key TEXT PRIMARY KEY, rel TEXT, kind TEXT, md5 TEXT, id TEXT, ino TEXT)", [])?;
            let entries = load(&conn)?;
            return Ok(State { conn: Some(conn), begun: None, entries });
        }
        let entries = if path.exists() {
            load(&Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?)?
        } else {
            Entries::new()
        };
        Ok(State { conn: None, begun: None, entries })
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
/// This equals what gdrive_sync.py computes, so that both programs share the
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
    #[test]
    fn identity_matches_python() {
        // hashlib.sha256(json.dumps([root, folder, user]).encode()).hexdigest()[:24]
        assert_eq!(super::python_json("/a \"é😀\\\u{7f}"), r#""/a \"\u00e9\ud83d\ude00\\\u007f""#);
        assert_eq!(super::identity("/tmp/caf\u{e9}", "F", "1"), "96c195cb32c683096f78ef01");
    }
}
