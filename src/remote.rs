//! A copy of the Drive folder tree, kept current from the change feed.

use crate::drive::{Changes, Drive, Meta, Update};
use crate::error::{check_stop, Error, Result};
use crate::listing;
use crate::local::md5_of;
use crate::paths::{ignored, join, key_of, Entries, Entry, Kind};
use crate::system;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};
use tempfile::NamedTempFile;

/// How long it takes to read a page of the change feed, which holds up to 50 changes.
const PAGE: Duration = Duration::from_millis(700);
/// How long it takes to list a folder that is within others, if many are listed at once.
const LIST: Duration = Duration::from_millis(7);
/// How many missing files to ask about at the same time.
const LOOK_AT_ONCE: usize = 32;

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

/// One item to delete. The checks and requests run on a thread of their own.
pub struct Deletion {
    pub key: String,
    pub entry: Entry,
    pub side: Side,
}

pub enum Side {
    /// Put it in the trash, unless there is something at this path again.
    Drive { path: PathBuf, known: Option<Meta> },
    /// Find out whether this Drive file is really in the trash.
    Local { id: String },
}

impl Deletion {
    /// Do what has to be done on Drive. For a local item: why it is gone there.
    pub fn run(&self, drive: &dyn Drive) -> Checked<Option<Gone>> {
        let entry = &self.entry;
        match &self.side {
            Side::Local { id } => Ok(Some(gone(drive, id, &Mutex::default())?)),
            Side::Drive { path, known } => {
                expect(drive, &entry.id, known.as_ref())?;
                if entry.kind == Kind::Dir && !drive.children(&entry.id, None)?.is_empty() {
                    return Err(Error::item("folder kept: it still contains Drive items that are not synced").into());
                }
                // Others may take a while before it is this one's turn.
                if path.symlink_metadata().is_ok() {
                    return Err(Error::changed("it is back in the local folder").into());
                }
                drive.update(&entry.id, Update { trash: true, ..Update::default() })?;
                Ok(None)
            }
        }
    }
}

/// A folder to put in the trash with everything in it, in one request.
pub struct Tree {
    pub key: String,
    pub entry: Entry,
    /// Where it was in the local folder.
    pub path: PathBuf,
    known: Option<Meta>,
    /// Everything in it, at any depth.
    inside: HashMap<String, Meta>,
}

impl Tree {
    /// Returns false, having done nothing, if the folder now holds anything but these
    /// IDs, or if its contents are not exactly as we know them. All of that is asked
    /// anew here, right before.
    pub fn run(&self, drive: &dyn Drive, parallel: usize, ids: &HashSet<String>) -> Checked<bool> {
        expect(drive, &self.entry.id, self.known.as_ref())?;
        let live = subtree(drive, parallel, &self.entry.id)?;
        let same = |now: &Meta, known: &Meta| (&now.name, &now.parents, &now.md5) == (&known.name, &known.parents, &known.md5);
        let as_known = |(id, now): (&String, &Meta)| ids.contains(id) && self.inside.get(id).is_some_and(|known| same(now, known));
        if live.len() != self.inside.len() || !live.iter().all(as_known) {
            return Ok(false);
        }
        // Others may have taken a while before it was this one's turn.
        if self.path.symlink_metadata().is_ok() {
            return Err(Error::changed("the local folder is back").into());
        }
        check_stop()?;
        drive.update(&self.entry.id, Update { trash: true, ..Update::default() })?;
        Ok(true)
    }
}

