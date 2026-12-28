//! Deciding what to do, and doing it.

use crate::error::{check_stop, Error, Result};
use crate::local::{copy_name, Local};
use crate::paths::*;
use crate::remote::{Checked, Done, Gone, Job, Remote};
use crate::state::State;
use crate::watch::LocalChanges;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::io::ErrorKind;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::mpsc::{channel, Sender};
use std::sync::Mutex;
use std::time::{Duration, Instant};

const MAX_BACKOFF: Duration = Duration::from_secs(300);
/// Scan local files this often even if no change was reported.
const SAFETY_SCAN: Duration = Duration::from_secs(600);
/// Deletions this recent count towards the safety limit.
const RECENT: Duration = Duration::from_secs(60);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Action {
    Match,
    Forget,
    Upload,
    Download,
    MkdirRemote,
    MkdirLocal,
    DeleteLocal,
    DeleteRemote,
    /// Both sides changed; only the user can decide.
    Conflict,
    /// Gone from the Drive folder, but not in the trash.
    Missing,
    /// Inside a folder that is itself held up.
    Blocked,
    /// A deleted folder that still contains something of interest.
    Kept,
}
use Action::*;

impl Action {
    fn transfers(self) -> bool {
        matches!(self, Upload | Download | MkdirRemote | MkdirLocal)
    }
    fn deletes(self) -> bool {
        matches!(self, DeleteLocal | DeleteRemote)
    }
    fn stuck(self) -> bool {
        matches!(self, Conflict | Missing | Blocked)
    }
}

pub type Actions = BTreeMap<String, (Action, &'static str)>;
type Reasons = BTreeMap<String, String>;

/// What the baseline records about an item.
fn agreement<'a>(l: &'a Entry, r: &'a Entry) -> (&'a str, Kind, &'a str, &'a str, u64) {
    (&l.rel, r.kind, &r.md5, &r.id, l.ino)
}

/// Compare both sides with the baseline and return an action for each path.
///
/// Modification times are never compared: a side has changed only if it
/// differs from what both sides last agreed on.
pub fn plan(local: &Entries, remote: &Entries, base: &Entries, held: &Reasons, busy: &BTreeSet<String>,
            mut why_gone: impl FnMut(&str) -> Result<Gone>) -> Result<Actions> {
    let mut acts = Actions::new();
    let remote_ids: HashSet<&str> = remote.values().map(|e| e.id.as_str()).collect();
    let mut all: Vec<&String> = local.keys().chain(remote.keys()).chain(base.keys()).collect();
    all.sort_unstable();
    all.dedup();
    // An action depends only on that of the parent, which sorts before its children.
    for key in all {
        let kept_back = !held.is_empty() && (held.contains_key(key) || ancestors(key).any(|a| held.contains_key(a)));
        if kept_back || busy.contains(key) {
            continue;
        }
        if acts.get(parent_of(key)).is_some_and(|(a, _)| a.stuck()) {
            acts.insert(key.clone(), (Blocked, ""));
            continue;
        }
        let (l, r, b) = (local.get(key), remote.get(key), base.get(key));
        let same = |x: &Entry, y: Option<&Entry>| y.is_some_and(|y| x.content() == y.content());
        let (action, reason) = match (l, r, b) {
            // By far the most common case: nothing to do, nothing to record.
            (Some(l), Some(r), Some(b)) if agreement(l, r).eq(&agreement(b, b)) && r.content() == l.content() => continue,
            (Some(l), Some(r), _) if l.content() == r.content() => (Match, ""),
            (Some(l), Some(r), _) if l.kind != r.kind => (Conflict, "a file on one side and a folder on the other"),
            (Some(l), Some(_), b) if same(l, b) => (Download, ""),
            (Some(_), Some(r), b) if same(r, b) => (Upload, ""),
            (Some(_), Some(_), _) => (Conflict, "changed on both sides"),
            (Some(l), None, None) => (if l.kind == Kind::Dir { MkdirRemote } else { Upload }, ""),
            (None, Some(r), None) => (if r.kind == Kind::Dir { MkdirLocal } else { Download }, ""),
            (None, None, _) => (Forget, ""),
            (None, Some(r), b) if same(r, b) => (DeleteRemote, ""),
            (None, Some(_), Some(_)) => (Conflict, "deleted locally but changed on Drive"),
            (Some(l), None, Some(b)) => {
                // Still in the tree under another name counts as gone from here.
                let why = if remote_ids.contains(b.id.as_str()) { Gone::Trashed } else { why_gone(&b.id)? };
                match why {
                    Gone::Elsewhere => (Missing, "moved out of the Drive folder; local copy kept"),
                    Gone::Missing => (Missing, "no longer accessible on Drive; local copy kept"),
                    Gone::Trashed if !same(l, Some(b)) => (Conflict, "changed locally but deleted on Drive"),
                    Gone::Trashed => (DeleteLocal, ""),
                }
            }
        };
        acts.insert(key.clone(), (action, reason));
    }

    // A folder can only be deleted if everything inside it is going too.
    let (mut transfers, mut stuck) = (HashSet::<String>::new(), HashSet::<String>::new());
    let mark = |set: &mut HashSet<String>, key: &str| {
        // Once a folder is marked, so are the folders above it.
        for above in ancestors(key) {
            if set.contains(above) {
                break;
            }
            set.insert(above.into());
        }
    };
    for (key, (action, _)) in &acts {
        if action.transfers() {
            mark(&mut transfers, key);
        } else if action.stuck() {
            mark(&mut stuck, key);
        }
    }
    for key in held.keys().chain(busy) {
        mark(&mut stuck, key);
    }
    for (key, act) in acts.iter_mut().filter(|(_, (a, _))| a.deletes()) {
        if local.get(key).or(remote.get(key)).is_some_and(|e| e.kind == Kind::Dir) {
            if transfers.contains(key) {
                act.0 = if act.0 == DeleteLocal { MkdirRemote } else { MkdirLocal };
            } else if stuck.contains(key) {
                *act = (Kept, "deleted on one side, but it contains items that need attention");
            }
        }
    }
    Ok(acts)
}

