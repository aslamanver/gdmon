//! The Drive folder tree, saved so that the next start only has to ask what has
//! changed since. If anything about it is in doubt, it is not used.

use crate::drive::Meta;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::io::{BufWriter, Error, Result, Write};
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

const VERSION: u64 = 1;
/// Seconds after the last full reading until everything is read again.
pub const LONGEST: u64 = 24 * 60 * 60;

pub struct Listing {
    pub nodes: BTreeMap<String, Meta>,
    /// Position in the change feed; what came before is in the nodes.
    pub cursor: String,
    /// When the whole folder was last read, in seconds since 1970.
    pub read_at: u64,
}

type Row = (String, String, String, Option<String>, u64, Vec<String>);

pub fn now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |t| t.as_secs())
}

/// Adds up all that passes through.
struct Summed<W>(W, Sha256);

impl<W: Write> Write for Summed<W> {
    fn write(&mut self, bytes: &[u8]) -> Result<usize> {
        let n = self.0.write(bytes)?;
        self.1.update(&bytes[..n]);
        Ok(n)
    }
    fn flush(&mut self) -> Result<()> {
        self.0.flush()
    }
}

/// Replace the file as a whole, or leave the old one as it was.
pub fn save(path: &Path, root: &str, cursor: &str, read_at: u64, nodes: &BTreeMap<String, Meta>) -> Result<()> {
    let folder = path.parent().ok_or_else(|| Error::other("no folder"))?;
    let mut file = tempfile::Builder::new().prefix(".drive-cache-").tempfile_in(folder)?; // only for this user
    let mut out = BufWriter::with_capacity(1 << 16, Summed(file.as_file_mut(), Sha256::new()));
    let head = json!({ "version": VERSION, "root": root, "cursor": cursor, "read_at": read_at, "count": nodes.len() });
    writeln!(out, "{head}")?;
    for m in nodes.values() {
        serde_json::to_writer(&mut out, &(&m.id, &m.name, &m.mime, &m.md5, m.size, &m.parents))?;
        out.write_all(b"\n")?;
    }
    let Summed(rest, sum) = out.into_inner().map_err(|e| e.into_error())?;
    write!(rest, "{:x}", sum.finalize())?;
    file.persist(path).map_err(|e| e.error)?;
    Ok(())
}

/// The saved tree of this Drive folder, if it is whole and not too old.
pub fn load(path: &Path, root: &str) -> Option<Listing> {
    let text = std::fs::read_to_string(path).ok()?;
    let (body, sum) = text.split_at(text.rfind('\n')? + 1);
    if format!("{:x}", Sha256::digest(body)) != sum {
        return None;
    }
    let mut lines = body.lines();
    let head: Value = serde_json::from_str(lines.next()?).ok()?;
    let read_at = head["read_at"].as_u64()?;
    if head["version"] != VERSION || head["root"] != root || now().checked_sub(read_at)? > LONGEST {
        return None;
    }
    let mut nodes = BTreeMap::new();
    for line in lines {
        let (id, name, mime, md5, size, parents): Row = serde_json::from_str(line).ok()?;
        nodes.insert(id.clone(), Meta { id, name, mime, md5, size, parents, trashed: false });
    }
    (head["count"] == nodes.len()).then_some(())?;
    Some(Listing { nodes, cursor: head["cursor"].as_str()?.into(), read_at })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn nodes() -> BTreeMap<String, Meta> {
        let names = ["plain.txt", "two\nlines", "quote\" and \\", "größe 日本 🎉", "", "\u{2028}\r"];
        names.iter().enumerate().map(|(i, name)| {
            let meta = Meta {
                id: format!("id{i}"), name: name.to_string(), mime: "text/plain".into(), md5: (i % 2 == 0).then(|| "ab".into()),
                size: u64::MAX - i as u64, parents: vec!["ROOT".into(); i % 3], trashed: false,
            };
            (meta.id.clone(), meta)
        }).collect()
    }

    #[test]
    fn what_was_saved_comes_back() {
        let home = tempfile::tempdir().unwrap();
        let path = home.path().join("list");
        for nodes in [nodes(), BTreeMap::new()] {
            save(&path, "ROOT", "42", now(), &nodes).unwrap();
            let l = load(&path, "ROOT").unwrap();
            assert_eq!((l.nodes, l.cursor.as_str()), (nodes, "42"));
        }
        assert_eq!(std::fs::read_dir(home.path()).unwrap().count(), 1, "nothing else is left");
    }

    #[test]
    fn any_damage_is_noticed() {
        let home = tempfile::tempdir().unwrap();
        let path = home.path().join("list");
        save(&path, "ROOT", "42", now(), &nodes()).unwrap();
        let whole = std::fs::read(&path).unwrap();
        for at in 0..whole.len() {
            let mut bytes = whole.clone();
            bytes[at] ^= 1;
            std::fs::write(&path, &bytes).unwrap();
            assert!(load(&path, "ROOT").is_none(), "byte {at}");
            std::fs::write(&path, &whole[..at]).unwrap();
            assert!(load(&path, "ROOT").is_none(), "cut off at {at}");
        }
    }
}
