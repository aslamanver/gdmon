//! A copy of the Drive folder tree, kept current from the change feed.

use crate::drive::{Drive, Meta, Update};
use crate::error::{check_stop, Error, Result};
use crate::local::md5_of;
use crate::paths::{ignored, join, key_of, Entries, Entry, Kind};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tempfile::NamedTempFile;

const RESCAN: Duration = Duration::from_secs(600);
/// Folders to list with one request.
const BATCH: usize = 40;

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Gone {
    /// Drive positively says it is in the trash.
    Trashed,
    /// It exists, but outside the synced folder.
    Elsewhere,
    /// Permanently deleted, or no longer shared with us.
    Missing,
}

#[derive(Default)]
pub struct View {
    pub entries: Entries,
    pub held: BTreeMap<String, String>,
    pub skipped: BTreeSet<String>,
}

/// Why a step was not taken, and what was learned about Drive on the way.
pub struct Refusal {
    error: Error,
    news: Option<(String, Option<Meta>)>,
}

impl From<Error> for Refusal {
    fn from(error: Error) -> Self {
        Refusal { error, news: None }
    }
}

impl From<std::io::Error> for Refusal {
    fn from(error: std::io::Error) -> Self {
        Error::from(error).into()
    }
}

pub type Checked<T> = std::result::Result<T, Refusal>;

fn refuse<T>(reason: &str, id: &str, now: Option<Meta>) -> Checked<T> {
    Err(Refusal { error: Error::changed(reason), news: Some((id.into(), now)) })
}

/// Fail unless the Drive item is still as we know it.
fn expect(drive: &dyn Drive, id: &str, known: Option<&Meta>) -> Checked<Meta> {
    match (drive.get(id)?, known) {
        (Some(now), Some(known)) if !now.trashed
            && (&now.name, &now.parents, &now.md5) == (&known.name, &known.parents, &known.md5) => Ok(now),
        (now, _) => refuse("Drive item changed", id, now),
    }
}

/// Fail unless the folder is live and has nothing with this name.
fn expect_free(drive: &dyn Drive, parent: &str, name: &str) -> Checked<()> {
    let folder = drive.get(parent)?;
    if !folder.as_ref().is_some_and(|f| !f.trashed) {
        return refuse("Drive folder is no longer there", parent, folder);
    }
    match drive.children(parent, Some(name))?.into_iter().find(|m| key_of(&m.name) == key_of(name)) {
        Some(meta) => refuse("Drive item appeared", &meta.id.clone(), Some(meta)),
        None => Ok(()),
    }
}

/// The part of a transfer that runs on its own thread: only network requests
/// and temporary files. Results are recorded by the main thread.
pub enum Job {
    /// `fresh` means that we created the parent in this pass, so it is known
    /// to exist and to hold nothing but what we put there.
    CreateFolder { name: String, parent: String, fresh: bool },
    Upload { path: PathBuf, name: String, parent: String, fresh: bool, existing: Option<(String, Option<Meta>)> },
    Download { entry: Entry, rel: String, file: NamedTempFile },
}

pub enum Done {
    Created(Meta),
    Uploaded(Meta),
    Downloaded { rel: String, file: NamedTempFile },
}

impl Job {
    pub fn run(self, drive: &dyn Drive) -> Checked<Done> {
        match self {
            Job::Upload { path, existing: Some((id, known)), .. } => {
                expect(drive, &id, known.as_ref())?;
                Ok(Done::Uploaded(drive.update_content(&id, &path)?))
            }
            Job::CreateFolder { name, parent, fresh } => {
                if !fresh {
                    expect_free(drive, &parent, &name)?;
                }
                Ok(Done::Created(drive.create_folder(&name, &parent)?))
            }
            Job::Upload { path, name, parent, fresh, existing: None } => {
                if !fresh {
                    expect_free(drive, &parent, &name)?;
                }
                Ok(Done::Uploaded(drive.create_file(&path, &name, &parent)?))
            }
            Job::Download { entry, rel, mut file } => {
                if entry.size > 0 {
                    drive.download(&entry.id, file.as_file_mut())?;
                }
                if md5_of(file.path())? != entry.md5 {
                    return refuse("Drive file changed during download", &entry.id, drive.get(&entry.id)?);
                }
                Ok(Done::Downloaded { rel, file })
            }
        }
    }
}

pub struct Remote {
    pub drive: Arc<dyn Drive>,
    pub root_id: String,
    nodes: BTreeMap<String, Meta>,
    /// How many requests to send at the same time while listing folders.
    pub parallel: usize,
    /// How long to rely on the change feed alone after a full scan.
    rescan_after: Duration,
    /// Change feed position and time of the last full scan.
    position: Option<(String, Instant)>,
    gone: HashMap<String, Gone>,
    /// Folders that we created in this pass.
    pub fresh: HashSet<String>,
    /// Spelling of items that cannot be synced, for messages.
    pub names: HashMap<String, String>,
}