/// Why this item is no longer in the tree. `folders` holds what is known by now about
/// whether folders are in the trash, so that each is asked about only once.
fn gone(drive: &dyn Drive, id: &str, folders: &Mutex<HashMap<String, bool>>) -> Result<Gone> {
    let Some(mut meta) = drive.get(id)? else { return Ok(Gone::Missing) };
    // Drive marks what is in a trashed folder a little later than the folder itself.
    let mut above = Vec::new();
    let trashed = loop {
        if meta.trashed {
            break true;
        }
        let Some(parent) = meta.parents.pop().filter(|_| above.len() < 100) else { break false };
        let known = folders.lock().unwrap().get(&parent).copied();
        if let Some(known) = known {
            break known;
        }
        let folder = drive.get(&parent)?;
        above.push(parent);
        match folder {
            Some(folder) => meta = folder,
            None => break false,
        }
    };
    if !above.is_empty() {
        folders.lock().unwrap().extend(above.into_iter().map(|id| (id, trashed)));
    }
    Ok(if trashed { Gone::Trashed } else { Gone::Elsewhere })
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
                Ok(Done::Created(create(drive, |id| drive.create_folder(id, &name, &parent))?))
            }
            Job::Upload { path, name, parent, fresh, existing: None } => {
                if !fresh {
                    expect_free(drive, &parent, &name)?;
                }
                Ok(Done::Uploaded(create(drive, |id| drive.create_file(id, &path, &name, &parent))?))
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

/// Create something. If the reply is lost, Drive may have created it all the same, or
/// may still be about to. The same ID is used again, so there is never a second one.
fn create(drive: &dyn Drive, make: impl Fn(&str) -> Result<Meta>) -> Result<Meta> {
    let id = drive.new_id()?;
    let made = |error: Error| match drive.get(&id)? {
        Some(meta) if !meta.trashed => Ok(meta),
        _ => Err(error),
    };
    match make(&id) {
        Err(error @ Error::Temporary(_)) => made(error).or_else(|error| match error {
            Error::Temporary(_) => make(&id).or_else(|error| match error {
                Error::Http(409, _) => made(error), // it was there in the meantime
                other => Err(other),
            }),
            other => Err(other),
        }),
        // A large file: its last piece had arrived.
        Err(error @ Error::Http(409, _)) => made(error),
        other => other,
    }
}

/// Ask Drive about many things, several at the same time. After an error, start no
/// more, but return what was learned until then.
fn at_once<T: Sync, A: Send>(most: usize, items: &[T], ask: impl Fn(&T) -> Result<A> + Sync) -> (Vec<A>, Result<()>) {
    let (queue, results) = (Mutex::new(items.iter()), Mutex::new((Vec::new(), Ok(()))));
    let work = || loop {
        let Some(item) = queue.lock().unwrap().next() else { return };
        let answer = check_stop().and_then(|_| ask(item));
        let mut results = results.lock().unwrap();
        match answer {
            Ok(answer) => results.0.push(answer),
            Err(error) if results.1.is_ok() => results.1 = Err(error),
            Err(_) => {}
        }
        if results.1.is_err() {
            return;
        }
    };
    std::thread::scope(|scope| {
        for _ in 1..most.min(items.len()) {
            scope.spawn(work);
        }
        work();
    });
    results.into_inner().unwrap()
}

/// News from Drive that is not used yet.
struct Reading {
    /// Pages of the change feed, one after another.
    pages: Vec<Changes>,
    /// Where the feed goes on.
    cursor: String,
    /// How many pages we had to wait for.
    waited: usize,
    /// Read the whole folder, however little has changed.
    all: bool,
    /// The whole folder, as it was before these pages.
    listed: Option<Listed>,
}

struct Listed {
    nodes: BTreeMap<String, Meta>,
    read_at: u64,
    took: Duration,
}

impl Reading {
    /// Read one page. Returns whether there are more.
    fn page(&mut self, drive: &dyn Drive) -> Result<bool> {
        let page = drive.changes(&self.cursor)?;
        self.waited += 1;
        self.cursor.clone_from(&page.cursor);
        let more = page.more;
        self.pages.push(page);
        Ok(more)
    }

    /// Read on to the end: a page may be out of date by now, but then the newer
    /// state follows later in the feed. `follow`: also after reading the whole
    /// folder, because that took a while. But not for long: while Drive reports a large
    /// deletion there is always more, and what was read is of use now.
    fn go_on(&mut self, drive: &dyn Drive, root: &str, parallel: usize, most: usize, follow: bool) -> Result<()> {
        let mut followed = 0;
        loop {
            check_stop()?;
            // Drive reports every item of a trashed folder, a few at a time.
            // Listing the folder again is quicker than reading them all.
            if self.listed.is_none() && (self.all || self.waited >= most) {
                let (begun, read_at) = (Instant::now(), listing::now());
                check_root(drive, root)?;
                self.cursor = drive.start_cursor()?;
                self.pages.clear();
                self.listed = Some(Listed { nodes: subtree(drive, parallel, root)?, read_at, took: begun.elapsed() });
                if !follow {
                    return Ok(());
                }
            }
            if self.listed.is_some() {
                if followed == most {
                    return Ok(());
                }
                followed += 1;
            }
            if !self.page(drive)? {
                return Ok(());
            }
        }
    }
}

fn check_root(drive: &dyn Drive, id: &str) -> Result<()> {
    match drive.get(id)? {
        Some(root) if !root.trashed && root.is_folder() => Ok(()),
        _ => Err(Error::fatal("The Drive folder is missing, in the trash, or not a folder.\nRun gdmon --setup to choose another one.")),
    }
}

/// Everything below a folder, read level by level.
fn subtree(drive: &dyn Drive, parallel: usize, folder: &str) -> Result<BTreeMap<String, Meta>> {
    let mut found = BTreeMap::new();
    let mut level = vec![folder.to_string()];
    while !level.is_empty() {
        let mut next = Vec::new();
        // Children of many folders, several requests at a time.
        let batches: Vec<&[String]> = level.chunks(BATCH).collect();
        let (children, outcome) = at_once(parallel, &batches, |batch| drive.children_of(batch));
        outcome?;
        for meta in children.into_iter().flatten() {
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

pub struct Remote {
    pub drive: Arc<dyn Drive>,
    pub root_id: String,
    nodes: BTreeMap<String, Meta>,
    /// Pages of the change feed to read, one after another, before listing the
    /// folder again instead. None: as many as are quicker than that.
    pub longest_feed: Option<usize>,
    /// How long it takes to list the whole folder.
    listing: Duration,
    /// Pages of the change feed that were read during transfers, not yet used.
    ahead: Vec<Changes>,
    /// How many requests to send at the same time while listing folders.
    pub parallel: usize,
    /// How long to rely on the change feed alone after a full scan.
    rescan_after: Duration,
    /// Change feed position and time of the last full scan.
    position: Option<(String, Instant)>,
    /// When the whole folder was last read, in seconds since 1970.
    read_at: u64,
    /// Where to save the tree for the next start.
    file: Option<PathBuf>,
    /// The tree comes from the last run and was not brought up to date yet.
    restored: bool,
    gone: HashMap<String, Gone>,
    /// Read long lists of changes in the background, instead of waiting for them.
    pub background: bool,
    /// That, and when it began.
    reading: Option<(Instant, JoinHandle<Result<Reading>>)>,
    /// What we changed, or asked about, since Drive was last read.
    touched: HashSet<String>,
    /// Folders that we created in this pass.
    pub fresh: HashSet<String>,
    /// Spelling of items that cannot be synced, for messages.
    pub names: HashMap<String, String>,
}

impl Remote {
    pub fn new(drive: Arc<dyn Drive>, root_id: &str) -> Self {
        Remote {
            drive, root_id: root_id.into(), nodes: BTreeMap::new(), parallel: 1,
            rescan_after: RESCAN, position: None, read_at: 0, file: None, restored: false,
            gone: HashMap::new(), longest_feed: None, listing: Duration::ZERO, ahead: Vec::new(), background: false, reading: None, touched: HashSet::new(), fresh: HashSet::new(), names: HashMap::new(),
        }
    }

    /// Start from the tree that the last run saved here, if it can be used. Save it
    /// here again from now on, unless this is only a preview.
    pub fn remember(&mut self, path: PathBuf, save: bool) {
        if let Some(saved) = listing::load(&path, &self.root_id) {
            (self.nodes, self.read_at, self.restored) = (saved.nodes, saved.read_at, true);
            self.position = Some((saved.cursor, Instant::now()));
            let folders = self.nodes.values().filter(|meta| meta.is_folder()).count();
            self.listing = Duration::from_secs(1) + LIST * folders as u32;
        }
        self.file = save.then_some(path);
    }

    /// Save the tree for the next start. That is only quicker, so if it cannot be
    /// saved, go on without.
    pub fn save(&self) {
        if let (Some(file), Some((cursor, _))) = (&self.file, &self.position) {
            let _ = listing::save(file, &self.root_id, cursor, self.read_at, &self.nodes);
        }
    }

    /// Forget the tree, so that the next refresh reads all of it again.
    pub fn invalidate(&mut self) {
        (self.position, self.reading) = (None, None);
        self.ahead.clear();
        self.touched.clear();
    }

    /// How many pages of the change feed to read before listing the folder instead. Drive
    /// reports every item of a trashed folder, for minutes, so that costs up to half
    /// as much time as the list itself.
    fn longest(&self) -> usize {
        self.longest_feed.unwrap_or_else(|| ((self.listing / 2).as_millis() / PAGE.as_millis()).clamp(3, 30) as usize)
    }

    /// Everything below a folder.
    fn subtree(&self, folder: &str) -> Result<BTreeMap<String, Meta>> {
        subtree(&*self.drive, self.parallel, folder)
    }

    /// Catch up with Drive. Returns whether anything of ours may have changed,
    /// which includes every periodic full rescan. If there is much to read and that
    /// may happen in the background, it returns false until all of it has arrived.
    pub fn refresh(&mut self) -> Result<bool> {
        if std::mem::take(&mut self.restored) {
            check_root(&*self.drive, &self.root_id)?;
            return match self.catch_up(false) {
                // Drive no longer knows the position in its change feed.
                Err(Error::Http(..)) => {
                    self.invalidate();
                    self.catch_up(false)
                }
                other => other,
            }.map(|_| true);
        }
        self.catch_up(self.background)
    }

    fn catch_up(&mut self, background: bool) -> Result<bool> {
        if let Some((begun, reading)) = self.reading.take() {
            if !reading.is_finished() {
                self.reading = Some((begun, reading));
                return Ok(false);
            }
            let read = reading.join().unwrap_or_else(|_| Err(Error::fatal("internal error while reading Drive")))?;
            return self.adopt(read);
        }
        let ahead = std::mem::take(&mut self.ahead);
        let (cursor, all) = match &self.position {
            Some((cursor, at)) => (ahead.last().map_or(cursor, |page| &page.cursor).clone(), at.elapsed() >= self.rescan_after),
            None => (String::new(), true),
        };
        let mut read = Reading { pages: ahead, cursor, waited: 0, all, listed: None };
        let (drive, id, parallel, most) = (self.drive.clone(), self.root_id.clone(), self.parallel, self.longest());
        if !background || self.position.is_none() {
            read.go_on(&*drive, &id, parallel, most, false)?;
            return self.adopt(read);
        }
        if !read.all && !read.page(&*drive)? {
            return self.adopt(read); // nothing much happened, as nearly always
        }
        let work = move || read.go_on(&*drive, &id, parallel, most, true).map(|_| read);
        self.reading = Some((Instant::now(), std::thread::spawn(work)));
        Ok(false)
    }

    /// Use what was read. It may be older than what we did ourselves in the meantime.
    fn adopt(&mut self, read: Reading) -> Result<bool> {
        let mut touched = std::mem::take(&mut self.touched);
        if read.listed.is_none() {
            let told: HashSet<&String> = read.pages.iter().flat_map(|p| &p.items).map(|(id, _)| id).collect();
            touched.retain(|id| told.contains(id));
        }
        let ours: Vec<(String, Option<Meta>)> = touched.into_iter().map(|id| (id.clone(), self.known(&id))).collect();
        let mut changed = read.all;
        let mut scanned = self.position.take().map_or_else(Instant::now, |(_, at)| at);
        let before = read.listed.map(|listed| {
            // A large tree takes long to read, so do that less often.
            self.rescan_after = RESCAN.max(listed.took * 20);
            self.listing = listed.took;
            (scanned, self.read_at) = (Instant::now(), listed.read_at);
            self.gone.clear();
            std::mem::replace(&mut self.nodes, listed.nodes)
        });
        for (id, meta) in read.pages.into_iter().flat_map(|page| page.items) {
            changed |= self.absorb(&id, meta)? && before.is_none();
        }
        let doubts: Vec<String> = ours.into_iter().filter(|(id, ours)| self.nodes.get(id) != ours.as_ref()).map(|(id, _)| id).collect();
        self.settle(&doubts)?;
        changed |= before.as_ref().is_some_and(|before| *before != self.nodes);
        self.position = Some((read.cursor, scanned));
        if before.is_some() {
            self.save();
        }
        Ok(changed)
    }

    /// Ask Drive how these items are now.
    fn settle(&mut self, ids: &[String]) -> Result<()> {
        let (mut left, outcome) = at_once(self.parallel.min(LOOK_AT_ONCE), ids, |id| Ok((id.clone(), self.drive.get(id)?)));
        outcome?;
        // Folders before what is in them, or their contents would not count as ours.
        loop {
            let known = |id: &String| *id == self.root_id || self.nodes.contains_key(id);
            let (ready, later): (Vec<_>, Vec<_>) = left.into_iter()
                .partition(|(_, meta)| meta.as_ref().is_none_or(|m| m.trashed || m.parents.iter().any(known)));
            let done = ready.is_empty();
            for (id, meta) in if done { &later } else { &ready } {
                self.absorb(id, meta.clone())?;
            }
            if done {
                return Ok(());
            }
            left = later;
        }
    }

    /// How long Drive is being read in the background, if it is.
    pub fn reading(&self) -> Option<Duration> {
        self.reading.as_ref().map(|(begun, _)| begun.elapsed())
    }

    /// Whether something was read in the background that can be used now.
    pub fn has_read(&self) -> bool {
        self.reading.as_ref().is_some_and(|(_, reading)| reading.is_finished())
    }

    /// Whether the next refresh takes long.
    pub fn must_list(&self) -> bool {
        self.position.is_none()
    }

    /// Where to go on reading the change feed, unless that happens already.
    pub fn next_page(&self) -> Option<String> {
        if self.reading.is_some() {
            return None;
        }
        let read = self.ahead.last().map(|page| &page.cursor);
        read.or(self.position.as_ref().map(|(cursor, _)| cursor)).cloned()
    }

    /// Keep pages that were read during transfers for the next refresh.
    pub fn read_ahead(&mut self, pages: Vec<Changes>) {
        self.ahead.extend(pages);
    }

    /// Record the latest known metadata for one file. Returns whether this is
    /// news; Drive also reports our own changes and files outside the folder.
    pub fn absorb(&mut self, id: &str, meta: Option<Meta>) -> Result<bool> {
        let awaited = self.gone.remove(id).is_some();
        if id == self.root_id {
            return check_root(&*self.drive, &self.root_id).map(|_| false);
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
                self.touched.insert(id.clone());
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
                } else if system::bad_name(name) {
                    hold("Windows does not allow this name; rename it on Drive".into());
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
    pub fn why_gone(&mut self, id: &str) -> Result<Gone> {
        if let Some(known) = self.gone.get(id) {
            return Ok(*known);
        }
        let why = gone(&*self.drive, id, &Mutex::default())?;
        self.gone.insert(id.into(), why);
        Ok(why)
    }

    /// Whether we know why this file is no longer in the tree.
    pub fn knows_gone(&self, id: &str) -> bool {
        self.gone.contains_key(id)
    }

    /// Ask why many files are no longer in the tree, for `why_gone`.
    pub fn look_up_gone(&mut self, ids: &[&str]) -> Result<()> {
        let folders = Mutex::default();
        let (found, outcome) = at_once(self.parallel.min(LOOK_AT_ONCE), ids, |id| Ok((id.to_string(), gone(&*self.drive, id, &folders)?)));
        self.gone.extend(found);
        outcome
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
        self.touched.insert(meta.id.clone());
        self.nodes.insert(meta.id.clone(), meta.clone());
        meta
    }

    pub fn mkdir(&mut self, name: &str, parent: &str) -> Result<Meta> {
        self.expect_free(parent, name)?;
        let meta = create(&*self.drive, |id| self.drive.create_folder(id, name, parent))?;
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

    /// Folders that hold, at any depth, something not among these IDs. They
    /// must not be put in the trash as a whole.
    pub fn mixed_folders(&self, ids: &HashSet<String>) -> HashSet<String> {
        let mut mixed = HashSet::new();
        for meta in self.nodes.values().filter(|m| !ids.contains(&m.id) || m.parents.len() != 1) {
            let mut above: Vec<&String> = meta.parents.iter().collect();
            while let Some(id) = above.pop() {
                if mixed.insert(id.clone()) {
                    above.extend(self.nodes.get(id).into_iter().flat_map(|m| &m.parents));
                }
            }
        }
        mixed
    }

    /// Folders to put in the trash with everything in them, as we know them now.
    pub fn trees(&self, folders: Vec<(String, Entry, PathBuf)>) -> Vec<Tree> {
        let mut by_parent: HashMap<&str, Vec<&Meta>> = HashMap::new();
        for meta in self.nodes.values() {
            for parent in &meta.parents {
                by_parent.entry(parent).or_default().push(meta);
            }
        }
        folders.into_iter().map(|(key, entry, path)| {
            let (mut inside, mut queue) = (HashMap::new(), vec![entry.id.as_str()]);
            while let Some(folder) = queue.pop() {
                for meta in by_parent.get(folder).into_iter().flatten() {
                    if inside.insert(meta.id.clone(), (*meta).clone()).is_none() {
                        queue.push(&meta.id);
                    }
                }
            }
            let known = self.known(&entry.id);
            Tree { key, entry, path, known, inside }
        }).collect()
    }

    /// This folder was put in the trash with everything in it.
    pub fn tree_trashed(&mut self, tree: &Tree) {
        self.trashed(&tree.entry.id);
        for id in tree.inside.keys() {
            self.nodes.remove(id);
        }
    }

    /// This item was put in the trash.
    pub fn trashed(&mut self, id: &str) {
        self.touched.insert(id.into());
        self.nodes.remove(id);
    }

    /// This is why a file is no longer in the tree.
    pub fn learn_gone(&mut self, id: &str, why: Gone) {
        self.gone.insert(id.into(), why);
    }
}