/// How many deletions may happen without asking.
pub fn deletion_limit(tracked: usize) -> usize {
    (tracked / 5).clamp(1, 10)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Choice {
    Local,
    Remote,
    Both,
}

pub struct Options {
    pub apply: bool,
    pub delete: bool,
    pub ignore: Vec<String>,
    pub resolve: Vec<(String, Choice)>,
    /// How many files to transfer at the same time.
    pub parallel: usize,
    /// How long a file must be gone locally before that counts as a deletion.
    pub delete_wait: Duration,
    /// Asked with (deletions, tracked items) when over the safety limit.
    pub confirm: Box<dyn FnMut(usize, usize) -> bool>,
    pub out: Box<dyn FnMut(&str)>,
}

#[derive(Clone)]
struct Failure {
    retry: Instant,
    delay: Duration,
    message: String,
}

pub struct Sync {
    pub local: Local,
    pub remote: Remote,
    pub state: State,
    pub options: Options,
    pub resolve: BTreeMap<String, Choice>,
    l: Entries,
    r: Entries,
    held: Reasons,
    busy: BTreeSet<String>,
    failures: HashMap<String, Failure>,
    /// When each local deletion was first seen.
    pub missing: BTreeMap<String, Instant>,
    /// Times of recent deletions.
    recent: VecDeque<Instant>,
    declined: Option<BTreeSet<String>>,
    pub last_notes: Option<Reasons>,
    last_skipped: BTreeSet<String>,
    last_scan: Option<Instant>,
    /// How long to transfer before looking at both sides again, so that a large
    /// upload does not hold up everything else.
    pub slice: Duration,
    deadline: Option<Instant>,
    /// The last pass ended with transfers left to do.
    pub more: bool,
    /// Ignore patterns in force at the last scan.
    pub patterns: Vec<String>,
    /// Items that need attention, and items to look at again soon.
    pub problems: usize,
    pub waiting: usize,
}

// Each step runs for real with --apply; a preview only updates the models.
impl Sync {
    pub fn new(local: Local, mut remote: Remote, state: State, mut options: Options) -> Self {
        remote.parallel = options.parallel;
        let resolve = options.resolve.drain(..).map(|(p, c)| (key_of(p.trim_matches('/')), c)).collect();
        Sync {
            local, remote, state, options, resolve, l: Entries::new(), r: Entries::new(), held: Reasons::new(),
            busy: BTreeSet::new(), failures: HashMap::new(), missing: BTreeMap::new(), recent: VecDeque::new(),
            declined: None, last_notes: None, last_skipped: BTreeSet::new(),
            last_scan: None,
            slice: Duration::from_secs(30), deadline: None, more: false, patterns: Vec::new(), problems: 0, waiting: 0,
        }
    }

    pub fn out(&mut self, text: &str) {
        (self.options.out)(text);
    }

    fn say(&mut self, verb: &str, rel: &str) {
        let verb = if self.options.apply { verb.to_string() } else { format!("would {verb}") };
        self.out(&format!("{verb:<20} {rel}"));
    }

    fn remote_parent(&self, key: &str) -> Result<String> {
        match self.r.get(parent_of(key)) {
            _ if parent_of(key).is_empty() => Ok(self.remote.root_id.clone()),
            Some(parent) if parent.kind == Kind::Dir => Ok(parent.id.clone()),
            _ => Err(Error::item("its parent folder is not on Drive")),
        }
    }

    fn local_rel(&self, key: &str, name: &str) -> Result<String> {
        match self.l.get(parent_of(key)) {
            _ if parent_of(key).is_empty() => Ok(name.into()),
            Some(parent) if parent.kind == Kind::Dir => Ok(join(&parent.rel, name)),
            _ => Err(Error::item("its parent folder does not exist locally")),
        }
    }

    fn remote_rel(&self, key: &str, name: &str) -> String {
        join(self.r.get(parent_of(key)).map_or("", |p| &p.rel), name)
    }

    /// Record that both sides now hold the same thing.
    fn agree(&mut self, key: &str) -> Result<()> {
        let (l, r) = (&self.l[key], &self.r[key]);
        if self.state.entries.get(key).is_some_and(|b| agreement(b, b) == agreement(l, r)) {
            return Ok(());
        }
        let entry = Entry { rel: l.rel.clone(), ino: l.ino, size: 0, ..r.clone() };
        self.state.put(entry)
    }

    fn mkdir_remote(&mut self, key: &str) -> Result<()> {
        let rel = self.l[key].rel.clone();
        let name = base_name(&rel);
        let parent = self.remote_parent(key)?;
        let id = if self.options.apply { self.remote.mkdir(&name, &parent)?.id } else { format!("new:{key}") };
        self.r.insert(key.into(), Entry { id, ..Entry::dir(self.remote_rel(key, &name)) });
        self.agree(key)?;
        self.say("create on Drive", &format!("{rel}/"));
        Ok(())
    }

    fn mkdir_local(&mut self, key: &str) -> Result<()> {
        let rel = self.local_rel(key, &base_name(&self.r[key].rel))?;
        let entry = if self.options.apply { self.local.mkdir(&rel)? } else { Entry::dir(rel.clone()) };
        self.l.insert(key.into(), entry);
        self.agree(key)?;
        self.say("create locally", &format!("{rel}/"));
        Ok(())
    }

    /// Check a transfer and describe its network part.
    fn prepare(&mut self, key: &str, action: Action) -> Result<Job> {
        let (l, r) = (self.l.get(key).cloned(), self.r.get(key).cloned());
        match (action, l, r) {
            (MkdirRemote, Some(l), _) => {
                let parent = self.remote_parent(key)?;
                let fresh = self.remote.fresh.contains(&parent);
                Ok(Job::CreateFolder { name: base_name(&l.rel), parent, fresh })
            }
            (Upload, Some(l), r) => {
                let parent = self.remote_parent(key)?;
                let fresh = self.remote.fresh.contains(&parent);
                let path = self.local.path(&l.rel)?;
                self.local.expect(Some(&l), &l.rel)?;
                let existing = r.map(|r| (r.id.clone(), self.remote.known(&r.id)));
                Ok(Job::Upload { path, name: name_of(&l.rel).into(), parent, fresh, existing })
            }
            (Download, l, Some(entry)) => {
                let rel = l.map_or_else(|| self.local_rel(key, name_of(&entry.rel)), |l| Ok(l.rel))?;
                let path = self.local.path(&rel)?;
                let file = tempfile::Builder::new().prefix(TEMP_PREFIX).tempfile_in(path.parent().unwrap())?;
                Ok(Job::Download { entry, rel, file })
            }
            _ => Err(Error::changed("nothing left to transfer")),
        }
    }

    /// Record the result of a transfer.
    fn finish(&mut self, key: &str, outcome: Checked<Done>) -> Result<()> {
        match self.remote.learn(outcome)? {
            Done::Created(meta) => {
                let meta = self.remote.store(meta);
                self.remote.fresh.insert(meta.id.clone());
                self.r.insert(key.into(), Entry { id: meta.id, ..Entry::dir(self.remote_rel(key, &meta.name)) });
                self.agree(key)?;
                let rel = self.l[key].rel.clone();
                self.say("create on Drive", &format!("{rel}/"));
            }
            Done::Uploaded(meta) => {
                let meta = self.remote.store(meta);
                let md5 = meta.md5.ok_or_else(|| Error::changed("Drive has not processed the file yet"))?;
                let rel = self.l[key].rel.clone();
                // Agree on what Drive received. If the file was saved again in the
                // meantime, that shows up next time as an ordinary local change.
                let entry = Entry { id: meta.id, ..Entry::file(self.remote_rel(key, name_of(&rel)), md5) };
                self.r.insert(key.into(), entry);
                self.agree(key)?;
                self.say("upload", &rel);
            }
            Done::Downloaded { rel, file } => {
                let now = self.local.replace_file(&rel, file, self.l.get(key))?;
                self.l.insert(key.into(), now);
                self.agree(key)?;
                self.say("download", &rel);
            }
        }
        Ok(())
    }

    /// Transfer several files, or create several Drive folders, at once. Only
    /// the network part runs in parallel.
    ///
    /// After an error that affects everything no more transfers start, but
    /// those already under way are completed and recorded.
    fn transfer(&mut self, mut queue: VecDeque<(String, Action)>, notes: &mut Reasons) -> Result<()> {
        if !self.options.apply {
            for (key, action) in queue {
                if let Err(error) = self.preview_transfer(&key, action) {
                    self.note_failure(&key, error, notes)?;
                }
            }
            return Ok(());
        }
        let workers = self.options.parallel.clamp(1, queue.len().max(1));
        let (sender, results) = channel::<(String, Checked<Done>)>();
        let (jobs, waiting_jobs) = channel::<(String, Job)>();
        let (waiting_jobs, drive) = (Mutex::new(waiting_jobs), self.remote.drive.clone());
        let work = |sender: Sender<(String, Checked<Done>)>| loop {
            let next = waiting_jobs.lock().unwrap().recv();
            let Ok((key, job)) = next else { return };
            let outcome = catch_unwind(AssertUnwindSafe(|| job.run(&*drive)))
                .unwrap_or_else(|_| Err(Error::fatal("internal error during a transfer").into()));
            let _ = sender.send((key, outcome));
        };
        let (mut active, mut started, mut stop) = (0, false, None);
        std::thread::scope(|scope| {
            for _ in 0..workers {
                let (work, sender) = (&work, sender.clone());
                scope.spawn(move || work(sender));
            }
            let jobs = jobs; // dropped at the end, which sends the workers home
            loop {
                while stop.is_none() && active < workers {
                    let deadline = *self.deadline.get_or_insert_with(|| Instant::now() + self.slice);
                    if started && !queue.is_empty() && Instant::now() >= deadline {
                        self.more = true;
                        queue.clear();
                    }
                    let Some((key, action)) = queue.pop_front() else { break };
                    if let Some(message) = self.backing_off(&key) {
                        notes.insert(key, message);
                        continue;
                    }
                    let parent = parent_of(&key);
                    if action != Download && !parent.is_empty() && !self.r.contains_key(parent) {
                        continue; // its folder could not be created, which is already noted
                    }
                    match check_stop().and_then(|_| self.prepare(&key, action)) {
                        Ok(job) => {
                            jobs.send((key, job)).expect("workers wait for jobs");
                            (active, started) = (active + 1, true);
                        }
                        Err(error) => stop = self.note_failure(&key, error, notes).err(),
                    }
                }
                if active == 0 {
                    break;
                }
                let (key, outcome) = results.try_recv().or_else(|_| {
                    if let Err(error) = self.state.flush() {
                        stop.get_or_insert(error);
                    }
                    results.recv()
                }).expect("every transfer reports back");
                active -= 1;
                match self.finish(&key, outcome) {
                    Ok(()) => {
                        self.failures.remove(&key);
                    }
                    Err(error) => {
                        if let Err(error) = self.note_failure(&key, error, notes) {
                            stop.get_or_insert(error);
                        }
                    }
                }
            }
        });
        stop.map_or(Ok(()), Err)
    }

    fn preview_transfer(&mut self, key: &str, action: Action) -> Result<()> {
        if action == MkdirRemote {
            self.mkdir_remote(key)?;
        } else if action == Upload {
            self.remote_parent(key)?;
            let rel = self.l[key].rel.clone();
            self.say("upload", &rel);
        } else {
            let rel = match self.l.get(key) {
                Some(l) => l.rel.clone(),
                None => self.local_rel(key, name_of(&self.r[key].rel))?,
            };
            self.say("download", &rel);
        }
        Ok(())
    }

    fn delete_remote(&mut self, key: &str) -> Result<()> {
        let entry = self.r[key].clone();
        if self.options.apply {
            self.remote.trash(&entry)?;
            self.state.forget(key)?;
            self.waiting += usize::from(key == IGNORE_FILE); // look again without its rules
        }
        self.r.remove(key);
        self.say("trash on Drive", &entry.rel);
        Ok(())
    }

    /// Is the item this path stood for still on Drive, under another name?
    fn is_on_drive(&self, key: &str, ids: &HashSet<String>) -> bool {
        self.state.entries.get(key).is_some_and(|b| ids.contains(&b.id))
    }

    fn delete_local(&mut self, key: &str, forced: bool) -> Result<()> {
        let entry = self.l[key].clone();
        if self.options.apply {
            let id = self.state.entries.get(key).map(|b| b.id.clone()).unwrap_or_default();
            if !forced && self.remote.why_gone(&id, true)? != Gone::Trashed {
                return Err(Error::changed("Drive file is not in the trash"));
            }
            self.local.delete(&entry)?;
            self.state.forget(key)?;
        }
        self.l.remove(key);
        self.say("delete locally", &entry.rel);
        Ok(())
    }
}

// Renames and moves
impl Sync {
    fn hold(&mut self, reason: &str, keys: [Option<&str>; 3]) {
        for key in keys.into_iter().flatten() {
            self.held.insert(key.into(), reason.into());
        }
    }

    fn is_held(&self, key: &str) -> bool {
        self.held.contains_key(key) || ancestors(key).any(|a| self.held.contains_key(a))
    }

    /// Create new parent folders needed as the destination of a move.
    fn ensure_parent(&mut self, key: &str, on_drive: bool) -> Result<()> {
        let parents: Vec<&str> = ancestors(key).collect();
        for parent in parents.into_iter().rev() {
            let (have, other) = if on_drive { (&self.r, &self.l) } else { (&self.l, &self.r) };
            match have.get(parent) {
                Some(e) if e.kind == Kind::Dir => {}
                Some(_) => return Err(Error::item(
                    "its new parent folder has the same name as a file on the other side")),
                None if self.is_held(parent) || !other.contains_key(parent)
                    || self.state.entries.contains_key(parent) =>
                {
                    return Err(Error::item("its new parent folder is not available on the other side"));
                }
                None if on_drive => self.mkdir_remote(parent)?,
                None => self.mkdir_local(parent)?,
            }
        }
        Ok(())
    }

    fn move_remote(&mut self, old: &str, new_key: &str, name: &str) -> Result<()> {
        self.ensure_parent(new_key, true)?;
        if new_key != old && self.r.contains_key(new_key) {
            return Err(Error::item("renamed locally, but the new name is taken on Drive"));
        }
        let (entry, new_rel) = (self.r[old].clone(), self.remote_rel(new_key, name));
        if self.options.apply {
            let parent = self.remote_parent(new_key)?;
            self.remote.rename(&entry, name, &parent)?;
        }
        self.say("move on Drive", &format!("{} -> {new_rel}", entry.rel));
        rekey(&mut self.r, old, &new_rel);
        self.state.rename(old, &new_rel)
    }

    fn move_local(&mut self, old: &str, new_key: &str, name: &str) -> Result<()> {
        self.ensure_parent(new_key, false)?;
        if new_key != old && (self.l.contains_key(new_key) || self.busy.contains(new_key)) {
            return Err(Error::item("renamed on Drive, but the new name is taken locally"));
        }
        let (entry, new_rel) = (self.l[old].clone(), self.local_rel(new_key, name)?);
        if self.options.apply {
            self.local.expect(Some(&entry), &entry.rel)?;
            self.local.rename(&entry.rel, &new_rel)?;
        }
        self.say("move locally", &format!("{} -> {new_rel}", entry.rel));
        rekey(&mut self.l, old, &new_rel);
        self.state.rename(old, &new_rel)
    }

    /// Handle renames and moves; return whether another pass is needed.
    ///
    /// Drive items are recognised by file ID. Local ones are recognised by
    /// inode, plus unchanged content for files.
    fn move_pass(&mut self) -> Result<bool> {
        let base = &self.state.entries;
        // Only items that are not where they were, or have another name.
        let mut keys: Vec<String> = base.keys().filter(|k| match (self.l.get(*k), self.r.get(*k)) {
            (Some(l), Some(r)) => name_of(&l.rel) != name_of(&r.rel),
            _ => true,
        }).cloned().collect();
        if keys.is_empty() {
            return Ok(false);
        }
        keys.sort_by_key(|k| depth(k));
        let mut moved = false;
        let by_ino: HashMap<(Kind, u64), String> = self.l.iter()
            .filter(|(k, e)| e.ino != 0 && !base.contains_key(*k))
            .map(|(k, e)| ((e.kind, e.ino), k.clone())).collect();
        let by_id: HashMap<String, String> = self.r.iter()
            .filter(|(k, _)| !base.contains_key(*k)).map(|(k, e)| (e.id.clone(), k.clone())).collect();

        for mut key in keys {
            if self.busy.contains(&key) || self.is_held(&key) {
                continue;
            }
            let Some(b) = self.state.entries.get(&key).cloned() else { continue }; // its folder moved
            let (l, r) = (self.l.get(&key), self.r.get(&key));
            if l.is_some_and(|l| l.kind != b.kind) || r.is_some_and(|r| r.kind != b.kind) {
                continue;
            }
            let (lk, rk);
            let (mut local_moved, mut remote_moved);
            if let (Some(l), Some(r)) = (l, r) {
                let (ln, rn, bn) = (base_name(&l.rel), base_name(&r.rel), base_name(&b.rel));
                if ln == rn {
                    continue;
                }
                // Only the letter case differs.
                (lk, rk) = (key.clone(), key.clone());
                (local_moved, remote_moved) = (ln != bn, rn != bn);
            } else {
                // These lists date from before the moves made in this pass.
                let (at_l, at_r) = (by_ino.get(&(b.kind, b.ino)), by_id.get(&b.id));
                let outdated = |key: Option<&String>, side: &Entries| {
                    key.is_some_and(|k| self.state.entries.contains_key(k) || !side.contains_key(k))
                };
                if moved && ((l.is_none() && outdated(at_l, &self.l)) || (r.is_none() && outdated(at_r, &self.r))) {
                    continue;
                }
                let found_l = if l.is_some() { Some(key.clone()) } else {
                    at_l.filter(|k| self.l[*k].md5 == b.md5).cloned()
                };
                let found_r = if r.is_some() { Some(key.clone()) } else {
                    at_r.filter(|k| self.r[*k].kind == b.kind).cloned()
                };
                local_moved = found_l.as_ref().is_some_and(|k| *k != key);
                remote_moved = found_r.as_ref().is_some_and(|k| *k != key);
                if !local_moved && !remote_moved {
                    continue;
                }
                if found_l.iter().chain(&found_r).any(|k| self.is_held(k)) {
                    self.hold("moved to a place that needs attention",
                              [Some(&key), found_l.as_deref(), found_r.as_deref()]);
                    continue;
                }
                let (Some(l), Some(r)) = (found_l, found_r) else {
                    // Moved on one side, deleted on the other: keep it, as new.
                    self.state.forget_tree(&key)?;
                    moved = true;
                    continue;
                };
                if l == r {
                    let rel = self.l[&l].rel.clone();
                    self.state.rename(&key, &rel)?;
                    moved = true;
                    continue;
                }
                (lk, rk) = (l, r);
            }
            let (l_rel, r_rel) = (self.l[&lk].rel.clone(), self.r[&rk].rel.clone());
            if local_moved && remote_moved {
                let asked = [&key, &lk, &rk].into_iter().find(|k| self.resolve.contains_key(*k)).cloned();
                match asked.and_then(|k| self.resolve.remove(&k)) {
                    Some(Choice::Local) => {
                        self.state.rename(&key, &r_rel)?;
                        (key, remote_moved) = (rk.clone(), false);
                    }
                    Some(Choice::Remote) => {
                        self.state.rename(&key, &l_rel)?;
                        (key, local_moved) = (lk.clone(), false);
                    }
                    _ => {
                        self.hold(&format!("renamed differently on each side ({l_rel} locally, {r_rel} on Drive)"),
                                  [Some(&key), Some(&lk), Some(&rk)]);
                        continue;
                    }
                }
            }
            debug_assert!(local_moved != remote_moved);
            if let Some(message) = self.backing_off(&key) {
                self.hold(&message, [Some(&key), Some(&lk), Some(&rk)]);
                continue;
            }
            let result = if local_moved {
                self.move_remote(&key, &lk, name_of(&l_rel))
            } else {
                self.move_local(&key, &rk, name_of(&r_rel))
            };
            if let Err(error) = result {
                self.failed(&key, error)?;
                let reason = self.failures.get(&key).map_or("changed while syncing".into(), |f| f.message.clone());
                self.hold(&reason, [Some(&key), Some(&lk), Some(&rk)]);
                continue;
            }
            self.failures.remove(&key);
            moved = true;
        }
        Ok(moved)
    }
}

// Conflicts
impl Sync {
    /// Turn --resolve choices into actions. Each choice is used once.
    fn apply_choices(&mut self, acts: &mut Actions) -> Result<BTreeSet<String>> {
        let mut forced = BTreeSet::new();
        for (key, choice) in self.resolve.clone() {
            if !acts.get(&key).is_some_and(|(a, _)| matches!(a, Conflict | Missing)) {
                continue;
            }
            self.resolve.remove(&key);
            let action = match (self.l.get(&key).cloned(), self.r.get(&key).cloned(), choice) {
                (Some(_), Some(r), Choice::Both) => {
                    self.keep_both(&key)?;
                    if r.kind == Kind::Dir { MkdirLocal } else { Download }
                }
                (Some(l), Some(r), _) if l.kind != r.kind => {
                    self.out(&format!("cannot resolve        {}: one side is a folder; use 'both'", l.rel));
                    continue;
                }
                (Some(_), Some(_), Choice::Local) => Upload,
                (Some(_), Some(_), Choice::Remote) => Download,
                (Some(l), None, Choice::Local | Choice::Both) => {
                    self.state.forget_tree(&key)?;
                    if l.kind == Kind::Dir {
                        self.waiting += 1; // its contents follow next pass
                        MkdirRemote
                    } else {
                        Upload
                    }
                }
                (Some(l), None, Choice::Remote) if l.kind == Kind::Dir => {
                    self.out(&format!("cannot resolve        {}/: delete the local folder yourself if unwanted", l.rel));
                    continue;
                }
                (None, Some(_), Choice::Remote | Choice::Both) => Download,
                (l, _, _) => {
                    forced.insert(key.clone());
                    if l.is_some() { DeleteLocal } else { DeleteRemote }
                }
            };
            acts.insert(key, (action, ""));
        }
        Ok(forced)
    }

    fn keep_both(&mut self, key: &str) -> Result<()> {
        let entry = self.l[key].clone();
        let copy = copy_name(&entry.rel, entry.kind);
        if self.options.apply {
            self.local.expect(Some(&entry), &entry.rel)?;
            self.local.rename(&entry.rel, &copy)?;
        }
        self.say("rename locally", &format!("{} -> {copy}", entry.rel));
        self.state.forget_tree(key)?;
        for k in keys_under(&self.l, key) {
            self.l.remove(&k); // the copy is picked up as new next time
        }
        self.waiting += 1;
        Ok(())
    }
}

// One full pass
impl Sync {
    fn backing_off(&self, key: &str) -> Option<String> {
        self.failures.get(key).filter(|f| f.retry > Instant::now()).map(|f| f.message.clone())
    }

    /// Do one thing for one item, unless it failed only a moment ago.
    fn step(&mut self, key: &str, notes: &mut Reasons, work: impl FnOnce(&mut Self) -> Result<()>) -> Result<()> {
        if let Some(message) = self.backing_off(key) {
            notes.insert(key.into(), message);
            return Ok(());
        }
        match work(self) {
            Ok(()) => {
                self.failures.remove(key);
                Ok(())
            }
            Err(error) => self.note_failure(key, error, notes),
        }
    }

    fn note_failure(&mut self, key: &str, error: Error, notes: &mut Reasons) -> Result<()> {
        self.failed(key, error)?;
        if let Some(failure) = self.failures.get(key) {
            notes.insert(key.into(), failure.message.clone());
        }
        Ok(())
    }

    /// Record a failure of one item, or pass it on if it affects everything.
    fn failed(&mut self, key: &str, error: Error) -> Result<()> {
        let message = match error {
            Error::Fatal(_) | Error::Auth(_) | Error::Temporary(_) | Error::Stopped => return Err(error),
            Error::Changed(_) => {
                self.waiting += 1;
                return Ok(());
            }
            Error::Io(e) if e.kind() == ErrorKind::NotFound => {
                self.waiting += 1;
                return Ok(());
            }
            Error::Item(_) | Error::Http(..) | Error::Io(_) => error.to_string(),
        };
        let delay = self.failures.get(key).map_or(Duration::from_secs(10), |f| f.delay * 2).min(MAX_BACKOFF);
        self.failures.insert(key.into(), Failure { retry: Instant::now() + delay, delay, message });
        Ok(())
    }

    /// Compare both sides once and act on the result.
    pub fn cycle(&mut self) -> Result<()> {
        self.announce();
        self.remote.refresh()?;
        self.reconcile()
    }

    /// Ask Drive for news, but leave the local files alone if neither side has
    /// changed. Returns whether they were scanned.
    pub fn check(&mut self, local_changed: bool) -> Result<bool> {
        self.announce();
        let needed = self.remote.refresh()? || local_changed || self.unfinished();
        if needed {
            self.reconcile()?;
        }
        Ok(needed)
    }

    /// The first look at both sides can take a while.
    fn announce(&mut self) {
        if self.last_scan.is_none() {
            self.out("Reading both folders...");
        }
    }

    /// Is it time to look again at something that could not be done before?
    pub fn unfinished(&self) -> bool {
        let now = Instant::now();
        self.more
            || self.waiting > 0
            || self.last_scan.is_some_and(|t| now - t > SAFETY_SCAN)
            || self.failures.values().any(|f| f.retry <= now)
            || (self.declined.is_some() && self.recent.front().is_some_and(|t| now - *t > RECENT))
    }

    /// The rules in .driveignore, from Drive if need be. They must be known
    /// before anything is synced. Without the file, everything is synced.
    fn rules(&mut self) -> Result<Vec<String>> {
        if let Some(patterns) = load_patterns(&self.local.root, &self.options.ignore)? {
            return Ok(patterns);
        }
        (self.l, self.r) = (Entries::new(), self.remote.view(&parse_patterns("", &[])?).entries);
        let Some(entry) = self.r.get(IGNORE_FILE).filter(|e| e.kind == Kind::File).cloned() else {
            return parse_patterns("", &self.options.ignore);
        };
        if !self.patterns.is_empty() {
            // Removed locally since the last scan, perhaps only while being saved.
            return Ok(self.patterns.clone());
        }
        if self.options.apply {
            let job = self.prepare(IGNORE_FILE, Download)?;
            let outcome = job.run(&*self.remote.drive);
            self.finish(IGNORE_FILE, outcome)?;
            return load_patterns(&self.local.root, &self.options.ignore)?
                .ok_or_else(|| Error::fatal(format!("{IGNORE_FILE} disappeared")));
        }
        let mut text = Vec::new();
        if entry.size > 0 {
            self.remote.drive.download(&entry.id, &mut text)?;
        }
        let text = String::from_utf8(text).map_err(|_| Error::fatal(format!("{IGNORE_FILE} on Drive is not text")))?;
        parse_patterns(&text, &self.options.ignore)
    }

    fn reconcile(&mut self) -> Result<()> {
        self.waiting = 0;
        if !std::mem::take(&mut self.more) {
            self.remote.fresh.clear();
        }
        self.deadline = None;
        let patterns = match self.rules() {
            Err(Error::Changed(_)) => {
                self.waiting = 1;
                return Ok(());
            }
            other => other?,
        };
        let scan = self.local.scan(&patterns)?;
        let view = self.remote.view(&patterns);
        (self.l, self.r, self.busy) = (scan.entries, view.entries, scan.busy);
        self.last_scan = Some(Instant::now());
        self.held = scan.held;
        self.held.extend(view.held);
        self.patterns = patterns;
        self.show_skipped(scan.skipped.into_iter().chain(view.skipped).collect());

        while self.move_pass()? {
            check_stop()?;
        }
        let remote = &mut self.remote;
        let mut acts = plan(&self.l, &self.r, &self.state.entries, &self.held, &self.busy,
                            |id| remote.why_gone(id, false))?;
        let forced = self.apply_choices(&mut acts)?;
        let mut notes = self.held.clone();
        let deletions = self.allowed_deletions(&acts, &forced, &mut notes);
        self.waiting += self.busy.len();

        // Folders from the top down, then files, then deletions from the bottom up.
        let mut order: Vec<&String> = acts.keys().collect();
        order.sort_by_key(|k| if acts[*k].0.deletes() { (1, -(depth(k) as isize)) } else { (0, depth(k) as isize) });
        let (deleting, others): (Vec<&String>, Vec<&String>) = order.into_iter().partition(|k| acts[*k].0.deletes());
        // Drive folders by level: a folder needs its parent to exist first.
        let mut folders: BTreeMap<usize, VecDeque<(String, Action)>> = BTreeMap::new();
        let mut transfers = VecDeque::new();
        for key in others {
            check_stop()?;
            let (action, reason) = &acts[key];
            match action {
                Match => self.agree(key)?,
                Forget => self.state.forget(key)?,
                Conflict | Missing => {
                    notes.insert(key.clone(), format!("{reason} (see --resolve)"));
                }
                Kept => {
                    notes.insert(key.clone(), reason.to_string());
                }
                Upload | Download => transfers.push_back((key.clone(), *action)),
                MkdirRemote => folders.entry(depth(key)).or_default().push_back((key.clone(), *action)),
                MkdirLocal => self.step(key, &mut notes, |s| s.mkdir_local(key))?,
                Blocked | DeleteLocal | DeleteRemote => {}
            }
        }
        // Edits and shallow files first, so that they do not wait for a large new
        // folder. Then the folders, then everything else.
        transfers.make_contiguous().sort_by_key(|(k, _)| !(self.l.contains_key(k) && self.r.contains_key(k)));
        let (mut first, mut rest) = (VecDeque::new(), VecDeque::new());
        for item in transfers {
            let ready = item.1 == Download || parent_of(&item.0).is_empty() || self.r.contains_key(parent_of(&item.0));
            if ready && first.len() < 200 { first.push_back(item) } else { rest.push_back(item) }
        }
        for batch in [first].into_iter().chain(folders.into_values()).chain([rest]) {
            if !batch.is_empty() && !self.more {
                self.transfer(batch, &mut notes)?;
            }
        }
        let on_drive: HashSet<String> =
            if deletions.is_empty() { HashSet::new() } else { self.r.values().map(|e| e.id.clone()).collect() };
        for key in deleting.into_iter().filter(|k| deletions.contains(*k)) {
            if self.more {
                break; // deletions come last, once everything else is safe
            }
            check_stop()?;
            self.step(key, &mut notes, |s| {
                if acts[key].0 == DeleteRemote { s.delete_remote(key)? } else { s.delete_local(key, forced.contains(key) || s.is_on_drive(key, &on_drive))? }
                s.recent.push_back(Instant::now());
                Ok(())
            })?;
        }
        self.failures.retain(|k, _| notes.contains_key(k));
        self.show_notes(notes);
        // Nothing below is needed until the next pass.
        (self.l, self.r) = (Entries::new(), Entries::new());
        self.state.flush()
    }

    /// Decide which deletions may go ahead now, and explain the others.
    fn allowed_deletions(&mut self, acts: &Actions, forced: &BTreeSet<String>, notes: &mut Reasons)
        -> BTreeSet<String> {
        let mut wanted: BTreeSet<String> = acts.iter()
            .filter(|(k, (a, _))| a.deletes() && !forced.contains(*k)).map(|(k, _)| k.clone()).collect();
        let now = Instant::now();
        self.missing = wanted.iter().filter(|k| acts[*k].0 == DeleteRemote)
            .map(|k| (k.clone(), self.missing.get(k).copied().unwrap_or(now))).collect();
        if wanted.is_empty() {
            self.declined = None;
            return forced.clone();
        }
        let mut hold = |keys: &BTreeSet<String>, text: &str| {
            for key in keys {
                let side = if acts[key].0 == DeleteRemote { "locally" } else { "on Drive" };
                notes.insert(key.clone(), format!("deleted {side}; {text}"));
            }
        };
        if !self.options.delete {
            hold(&wanted, "not copied across without --delete");
            return forced.clone();
        }
        while self.recent.front().is_some_and(|t| t.elapsed() > RECENT) {
            self.recent.pop_front();
        }
        let tracked = self.state.entries.len() + self.recent.len();
        if wanted.len() + self.recent.len() > deletion_limit(tracked) {
            if !self.options.apply {
                self.out(&format!("note: {} deletions is over the safety limit; --apply would ask first", wanted.len()));
            } else if self.declined.as_ref() != Some(&wanted) && (self.options.confirm)(wanted.len(), tracked) {
                // Approve exactly this set; anything new is counted afresh.
                self.recent.clear();
                self.declined = None;
            } else {
                hold(&wanted, "held by the deletion safety limit");
                self.declined = Some(wanted);
                return forced.clone();
            }
        } else if self.options.apply {
            // Some programs briefly remove a file while saving it, and a file
            // still being written may be a renamed one. Wait before trusting it.
            let (busy, settle) = (!self.busy.is_empty(), self.options.delete_wait);
            let before = wanted.len();
            wanted.retain(|k| self.missing.get(k).is_none_or(|seen| !busy && now - *seen >= settle));
            self.waiting += before - wanted.len();
        }
        wanted.extend(forced.iter().cloned());
        wanted
    }

    fn show_skipped(&mut self, skipped: BTreeSet<String>) {
        if !skipped.is_empty() && skipped != self.last_skipped {
            let names: Vec<&str> = skipped.iter().take(10).map(String::as_str).collect();
            let more = if skipped.len() > 10 { format!(" and {} more", skipped.len() - 10) } else { String::new() };
            self.out(&format!("ignoring: {}{more}", names.join(", ")));
        }
        self.last_skipped = skipped;
    }

    fn show_notes(&mut self, notes: Reasons) {
        self.problems = notes.len();
        if self.last_notes.as_ref() != Some(&notes) {
            for (key, reason) in &notes {
                let rel = |side: &Entries| side.get(key).map(|e| e.rel.clone());
                let name = self.local.names.get(key).or(self.remote.names.get(key)).cloned()
                    .or_else(|| rel(&self.l)).or_else(|| rel(&self.r)).or_else(|| rel(&self.state.entries))
                    .unwrap_or_else(|| key.clone());
                self.out(&format!("{:<20} {name}: {reason}", "needs attention"));
            }
            if notes.is_empty() && self.waiting == 0 && !self.more {
                self.out(if self.options.apply { "In sync." } else { "Preview complete." });
            }
        }
        self.last_notes = Some(notes);
    }
}

// Running until done

pub type Sleep<'a> = &'a dyn Fn(Duration) -> Result<()>;

/// Run action, waiting out temporary outages with a growing delay.
pub fn persist<T>(attempts: Option<u32>, sleep: Sleep, mut action: impl FnMut() -> Result<T>) -> Result<T> {
    let (mut delay, mut tries) = (Duration::from_secs(5), 0);
    loop {
        match action() {
            Err(Error::Temporary(why)) => {
                tries += 1;
                if attempts.is_some_and(|max| tries >= max) {
                    return Err(Error::Temporary(why));
                }
                delay = (delay * 2).min(MAX_BACKOFF);
                println!("Drive unavailable ({why}); retrying in {}s...", delay.as_secs());
                sleep(delay)?;
            }
            Ok(value) => {
                if tries > 0 {
                    println!("Reconnected to Drive.");
                }
                return Ok(value);
            }
            Err(e) => return Err(e),
        }
    }
}

/// Check Drive at every interval, and local files when they change, until stopped.
pub fn watch(sync: &mut Sync, changes: &mut dyn LocalChanges, interval: Duration, sleep: Sleep) -> Result<()> {
    let (mut local_changed, mut hurried) = (true, 0);
    loop {
        persist(None, sleep, || {
            sync.check(local_changed).inspect_err(|_| sync.remote.invalidate())
        })?;
        // Look again soon if something is unfinished, but not forever.
        hurried = if sync.waiting > 0 { hurried + 1 } else { 0 };
        let soon = sync.local.settle + Duration::from_millis(100);
        if sync.more {
            local_changed = changes.wait(Instant::now(), &sync.patterns)?;
            continue;
        }
        let pause = if (1..=5).contains(&hurried) { interval.min(soon) } else { interval };
        local_changed = changes.wait(Instant::now() + pause, &sync.patterns)?;
    }
}

/// Preview, or sync until nothing is left to do. True means all is well.
pub fn run_once(sync: &mut Sync, sleep: Sleep) -> Result<bool> {
    let mut passes = 0;
    loop {
        persist(Some(5), sleep, || {
            sync.cycle().inspect_err(|_| sync.remote.invalidate()) // an interrupted request may have succeeded
        })?;
        if sync.more {
            continue;
        }
        passes += 1;
        if !sync.options.apply || sync.waiting == 0 || passes >= 10 {
            break;
        }
        sleep(sync.local.settle + Duration::from_millis(100))?;
    }
    for key in sync.resolve.keys().cloned().collect::<Vec<_>>() {
        sync.out(&format!("--resolve: no conflict at '{key}'"));
    }
    Ok(sync.problems == 0 && sync.waiting == 0 && sync.resolve.is_empty())
}