impl Remote {
    pub fn new(drive: Arc<dyn Drive>, root_id: &str) -> Self {
        Remote {
            drive, root_id: root_id.into(), nodes: BTreeMap::new(), parallel: 1,
            rescan_after: RESCAN, position: None,
            gone: HashMap::new(), fresh: HashSet::new(), names: HashMap::new(),
        }
    }

    /// Forget the tree, so that the next refresh reads all of it again.
    pub fn invalidate(&mut self) {
        self.position = None;
    }

    /// Everything below a folder, read level by level.
    fn subtree(&self, folder: &str) -> Result<BTreeMap<String, Meta>> {
        let mut found = BTreeMap::new();
        let mut level = vec![folder.to_string()];
        while !level.is_empty() {
            let mut next = Vec::new();
            for meta in self.children_of(&level)? {
                if !found.contains_key(&meta.id) {
                    if meta.is_folder() {
                        next.push(meta.id.clone());
                    }
                    found.insert(meta.id.clone(), meta);
                }
            }
            level = next;
        }
        Ok(found)
    }

    /// Children of many folders, several requests at a time.
    fn children_of(&self, folders: &[String]) -> Result<Vec<Meta>> {
        let (batches, results) = (Mutex::new(folders.chunks(BATCH)), Mutex::new(Ok(Vec::new())));
        let work = || loop {
            let Some(batch) = batches.lock().unwrap().next() else { return };
            let answer = check_stop().and_then(|_| self.drive.children_of(batch));
            let mut results = results.lock().unwrap();
            match (answer, results.as_mut()) {
                (Ok(answer), Ok(all)) => all.extend(answer),
                (Err(error), Ok(_)) => *results = Err(error),
                (_, Err(_)) => {}
            }
            if results.is_err() {
                return;
            }
        };
        std::thread::scope(|scope| {
            for _ in 1..self.parallel.min(folders.len().div_ceil(BATCH)) {
                scope.spawn(work);
            }
            work();
        });
        results.into_inner().unwrap()
    }

    fn check_root(&self) -> Result<()> {
        match self.drive.get(&self.root_id)? {
            Some(root) if !root.trashed && root.is_folder() => Ok(()),
            _ => Err(Error::fatal("The Drive folder is missing, in the trash, or not a folder")),
        }
    }

    /// Catch up with Drive. Returns whether anything of ours may have changed,
    /// which includes every periodic full rescan.
    pub fn refresh(&mut self) -> Result<bool> {
        let Some((mut cursor, scanned)) = self.position.clone().filter(|(_, at)| at.elapsed() < self.rescan_after) else {
            let begun = Instant::now();
            self.check_root()?;
            let cursor = self.drive.start_cursor()?;
            self.nodes = self.subtree(&self.root_id)?;
            self.position = Some((cursor, Instant::now()));
            // A large tree takes long to read, so do that less often.
            self.rescan_after = RESCAN.max(begun.elapsed() * 20);
            self.gone.clear();
            return Ok(true);
        };
        let mut changed = false;
        loop {
            let page = self.drive.changes(&cursor)?;
            for (id, meta) in page.items {
                changed |= self.absorb(&id, meta)?;
            }
            cursor = page.cursor;
            self.position = Some((cursor.clone(), scanned));
            if !page.more {
                return Ok(changed);
            }
        }
    }

    /// Record the latest known metadata for one file. Returns whether this is
    /// news; Drive also reports our own changes and files outside the folder.
    pub fn absorb(&mut self, id: &str, meta: Option<Meta>) -> Result<bool> {
        let awaited = self.gone.remove(id).is_some();
        if id == self.root_id {
            return self.check_root().map(|_| false);
        }
        let before = self.nodes.get(id).cloned();
        match meta {
            Some(meta) if !meta.trashed
                && meta.parents.iter().any(|p| *p == self.root_id || self.nodes.contains_key(p)) =>
            {
                if meta.is_folder() && !self.nodes.contains_key(id) {
                    // Moved in or restored: its contents are not in the change feed.
                    let inside = self.subtree(id)?;
                    self.nodes.extend(inside);
                }
                self.nodes.insert(id.into(), meta);
            }
            _ => {
                self.nodes.remove(id);
            }
        }
        Ok(awaited || self.nodes.get(id) != before.as_ref())
    }

    /// Record what was learned from a step that was refused.
    pub fn learn<T>(&mut self, outcome: Checked<T>) -> Result<T> {
        outcome.or_else(|refusal| {
            if let Some((id, meta)) = refusal.news {
                self.absorb(&id, meta)?;
            }
            Err(refusal.error)
        })
    }

