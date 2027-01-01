//! Deciding what to do, and doing it.

use crate::config::Direction;
use crate::error::{check_stop, Error, Result};
use crate::local::{copy_name, Local, SYMLINK};
use crate::order::arrange;
use crate::pace::Downloads;
use crate::paths::*;
use crate::drive::{Changes, Drive};
use crate::progress::{clean, carry, grouped, time, Mood, Moving, GREEN, LARGE, Progress, Tally, REDRAW, YELLOW};
use crate::reload::{Reload, Settings};
use crate::remote::{Checked, Deletion, Done, Gone, Job, Remote, Side};
use crate::state::State;
use crate::system::place;
use crate::watch::LocalChanges;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::io::ErrorKind;
use std::path::PathBuf;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::mpsc::{channel, Receiver, RecvTimeoutError, Sender};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// During an outage, look at least this often whether Drive can be reached again.
const LONGEST_OUTAGE_WAIT: Duration = Duration::from_secs(30);
const MAX_BACKOFF: Duration = Duration::from_secs(300);
/// Scan local files this often even if no change was reported.
const SAFETY_SCAN: Duration = Duration::from_secs(600);
/// Large files to upload at once, and to download: enough to fill the line, and each takes memory.
const LARGE_AT_ONCE: usize = 8;
/// Of files larger than this only as many go at once as the connection can take in a
/// short time. For smaller ones the wait for Drive's reply takes longer than sending them.
const MEDIUM: u64 = 100_000;
/// But always this many.
const MEDIUM_AT_ONCE: usize = 8;
/// Of a large file only a piece is under way at any time.
const PIECE: u64 = 4 << 20;

/// Files that wait for others of their kind.
#[derive(Clone, Copy)]
enum Later { LargeUpload, Upload, LargeDownload, Download }
/// Items to delete at the same time. The speed control in front of Drive decides
/// how many of them really go ahead.
const DELETE_AT_ONCE: usize = 32;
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
    /// Left as it is, because of the direction.
    Left,
    /// Was left as it is because of an earlier direction: only the user can decide.
    Ask,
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

/// This folder is not going to be created, so forget what waits for it.
fn abandon(key: &str, coming: &mut HashSet<String>, blocked: &mut HashMap<String, Vec<(String, Action)>>) {
    let mut lost = vec![key.to_string()];
    while let Some(key) = lost.pop() {
        if coming.remove(&key) {
            lost.extend(blocked.remove(&key).into_iter().flatten().map(|(key, _)| key));
        }
    }
}

/// Read the change feed until told to finish. An error only ends the reading:
/// the next refresh goes on from the last page that arrived.
fn follow_changes(drive: &dyn Drive, mut cursor: String, every: Duration, finished: &Receiver<()>) -> Vec<Changes> {
    let (mut pages, mut pause) = (Vec::new(), every);
    while finished.recv_timeout(pause) == Err(RecvTimeoutError::Timeout) {
        let Ok(page) = drive.changes(&cursor) else { break };
        cursor.clone_from(&page.cursor);
        pause = if page.more { Duration::ZERO } else { every };
        if !page.items.is_empty() {
            pages.push(page);
        }
    }
    pages
}

/// What the baseline records about an item.
fn agreement<'a>(l: &'a Entry, r: &'a Entry) -> (&'a str, Kind, &'a str, &'a str, u64) {
    (&l.rel, r.kind, &r.md5, &r.id, l.ino)
}

/// Ends the reason of everything that is left alone because of the direction.
const UPLOAD_ONLY: &str = "(direction = upload)";
const DOWNLOAD_ONLY: &str = "(direction = download)";

/// Which way changes may go.
pub struct Way<'a> {
    pub direction: Direction,
    /// The last sync went another way: whatever is still to be done to the side that was
    /// left alone needs an answer first.
    pub was: Option<Direction>,
    /// The same, for these Drive IDs.
    pub asked: &'a HashMap<String, Direction>,
}

impl Way<'_> {
    fn asks(&self, base: &Entry, direction: Direction) -> bool {
        self.was == Some(direction)
            || (!self.asked.is_empty() && self.asked.get(&base.id).is_some_and(|d| *d == direction || *d == Direction::Both))
    }

    /// What to do instead of this action, if it may not simply be done.
    fn instead(&self, action: Action, l: Option<&Entry>, r: Option<&Entry>, base: Option<&Entry>) -> Option<(Action, &'static str)> {
        // The direction in which the side that it changes is left alone.
        let from = match action {
            Download | MkdirLocal | DeleteLocal => Direction::Upload,
            Upload | MkdirRemote | DeleteRemote => Direction::Download,
            _ => return None,
        };
        let edited = l.is_some() && r.is_some();
        if self.direction == from {
            return Some((Left, match (from, action.deletes(), edited) {
                (Direction::Upload, true, _) => "deleted on Drive, kept locally (direction = upload)",
                (Direction::Upload, _, true) => "edited on Drive, not downloaded (direction = upload)",
                (Direction::Upload, _, false) => "added on Drive, not downloaded (direction = upload)",
                (_, true, _) => "deleted locally, kept on Drive (direction = download)",
                (_, _, true) => "edited locally, not uploaded (direction = download)",
                (_, _, false) => "added locally, not uploaded (direction = download)",
            }));
        }
        if !(action.deletes() || edited) || !base.is_some_and(|b| self.asks(b, from)) {
            return None;
        }
        Some((Ask, match (from, action.deletes()) {
            (Direction::Upload, true) => "deleted on Drive while direction was upload",
            (Direction::Upload, false) => "edited on Drive while direction was upload",
            (_, true) => "deleted locally while direction was download",
            (_, false) => "edited locally while direction was download",
        }))
    }

    /// Is this renamed or moved item left as it is? `local`: it was moved locally.
    fn leaves(&self, local: bool) -> bool {
        self.direction == if local { Direction::Download } else { Direction::Upload }
    }
}

/// A folder that was deleted on one side, but not what is new in it on the other.
fn holds_new(on_drive: bool) -> (Action, &'static str) {
    (Left, if on_drive { "deleted locally, kept on Drive because of what was added there (direction = upload)" }
           else { "deleted on Drive, kept locally because of what was added here (direction = download)" })
}

/// Was this only added on one side, so that the other has no version of it?
fn is_addition(reason: &str) -> bool {
    reason.starts_with("added ") || reason.contains(" because of what was added ")
}