    /// The metadata as we know it, for checking that nothing changed since.
    pub fn known(&self, id: &str) -> Option<Meta> {
        self.nodes.get(id).cloned()
    }

    pub fn view(&mut self, patterns: &[String]) -> View {
        self.names.clear();
        let mut by_parent: HashMap<&str, Vec<&Meta>> = HashMap::new();
        for meta in self.nodes.values() {
            for parent in &meta.parents {
                by_parent.entry(parent).or_default().push(meta);
            }
        }
        let mut view = View::default();
        let mut queue = VecDeque::from([(self.root_id.as_str(), String::new(), String::new())]);
        while let Some((folder, prefix, key_prefix)) = queue.pop_front() {
            let mut groups: BTreeMap<String, Vec<&Meta>> = BTreeMap::new();
            for meta in by_parent.get(folder).into_iter().flatten() {
                let key = join(&key_prefix, &key_of(&meta.name));
                if ignored(&key, patterns) {
                    view.skipped.insert(join(&prefix, &meta.name));
                } else {
                    groups.entry(key).or_default().push(meta);
                }
            }
            for (key, group) in groups {
                let meta = group[0];
                let (rel, name) = (join(&prefix, &meta.name), meta.name.as_str());
                let mut hold = |reason: String| {
                    self.names.insert(key.clone(), rel.clone());
                    view.held.insert(key.clone(), reason);
                };
                if group.len() > 1 {
                    hold(format!("Drive has {} items with this name; rename one", group.len()));
                } else if matches!(name, "" | "." | "..") || name.contains(['/', '\0']) {
                    hold("this Drive name cannot be used as a local filename".into());
                } else if meta.is_folder() {
                    queue.push_back((&meta.id, rel.clone(), key.clone()));
                    view.entries.insert(key, Entry { id: meta.id.clone(), ..Entry::dir(rel) });
                } else if let Some(md5) = meta.md5.as_ref().filter(|_| !meta.mime.starts_with("application/vnd.google-apps.")) {
                    view.entries.insert(key, Entry { id: meta.id.clone(), size: meta.size, ..Entry::file(rel, md5) });
                } else {
                    hold("Google Docs, Sheets and shortcuts cannot be synced".into());
                }
            }
        }
        view
    }

    /// Ask Drive why a file is no longer in the tree.
    pub fn why_gone(&mut self, id: &str, fresh: bool) -> Result<Gone> {
        if let Some(known) = self.gone.get(id).filter(|_| !fresh) {
            return Ok(*known);
        }
        let why = match self.drive.get(id)? {
            None => Gone::Missing,
            Some(meta) if meta.trashed => Gone::Trashed,
            Some(_) => Gone::Elsewhere,
        };
        self.gone.insert(id.into(), why);
        Ok(why)
    }

    fn expect(&mut self, entry: &Entry) -> Result<Meta> {
        let outcome = expect(&*self.drive, &entry.id, self.nodes.get(&entry.id));
        self.learn(outcome)
    }

    fn expect_free(&mut self, parent: &str, name: &str) -> Result<()> {
        let outcome = expect_free(&*self.drive, parent, name);
        self.learn(outcome)
    }

    pub fn store(&mut self, meta: Meta) -> Meta {
        self.nodes.insert(meta.id.clone(), meta.clone());
        meta
    }

    pub fn mkdir(&mut self, name: &str, parent: &str) -> Result<Meta> {
        self.expect_free(parent, name)?;
        let meta = self.drive.create_folder(name, parent)?;
        Ok(self.store(meta))
    }

    pub fn rename(&mut self, entry: &Entry, name: &str, parent: &str) -> Result<()> {
        let now = self.expect(entry)?;
        let stays = now.parents.iter().any(|p| p == parent);
        if !stays || key_of(&now.name) != key_of(name) {
            self.expect_free(parent, name)?;
        }
        let old = now.parents.join(",");
        let meta = self.drive.update(&entry.id, Update {
            name: Some(name),
            add_parent: (!stays).then_some(parent),
            remove_parents: (!stays && !old.is_empty()).then_some(old.as_str()),
            ..Update::default()
        })?;
        self.store(meta);
        Ok(())
    }

    pub fn trash(&mut self, entry: &Entry) -> Result<()> {
        self.expect(entry)?;
        if entry.kind == Kind::Dir && !self.drive.children(&entry.id, None)?.is_empty() {
            return Err(Error::item("folder kept: it still contains Drive items that are not synced"));
        }
        self.drive.update(&entry.id, Update { trash: true, ..Update::default() })?;
        self.nodes.remove(&entry.id);
        Ok(())
    }
}