/// Compare both sides with the baseline and return an action for each path.
///
/// Modification times are never compared: a side has changed only if it
/// differs from what both sides last agreed on.
pub fn plan(local: &Entries, remote: &Entries, base: &Entries, held: &Reasons, busy: &BTreeSet<String>, way: &Way,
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
            (None, Some(r), Some(_)) if way.direction == Direction::Download => (if r.kind == Kind::Dir { MkdirLocal } else { Download }, ""),
            (None, Some(_), Some(_)) => (Conflict, "deleted locally but changed on Drive"),
            (Some(l), None, Some(b)) => {
                // Still in the tree under another name counts as gone from here.
                let why = if remote_ids.contains(b.id.as_str()) { Gone::Trashed } else { why_gone(&b.id)? };
                match why {
                    Gone::Elsewhere => (Missing, "moved out of the Drive folder; local copy kept"),
                    Gone::Missing => (Missing, "no longer accessible on Drive; local copy kept"),
                    Gone::Trashed if !same(l, Some(b)) && way.direction == Direction::Upload => (if l.kind == Kind::Dir { MkdirRemote } else { Upload }, ""),
                    Gone::Trashed if !same(l, Some(b)) => (Conflict, "changed locally but deleted on Drive"),
                    Gone::Trashed => (DeleteLocal, ""),
                }
            }
        };
        // Deletions need to know first what else is in a folder.
        let act = if action.deletes() { None } else { way.instead(action, l, r, b) };
        acts.insert(key.clone(), act.unwrap_or((action, reason)));
    }

    // A folder can only be deleted if everything inside it is going too.
    let instead = |key: &str, action| way.instead(action, local.get(key), remote.get(key), base.get(key));
    let (mut transfers, mut stuck, mut left) = (HashSet::<String>::new(), HashSet::<String>::new(), HashSet::<String>::new());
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
            // An edit needs no folder: the item is there, perhaps in another one.
            if !(local.contains_key(key) && remote.contains_key(key)) {
                mark(&mut transfers, key);
            }
        } else if action.stuck() || *action == Ask || (action.deletes() && instead(key, *action).is_some_and(|(a, _)| a == Ask)) {
            mark(&mut stuck, key);
        } else if *action == Left {
            mark(&mut left, key);
        }
    }
    for key in held.keys().chain(busy) {
        mark(&mut stuck, key);
    }
    for (key, act) in acts.iter_mut().filter(|(_, (a, _))| a.deletes()) {
        let folder = local.get(key).or(remote.get(key)).is_some_and(|e| e.kind == Kind::Dir);
        if folder && transfers.contains(key) {
            act.0 = if act.0 == DeleteLocal { MkdirRemote } else { MkdirLocal };
        } else if let Some(other) = instead(key, act.0) {
            *act = other;
        } else if folder {
            if stuck.contains(key) {
                *act = (Kept, "deleted on one side, but it contains items that need attention");
            } else if left.contains(key) {
                *act = holds_new(act.0 == DeleteRemote);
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
    pub direction: Direction,
    pub delete: bool,
    pub ignore: Vec<String>,
    pub resolve: Vec<(String, Choice)>,
    /// How many files to transfer at the same time, at most.
    pub parallel: usize,
    /// How long a file must be gone locally before that counts as a deletion.
    pub delete_wait: Duration,
    /// Asked with (deletions, tracked items) when over the safety limit.
    pub confirm: Box<dyn FnMut(usize, usize) -> bool>,
    pub out: Box<dyn FnMut(&str)>,
}

/// What needs attention: names and reasons. Symlinks are only counted.
#[derive(Default)]
struct News {
    items: Vec<Item>,
    symlinks: usize,
}

struct Item {
    name: String,
    folder: bool,
    reason: String,
}

/// This many items with the same reason are named; more are only counted.
const NAMED: usize = 3;
/// Most lines about one reason.
const MOST_LINES: usize = 10;

/// Lines about what was deleted on one side only.
const KEPT_LINES: usize = 5;

/// Things that were deleted, or came back, together.
#[derive(Debug, PartialEq)]
enum Group {
    /// A folder with everything in it, itself included in the number.
    Folder(String, usize),
    /// So many files in a folder that is still there.
    Files(String, usize),
    File(String),
}

impl Group {
    fn of(items: &[&Item]) -> Vec<Group> {
        let folders: HashSet<&str> = items.iter().filter(|i| i.folder).map(|i| i.name.as_str()).collect();
        let (mut whole, mut loose) = (BTreeMap::<&str, usize>::new(), BTreeMap::<&str, Vec<&str>>::new());
        for item in items {
            let mut top = item.name.as_str();
            while folders.contains(parent_of(top)) {
                top = parent_of(top);
            }
            if folders.contains(top) {
                *whole.entry(top).or_default() += 1;
            } else {
                loose.entry(parent_of(top)).or_default().push(top);
            }
        }
        let mut groups: Vec<Group> = whole.into_iter().map(|(path, n)| Group::Folder(path.into(), n)).collect();
        for (folder, files) in loose {
            if files.len() > NAMED {
                groups.push(Group::Files(folder.into(), files.len()));
            } else {
                groups.extend(files.into_iter().map(|f| Group::File(f.into())));
            }
        }
        groups.sort_by(|a, b| a.path().cmp(b.path()));
        groups
    }

    fn path(&self) -> &str {
        match self {
            Group::Folder(path, _) | Group::Files(path, _) | Group::File(path) => path,
        }
    }

    fn count(&self) -> usize {
        match self {
            Group::Folder(_, n) | Group::Files(_, n) => *n,
            Group::File(_) => 1,
        }
    }

    /// "photos/old/ deleted locally (15 items)"; `more` goes into the brackets.
    fn say(&self, what: &str, more: Option<&str>) -> String {
        let (name, items) = match self {
            Group::Folder(path, 1) => (format!("{path}/"), None),
            Group::Folder(path, n) => (format!("{path}/"), Some(format!("{} items", grouped(*n)))),
            Group::Files(path, n) if path.is_empty() => (format!("{} files", grouped(*n)), None),
            Group::Files(path, n) => (format!("{} files in {path}/", grouped(*n)), None),
            Group::File(path) => (path.clone(), None),
        };
        let notes: Vec<String> = items.into_iter().chain(more.map(String::from)).collect();
        let notes = if notes.is_empty() { String::new() } else { format!(" ({})", notes.join(", ")) };
        clean(&format!("{name} {what}{notes}"))
    }
}

/// What was left on one side only, for the start: the largest groups of it.
fn kept_lines(items: &[&Item], what: &str, why: &str) -> String {
    let mut groups = Group::of(items);
    if let [one] = &groups[..] {
        return format!("  {}", one.say(what, Some(why)));
    }
    let more = groups.len().saturating_sub(KEPT_LINES);
    groups.sort_by_key(|g| std::cmp::Reverse(g.count()));
    groups.truncate(KEPT_LINES);
    groups.sort_by(|a, b| a.path().cmp(b.path()));
    let rows: Vec<(String, String)> = groups.iter().map(|g| match g {
        Group::Folder(path, n) => (format!("{path}/"), format!("{} item{}", grouped(*n), if *n == 1 { "" } else { "s" })),
        Group::Files(path, n) => (if path.is_empty() { "./".into() } else { format!("{path}/") }, format!("{} files", grouped(*n))),
        Group::File(path) => (path.clone(), String::new()),
    }).collect();
    let width = rows.iter().map(|(name, _)| name.chars().count()).max().unwrap_or(0);
    let mut text = format!("  {} items {what} ({why}):", grouped(items.len()));
    for (name, count) in rows {
        text += &format!("\n    {}", format!("{:<width$}  {count}", clean(&name)).trim_end());
    }
    if more > 0 {
        text += &format!("\n    and {} more", grouped(more));
    }
    text
}

/// Items and reasons, with one line for many that are alike and close together:
/// "161 files in test/".
fn grouped_items(items: &[&Item]) -> Vec<(String, String)> {
    let mut reasons: Vec<(&str, BTreeMap<&str, Vec<&Item>>)> = Vec::new();
    let mut places: HashMap<&str, usize> = HashMap::new();
    for item in items {
        let place = *places.entry(&item.reason).or_insert_with(|| {
            reasons.push((&item.reason, BTreeMap::new()));
            reasons.len() - 1
        });
        let top = match item.name.split_once('/') {
            Some((top, _)) => top,
            None if item.folder => &item.name,
            None => "",
        };
        reasons[place].1.entry(top).or_default().push(item);
    }
    let mut lines = Vec::new();
    for (reason, tops) in reasons {
        let names = |group: &[&Item]| match group.len() {
            0..=NAMED => group.iter().map(|i| if i.folder { format!("{}/", i.name) } else { i.name.clone() }).collect(),
            _ => vec![count_in_folder(group)],
        };
        let mut found: Vec<String> = tops.values().flat_map(|group| names(group)).collect();
        if found.len() > MOST_LINES {
            found = names(&tops.into_values().flatten().collect::<Vec<_>>());
        }
        lines.extend(found.into_iter().map(|name| (name, reason.to_string())));
    }
    lines
}

/// "161 files in test/", or "test/ and the 161 files in it".
fn count_in_folder(group: &[&Item]) -> String {
    let within = |i: &'_ &Item| if i.folder { i.name.clone() } else { parent_of(&i.name).to_string() };
    let shared = group.iter().map(within).reduce(|a, b| {
        a.split('/').zip(b.split('/')).take_while(|(a, b)| a == b).map(|(a, _)| a).collect::<Vec<_>>().join("/")
    }).unwrap_or_default();
    let itself = group.iter().any(|i| i.folder && i.name == shared);
    let what = if group.iter().any(|i| i.folder && i.name != shared) { "items" } else { "files" };
    let count = grouped(group.len() - usize::from(itself));
    match (itself, shared.is_empty()) {
        (true, _) => format!("{shared}/ and the {count} {what} in it"),
        (false, true) => format!("{count} {what}"),
        (false, false) => format!("{count} {what} in {shared}/"),
    }
}

/// What was deleted on one side since the last summary.
#[derive(Default)]
struct Deleted {
    items: usize,
    /// Folders end with a slash and stand for all that was in them.
    names: BTreeSet<String>,
}

impl Deleted {
    fn add(&mut self, name: String, items: usize) {
        self.items += items;
        if name.ends_with('/') {
            let inside: Vec<String> = self.names.range(name.clone()..).take_while(|n| n.starts_with(&name)).cloned().collect();
            for name in inside {
                self.names.remove(&name);
            }
        }
        self.names.insert(name);
    }

    /// "photos/old/ (52 items)"
    fn text(&self) -> String {
        let items = format!("{} item{}", grouped(self.items), if self.items == 1 { "" } else { "s" });
        let names: Vec<&str> = self.names.iter().map(String::as_str).collect();
        match names.len() {
            4.. => items,
            n if n == self.items => names.join(", "),
            _ => format!("{} ({items})", names.join(", ")),
        }
    }
}

#[derive(Clone)]
struct Failure {
    retry: Instant,
    delay: Duration,
    message: String,
    /// The transfer that failed, if it was one.
    action: Option<Action>,
}

/// Ends the reason of every conflict.
const RESOLVE: &str = " (use --resolve)";
const KEPT_ON_DRIVE: &str = "deleted locally, kept on Drive (deletions = never)";
const KEPT_HERE: &str = "deleted on Drive, kept locally (deletions = never)";

/// What is said about things that are left on one side, without the setting it is due to.
const KEPT: [&str; 10] = [
    "deleted locally, kept on Drive", "deleted on Drive, kept locally",
    "added on Drive, not downloaded", "edited on Drive, not downloaded", "renamed or moved on Drive, not locally",
    "added locally, not uploaded", "edited locally, not uploaded", "renamed or moved locally, not on Drive",
    "deleted locally, kept on Drive because of what was added there",
    "deleted on Drive, kept locally because of what was added here",
];

/// Left on one side only, as was asked for.
fn is_kept(reason: &str) -> bool {
    [KEPT_ON_DRIVE, KEPT_HERE].contains(&reason) || reason.ends_with(UPLOAD_ONLY) || reason.ends_with(DOWNLOAD_ONLY)
}

/// What an item was like, or that there was none.
type Version = Option<(Kind, String)>;

pub struct Sync {
    pub local: Local,
    pub remote: Remote,
    pub state: State,
    pub options: Options,
    /// Where to look for new settings while watching.
    pub settings: Option<Settings>,
    pub resolve: BTreeMap<String, Choice>,
    /// Which of these have settled something.
    used: BTreeSet<String>,
    /// What was decided for each item in conflict, and for which versions.
    decided: BTreeMap<String, (Choice, (Version, Version))>,
    l: Entries,
    r: Entries,
    held: Reasons,
    /// Renamed or moved on one side, and left like that because of the direction. In this
    /// pass both sides have them under their old key.
    moved: Reasons,
    /// The keys that those renamed or moved locally really have on this computer.
    taken: HashSet<String>,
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
    /// How many downloads at once the connection can take.
    downloads: Downloads,
    /// How long to wait then for the transfers under way. If one takes longer,
    /// go on with the others instead.
    pub drain: Duration,
    /// Set by the watcher when something changes locally.
    pub noticed: Arc<AtomicBool>,
    /// Shows how far transfers are, instead of a line for each of them.
    pub progress: Option<Progress>,
    /// Never ask before many deletions.
    pub yes: bool,
    /// The deletions that were said to be allowed, until they are done.
    announced: BTreeSet<String>,
    /// How often to read Drive's change feed while transferring.
    pub follow: Duration,
    /// The last pass ended with transfers left to do.
    pub more: bool,
    /// Ignore patterns in force at the last scan.
    pub patterns: Vec<String>,
    /// A file that exists if .driveignore had rules when it was last read.
    pub rules_mark: Option<PathBuf>,
    has_rules: bool,
    /// The deletions of this pass.
    counting: Option<Counting>,
    /// Set while .driveignore is missing: since when, or None once that was told.
    rules_lost: Option<Option<Instant>>,
    /// Items that need attention, and items to look at again soon.
    pub problems: usize,
    /// Deleted on Drive, and on this Mac.
    summary: (Deleted, Deleted),
    /// What is about to be deleted, shown until it is.
    deleting: Option<String>,
    /// Looks in a row after which something was still unfinished.
    unsettled: usize,
    /// What could not be shown yet.
    pending: News,
    /// Name every symlink that is skipped, instead of counting them.
    pub name_symlinks: bool,
    /// Say that we go on watching, once all is done.
    pub watching: bool,
    watching_said: bool,
    /// There is an empty line above the messages since then.
    spaced: bool,
    /// What the last line tells while watching.
    standing: Standing,
    /// When something was last transferred or deleted.
    changed: Option<chrono::DateTime<chrono::Local>>,
    /// Since when Drive cannot be reached.
    offline: Option<Instant>,
    /// What is ignored, to be shown at the end.
    ignoring: Option<String>,
    pub waiting: usize,
}

// Each step runs for real with --apply; a preview only updates the models.
impl Sync {
    pub fn new(mut local: Local, mut remote: Remote, state: State, mut options: Options) -> Self {
        local.tidy = options.apply;
        remote.parallel = options.parallel;
        let resolve = options.resolve.drain(..).map(|(p, c)| (key_of(p.trim_matches('/')), c)).collect();
        Sync {
            local, remote, state, options, settings: None, resolve, used: BTreeSet::new(), decided: BTreeMap::new(), l: Entries::new(), r: Entries::new(), held: Reasons::new(), moved: Reasons::new(), taken: HashSet::new(),
            busy: BTreeSet::new(), failures: HashMap::new(), missing: BTreeMap::new(), recent: VecDeque::new(),
            declined: None, last_notes: None, last_skipped: BTreeSet::new(),
            last_scan: None,
            slice: Duration::from_secs(30), deadline: None, downloads: Downloads::default(), drain: Duration::from_secs(5), noticed: Arc::default(), follow: Duration::from_secs(3), more: false,
            progress: None, yes: false, announced: BTreeSet::new(), patterns: Vec::new(), rules_mark: None, has_rules: false, counting: None, rules_lost: None, problems: 0, summary: Default::default(), deleting: None, unsettled: 0, pending: News::default(), name_symlinks: false, watching: false, watching_said: false, spaced: false, standing: Standing::default(), changed: None, offline: None, ignoring: None, waiting: 0,
        }
    }

    pub fn out(&mut self, text: &str) {
        if !self.progress.as_mut().is_some_and(|p| p.hold(text)) {
            self.hide_progress();
            self.print(text);
        }
    }

    fn print(&mut self, text: &str) {
        (self.options.out)(text);
        if let Some(progress) = &mut self.progress {
            progress.printed(text);
        }
    }

    fn say(&mut self, verb: &str, rel: &str) {
        let verb = if self.options.apply { verb.to_string() } else { format!("would {verb}") };
        self.out_timed(&format!("{verb:<20} {rel}"));
    }

    /// Something was deleted: count it, or say so.
    fn say_deleted(&mut self, on_drive: bool, folder: bool, rel: &str, items: usize) {
        if self.progress.is_none() {
            let rel = if items > 1 { format!("{rel}/ and the {} items in it", items - 1) } else { rel.to_string() };
            return self.say(if on_drive { "move to Drive trash" } else { "delete locally" }, &rel);
        }
        if let Some(progress) = self.progress.as_mut().filter(|_| on_drive) {
            progress.trashed();
        }
        let deleted = if on_drive { &mut self.summary.0 } else { &mut self.summary.1 };
        deleted.add(if folder { format!("{rel}/") } else { rel.to_string() }, items);
    }

    /// While watching, say when things happen.
    pub fn out_timed(&mut self, text: &str) {
        match &self.progress {
            Some(progress) if self.watching_said => {
                // An empty line between how it was at the start and what happens then.
                let space = if std::mem::replace(&mut self.spaced, true) { "" } else { "\n" };
                let text = format!("{space}{}", progress.timed(text));
                self.out(&text);
            }
            _ => self.out(text),
        }
    }

    /// Something less important.
    fn out_grey(&mut self, text: &str) {
        let text = self.progress.as_ref().map_or(text.to_string(), |p| p.grey(text));
        self.out(&text);
    }

    /// Something was transferred: count it, or say so.
    fn done(&mut self, action: Action, rel: &str, bytes: u64) {
        let folder = matches!(action, MkdirRemote | MkdirLocal);
        match &mut self.progress {
            Some(progress) => progress.done(matches!(action, Upload | MkdirRemote), folder, rel, bytes),
            None => {
                let verb = match action {
                    Upload => "upload",
                    Download => "download",
                    MkdirRemote => "create on Drive",
                    _ => "create locally",
                };
                self.say(verb, &if folder { format!("{rel}/") } else { rel.to_string() });
            }
        }
    }

    fn hide_progress(&mut self) {
        for text in self.progress.as_mut().map(Progress::hide).unwrap_or_default() {
            self.print(&text);
        }
    }

    /// Clear the display, unless it only says that all is well, which would flicker.
    fn calm(&mut self) {
        if !self.progress.as_ref().is_some_and(Progress::is_resting) {
            self.hide_progress();
        }
    }

    /// While watching, and when there is nothing to do: say how things are.
    fn rest(&mut self, reading: bool) {
        // What is about to be deleted is more important.
        if self.watching_said && !self.more && self.deleting.is_none() {
            let headline = if reading && self.waiting == 0 { READING } else { "Monitoring" };
            let Standing { files, folders, conflicts, troubles } = self.standing;
            let mut parts = vec![headline.to_string()];
            parts.extend((conflicts > 0).then(|| format!("{}, use --resolve", count(conflicts, "conflict"))));
            parts.extend((troubles > 0).then(|| format!("{} {} attention", count(troubles, "item"), if troubles == 1 { "needs" } else { "need" })));
            parts.push(format!("{}, {} in sync", count(files, "file"), count(folders, "folder")));
            parts.extend(self.changed.map(|time| {
                let today = time.date_naive() == chrono::Local::now().date_naive();
                format!("last change {}", time.format(if today { "%H:%M" } else { "%-d %b %H:%M" }))
            }));
            parts.push(HOW_TO_STOP.into());
            if let Some(text) = self.progress.as_mut().and_then(Progress::storage_news) {
                self.out_timed(&text);
            }
            if let Some(progress) = &mut self.progress {
                progress.rest(if conflicts + troubles > 0 { YELLOW } else { GREEN }, parts);
                progress.follow_storage(Instant::now());
            }
        }
    }

    /// Say that Drive cannot be reached, or with None that it can be again.
    fn say_outage(&mut self, outage: Outage) {
        let Some(progress) = self.progress.as_mut().filter(|_| self.watching_said) else {
            self.progress.iter_mut().for_each(Progress::lose_head);
            return print_outage(outage);
        };
        if let Some((why, _)) = outage {
            self.offline.get_or_insert_with(Instant::now);
            progress.rest(YELLOW, vec!["Drive can't be reached, trying again".into(), why.into(), HOW_TO_STOP.into()]);
        } else if let Some(since) = self.offline.take() {
            let text = progress.green(&format!("✓ Connected to Drive again after {}", time(since.elapsed().as_secs())));
            self.out_timed(&text);
        }
    }

    /// Sum up the transfers since the last time. `attention`: how many problems were
    /// listed before and are still there.
    fn sum_up(&mut self, all_done: bool, attention: usize) {
        self.calm();
        if let Some(text) = self.progress.as_mut().and_then(|p| p.finish(all_done, attention)) {
            self.changed = Some(chrono::Local::now());
            self.out_timed(&text);
        }
        let (drive, mac) = std::mem::take(&mut self.summary);
        for (what, deleted) in [("Moved to Drive trash", drive), ("Deleted locally", mac)] {
            if let Some(progress) = self.progress.as_ref().filter(|_| deleted.items > 0) {
                let text = progress.green(&format!("✓ {what}: {}", deleted.text()));
                self.changed = Some(chrono::Local::now());
                self.out_timed(&text);
            }
        }
    }

    /// Whether to start again with new settings, and what to say about it.
    fn new_settings(&mut self) -> Result<Option<String>> {
        let Some(settings) = &mut self.settings else { return Ok(None) };
        Ok(match settings.look(&*self.remote.drive) {
            Reload::No => None,
            Reload::Now(text) => Some(text),
            Reload::Stop(text) => return Err(Error::Fatal(text)),
            Reload::Warn(text) => {
                let text = self.progress.as_ref().map_or(text.clone(), |p| p.yellow(&text));
                self.out_timed(&text);
                None
            }
        })
    }

    /// The program ends, perhaps in the middle: say what was done and what was not.
    pub fn end(&mut self) {
        self.hide_progress();
        self.sum_up(false, 0);
        let pending = std::mem::take(&mut self.pending);
        self.list(&pending);
        self.remote.save();
    }

    /// While watching: a line for each folder, unless there are many.
    fn say_groups(&mut self, items: &[&Item], what: impl Fn(bool) -> &'static str) {
        let groups = Group::of(items);
        if groups.len() > KEPT_LINES {
            return self.out_timed(&clean(&format!("{} {}", count_in_folder(items), what(true))));
        }
        for group in groups {
            let many = matches!(group, Group::Files(..));
            self.out_timed(&group.say(what(many), None));
        }
    }

    /// What was deleted on one side only and is now on both again.
    fn say_back(&mut self, notes: &Reasons) {
        let Some(last) = self.last_notes.as_ref().filter(|_| self.watching_said && self.progress.is_some()) else { return };
        let back: Vec<Item> = last.iter()
            .filter(|(key, reason)| is_kept(reason) && !notes.contains_key(*key) && self.r.contains_key(*key))
            .filter_map(|(key, _)| self.l.get(key))
            .map(|l| Item { name: l.rel.clone(), folder: l.kind == Kind::Dir, reason: String::new() }).collect();
        let deleted = |i: &&Item| last.get(&key_of(&i.name)).is_some_and(|reason| reason.starts_with("deleted"));
        let (back, equal): (Vec<&Item>, Vec<&Item>) = back.iter().partition(deleted);
        if !back.is_empty() {
            self.say_groups(&back, |many| if many { "are back, in sync again" } else { "is back, in sync again" });
        }
        if !equal.is_empty() {
            self.say_groups(&equal, |many| if many { "are in sync again" } else { "is in sync again" });
        }
    }

    /// List what needs attention.
    fn list(&mut self, News { items, symlinks }: &News) {
        let ignoring = self.ignoring.take();
        match symlinks {
            0 => {}
            n if self.watching_said => {
                let (s, them) = if *n == 1 { ("", "it") } else { ("s", "them") };
                self.out_timed(&format!("{} new symlink{s} skipped, Google Drive can't store {them}", grouped(*n)));
            }
            1 => self.out_grey("  1 symlink skipped, Google Drive can't store it"),
            n => self.out_grey(&format!("  {} symlinks skipped, Google Drive can't store them", grouped(*n))),
        }
        if let Some(text) = ignoring.filter(|_| !self.watching_said) {
            self.out_grey(&text);
        }
        if items.is_empty() {
            return;
        }
        if self.progress.is_some() {
            // That is how it was set, so nothing is wrong.
            let (kept, items): (Vec<&Item>, Vec<&Item>) = items.iter().partition(|i| is_kept(&i.reason));
            let mut reasons: BTreeMap<&str, Vec<&Item>> = BTreeMap::new();
            for item in kept {
                reasons.entry(&item.reason).or_default().push(item);
            }
            for (reason, kept) in reasons {
                let (what, why) = reason.split_once(" (").unwrap_or((reason, ""));
                // All reasons are texts of our own.
                let what = KEPT.iter().find(|known| **known == what).copied().unwrap_or("left as it is");
                if !self.watching_said {
                    self.out(&kept_lines(&kept, what, why.trim_end_matches(')')));
                } else {
                    self.say_groups(&kept, |_| what);
                }
            }
            if items.is_empty() {
                return;
            }
            let failures: Vec<&Failure> = items.iter().filter_map(|i| self.failures.get(&key_of(&i.name))).collect();
            let all_failed = failures.len() == items.len();
            let failed = trouble(failures.into_iter()).filter(|_| all_failed);
            let title = failed.unwrap_or_else(|| {
                let one = items.len() == 1;
                if items.iter().all(|i| i.reason.ends_with(RESOLVE)) {
                    return format!("{} conflict{}", grouped(items.len()), if one { "" } else { "s" });
                }
                format!("{} item{} attention", grouped(items.len()), if one { " needs" } else { "s need" })
            });
            let lines = grouped_items(&items);
            let text = self.progress.as_ref().map(|p| p.problems(&title, &lines)).unwrap_or_default();
            self.out_timed(&text);
        } else {
            for Item { name, reason, .. } in items {
                let label = match () {
                    _ if reason.ends_with(RESOLVE) => "conflict",
                    _ if is_kept(reason) => "kept",
                    _ => "needs attention",
                };
                self.out(&format!("{label:<20} {name}: {reason}"));
            }
        }
    }

    /// Tell the progress display what there is to transfer.
    fn expect(&mut self, acts: &Actions) {
        if self.progress.is_none() {
            return;
        }
        let (mut up, mut down) = (Tally::default(), Tally::default());
        for (key, (action, _)) in acts.iter().filter(|(k, (a, _))| a.transfers() && self.backing_off(k).is_none()) {
            let (tally, side) = if matches!(action, Upload | MkdirRemote) { (&mut up, &self.l) } else { (&mut down, &self.r) };
            tally.add(matches!(action, MkdirRemote | MkdirLocal), side.get(key).map_or(0, |e| e.size));
        }
        let mut synced = Tally::default();
        for (key, entry) in &self.state.entries {
            if !acts.get(key).is_some_and(|(action, _)| action.transfers()) {
                synced.add(entry.kind == Kind::Dir, 0);
            }
        }
        if let Some(progress) = &mut self.progress {
            progress.expect(up, down, synced);
        }
    }

    fn remote_parent(&self, key: &str) -> Result<String> {
        match self.r.get(parent_of(key)) {
            _ if parent_of(key).is_empty() => Ok(self.remote.root_id.clone()),
            Some(parent) if parent.kind == Kind::Dir => Ok(parent.id.clone()),
            _ => Err(Error::item("its parent folder is not on Drive")),
        }
    }

    fn local_rel(&self, key: &str, name: &str) -> Result<String> {
        if self.taken.contains(key) {
            return Err(Error::item("something that was renamed or moved locally has the same name; rename one of them"));
        }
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
        // Below something that was moved locally and left like that, only Drive has the old path.
        let rel = if self.moved.is_empty() || key_of(&l.rel) == key { &l.rel } else { &r.rel };
        let entry = Entry { rel: rel.clone(), ino: l.ino, size: 0, ..r.clone() };
        if self.state.entries.get(key).is_some_and(|b| agreement(b, b) == agreement(&entry, &entry)) {
            return Ok(());
        }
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
        self.done(MkdirLocal, &rel, 0);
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
                // What is there already may be in another folder than here.
                let parent = if r.is_some() { String::new() } else { self.remote_parent(key)? };
                let fresh = self.remote.fresh.contains(&parent);
                let path = self.local.path(&l.rel)?;
                self.local.expect(Some(&l), &l.rel)?;
                let existing = r.map(|r| (r.id.clone(), self.remote.known(&r.id)));
                Ok(Job::Upload { path, name: name_of(&l.rel).into(), parent, fresh, existing })
            }
            (Download, l, Some(entry)) => {
                let rel = l.map_or_else(|| self.local_rel(key, name_of(&entry.rel)), |l| Ok(l.rel))?;
                let path = self.local.path(&rel)?;
                let file = temp_file(path.parent().unwrap())?;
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
                self.done(MkdirRemote, &rel, 0);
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
                self.done(Upload, &rel, self.l[key].size);
            }
            Done::Downloaded { rel, file } => {
                let now = self.local.replace_file(&rel, file, self.l.get(key))?;
                let bytes = now.size;
                self.l.insert(key.into(), now);
                self.agree(key)?;
                self.done(Download, &rel, bytes);
            }
        }
        Ok(())
    }

    /// Transfer files and create Drive folders, several at once. Only the network
    /// part runs in parallel. What belongs in a new folder waits for that folder,
    /// and for nothing else.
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
        let (jobs, waiting_jobs) = channel::<(String, Job, Option<Arc<Moving>>)>();
        let (waiting_jobs, drive) = (Mutex::new(waiting_jobs), self.remote.drive.clone());
        let work = |sender: Sender<(String, Checked<Done>)>| loop {
            let next = waiting_jobs.lock().unwrap().recv();
            let Ok((key, job, large)) = next else { return };
            carry(large);
            let outcome = catch_unwind(AssertUnwindSafe(|| job.run(&*drive)))
                .unwrap_or_else(|_| Err(Error::fatal("internal error during a transfer").into()));
            let _ = sender.send((key, outcome));
        };
        let (mut active, mut started, mut stop) = (0, false, None);
        // Folders still to be created, and what waits for each of them.
        let mut coming: HashSet<String> =
            queue.iter().filter(|(_, action)| *action == MkdirRemote).map(|(key, _)| key.clone()).collect();
        let mut blocked: HashMap<String, Vec<(String, Action)>> = HashMap::new();
        let (cursor, follow, feed) = (self.remote.next_page(), self.follow, self.remote.drive.clone());
        let pages = std::thread::scope(|scope| {
            // Drive reports all our own changes too, a few at a time. Reading them
            // meanwhile saves a long pause afterwards.
            let (finished, wait) = channel::<()>();
            let follower = cursor.map(|cursor| scope.spawn(move || follow_changes(&*feed, cursor, follow, &wait)));
            let mut hired = 0;
            // Downloads and larger files are limited by the connection, small
            // uploads by how many Drive accepts.
            let downloads = queue.iter().any(|(_, action)| *action == Download);
            let (mut large, mut large_down, mut down) = (HashSet::new(), HashSet::new(), HashSet::new());
            let mut medium = HashMap::new(); // and large ones, with the bytes under way
            let mut going = HashMap::new(); // what is being done with each item
            // With their place in the order.
            let (mut later, mut place) = ([const { VecDeque::<(u32, (String, Action))>::new() }; 4], 0);
            let jobs = jobs; // dropped at the end, which sends the workers home
            let mut draining: Option<Instant> = None;
            loop {
                if draining.is_some_and(|since| since.elapsed() >= self.drain) {
                    (draining, self.deadline) = (None, Some(Instant::now() + self.slice));
                }
                let room = self.remote.drive.room();
                while stop.is_none() && draining.is_none() && active < workers
                    && (downloads || active - large.len() < self.remote.drive.useful())
                {
                    let deadline = *self.deadline.get_or_insert_with(|| Instant::now() + self.slice);
                    if started && !(queue.is_empty() && later.iter().all(VecDeque::is_empty)) && self.time_is_up(deadline) {
                        draining = Some(Instant::now());
                        break;
                    }
                    let more = medium.len() < MEDIUM_AT_ONCE || medium.values().sum::<u64>() < room;
                    let free = [more && large.len() < LARGE_AT_ONCE, more,
                                large_down.len() < LARGE_AT_ONCE, down.len() < self.downloads.useful()];
                    let next = (0..later.len()).filter(|kind| free[*kind])
                        .filter_map(|kind| Some((later[kind].front()?.0, kind))).min();
                    let Some((key, action)) = next.and_then(|(_, kind)| later[kind].pop_front()).map(|(_, item)| item).or_else(|| queue.pop_front()) else { break };
                    let size = match action {
                        Upload => self.l[&key].size,
                        Download => self.r.get(&key).map_or(0, |r| r.size),
                        _ => 0,
                    };
                    let kind = match action {
                        Upload if size > LARGE => Some(Later::LargeUpload),
                        Upload if size > MEDIUM => Some(Later::Upload),
                        Download if size > LARGE => Some(Later::LargeDownload),
                        Download => Some(Later::Download),
                        _ => None,
                    };
                    if let Some(kind) = kind.filter(|kind| !free[*kind as usize]) {
                        place += 1;
                        later[kind as usize].push_back((place, (key, action)));
                        continue;
                    }
                    let parent = parent_of(&key);
                    if action != Download && !parent.is_empty() && !self.r.contains_key(parent) && !self.r.contains_key(&key) {
                        if coming.contains(parent) {
                            blocked.entry(parent.into()).or_default().push((key, action));
                        } else {
                            abandon(&key, &mut coming, &mut blocked); // already noted for its folder
                        }
                        continue;
                    }
                    if let Some(message) = self.backing_off(&key) {
                        abandon(&key, &mut coming, &mut blocked);
                        notes.insert(key, message);
                        continue;
                    }
                    match check_stop().and_then(|_| self.prepare(&key, action)) {
                        Ok(job) => {
                            if active == hired {
                                let (work, sender) = (&work, sender.clone());
                                scope.spawn(move || work(sender));
                                hired += 1;
                            }
                            match kind {
                                Some(Later::LargeUpload) => large.insert(key.clone()),
                                Some(Later::LargeDownload) => large_down.insert(key.clone()),
                                Some(Later::Download) => down.insert(key.clone()),
                                _ => false,
                            };
                            if action == Upload && size > MEDIUM {
                                medium.insert(key.clone(), size.min(PIECE));
                            }
                            let shown = self.progress.as_mut().and_then(|progress| {
                                let entry = if action == Download { self.r.get(&key) } else { self.l.get(&key) }?;
                                progress.start(&key, &entry.rel, entry.size)
                            });
                            going.insert(key.clone(), (action, Instant::now()));
                            jobs.send((key, job, shown)).expect("workers wait for jobs");
                            (active, started) = (active + 1, true);
                        }
                        Err(error) => {
                            abandon(&key, &mut coming, &mut blocked);
                            stop = self.note_failure(&key, error, notes).err();
                            self.failed_to(&key, action);
                        }
                    }
                }
                if active == 0 {
                    self.more |= draining.is_some();
                    break;
                }
                self.draw();
                let next = results.try_recv().or_else(|_| {
                    if let Err(error) = self.state.flush() {
                        stop.get_or_insert(error);
                    }
                    if self.progress.is_none() && draining.is_none() {
                        return results.recv().map_err(RecvTimeoutError::from);
                    }
                    results.recv_timeout(REDRAW.min(self.drain))
                });
                let (key, outcome) = match next {
                    Ok(result) => result,
                    Err(RecvTimeoutError::Timeout) => continue,
                    Err(RecvTimeoutError::Disconnected) => unreachable!("every transfer reports back"),
                };
                active -= 1;
                let (action, begun) = going.remove(&key).unzip();
                if let (true, true, Some(begun)) = (down.remove(&key), outcome.is_ok(), begun) {
                    self.downloads.ended(begun.elapsed(), self.options.parallel);
                }
                large.remove(&key);
                large_down.remove(&key);
                medium.remove(&key);
                if let Some(progress) = &mut self.progress {
                    progress.end(&key);
                }
                match self.finish(&key, outcome) {
                    Ok(()) => {
                        self.failures.remove(&key);
                        coming.remove(&key);
                        for item in blocked.remove(&key).into_iter().flatten().rev() {
                            queue.push_front(item);
                        }
                    }
                    Err(error) => {
                        abandon(&key, &mut coming, &mut blocked);
                        if let Err(error) = self.note_failure(&key, error, notes) {
                            stop.get_or_insert(error);
                        }
                        if let Some(action) = action {
                            self.failed_to(&key, action);
                        }
                    }
                }
            }
            drop(finished);
            follower.and_then(|f| f.join().ok()).unwrap_or_default()
        });
        self.remote.read_ahead(pages);
        stop.map_or(Ok(()), Err)
    }

    fn draw(&mut self) {
        if let Some(progress) = &mut self.progress {
            progress.draw(|| Mood { trouble: trouble(self.failures.values()), ..self.remote.drive.mood() });
        }
    }

    /// Look at both sides again soon if local files changed, otherwise less often,
    /// because the last few uploads of a round leave most connections idle.
    fn time_is_up(&self, deadline: Instant) -> bool {
        let now = Instant::now();
        now >= deadline && (self.noticed.load(Ordering::Relaxed) || now >= deadline + self.slice * 3)
    }

    fn preview_transfer(&mut self, key: &str, action: Action) -> Result<()> {
        if action == MkdirRemote {
            self.mkdir_remote(key)?;
        } else if action == Upload {
            if !self.r.contains_key(key) {
                self.remote_parent(key)?;
            }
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

    /// Delete items one by one, but many at the same time: the files first, then
    /// the folders from the bottom up. `sure` need not be in the trash on Drive.
    fn delete_items(&mut self, keys: Vec<&String>, acts: &Actions, sure: impl Fn(&Self, &str) -> bool, notes: &mut Reasons) -> Result<()> {
        let mut levels: BTreeMap<usize, Vec<Deletion>> = BTreeMap::new();
        for key in keys {
            if let Some(message) = self.backing_off(key) {
                notes.insert(key.clone(), message);
                continue;
            }
            let on_drive = acts[key].0 == DeleteRemote;
            let entry = if on_drive { &self.r[key] } else { &self.l[key] }.clone();
            let side = if on_drive {
                Side::Drive { path: place(&self.local.root, &self.path_here(key, &entry)), known: self.remote.known(&entry.id) }
            } else {
                Side::Local { id: self.state.entries.get(key).map(|b| b.id.clone()).unwrap_or_default() }
            };
            let level = if entry.kind == Kind::Dir { usize::MAX - depth(key) } else { 0 };
            levels.entry(level).or_default().push(Deletion { key: key.clone(), entry, side });
        }
        for level in levels.into_values() {
            self.delete_level(level, &sure, notes)?;
        }
        Ok(())
    }

    /// None of these holds another.
    fn delete_level(&mut self, items: Vec<Deletion>, sure: &impl Fn(&Self, &str) -> bool, notes: &mut Reasons) -> Result<()> {
        if !self.options.apply {
            for item in items {
                self.deleted(&item);
            }
            return Ok(());
        }
        self.side_by_side(items, |drive, item| item.run(drive), |s, item, outcome| {
            let outcome = match s.finish_deletion(&item, outcome, sure) {
                Ok(()) => {
                    s.failures.remove(&item.key);
                    s.recent.push_back(Instant::now());
                    Ok(())
                }
                Err(error) => s.note_failure(&item.key, error, notes),
            };
            s.count_deleted(1);
            outcome
        })
    }

    /// Delete many things at the same time: `run` asks Drive, on other threads, and
    /// `finish` records the outcome. After an error from `finish`, those already under
    /// way are completed and recorded, and no more are started.
    fn side_by_side<T: Send, A: Send>(&mut self, items: Vec<T>, run: impl Fn(&dyn Drive, &T) -> Checked<A> + std::marker::Sync,
                                      mut finish: impl FnMut(&mut Self, T, Checked<A>) -> Result<()>) -> Result<()> {
        let workers = self.delete_workers(items.len());
        let (queue, drive, halt) = (Mutex::new(items.into_iter()), self.remote.drive.clone(), AtomicBool::new(false));
        let work = |sender: Sender<(T, Checked<A>)>| loop {
            if halt.load(Ordering::Relaxed) || check_stop().is_err() {
                return;
            }
            let Some(item) = queue.lock().unwrap().next() else { return };
            let outcome = catch_unwind(AssertUnwindSafe(|| run(&*drive, &item)))
                .unwrap_or_else(|_| Err(Error::fatal("internal error during a deletion").into()));
            let _ = sender.send((item, outcome));
        };
        let mut stop = None;
        std::thread::scope(|scope| {
            let (sender, results) = channel();
            for _ in 0..workers {
                let (work, sender) = (&work, sender.clone());
                scope.spawn(move || work(sender));
            }
            drop(sender);
            loop {
                let next = results.try_recv().or_else(|_| {
                    if let Err(error) = self.state.flush() {
                        stop.get_or_insert(error);
                    }
                    results.recv()
                });
                let Ok((item, outcome)) = next else { break }; // all workers are done
                if let Err(error) = finish(self, item, outcome) {
                    stop.get_or_insert(error);
                }
                if stop.is_some() {
                    halt.store(true, Ordering::Relaxed);
                }
            }
        });
        stop.map_or_else(check_stop, Err)
    }

    fn delete_workers(&self, items: usize) -> usize {
        self.options.parallel.min(DELETE_AT_ONCE).clamp(1, items.max(1))
    }

    /// Show how far the deletions are, if there are many.
    fn count_deleted(&mut self, items: usize) {
        let Some(counting) = &mut self.counting else { return };
        counting.count += items;
        if counting.total >= 20 && counting.shown.elapsed() >= Duration::from_millis(500) {
            counting.shown = Instant::now();
            let text = format!("{}: {} of {}…", counting.what, grouped(counting.count), grouped(counting.total));
            if let Some(progress) = &mut self.progress {
                progress.meanwhile(&text, self.watching_said);
            }
        }
    }

    /// Record a deletion on Drive, or go ahead with a local one.
    fn finish_deletion(&mut self, item: &Deletion, outcome: Checked<Option<Gone>>, sure: &impl Fn(&Self, &str) -> bool) -> Result<()> {
        let why = self.remote.learn(outcome)?;
        match (&item.side, why) {
            (Side::Local { id }, Some(why)) => {
                self.remote.learn_gone(id, why);
                if why != Gone::Trashed && !sure(self, &item.key) {
                    return Err(Error::changed("Drive file is not in the trash"));
                }
                self.local.delete(&item.entry)?;
            }
            _ => {
                self.remote.trashed(&item.entry.id);
            }
        }
        self.state.forget(&item.key)?;
        self.deleted(item);
        Ok(())
    }

    fn deleted(&mut self, item: &Deletion) {
        let on_drive = matches!(item.side, Side::Drive { .. });
        if on_drive { &mut self.r } else { &mut self.l }.remove(&item.key);
        self.say_deleted(on_drive, item.entry.kind == Kind::Dir, &item.entry.rel, 1);
    }

    /// Delete whole folders on Drive where possible, many at the same time, from the
    /// top down. Returns the folders that need no more work in this pass.
    fn delete_remote_trees(&mut self, acts: &Actions, deletions: &BTreeSet<String>, notes: &mut Reasons)
        -> Result<HashSet<String>> {
        let going = |k: &&String| acts[*k].0 == DeleteRemote;
        let ids: HashSet<String> = deletions.iter().filter(going).map(|k| self.r[k].id.clone()).collect();
        // Those in the first set are done, or failed and are tried again later. Those in
        // the second must stay, but perhaps not all that is in them.
        let (mut done, mut opened) = (HashSet::<String>::new(), HashSet::<String>::new());
        if ids.is_empty() {
            return Ok(done);
        }
        let mixed = self.remote.mixed_folders(&ids);
        let mut fresh = !self.options.apply;
        loop {
            check_stop()?;
            // A folder sorts before its contents.
            let mut chosen: Vec<&String> = Vec::new();
            let mut taken: HashSet<&str> = HashSet::new();
            for key in deletions.iter().filter(going) {
                if opened.contains(key) || done.contains(key) || ancestors(key).any(|a| done.contains(a) || taken.contains(a)) {
                    continue;
                }
                let entry = &self.r[key];
                let filled = self.r.range(format!("{key}/")..format!("{key}0")).next().is_some();
                if entry.kind != Kind::Dir || !filled || mixed.contains(&entry.id) {
                    continue;
                }
                if let Some(message) = self.backing_off(key) {
                    notes.insert(key.clone(), message);
                    done.insert(key.clone());
                    continue;
                }
                taken.insert(key);
                chosen.push(key);
            }
            if chosen.is_empty() {
                return Ok(done);
            }
            if !std::mem::replace(&mut fresh, true) && self.remote.refresh()? {
                // Drive changed meanwhile: compare both sides again first.
                self.waiting += 1;
                done.extend(chosen.into_iter().cloned());
                return Ok(done);
            }
            if !self.options.apply {
                for key in chosen {
                    self.tree_deleted(key);
                    done.insert(key.clone());
                }
                continue;
            }
            let folders = chosen.into_iter().map(|key| {
                let entry = self.r[key].clone();
                let path = place(&self.local.root, &self.path_here(key, &entry));
                (key.clone(), entry, path)
            }).collect::<Vec<_>>();
            // Together they send no more requests at once than allowed.
            let each = (self.options.parallel / self.delete_workers(folders.len())).max(1);
            let trees = self.remote.trees(folders);
            self.side_by_side(trees, |drive, tree| tree.run(drive, each, &ids), |s, tree, outcome| {
                let outcome = s.remote.learn(outcome).and_then(|trashed| {
                    if trashed {
                        s.remote.tree_trashed(&tree);
                        s.state.forget_tree(&tree.key)?;
                        s.tree_deleted(&tree.key);
                        s.failures.remove(&tree.key);
                    }
                    Ok(trashed)
                });
                if matches!(outcome, Ok(false)) {
                    opened.insert(tree.key);
                    return Ok(());
                }
                done.insert(tree.key.clone());
                outcome.map_or_else(|error| s.note_failure(&tree.key, error, notes), |_| Ok(()))
            })?;
        }
    }

    /// This folder on Drive is gone, with everything in it.
    fn tree_deleted(&mut self, key: &str) {
        let (rel, keys) = (self.r[key].rel.clone(), keys_under(&self.r, key));
        for key in &keys {
            self.r.remove(key);
        }
        self.recent.extend(keys.iter().map(|_| Instant::now()));
        self.say_deleted(true, true, &rel, keys.len());
        self.count_deleted(keys.len());
    }

    /// Where this item from Drive was locally.
    fn path_here<'a>(&'a self, key: &str, entry: &'a Entry) -> &'a str {
        self.state.entries.get(key).map_or(&entry.rel, |b| &b.rel)
    }

    /// Is the item this path stood for still on Drive, under another name?
    fn is_on_drive(&self, key: &str, ids: &HashSet<String>) -> bool {
        self.state.entries.get(key).is_some_and(|b| ids.contains(&b.id))
    }
}

const INTO_ITSELF: &str = "the folder would have to move into itself";

/// Is this path the folder, or inside it?
fn is_within(path: &str, folder: &str) -> bool {
    path.strip_prefix(folder).is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
}

/// A path for the saved state, which finds things by their key.
fn own_rel<'a>(key: &'a str, rel: &'a str) -> &'a str {
    if key_of(rel) == key { rel } else { key }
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
            // It was deleted there, but this side is the one that counts.
            let again = self.options.direction == if on_drive { Direction::Upload } else { Direction::Download };
            match have.get(parent) {
                Some(e) if e.kind == Kind::Dir => {}
                Some(_) => return Err(Error::item(
                    "its new parent folder has the same name as a file on the other side")),
                None if self.is_held(parent) || !other.contains_key(parent)
                    || (self.state.entries.contains_key(parent) && !again) =>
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
        if self.r.get(parent_of(new_key)).is_some_and(|parent| is_within(&parent.rel, &self.r[old].rel)) {
            return Err(Error::item(INTO_ITSELF));
        }
        if new_key != old && self.r.contains_key(new_key) {
            return Err(Error::item("renamed locally, but the new name is taken on Drive"));
        }
        let (entry, new_rel) = (self.r[old].clone(), self.remote_rel(new_key, name));
        if self.options.apply {
            let parent = self.remote_parent(new_key)?;
            self.remote.rename(&entry, name, &parent)?;
        }
        self.say("move on Drive", &format!("{} -> {new_rel}", entry.rel));
        shift(&mut self.r, old, new_key, Some(&new_rel));
        self.state.rename(old, own_rel(new_key, &new_rel))
    }

    fn move_local(&mut self, old: &str, new_key: &str, name: &str) -> Result<()> {
        self.ensure_parent(new_key, false)?;
        if self.l.get(parent_of(new_key)).is_some_and(|parent| is_within(&parent.rel, &self.l[old].rel)) {
            return Err(Error::item(INTO_ITSELF));
        }
        if new_key != old && (self.l.contains_key(new_key) || self.busy.contains(new_key)) {
            return Err(Error::item("renamed on Drive, but the new name is taken locally"));
        }
        let (entry, new_rel) = (self.l[old].clone(), self.local_rel(new_key, name)?);
        if self.options.apply {
            self.local.expect(Some(&entry), &entry.rel)?;
            self.local.rename(&entry.rel, &new_rel)?;
        }
        self.say("move locally", &format!("{} -> {new_rel}", entry.rel));
        shift(&mut self.l, old, new_key, Some(&new_rel));
        self.state.rename(old, own_rel(new_key, &new_rel))
    }

    /// Handle renames and moves; return whether another pass is needed.
    ///
    /// Drive items are recognised by file ID. Local ones are recognised by
    /// inode, plus unchanged content for files.
    fn move_pass(&mut self, was: Option<Direction>) -> Result<bool> {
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
            if self.busy.contains(&key) || self.is_held(&key) || self.moved.contains_key(&key) {
                continue;
            }
            let Some(b) = self.state.entries.get(&key).cloned() else { continue }; // its folder moved
            let (l, r) = (self.l.get(&key), self.r.get(&key));
            if l.is_some_and(|l| l.kind != b.kind) || r.is_some_and(|r| r.kind != b.kind) {
                if by_id.contains_key(&b.id) {
                    // It moved, and something else took its place: they start afresh.
                    self.state.forget_tree(&key)?;
                    moved = true;
                }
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
                    self.state.rename(&key, own_rel(&l, &rel))?;
                    moved = true;
                    continue;
                }
                (lk, rk) = (l, r);
            }
            let (l_rel, r_rel) = (self.l[&lk].rel.clone(), self.r[&rk].rel.clone());
            let way = Way { direction: self.options.direction, was, asked: &self.state.asked };
            let leave = local_moved != remote_moved && way.leaves(local_moved);
            let ask = local_moved != remote_moved && !leave
                && way.asks(&b, if local_moved { Direction::Download } else { Direction::Upload });
            if (local_moved && remote_moved) || leave || ask {
                let asked = [&key, &lk, &rk].into_iter().find_map(|k| self.choice_for(k));
                match asked.map(|(from, choice)| (self.used.insert(from), choice).1) {
                    Some(Choice::Local) => {
                        self.state.rename(&key, own_rel(&rk, &r_rel))?;
                        (key, local_moved, remote_moved) = (rk.clone(), true, false);
                    }
                    Some(Choice::Remote) => {
                        self.state.rename(&key, own_rel(&lk, &l_rel))?;
                        (key, local_moved, remote_moved) = (lk.clone(), false, true);
                    }
                    Some(Choice::Both) if lk != rk => {
                        // They have nothing to do with each other any more.
                        self.state.forget_tree(&key)?;
                        moved = true;
                        continue;
                    }
                    _ if leave => {
                        // Go on as if it still were where it was, so that edits arrive.
                        let reason = if local_moved { "renamed or moved locally, not on Drive (direction = download)" }
                                     else { "renamed or moved on Drive, not locally (direction = upload)" };
                        let (side, from) = if local_moved { (&mut self.l, &lk) } else { (&mut self.r, &rk) };
                        if *from != key {
                            if side.contains_key(&key) {
                                continue;
                            }
                            shift(side, from, &key, None);
                            if local_moved {
                                self.taken.insert(from.clone());
                            }
                            moved = true;
                        }
                        self.moved.insert(key, reason.into());
                        continue;
                    }
                    _ if ask => {
                        let (from, to, side, way) = if local_moved { (&r_rel, &l_rel, "locally", "download") } else { (&l_rel, &r_rel, "on Drive", "upload") };
                        self.hold(&format!("renamed {side} while direction was {way}, from {from} to {to}{RESOLVE}"), [Some(&key), Some(&lk), Some(&rk)]);
                        continue;
                    }
                    _ => {
                        self.hold(&format!("renamed differently on each side ({l_rel} locally, {r_rel} on Drive){RESOLVE}"),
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
                let both = [&key, &lk, &rk].into_iter().find_map(|k| self.choice_for(k).filter(|(_, c)| *c == Choice::Both));
                if let (Error::Item(_), Some((from, _)), true) = (&error, both, lk != rk) {
                    // It cannot be moved, but each side can have both.
                    self.used.insert(from);
                    self.state.forget_tree(&key)?;
                    moved = true;
                    continue;
                }
                let error = match error {
                    Error::Item(text) => Error::item(format!("{text}; rename one of them, or use --resolve with both")),
                    other => other,
                };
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
    /// The --resolve choice for an item: its own, or that of the closest folder.
    fn choice_for(&self, key: &str) -> Option<(String, Choice)> {
        std::iter::once(key).chain(ancestors(key)).find_map(|k| self.resolve.get(k).map(|c| (k.to_string(), *c)))
    }

    /// Turn --resolve choices into actions. What was decided for an item stays
    /// decided until that is done, but only for the versions it was decided for.
    fn apply_choices(&mut self, acts: &mut Actions) -> Result<BTreeSet<String>> {
        let mut forced = BTreeSet::new();
        if self.resolve.is_empty() && self.decided.is_empty() {
            return Ok(forced);
        }
        let conflicts: Vec<String> =
            acts.iter().filter(|(_, (a, _))| matches!(a, Conflict | Missing | Ask | Left)).map(|(k, _)| k.clone()).collect();
        let mut settled: BTreeMap<String, (usize, Choice)> = BTreeMap::new();
        for key in conflicts {
            let (was, reason) = acts[&key];
            let version = |e: Option<&Entry>| e.map(|e| (e.kind, e.md5.clone()));
            let versions = (version(self.l.get(&key)), version(self.r.get(&key)));
            let (choice, new) = match self.decided.get(&key) {
                Some((choice, before)) if *before == versions => (*choice, false),
                Some(_) => continue, // changed since, so this is another conflict
                None => {
                    let Some((from, choice)) = self.choice_for(&key) else { continue };
                    let lacks = |choice| (choice == Choice::Local && versions.0.is_none()) || (choice == Choice::Remote && versions.1.is_none());
                    if was == Left && is_addition(reason) && lacks(choice) {
                        continue; // to choose the side without it does not mean to delete it
                    }
                    if from != key {
                        settled.entry(from.clone()).or_insert((0, choice)).0 += 1;
                    }
                    self.used.insert(from);
                    self.decided.insert(key.clone(), (choice, versions));
                    (choice, true)
                }
            };
            let action = match (self.l.get(&key).cloned(), self.r.get(&key).cloned(), choice) {
                (Some(_), Some(r), Choice::Both) => {
                    self.keep_both(&key)?;
                    if r.kind == Kind::Dir { MkdirLocal } else { Download }
                }
                (Some(l), Some(r), _) if l.kind != r.kind => {
                    if new {
                        self.out(&format!("cannot resolve        {}: one side is a folder; use 'both'", l.rel));
                    }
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
                (Some(l), None, Choice::Remote) if l.kind == Kind::Dir && was == Missing => {
                    if new {
                        self.out(&format!("cannot resolve        {}/: delete the local folder yourself if unwanted", l.rel));
                    }
                    continue;
                }
                (None, Some(r), Choice::Remote | Choice::Both) => if r.kind == Kind::Dir { MkdirLocal } else { Download },
                (l, _, _) => {
                    forced.insert(key.clone());
                    if l.is_some() { DeleteLocal } else { DeleteRemote }
                }
            };
            // Folders above were kept only because of this conflict.
            for above in ancestors(&key).filter(|a| acts.get(*a).is_some_and(|(a, _)| matches!(a, Kept | Left | Ask))).map(String::from).collect::<Vec<_>>() {
                match action {
                    Upload | MkdirRemote if !self.r.contains_key(&above) => {
                        acts.insert(above, (MkdirRemote, ""));
                    }
                    Download | MkdirLocal if !self.l.contains_key(&above) => {
                        acts.insert(above, (MkdirLocal, ""));
                    }
                    _ => self.waiting += usize::from(self.options.apply && new), // may be empty now
                }
            }
            acts.insert(key, (action, ""));
        }
        for (folder, (count, choice)) in settled {
            let keep = match choice {
                Choice::Local => "the local version",
                Choice::Remote => "the Drive version",
                Choice::Both => "both versions",
            };
            let s = if count == 1 { "" } else { "s" };
            self.out(&format!("Resolving {} conflict{s} in {folder}/: keeping {keep}", grouped(count)));
        }
        Ok(forced)
    }

    /// Everything was looked at: the choices are not meant for later conflicts.
    fn end_choices(&mut self) {
        self.decided.retain(|key, _| self.failures.contains_key(key));
        for key in std::mem::take(&mut self.used) {
            self.resolve.remove(&key);
        }
        if self.watching {
            self.report_unused();
            self.resolve.clear();
        }
    }

    fn report_unused(&mut self) -> bool {
        let unused: Vec<String> = self.resolve.keys().filter(|k| !self.used.contains(*k)).cloned().collect();
        for key in &unused {
            self.out(&format!("--resolve: no conflict at '{key}'"));
        }
        !unused.is_empty()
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

    /// Remember what it was that failed, if it did.
    fn failed_to(&mut self, key: &str, action: Action) {
        if let Some(failure) = self.failures.get_mut(key) {
            failure.action = Some(action);
        }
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
        self.failures.insert(key.into(), Failure { retry: Instant::now() + delay, delay, message, action: None });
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
        if self.watching_said && self.remote.must_list() {
            self.say_reading();
        }
        let needed = self.remote.refresh()? || local_changed || self.unfinished();
        if needed {
            self.reconcile()?;
        } else if self.remote.reading().is_none() {
            self.calm();
        }
        Ok(needed)
    }

    /// After an error: what we know of Drive may be out of date.
    fn interrupted(&mut self, error: &Error) {
        if !matches!(error, Error::Stopped) {
            self.remote.invalidate();
        }
        self.hide_progress();
    }

    /// While watching: Drive is read again, which can take a while.
    fn say_reading(&mut self) {
        if self.watching_said {
            self.rest(true);
        } else if self.deleting.is_none() && self.waiting == 0 {
            if let Some(progress) = &mut self.progress {
                progress.meanwhile(READING, true);
            }
        }
    }

    /// The first look at both sides can take a while.
    fn announce(&mut self) {
        if self.last_scan.is_none() {
            match &mut self.progress {
                Some(progress) => progress.meanwhile("Scanning local folder and Drive…", false),
                None => self.out("Scanning local folder and Drive…"),
            }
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

    /// What to ignore. If .driveignore is lost, its rules must not be: files that
    /// they protect, such as passwords, would be uploaded.
    fn rules(&mut self) -> Result<Vec<String>> {
        let running = !self.patterns.is_empty();
        let text = read_rules(&self.local.root)?;
        if running && text.is_some() && self.local.is_fresh(IGNORE_FILE) {
            self.waiting += 1; // perhaps it is only half written
            return Ok(self.patterns.clone());
        }
        let Some(text) = text else {
            if !running && self.rules_mark.as_ref().is_some_and(|mark| mark.exists()) {
                return Err(Error::fatal(format!("{IGNORE_FILE} is missing, but it was used last time.\n\
                    Put it back, or create an empty one to sync without it.")));
            }
            if !self.has_rules {
                return Ok(all_patterns("", &self.options.ignore));
            }
            // Some programs remove a file for a moment to save it.
            match self.rules_lost {
                Some(None) => {}
                Some(Some(since)) if since.elapsed() >= self.options.delete_wait => {
                    self.rules_lost = Some(None);
                    let text = format!("! {IGNORE_FILE} is missing\n    Still using the old rules. To remove them, create an empty {IGNORE_FILE}.");
                    let text = self.progress.as_ref().map_or(text.clone(), |p| p.yellow(&text));
                    self.out_timed(&text);
                }
                Some(Some(_)) => self.waiting += 1,
                None => {
                    self.rules_lost = Some(Some(Instant::now()));
                    self.waiting += 1;
                }
            }
            return Ok(self.patterns.clone());
        };
        if self.rules_lost.take() == Some(None) {
            let text = format!("✓ {IGNORE_FILE} is back, using its rules");
            let text = self.progress.as_ref().map_or(text.clone(), |p| p.green(&text));
            self.out_timed(&text);
        }
        let has_rules = rules_in(&text).next().is_some();
        if let Some(mark) = self.rules_mark.as_ref().filter(|_| self.options.apply && (!running || has_rules != self.has_rules)) {
            if has_rules {
                std::fs::write(mark, "")?;
            } else if mark.exists() {
                std::fs::remove_file(mark)?;
            }
        }
        self.has_rules = has_rules;
        Ok(all_patterns(&text, &self.options.ignore))
    }

    /// Ask Drive about everything that is gone from there, many at a time, before
    /// the plan needs the answers. Go from the top down: what is in a folder that
    /// was moved away need not be asked about.
    fn look_up_missing(&mut self) -> Result<()> {
        let mut levels: BTreeMap<usize, Vec<(&String, &str)>> = BTreeMap::new();
        for (key, b) in &self.state.entries {
            if !self.r.contains_key(key) && self.l.contains_key(key) && !self.busy.contains(key) && !self.held.contains_key(key) {
                levels.entry(depth(key)).or_default().push((key, &b.id));
            }
        }
        if levels.is_empty() {
            return Ok(());
        }
        let elsewhere: HashSet<&str> = self.r.values().map(|e| e.id.as_str()).collect();
        let mut kept: HashSet<&str> = self.held.keys().map(String::as_str).collect();
        for level in levels.into_values() {
            let level: Vec<_> = level.into_iter()
                .filter(|(key, id)| !elsewhere.contains(id) && !ancestors(key).any(|a| kept.contains(a))).collect();
            let ask: Vec<&str> = level.iter().map(|(_, id)| *id).filter(|id| !self.remote.knows_gone(id)).collect();
            if ask.len() >= 20 {
                if let Some(progress) = &mut self.progress {
                    progress.meanwhile(&format!("Checking {} files missing on Drive…", grouped(ask.len())), self.watching_said);
                }
            }
            self.remote.look_up_gone(&ask)?;
            for (key, id) in level {
                if self.remote.why_gone(id)? != Gone::Trashed {
                    kept.insert(key);
                }
            }
        }
        Ok(())
    }

    fn reconcile(&mut self) -> Result<()> {
        self.waiting = 0;
        if !std::mem::take(&mut self.more) {
            self.remote.fresh.clear();
        }
        self.deadline = None;
        self.noticed.store(false, Ordering::Relaxed);
        let patterns = self.rules()?;
        let scan = self.local.scan(&patterns)?;
        let view = self.remote.view(&patterns);
        (self.l, self.r, self.busy) = (scan.entries, view.entries, scan.busy);
        self.last_scan = Some(Instant::now());
        self.held = scan.held;
        self.held.extend(view.held);
        self.patterns = patterns;
        self.show_skipped(scan.skipped.into_iter().chain(view.skipped).collect());
        self.moved.clear();
        self.taken.clear();
        let direction = self.options.direction;
        let was = Some(self.state.direction).filter(|was| *was != direction && *was != Direction::Both);

        while self.move_pass(was)? {
            check_stop()?;
        }
        self.look_up_missing()?;
        let remote = &mut self.remote;
        let mut acts = plan(&self.l, &self.r, &self.state.entries, &self.held, &self.busy,
                            &Way { direction, was, asked: &self.state.asked }, |id| remote.why_gone(id))?;
        self.keep_folders_of_moved(&mut acts);
        self.remember_direction(&acts, was)?;
        let forced = self.apply_choices(&mut acts)?;
        let mut notes = self.held.clone();
        notes.extend(self.moved.clone());
        let deletions = self.allowed_deletions(&acts, &forced, &mut notes);
        self.waiting += self.busy.len();

        self.expect(&acts);

        // Local folders from the top down, deletions from the bottom up.
        let mut order: Vec<&String> = acts.keys().collect();
        order.sort_by_key(|k| if acts[*k].0.deletes() { (1, -(depth(k) as isize)) } else { (0, depth(k) as isize) });
        let (deleting, others): (Vec<&String>, Vec<&String>) = order.into_iter().partition(|k| acts[*k].0.deletes());
        let mut transfers = Vec::new();
        for key in others {
            check_stop()?;
            let (action, reason) = &acts[key];
            match action {
                Match => self.agree(key)?,
                Forget => self.state.forget(key)?,
                Conflict | Ask => {
                    notes.insert(key.clone(), format!("{reason}{RESOLVE}"));
                }
                Missing => {
                    notes.insert(key.clone(), format!("{reason}; use --resolve"));
                }
                Kept | Left => {
                    notes.insert(key.clone(), reason.to_string());
                }
                Upload | Download | MkdirRemote => transfers.push((key.clone(), *action)),
                MkdirLocal => self.step(key, &mut notes, |s| s.mkdir_local(key))?,
                Blocked | DeleteLocal | DeleteRemote => {}
            }
        }
        let transfers = arrange(&self.l, &self.r, transfers);
        if !transfers.is_empty() {
            if let Err(error) = self.transfer(transfers, &mut notes) {
                self.pending = self.news(&notes);
                return Err(error);
            }
        }
        if !self.more {
            // The line stays while we wait, instead of being drawn anew each time.
            if self.deleting.is_none() || self.progress.as_ref().is_some_and(Progress::is_open) {
                self.calm();
            }
            if let (Some(progress), Some(text)) = (&mut self.progress, &self.deleting) {
                progress.meanwhile(text, self.watching_said);
            }
        }
        let on_drive: HashSet<String> =
            if deletions.is_empty() { HashSet::new() } else { self.r.values().map(|e| e.id.clone()).collect() };
        // Deletions come last, once everything else is safe.
        let deletions = if self.more { BTreeSet::new() } else { deletions };
        let what = match deletions.iter().filter(|k| acts[*k].0 == DeleteRemote).count() {
            0 => "Deleting locally",
            n if n == deletions.len() => "Moving to the Drive trash",
            _ => "Deleting",
        };
        self.counting = Some(Counting { what, total: deletions.len(), count: 0, shown: Instant::now() });
        let trees = self.delete_remote_trees(&acts, &deletions, &mut notes)?;
        let single = deleting.into_iter().filter(|k| {
            deletions.contains(*k) && !trees.contains(*k) && !ancestors(k).any(|a| trees.contains(a))
        }).collect();
        self.delete_items(single, &acts, |s, key| forced.contains(key) || s.is_on_drive(key, &on_drive), &mut notes)?;
        self.failures.retain(|k, _| notes.contains_key(k));
        // A symlink that is skipped, or what is kept as was asked for, is no problem.
        self.problems = self.problems_in(&notes).filter(|(_, reason)| !is_kept(reason)).count();
        self.pending = News::default();
        // Deletions, for example, wait a few seconds. Say all of it together then,
        // but do not keep it back for long.
        self.unsettled = if self.waiting > 0 { self.unsettled + 1 } else { 0 };
        let later = self.more || (1..=5).contains(&self.unsettled);
        if !later {
            self.end_choices();
        }
        if later && self.progress.is_some() {
            self.pending = self.news(&notes);
            if !self.more && !self.watching_said && self.deleting.is_none() {
                if let Some(progress) = &mut self.progress {
                    progress.meanwhile("Verifying…", false);
                }
            }
        } else {
            let progress = self.progress.as_ref();
            let summary = progress.is_some_and(|p| !p.is_empty());
            if !self.more {
                let complete = self.waiting == 0;
                let listed = complete && !notes.is_empty() && self.last_notes.as_ref() == Some(&notes);
                let attention = if listed { self.problems_in(&notes).filter(|(_, reason)| !is_kept(reason)).count() } else { 0 };
                self.sum_up(complete && notes.is_empty() && !self.watching_said, attention);
            }
            self.show_notes(notes, summary);
            if self.watching && self.progress.is_some() && self.waiting == 0 && !self.watching_said {
                self.watching_said = true; // the last line says so, see `rest`
            }
            if self.waiting == 0 && !self.more {
                self.deleting = None; // done, so the last line may be shown again
            }
            self.standing = self.stand();
        }
        // Nothing below is needed until the next pass.
        (self.l, self.r) = (Entries::new(), Entries::new());
        self.state.flush()
    }

    /// Something that was moved into a folder is seen in its old place in this pass, but
    /// it would go with the folder.
    fn keep_folders_of_moved(&self, acts: &mut Actions) {
        let mut holding = HashSet::new();
        for (key, side) in self.moved.keys().flat_map(|key| [(key, &self.l), (key, &self.r)]) {
            let Some(real) = side.get(key).map(|e| key_of(&e.rel)).filter(|real| real != key) else { continue };
            holding.extend(ancestors(&real).map(String::from));
        }
        if holding.is_empty() {
            return;
        }
        for (key, act) in acts.iter_mut().filter(|(_, (a, _))| a.deletes()) {
            let on_drive = act.0 == DeleteRemote;
            let side = if on_drive { &self.r } else { &self.l };
            if side.get(key).is_some_and(|e| e.kind == Kind::Dir && holding.contains(&key_of(&e.rel))) {
                *act = holds_new(on_drive);
            }
        }
    }

    /// Save which way we sync, and what was left alone until now. It is asked about
    /// until both sides are the same.
    fn remember_direction(&mut self, acts: &Actions, was: Option<Direction>) -> Result<()> {
        let direction = self.options.direction;
        if was.is_none() && self.state.asked.is_empty() {
            return self.state.set_direction(direction, HashMap::new());
        }
        let mut asked = HashMap::new();
        for (key, b) in &self.state.entries {
            let unknown = self.busy.contains(key) || self.is_held(key);
            let act = acts.get(key).map(|(a, _)| *a);
            let before = self.state.asked.get(&b.id).copied().filter(|_| unknown || act.is_some_and(|a| a != Match));
            let now = was.filter(|_| unknown || act.is_some_and(|a| a == Ask || a.stuck()));
            let way = match (before, now) {
                (Some(before), Some(now)) if before != now => Some(Direction::Both),
                (before, now) => before.or(now),
            };
            if let Some(way) = way {
                // Rarely, two saved entries stand for the same thing on Drive.
                asked.entry(b.id.clone()).and_modify(|d| if *d != way { *d = Direction::Both }).or_insert(way);
            }
        }
        self.state.set_direction(direction, asked)
    }

    /// Decide which deletions may go ahead now, and explain the others.
    fn allowed_deletions(&mut self, acts: &Actions, forced: &BTreeSet<String>, notes: &mut Reasons)
        -> BTreeSet<String> {
        let mut wanted: BTreeSet<String> = acts.iter()
            .filter(|(k, (a, _))| a.deletes() && !forced.contains(*k)).map(|(k, _)| k.clone()).collect();
        let now = Instant::now();
        self.missing = wanted.iter().filter(|k| acts[*k].0 == DeleteRemote)
            .map(|k| (k.clone(), self.missing.get(k).copied().unwrap_or(now))).collect();
        self.announced.retain(|k| wanted.contains(k));
        self.deleting = None;
        if wanted.is_empty() {
            self.declined = None;
            return forced.clone();
        }
        if !self.options.delete {
            for key in &wanted {
                notes.insert(key.clone(), if acts[key].0 == DeleteRemote { KEPT_ON_DRIVE } else { KEPT_HERE }.into());
            }
            return forced.clone();
        }
        let mut hold = |keys: &BTreeSet<String>, text: &str| {
            for key in keys {
                let side = if acts[key].0 == DeleteRemote { "locally" } else { "on Drive" };
                notes.insert(key.clone(), format!("deleted {side}; {text}"));
            }
        };
        while self.recent.front().is_some_and(|t| t.elapsed() > RECENT) {
            self.recent.pop_front();
        }
        let tracked = self.state.entries.len() + self.recent.len();
        let over = wanted.len() + self.recent.len() > deletion_limit(tracked);
        if over && self.yes && self.progress.is_none() && !wanted.is_subset(&self.announced) {
            let (what, _) = self.describe(acts, &wanted);
            self.out_timed(&format!("{what}, allowed by --deletions always"));
            self.announced.clone_from(&wanted);
        }
        if over && !self.yes {
            self.hide_progress();
            if !self.options.apply {
                self.out(&format!("note: {} deletions is over the safety limit; --apply would ask first", wanted.len()));
            } else if self.declined.as_ref() != Some(&wanted) && self.ask(acts, &wanted, tracked) {
                // Approve exactly this set; anything new is counted afresh.
                self.recent.clear();
                self.declined = None;
            } else {
                hold(&wanted, "held by the deletion safety limit");
                self.declined = Some(wanted);
                return forced.clone();
            }
        } else if self.options.apply {
            if over {
                self.recent.clear();
                self.declined = None;
            }
            if self.progress.is_some() {
                let on_drive = wanted.iter().filter(|k| acts[*k].0 == DeleteRemote).count();
                let what = self.items(&wanted);
                self.deleting = Some(match on_drive {
                    0 => format!("Deleting {what} locally…"),
                    n if n == wanted.len() => format!("Moving {what} to the Drive trash…"),
                    _ => format!("Deleting {what}…"),
                });
            }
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

    fn ask(&mut self, acts: &Actions, wanted: &BTreeSet<String>, tracked: usize) -> bool {
        let (what, question) = self.describe(acts, wanted);
        let what = format!("! {what}");
        let what = self.progress.as_ref().map_or(what.clone(), |p| p.yellow(&what));
        self.out(&format!("{what}\n  {question}"));
        self.progress.iter_mut().for_each(Progress::lose_head);
        (self.options.confirm)(wanted.len(), tracked)
    }

    /// "52 items in photos/old"
    fn items(&self, wanted: &BTreeSet<String>) -> String {
        // They are sorted, so what the first and the last share, all of them do.
        let (Some(first), Some(last)) = (wanted.first(), wanted.last()) else { return String::new() };
        let name = self.r.get(first).or(self.l.get(first)).map_or(first.as_str(), |e| e.rel.as_str());
        if wanted.len() == 1 {
            return name.into();
        }
        let shared = first.split('/').zip(last.split('/')).take_while(|(a, b)| a == b).count();
        let folder = name.split('/').take(shared).collect::<Vec<_>>().join("/");
        let place = if folder.is_empty() { String::new() } else { format!(" in {folder}") };
        format!("{} items{place}", grouped(wanted.len()))
    }

    /// "52 items in photos/old were deleted locally", and what to ask about it.
    fn describe(&self, acts: &Actions, wanted: &BTreeSet<String>) -> (String, &'static str) {
        let on_drive = wanted.iter().filter(|k| acts[*k].0 == DeleteRemote).count();
        let (side, question) = match on_drive {
            0 => ("on Drive", "Delete them locally too? Copies are kept for a few days."),
            n if n == wanted.len() => ("locally", "Move them to the Drive trash too?"),
            _ => ("on one side", "Remove them from the other side too?"),
        };
        let were = if wanted.len() == 1 { "was" } else { "were" };
        (format!("{} {were} deleted {side}", self.items(wanted)), question)
    }

    fn show_skipped(&mut self, mut skipped: BTreeSet<String>) {
        // These never are synced, so there is nothing to tell.
        skipped.remove(crate::config::FILE);
        skipped.remove(IGNORE_FILE);
        if !skipped.is_empty() && skipped != self.last_skipped {
            let names: Vec<&str> = skipped.iter().take(10).map(String::as_str).collect();
            let more = if skipped.len() > 10 { format!(" and {} more", skipped.len() - 10) } else { String::new() };
            if self.progress.is_some() {
                self.ignoring = Some(format!("  Ignoring {}{more}", names.join(", ")));
            } else {
                self.out(&format!("ignoring: {}{more}", names.join(", ")));
            }
        }
        self.last_skipped = skipped;
    }

    /// A symlink that is of no concern: nothing on Drive belongs to it.
    fn is_symlink(&self, key: &str, reason: &str) -> bool {
        reason == SYMLINK && !self.name_symlinks && !self.state.entries.contains_key(key) && !self.r.contains_key(key)
    }

    /// The notes that name a problem.
    fn problems_in<'a>(&'a self, notes: &'a Reasons) -> impl Iterator<Item = (&'a String, &'a String)> {
        notes.iter().filter(|(key, reason)| !self.is_symlink(key, reason))
    }

    /// What needs attention, unless it is the same as last time. While watching,
    /// only what is new.
    fn news(&self, notes: &Reasons) -> News {
        let mut news = News::default();
        if self.last_notes.as_ref() == Some(notes) {
            return news;
        }
        let last = self.last_notes.as_ref().filter(|_| self.watching_said);
        for (key, reason) in notes {
            if self.is_symlink(key, reason) {
                news.symlinks += usize::from(!last.is_some_and(|last| last.contains_key(key)));
                continue;
            }
            if last.is_some_and(|last| last.get(key) == Some(reason)) {
                continue;
            }
            let rel = |side: &Entries| side.get(key).map(|e| e.rel.clone());
            let name = self.local.names.get(key).or(self.remote.names.get(key)).cloned()
                .or_else(|| rel(&self.l)).or_else(|| rel(&self.r)).or_else(|| rel(&self.state.entries))
                .unwrap_or_else(|| key.clone());
            let folder = [&self.l, &self.r, &self.state.entries].iter().find_map(|side| side.get(key)).is_some_and(|e| e.kind == Kind::Dir);
            news.items.push(Item { name, folder, reason: reason.clone() });
        }
        news
    }

    /// What is in sync, and what is not.
    fn stand(&self) -> Standing {
        let Some(notes) = self.last_notes.as_ref().filter(|_| self.watching && self.progress.is_some()) else { return Standing::default() };
        let (files, folders) = self.in_sync(notes);
        let wrong = || self.problems_in(notes).filter(|(_, reason)| !is_kept(reason));
        let conflicts = wrong().filter(|(_, reason)| reason.ends_with(RESOLVE)).count();
        Standing { files, folders, conflicts, troubles: wrong().count() - conflicts }
    }

    /// Files and folders that are the same on both sides.
    fn in_sync(&self, notes: &Reasons) -> (usize, usize) {
        let both = self.state.entries.iter().filter(|(key, _)| !notes.get(*key).is_some_and(|reason| is_kept(reason)));
        both.fold((0, 0), |(files, folders), (_, e)| if e.kind == Kind::Dir { (files, folders + 1) } else { (files + 1, folders) })
    }

    /// `summary`: what was transferred has just been summed up.
    fn show_notes(&mut self, notes: Reasons, summary: bool) {
        let changed = self.last_notes.as_ref() != Some(&notes);
        let news = self.news(&notes);
        // While watching, only say so once a problem has been solved.
        // Deletions that are kept to one side, as was asked for, are no problem.
        let wrong = |notes: &Reasons| self.problems_in(notes).any(|(_, reason)| !is_kept(reason));
        let solved = !self.watching_said || self.last_notes.as_ref().is_some_and(wrong);
        if changed && solved && !wrong(&notes) && self.waiting == 0 && !self.more && !summary {
            if let Some(progress) = &self.progress {
                let (files, folders) = self.in_sync(&notes);
                let text = progress.green(&format!("✓ In sync: {}, {}", count(files, "file"), count(folders, "folder")));
                self.out_timed(&text);
            } else {
                self.out(if self.options.apply { "In sync." } else { "Preview complete." });
            }
        }
        self.list(&news);
        self.say_back(&notes);
        self.last_notes = Some(notes);
    }
}

/// "2 files could not be uploaded"
fn trouble<'a>(failures: impl Iterator<Item = &'a Failure>) -> Option<String> {
    let failures: Vec<&Failure> = failures.collect();
    let all = |wanted: &[Action]| failures.iter().all(|f| f.action.is_some_and(|a| wanted.contains(&a)));
    let verb = match () {
        _ if failures.is_empty() => return None,
        _ if all(&[Upload, MkdirRemote]) => "uploaded",
        _ if all(&[Download]) => "downloaded",
        _ => "synced",
    };
    let what = if all(&[Upload, Download]) { "file" } else { "item" };
    Some(format!("{} {what}{} could not be {verb}", failures.len(), if failures.len() == 1 { "" } else { "s" }))
}

/// "1,200 files"
fn count(n: usize, what: &str) -> String {
    format!("{} {what}{}", grouped(n), if n == 1 { "" } else { "s" })
}

const READING: &str = "Reading the Drive folder again…";
const HOW_TO_STOP: &str = "Ctrl+C to stop";

/// How both sides were after the last look at them.
#[derive(Clone, Copy, Default)]
struct Standing {
    files: usize,
    folders: usize,
    conflicts: usize,
    /// Other items that need attention.
    troubles: usize,
}

/// How far the deletions are.
struct Counting {
    what: &'static str,
    total: usize,
    count: usize,
    shown: Instant,
}

// Running until done

pub type Sleep<'a> = &'a dyn Fn(Duration) -> Result<()>;

/// Run action, waiting out temporary outages with a growing delay.
pub fn persist<T>(attempts: Option<u32>, sleep: Sleep, mut action: impl FnMut() -> Result<T>) -> Result<T> {
    persist_with(&mut (), attempts, sleep, |_| action(), |_, outage| print_outage(outage))
}

/// Why Drive cannot be reached, and when it is tried again. None once it can be.
type Outage<'a> = Option<(&'a str, Duration)>;

fn print_outage(outage: Outage) {
    match outage {
        Some((why, delay)) => println!("Drive unavailable ({why}); retrying in {}s...", delay.as_secs()),
        None => println!("Reconnected to Drive."),
    }
}

fn persist_with<C, T>(with: &mut C, attempts: Option<u32>, sleep: Sleep, mut action: impl FnMut(&mut C) -> Result<T>,
                      say: impl Fn(&mut C, Outage)) -> Result<T> {
    let (mut delay, mut tries) = (Duration::from_secs(5), 0);
    loop {
        match action(with) {
            Err(Error::Temporary(why)) => {
                tries += 1;
                if attempts.is_some_and(|max| tries >= max) {
                    return Err(Error::Temporary(why));
                }
                delay = (delay * 2).min(LONGEST_OUTAGE_WAIT);
                say(with, Some((&why, delay)));
                sleep(delay)?;
            }
            Ok(value) => {
                if tries > 0 {
                    say(with, None);
                }
                return Ok(value);
            }
            Err(e) => return Err(e),
        }
    }
}

/// How often to look whether the settings changed, at least.
const SETTINGS: Duration = Duration::from_secs(5);
/// How often to look whether Drive was read. What takes no longer is not shown.
const SOON: Duration = Duration::from_secs(1);

/// Check Drive at every interval, and local files when they change, until stopped or
/// until the settings change. Returns what to say about that.
pub fn watch(sync: &mut Sync, changes: &mut dyn LocalChanges, interval: Duration, sleep: Sleep) -> Result<String> {
    let (mut local_changed, mut hurried) = (true, 0);
    loop {
        persist_with(sync, None, sleep, |sync| {
            sync.check(local_changed).inspect_err(|e| sync.interrupted(e))
        }, Sync::say_outage)?;
        // Look again soon if something is unfinished, but not forever.
        hurried = if sync.waiting > 0 { hurried + 1 } else { 0 };
        let soon = sync.local.settle + Duration::from_millis(100);
        if let Some(text) = sync.new_settings()? {
            return Ok(text);
        }
        if sync.more {
            local_changed = changes.wait(Instant::now(), &sync.patterns)?;
            continue;
        }
        let pause = if (1..=5).contains(&hurried) { interval.min(soon) } else { interval };
        let end = Instant::now() + pause;
        loop {
            // Notice new settings in time, even if Drive is checked only rarely, and
            // that Drive was read in the background.
            let reading = sync.remote.reading();
            if reading.is_some_and(|time| time >= SOON) {
                sync.say_reading();
            } else {
                sync.rest(false);
            }
            let most = if reading.is_some() { SOON } else { SETTINGS };
            let piece = if reading.is_some() || sync.settings.is_some() { end.min(Instant::now() + most) } else { end };
            local_changed = changes.wait(piece, &sync.patterns)?;
            if piece == end || (local_changed && changes.knows()) || sync.remote.has_read() {
                break;
            }
            if let Some(text) = sync.new_settings()? {
                return Ok(text);
            }
        }
    }
}

/// Preview, or sync until nothing is left to do. True means all is well.
pub fn run_once(sync: &mut Sync, sleep: Sleep) -> Result<bool> {
    let mut passes = 0;
    loop {
        persist(Some(5), sleep, || {
            sync.cycle().inspect_err(|e| sync.interrupted(e)) // an interrupted request may have succeeded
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
    let unused = sync.report_unused();
    Ok(sync.problems == 0 && sync.waiting == 0 && !unused)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn deletions_on_one_side_are_shown_by_folder() {
        let shown = |names: &[&str]| {
            let items: Vec<Item> = names.iter()
                .map(|n| Item { name: n.trim_end_matches('/').into(), folder: n.ends_with('/'), reason: String::new() }).collect();
            kept_lines(&items.iter().collect::<Vec<_>>(), "gone", "deletions = never")
        };
        assert_eq!(shown(&["a/f"]), "  a/f gone (deletions = never)");
        assert_eq!(shown(&["a/b/"]), "  a/b/ gone (deletions = never)");
        assert_eq!(shown(&["a/b/", "a/b/1", "a/b/c/", "a/b/c/2"]), "  a/b/ gone (4 items, deletions = never)");
        assert_eq!(shown(&["1", "2", "3", "4"]), "  4 files gone (deletions = never)");
        assert_eq!(shown(&["a/1", "a/2", "a/3", "a/4"]), "  4 files in a/ gone (deletions = never)");
        assert_eq!(shown(&["m/long/", "m/long/1", "m/b/", "t/1", "t/2", "t/3", "t/4", "x"]),
                   "  8 items gone (deletions = never):\n    m/b/     1 item\n    m/long/  2 items\n    t/       4 files\n    x");
        // The largest are named, in the order of their names.
        assert_eq!(shown(&["a/", "b/", "c/", "d/", "e/", "f/", "g/", "g/1", "g/2", "f/1"]),
                   "  10 items gone (deletions = never):\n    a/  1 item\n    b/  1 item\n    c/  1 item\n    f/  2 items\n    g/  3 items\n    and 2 more");
    }

    #[test]
    fn many_alike_make_one_line() {
        let lines = |names: &[(&str, &str)]| {
            let items: Vec<Item> = names.iter()
                .map(|(n, r)| Item { name: n.trim_end_matches('/').into(), folder: n.ends_with('/'), reason: r.to_string() }).collect();
            grouped_items(&items.iter().collect::<Vec<_>>()).into_iter().map(|(n, r)| format!("{n}: {r}")).collect::<Vec<_>>()
        };
        let many = |n: usize, path: &str| (0..n).map(|i| path.replace('#', &i.to_string())).collect::<Vec<_>>();
        let with = |names: &[String]| lines(&names.iter().map(|n| (n.as_str(), "x")).collect::<Vec<_>>());
        assert!(lines(&[]).is_empty());
        assert_eq!(with(&many(3, "t/#")), ["t/0: x", "t/1: x", "t/2: x"]);
        assert_eq!(with(&many(1200, "t/#")), ["1,200 files in t/: x"]);
        assert_eq!(with(&many(4, "#")), ["4 files: x"]);
        assert_eq!(with(&many(4, "t/a#/f")), ["4 files in t/: x"]);
        assert_eq!(with(&many(4, "t/a/b/f#")), ["4 files in t/a/b/: x"]);
        assert_eq!(with(&[many(4, "t/f#"), vec!["t/".into()]].concat()), ["t/ and the 4 files in it: x"]);
        assert_eq!(with(&[many(4, "t/f#"), vec!["t/sub/".into(), "t/".into()]].concat()), ["t/ and the 5 items in it: x"]);
        assert_eq!(with(&[many(4, "t/f#"), vec!["n/a".into(), "top/".into()]].concat()), ["n/a: x", "4 files in t/: x", "top/: x"]);
        assert_eq!(with(&many(11, "d#/f")), ["11 files: x"]);
        let mut mixed: Vec<(&str, &str)> = vec![("t/1", "x"), ("t/2", "y"), ("t/3", "x"), ("t/4", "x"), ("t/5", "x")];
        assert_eq!(lines(&mixed), ["4 files in t/: x", "t/2: y"]);
        mixed.truncate(3);
        assert_eq!(lines(&mixed), ["t/1: x", "t/3: x", "t/2: y"]);
    }
}
