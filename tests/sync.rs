//! Sync behaviour against an in-memory Drive. No network, no login.

use gdmon::drive::{path_of, Changes, Drive, Meta, Update, FOLDER};
use gdmon::config::Direction;
use gdmon::error::{Error, Result};
use gdmon::local::Local;
use gdmon::progress::Progress;
use gdmon::remote::Remote;
use gdmon::state::State;
use gdmon::sync::{deletion_limit, run_once, watch, Choice, Options, Sync};
use gdmon::watch::LocalChanges;
use md5::{Digest, Md5};
use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::Write;
#[cfg(unix)]
use std::os::unix::fs::{symlink, PermissionsExt};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering::SeqCst};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant, SystemTime};

/// Windows has two kinds of links; it only allows them to administrators and in developer mode.
#[cfg(windows)]
fn symlink(to: impl AsRef<Path>, link: PathBuf) -> std::io::Result<()> {
    use std::os::windows::fs::{symlink_dir, symlink_file};
    if link.parent().unwrap().join(&to).is_dir() { symlink_dir(to, link) } else { symlink_file(to, link) }
}

/// Let nobody read this file for as long as the result is kept.
fn close(path: &Path) -> impl Sized {
    #[cfg(unix)]
    return fs::set_permissions(path, fs::Permissions::from_mode(0)).unwrap();
    #[cfg(windows)]
    return std::os::windows::fs::OpenOptionsExt::share_mode(fs::File::options().read(true), 0).open(path).unwrap();
}

type Tree = BTreeMap<String, Option<String>>;
type Hook = Box<dyn Fn() -> Result<()>>;

fn md5(data: &str) -> String {
    Md5::digest(data).iter().map(|b| format!("{b:02x}")).collect()
}

#[derive(Default)]
struct Fake {
    items: RefCell<BTreeMap<String, Meta>>,
    data: RefCell<BTreeMap<String, String>>,
    log: RefCell<Vec<String>>,
    calls: RefCell<Vec<&'static str>>,
    after_upload: RefCell<Option<Hook>>,
    after_changes: RefCell<Option<Hook>>,
    before_update: RefCell<Option<Hook>>,
    look_delay: AtomicU64,
    looking: AtomicUsize,
    /// How long it takes to list a folder.
    list_delay: AtomicU64,
    most_looking: AtomicUsize,
    refuse: RefCell<Option<String>>,
    /// This is reported again and again, more often than anyone can read it.
    flood: RefCell<Option<String>>,
    /// The nth creation arrives late: its reply is lost, and the item is there only
    /// when the app creates something again.
    late_in: Cell<i32>,
    late: RefCell<Option<(String, String, Option<String>, String)>>,
    /// The number of the last reserved ID.
    ids: Cell<usize>,
    /// Nothing answers until this is cleared.
    offline: Rc<Cell<bool>>,
    /// What is in a folder in the trash is not marked as such yet, when asked about.
    late_trash: Cell<bool>,
    /// How long each transfer takes, how many are running, and the most at once.
    delay: AtomicU64,
    active: AtomicUsize,
    peak: AtomicUsize,
    /// How many uploads at once are of use; 0 stands for any number.
    useful: AtomicUsize,
    /// The same in bytes.
    room: AtomicU64,
}

impl Fake {
    fn new() -> Rc<Self> {
        let fake = Fake::default();
        fake.items.borrow_mut().insert("ROOT".into(), Meta {
            id: "ROOT".into(), name: "Top".into(), mime: FOLDER.into(), ..Meta::default()
        });
        Rc::new(fake)
    }

    // What a person does on the Drive website
    fn put(&self, name: &str, data: Option<&str>, parent: &str) -> String {
        let id = format!("id{:04}", self.items.borrow().len() + self.log.borrow().len());
        self.put_as(&id, name, data, parent);
        id
    }
    fn put_as(&self, id: &str, name: &str, data: Option<&str>, parent: &str) {
        let mime = if data.is_some() { "text/plain" } else { FOLDER };
        self.items.borrow_mut().insert(id.into(), Meta {
            id: id.into(), name: name.into(), mime: mime.into(), parents: vec![parent.into()], ..Meta::default()
        });
        if let Some(data) = data {
            self.data.borrow_mut().insert(id.into(), data.into());
        }
        self.log.borrow_mut().push(id.into());
    }
    /// What the app creates. Like Drive, take each ID only once.
    fn create(&self, id: &str, name: &str, data: Option<&str>, parent: &str) -> Result<Meta> {
        if let Some((id, name, data, parent)) = self.late.borrow_mut().take() {
            self.put_as(&id, &name, data.as_deref(), &parent);
        }
        if self.items.borrow().contains_key(id) {
            return Err(Error::Http(409, "A file already exists with the provided ID.".into()));
        }
        self.late_in.set(self.late_in.get() - 1);
        if self.late_in.get() == 0 {
            *self.late.borrow_mut() = Some((id.into(), name.into(), data.map(String::from), parent.into()));
            return Err(Error::Temporary("lost".into()));
        }
        self.put_as(id, name, data, parent);
        Fake::hook(&self.after_upload)?;
        Ok(self.public(id).unwrap())
    }
    fn file(&self, name: &str, data: &str) -> String {
        self.put(name, Some(data), "ROOT")
    }
    fn folder(&self, name: &str) -> String {
        self.put(name, None, "ROOT")
    }
    fn change(&self, id: &str, f: impl FnOnce(&mut Meta)) {
        f(self.items.borrow_mut().get_mut(id).unwrap());
        self.log.borrow_mut().push(id.into());
    }
    fn write(&self, id: &str, data: &str) {
        self.data.borrow_mut().insert(id.into(), data.into());
        self.log.borrow_mut().push(id.into());
    }
    fn trash(&self, id: &str) {
        self.change(id, |m| m.trashed = true);
    }
    fn rename(&self, id: &str, name: &str) {
        self.change(id, |m| m.name = name.into());
    }
    fn erase(&self, id: &str) {
        self.items.borrow_mut().remove(id);
        self.data.borrow_mut().remove(id);
        self.log.borrow_mut().push(id.into());
    }

    fn in_trash(&self, id: &str) -> bool {
        self.items.borrow().get(id).is_some_and(|m| m.trashed || m.parents.iter().any(|p| self.in_trash(p)))
    }
    fn public(&self, id: &str) -> Option<Meta> {
        let mut m = self.items.borrow().get(id)?.clone();
        m.trashed = self.in_trash(id);
        if let Some(data) = self.data.borrow().get(id) {
            (m.md5, m.size) = (Some(md5(data)), data.len() as u64);
        }
        Some(m)
    }
    fn live(&self) -> Vec<Meta> {
        let ids: Vec<String> = self.items.borrow().keys().filter(|i| *i != "ROOT").cloned().collect();
        ids.iter().filter(|i| !self.in_trash(i)).filter_map(|i| self.public(i)).collect()
    }
    fn find(&self, name: &str) -> String {
        let found: Vec<Meta> = self.live().into_iter().filter(|m| m.name == name).collect();
        assert_eq!(found.len(), 1, "{name}: {found:?}");
        found[0].id.clone()
    }
    fn tree(&self) -> Tree {
        fn walk(fake: &Fake, parent: &str, prefix: &str, out: &mut Tree) {
            for m in fake.live().into_iter().filter(|m| m.parents.iter().any(|p| p == parent)) {
                let rel = format!("{prefix}{}", m.name);
                out.insert(rel.clone(), fake.data.borrow().get(&m.id).cloned());
                walk(fake, &m.id, &format!("{rel}/"), out);
            }
        }
        let mut out = Tree::new();
        walk(self, "ROOT", "", &mut out);
        out.retain(|_, data| data.as_deref() != Some(RULES));
        out
    }
    fn online(&self) -> Result<()> {
        if self.offline.get() { Err(Error::Temporary("offline".into())) } else { Ok(()) }
    }
    /// The nth creation arrives, but its reply is lost, and perhaps the
    /// connection with it.
    fn lose_reply(&self, nth: i32, offline: bool) {
        let (left, line) = (Cell::new(nth), self.offline.clone());
        *self.after_upload.borrow_mut() = Some(Box::new(move || {
            left.set(left.get() - 1);
            if left.get() != 0 { return Ok(()) }
            line.set(offline);
            Err(Error::Temporary("lost".into()))
        }));
    }
    fn hook(hook: &RefCell<Option<Hook>>) -> Result<()> {
        hook.borrow().as_ref().map_or(Ok(()), |f| f())
    }
}

/// Lets the sync use the fake from several threads.
struct Shared {
    fake: Rc<Fake>,
    turn: Mutex<()>,
}

// SAFETY: transfers reach the fake only through `fake()`, which admits one
// thread at a time. The test itself touches the fake only between calls into
// the sync, when no transfer is running, or from hooks that run inside a turn.
unsafe impl Send for Shared {}
unsafe impl std::marker::Sync for Shared {}

struct Turn<'a>(&'a Fake, #[allow(dead_code)] MutexGuard<'a, ()>);

impl std::ops::Deref for Turn<'_> {
    type Target = Fake;
    fn deref(&self) -> &Fake {
        self.0
    }
}

impl Shared {
    fn fake(&self) -> Turn<'_> {
        let guard = self.turn.lock().unwrap_or_else(|p| p.into_inner());
        Turn(&self.fake, guard)
    }
    /// Spend time on a transfer without blocking the others.
    fn transfer_time(&self) {
        // Atomics only, so no turn is needed.
        let fake = &self.fake;
        let active = fake.active.fetch_add(1, SeqCst) + 1;
        fake.peak.fetch_max(active, SeqCst);
        std::thread::sleep(Duration::from_millis(fake.delay.load(SeqCst)));
        fake.active.fetch_sub(1, SeqCst);
    }
}

impl Drive for Shared {
    fn useful(&self) -> usize {
        match self.fake.useful.load(SeqCst) { 0 => usize::MAX, n => n }
    }
    fn room(&self) -> u64 {
        match self.fake.room.load(SeqCst) { 0 => u64::MAX, n => n }
    }
    fn children(&self, folder: &str, name: Option<&str>) -> Result<Vec<Meta>> {
        if name.is_none() {
            std::thread::sleep(Duration::from_millis(self.fake.list_delay.load(SeqCst)));
        }
        let fake = self.fake();
        fake.calls.borrow_mut().push("list");
        fake.online()?;
        Ok(fake.live().into_iter().filter(|m| m.parents.iter().any(|p| p == folder)
            && name.is_none_or(|n| n.to_lowercase() == m.name.to_lowercase())).collect())
    }
    fn get_dated(&self, id: &str) -> Result<Option<(Meta, [String; 2])>> {
        Ok(self.get(id)?.map(|meta| (meta, ["2024-05-03T12:00:00.000Z".into(), "2025-06-04T12:00:00.000Z".into()])))
    }
    fn get(&self, id: &str) -> Result<Option<Meta>> {
        let looking = self.fake.looking.fetch_add(1, SeqCst) + 1;
        self.fake.most_looking.fetch_max(looking, SeqCst);
        std::thread::sleep(Duration::from_millis(self.fake.look_delay.load(SeqCst)));
        self.fake.looking.fetch_sub(1, SeqCst);
        let fake = self.fake();
        fake.calls.borrow_mut().push("get");
        fake.online()?;
        let id = if id == "root" { "ROOT" } else { id };
        let own = fake.items.borrow().get(id).is_some_and(|m| m.trashed);
        Ok(fake.public(id).map(|m| Meta { trashed: if fake.late_trash.get() { own } else { m.trashed }, ..m }))
    }
    fn start_cursor(&self) -> Result<String> {
        let fake = self.fake();
        fake.calls.borrow_mut().push("start");
        let at = fake.log.borrow().len();
        Ok(at.to_string())
    }
    fn changes(&self, cursor: &str) -> Result<Changes> {
        let fake = self.fake();
        fake.calls.borrow_mut().push("changes");
        if let Some(id) = &*fake.flood.borrow() {
            (0..4).for_each(|_| fake.log.borrow_mut().push(id.clone()));
        }
        // Two changes per page, to exercise paging.
        let log = fake.log.borrow().clone();
        let Some(from) = cursor.parse::<usize>().ok().filter(|at| *at <= log.len()) else {
            return Err(Error::Http(400, "Invalid Value".into()));
        };
        let to = log.len().min(from + 2);
        let items = log[from..to].iter().map(|id| (id.clone(), fake.public(id))).collect();
        if to == log.len() {
            Fake::hook(&fake.after_changes)?;
        }
        Ok(Changes { items, cursor: to.to_string(), more: to < log.len() })
    }
    fn new_id(&self) -> Result<String> {
        let fake = self.fake();
        fake.online()?;
        fake.ids.set(fake.ids.get() + 1);
        Ok(format!("new{:04}", fake.ids.get()))
    }
    fn create_folder(&self, id: &str, name: &str, parent: &str) -> Result<Meta> {
        self.transfer_time();
        let fake = self.fake();
        fake.calls.borrow_mut().push("create");
        fake.online()?;
        assert_eq!(fake.items.borrow()[parent].mime, FOLDER, "created inside a file");
        if fake.refuse.borrow().as_deref() == Some(name) {
            return Err(Error::Http(403, "not allowed".into()));
        }
        fake.create(id, name, None, parent)
    }
    fn create_file(&self, id: &str, path: &Path, name: &str, parent: &str) -> Result<Meta> {
        if name.starts_with("slow") {
            std::thread::sleep(Duration::from_secs(5)); // enough for slow computers
        }
        self.transfer_time();
        let fake = self.fake();
        fake.calls.borrow_mut().push("create");
        fake.online()?;
        assert_eq!(fake.items.borrow()[parent].mime, FOLDER, "created inside a file");
        if fake.refuse.borrow().as_deref() == Some(name) {
            return Err(Error::Http(403, "not allowed".into()));
        }
        fake.create(id, name, Some(&fs::read_to_string(path)?), parent)
    }
    fn update_content(&self, id: &str, path: &Path) -> Result<Meta> {
        self.transfer_time();
        let fake = self.fake();
        fake.online()?;
        fake.write(id, &fs::read_to_string(path)?);
        Fake::hook(&fake.after_upload)?;
        Ok(fake.public(id).unwrap())
    }
    fn update(&self, id: &str, change: Update) -> Result<Meta> {
        self.transfer_time();
        let fake = self.fake();
        fake.online()?;
        if fake.refuse.borrow().as_ref() == fake.items.borrow().get(id).map(|m| &m.name) {
            return Err(Error::Http(403, "not allowed".into()));
        }
        Fake::hook(&fake.before_update)?;
        let mut above = change.add_parent.map(String::from);
        while let Some(folder) = above {
            assert_ne!(folder, id, "a folder moves into itself: {:?}", fake.items.borrow());
            above = fake.items.borrow().get(&folder).and_then(|m| m.parents.first().cloned());
        }
        fake.change(id, |m| {
            m.trashed |= change.trash;
            m.name = change.name.map_or(m.name.clone(), str::to_string);
            if let Some(parent) = change.add_parent {
                m.parents = vec![parent.into()];
            }
        });
        Ok(fake.public(id).unwrap())
    }
    fn download(&self, id: &str, out: &mut dyn Write) -> Result<()> {
        self.transfer_time();
        let fake = self.fake();
        let data = fake.data.borrow()[id].clone();
        Ok(out.write_all(data.as_bytes())?)
    }
}

#[derive(Clone)]
struct Setup {
    apply: bool,
    direction: Direction,
    delete: bool,
    settle: u64,
    parallel: usize,
    confirm: bool,
    ignore: Vec<String>,
    resolve: Vec<(String, Choice)>,
}

/// Present on both sides in most tests, and then left out of the listings.
const RULES: &str = ".git\nnode_modules\n.DS_Store\n.env\n.env.*\n";

const PLAIN: Setup =
    Setup { apply: true, direction: Direction::Both, delete: false, settle: 0, parallel: 4, confirm: false, ignore: vec![], resolve: vec![] };
const DELETE: Setup =
    Setup { apply: true, direction: Direction::Both, delete: true, settle: 0, parallel: 4, confirm: false, ignore: vec![], resolve: vec![] };
const DELETE_ANY: Setup =
    Setup { apply: true, direction: Direction::Both, delete: true, settle: 0, parallel: 4, confirm: true, ignore: vec![], resolve: vec![] };

fn resolve(path: &str, choice: Choice) -> Setup {
    Setup { resolve: vec![(path.into(), choice)], ..PLAIN }
}

struct Test {
    root: PathBuf,
    drive: Rc<Fake>,
    sync: Sync,
    output: Rc<RefCell<Vec<String>>>,
    asked: Rc<RefCell<Vec<(usize, usize)>>>,
    tmp: tempfile::TempDir, // the last to go: Windows removes no file that is still open
}

impl Test {
    fn new(setup: Setup) -> Self {
        let t = Test::bare(setup);
        age(&t.write(".driveignore", RULES));
        t.drive.file(".driveignore", RULES);
        t
    }

    /// Without a .driveignore file on either side.
    fn bare(setup: Setup) -> Self {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap().join("local");
        fs::create_dir(&root).unwrap();
        let (drive, output, asked) = (Fake::new(), Rc::default(), Rc::default());
        let sync = Self::build(&root, &drive, &output, &asked, setup);
        Test { tmp, root, drive, sync, output, asked }
    }

    fn build(root: &Path, drive: &Rc<Fake>, output: &Rc<RefCell<Vec<String>>>,
             asked: &Rc<RefCell<Vec<(usize, usize)>>>, s: Setup) -> Sync {
        let top = root.parent().unwrap();
        let (out, asked) = (output.clone(), asked.clone());
        let mut sync = Sync::new(
            Local::new(root, &top.join("recovery"), Duration::from_secs(s.settle)).unwrap(),
            Remote::new(Arc::new(Shared { fake: drive.clone(), turn: Mutex::new(()) }), "ROOT"),
            State::open(&top.join("state.sqlite3"), s.apply).unwrap(),
            Options {
                apply: s.apply, direction: s.direction, delete: s.delete, ignore: s.ignore, resolve: s.resolve,
                parallel: s.parallel,
                delete_wait: Duration::from_secs(s.settle),
                confirm: Box::new(move |n, total| { asked.borrow_mut().push((n, total)); s.confirm }),
                out: Box::new(move |text| out.borrow_mut().push(text.into())),
            },
        );
        sync.remote.remember(top.join("drive-cache"), s.apply);
        sync
    }

    /// Like starting the program again: only the saved state carries over.
    fn restart(&mut self, setup: Setup) -> &mut Self {
        self.output.borrow_mut().clear();
        self.sync = Self::build(&self.root, &self.drive, &self.output, &self.asked, setup);
        self
    }
    fn cycle(&mut self) -> String {
        self.cycles(1)
    }
    fn cycles(&mut self, n: usize) -> String {
        for _ in 0..n {
            self.sync.cycle().unwrap();
            self.read_on();
        }
        self.output.borrow().join("\n")
    }
    /// Until Drive was read in the background, which must not happen while a test uses the fake.
    fn read_on(&self) {
        while self.sync.remote.reading().is_some() && !self.sync.remote.has_read() {
            std::thread::sleep(Duration::from_millis(1));
        }
    }
    fn path(&self, rel: &str) -> PathBuf {
        self.root.join(rel)
    }
    fn write(&self, rel: &str, text: &str) -> PathBuf {
        let path = self.path(rel);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, text).unwrap();
        path
    }
    fn remove(&self, rel: &str) {
        fs::remove_file(self.path(rel)).unwrap();
    }
    fn mv(&self, from: &str, to: &str) {
        fs::rename(self.path(from), self.path(to)).unwrap();
    }
    fn files(&self) -> Tree {
        read_tree(&self.root)
    }
    fn recovered(&self) -> BTreeSet<String> {
        read_tree(&self.tmp.path().join("recovery")).into_values().flatten().collect()
    }
    fn names(&self) -> Vec<String> {
        self.files().into_keys().collect()
    }
    fn assert_synced(&mut self) {
        assert_eq!(self.files(), self.drive.tree());
        let before = (self.files(), self.drive.log.borrow().len());
        self.cycle();
        assert_eq!(before, (self.files(), self.drive.log.borrow().len()), "not stable");
    }
}

fn read_tree(root: &Path) -> Tree {
    fn walk(folder: &Path, prefix: &str, out: &mut Tree) {
        for e in fs::read_dir(folder).into_iter().flatten().flatten() {
            let rel = format!("{prefix}{}", e.file_name().to_str().unwrap());
            if e.file_type().unwrap().is_dir() {
                walk(&e.path(), &format!("{rel}/"), out);
                out.insert(rel, None);
            } else {
                out.insert(rel, Some(fs::read_to_string(e.path()).unwrap_or_default()));
            }
        }
    }
    let mut out = Tree::new();
    walk(root, "", &mut out);
    out.retain(|_, data| data.as_deref() != Some(RULES));
    out
}

fn tree(items: &[(&str, Option<&str>)]) -> Tree {
    items.iter().map(|(k, v)| (k.to_string(), v.map(str::to_string))).collect()
}

fn age(path: &Path) {
    let past = SystemTime::now() - Duration::from_secs(60);
    fs::File::options().write(true).open(path).unwrap().set_modified(past).unwrap();
}

macro_rules! contains {
    ($text:expr, $($part:expr),+) => {{ let text = $text; $(assert!(text.contains($part), "{:?} not in:\n{text}", $part);)+ }};
}

// --- transfers

#[test]
fn first_sync_merges_both_sides() {
    let mut t = Test::new(PLAIN);
    t.write("a/b/deep.txt", "deep"); t.write("empty", "");
    let d = t.drive.folder("d"); t.drive.put("x", Some("x"), &d); t.drive.file("zero", "");
    t.cycle();
    assert_eq!(t.names(), ["a", "a/b", "a/b/deep.txt", "d", "d/x", "empty", "zero"]);
    t.assert_synced();
}

#[test]
fn edits_travel_both_ways_and_old_copy_is_recoverable() {
    let mut t = Test::new(PLAIN);
    t.write("l", "1"); let r = t.drive.file("r", "1"); t.cycle();
    t.write("l", "22"); t.drive.write(&r, "33"); t.cycle();
    assert_eq!(t.files(), tree(&[("l", Some("22")), ("r", Some("33"))]));
    t.assert_synced();
    assert_eq!(t.recovered(), BTreeSet::from(["1".to_string()]));
}

#[test]
fn preview_changes_nothing() {
    let mut t = Test::new(Setup { apply: false, ..PLAIN });
    t.write("new/a", "a"); t.drive.file("b", "b");
    let before = (t.files(), t.drive.tree());
    contains!(t.cycle(), "would upload", "would download");
    assert_eq!(before, (t.files(), t.drive.tree()));
    assert!(!t.tmp.path().join("state.sqlite3").exists());
}

#[test]
fn preview_of_moves_and_deletes_changes_nothing() {
    let mut t = Test::new(PLAIN);
    t.write("d/a", "a"); t.write("b", "b"); t.write("c", "c"); t.cycle();
    t.mv("d", "e"); t.remove("b"); t.write("n/c2", "z");
    let before = (t.files(), t.drive.tree(), t.sync.state.entries.clone());
    contains!(t.restart(Setup { apply: false, ..DELETE }).cycle(), "would move on Drive", "would move to Drive trash");
    t.restart(PLAIN);
    assert_eq!(before, (t.files(), t.drive.tree(), t.sync.state.entries.clone()));
}

#[test]
fn a_read_only_file_is_replaced_and_stays_so() {
    let mut t = Test::new(PLAIN);
    let path = t.write("a", "1");
    t.cycle();
    let mut closed = fs::metadata(&path).unwrap().permissions();
    closed.set_readonly(true);
    fs::set_permissions(&path, closed).unwrap();
    t.drive.write(&t.drive.find("a"), "2");
    t.cycle();
    assert!(fs::metadata(&path).unwrap().permissions().readonly());
    t.assert_synced();
}

#[cfg(unix)]
#[test]
fn permissions() {
    let mut t = Test::new(PLAIN);
    let run = t.write("run.sh", "1");
    fs::set_permissions(&run, fs::Permissions::from_mode(0o755)).unwrap();
    t.cycle();
    t.drive.write(&t.drive.find("run.sh"), "2"); t.drive.file("new", "n"); t.cycle();
    let mode = |p: &Path| fs::metadata(p).unwrap().permissions().mode();
    assert_eq!(mode(&run) & 0o777, 0o755);
    assert_eq!(mode(&t.path("new")), mode(&t.write("plain", "")));
}

#[test]
fn save_during_upload_is_not_a_conflict() {
    let mut t = Test::new(PLAIN);
    let path = t.write("n", "v1");
    *t.drive.after_upload.borrow_mut() = Some(Box::new(move || Ok(fs::write(&path, "v2 longer")?)));
    t.cycle();
    *t.drive.after_upload.borrow_mut() = None;
    t.cycle();
    assert_eq!(t.drive.tree(), tree(&[("n", Some("v2 longer"))]));
    t.assert_synced();
}

#[test]
fn waits_for_file_to_settle() {
    let mut t = Test::new(Setup { settle: 5, ..PLAIN });
    let path = t.write("n", "v1"); t.cycle();
    assert_eq!((t.drive.tree(), t.sync.waiting), (Tree::new(), 1));
    age(&path); t.cycle();
    assert_eq!(t.drive.tree(), tree(&[("n", Some("v1"))]));
}

// --- deletions

fn seeded() -> Test {
    let mut t = Test::new(DELETE);
    for i in 0..20 {
        t.write(&format!("f{i}"), &i.to_string());
    }
    t.cycle();
    t
}

#[test]
fn deletions_are_held_without_flag() {
    let mut t = Test::new(PLAIN);
    t.write("a", "a"); let b = t.drive.file("b", "b"); t.cycle();
    t.remove("a"); t.drive.trash(&b);
    contains!(t.cycle(), "(deletions = never)");
    assert!(t.drive.tree().contains_key("a") && t.files().contains_key("b"));
}

#[test]
fn deletions_in_both_directions() {
    let mut t = seeded();
    t.remove("f1"); t.drive.trash(&t.drive.find("f2")); t.cycle();
    assert!(!t.drive.tree().contains_key("f1") && !t.files().contains_key("f2"));
    assert_eq!(t.recovered(), BTreeSet::from(["2".to_string()]));
    t.assert_synced();
}

#[test]
fn missing_or_moved_out_is_not_a_deletion() {
    let mut t = seeded();
    let outside = t.drive.put("Outside", None, "ELSEWHERE");
    t.drive.erase(&t.drive.find("f1"));
    t.drive.change(&t.drive.find("f2"), |m| m.parents = vec![outside]);
    contains!(t.cycles(2), "no longer accessible", "moved out");
    assert!(t.files().contains_key("f1") && t.files().contains_key("f2"));
}

#[test]
fn deletion_limit_asks() {
    let mut t = seeded();
    (0..8).for_each(|i| t.remove(&format!("f{i}")));
    contains!(t.cycles(2), "safety limit");
    assert_eq!((t.drive.tree().len(), t.asked.borrow().len()), (20, 1), "asks once per set");
    t.asked.borrow_mut().clear();
    t.restart(DELETE_ANY).cycle();
    assert_eq!((t.asked.borrow().as_slice(), t.drive.tree().len()), ([(8, 20)].as_slice(), 12));
}

#[test]
fn deletion_limit_counts_a_slow_trickle() {
    let mut t = seeded();
    for i in 0..8 {
        t.remove(&format!("f{i}")); t.cycle();
    }
    assert!(t.drive.tree().len() >= 16);
}

#[test]
fn deletion_limit_values() {
    assert_eq!([0, 3, 20, 10000].map(deletion_limit), [1, 1, 4, 10]);
}

#[test]
fn deleted_folder_with_ds_store() {
    let mut t = Test::new(DELETE_ANY);
    t.write("d/x", "x"); t.write("keep", "k"); t.cycle();
    t.write("d/.DS_Store", "z"); t.drive.trash(&t.drive.find("d")); t.cycle();
    assert_eq!(t.files(), tree(&[("keep", Some("k"))]));
    t.assert_synced();
}

#[test]
fn deleted_folder_with_ignored_files_is_kept() {
    let mut t = Test::new(DELETE_ANY);
    t.write("d/x", "x"); t.write("d/.env", "secret"); t.cycle();
    t.drive.trash(&t.drive.find("d"));
    contains!(t.cycle(), "folder kept");
    assert!(t.path("d/.env").exists());
}

#[test]
fn new_file_in_deleted_folder_survives() {
    let mut t = Test::new(DELETE_ANY);
    t.write("d/old", "o"); t.write("k", "k"); t.cycle();
    t.drive.trash(&t.drive.find("d")); t.write("d/new", "n"); t.cycles(2);
    assert_eq!(t.files(), tree(&[("d", None), ("d/new", Some("n")), ("k", Some("k"))]));
    t.assert_synced();
}

fn deep_folder(setup: Setup) -> Test {
    let mut t = Test::new(setup);
    for i in 0..12 {
        t.write(&format!("d/a/{i}"), &format!("a{i}"));
        t.write(&format!("d/b/c/{i}"), &format!("c{i}"));
    }
    t.write("d0", "near"); t.write("d-x/y", "near too");
    t.cycle();
    t.assert_synced();
    t
}

#[test]
fn what_is_in_a_trashed_folder_counts_as_trashed_at_once() {
    let mut t = deep_folder(DELETE_ANY);
    t.drive.put_as("OUT", "Elsewhere", None, "outside");
    let (d, out) = (t.drive.find("d"), t.drive.find("d-x"));
    t.drive.late_trash.set(true);
    // Drive marks the contents of a folder a little later than the folder.
    t.drive.trash(&d);
    // This one was really moved out, to a folder that is not in the trash.
    t.drive.change(&out, |m| m.parents = vec!["OUT".into()]);
    t.drive.calls.borrow_mut().clear();
    let output = t.cycles(2);
    assert_eq!(output.matches("moved out of the Drive folder").count(), 1, "{output}");
    assert!(!t.path("d").exists(), "{output}");
    assert!(t.path("d-x/y").exists() && t.path("d0").exists());
    let asked = t.drive.calls.borrow().iter().filter(|c| **c == "get").count();
    assert!(asked < 28 * 7, "{asked} questions");
}

#[test]
fn deleted_folder_is_trashed_in_one_step() {
    let mut t = deep_folder(DELETE_ANY);
    let (d, before) = (t.drive.find("d"), t.drive.log.borrow().len());
    fs::remove_dir_all(t.path("d")).unwrap();
    contains!(t.cycle(), "d/ and the 27 items in it");
    assert_eq!(t.drive.log.borrow()[before..], [d]);
    assert!(t.sync.state.entries.keys().all(|k| !k.starts_with("d/")));
    assert_eq!(t.drive.tree(), tree(&[("d-x", None), ("d-x/y", Some("near too")), ("d0", Some("near"))]));
    t.assert_synced();
    t.restart(DELETE_ANY);
    t.assert_synced();
}

#[test]
fn yes_allows_all_deletions() {
    let mut t = deep_folder(DELETE);
    fs::remove_dir_all(t.path("d")).unwrap();
    t.restart(DELETE).sync.yes = true;
    contains!(t.cycle(), "allowed by --deletions always", "d/ and the 27 items in it");
    assert!(t.asked.borrow().is_empty());
    t.assert_synced();
    // While it goes on running, too.
    for i in 0..15 {
        t.write(&format!("d/a/{i}"), "again");
    }
    t.cycles(2);
    t.assert_synced();
    fs::remove_dir_all(t.path("d")).unwrap();
    contains!(t.cycles(2), "17 items in d were deleted locally, allowed by --deletions always");
    assert!(t.asked.borrow().is_empty() && !t.drive.tree().contains_key("d"));
    t.assert_synced();
}

#[test]
fn yes_lasts_until_the_transfers_before_the_deletions_are_done() {
    let mut t = deep_folder(DELETE);
    fs::remove_dir_all(t.path("d")).unwrap();
    for i in 0..5 {
        t.write(&format!("new/{i}"), &format!("new {i}"));
    }
    t.restart(DELETE).sync.yes = true;
    t.sync.slice = Duration::ZERO;
    t.cycle();
    assert!(t.sync.more && t.drive.tree().contains_key("d/a/1"));
    for _ in 0..30 {
        t.cycle();
    }
    assert!(t.asked.borrow().is_empty());
    assert!(!t.drive.tree().contains_key("d"));
    t.assert_synced();
}

/// Linux gives the number of the deleted folder to the new one.
#[test]
fn a_new_folder_is_not_taken_for_a_deleted_one() {
    let mut t = deep_folder(PLAIN);
    let before = t.drive.tree();
    fs::remove_dir_all(t.path("d")).unwrap();
    t.write("new/x", "x");
    t.cycles(3);
    let mut now = t.drive.tree();
    assert_eq!((now.remove("new"), now.remove("new/x")), (Some(None), Some(Some("x".into()))));
    assert_eq!(now, before);
    // One that was really renamed is still recognised.
    t.mv("new", "renamed");
    contains!(t.cycles(2), "move on Drive        new -> renamed");
}

#[test]
fn yes_without_delete_deletes_nothing() {
    let mut t = deep_folder(PLAIN);
    let before = t.drive.tree();
    fs::remove_dir_all(t.path("d")).unwrap();
    t.restart(PLAIN).sync.yes = true;
    contains!(t.cycles(2), "(deletions = never)");
    assert_eq!(t.drive.tree(), before);
}

#[test]
fn declined_folder_deletion_changes_nothing() {
    let mut t = deep_folder(DELETE);
    let before = t.drive.tree();
    fs::remove_dir_all(t.path("d")).unwrap();
    contains!(t.cycles(2), "safety limit");
    assert_eq!(t.drive.tree(), before);
}

#[test]
fn ignored_drive_file_protects_only_its_own_folder() {
    let mut t = deep_folder(DELETE_ANY);
    t.drive.put(".env", Some("secret"), &t.drive.find("a"));
    fs::remove_dir_all(t.path("d")).unwrap();
    contains!(t.cycles(2), "d/b/ and the 13 items in it", "folder kept");
    assert_eq!(t.drive.tree(), tree(&[("d", None), ("d-x", None), ("d-x/y", Some("near too")), ("d/a", None),
                                      ("d/a/.env", Some("secret")), ("d0", Some("near"))]));
}

#[test]
fn file_added_on_drive_at_the_last_moment_survives() {
    for late in [1, 2] {
        let mut t = deep_folder(DELETE_ANY);
        fs::remove_dir_all(t.path("d")).unwrap();
        // Added right after the changes were read, before or during the deletion.
        let (drive, folder, count) = (t.drive.clone(), t.drive.find("c"), Cell::new(0));
        *t.drive.after_changes.borrow_mut() = Some(Box::new(move || {
            count.set(count.get() + 1);
            if count.get() == late {
                drive.put("new", Some("precious"), &folder);
            }
            Ok(())
        }));
        t.cycles(4);
        *t.drive.after_changes.borrow_mut() = None;
        t.cycles(2);
        assert_eq!(t.drive.tree().get("d/b/c/new"), Some(&Some("precious".to_string())), "{late}");
        assert!(!t.drive.tree().contains_key("d/a"), "{late}");
        // A folder that could not be deleted is left alone for a while; a new start does not wait.
        assert!(t.files() == t.drive.tree() || t.sync.last_notes.as_ref().unwrap().values().any(|n| n.contains("folder kept")));
        t.restart(DELETE_ANY).cycles(2);
        t.assert_synced();
    }
}

#[test]
fn google_doc_protects_its_folder() {
    let mut t = Test::new(DELETE_ANY);
    let d = t.drive.folder("d"); let doc = t.drive.put("Doc", None, &d);
    t.drive.change(&doc, |m| m.mime = "application/vnd.google-apps.document".into());
    t.cycle(); fs::remove_dir(t.path("d")).unwrap(); t.cycles(2);
    assert!(t.drive.tree().contains_key("d/Doc"));
}

#[test]
fn brief_disappearance_is_not_a_deletion() {
    let mut t = Test::new(Setup { settle: 5, ..DELETE });
    age(&t.write("k", "k")); age(&t.write("a", "a")); t.cycle();
    t.remove("a"); t.cycle();
    assert!(t.drive.tree().contains_key("a"));
    assert_eq!(t.sync.waiting, 1);
    t.sync.missing.values_mut().for_each(|seen| *seen -= Duration::from_secs(10));
    t.cycle();
    assert!(!t.drive.tree().contains_key("a"));
}

// --- moves

#[test]
fn local_rename_keeps_drive_id() {
    let mut t = Test::new(PLAIN);
    t.write("a", "a"); t.cycle(); let id = t.drive.find("a");
    fs::create_dir(t.path("new")).unwrap(); t.mv("a", "new/b"); t.cycle();
    assert_eq!(t.drive.find("b"), id);
    t.assert_synced();
}

#[test]
fn folder_rename_and_edit_inside() {
    let mut t = Test::new(PLAIN);
    t.write("d/x", "x"); t.write("d/y", "y"); t.cycle(); let id = t.drive.find("d");
    t.mv("d", "e"); t.write("e/x", "xx"); t.cycle();
    assert_eq!(t.drive.find("e"), id);
    t.assert_synced();
}

#[test]
fn drive_rename_with_edit() {
    let mut t = Test::new(PLAIN);
    t.write("a", "a"); t.cycle();
    let (d, a) = (t.drive.folder("dir"), t.drive.find("a"));
    t.drive.write(&a, "aa"); t.drive.change(&a, |m| { m.name = "b".into(); m.parents = vec![d] }); t.cycle();
    assert_eq!(t.files(), tree(&[("dir", None), ("dir/b", Some("aa"))]));
    t.assert_synced();
}

#[test]
fn case_only_rename_both_ways() {
    let mut t = Test::new(PLAIN);
    t.write("readme", "1"); t.write("other", "2"); t.cycle();
    t.mv("readme", "README"); t.drive.rename(&t.drive.find("other"), "Other"); t.cycle();
    assert_eq!(t.names(), ["Other", "README"]);
    t.assert_synced();
}

#[test]
fn renamed_differently_on_each_side() {
    for (choice, name) in [(Choice::Local, "b"), (Choice::Remote, "c")] {
        let mut t = Test::new(PLAIN);
        t.write("a", "a"); t.cycle();
        t.mv("a", "b"); t.drive.rename(&t.drive.find("a"), "c");
        contains!(t.cycle(), "renamed differently");
        assert_eq!((t.names(), t.drive.find("c").is_empty()), (vec!["b".to_string()], false));
        t.restart(resolve("b", choice)).cycle();
        assert_eq!(t.names(), [name]);
        t.assert_synced();
    }
}

#[test]
fn renamed_on_one_side_deleted_on_other_is_kept() {
    let mut t = Test::new(DELETE);
    t.write("a", "a"); t.cycle();
    t.mv("a", "b"); t.drive.trash(&t.drive.find("a")); t.cycle();
    assert_eq!(t.files(), tree(&[("b", Some("a"))]));
    t.assert_synced();
}

#[test]
fn move_into_folder_that_is_a_file_on_drive() {
    let mut t = Test::new(PLAIN);
    t.write("a", "a"); t.cycle();
    t.drive.file("d", "file"); fs::create_dir(t.path("d")).unwrap(); t.mv("a", "d/a");
    contains!(t.cycle(), "same name as a file");
    assert_eq!(t.drive.tree(), tree(&[("a", Some("a")), ("d", Some("file"))]));
}

#[test]
fn drive_rename_over_existing_name() {
    let mut t = Test::new(DELETE_ANY);
    t.write("a", "a"); t.write("b", "b"); t.cycle();
    let a = t.drive.find("a"); t.drive.trash(&t.drive.find("b")); t.drive.rename(&a, "b"); t.cycles(2);
    assert_eq!(t.files(), tree(&[("b", Some("a"))]));
    t.assert_synced();
}

// --- conflicts

fn conflicted() -> Test {
    let mut t = Test::new(PLAIN);
    t.write("n.txt", "0"); t.cycle();
    t.write("n.txt", "local"); t.drive.write(&t.drive.find("n.txt"), "drive");
    contains!(t.cycle(), "changed on both sides");
    assert_eq!(t.files(), tree(&[("n.txt", Some("local"))]));
    assert_eq!(t.drive.tree(), tree(&[("n.txt", Some("drive"))]));
    t
}

#[test]
fn resolve_local() {
    let mut t = conflicted(); t.restart(resolve("n.txt", Choice::Local)).cycle();
    assert_eq!(t.files(), tree(&[("n.txt", Some("local"))]));
    t.assert_synced();
}

#[test]
fn resolve_remote() {
    let mut t = conflicted(); t.restart(resolve("n.txt", Choice::Remote)).cycle();
    assert_eq!(t.files(), tree(&[("n.txt", Some("drive"))]));
    assert!(t.recovered().contains("local"));
    t.assert_synced();
}

#[test]
fn resolve_both() {
    let mut t = conflicted(); t.restart(resolve("n.txt", Choice::Both)).cycles(2);
    let contents: BTreeSet<_> = t.files().into_values().flatten().collect();
    assert_eq!(contents, BTreeSet::from(["drive".to_string(), "local".to_string()]));
    assert!(t.names().iter().any(|n| n.starts_with("n (local copy ") && n.ends_with(").txt")));
    t.assert_synced();
}

#[test]
fn edit_beats_delete() {
    let mut t = Test::new(DELETE);
    t.write("a", "a"); t.write("b", "b"); t.cycle();
    t.write("a", "a2"); t.drive.trash(&t.drive.find("a"));
    t.remove("b"); t.drive.write(&t.drive.find("b"), "b2"); t.cycles(2);
    assert_eq!((t.files(), t.drive.tree()), (tree(&[("a", Some("a2"))]), tree(&[("b", Some("b2"))])));
    t.restart(Setup { resolve: vec![("a".into(), Choice::Local), ("b".into(), Choice::Remote)], ..PLAIN }).cycle();
    assert_eq!(t.files(), tree(&[("a", Some("a2")), ("b", Some("b2"))]));
    t.assert_synced();
}

#[test]
fn type_mismatch() {
    let mut t = Test::new(PLAIN);
    t.write("x", "file"); let x = t.drive.folder("x"); t.drive.put("y", Some("y"), &x);
    contains!(t.cycle(), "folder on the other");
    t.restart(resolve("x", Choice::Both)).cycles(2);
    assert_eq!(t.files()["x/y"].as_deref(), Some("y"));
    t.assert_synced();
}

/// Two files changed on both sides, one new file, and one conflict elsewhere.
fn conflicted_folder() -> Test {
    let mut t = Test::new(PLAIN);
    for name in ["d/a", "d/sub/b", "dd"] { t.write(name, "0"); }
    t.cycle();
    for name in ["d/a", "d/sub/b", "dd"] {
        t.write(name, "local");
        t.drive.write(&t.drive.find(name.rsplit('/').next().unwrap()), "drive");
    }
    contains!(t.cycle(), "conflict             d/a: changed on both sides (use --resolve)", "d/sub/b: changed on both", "dd: changed on both");
    t.write("d/new", "new");
    t
}

#[test]
fn only_conflicts_are_called_that() {
    let mut t = Test::new(PLAIN);
    for name in ["here", "there", "moved"] { t.write(name, "0"); }
    t.cycle();
    t.remove("here"); t.drive.trash(&t.drive.find("there"));
    let moved = t.drive.find("moved");
    t.drive.change(&moved, |m| m.parents = vec!["OTHER".into()]);
    contains!(t.cycle(), "kept                 here: deleted locally, kept on Drive (deletions = never)",
              "kept                 there: deleted on Drive, kept locally (deletions = never)",
              "needs attention      moved: moved out of the Drive folder; local copy kept; use --resolve");
}

#[test]
fn resolve_all_in_a_folder() {
    for (choice, kept) in [(Choice::Local, "local"), (Choice::Remote, "drive")] {
        let mut t = conflicted_folder();
        contains!(t.restart(resolve("d/", choice)).cycles(2), "Resolving 2 conflicts in d/", "dd: changed on both");
        for tree in [t.files(), t.drive.tree()] {
            assert_eq!((tree["d/a"].as_deref(), tree["d/sub/b"].as_deref(), tree["d/new"].as_deref()),
                       (Some(kept), Some(kept), Some("new")));
        }
        assert_eq!((t.files()["dd"].as_deref(), t.drive.tree()["dd"].as_deref()), (Some("local"), Some("drive")));
    }
}

#[test]
fn resolve_both_in_a_folder() {
    let mut t = conflicted_folder();
    t.restart(Setup { resolve: vec![("d".into(), Choice::Both), ("dd".into(), Choice::Local)], ..PLAIN }).cycles(3);
    let count = |text: &str| t.files().iter().filter(|(k, v)| k.starts_with("d/") && v.as_deref() == Some(text)).count();
    assert_eq!((count("local"), count("drive"), count("new")), (2, 2, 1));
    t.assert_synced();
}

#[test]
fn the_closest_choice_counts() {
    let mut t = conflicted_folder();
    t.restart(Setup { resolve: vec![("d".into(), Choice::Local), ("d/sub/b".into(), Choice::Remote)], ..PLAIN }).cycles(2);
    assert_eq!((t.files()["d/a"].as_deref(), t.files()["d/sub/b"].as_deref()), (Some("local"), Some("drive")));
}

#[test]
fn a_folder_choice_is_not_for_later_conflicts() {
    let mut t = conflicted_folder();
    t.restart(resolve("d", Choice::Local)).cycles(2);
    t.write("d/a", "local 2"); t.drive.write(&t.drive.find("a"), "drive 2");
    contains!(t.cycle(), "d/a: changed on both");
    assert_eq!((t.files()["d/a"].as_deref(), t.drive.tree()["d/a"].as_deref()), (Some("local 2"), Some("drive 2")));
}

/// A folder was deleted on Drive while all, or half, of its files were replaced.
fn replaced_while_deleted(all: bool) -> Test {
    let mut t = Test::new(DELETE_ANY);
    for i in 0..30 { t.write(&format!("test/in/{i}"), "old"); }
    t.cycle();
    t.drive.trash(&t.drive.find("test"));
    for i in 0..30 { t.write(&format!("test/in/{i}"), "new"); }
    if !all { t.write("test/extra", "extra"); }
    contains!(t.cycle(), "test/in/7: changed locally but deleted on Drive");
    t
}

#[test]
fn resolve_a_folder_deleted_on_drive() {
    for all in [true, false] {
        let mut t = replaced_while_deleted(all);
        let said = t.restart(Setup { resolve: vec![("TEST".into(), Choice::Local)], ..DELETE_ANY }).cycles(2);
        contains!(&said, "Resolving 30 conflicts");
        assert!(!said.contains("needs attention") && !said.contains("conflict  "), "{said}");
        t.assert_synced();
        assert_eq!(t.drive.tree().values().filter(|v| v.as_deref() == Some("new")).count(), 30);

        let mut t = replaced_while_deleted(all);
        t.restart(Setup { resolve: vec![("test".into(), Choice::Remote)], ..DELETE_ANY }).cycles(3);
        t.assert_synced();
        assert_eq!(t.files().keys().filter(|k| k.starts_with("test/in")).count(), 0);
        assert_eq!(t.files().contains_key("test/extra"), !all);
        assert!(t.recovered().contains("new"));
    }
}

#[test]
fn resolve_a_folder_deleted_here_but_changed_on_drive() {
    let mut t = Test::new(DELETE_ANY);
    t.write("d/a", "0"); t.write("d/b", "0"); t.cycle();
    for name in ["a", "b"] { t.drive.write(&t.drive.find(name), "drive"); t.remove(&format!("d/{name}")); }
    fs::remove_dir(t.path("d")).unwrap();
    contains!(t.cycle(), "deleted locally but changed on Drive");
    t.restart(Setup { resolve: vec![("d".into(), Choice::Remote)], ..DELETE_ANY }).cycles(2);
    assert_eq!(t.files(), tree(&[("d", None), ("d/a", Some("drive")), ("d/b", Some("drive"))]));
    t.assert_synced();
}

/// One of two conflicts was settled when the connection was lost.
fn half_settled() -> Test {
    let mut t = conflicted_folder();
    t.restart(resolve("d", Choice::Local));
    t.drive.offline.set(true);
    assert!(t.sync.cycle().is_err());
    t.drive.offline.set(false);
    // The connection is lost after the first upload.
    let (offline, count) = (t.drive.offline.clone(), Cell::new(0));
    *t.drive.after_upload.borrow_mut() = Some(Box::new(move || { count.set(count.get() + 1); offline.set(count.get() == 1); Ok(()) }));
    t.sync.options.parallel = 1;
    assert!(t.sync.cycle().is_err());
    let done = t.drive.tree().values().filter(|v| v.as_deref() == Some("local")).count();
    assert_eq!(done, 1);
    *t.drive.after_upload.borrow_mut() = None;
    t.drive.offline.set(false);
    t.sync.remote.invalidate();
    t
}

#[test]
fn a_choice_does_not_cover_a_newer_version() {
    let mut t = half_settled();
    for name in ["a", "b"] {
        let id = t.drive.find(name);
        if t.drive.data.borrow()[&id] == "drive" { t.drive.write(&id, "drive 2"); }
    }
    contains!(t.cycles(3), "d/", "changed on both sides");
    let versions = |tree: Tree| tree.into_iter().filter(|(k, _)| ["d/a", "d/sub/b"].contains(&k.as_str())).filter_map(|(_, v)| v).collect::<BTreeSet<_>>();
    assert_eq!(versions(t.drive.tree()), BTreeSet::from(["drive 2".to_string(), "local".to_string()]));
}

#[test]
fn a_choice_outlasts_an_outage() {
    let mut t = half_settled();
    t.cycles(3);
    assert_eq!((t.drive.tree()["d/a"].as_deref(), t.drive.tree()["d/sub/b"].as_deref()), (Some("local"), Some("local")));
}

#[test]
fn an_unused_choice_ends_while_watching() {
    let mut t = conflicted_folder();
    t.restart(resolve("elsewhere", Choice::Local));
    t.sync.watching = true;
    contains!(t.cycles(2), "no conflict at 'elsewhere'");
    assert!(t.sync.resolve.is_empty());
}

#[test]
fn a_folder_choice_in_a_preview_changes_nothing() {
    let mut t = conflicted_folder();
    let before = (t.files(), t.drive.tree());
    let setup = Setup { apply: false, resolve: vec![("d".into(), Choice::Local)], ..PLAIN };
    contains!(t.restart(setup).cycle(), "Resolving 2 conflicts in d/", "would upload         d/a", "dd: changed on both");
    assert_eq!((t.files(), t.drive.tree()), before);
}

#[test]
fn resolve_folder_erased_on_drive() {
    let mut t = Test::new(DELETE);
    t.write("d/x", "x"); t.write("d/y", "y"); t.cycle();
    for name in ["x", "y", "d"] {
        t.drive.erase(&t.drive.find(name));
    }
    t.cycle(); t.restart(resolve("d", Choice::Local)).cycles(2);
    assert_eq!(t.names(), ["d", "d/x", "d/y"]);
    t.assert_synced();
}

// --- robustness

#[test]
fn awkward_items_do_not_block_others() {
    let mut t = Test::new(PLAIN);
    for name in ["dup", "dup", "Invoice 1/2", "ok"] {
        t.drive.file(name, name);
    }
    let sheet = t.drive.folder("Sheet");
    t.drive.change(&sheet, |m| m.mime = "application/vnd.google-apps.spreadsheet".into());
    symlink(std::env::current_exe().unwrap(), t.path("link")).unwrap(); t.write("up", "up");
    contains!(t.cycle(), "dup", "Invoice 1/2", "Sheet", "link");
    assert!(t.path("ok").exists() && t.drive.tree().contains_key("up"));
}

#[test]
fn one_refused_file_does_not_stop_the_rest() {
    let mut t = Test::new(PLAIN);
    t.write("a", "a"); t.write("b", "b"); *t.drive.refuse.borrow_mut() = Some("a".into());
    contains!(t.cycle(), "needs attention", "not allowed");
    assert_eq!(t.drive.tree(), tree(&[("b", Some("b"))]));
}

#[test]
fn outage_then_recovery_without_duplicates() {
    let mut t = Test::new(PLAIN);
    for n in ["a", "b", "c"] {
        t.write(n, n);
    }
    t.drive.lose_reply(2, true);
    let slept = RefCell::new(Vec::new());
    let line = t.drive.offline.clone();
    let sleep = |d: Duration| { line.set(false); slept.borrow_mut().push(d.as_secs()); Ok(()) };
    assert!(run_once(&mut t.sync, &sleep).unwrap());
    assert!(slept.borrow().contains(&10));
    t.assert_synced();
    assert_eq!(t.drive.data.borrow().len(), 4);
}

#[test]
fn drive_changed_between_plan_and_upload() {
    let mut t = Test::new(PLAIN);
    t.write("a", "0"); t.cycle(); let id = t.drive.find("a"); t.write("a", "local");
    let fake = Rc::downgrade(&t.drive);
    *t.drive.after_changes.borrow_mut() = Some(Box::new(move || { fake.upgrade().unwrap().write(&id, "drive"); Ok(()) }));
    t.cycle();
    *t.drive.after_changes.borrow_mut() = None;
    assert_eq!(t.drive.tree(), tree(&[("a", Some("drive"))]));
    contains!(t.cycle(), "changed on both sides");
}

#[test]
fn idle_poll_is_one_request() {
    let mut t = Test::new(PLAIN);
    (0..30).for_each(|i| { t.write(&format!("d/{i}"), &i.to_string()); });
    t.cycles(2); t.drive.calls.borrow_mut().clear(); t.cycle();
    assert_eq!(*t.drive.calls.borrow(), ["changes"]);
}

#[test]
fn local_files_are_scanned_only_when_needed() {
    let mut t = Test::new(DELETE);
    t.write("a", "a"); let b = t.drive.file("b", "b"); let c = t.drive.file("c", "c");
    assert!(t.sync.check(false).unwrap(), "the first check always scans");
    assert!(!t.sync.check(false).unwrap(), "our own upload is not news");
    t.drive.put("unrelated", Some("x"), "ELSEWHERE");
    t.drive.calls.borrow_mut().clear();
    assert!(!t.sync.check(false).unwrap());
    assert_eq!(*t.drive.calls.borrow(), ["changes"]);

    t.write("a", "a2");
    assert!(!t.sync.check(false).unwrap(), "nobody said that a local file changed");
    assert!(t.sync.check(true).unwrap());
    assert_eq!(t.drive.tree()["a"].as_deref(), Some("a2"));

    t.drive.write(&b, "b2");
    assert!(t.sync.check(false).unwrap());
    assert_eq!(t.files()["b"].as_deref(), Some("b2"));

    // Moved out of the folder, and only later put in the trash.
    let outside = t.drive.put("Outside", None, "ELSEWHERE");
    t.drive.change(&c, |m| m.parents = vec![outside]);
    assert!(t.sync.check(false).unwrap() && t.path("c").exists());
    t.drive.trash(&c);
    assert!(t.sync.check(false).unwrap() && !t.path("c").exists());

    t.sync.remote.invalidate();
    assert!(t.sync.check(false).unwrap(), "a full rescan covers both sides");
}

#[test]
fn unfinished_work_is_looked_at_again() {
    let mut t = Test::new(Setup { settle: 5, ..PLAIN });
    let path = t.write("n", "v1"); t.sync.check(true).unwrap();
    assert!(t.drive.tree().is_empty());
    age(&path);
    assert!(t.sync.check(false).unwrap());
    assert!(t.drive.tree().contains_key("n"));
    assert!(!t.sync.check(false).unwrap());
}

#[test]
fn watching_syncs_on_local_changes_and_retries_after_an_outage() {
    /// Each step edits files (or not) and says whether that was noticed.
    struct Script(Vec<Box<dyn FnMut() -> bool>>);
    impl LocalChanges for Script {
        fn wait(&mut self, _: Instant, _: &[String]) -> Result<bool> {
            if self.0.is_empty() { Err(Error::Stopped) } else { Ok(self.0.remove(0)()) }
        }
    }
    let mut t = Test::new(PLAIN);
    let (path, late, fake) = (t.path("a"), t.path("late"), t.drive.clone());
    let (fail, fake2) = (Rc::new(Cell::new(false)), t.drive.clone());
    let failing = fail.clone();
    *t.drive.after_changes.borrow_mut() = Some(Box::new(move || {
        if failing.replace(false) { Err(Error::Temporary("offline".into())) } else { Ok(()) }
    }));
    let mut script = Script(vec![
        Box::new(move || { fs::write(&path, "1").unwrap(); true }),
        Box::new(move || { assert!(fake.tree().contains_key("a")); fail.set(true); fs::write(&late, "2").unwrap(); true }),
        Box::new(move || { assert!(fake2.tree().contains_key("late")); false }),
    ]);
    let slept = RefCell::new(Vec::new());
    let sleep = |d: Duration| { slept.borrow_mut().push(d.as_secs()); Ok(()) };
    assert!(matches!(watch(&mut t.sync, &mut script, Duration::from_secs(5), &sleep), Err(Error::Stopped)));
    assert_eq!(*slept.borrow(), [10]);
    *t.drive.after_changes.borrow_mut() = None;
    t.assert_synced();
}

#[test]
fn folder_moved_in_brings_its_contents() {
    let mut t = Test::new(PLAIN);
    t.cycle();
    let d = t.drive.put("d", None, "ELSEWHERE"); t.drive.put("x", Some("x"), &d); t.cycle();
    t.drive.change(&d, |m| m.parents = vec!["ROOT".into()]); t.cycle();
    assert_eq!(t.files(), tree(&[("d", None), ("d/x", Some("x"))]));
}

#[test]
fn large_drive_tree_is_read_completely() {
    for parallel in [1, 4] {
        let mut t = Test::new(Setup { parallel, ..PLAIN });
        for i in 0..130 {
            let d = t.drive.folder(&format!("d{i}"));
            let e = t.drive.put("e", None, &d);
            t.drive.put("f", Some(&i.to_string()), &e);
        }
        t.cycle();
        assert_eq!(t.files().len(), 390);
        t.assert_synced();
    }
}

#[test]
fn trashed_or_replaced_root_stops() {
    let mut t = Test::new(DELETE);
    t.write("a", "a"); t.cycle(); t.drive.trash("ROOT");
    assert!(matches!(t.sync.cycle(), Err(Error::Fatal(_))));
    assert!(t.path("a").exists());
    let mut t = Test::new(DELETE);
    t.write("a", "a"); t.cycle();
    fs::rename(&t.root, t.root.with_file_name("old")).unwrap(); fs::create_dir(&t.root).unwrap();
    assert!(matches!(t.sync.cycle(), Err(Error::Fatal(_))));
    assert!(t.drive.tree().contains_key("a"));
}

#[test]
fn download_never_follows_a_symlinked_folder() {
    let mut t = Test::new(PLAIN);
    let d = t.drive.folder("d"); t.cycle();
    let out = t.tmp.path().join("outside"); fs::create_dir(&out).unwrap();
    fs::remove_dir(t.path("d")).unwrap(); symlink(&out, t.path("d")).unwrap();
    t.drive.put("x", Some("x"), &d); t.cycles(2);
    assert_eq!(fs::read_dir(&out).unwrap().count(), 0);
}

// --- parallel transfers

fn many(parallel: usize) -> Test {
    let t = Test::new(Setup { parallel, ..PLAIN });
    for i in 0..12 {
        t.write(&format!("up/{i}"), &format!("u{i}"));
        t.drive.file(&format!("down{i}"), &format!("d{i}"));
    }
    t.drive.delay.store(20, SeqCst);
    t
}

#[test]
fn transfers_run_side_by_side_up_to_the_limit() {
    let mut times = Vec::new();
    for parallel in [1, 4] {
        let mut t = many(parallel);
        let begun = Instant::now();
        t.cycle();
        times.push(begun.elapsed());
        assert_eq!(t.drive.peak.load(SeqCst), parallel);
        t.assert_synced();
    }
    println!("24 transfers of 20 ms: one at a time {:?}, four at a time {:?}", times[0], times[1]);
    assert!(times[1] < times[0] / 2, "{times:?}");
}

#[test]
fn no_more_uploads_at_once_than_are_useful() {
    let mut t = Test::new(Setup { parallel: 200, ..PLAIN });
    for i in 0..40 {
        t.write(&format!("up/{i}"), &format!("u{i}"));
    }
    t.drive.delay.store(20, SeqCst);
    t.drive.useful.store(8, SeqCst);
    t.cycle();
    assert_eq!(t.drive.peak.load(SeqCst), 8);
    t.assert_synced();
    // Without a limit, all of them at once.
    t.drive.useful.store(0, SeqCst);
    t.drive.delay.store(200, SeqCst); // long enough for all to begin on a busy computer
    for i in 0..40 {
        t.write(&format!("up/{i}"), &format!("changed {i}"));
    }
    t.cycle();
    assert!(t.drive.peak.load(SeqCst) > 30, "{:?}", t.drive.peak);
    t.assert_synced();
}

#[test]
fn fewer_bigger_files_at_once_on_a_slow_line() {
    // Room in bytes, and the most at once of 40 files with 200 KB.
    for (room, most) in [(1, 8), (4_000_000, 20), (0, 40)] {
        let mut t = Test::new(Setup { parallel: 200, ..PLAIN });
        for i in 10..50 {
            t.write(&format!("{i}.jpg"), &format!("{i}").repeat(100_000));
        }
        t.drive.delay.store(100, SeqCst);
        t.drive.room.store(room, SeqCst);
        t.cycle();
        let peak = t.drive.peak.load(SeqCst);
        assert!(peak <= most && peak > most * 3 / 4, "{peak} instead of {most}");
        let order: Vec<String> = sent(&t, 0).into_iter().filter(|p| p.ends_with("jpg")).collect();
        assert!(order[..most].iter().all(|p| p.as_str() < format!("{}", 10 + 2 * most).as_str()), "in order: {order:?}");
        t.assert_synced();
    }
    // Small files do not wait for the bigger ones, nor count as such.
    let mut t = Test::new(Setup { parallel: 200, ..PLAIN });
    for i in 0..20 {
        t.write(&format!("a{i}/big.jpg"), &"x".repeat(200_000 + i));
        t.write(&format!("b{i}/small.txt"), &format!("{i}"));
    }
    t.cycle();
    for i in 0..20 {
        t.write(&format!("a{i}/big.jpg"), &"y".repeat(200_000 + i));
        t.write(&format!("b{i}/small.txt"), &format!("changed {i}"));
    }
    t.drive.delay.store(200, SeqCst);
    t.drive.room.store(1, SeqCst);
    t.drive.peak.store(0, SeqCst);
    t.cycle();
    let peak = t.drive.peak.load(SeqCst);
    assert!((22..=28).contains(&peak), "20 small and 8 bigger ones: {peak}");
    t.assert_synced();
}

#[test]
fn outage_during_parallel_transfers_records_what_finished() {
    let mut t = many(4);
    t.drive.lose_reply(3, true);
    assert!(matches!(t.sync.cycle(), Err(Error::Temporary(_))));
    let reported = t.output.borrow().iter().filter(|l| l.starts_with("upload") || l.starts_with("download")).count();
    let recorded = t.sync.state.entries.values()
        .filter(|e| !e.md5.is_empty() && e.rel != ".driveignore").count();
    assert_eq!(reported, recorded);
    assert!((1..24).contains(&recorded), "{recorded}");
    let leftovers = t.names().into_iter().filter(|n| n.contains(".gdmon-")).count();
    assert_eq!(leftovers, 0, "temporary files left behind");

    t.drive.offline.set(false);
    t.restart(PLAIN).cycle();
    t.assert_synced();
    assert_eq!(t.drive.data.borrow().len(), 25, "duplicates on Drive");
}

#[test]
fn one_failure_among_parallel_transfers() {
    let mut t = many(4);
    *t.drive.refuse.borrow_mut() = Some("5".into());
    contains!(t.cycle(), "up/5: not allowed");
    assert_eq!((t.drive.tree().len(), t.files().len()), (24, 25));
}

/// One folder holding five others, each with a folder and two files.
fn nested(parallel: usize) -> Test {
    let mut t = Test::new(Setup { parallel, ..PLAIN });
    t.cycle();
    for i in 0..5 {
        for rel in ["x", "y", "deep/z"] {
            t.write(&format!("top/d{i}/{rel}"), &format!("{i}{rel}"));
        }
    }
    t.drive.calls.borrow_mut().clear();
    t
}

#[test]
fn folders_are_created_side_by_side() {
    let mut times = Vec::new();
    for parallel in [1, 4] {
        let mut t = nested(parallel);
        t.write("only/folders", "");
        fs::remove_file(t.path("only/folders")).unwrap();
        (0..12).for_each(|i| fs::create_dir(t.path(&format!("only/{i}"))).unwrap());
        t.drive.delay.store(20, SeqCst);
        let begun = Instant::now();
        t.cycle();
        times.push(begun.elapsed());
        assert_eq!(t.drive.peak.load(SeqCst), parallel);
        t.assert_synced();
    }
    println!("24 folders and 15 files of 20 ms: one at a time {:?}, four at a time {:?}", times[0], times[1]);
    assert!(times[1] < times[0] / 2, "{times:?}");
}

/// What a terminal shows after these codes: the ones that the display uses.
fn screen(text: &str) -> Vec<String> {
    let (mut lines, mut at) = (vec![String::new()], 0);
    let mut rest = text;
    while let Some(c) = rest.chars().next() {
        rest = &rest[c.len_utf8()..];
        match c {
            '\n' => {
                at += 1;
                if at == lines.len() { lines.push(String::new()) }
            }
            '\r' => {}
            '\x1b' => {
                let end = rest.find(|c: char| c.is_ascii_alphabetic()).unwrap();
                match &rest[..=end] {
                    "[K" => {}
                    "[J" => { lines.truncate(at + 1); lines[at].clear() }
                    up => at -= up[1..end].parse::<usize>().unwrap(),
                }
                rest = &rest[end + 1..];
                if !rest.is_empty() && !rest.starts_with('\x1b') && !rest.starts_with('\n') { lines[at].clear() }
            }
            c => lines[at].push(c),
        }
    }
    lines
}

#[test]
fn progress_replaces_the_list_of_files() {
    let mut t = Test::new(Setup { parallel: 4, ..PLAIN });
    t.cycle();
    let shown: Rc<RefCell<String>> = Rc::default();
    let (bar, out) = (shown.clone(), shown.clone());
    t.sync.progress = Some(Progress::new(Box::new(move |text| *bar.borrow_mut() += text), Box::new(|| (100, 30))));
    t.sync.options.out = Box::new(move |text| *out.borrow_mut() += &format!("{text}\n"));
    t.write("slow.txt", "s"); // long enough for several redraws
    for i in 0..30 {
        t.write(&format!("new/{i}.txt"), "x");
    }
    t.drive.file("theirs.txt", "from Drive");
    t.sync.slice = Duration::ZERO; // several rounds, one display
    while { t.cycle(); t.sync.more } {}
    t.assert_synced();
    let shown = shown.borrow();
    assert!(shown.contains("Syncing with Google Drive") && shown.contains("of 32 files"), "{shown}");
    let lines = screen(&shown);
    assert!(lines[0].starts_with("✓ All done. 31 files uploaded, 1 file downloaded in "), "{lines:?}");
    assert_eq!(lines[1..], [""], "nothing else is left on the screen");
}

#[test]
fn a_full_window_closes_before_anything_is_printed() {
    let mut t = Test::new(Setup { parallel: 4, ..PLAIN });
    let shown: Rc<RefCell<String>> = Rc::default();
    let (bar, window, out) = (shown.clone(), shown.clone(), shown.clone());
    let mut progress = Progress::new(Box::new(move |text| *bar.borrow_mut() += text), Box::new(|| (100, 30)));
    progress.window = Some(Box::new(move |open| *window.borrow_mut() += if open { "<open>" } else { "<close>" }));
    t.sync.progress = Some(progress);
    t.sync.options.out = Box::new(move |text| *out.borrow_mut() += &format!("[{text}]"));
    for i in 0..150 {
        t.write(&format!("new/{i}.txt"), "x");
    }
    symlink("0.txt", t.path("new/link")).unwrap();
    t.sync.slice = Duration::ZERO; // several rounds, one window
    while { t.cycle(); t.sync.more } {}
    // Interrupted in the middle: back to normal as well.
    for i in 0..150 {
        t.write(&format!("more/{i}.txt"), "x");
    }
    t.sync.slice = Duration::from_secs(30);
    t.drive.lose_reply(20, true);
    let _ = run_once(&mut t.sync, &|_| Err(Error::Stopped));
    t.sync.end();
    let shown = shown.borrow();
    let parts: Vec<&str> = shown.split("<open>").collect();
    assert_eq!(parts.len(), 3, "opened twice");
    for part in &parts[1..] {
        let (inside, after) = part.split_once("<close>").expect("closed again");
        assert!(!inside.contains("[needs") && !inside.contains("[✓"), "{inside}");
        assert!(!after.contains("<close>") && !after.contains("\x1b[H"), "{after}");
    }
    assert!(parts[1].contains("][  1 symlink skipped, Google Drive can't store it]") && parts[1].contains("[✓ 150 files uploaded in "), "{}", parts[1]);
    assert!(parts[2].contains(" files uploaded in "), "{}", parts[2]);
}

#[test]
fn a_slow_upload_holds_up_nothing_else() {
    let mut t = Test::new(Setup { parallel: 4, ..PLAIN });
    t.cycle();
    t.write("slow.txt", "s");
    for i in 0..40 {
        t.write(&format!("new/a{}/b/{i}.txt", i % 5), &format!("{i}"));
    }
    t.cycle();
    assert_eq!(t.drive.log.borrow().last(), Some(&t.drive.find("slow.txt")), "everything else is done before");
    t.assert_synced();
}

/// The paths of what was created or changed on Drive since then, in that order.
fn sent(t: &Test, start: usize) -> Vec<String> {
    let items = t.drive.items.borrow();
    let path = |id: &String| {
        let (mut item, mut path) = (&items[id], items[id].name.clone());
        while item.parents[0] != "ROOT" {
            item = &items[&item.parents[0]];
            path = format!("{}/{path}", item.name);
        }
        path
    };
    t.drive.log.borrow()[start..].iter().map(path).collect()
}

#[test]
fn smallest_files_go_first() {
    let mut t = Test::new(Setup { parallel: 1, ..PLAIN });
    t.write("edited", "old");
    t.write("dir/edited too", "old");
    t.cycle();
    let start = t.drive.log.borrow().len();
    t.write("edited", &"e".repeat(5000));
    t.write("dir/edited too", &"e".repeat(4999));
    for size in [300, 10, 4000, 1, 20] {
        t.write(&format!("dir/{size}"), &"x".repeat(size));
        t.write(&format!("{}", size + 1), &"x".repeat(size + 1));
    }
    t.cycle();
    assert_eq!(sent(&t, start), ["dir/edited too", "edited", "2", "11", "21", "301", "4001",
                                 "dir/1", "dir/10", "dir/20", "dir/300", "dir/4000"]);
    t.assert_synced();
}

/// Each folder before its contents, the one with the fewest subfolders first.
const IN_ORDER: [&str; 20] = [
    "todo.txt", "package.json", "photos", "photos/a.jpg", "photos/b.jpg",
    "app", "app/index.js", "app/assets", "app/assets/logo.png", "app/src", "app/src/main.js", "app/src/ui", "app/src/ui/button.js",
    "modules", "modules/empty", "modules/lodash", "modules/lodash/lodash.js", "modules/react", "modules/react/cjs", "modules/react/cjs/react.js",
];

fn write_project(t: &Test) {
    for (i, path) in IN_ORDER.iter().enumerate().rev() {
        match path.contains('.') {
            true => drop(t.write(path, &"x".repeat(i + 1))),
            false => fs::create_dir_all(t.path(path)).unwrap(),
        }
    }
}

#[test]
fn a_project_is_uploaded_folder_by_folder() {
    // At once, and with a new look after each item.
    for slice in [None, Some(Duration::ZERO)] {
        let mut t = Test::new(Setup { parallel: 1, ..PLAIN });
        t.cycle();
        let start = t.drive.log.borrow().len();
        write_project(&t);
        t.sync.slice = slice.unwrap_or(t.sync.slice);
        t.cycle();
        assert_eq!(t.sync.more, slice.is_some());
        t.cycles(30);
        assert_eq!(sent(&t, start), IN_ORDER);
        t.assert_synced();
    }
}

#[test]
fn an_interrupted_upload_goes_on_in_the_same_order() {
    for lost in 1..=IN_ORDER.len() as i32 {
        let mut t = Test::new(Setup { parallel: 1, ..PLAIN });
        t.cycle();
        let start = t.drive.log.borrow().len();
        write_project(&t);
        t.drive.lose_reply(lost, true);
        assert!(matches!(t.sync.cycle(), Err(Error::Temporary(_))));
        t.drive.offline.set(false);
        t.sync.remote.invalidate();
        t.cycles(2);
        assert_eq!(sent(&t, start), IN_ORDER, "after {lost}");
        t.assert_synced();
    }
}

#[test]
fn a_project_is_downloaded_folder_by_folder() {
    let mut t = Test::new(Setup { parallel: 1, ..PLAIN });
    t.cycle();
    let mut ids: BTreeMap<String, String> = BTreeMap::new();
    for (i, path) in IN_ORDER.iter().enumerate() {
        let (parent, name) = path.rsplit_once('/').unwrap_or(("", path));
        let data = path.contains('.').then(|| "x".repeat(i + 1));
        let id = t.drive.put(name, data.as_deref(), ids.get(parent).map_or("ROOT", |id| id));
        ids.insert(path.to_string(), id);
    }
    let shown = t.cycle() + "\n";
    let files: Vec<&str> = IN_ORDER.into_iter().filter(|p| p.contains('.')).collect();
    let mut places: Vec<(usize, &str)> = files.iter().map(|f| (shown.find(&format!("{f}\n")).unwrap_or_else(|| panic!("{f}: {shown}")), *f)).collect();
    places.sort();
    assert_eq!(places.into_iter().map(|(_, f)| f).collect::<Vec<_>>(), files);
    t.assert_synced();
}

#[test]
fn what_is_sent_while_folders_are_created_uses_all_connections() {
    let mut t = Test::new(Setup { parallel: 16, ..PLAIN });
    t.cycle();
    for p in 0..30 {
        for f in ["a", "lib/b", "lib/c"] {
            t.write(&format!("top/p{p}/{f}"), f);
        }
    }
    t.drive.delay.store(20, SeqCst);
    let begun = Instant::now();
    t.cycle();
    assert_eq!(t.drive.peak.load(SeqCst), 16);
    // 151 items, 16 at once; one after the other would take 3 seconds.
    assert!(begun.elapsed() < Duration::from_millis(1500), "{:?}", begun.elapsed());
    t.assert_synced();
}

#[test]
fn only_a_few_large_files_at_once() {
    let mut t = Test::new(Setup { parallel: 40, ..PLAIN });
    for i in 0..12 {
        t.write(&format!("large{i}"), &"x".repeat((5 << 20) + 1 + i));
    }
    t.drive.delay.store(30, SeqCst);
    t.cycle();
    assert_eq!(t.drive.peak.load(SeqCst), 8);
    t.assert_synced();
}

#[test]
fn more_downloads_at_once_only_while_they_are_quick() {
    let mut t = Test::new(Setup { parallel: 40, ..PLAIN });
    for i in 0..150 {
        t.drive.file(&format!("small{i:03}"), &format!("{i}"));
    }
    t.drive.delay.store(100, SeqCst); // enough for slow computers
    t.cycle();
    let peak = t.drive.peak.load(SeqCst);
    assert!((30..=40).contains(&peak), "{peak}");
    t.assert_synced();
    // Only a few large ones, and small ones do not wait for them.
    let mut t = Test::new(Setup { parallel: 40, ..PLAIN });
    for i in 0..12 {
        t.drive.file(&format!("a{i}"), &"x".repeat((5 << 20) + 1 + i));
    }
    t.drive.delay.store(200, SeqCst);
    t.cycle();
    assert_eq!(t.drive.peak.load(SeqCst), 8);
    t.assert_synced();
    for i in 0..12 {
        t.drive.write(&t.drive.find(&format!("a{i}")), &"y".repeat((5 << 20) + 1 + i));
    }
    for i in 0..5 {
        t.drive.file(&format!("b{i}"), "small");
    }
    t.drive.peak.store(0, SeqCst);
    t.cycle();
    assert_eq!(t.drive.peak.load(SeqCst), 13);
    t.assert_synced();
}

#[test]
fn a_new_look_does_not_wait_for_a_slow_upload() {
    let mut t = Test::new(Setup { parallel: 4, ..PLAIN });
    t.cycle();
    t.drive.delay.store(10, SeqCst);
    (t.sync.slice, t.sync.drain) = (Duration::from_millis(20), Duration::from_millis(50));
    t.write("slow.txt", "s");
    for i in 0..100 {
        t.write(&format!("up{i}.txt"), &format!("{i}"));
    }
    t.cycle();
    let (log, slow) = (t.drive.log.borrow().clone(), t.drive.find("slow.txt"));
    let before = log.iter().position(|id| *id == slow).unwrap();
    // It was 22 when the look waited.
    assert!(before > 35, "only {before} others were done in the meantime");
    while t.sync.more { t.cycle(); }
    t.assert_synced();
}

#[test]
fn new_folders_need_no_checks() {
    let mut t = nested(4);
    t.sync.remote.longest_feed = Some(usize::MAX); // a full listing would add to the counts
    t.sync.check(true).unwrap();
    let count = |t: &Test, name: &str| t.drive.calls.borrow().iter().filter(|c| **c == name).count();
    assert_eq!(count(&t, "create"), 1 + 5 + 5 + 15);
    assert_eq!((count(&t, "get"), count(&t, "list")), (1, 1), "only for the topmost folder");
    // In a later pass the folder is no longer new.
    t.drive.calls.borrow_mut().clear();
    t.write("top/late", "l");
    t.sync.check(true).unwrap();
    assert_eq!(["get", "list", "create"].map(|c| count(&t, c)), [1, 1, 1]);
    t.assert_synced();
}

#[test]
fn one_folder_fails() {
    let mut t = nested(4);
    *t.drive.refuse.borrow_mut() = Some("d2".into());
    t.cycle();
    let notes = t.sync.last_notes.clone().unwrap();
    assert_eq!(notes.into_keys().collect::<Vec<_>>(), ["top/d2"], "its contents are not reported one by one");
    let tree = t.drive.tree();
    assert!(!tree.keys().any(|k| k.starts_with("top/d2")));
    assert!((0..5).filter(|i| *i != 2).all(|i| tree.contains_key(&format!("top/d{i}/deep/z"))));
    *t.drive.refuse.borrow_mut() = None;
    t.restart(PLAIN).cycle();
    t.assert_synced();
}

#[test]
fn outage_while_creating_folders() {
    for lost in 1..=11 {
        let mut t = nested(4);
        t.drive.lose_reply(lost, true);
        assert!(matches!(t.sync.cycle(), Err(Error::Temporary(_))));
        t.drive.offline.set(false);
        t.sync.remote.invalidate();
        t.cycle();
        assert!(t.sync.last_notes.as_ref().unwrap().is_empty(), "duplicates on Drive");
        assert_eq!(t.drive.live().len(), 1 + 1 + 5 + 5 + 15);
        t.assert_synced();
    }
}

#[test]
fn one_lost_reply_stops_nothing_and_repeats_nothing() {
    for lost in 1..=26 {
        let mut t = nested(4);
        t.drive.lose_reply(lost, false);
        t.cycles(3);
        assert!(t.sync.last_notes.as_ref().unwrap().is_empty(), "duplicates on Drive");
        assert_eq!(t.drive.live().len(), 1 + 1 + 5 + 5 + 15);
        t.assert_synced();
    }
}

#[test]
fn an_item_that_appears_late_is_not_created_twice() {
    for late in 1..=26 {
        let mut t = nested(4);
        t.drive.late_in.set(late); // it is there only after the app has looked for it
        let shown = t.cycle();
        assert!(!shown.contains("already exists"), "{shown}");
        t.cycles(2);
        assert!(t.sync.last_notes.as_ref().unwrap().is_empty(), "duplicates on Drive");
        assert_eq!(t.drive.live().len(), 1 + 1 + 5 + 5 + 15);
        t.assert_synced();
    }
}

#[test]
fn a_repeat_that_drive_refuses_was_already_there() {
    let mut t = Test::new(PLAIN);
    t.write("a", "a");
    *t.drive.after_upload.borrow_mut() = Some(Box::new(|| Err(Error::Http(409, "already exists".into()))));
    t.cycle();
    assert!(t.sync.last_notes.as_ref().unwrap().is_empty());
    t.assert_synced();
}

// --- ignoring and recovery

#[test]
fn only_driveignore_decides() {
    let mut t = Test::bare(PLAIN);
    for rel in [".env", ".git/c", "node_modules/m", "a.log", "out/x", ".gdmon-tmp"] {
        t.write(rel, "x");
    }
    t.write(".driveignore", "*.log\n# note\nout/\n");
    contains!(t.cycle(), "ignoring:", "a.log");
    assert_eq!(t.drive.tree().into_keys().collect::<Vec<_>>(),
               [".env", ".git", ".git/c", "node_modules", "node_modules/m"]);
}

#[test]
fn everything_is_synced_without_driveignore() {
    let mut t = Test::bare(PLAIN);
    t.write(".env", "e"); t.write("node_modules/m", "m"); t.write(".gdmon-tmp", "ours");
    assert!(!t.cycle().contains("driveignore"));
    assert_eq!(t.drive.tree().into_keys().collect::<Vec<_>>(), [".env", "node_modules", "node_modules/m"]);
}

#[test]
fn settings_are_never_synced() {
    for rules in ["", "*.log\n"] {
        for (here, there) in [(true, false), (false, true), (true, true)] {
            let mut t = Test::new(PLAIN);
            if !rules.is_empty() {
                t.write(".driveignore", rules);
            }
            t.write("a", "a");
            if here { t.write(".drive", "folder_id = mine\n"); }
            if there { t.drive.file(".drive", "folder_id = theirs\n"); }
            t.cycles(2);
            assert_eq!(setup_file(&t), if here { "folder_id = mine\n" } else { "" }, "nobody can change them from Drive");
            let on_drive = t.drive.tree();
            assert_eq!(on_drive.get(".drive").cloned().flatten().as_deref(), there.then_some("folder_id = theirs\n"));
            assert!(on_drive.contains_key("a") && !t.sync.state.entries.contains_key(".drive"));
        }
    }
}

/// A folder with a secret file, watched, with what is said and where the mark is kept.
fn with_rules() -> (Test, Shown, PathBuf) {
    let mut t = Test::new(PLAIN);
    t.write(".env", "secret"); t.write("a", "a");
    t.cycles(2);
    let mark = t.tmp.path().join("mark.rules");
    let (mut t, shown, _) = watch_from(t, DELETE);
    t.sync.rules_mark = Some(mark.clone());
    t.sync.options.delete_wait = Duration::from_millis(300);
    t.cycles(3);
    assert!(mark.exists());
    shown.borrow_mut().clear();
    (t, shown, mark)
}

#[test]
fn lost_rules_stay_in_force() {
    let (mut t, shown, mark) = with_rules();
    t.remove(".driveignore");
    t.write("b", "b");
    t.sync.options.delete_wait = Duration::from_secs(1);
    t.sync.check(true).unwrap();
    t.sync.check(true).unwrap();
    assert!(t.sync.waiting > 0 && !shown.borrow().contains("missing"), "it may only be being saved: {}", shown.borrow());
    std::thread::sleep(Duration::from_millis(1100));
    for _ in 0..4 {
        t.sync.check(true).unwrap();
    }
    assert_eq!(shown.borrow().matches(".driveignore is missing\n    Still using the old rules. To remove them, create an empty .driveignore.").count(), 1);
    assert_eq!(t.sync.waiting, 0, "goes on as usual");
    let tree = t.drive.tree();
    assert!(tree.contains_key("b") && !tree.contains_key(".env"));

    age(&t.write(".driveignore", ".env\nb*\n"));
    t.write("bb", "x"); t.write("c", "c");
    std::thread::sleep(Duration::from_millis(1100));
    t.cycles(3);
    assert_eq!(shown.borrow().matches(".driveignore is back, using its rules").count(), 1, "{}", shown.borrow());
    let tree = t.drive.tree();
    assert!(tree.contains_key("c") && !tree.contains_key("bb") && !tree.contains_key(".env"));

    // Emptied on purpose. Then it may be removed as well.
    age(&t.write(".driveignore", "# nothing\n"));
    t.cycles(3);
    assert!(t.drive.tree().contains_key(".env") && !mark.exists());
    shown.borrow_mut().clear();
    t.remove(".driveignore"); t.cycles(3);
    assert!(!shown.borrow().contains("driveignore"), "{}", shown.borrow());
}

#[test]
fn does_not_start_without_the_rules_of_last_time() {
    for apply in [true, false] {
        let (mut t, _, mark) = with_rules();
        t.remove(".driveignore");
        t.restart(Setup { apply, ..DELETE });
        t.sync.rules_mark = Some(mark.clone());
        let error = t.sync.cycle().unwrap_err().to_string();
        assert!(error.contains(".driveignore is missing, but it was used last time.\nPut it back, or create an empty one"), "{error}");
        assert!(!t.drive.tree().contains_key(".env"));
        t.write(".driveignore", "");
        t.cycles(2);
        assert_eq!((t.drive.tree().contains_key(".env"), mark.exists()), (apply, !apply), "a preview changes nothing");
    }
}

#[test]
fn half_written_rules_are_not_used() {
    let (mut t, _, _) = with_rules();
    t.write(".driveignore", ""); // just now: more may follow
    t.sync.cycle().unwrap();
    assert!(t.sync.waiting > 0 && !t.drive.tree().contains_key(".env"));
    t.write(".driveignore", ".env\n");
    std::thread::sleep(Duration::from_millis(1100));
    t.cycles(3);
    assert!(!t.drive.tree().contains_key(".env"));
}

#[test]
fn what_was_typed_wins_over_the_files() {
    // The .drive list comes before what was typed.
    for (ignore, expected) in [(vec![], false), (vec!["!.env"], true), (vec!["!.env", ".env"], false)] {
        let mut t = Test::new(Setup { ignore: ignore.iter().map(|p| p.to_string()).collect(), ..PLAIN });
        t.write(".env", "e"); t.cycles(2);
        assert_eq!(t.drive.tree().contains_key(".env"), expected, "{ignore:?}");
    }
}

#[test]
fn editing_driveignore_takes_effect() {
    let mut t = Test::new(PLAIN);
    t.write("node_modules/m", "x"); t.cycle();
    assert!(t.drive.tree().is_empty());
    t.write(".driveignore", "# node_modules\n"); t.cycle();
    assert!(t.drive.tree().contains_key("node_modules/m"));
    t.write(".driveignore", "node_modules\n"); t.cycles(2); // ignoring it again deletes nothing
    assert!(t.drive.tree().contains_key("node_modules/m") && t.path("node_modules/m").exists());
}

#[test]
fn driveignore_from_drive_is_not_used() {
    let mut t = Test::bare(DELETE);
    t.write("secret.key", "s"); t.write("a", "a"); t.write(".driveignore", "*.key\n");
    t.cycles(2);
    assert_eq!(t.drive.tree().into_keys().collect::<Vec<_>>(), ["a"], "not uploaded");
    let theirs = t.drive.file(".driveignore", "a\n");
    t.cycles(2);
    assert_eq!(t.drive.tree().into_keys().collect::<Vec<_>>(), [".driveignore", "a"]);
    t.drive.write(&theirs, ""); t.cycles(2);
    t.drive.trash(&theirs); t.cycles(2);
    assert_eq!(fs::read_to_string(t.path(".driveignore")).unwrap(), "*.key\n", "neither edited nor deleted");
    assert!(!t.drive.tree().contains_key("secret.key"));
}

#[test]
fn ignoring_a_synced_file_deletes_nothing() {
    let mut t = Test::new(PLAIN);
    t.write("a.tmp", "a"); t.write("b", "b"); t.cycle();
    t.restart(Setup { ignore: vec!["*.tmp".into()], ..DELETE }).cycles(2);
    assert!(t.path("a.tmp").exists() && t.drive.tree().contains_key("a.tmp"));
}

#[test]
fn a_skipped_symlink_is_no_failure() {
    let mut t = Test::new(DELETE);
    t.write("a", "a"); symlink("a", t.path("link")).unwrap();
    assert!(run_once(&mut t.sync, &|_| Ok(())).unwrap());
    t.write("b", "1"); t.drive.file("b", "2");
    assert!(!run_once(&mut t.sync, &|_| Ok(())).unwrap(), "but a conflict is");
}

#[test]
fn recovery_cleanup() {
    let t = Test::new(PLAIN);
    let recovery = t.tmp.path().join("recovery");
    let today = chrono::Local::now().format("%Y%m%d-%H%M%S-bbbbbbbb").to_string();
    for name in ["20200101-000000-aaaaaaaa", &today, "mine"] {
        fs::create_dir_all(recovery.join(name)).unwrap();
    }
    let count = || fs::read_dir(&recovery).unwrap().count();
    t.sync.local.clean_recovery(0); assert_eq!(count(), 3);
    t.sync.local.clean_recovery(30); assert_eq!(count(), 2);
    assert!(recovery.join("mine").exists());
}

// --- random operations on both sides

struct Random(u64);

impl Random {
    fn below(&mut self, n: usize) -> usize {
        self.0 = self.0.wrapping_add(0x9E3779B97F4A7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58476D1CE4E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D049BB133111EB);
        ((z ^ (z >> 31)) % n as u64) as usize
    }
    fn pick<T: Clone>(&mut self, items: &[T]) -> T {
        items[self.below(items.len())].clone()
    }
}

const NAMES: [&str; 6] = ["a", "b", "c", "A", "dir", "é"];

fn local_step(t: &Test, r: &mut Random, body: &str) {
    let tree = t.files();
    let paths: Vec<PathBuf> = tree.keys().map(|k| t.path(k)).collect();
    let mut dirs = vec![t.root.clone()];
    dirs.extend(paths.iter().filter(|p| p.is_dir()).cloned());
    let target = r.pick(&dirs).join(r.pick(&NAMES));
    let taken = fs::read_dir(target.parent().unwrap()).unwrap().flatten().any(|e| {
        e.file_name().to_str().unwrap().to_lowercase() == target.file_name().unwrap().to_str().unwrap().to_lowercase()
    });
    let op = r.below(6);
    if op < 2 {
        if !taken {
            if r.below(3) == 0 { fs::create_dir(target).unwrap() } else { fs::write(target, body).unwrap() }
        }
    } else if !paths.is_empty() {
        let path = r.pick(&paths);
        match op {
            2 if path.is_file() => fs::write(path, body).unwrap(),
            3 if path.is_dir() => fs::remove_dir_all(path).unwrap(),
            3 => fs::remove_file(path).unwrap(),
            4.. if !taken && !target.starts_with(&path) => fs::rename(path, target).unwrap(),
            _ => {}
        }
    }
}

fn drive_step(t: &Test, r: &mut Random, body: &str) {
    let mut live = t.drive.live();
    live.retain(|m| m.name != ".driveignore");
    let mut dirs = vec!["ROOT".to_string()];
    dirs.extend(live.iter().filter(|m| m.is_folder()).map(|m| m.id.clone()));
    let (parent, name) = (r.pick(&dirs), r.pick(&NAMES));
    let free = !live.iter().any(|m| m.name.to_lowercase() == name.to_lowercase() && m.parents[0] == parent);
    let op = r.below(6);
    if op < 2 {
        if free {
            t.drive.put(name, (r.below(3) != 0).then_some(body), &parent);
        }
    } else if !live.is_empty() {
        let item = r.pick(&live);
        match op {
            2 if !item.is_folder() => t.drive.write(&item.id, body),
            3 => t.drive.trash(&item.id),
            4.. if free => {
                let mut above = parent.clone();
                while above != "ROOT" && above != item.id {
                    above = t.drive.items.borrow()[&above].parents[0].clone();
                }
                if above != item.id {
                    t.drive.change(&item.id, |m| { m.name = name.into(); m.parents = vec![parent] });
                }
            }
            _ => {}
        }
    }
}

/// Both sides must end up equal unless something is reported, stay that way,
/// and never lose content that the two sides had not already agreed on.
fn random_seeds(shard: u64) {
    let count: u64 = std::env::var("SEEDS").ok().and_then(|s| s.parse().ok()).unwrap_or(100);
    for seed in shard * count..(shard + 1) * count {
        let setup = || Setup { parallel: 1 + seed as usize % 8, ..DELETE_ANY };
        let (mut r, mut t, mut serial) = (Random(seed), Test::new(setup()), 0);
        for round in 0..6 {
            for _ in 0..1 + r.below(4) {
                serial += 1;
                let body = format!("content{serial}");
                if r.below(2) == 0 { local_step(&t, &mut r, &body) } else { drive_step(&t, &mut r, &body) }
            }
            if r.below(4) == 0 {
                if r.below(2) == 0 {
                    t.sync.end(); // otherwise like a crash, with an older list of Drive
                }
                t.restart(setup());
            }
            let agreed: BTreeSet<String> = t.sync.state.entries.values().map(|e| e.md5.clone()).collect();
            let before: BTreeSet<String> = t.files().into_values().chain(t.drive.tree().into_values()).flatten().collect();
            if seed % 3 == 0 {
                t.sync.slice = Duration::ZERO; // one transfer per pass
            }
            if seed % 2 == 0 {
                t.sync.follow = Duration::ZERO; // read the change feed all the time
            }
            // Read Drive while acting, and often all of it.
            (t.sync.remote.background, t.sync.remote.longest_feed) = (seed % 5 < 2, Some(1 + seed as usize % 3));
            t.cycles(5);
            for _ in 0..100 {
                if !t.sync.more && t.sync.remote.reading().is_none() { break }
                t.cycle();
            }
            assert!(!t.sync.more, "never finishes: seed {seed}");
            t.cycles(5);
            let context = format!("seed {seed} round {round}\nlocal {:?}\ndrive {:?}", t.files(), t.drive.tree());
            let mut after = t.recovered();
            after.extend(t.files().into_values().flatten());
            after.extend(t.drive.data.borrow().values().cloned()); // includes the trash
            for lost in before.difference(&after) {
                assert!(agreed.contains(&md5(lost)), "lost {lost}: {context}");
            }
            if t.sync.last_notes.as_ref().unwrap().is_empty() {
                assert_eq!(t.files(), t.drive.tree(), "{context}");
            }
            let stable = (t.files(), t.drive.log.borrow().len());
            t.cycle();
            assert_eq!(stable, (t.files(), t.drive.log.borrow().len()), "not stable: {context}");
        }
    }
}

/// Random operations while the direction changes. The side that is left alone must not
/// change at all, nor may anything be lost when the direction changes again.
fn random_directions(shard: u64) {
    let count: u64 = std::env::var("SEEDS").ok().and_then(|s| s.parse().ok()).unwrap_or(100);
    let only = std::env::var("ONLY").ok().map(|s| s.parse().unwrap());
    for seed in only.map_or(shard * count..(shard + 1) * count, |seed: u64| seed..seed + 1) {
        let setup = |direction| Setup { direction, delete: seed % 4 != 0, parallel: 1 + seed as usize % 8, ..DELETE_ANY };
        let mut last = Direction::Both;
        let (mut r, mut t, mut serial) = (Random(seed + 1_000_000), Test::new(setup(last)), 0);
        for round in 0..7 {
            if std::env::var("SAY").is_ok() { eprintln!("seed {seed} round {round}"); }
            // At times nothing happens in between, so that only the direction changes.
            for _ in 0..r.below(5) {
                serial += 1;
                let body = format!("content{serial}");
                if r.below(2) == 0 { local_step(&t, &mut r, &body) } else { drive_step(&t, &mut r, &body) }
            }
            let direction = r.pick(&Direction::ALL);
            if direction != last || r.below(4) == 0 {
                if r.below(2) == 0 {
                    t.sync.end();
                }
                t.restart(setup(direction));
            }
            if seed % 3 == 0 {
                t.sync.slice = Duration::ZERO; // one transfer per pass
            }
            (t.sync.remote.background, t.sync.remote.longest_feed) = (seed % 5 < 2, Some(1 + seed as usize % 3));
            let agreed: BTreeSet<String> = t.sync.state.entries.values().map(|e| e.md5.clone()).collect();
            if std::env::var("ONLY").is_ok() { // look closely at one seed
                let base = |t: &Test| t.sync.state.entries.iter().map(|(k, e)| format!("{k}[{} {}]", e.id, e.ino % 1000)).collect::<Vec<_>>().join(" ");
                println!("== round {round} {last:?} -> {direction:?}\n  base {}\n  asked {:?}\n  local {:?}\n  drive {:?}", base(&t), t.sync.state.asked, t.files(), t.drive.tree());
                for _ in 0..3 {
                    let before = t.output.borrow().len();
                    t.cycle();
                    println!("  did {:?}\n  base {}", &t.output.borrow()[before..], base(&t));
                }
            }
            let (local, drive, log) = (t.files(), t.drive.tree(), t.drive.log.borrow().len());
            t.cycles(5);
            for _ in 0..100 {
                if !t.sync.more && t.sync.remote.reading().is_none() { break }
                t.cycle();
            }
            t.cycles(3);
            let notes = t.sync.last_notes.clone().unwrap();
            let context = format!("seed {seed} round {round} {last:?} -> {direction:?}\nlocal {local:?}\n   -> {:?}\ndrive {drive:?}\n   -> {:?}\nnotes {notes:?}\n{}",
                                  t.files(), t.drive.tree(), t.output.borrow().join("\n"));
            match direction {
                Direction::Upload => assert_eq!(t.files(), local, "local files changed: {context}"),
                Direction::Download => assert_eq!(t.drive.log.borrow().len(), log, "Drive changed: {context}"),
                Direction::Both => {}
            }
            // What was left alone until now is not changed without asking.
            // Only the letter case may be taken from Drive, if both have the same thing.
            let lower = |tree: Tree| tree.into_iter().map(|(k, v)| (k.to_lowercase(), v)).collect::<Tree>();
            let kept = |before: &Tree, now: Tree| { let now = lower(now); lower(before.clone()).iter().all(|(k, v)| now.get(k) == Some(v)) };
            if last != direction {
                assert!(last != Direction::Upload || kept(&local, t.files()), "changed locally without asking: {context}");
                assert!(last != Direction::Download || kept(&drive, t.drive.tree()), "changed on Drive without asking: {context}");
            }
            let mut after = t.recovered();
            after.extend(t.files().into_values().flatten());
            after.extend(t.drive.data.borrow().values().cloned());
            for lost in local.values().chain(drive.values()).flatten() {
                assert!(after.contains(lost) || agreed.contains(&md5(lost)), "lost {lost}: {context}");
            }
            if notes.is_empty() {
                assert_eq!(t.files(), t.drive.tree(), "different, but not told: {context}");
            }
            let stable = (t.files(), t.drive.log.borrow().len());
            t.cycle();
            assert_eq!(stable, (t.files(), t.drive.log.borrow().len()), "not stable: {context}");
            last = direction;
        }
        // In the end, everything can be settled.
        for (step, choice) in [Choice::Local, Choice::Both, Choice::Local, Choice::Both, Choice::Local].into_iter().enumerate() {
            // On Linux there can be "a" and "A", of which the user has to rename one.
            let mut seen = BTreeSet::new();
            let twins: Vec<String> = t.files().into_keys().filter(|name| !seen.insert(name.to_lowercase())).collect();
            for name in twins.iter().filter(|name| !twins.iter().any(|t| name.starts_with(&format!("{t}/")))) {
                std::fs::rename(t.root.join(name), t.root.join(format!("{name} {step}"))).unwrap();
            }
            let mut names: BTreeSet<String> = t.files().into_keys().chain(t.drive.tree().into_keys()).collect();
            names.extend(t.sync.last_notes.iter().flat_map(|n| n.keys().cloned()));
            let resolve = names.into_iter().map(|name| (name, choice)).collect();
            t.restart(Setup { resolve, delete: true, ..setup(Direction::Both) }).cycles(6);
            if t.sync.last_notes.as_ref().unwrap().is_empty() { break }
            assert!(step < 4, "cannot be settled: seed {seed}\n{:?}\nlocal {:?}\ndrive {:?}\n{}", t.sync.last_notes, t.files(), t.drive.tree(), t.output.borrow().join("\n"));
        }
        t.assert_synced();
    }
}

/// What was renamed locally, and is left like that, keeps its new name for itself.
#[test]
fn a_name_that_was_taken_by_renaming_is_not_used_again() {
    for (name, new) in [("a", "a"), ("A", "a")] {
        let mut t = Test::new(DOWNLOAD);
        t.drive.put("old", Some("old"), "ROOT");
        t.cycles(2);
        t.mv("old", name);
        t.drive.put(new, Some("new"), "ROOT");
        t.drive.put("other", Some("other"), "ROOT");
        contains!(t.cycles(3), "same name; rename one of them");
        assert_eq!(t.files().into_keys().collect::<Vec<_>>(), [name, "other"]);
        assert_eq!(fs::read_to_string(t.path(name)).unwrap(), "old");
        // Once there is room, it arrives.
        t.mv(name, "b");
        t.restart(DOWNLOAD).cycles(2);
        assert_eq!(t.files(), tree(&[(new, Some("new")), ("b", Some("old")), ("other", Some("other"))]));
    }
}

const UPLOAD: Setup = Setup { apply: true, direction: Direction::Upload, delete: true, settle: 0, parallel: 4, confirm: true, ignore: vec![], resolve: vec![] };
const DOWNLOAD: Setup = Setup { apply: true, direction: Direction::Download, delete: true, settle: 0, parallel: 4, confirm: true, ignore: vec![], resolve: vec![] };

/// Files that both sides have, then the given direction.
fn one_way(setup: Setup) -> Test {
    let mut t = Test::new(DELETE_ANY);
    for name in ["edited", "deleted", "renamed", "both", "same", "dir/a", "dir/b", "p/x"] {
        t.write(name, &format!("{name} 0"));
    }
    t.cycles(2);
    t.assert_synced();
    t.restart(setup);
    t
}

/// The same changes on Drive as `change_locally` makes on this side.
fn change_drive(t: &Test) {
    let d = &t.drive;
    d.write(&d.find("edited"), "drive"); d.trash(&d.find("deleted")); d.rename(&d.find("renamed"), "other name");
    d.file("new", "n"); let f = d.folder("new dir"); d.put("in it", Some("i"), &f);
    d.put("c", Some("c"), &d.find("dir")); d.trash(&d.find("p"));
}

fn change_locally(t: &Test) {
    t.write("edited", "local"); t.remove("deleted"); t.mv("renamed", "other name");
    t.write("new", "n"); t.write("new dir/in it", "i"); t.write("dir/c", "c"); fs::remove_dir_all(t.path("p")).unwrap();
}

#[test]
fn upload_only_never_changes_local_files() {
    let mut t = one_way(UPLOAD);
    change_drive(&t);
    let (local, before) = (t.files(), t.drive.log.borrow().len());
    let text = t.cycles(3);
    assert_eq!((t.files(), t.drive.log.borrow().len()), (local, before), "nothing to do on either side");
    contains!(text, "edited: edited on Drive, not downloaded (direction = upload)", "deleted: deleted on Drive, kept locally (direction = upload)",
              "renamed: renamed or moved on Drive, not locally (direction = upload)", "new: added on Drive, not downloaded (direction = upload)",
              "new dir/in it: added on Drive", "dir/c: added on Drive", "p: deleted on Drive, kept locally", "p/x: deleted on Drive");
    assert_eq!(t.sync.problems, 0, "that is no problem");
    // Local changes go on arriving, also in what was renamed, deleted or added there.
    let renamed = t.drive.find("other name");
    t.write("renamed", "1"); t.write("deleted", "again"); t.write("p/y", "y"); t.write("new dir/mine", "m"); t.write("dir/a", "a1"); t.remove("dir/b"); t.mv("same", "dir/same");
    let local = t.files();
    t.cycles(3);
    assert_eq!(t.files(), local);
    let drive = t.drive.tree();
    for (name, text) in [("other name", "1"), ("deleted", "again"), ("p/y", "y"), ("new dir/mine", "m"), ("dir/a", "a1"), ("dir/same", "same 0"), ("edited", "drive")] {
        assert_eq!(drive.get(name), Some(&Some(text.to_string())), "{name}: {drive:?}");
    }
    assert_eq!(t.drive.find("other name"), renamed, "the same file as before");
    assert!(!drive.contains_key("dir/b") && !drive.contains_key("same") && !drive.contains_key("renamed") && !drive.contains_key("p/x"), "{drive:?}");
}

#[test]
fn download_only_never_changes_drive() {
    let mut t = one_way(DOWNLOAD);
    change_locally(&t);
    let (local, before) = (t.files(), t.drive.log.borrow().len());
    let text = t.cycles(3);
    assert_eq!((t.files(), t.drive.log.borrow().len()), (local, before), "nothing to do on either side");
    contains!(text, "edited: edited locally, not uploaded (direction = download)", "deleted: deleted locally, kept on Drive (direction = download)",
              "other name: renamed or moved locally, not on Drive (direction = download)", "new: added locally, not uploaded (direction = download)",
              "new dir/in it: added locally", "dir/c: added locally", "p: deleted locally, kept on Drive", "p/x: deleted locally");
    assert_eq!(t.sync.problems, 0);
    let d = t.drive.clone();
    d.write(&d.find("renamed"), "1"); d.write(&d.find("deleted"), "again"); d.put("y", Some("y"), &d.find("p"));
    d.write(&d.find("a"), "a1"); d.trash(&d.find("b"));
    let before = d.log.borrow().len();
    t.cycles(3);
    assert_eq!(d.log.borrow().len(), before);
    let local = t.files();
    for (name, text) in [("other name", "1"), ("deleted", "again"), ("p/y", "y"), ("dir/a", "a1"), ("edited", "local"), ("new", "n")] {
        assert_eq!(local.get(name), Some(&Some(text.to_string())), "{name}: {local:?}");
    }
    assert!(!local.contains_key("dir/b") && !local.contains_key("renamed") && !local.contains_key("p/x"), "{local:?}");
    assert!(t.recovered().contains("dir/b 0") && t.recovered().contains("renamed 0"));
}

#[test]
fn deletions_follow_the_direction() {
    for (setup, local) in [(UPLOAD, true), (DOWNLOAD, false)] {
        for delete in [true, false] {
            let mut t = one_way(Setup { delete, ..setup.clone() });
            if local { t.remove("deleted"); fs::remove_dir_all(t.path("dir")).unwrap(); t.drive.trash(&t.drive.find("same")); }
            else { t.drive.trash(&t.drive.find("deleted")); t.drive.trash(&t.drive.find("dir")); t.remove("same"); }
            t.cycles(3);
            let (here, there) = (t.files(), t.drive.tree());
            let (from, to) = if local { (&here, &there) } else { (&there, &here) };
            assert!(!from.contains_key("deleted") && !from.contains_key("dir"));
            assert_eq!((to.contains_key("deleted"), to.contains_key("dir/a")), (!delete, !delete));
            assert!(from.contains_key("same") && !to.contains_key("same"), "never the other way");
        }
    }
}

#[test]
fn a_deleted_folder_stays_for_what_was_added_to_it() {
    for new in [true, false] { // added, or only moved there
        let mut t = one_way(UPLOAD);
        let (dir, moved) = (t.drive.find("dir"), t.drive.find("same"));
        if new { t.drive.put("theirs", Some("t"), &dir); } else { t.drive.change(&moved, |m| m.parents = vec![dir.clone()]); }
        fs::remove_dir_all(t.path("dir")).unwrap();
        contains!(t.cycles(3), "dir: deleted locally, kept on Drive because of what was added there");
        assert_eq!(t.sync.problems, 0);
        let kept = if new { "dir/theirs" } else { "dir/same" };
        assert_eq!(t.drive.tree().into_keys().filter(|k| k.starts_with("dir")).collect::<Vec<_>>(), ["dir", kept]);
        assert!(t.path("same").exists());

        let mut t = one_way(DOWNLOAD);
        if new { t.write("dir/theirs", "t"); } else { t.mv("same", "dir/same"); }
        t.drive.trash(&t.drive.find("dir"));
        contains!(t.cycles(3), "dir: deleted on Drive, kept locally because of what was added here");
        assert_eq!(t.sync.problems, 0);
        assert_eq!(t.names().into_iter().filter(|k| k.starts_with("dir")).collect::<Vec<_>>(), ["dir", kept]);
    }
}

#[test]
fn moves_into_a_folder_that_the_other_side_deleted() {
    let mut t = one_way(UPLOAD);
    let id = t.drive.find("same");
    t.drive.trash(&t.drive.find("p")); t.cycle(); t.mv("same", "p/same"); t.cycles(3);
    assert_eq!((t.drive.find("same"), t.drive.tree().contains_key("p/same"), t.sync.problems), (id, true, 0));
    let mut t = one_way(DOWNLOAD);
    fs::remove_dir_all(t.path("p")).unwrap(); t.cycle();
    let p = t.drive.find("p");
    t.drive.change(&t.drive.find("same"), |m| m.parents = vec![p]);
    t.cycles(3);
    assert!(t.path("p/same").exists() && !t.path("same").exists() && t.sync.problems == 0);
}

#[test]
fn edits_follow_a_file_whose_old_folder_is_gone() {
    let mut t = one_way(UPLOAD);
    let (id, there) = (t.drive.find("x"), t.drive.folder("elsewhere"));
    t.drive.change(&id, |m| m.parents = vec![there]); t.drive.trash(&t.drive.find("p"));
    t.write("p/x", "edited here"); t.cycles(3);
    assert_eq!(t.drive.tree()["elsewhere/x"].as_deref(), Some("edited here"));
    assert!(!t.drive.tree().contains_key("p"), "the old folder does not come back for that");
    assert_eq!(t.sync.problems, 0, "{:?}", t.sync.last_notes);
}

#[test]
fn a_folder_is_not_moved_into_one_that_is_really_inside_it() {
    let mut t = one_way(UPLOAD);
    let p = t.drive.find("p");
    t.drive.change(&t.drive.find("dir"), |m| m.parents = vec![p]); // stays where it is here
    t.cycle(); t.mv("p", "dir/p");
    contains!(t.cycles(2), "would have to move into itself");
    let mut t = one_way(DOWNLOAD);
    t.mv("dir", "p/dir"); t.cycle();
    let dir = t.drive.find("dir");
    t.drive.change(&t.drive.find("p"), |m| m.parents = vec![dir]);
    contains!(t.cycles(2), "would have to move into itself");
    assert!(t.path("p/dir/a").exists());
}

#[test]
fn a_folder_is_never_moved_into_itself() {
    for (setup, choice) in [(DELETE_ANY, Choice::Local), (DELETE_ANY, Choice::Remote), (UPLOAD, Choice::Local), (DOWNLOAD, Choice::Remote)] {
        let mut t = one_way(setup.clone());
        if choice == Choice::Local {
            fs::create_dir(t.path("in")).unwrap(); t.mv("dir", "in/dir"); t.drive.rename(&t.drive.find("dir"), "in");
        } else {
            let folder = t.drive.folder("in");
            t.drive.change(&t.drive.find("dir"), |m| m.parents = vec![folder]); t.mv("dir", "in");
        }
        let resolve = |choice| vec![("dir".into(), choice), ("in".into(), choice)];
        contains!(t.restart(Setup { resolve: resolve(choice), ..setup.clone() }).cycles(2), "would have to move into itself");
        t.restart(Setup { resolve: resolve(Choice::Both), ..DELETE_ANY }).cycles(4);
        t.assert_synced();
        assert!(t.sync.last_notes.as_ref().unwrap().is_empty(), "{:?}", t.sync.last_notes);
    }
}

#[test]
fn a_file_changed_on_both_sides_is_a_conflict_in_each_direction() {
    for setup in [UPLOAD, DOWNLOAD] {
        for (choice, result) in [(Choice::Local, "l"), (Choice::Remote, "d")] {
            let mut t = one_way(setup.clone());
            t.write("both", "l"); t.drive.write(&t.drive.find("both"), "d");
            contains!(t.cycle(), "both: changed on both sides (use --resolve)");
            t.restart(Setup { resolve: vec![("both".into(), choice)], ..setup.clone() }).cycles(2);
            t.assert_synced();
            assert_eq!(t.files()["both"].as_deref(), Some(result), "also on the side that is left alone, as was asked for");
        }
    }
}

#[test]
fn nothing_left_alone_is_changed_later_without_asking() {
    for (upload, delete) in [(true, true), (true, false), (false, true), (false, false)] {
        let mut t = one_way(Setup { delete, ..if upload { UPLOAD } else { DOWNLOAD } });
        t.cycle();
        t.sync.end();
        if upload { change_drive(&t) } else { change_locally(&t) } // while the app does not run
        let (local, drive) = (t.files(), t.drive.tree());
        let was = if upload { "upload" } else { "download" };
        for _ in 0..3 { // is remembered
            let text = t.restart(DELETE_ANY).cycles(2);
            for name in ["edited", "deleted", "p"] {
                let line = text.lines().find(|l| l.contains(&format!(" {name}: "))).unwrap_or_else(|| panic!("{name}: {text}"));
                assert!(line.starts_with("conflict") && line.ends_with(&format!("while direction was {was} (use --resolve)")), "{line}");
            }
            contains!(text, &format!("while direction was {was}"));
            assert!(t.sync.problems > 0);
        }
        // What is new replaces nothing, so it just arrives.
        for (before, now) in [(local, t.files()), (drive, t.drive.tree())] {
            assert!(before.iter().all(|(k, v)| now.get(k) == Some(v)), "{before:?} {now:?}");
            assert!(now.contains_key("new dir/in it") && now.contains_key("dir/c") && now.contains_key("new"));
        }
        for choice in [Choice::Local, Choice::Remote, Choice::Both] {
            let copy = t.files();
            let names = ["edited", "deleted", "renamed", "p"];
            let resolve = names.iter().map(|n| (n.to_string(), choice)).collect();
            let mut u = one_way(if upload { UPLOAD } else { DOWNLOAD });
            u.cycle();
            if upload { change_drive(&u) } else { change_locally(&u) }
            u.restart(Setup { resolve, ..DELETE_ANY }).cycles(4);
            u.assert_synced();
            assert!(u.sync.last_notes.as_ref().unwrap().is_empty() && u.sync.state.asked.is_empty());
            let files = u.files();
            // Those with the change win, or those without it.
            let changed = (choice == Choice::Remote) == upload && choice != Choice::Both;
            if choice == Choice::Both {
                assert!(files.contains_key("deleted") && files.contains_key("p/x") && files.contains_key("renamed") && files.contains_key("other name"), "{files:?}");
                assert!(files.keys().any(|k| k.starts_with("edited (")), "{files:?}");
            } else {
                assert_eq!(files.contains_key("deleted"), !changed);
                assert_eq!(files.contains_key("p/x"), !changed);
                assert_eq!((files.contains_key("other name"), files.contains_key("renamed")), (changed, !changed));
                assert_eq!(files["edited"].as_deref() == Some("edited 0"), !changed);
            }
            assert_eq!(copy, t.files());
        }
    }
}

#[test]
fn what_was_left_alone_can_be_fetched_or_sent_one_by_one() {
    let mut t = one_way(UPLOAD);
    change_drive(&t);
    let before = t.files();
    let wish = |name: &str, choice| (name.to_string(), choice);
    t.restart(Setup { resolve: vec![wish("edited", Choice::Remote), wish("new dir/in it", Choice::Remote), wish("deleted", Choice::Local),
                                    wish("new", Choice::Local), wish("renamed", Choice::Local)], ..UPLOAD }).cycles(3);
    let (local, drive) = (t.files(), t.drive.tree());
    assert_eq!(local["edited"].as_deref(), Some("drive"));
    assert!(local.contains_key("new dir/in it") && !local.contains_key("new"));
    assert!(drive.contains_key("deleted") && drive.contains_key("renamed") && drive.contains_key("new"), "never deletes what is only there: {drive:?}");
    assert!(local.len() == before.len() + 2 && local.contains_key("p/x"));
}

#[test]
fn a_preview_of_a_direction_changes_nothing() {
    for setup in [UPLOAD, DOWNLOAD] {
        let mut t = one_way(DELETE_ANY);
        change_drive(&t); t.write("mine", "m"); t.write("same", "1");
        let before = (t.files(), t.drive.tree(), t.drive.log.borrow().len());
        let upload = setup.direction == Direction::Upload;
        let text = t.restart(Setup { apply: false, ..setup }).cycle();
        assert_eq!(text.contains("would upload         mine"), upload, "{text}");
        assert_eq!(text.contains("would download       new"), !upload, "{text}");
        assert_eq!(before, (t.files(), t.drive.tree(), t.drive.log.borrow().len()));
        t.restart(DELETE_ANY).cycles(3);
        t.assert_synced();
        assert!(t.sync.last_notes.as_ref().unwrap().is_empty(), "the direction of a preview is not remembered");
    }
}

#[test]
fn an_interrupted_change_of_direction_still_asks() {
    let mut t = one_way(UPLOAD);
    t.cycle();
    change_drive(&t);
    for i in 0..5 { t.write(&format!("mine/{i}"), "m"); }
    t.restart(DELETE_ANY);
    t.drive.lose_reply(2, true); // the first pass ends in an outage
    assert!(t.sync.cycle().is_err());
    t.drive.offline.set(false);
    let text = t.restart(DELETE_ANY).cycles(3);
    contains!(text, "edited: edited on Drive while direction was upload", "deleted: deleted on Drive while direction was upload");
    assert!(t.path("deleted").exists() && t.files()["edited"].as_deref() == Some("edited 0"));
}

#[test]
fn left_alone_is_said_once_and_in_few_lines() {
    let (mut t, shown, _) = watching(UPLOAD);
    t.write("mine", "m"); t.write("dir/mine too", "a");
    std::thread::sleep(Duration::from_millis(1100)); // no longer being written
    t.cycles(3);
    let folder = t.drive.folder("photos");
    for i in 0..35 { t.drive.put(&format!("{i}.jpg"), Some("x"), &folder); }
    shown.borrow_mut().clear();
    t.cycles(4);
    let text = shown.borrow().clone();
    assert_eq!(text.matches("photos").count(), 1, "{text}");
    assert!(text.contains("photos/ added on Drive, not downloaded (36 items)"), "{text}");
    shown.borrow_mut().clear();
    t.drive.write(&t.drive.find("mine"), "2"); t.drive.trash(&t.drive.find("mine too")); t.cycles(4);
    let text = shown.borrow().clone();
    assert!(text.contains("mine edited on Drive, not downloaded") && text.contains("dir/mine too deleted on Drive, kept locally") && !text.contains('!') && !text.contains("photos"), "{text}");
    shown.borrow_mut().clear();
    t.write("mine", "2");
    std::thread::sleep(Duration::from_millis(1100));
    t.cycles(4);
    assert!(shown.borrow().contains("mine is in sync again"), "{}", shown.borrow());
}

#[test]
fn random_directions_0() { random_directions(0) }
#[test]
fn random_directions_1() { random_directions(1) }
#[test]
fn random_directions_2() { random_directions(2) }
#[test]
fn random_directions_3() { random_directions(3) }

#[test]
fn long_transfers_are_split_and_deletions_come_last() {
    let mut t = Test::new(DELETE_ANY);
    t.write("old.txt", "old");
    t.write("edited.txt", "one");
    t.cycles(3);
    t.assert_synced();
    for i in 0..6 {
        t.write(&format!("new/{i}.txt"), &format!("new {i}"));
    }
    t.write("edited.txt", "two");
    t.remove("old.txt");
    t.sync.slice = Duration::ZERO;
    t.cycle();
    assert!(t.sync.more && t.sync.unfinished());
    assert_eq!(t.drive.tree()["edited.txt"].as_deref(), Some("two"), "edits go first");
    let mut passes = 1;
    while t.sync.more {
        assert!(t.drive.tree().contains_key("old.txt"), "deletions wait for the transfers");
        t.cycle();
        passes += 1;
        assert!(passes < 30);
    }
    assert!(passes > 3);
    t.cycles(3);
    t.assert_synced();
    assert!(!t.drive.tree().contains_key("old.txt"));
}

#[test]
fn changes_are_read_during_transfers() {
    let mut t = Test::new(DELETE_ANY);
    t.cycles(2);
    for i in 0..60 {
        t.write(&format!("{i}.txt"), &format!("text {i}"));
    }
    t.drive.delay.store(5, SeqCst);
    t.sync.follow = Duration::from_millis(1);
    t.cycle();
    t.assert_synced();
    let other = t.drive.file("theirs.txt", "from Drive");
    t.drive.calls.borrow_mut().clear();
    t.sync.remote.refresh().unwrap();
    let pages = t.drive.calls.borrow().iter().filter(|c| **c == "changes").count();
    assert!(pages < 15, "60 of our own changes, two per page, were mostly read before: {pages}");
    t.cycle();
    assert!(t.files().contains_key("theirs.txt"), "nothing is missed: {other}");
    t.assert_synced();
}

#[test]
fn a_long_change_feed_is_cut_short() {
    let mut t = Test::new(DELETE_ANY);
    let a = t.drive.file("a", "0");
    let outside = t.drive.put("elsewhere", Some("0"), "ELSEWHERE");
    t.cycles(2);
    let count = |t: &Test, name| t.drive.calls.borrow().iter().filter(|c| **c == name).count();
    for (id, news) in [(&outside, false), (&a, true)] {
        (0..200).for_each(|i| t.drive.write(id, &i.to_string())); // 100 pages
        t.drive.calls.borrow_mut().clear();
        assert_eq!(t.sync.remote.refresh().unwrap(), news);
        assert_eq!((count(&t, "changes"), count(&t, "start")), (3, 1), "a small folder is quicker to list");
        t.cycles(2);
        t.assert_synced();
    }
    assert_eq!(t.files()["a"].as_deref(), Some("199"));
}

/// Many changes that make the app read all of Drive again in the background.
fn read_in_background(t: &mut Test) {
    let outside = t.drive.put("elsewhere", Some("0"), "ELSEWHERE");
    t.cycles(2);
    (0..200).for_each(|i| t.drive.write(&outside, &i.to_string()));
    t.sync.remote.background = true;
}

#[test]
fn drive_is_read_in_the_background() {
    let mut t = Test::new(DELETE_ANY);
    t.write("gone", "g"); t.write("dir/a", "a"); t.write("dir/b", "b");
    read_in_background(&mut t);
    let theirs = t.drive.file("theirs", "1");
    t.drive.list_delay.store(400, SeqCst);
    t.remove("gone"); t.write("new", "n");
    let begun = Instant::now();
    t.sync.cycle().unwrap();
    t.sync.cycle().unwrap();
    let (took, reading) = (begun.elapsed(), t.sync.remote.reading().is_some() && !t.sync.remote.has_read());
    t.read_on();
    assert!(reading && took < Duration::from_millis(350), "did not wait: {took:?}");
    let tree = t.drive.tree();
    assert!(tree.contains_key("new") && !tree.contains_key("gone"), "local changes went ahead");
    assert!(!t.path("theirs").exists());
    t.drive.list_delay.store(0, SeqCst);
    t.cycle();
    assert!(t.path("theirs").exists(), "{theirs}: then comes what is new on Drive");
    t.cycles(3);
    t.assert_synced();
    assert!(!t.path("gone").exists());
}

/// Drive reports each item of a large deletion, faster than the reports can be read.
#[test]
fn an_endless_change_feed_holds_up_nothing() {
    for background in [true, false] {
        let mut t = Test::new(DELETE_ANY);
        t.write("a", "1");
        *t.drive.flood.borrow_mut() = Some(t.drive.put("elsewhere", Some("0"), "ELSEWHERE"));
        t.sync.remote.background = background;
        for i in 0..5 {
            t.drive.file(&format!("theirs {i}"), "1");
            t.write(&format!("ours {i}"), "1");
            t.drive.calls.borrow_mut().clear();
            for _ in 0..3 {
                t.sync.check(true).unwrap();
                let begun = Instant::now();
                while t.sync.remote.reading().is_some() && !t.sync.remote.has_read() {
                    assert!(begun.elapsed() < Duration::from_secs(5), "never ends");
                    std::thread::sleep(Duration::from_millis(1));
                }
            }
            t.sync.check(true).unwrap();
            t.read_on();
            assert!(t.path(&format!("theirs {i}")).exists() && t.drive.tree().contains_key(&format!("ours {i}")));
            let pages = t.drive.calls.borrow().iter().filter(|c| **c == "changes").count();
            assert!(pages <= 4 * 7, "{pages} pages for four looks");
        }
        *t.drive.flood.borrow_mut() = None;
        for _ in 0..200 { t.cycle(); }
        t.assert_synced();
    }
}

#[test]
fn unfinished_downloads_of_a_killed_program_are_removed() {
    let mut ended = std::process::Command::new(if cfg!(windows) { "hostname" } else { "true" })
        .stdout(std::process::Stdio::null()).spawn().unwrap();
    let old = ended.id();
    ended.wait().unwrap();
    drop(ended); // Windows remembers it for as long as someone holds it
    let left = [format!(".gdmon-{old}-aB3xYz"), format!("dir/.gdmon-{old}-000000")];
    let keep = [format!(".gdmon-{}-aB3xYz", std::process::id()), if cfg!(windows) { ".gdmon-4-aB3xYz" } else { ".gdmon-1-aB3xYz" }.into(), // both are running
                ".gdmon-notes".into(), format!(".gdmon-{old}-my notes"), format!(".gdmon-{old}-aB3xYz.txt"), format!("gdmon-{old}-aB3xYz")];
    let folder = format!("dir/.gdmon-{old}-folder");
    for apply in [false, true] {
        let mut t = Test::new(Setup { apply, ..PLAIN });
        for name in left.iter().chain(&keep) { t.write(name, "part"); }
        t.write(&format!("{folder}/mine"), "not a file of ours");
        let shown = t.cycle();
        for name in &left { assert_eq!(t.path(name).exists(), !apply, "{name}, apply: {apply}"); }
        for name in &keep { assert!(t.path(name).exists(), "{name}"); }
        assert!(t.path(&format!("{folder}/mine")).exists());
        assert!(left.iter().all(|name| !shown.split([',', ' ', '\n']).any(|word| word == name)), "nobody has to know: {shown}");
        assert!(!t.drive.tree().keys().any(|k| k.contains(".gdmon-")));
    }
}

#[test]
fn what_was_read_before_our_own_changes_does_not_undo_them() {
    for feed in [1, usize::MAX] { // all of Drive, or only the changes
        let mut t = Test::new(DELETE_ANY);
        t.write("gone", "g"); t.write("edited", "1"); t.write("old", "same");
        read_in_background(&mut t);
        // These are in the change feed as well, as they were.
        for name in ["gone", "edited", "old"] {
            let id = t.drive.find(name);
            t.drive.log.borrow_mut().push(id);
        }
        t.sync.remote.longest_feed = Some(feed);
        t.drive.delay.store(300, SeqCst); // Drive is read long before these arrive there
        t.remove("gone"); t.write("edited", "2"); t.write("sub/new", "n");
        fs::rename(t.path("old"), t.path("renamed")).unwrap();
        t.cycle();
        assert!(t.sync.remote.has_read());
        t.drive.delay.store(0, SeqCst);
        let (local, drive) = (t.files(), t.drive.tree());
        assert_eq!(local.keys().collect::<Vec<_>>(), ["edited", "renamed", "sub", "sub/new"]);
        assert_eq!(local, drive);
        let before = t.drive.log.borrow().len();
        for _ in 0..4 {
            t.cycle();
            assert_eq!((t.files(), t.drive.tree()), (local.clone(), drive.clone()), "nothing comes back, not even for a moment");
        }
        assert_eq!(t.drive.log.borrow().len(), before, "and nothing is sent twice");
        t.assert_synced();
        assert!(t.sync.last_notes.as_ref().unwrap().is_empty());
    }
}

#[test]
fn says_that_drive_is_read_again() {
    struct Slow(usize);
    impl LocalChanges for Slow {
        fn wait(&mut self, until: Instant, _: &[String]) -> Result<bool> {
            let left = until.saturating_duration_since(Instant::now());
            self.0 += 1;
            if left > Duration::from_secs(60) || self.0 > 12 { return Err(Error::Stopped) } // all was read
            std::thread::sleep(left);
            Ok(false)
        }
    }
    for news in [true, false] {
        let (mut t, shown, line) = watching(PLAIN);
        t.cycles(3);
        assert!(shown.borrow().contains("✓ In sync"), "{}", shown.borrow());
        read_in_background(&mut t);
        if news { t.drive.file("theirs", "1"); }
        t.drive.list_delay.store(800, SeqCst); // two levels of folders at least
        line.borrow_mut().clear();
        let mut changes = Slow(0);
        let outcome = watch(&mut t.sync, &mut changes, Duration::from_secs(3600), &|_| Ok(()));
        assert!(matches!(outcome, Err(Error::Stopped)));
        t.read_on();
        assert!(line.borrow().contains("● Reading the Drive folder again… · 26 files, 5 folders in sync · "), "{}", line.borrow());
        assert!(line.borrow().contains(&format!("● Monitoring · {} files, 5 folders in sync · ", 26 + usize::from(news))), "{}", line.borrow());
        t.sync.end();
        assert_eq!(t.path("theirs").exists(), news, "used at once, not after the interval");
        assert!(line.borrow().ends_with("\x1b[2A\x1b[J"), "and the line is gone: {:?}", line.borrow());
    }
}

#[test]
fn random_operations_0() { random_seeds(0) }
#[test]
fn random_operations_1() { random_seeds(1) }
#[test]
fn random_operations_2() { random_seeds(2) }
#[test]
fn random_operations_3() { random_seeds(3) }

#[test]
fn problems_are_listed_after_the_summary() {
    let mut t = Test::new(Setup { parallel: 4, ..PLAIN });
    let shown: Rc<RefCell<String>> = Rc::default();
    let (bar, out) = (shown.clone(), shown.clone());
    t.sync.progress = Some(Progress::new(Box::new(move |text| *bar.borrow_mut() += text), Box::new(|| (100, 30))));
    t.sync.options.out = Box::new(move |text| *out.borrow_mut() += &format!("[{text}]"));
    t.sync.watching = true;
    for i in 0..30 {
        t.write(&format!("{i}.txt"), "x");
    }
    t.write("Secret.txt", "x");
    *t.drive.refuse.borrow_mut() = Some("Secret.txt".into());
    t.cycle();
    let text = shown.borrow().clone();
    let text = &text[text.find("[✓").expect("a summary")..];
    assert!(text.starts_with("[✓ 30 files uploaded in "), "{text}");
    assert!(text.contains(")][! 1 file could not be uploaded:\n    Secret.txt: ") && text.matches('[').count() == 2, "{text}");
    // Nothing new, nothing to say.
    shown.borrow_mut().clear();
    t.cycle();
    assert_eq!(*shown.borrow(), "");
    // Stopped in the middle: say what is known by then.
    t.write("A.txt", "x"); // before the larger ones
    *t.drive.refuse.borrow_mut() = Some("A.txt".into());
    for i in 0..30 {
        t.write(&format!("more/{i}.txt"), "xx");
    }
    t.drive.lose_reply(20, true);
    let _ = run_once(&mut t.sync, &|_| Err(Error::Stopped));
    t.sync.end();
    let text = shown.borrow().clone();
    assert!(text.contains(" could not be uploaded:\n") && text.contains("    A.txt: "), "{text}");
}

#[test]
fn a_drive_folder_tells_where_it_is() {
    let t = Test::new(PLAIN);
    let work = t.drive.put("Work", None, "ROOT");
    let photos = t.drive.put("Photos", None, &work);
    let lost = t.drive.put("Shared", None, "not for us");
    let path = |id: &str| path_of(&*t.sync.remote.drive, &t.sync.remote.drive.get(id).unwrap().unwrap());
    assert_eq!(path(&photos), "Top/Work/Photos");
    assert_eq!(path(&lost), "Shared", "only what we may see");
}

#[test]
fn symlinks_are_counted_unless_something_belongs_to_them() {
    let mut t = Test::new(PLAIN);
    t.write("a.txt", "a"); t.write("b.txt", "b");
    for i in 0..3 {
        symlink("a.txt", t.path(&format!("link{i}"))).unwrap();
    }
    let text = t.cycle();
    assert!(text.contains("  3 symlinks skipped, Google Drive can't store them") && !text.contains("needs attention"), "{text}");
    // This one takes the place of a synced file, which stays on Drive.
    fs::remove_file(t.path("b.txt")).unwrap(); symlink("a.txt", t.path("b.txt")).unwrap();
    let text = t.cycle();
    assert!(text.contains("  3 symlinks skipped") && text.contains("needs attention      b.txt: symlinks are not synced"), "{text}");
    t.sync.name_symlinks = true;
    t.output.borrow_mut().clear();
    symlink("a.txt", t.path("link3")).unwrap();
    let text = t.cycle();
    assert!(text.contains("link0: symlinks are not synced") && !text.contains("skipped"), "{text}");
}

#[test]
fn deletions_are_told_in_order() {
    let (mut t, shown, line) = watching(DELETE);
    t.sync.yes = true;
    symlink("d0", t.path("link")).unwrap();
    fs::remove_dir_all(t.path("d")).unwrap();
    t.sync.cycle().unwrap();
    assert_eq!(*shown.borrow(), "", "not before the deletion is certain");
    assert!(line.borrow().ends_with("| Moving 28 items in d to the Drive trash…\x1b[K\n\x1b[J"), "{:?}", line.borrow());
    std::thread::sleep(Duration::from_millis(1100));
    t.sync.cycle().unwrap();
    let text = shown.borrow().clone();
    let parts = ["[✓ Moved to Drive trash: d/ (28 items)]", "[✓ In sync: 2 files, 1 folder]", "[  1 symlink skipped"];
    let places: Vec<Option<usize>> = parts.iter().map(|p| text.find(p)).collect();
    assert!(places.iter().all(Option::is_some) && places.is_sorted(), "{text}");
    // While watching: a line for what happened, and no more.
    let then = |t: &mut Test| {
        shown.borrow_mut().clear();
        t.sync.cycle().unwrap();
        std::thread::sleep(Duration::from_millis(1100));
        t.sync.cycle().unwrap();
        let text = shown.borrow().clone();
        text
    };
    fs::remove_file(t.path("link")).unwrap(); fs::remove_file(t.path("d0")).unwrap();
    let text = then(&mut t);
    assert!(text.ends_with("  ✓ Moved to Drive trash: d0]") && text.matches('[').count() == 1, "{text}");
    symlink("d-x", t.path("other")).unwrap();
    let text = then(&mut t);
    assert!(text.ends_with("  1 new symlink skipped, Google Drive can't store it]") && text.matches('[').count() == 1, "{text}");
}

/// While nothing happens, each step may change something and says whether that was noticed.
struct Steps(Vec<Box<dyn FnMut() -> bool>>);
impl LocalChanges for Steps {
    fn wait(&mut self, _: Instant, _: &[String]) -> Result<bool> {
        if self.0.is_empty() { Err(Error::Stopped) } else { Ok(self.0.remove(0)()) }
    }
}

#[test]
fn the_last_line_follows_what_happens() {
    let (mut t, shown, line) = watching(PLAIN);
    // What was drawn since the last look.
    let look = |line: &Shown| std::mem::take(&mut *line.borrow_mut());
    let status = |text: &str| text.rsplit_once('●').map(|(_, rest)| rest.trim().split('\x1b').next().unwrap().to_string());
    let (a, b, c, d) = (line.clone(), line.clone(), line.clone(), line.clone());
    let (path, conflict, fake) = (t.path("new.txt"), t.path("new.txt"), t.drive.clone());
    let old = std::time::SystemTime::now() - Duration::from_secs(5);
    let write = move |path: &std::path::Path, text: &str| {
        fs::write(path, text).unwrap();
        fs::File::options().write(true).open(path).unwrap().set_modified(old).unwrap();
    };
    let steps: Vec<Box<dyn FnMut() -> bool>> = vec![
        Box::new(move || { assert_eq!(status(&look(&a)).unwrap(), "Monitoring · 26 files, 5 folders in sync · Ctrl+C to stop"); false }),
        Box::new(move || { assert!(!look(&b).contains("Monitoring"), "not drawn again"); write(&path, "1"); true }),
        Box::new(move || {
            let text = status(&look(&c)).unwrap();
            assert!(text.starts_with("Monitoring · 27 files, 5 folders in sync · last change ") && text.ends_with(" · Ctrl+C to stop"), "{text}");
            write(&conflict, "here");
            fake.write(&fake.find("new.txt"), "there");
            true
        }),
        Box::new(move || {
            let text = look(&d);
            assert!(status(&text).unwrap().starts_with("Monitoring · 1 conflict, use --resolve · 27 files, 5 folders in sync · last"), "{text:?}");
            false
        }),
    ];
    assert!(matches!(watch(&mut t.sync, &mut Steps(steps), Duration::from_secs(5), &|_| Ok(())), Err(Error::Stopped)));
    t.sync.end();
    assert!(line.borrow().ends_with("\x1b[2A\x1b[J"), "gone at the end: {:?}", line.borrow());
    let text = shown.borrow().clone();
    assert_eq!(text.matches("[\n").count(), 1, "one empty line, above the first message: {text}");
    assert!(text.starts_with("[✓ In sync: 26 files, 5 folders][\n") && text.contains("✓ Uploaded new.txt]") && text.contains("! 1 conflict:") && !text.contains("Monitoring"), "{text}");
}

#[test]
fn the_last_line_is_back_after_a_deletion() {
    let (mut t, shown, line) = watching(DELETE);
    let (path, a, b) = (t.path("d0"), line.clone(), line.clone());
    let steps: Vec<Box<dyn FnMut() -> bool>> = vec![
        Box::new(move || { fs::remove_file(&path).unwrap(); true }),
        Box::new(move || {
            assert!(a.borrow().ends_with(" to the Drive trash…\x1b[K\n\x1b[J"), "{:?}", a.borrow());
            std::thread::sleep(Duration::from_millis(1100));
            false
        }),
        Box::new(move || {
            let text = b.borrow().clone();
            assert!(text.ends_with(" · Ctrl+C to stop\x1b[K\n\x1b[J") && text.contains("● Monitoring · 25 files, 5 folders"), "{text:?}");
            false
        }),
    ];
    assert!(matches!(watch(&mut t.sync, &mut Steps(steps), Duration::from_secs(5), &|_| Ok(())), Err(Error::Stopped)));
    assert!(shown.borrow().contains("✓ Moved to Drive trash: d0]"), "{}", shown.borrow());
}

#[test]
fn an_outage_is_shown_in_the_last_line() {
    let (mut t, shown, line) = watching(PLAIN);
    let (tries, slept) = (Rc::new(Cell::new(0)), Cell::new(0));
    let failing = tries.clone();
    *t.drive.after_changes.borrow_mut() = Some(Box::new(move || {
        failing.set(failing.get() - 1);
        if (0..3).contains(&failing.get()) { Err(Error::Temporary("Dns Failed".into())) } else { Ok(()) }
    }));
    let steps: Vec<Box<dyn FnMut() -> bool>> = vec![Box::new(move || { tries.set(3); true }), Box::new(|| false)];
    let drawn = line.clone();
    let sleep = |_| {
        let text = std::mem::take(&mut *drawn.borrow_mut());
        assert!(text.contains("● Drive can't be reached, trying again · Dns Failed · Ctrl+C to stop"), "{text:?}");
        slept.set(slept.get() + 1);
        Ok(())
    };
    assert!(matches!(watch(&mut t.sync, &mut Steps(steps), Duration::from_secs(5), &sleep), Err(Error::Stopped)));
    assert!(slept.get() >= 2, "{}", slept.get());
    assert!(line.borrow().contains("● Monitoring · 26 files"), "{:?}", line.borrow());
    let text = shown.borrow().clone();
    assert!(text.contains("  ✓ Connected to Drive again after ") && !text.contains("reached"), "{text}");
}

// --- the saved list of the Drive folder

/// Things happen on both sides while the program is not running.
fn meanwhile(t: &mut Test) {
    t.drive.file("theirs.txt", "from Drive");
    let folder = t.drive.folder("new folder");
    t.drive.put("inside.txt", Some("inside"), &folder);
    let (edited, trashed) = (t.drive.find("edited.txt"), t.drive.find("trashed.txt"));
    t.drive.data.borrow_mut().insert(edited.clone(), "edited on Drive".into());
    t.drive.change(&edited, |_| ());
    t.drive.change(&trashed, |m| m.trashed = true);
    t.write("ours.txt", "local");
    t.drive.calls.borrow_mut().clear();
}

fn saved(setup: Setup) -> Test {
    let mut t = Test::new(setup);
    for name in ["edited.txt", "trashed.txt", "same.txt", "sub/deep.txt"] {
        t.write(name, name);
    }
    t.cycles(2);
    t.assert_synced();
    t
}

fn check(t: &mut Test, reads_everything: bool) {
    t.sync.remote.longest_feed = Some(10); // the fake has only two changes on a page
    t.cycle();
    assert_eq!(t.drive.calls.borrow().contains(&"start"), reads_everything);
    t.cycle();
    let files = t.files();
    assert!(["theirs.txt", "new folder/inside.txt", "ours.txt", "same.txt"].iter().all(|f| files.contains_key(*f)), "{files:?}");
    assert_eq!(files["edited.txt"].as_deref(), Some("edited on Drive"));
    assert!(!files.contains_key("trashed.txt"));
    t.assert_synced();
}

#[test]
fn the_next_start_only_asks_what_has_changed() {
    let mut t = saved(DELETE_ANY);
    t.sync.end();
    meanwhile(&mut t);
    t.restart(DELETE_ANY);
    check(&mut t, false);
}

#[test]
fn after_a_crash_the_older_list_is_brought_up_to_date() {
    let mut t = saved(DELETE_ANY); // saved at the first look, and not at the end
    meanwhile(&mut t);
    t.restart(DELETE_ANY);
    check(&mut t, false);
}

#[test]
fn a_doubtful_list_is_not_used() {
    use gdmon::listing;
    let day = listing::LONGEST;
    let resave = |path: &Path, root: &str, cursor: Option<&str>, age: i64| {
        let l = listing::load(path, "ROOT").unwrap();
        listing::save(path, root, cursor.unwrap_or(&l.cursor), listing::now().saturating_add_signed(-age), &l.nodes).unwrap();
    };
    let spoil: [(&str, &dyn Fn(&Path)); 8] = [
        ("cut off", &|p| { let b = fs::read(p).unwrap(); fs::write(p, &b[..b.len() / 2]).unwrap() }),
        ("empty", &|p| fs::write(p, "").unwrap()),
        ("damaged", &|p| { let b = fs::read_to_string(p).unwrap(); fs::write(p, b.replacen("same.txt", "sama.txt", 1)).unwrap() }),
        ("missing", &|p| fs::remove_file(p).unwrap()),
        ("too old", &|p| resave(p, "ROOT", None, day as i64 + 60)),
        ("from the future", &|p| resave(p, "ROOT", None, -3600)),
        ("another folder", &|p| resave(p, "OTHER", None, 0)),
        ("position refused", &|p| resave(p, "ROOT", Some("999999"), 0)),
    ];
    for (what, spoil) in spoil {
        println!("{what}");
        let mut t = saved(DELETE_ANY);
        t.sync.end();
        spoil(&t.tmp.path().canonicalize().unwrap().join("drive-cache"));
        meanwhile(&mut t);
        t.restart(DELETE_ANY);
        check(&mut t, true);
    }
}

#[test]
fn a_preview_uses_the_list_but_leaves_it_alone() {
    let mut t = saved(DELETE_ANY);
    t.sync.end();
    let path = t.tmp.path().canonicalize().unwrap().join("drive-cache");
    let before = fs::read(&path).unwrap();
    #[cfg(unix)]
    assert_eq!(fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
    meanwhile(&mut t);
    t.restart(Setup { apply: false, ..DELETE_ANY });
    contains!(t.cycle(), "would download", "would upload");
    t.sync.end();
    assert!(!t.drive.calls.borrow().contains(&"start"));
    assert_eq!(fs::read(&path).unwrap(), before);
}

// --- what is said about deletions

type Shown = Rc<RefCell<String>>;

/// A synced folder, with the display of the real program, and files old enough
/// to be trusted. Returns the messages, and what was drawn besides.
fn watching(setup: Setup) -> (Test, Shown, Shown) {
    watch_from(deep_folder(DELETE), setup)
}

fn watch_from(mut t: Test, setup: Setup) -> (Test, Shown, Shown) {
    std::thread::sleep(Duration::from_millis(1100));
    t.restart(Setup { settle: 1, ..setup });
    let (shown, line) = (Shown::default(), Shown::default());
    let (out, drawn) = (shown.clone(), line.clone());
    t.sync.progress = Some(Progress::new(Box::new(move |text| *drawn.borrow_mut() += text), Box::new(|| (100, 30))));
    t.sync.options.out = Box::new(move |text| *out.borrow_mut() += &format!("[{text}]"));
    (t.sync.watching, t.sync.yes) = (true, true);
    (t, shown, line)
}

/// Look until the deletions are old enough. Returns the messages.
fn settled(t: &mut Test, shown: &Shown) -> String {
    shown.borrow_mut().clear();
    t.sync.cycle().unwrap();
    std::thread::sleep(Duration::from_millis(1100));
    t.sync.cycle().unwrap();
    shown.borrow().clone()
}

#[test]
fn what_comes_back_in_time_is_not_deleted() {
    let (mut t, shown, line) = watching(DELETE_ANY);
    let before = t.drive.tree();
    let aside = t.tmp.path().join("aside");
    fs::rename(t.path("d"), &aside).unwrap();
    t.sync.cycle().unwrap();
    assert!(line.borrow().contains("| Moving 28 items in d to the Drive trash…"), "{:?}", line.borrow());
    fs::rename(&aside, t.path("d")).unwrap();
    std::thread::sleep(Duration::from_millis(1100));
    t.sync.cycle().unwrap();
    assert!(!shown.borrow().contains("Moved") && shown.borrow().contains("✓ In sync: 26 files, 5 folders"), "{}", shown.borrow());
    assert!(line.borrow().ends_with("\x1b[1A\x1b[J"), "the line is gone: {:?}", line.borrow());
    assert_eq!(t.drive.tree(), before);
    t.assert_synced();
}

#[test]
fn new_files_in_a_deleted_folder_survive() {
    for on_drive in [true, false] {
        let (mut t, shown, _) = watching(DELETE_ANY);
        fs::remove_dir_all(t.path("d")).unwrap();
        t.sync.cycle().unwrap();
        if on_drive {
            t.drive.put("new.txt", Some("new"), &t.drive.find("a"));
        } else {
            age(&t.write("d/a/new.txt", "new"));
        }
        std::thread::sleep(Duration::from_millis(1100));
        for _ in 0..4 {
            t.sync.cycle().unwrap();
            std::thread::sleep(Duration::from_millis(400));
        }
        let inside: Vec<String> = t.files().into_keys().filter(|k| k.starts_with('d') && k.contains("d/")).collect();
        assert_eq!(inside, ["d/a", "d/a/new.txt"], "{}", shown.borrow());
        t.assert_synced();
    }
}

#[test]
fn deletions_on_drive_are_told_too() {
    let (mut t, shown, line) = watching(DELETE_ANY);
    settled(&mut t, &shown);
    t.drive.trash(&t.drive.find("d"));
    let text = settled(&mut t, &shown);
    assert!(text.ends_with("  ✓ Deleted locally: d/ (28 items)]") && text.matches('[').count() == 1, "{text}");
    assert!(line.borrow().contains("| Deleting 28 items in d locally…"), "{:?}", line.borrow());
    assert!(!t.path("d").exists() && t.recovered().contains("a0"));
    t.assert_synced();
}

#[test]
fn several_deletions_make_one_line() {
    let (mut t, shown, _) = watching(DELETE_ANY);
    for i in 0..9 {
        age(&t.write(&format!("many/{i}"), &i.to_string()));
    }
    settled(&mut t, &shown);
    (0..2).for_each(|i| t.remove(&format!("many/{i}")));
    let text = settled(&mut t, &shown);
    assert!(text.ends_with("  ✓ Moved to Drive trash: many/0, many/1]"), "{text}");
    (2..7).for_each(|i| t.remove(&format!("many/{i}")));
    let text = settled(&mut t, &shown);
    assert!(text.ends_with("  ✓ Moved to Drive trash: 5 items]"), "{text}");
}

#[test]
fn many_kept_or_in_conflict_make_one_line() {
    let (mut t, shown, _) = watching(PLAIN);
    for i in 0..30 { age(&t.write(&format!("many/{i}"), "0")); }
    settled(&mut t, &shown);
    (0..10).for_each(|i| t.remove(&format!("many/{i}")));
    let text = settled(&mut t, &shown);
    assert!(text.contains("  10 files in many/ deleted locally, kept on Drive]") && !text.contains('!'), "{text}");
    assert_eq!(settled(&mut t, &shown), "", "nothing new");
    (10..15).for_each(|i| t.remove(&format!("many/{i}")));
    let text = settled(&mut t, &shown);
    assert!(text.contains(" 5 files in many/ deleted locally") && !text.contains("10 files") && !text.contains("attention"), "{text}");
    for i in 20..25 {
        age(&t.write(&format!("many/{i}"), "local"));
        t.drive.write(&t.drive.find(&i.to_string()), "drive");
    }
    let text = settled(&mut t, &shown);
    assert!(text.contains("! 5 conflicts:\n    5 files in many/: changed on both sides (use --resolve)"), "{text}");
    assert_eq!(settled(&mut t, &shown), "", "nothing new");
}

#[test]
fn what_is_kept_on_one_side_is_told_and_when_it_is_back() {
    let (mut t, shown, _) = watching(PLAIN);
    t.write("e/1", "1"); t.write("e/sub/2", "2"); age(&t.path("e/1")); age(&t.path("e/sub/2"));
    settled(&mut t, &shown);
    let aside = t.tmp.path().join("aside");
    for _ in 0..2 {
        fs::rename(t.path("e"), &aside).unwrap();
        let text = settled(&mut t, &shown);
        assert!(text.ends_with("  e/ deleted locally, kept on Drive (4 items)]") && text.matches('[').count() == 1, "{text}");
        fs::rename(&aside, t.path("e")).unwrap();
        let text = settled(&mut t, &shown);
        assert!(text.ends_with("  e/ is back, in sync again (4 items)]") && text.matches('[').count() == 1, "{text}");
    }
    t.assert_synced();
    // Deleted on the other side too: nothing is back.
    fs::rename(t.path("e"), &aside).unwrap();
    settled(&mut t, &shown);
    t.drive.trash(&t.drive.find("e"));
    assert_eq!(settled(&mut t, &shown), "");
}

#[test]
fn the_start_shows_what_is_kept_on_one_side() {
    let mut t = deep_folder(DELETE);
    t.write("e/1", "1"); t.write("e/2", "2");
    t.cycles(2);
    fs::remove_dir_all(t.path("e")).unwrap();
    let (mut t, shown, _) = watch_from(t, PLAIN);
    let text = settled(&mut t, &shown);
    assert!(text.starts_with("[✓ In sync: 26 files, 5 folders][  e/ deleted locally, kept on Drive (3 items, deletions = never)]"), "{text}");
}

#[test]
fn a_solved_problem_is_told_while_watching() {
    let (mut t, shown, _) = watching(DELETE_ANY);
    settled(&mut t, &shown);
    let path = t.write("closed.txt", "x");
    age(&path);
    let closed = close(&path);
    let text = settled(&mut t, &shown);
    assert!(text.contains("! 1 item needs attention:\n    closed.txt: cannot read"), "{text}");
    drop(closed);
    fs::remove_file(&path).unwrap();
    let text = settled(&mut t, &shown);
    assert!(text.ends_with("  ✓ In sync: 26 files, 5 folders]"), "{text}");
}

#[test]
fn the_question_says_what_and_where() {
    let mut t = deep_folder(DELETE);
    let before = t.drive.tree();
    fs::remove_dir_all(t.path("d")).unwrap();
    contains!(t.cycle(), "! 28 items in d were deleted locally\n  Move them to the Drive trash too?");
    assert_eq!((t.asked.borrow().len(), t.drive.tree()), (1, before), "Enter keeps them");
    let mut t = deep_folder(DELETE);
    t.drive.trash(&t.drive.find("d"));
    contains!(t.cycle(), "! 28 items in d were deleted on Drive\n  Delete them locally too?");
    assert!(t.path("d/a/1").exists());
    let mut t = deep_folder(DELETE);
    t.drive.trash(&t.drive.find("c"));
    fs::remove_dir_all(t.path("d/a")).unwrap();
    contains!(t.cycle(), "! 26 items in d were deleted on one side\n  Remove them from the other side too?");
}

#[test]
fn yes_allows_deletions_from_drive_and_keeps_copies() {
    let mut t = deep_folder(DELETE);
    t.sync.yes = true;
    t.drive.trash(&t.drive.find("d"));
    contains!(t.cycles(2), "28 items in d were deleted on Drive, allowed by --deletions always");
    assert!(t.asked.borrow().is_empty() && !t.path("d").exists());
    assert!(t.recovered().is_superset(&(0..12).flat_map(|i| [format!("a{i}"), format!("c{i}")]).collect()));
    t.assert_synced();
}

// --- more about the saved list

#[test]
fn stopped_in_the_middle_the_list_is_still_good() {
    let mut t = saved(DELETE_ANY);
    for i in 0..30 {
        t.write(&format!("more/{i}.txt"), &format!("more {i}"));
    }
    // Created on Drive, but we stopped before we knew.
    let left = Cell::new(10);
    *t.drive.after_upload.borrow_mut() = Some(Box::new(move || {
        left.set(left.get() - 1);
        if left.get() == 0 { Err(Error::Stopped) } else { Ok(()) }
    }));
    assert!(matches!(run_once(&mut t.sync, &|_| Ok(())), Err(Error::Stopped)));
    t.sync.end();
    *t.drive.after_upload.borrow_mut() = None;
    meanwhile(&mut t);
    t.restart(DELETE_ANY);
    check(&mut t, false);
    assert_eq!(t.files().keys().filter(|k| k.starts_with("more/")).count(), 30);
}

#[test]
fn many_changes_while_closed_are_read_as_a_whole() {
    let mut t = saved(DELETE_ANY);
    t.sync.end();
    let same = t.drive.find("same.txt");
    (0..200).for_each(|_| t.drive.change(&same, |_| ()));
    meanwhile(&mut t);
    t.restart(DELETE_ANY);
    check(&mut t, true);
}

#[test]
fn an_outage_at_the_start_does_not_spoil_the_list() {
    let mut t = saved(DELETE_ANY);
    t.sync.end();
    meanwhile(&mut t);
    t.restart(DELETE_ANY);
    let failed = Cell::new(false);
    *t.drive.after_changes.borrow_mut() = Some(Box::new(move || {
        if failed.replace(true) { Ok(()) } else { Err(Error::Temporary("lost".into())) }
    }));
    run_once(&mut t.sync, &|_| Ok(())).unwrap();
    check(&mut t, true);
}

#[test]
fn a_list_that_cannot_be_saved_does_no_harm() {
    let mut t = Test::new(DELETE_ANY);
    t.sync.remote.remember(t.tmp.path().join("no such folder/drive-cache"), true);
    t.write("a.txt", "a");
    t.cycles(2);
    t.sync.end();
    t.assert_synced();
}

// --- many deletions at the same time

/// 100 files, of which 60 are deleted one by one.
fn many_deleted(on_drive: bool) -> Test {
    let mut t = Test::new(Setup { parallel: 16, ..DELETE_ANY });
    for i in 0..100 {
        t.write(&format!("many/{i}.txt"), &format!("text {i}"));
    }
    t.cycles(2);
    t.assert_synced();
    for i in 0..60 {
        if on_drive { t.drive.trash(&t.drive.find(&format!("{i}.txt"))) } else { t.remove(&format!("many/{i}.txt")) }
    }
    t.drive.peak.store(0, SeqCst);
    t
}

fn left(t: &Test) -> usize {
    t.drive.tree().keys().filter(|k| k.starts_with("many/")).count()
}

#[test]
fn many_files_are_deleted_at_the_same_time() {
    for on_drive in [false, true] {
        let mut t = many_deleted(on_drive);
        t.drive.delay.store(20, SeqCst);
        t.cycles(2);
        t.assert_synced();
        assert_eq!(left(&t), 40);
        if on_drive {
            assert_eq!(t.recovered().len(), 60);
        } else {
            assert!((8..=16).contains(&t.drive.peak.load(SeqCst)), "{}", t.drive.peak.load(SeqCst));
        }
    }
}

#[test]
fn many_missing_files_are_looked_up_at_the_same_time() {
    let mut t = many_deleted(true);
    for i in 0..60 {
        t.write(&format!("many/{i}.txt"), "written again");
    }
    t.drive.look_delay.store(20, SeqCst);
    t.drive.calls.borrow_mut().clear();
    contains!(t.cycles(1), "many/7.txt", "changed locally but deleted on Drive");
    let most = t.drive.most_looking.load(SeqCst);
    assert!((8..=16).contains(&most), "{most}");
    let asked = t.drive.calls.borrow().iter().filter(|c| **c == "get").count();
    assert!((60..70).contains(&asked), "{asked}");
}

#[test]
fn files_in_a_folder_that_was_moved_away_are_not_looked_up() {
    let mut t = many_deleted(false);
    for i in 0..60 {
        t.write(&format!("many/{i}.txt"), &format!("text {i}"));
    }
    let folder = t.drive.find("many");
    t.drive.items.borrow_mut().get_mut(&folder).unwrap().parents = vec!["OTHER".into()];
    t.drive.log.borrow_mut().push(folder);
    t.drive.calls.borrow_mut().clear();
    contains!(t.cycles(1), "many", "moved out of the Drive folder");
    let asked = t.drive.calls.borrow().iter().filter(|c| **c == "get").count();
    assert!(asked < 10, "{asked}");
    assert_eq!(fs::read_dir(t.root.join("many")).unwrap().count(), 100);
}

#[test]
fn a_file_that_comes_back_meanwhile_is_not_trashed() {
    let mut t = many_deleted(false);
    t.sync.options.parallel = 1;
    let ids: Vec<String> = (0..60).map(|i| t.drive.find(&format!("{i}.txt"))).collect();
    let (root, count) = (t.root.clone(), Cell::new(0));
    *t.drive.before_update.borrow_mut() = Some(Box::new(move || {
        count.set(count.get() + 1);
        if count.get() == 10 {
            for i in 0..60 {
                fs::write(root.join(format!("many/{i}.txt")), format!("text {i}")).unwrap();
            }
        }
        Ok(())
    }));
    t.cycles(3);
    t.assert_synced();
    assert_eq!(left(&t), 100);
    let kept = ids.iter().filter(|id| !t.drive.items.borrow()[*id].trashed).count();
    assert_eq!(kept, 50, "the others are still the same files on Drive");
}

#[test]
fn one_refused_deletion_does_not_stop_the_rest() {
    let mut t = many_deleted(false);
    *t.drive.refuse.borrow_mut() = Some("7.txt".into());
    contains!(t.cycles(2), "needs attention", "many/7.txt", "not allowed");
    assert_eq!(left(&t), 41);
}

#[test]
fn deletions_go_on_after_an_outage_or_a_stop() {
    for stop in [false, true] {
        let mut t = many_deleted(false);
        let count = Cell::new(0);
        *t.drive.before_update.borrow_mut() = Some(Box::new(move || {
            count.set(count.get() + 1);
            if count.get() != 20 { return Ok(()) }
            Err(if stop { Error::Stopped } else { Error::Temporary("lost".into()) })
        }));
        let result = run_once(&mut t.sync, &|_| Ok(()));
        if stop {
            assert!(matches!(result, Err(Error::Stopped)));
            assert!((41..=81).contains(&left(&t)), "no more are started: {}", left(&t));
            t.sync.end();
            t.restart(Setup { parallel: 16, ..DELETE_ANY });
            t.cycles(2);
        }
        t.assert_synced();
        assert_eq!(left(&t), 40);
    }
}

/// 40 folders in packages/ with 3 items each, synced and then deleted locally.
fn many_folders_deleted() -> Test {
    let mut t = Test::new(Setup { parallel: 16, ..DELETE_ANY });
    for i in 0..40 {
        t.write(&format!("packages/p{i}/index"), &format!("index {i}"));
        t.write(&format!("packages/p{i}/lib/code"), &format!("code {i}"));
    }
    t.write("packages/stays", "s");
    t.cycles(2);
    t.assert_synced();
    for i in 0..40 {
        fs::remove_dir_all(t.path(&format!("packages/p{i}"))).unwrap();
    }
    t.drive.peak.store(0, SeqCst);
    t
}

fn packages(t: &Test) -> Vec<String> {
    t.drive.tree().into_keys().filter(|k| k.starts_with("packages/p")).collect()
}

fn child_of(t: &Test, folder: &str, name: &str) -> String {
    let folder = t.drive.find(folder);
    t.drive.live().into_iter().find(|m| m.name == name && m.parents.contains(&folder)).unwrap().id
}

#[test]
fn many_folders_are_deleted_at_the_same_time() {
    let mut t = many_folders_deleted();
    t.drive.delay.store(100, SeqCst); // enough for slow computers
    let before = t.drive.log.borrow().len();
    t.cycles(1);
    assert!(packages(&t).is_empty());
    assert_eq!(t.drive.log.borrow().len() - before, 40, "one request for each folder");
    let peak = t.drive.peak.load(SeqCst);
    assert!((8..=16).contains(&peak), "{peak}");
    t.cycles(2);
    t.assert_synced();
}

#[test]
fn a_folder_that_changed_on_drive_is_not_deleted_as_a_whole() {
    let mut t = many_folders_deleted();
    let (edited, holder, renamed) = (child_of(&t, "p3", "index"), t.drive.find("p7"), t.drive.find("p9"));
    let (fake, back, looks) = (t.drive.clone(), t.path("packages/p11/back"), Cell::new(0));
    // The pass asks for news a second time right before it deletes folders. Both sides
    // are compared by then, so only the last check can notice this.
    *t.drive.after_changes.borrow_mut() = Some(Box::new(move || {
        looks.set(looks.get() + 1);
        if looks.get() != 2 { return Ok(()) }
        fake.data.borrow_mut().insert(edited.clone(), "edited".into());
        fake.items.borrow_mut().insert("new".into(), Meta {
            id: "new".into(), name: "new".into(), mime: "text/plain".into(), parents: vec![holder.clone()], ..Meta::default()
        });
        fake.data.borrow_mut().insert("new".into(), "new".into());
        fake.items.borrow_mut().get_mut(&renamed).unwrap().name = "other".into();
        fs::create_dir_all(back.parent().unwrap())?;
        Ok(fs::write(&back, "b")?)
    }));
    t.sync.cycle().unwrap();
    *t.drive.after_changes.borrow_mut() = None;
    let left = packages(&t);
    for kept in ["packages/p3/index", "packages/p7/new", "packages/p11/index", "packages/p11/lib/code"] {
        assert!(left.iter().any(|k| k == kept), "{kept}: {left:?}");
    }
    assert!(left.iter().all(|k| ["p3", "p7", "p11"].iter().any(|p| k.split('/').nth(1) == Some(p))), "the others are gone: {left:?}");
    assert!(t.drive.tree().contains_key("packages/other/index"));
}

#[test]
fn one_refused_folder_does_not_stop_the_rest() {
    let mut t = many_folders_deleted();
    *t.drive.refuse.borrow_mut() = Some("p7".into());
    contains!(t.cycles(2), "needs attention", "packages/p7", "not allowed");
    assert_eq!(packages(&t), ["packages/p7", "packages/p7/index", "packages/p7/lib", "packages/p7/lib/code"]);
}

#[test]
fn folder_deletions_go_on_after_an_outage_or_a_stop() {
    for stop in [false, true] {
        let mut t = many_folders_deleted();
        t.drive.delay.store(1000, SeqCst); // time to notice the stop, on a busy computer too
        let count = Cell::new(0);
        *t.drive.before_update.borrow_mut() = Some(Box::new(move || {
            count.set(count.get() + 1);
            if count.get() != 10 { return Ok(()) }
            Err(if stop { Error::Stopped } else { Error::Temporary("lost".into()) })
        }));
        let result = run_once(&mut t.sync, &|_| Ok(()));
        if stop {
            assert!(matches!(result, Err(Error::Stopped)));
            let left = packages(&t).len() / 4;
            // Of the first 16 one failed, and each of the 16 workers may have begun one more
            // before it heard of that: 9 are left, or a few less on a busy computer.
            assert!((5..=31).contains(&left), "no more are started: {left}");
            assert_eq!(t.sync.state.entries.keys().filter(|k| k.starts_with("packages/p")).count(), left * 4, "all is recorded");
            t.sync.end();
            t.restart(Setup { parallel: 16, ..DELETE_ANY });
            t.cycles(2);
        }
        t.assert_synced();
        assert!(packages(&t).is_empty());
    }
}

#[test]
fn deleted_folders_are_counted() {
    let mut t = many_folders_deleted();
    let line = Shown::default();
    let drawn = line.clone();
    t.sync.progress = Some(Progress::new(Box::new(move |text| *drawn.borrow_mut() += text), Box::new(|| (100, 30))));
    t.drive.delay.store(400, SeqCst);
    t.cycles(1);
    let line = line.borrow();
    let counts: Vec<usize> = line.split("Moving to the Drive trash: ").skip(1)
        .map(|s| s.split(" of 160…").next().unwrap().parse().unwrap()).collect();
    assert!(!counts.is_empty() && counts.is_sorted() && counts.iter().all(|n| n % 4 == 0 && *n <= 160), "{counts:?} {line:?}");
}

#[test]
fn nested_folders_with_something_ignored_are_deleted_from_the_bottom_up() {
    let mut t = deep_folder(Setup { parallel: 16, ..DELETE_ANY });
    t.drive.put(".env", Some("secret"), &t.drive.find("b"));
    t.drive.trash(&t.drive.find("d-x"));
    fs::remove_dir_all(t.path("d")).unwrap();
    t.cycles(3);
    let tree = t.drive.tree();
    assert_eq!(tree.keys().filter(|k| k.starts_with("d/")).collect::<Vec<_>>(), ["d/b", "d/b/.env"]);
    assert!(!t.path("d-x").exists());
}

// --- setup

type Answer = Box<dyn Fn(&str) -> Option<usize>>;

/// Run setup with these answers, one for each question. Returns the outcome and
/// everything that was shown.
fn set_up(t: &Test, mut choices: Vec<Answer>) -> (Result<bool>, String) {
    // With the account of the folder, which is not what most tests are about.
    let line = format!("account = {ME}\n");
    let old = fs::read_to_string(t.path(".drive")).ok().filter(|old| !old.is_empty() && !old.contains("account = me"));
    if let Some(old) = &old {
        t.write(".drive", &format!("{line}{old}"));
    }
    if !t.path(".drive").exists() {
        choices.insert(0, enter()); // a new folder: the account is asked for first
    }
    let done = set_up_with(t, &People::new(t, &[ME]), choices);
    if old.is_some() {
        t.write(".drive", &setup_file(t).replacen(&line, "", 1));
    }
    done
}

const ME: &str = "me@x.com";

/// The accounts on this computer. All see the same Drive.
struct People {
    root: PathBuf,
    drive: Rc<Fake>,
    here: RefCell<Vec<String>>,
    /// Whom the browser signs in, or why not.
    browser: RefCell<Vec<std::result::Result<&'static str, &'static str>>>,
    /// Those whose login is no longer good.
    expired: RefCell<Vec<&'static str>>,
    opened: RefCell<Vec<String>>,
}

impl People {
    fn new(t: &Test, here: &[&str]) -> People {
        People { root: t.root.clone(), drive: t.drive.clone(), here: RefCell::new(here.iter().map(|e| e.to_string()).collect()), browser: RefCell::default(), expired: RefCell::default(), opened: RefCell::default() }
    }
}

impl gdmon::setup::Accounts for People {
    fn list(&self) -> Result<Vec<String>> {
        Ok(self.here.borrow().clone())
    }
    fn saved(&self, email: &str) -> Result<Option<gdmon::setup::Session>> {
        self.opened.borrow_mut().push(email.into());
        Ok(self.here.borrow().iter().any(|e| e == email).then(|| self.session(email)))
    }
    fn sign_in(&self, email: Option<&str>) -> Result<gdmon::setup::Opened> {
        use gdmon::setup::Opened;
        self.opened.borrow_mut().push(format!("browser {}", email.unwrap_or("any")));
        Ok(match self.browser.borrow_mut().remove(0) {
            Ok(email) => {
                self.expired.borrow_mut().retain(|e| *e != email);
                let mut here = self.here.borrow_mut();
                here.push(email.into());
                here.sort();
                here.dedup();
                Opened::Yes(self.session(email))
            }
            Err(why) => Opened::No(why.into()),
        })
    }
}

impl People {
    fn session(&self, account: &str) -> gdmon::setup::Session {
        use gdmon::setup::{Early, Session};
        let old = gdmon::config::saved(&self.root).map(|c| c.folder_id).unwrap_or_default();
        let drive: Arc<dyn Drive> = Arc::new(Shared { fake: self.drive.clone(), turn: Mutex::new(()) });
        let expired = self.expired.borrow().contains(&account);
        let early = if expired { Early::failed(&old, || Error::Auth("expired".into())) } else { Early::now(&*drive, &old) };
        Session { account: account.into(), drive, early }
    }
}

/// Run setup with these accounts.
fn set_up_with(t: &Test, people: &People, choices: Vec<Answer>) -> (Result<bool>, String) {
    use gdmon::setup::{run, Console};
    let (said, choices) = (RefCell::new(String::new()), RefCell::new(choices.into_iter()));
    let say = |text: &str| *said.borrow_mut() += &format!("{text}\n");
    let outcome = run(&t.root, people, &Console {
        say: &say,
        clear: &|| say("(clear)"),
        edit: &|path| {
            say(&format!("(edit {})", path.file_name().unwrap().to_string_lossy()));
            let text = fs::read_to_string(path).unwrap();
            fs::write(path, text.replace("old", "new\nmore")).unwrap();
            t.path("no-editor").symlink_metadata().is_err()
        },
        choose: &|mut menu| {
            let list = menu.lines((80, 50), false).join("\n");
            say(&list);
            let answer = choices.borrow_mut().next().unwrap_or_else(|| panic!("asked too often: {list}"));
            Ok(answer(&list))
        },
        color: false,
    });
    assert!(outcome.is_err() || choices.borrow_mut().next().is_none(), "asked too little: {}", said.borrow());
    let said = said.borrow().clone();
    (outcome, said)
}

/// The lines to choose from, below the title.
fn rows(list: &str) -> impl Iterator<Item = &str> {
    list.lines().skip(3)
}

/// Press Esc.
fn escape() -> Answer {
    Box::new(|_| None)
}

/// The settings that setup shows first.
fn shown_settings(t: &Test) -> String {
    set_up(t, vec![escape()]).1
}

/// A folder without .drive and .driveignore.
fn new_folder() -> Test {
    let t = Test::new(PLAIN);
    let _ = fs::remove_file(t.path(".driveignore"));
    t
}

/// Press Enter: take the line that is marked.
fn enter() -> Answer {
    Box::new(|list| Some(rows(list).position(|l| l.starts_with("  ❯ ")).expect("a marked line")))
}

fn enters(n: usize) -> Vec<Answer> {
    (0..n).map(|_| enter()).collect()
}

/// Choose the line that begins with this.
fn pick(name: &'static str) -> Answer {
    Box::new(move |list| Some(rows(list).position(|l| l.trim_start_matches(['❯', ' ']).starts_with(name))
        .unwrap_or_else(|| panic!("no {name} in {list}"))))
}

fn setup_file(t: &Test) -> String {
    fs::read_to_string(t.path(".drive")).unwrap_or_default()
}

#[test]
fn setup_with_enter_only_takes_the_defaults() {
    let t = new_folder();
    t.drive.folder("Work"); t.drive.file("budget.xlsx", "x");
    let photos = t.drive.folder("photos");
    t.drive.put("inside", None, &photos);
    t.drive.trash(&t.drive.folder("Old"));
    let (outcome, said) = set_up(&t, enters(6));
    assert!(outcome.unwrap());
    contains!(&said, "  Which Google account should this folder use?  (1 of 6)\n\n  ❯ me@x.com\n    Add another account  opens your browser\n", "✓ Google account  me@x.com\n", "  Which folder in My Drive?  (2 of 6)\n\n  ❯ photos/\n    Work/\n\n", "✓ Drive folder    Top/photos\n",
              "Which way to sync?  (3 of 6)\n\n  ❯ Both            changes go both ways  (default)\n    Upload only     never changes local files\n",
              "Sync deletions too?  (4 of 6)\n\n  ❯ Never    ", "Ignore common files?  (5 of 6)\n\n  ❯ Yes   ", "Change advanced settings?  (6 of 6)\n\n  ❯ No              keep them", "✓ Advanced        Auto files at once · check every 5 s · keep deleted files 3 days\n",
              "Save these settings?\n\n  ❯ Yes");
    contains!(shown_settings(&t), "  Current settings\n", "Top/photos ", "    Ignore files    10 rules  ");
    let config = gdmon::config::Config::load(&t.root).unwrap();
    assert_eq!(config, gdmon::config::Config { account: ME.into(), folder_id: photos.clone(), ..Default::default() }, "defaults are not written");
    contains!(setup_file(&t), &format!("\nfolder_id = {photos}\n"), "# direction = upload", "# deletions = always");
    contains!(fs::read_to_string(t.path(".driveignore")).unwrap(), "\n.env\n", "\nnode_modules\n");
    assert!(!t.drive.calls.borrow().iter().any(|c| ["create", "update"].contains(c)), "Drive is only read");
    // Again: all of it is shown, and may be left alone.
    let before = setup_file(&t);
    let (outcome, said) = set_up(&t, vec![escape()]);
    assert!(outcome.unwrap());
    contains!(&said, "  Current settings\n\n    Local folder    ", "  ❯ Google account  me@x.com          signed in · switch or add another\n", &format!("    {:<16}{:<16}  created 3 May 2024 · modified 4 Jun 2025\n\n{:38}Default    Choices\n    Direction       Both              Both       Both / Upload / Download\n", "Drive folder", "Top/photos", ""),
              "    Deletions       Never             Never      Never / Always\n", "    Ignore files    10 rules          10 rules   Names, in .driveignore\n", "    Files at once   Auto              Auto       Auto / 1-200\n", "    Check every     5 seconds         5 seconds  1-86400 seconds\n",
              "    Keep deleted    3 days            3 days     Any number of days / Forever\n    Ignore files ", "\n\n    Save            nothing changed\n    Reset           back to the defaults\n", "Enter change   Esc close");
    assert!(said.lines().all(|line| line.contains("Local folder") || line.chars().count() < 80), "{said}");
    assert!(set_up(&t, vec![pick("Save")]).0.unwrap());
    assert_eq!(setup_file(&t), before);
}

#[test]
fn setup_saves_every_answer() {
    let t = new_folder();
    t.drive.folder("a");
    let b = t.drive.folder("b");
    let (outcome, said) = set_up(&t, vec![pick("b/"), pick("Upload"), pick("Always"), pick("No"), pick("Yes"), pick("64"), pick("30 s"), pick("Forever"), enter()]);
    assert!(outcome.unwrap());
    contains!(&said, "what you delete here goes to the Drive trash", "(7 of 9)", "(8 of 9)", "(9 of 9)");
    contains!(setup_file(&t), &format!("folder_id = {b}\n"), "\ndirection = upload\n", "\ndeletions = always\n", "\nparallel = 64\n", "\ninterval = 30\n", "\nrecovery_days = 0\n");
    assert!(!t.path(".driveignore").exists());
    contains!(shown_settings(&t), "Top/b ", "    Direction       Upload only  ", "    Ignore files    None              10 rules   Common files / None\n", "    Files at once   64 ", "    Check every     30 seconds ", "    Keep deleted    Forever ");
}

#[test]
fn setup_changes_one_setting_at_a_time() {
    let t = new_folder();
    let (a, b) = (t.drive.folder("a"), t.drive.folder("b"));
    let file = format!("# mine\nfolder_id = {b}\ninterval = 7\nparallel = 20\nrecovery_days = 90\nignore = [\"x\",\n  # interval = 5\n]\n");
    t.write(".drive", &file);
    // One of them, and the mark stays where it was.
    let (outcome, said) = set_up(&t, vec![pick("Direction"), pick("Upload"), enter(), escape(), pick("Save")]);
    assert!(outcome.unwrap());
    contains!(&said, "  ❯ Direction       Upload only *     Both       Both / Upload / Download\n", "    Save            1 change *\n", "    Save            nothing changed\n");
    assert_eq!(setup_file(&t), format!("{file}direction = upload\n"));
    // Everything, with values that are not among the usual ones.
    t.write(".drive", &file);
    let (outcome, said) = set_up(&t, vec![
        pick("Files"), pick("Auto"), pick("Check"), pick("5 s"), pick("Keep"), pick("7 days"), pick("Deletions"), pick("Always"), pick("Direction"), pick("Download"),
        pick("Ignore"), pick("Yes"), pick("Drive"), pick("a/"), pick("Save"), enter(),
    ]);
    assert!(outcome.unwrap());
    contains!(&said, "    16\n  ❯ 20              (current)\n    32\n", "    5 seconds       (default)\n  ❯ 7 seconds       (current)\n    10 seconds\n", "    30 days\n  ❯ 90 days         (current)\n    Forever\n",
              "  ❯ b/  (current)\n", "  ❯ Drive folder    Top/a *\n", "    Ignore files    10 rules *  ", "    Save            7 changes *\n", "! This is another Drive folder than before");
    let now = setup_file(&t);
    contains!(&now, "# mine\n", &format!("folder_id = {a}\n"), "\n# parallel = 20\n", "\ninterval = 5\n", "\nrecovery_days = 7\n", "deletions = always\n", "direction = download\n", "ignore = [\"x\",\n  # interval = 5\n]\n");
    assert!(t.path(".driveignore").exists());
    // Changed and changed back is no change.
    let (outcome, said) = set_up(&t, vec![pick("Direction"), pick("Both"), pick("Direction"), pick("Download"), escape()]);
    assert!(outcome.unwrap() && said.contains("1 change *") && !said.contains("Save your changes?"), "{said}");
    assert_eq!(setup_file(&t), now);
}

#[test]
fn setup_asks_before_changes_are_lost() {
    let t = new_folder();
    let (a, b) = (t.drive.folder("a"), t.drive.folder("b"));
    let file = format!("folder_id = {b}\n");
    t.write(".drive", &file);
    let change = || vec![pick("Deletions"), pick("Always"), escape()];
    let with = |more: Vec<Answer>| { let mut all = change(); all.extend(more); set_up(&t, all) };
    let (outcome, said) = with(vec![pick("No")]);
    assert!(!outcome.unwrap() && said.contains("Save your changes?\n\n  ❯ Yes "), "{said}");
    assert!(!with(vec![escape(), escape(), pick("No")]).0.unwrap(), "Esc goes back to the table");
    assert_eq!(setup_file(&t), file);
    assert!(with(vec![enter()]).0.unwrap());
    assert_eq!(setup_file(&t), format!("{file}deletions = always\n"));
    // Another Drive folder: not without a yes.
    t.write(".drive", &file);
    assert!(!set_up(&t, vec![pick("Drive"), pick("a/"), pick("Save"), pick("No"), escape(), pick("No")]).0.unwrap());
    assert_eq!(setup_file(&t), file);
    assert!(set_up(&t, vec![pick("Drive"), pick("a/"), pick("Save"), pick("Yes")]).0.unwrap());
    assert_eq!(setup_file(&t), format!("folder_id = {a}\n"));
}

#[test]
fn setup_opens_the_file_with_rules() {
    let t = new_folder();
    let file = format!("folder_id = {}\nignore = [\"mine\"]\n", t.drive.folder("a"));
    t.write(".drive", &file);
    t.write(".driveignore", "old");
    let (outcome, said) = set_up(&t, vec![pick("Ignore"), escape()]);
    assert!(outcome.unwrap() && said.contains("(edit .driveignore)") && !said.contains('!'), "{said}");
    contains!(said.rsplit_once("Current settings").unwrap().1, "  ❯ Ignore files    2 rules ");
    assert!(!said.contains("mine"), "the list in .drive is not shown: {said}");
    t.write("no-editor", "");
    contains!(set_up(&t, vec![pick("Ignore"), escape()]).1, "  ! Open .driveignore in a text editor to change this\n");
    // It stays when something else is changed.
    assert!(set_up(&t, vec![pick("Deletions"), pick("Always"), pick("Save")]).0.unwrap());
    assert_eq!(setup_file(&t), format!("{file}deletions = always\n"));
}

#[test]
fn setup_changes_nothing_when_it_is_cancelled() {
    // The advanced questions too, and the last one, where No means the same.
    for stop in 0..10 {
        let t = new_folder();
        t.drive.folder("a");
        let mut answers = vec![enter(), pick("Upload"), pick("Always"), enter(), pick("Yes"), pick("16"), pick("60"), pick("7"), enter()];
        answers.truncate(stop.min(8));
        answers.push(if stop == 9 { pick("No") } else { escape() });
        let (outcome, said) = set_up(&t, answers);
        assert!(!outcome.unwrap(), "{stop} {said}");
        assert!(!t.path(".drive").exists() && !t.path(".driveignore").exists());
    }
}

#[test]
fn setup_resets_to_the_defaults() {
    let t = new_folder();
    let a = t.drive.folder("a");
    let file = format!("# mine\nfolder_id = {a}\ndirection = upload\ndeletions = always\nparallel = 9\ninterval = 9\nrecovery_days = 9\nignore = [\"x\"]\n");
    t.write(".drive", &file);
    t.write(".driveignore", "secret");
    for no in [enter(), escape()] {
        let (outcome, said) = set_up(&t, vec![pick("Reset"), no, escape()]);
        assert!(outcome.unwrap(), "{said}");
        contains!(&said, "! Changes will go both ways again.", "! ignore in .drive will be removed", "Reset to the defaults?\n\n  ❯ No ");
        assert_eq!(setup_file(&t), file);
    }
    // The table shows it at once. What was changed before does not come back.
    let (outcome, said) = set_up(&t, vec![pick("Files"), pick("16"), pick("Reset"), pick("Yes"), escape()]);
    assert!(outcome.unwrap());
    contains!(said.rsplit_once("Current settings").unwrap().1, "Files at once   Auto  ", "nothing changed");
    contains!(shown_settings(&t), "Top/a ", "Direction       Both  ", "Deletions       Never  ", "Ignore files    1 rule ", 
              "Files at once   Auto ", "Check every     5 seconds ", "Keep deleted    3 days ");
    assert_eq!(gdmon::config::Config::load(&t.root).unwrap(), gdmon::config::Config { folder_id: a, ..Default::default() });
    contains!(setup_file(&t), "# direction = upload", "# ignore = ");
    assert_eq!(fs::read_to_string(t.path(".driveignore")).unwrap(), "secret");
    // Nothing to warn about any more.
    assert!(!set_up(&t, vec![pick("Reset"), enter(), escape()]).1.contains('!'));
}

#[test]
fn setup_offers_the_folder_from_before_wherever_it_is() {
    let t = new_folder();
    let a = t.drive.folder("a");
    let deep = t.drive.put("deep", None, &a);
    let file = format!("folder_id = {deep}\n");
    t.write(".drive", &file);
    let (outcome, said) = set_up(&t, vec![pick("Drive"), enter(), escape()]);
    assert!(outcome.unwrap() && said.contains("  ❯ Top/a/deep/  (current)\n    a/\n") && !said.contains("change *"), "{said}");
    assert_eq!(setup_file(&t), file, "Enter keeps it");
    // Another one and back again, by its whole path.
    let (outcome, said) = set_up(&t, vec![pick("Drive"), pick("a/"), enter(), pick("Top/a/deep/"), escape()]);
    assert!(outcome.unwrap() && said.contains("Top/a *\n"), "{said}");
    t.drive.trash(&deep);
    let (outcome, said) = set_up(&t, vec![pick("Drive"), enter(), pick("Save"), enter()]);
    assert!(outcome.unwrap() && said.contains("    Drive folder    Not found         choose another one\n") && !said.contains("a/deep"), "{said}");
    contains!(setup_file(&t), &format!("folder_id = {a}\n"));
}

#[test]
fn setup_refuses_a_folder_that_is_gone_by_then() {
    for erase in [false, true] {
        let t = new_folder();
        let (a, b) = (t.drive.folder("a"), t.drive.folder("b"));
        let (fake, gone) = (t.drive.clone(), a.clone());
        let mut answers: Vec<Answer> = vec![
            Box::new(move |_| { if erase { fake.erase(&gone) } else { fake.trash(&gone) } Some(0) }),
            Box::new(|list| { assert!(!list.contains("a/") && list.contains("❯ b/"), "{list}"); Some(0) }),
        ];
        answers.extend(enters(5));
        let (outcome, said) = set_up(&t, answers);
        assert!(outcome.unwrap());
        contains!(&said, "✗ This folder is not valid. Choose another one.");
        contains!(setup_file(&t), &format!("folder_id = {b}"));
    }
}

#[test]
fn setup_without_folders_or_connection_saves_nothing() {
    let t = new_folder();
    t.drive.file("only a file", "x");
    contains!(set_up(&t, vec![]).0.unwrap_err().to_string(), "No folders in My Drive. Create one in Drive and try again");
    t.drive.folder("a");
    t.drive.offline.set(true);
    assert!(matches!(set_up(&t, vec![]).0, Err(Error::Temporary(_))));
    assert!(!t.path(".drive").exists());
}

#[test]
fn setup_always_asks_for_the_account() {
    // One, two or none: the user chooses, and nothing is chosen for them.
    for (here, chosen, expected) in [(&[ME][..], enter(), ME), (&["a@x.com", ME], pick(ME), ME), (&["a@x.com", ME], enter(), "a@x.com"), (&[], enter(), "new@x.com"), (&[ME], pick("Add another"), "new@x.com")] {
        let t = new_folder();
        let a = t.drive.folder("a");
        let people = People::new(&t, here);
        people.browser.replace(vec![Ok("new@x.com")]);
        let mut answers = vec![chosen];
        answers.extend(enters(6));
        let (outcome, said) = set_up_with(&t, &people, answers);
        assert!(outcome.unwrap(), "{said}");
        assert_eq!(here.is_empty(), said.contains("❯ Add an account  opens your browser"), "{said}");
        let config = gdmon::config::Config::load(&t.root).unwrap();
        assert_eq!((config.account.as_str(), &config.folder_id), (expected, &a));
        assert_eq!(people.opened.borrow().len(), 1);
    }
    // Esc changes nothing.
    let t = new_folder();
    assert!(!set_up_with(&t, &People::new(&t, &[ME]), vec![escape()]).0.unwrap() && !t.path(".drive").exists());
}

#[test]
fn setup_goes_on_after_a_failed_sign_in() {
    let t = new_folder();
    t.drive.folder("a");
    let people = People::new(&t, &[ME]);
    people.browser.replace(vec![Err(""), Err("You signed in as b, but c is needed."), Ok("new@x.com")]);
    let mut answers = vec![pick("Add"), enter(), enter()]; // the mark stays where it was
    answers.extend(enters(6));
    let (outcome, said) = set_up_with(&t, &people, answers);
    assert!(outcome.unwrap() && said.matches("✗ ").count() == 1 && said.contains("✗ You signed in as b, but c is needed.\n"), "{said}");
    contains!(setup_file(&t), "\naccount = new@x.com\n");
}

#[test]
fn setup_shows_an_unfinished_file_as_settings() {
    let t = new_folder();
    t.write(".drive", "");
    t.drive.folder("Work"); t.drive.file("budget.xlsx", "x");
    let photos = t.drive.folder("photos");
    t.drive.put("inside", None, &photos);
    t.drive.trash(&t.drive.folder("Old"));
    let (outcome, said) = set_up(&t, vec![enter(), enter(), enter(), pick("Save")]);
    assert!(outcome.unwrap());
    contains!(&said, "  Set up this folder\n\n    Local folder    ", "  ❯ Google account  None              Enter to choose one\n    Drive folder    None\n\n", "    Ignore files    10 rules *        10 rules   Common files / None\n",
              "    Save            choose a Google account and a Drive folder first\n",
              "  Which Google account should this folder use?\n\n  ❯ me@x.com\n    Add another account  opens your browser\n", "  Which folder in My Drive?\n\n  ❯ photos/\n    Work/\n\n",
              "  ❯ Google account  me@x.com *        signed in · switch or add another\n    Drive folder    Top/photos *\n", "    Save            3 changes *\n");
    assert!(!said.contains("another Drive folder than before"), "there was none: {said}");
    let config = gdmon::config::Config::load(&t.root).unwrap();
    assert_eq!((config.account.as_str(), config.folder_id), (ME, photos));
    contains!(fs::read_to_string(t.path(".driveignore")).unwrap(), "\n.env\n");
}

#[test]
fn setup_leaves_an_unfinished_file_alone() {
    for stop in 0..6 {
        let t = new_folder();
        t.drive.folder("a");
        t.write(".drive", "");
        let (outcome, said) = set_up(&t, match stop {
            0 => vec![escape()],
            1 => vec![enter(), escape(), escape()],
            2 => vec![enter(), enter(), escape(), escape()],
            3 => vec![pick("Direction"), pick("Upload"), pick("Save"), pick("Reset"), escape()],
            4 => vec![enter(), enter(), enter(), escape(), escape(), escape(), pick("No")],
            _ => vec![enter(), enter(), enter(), escape(), pick("No")],
        });
        assert!(!outcome.unwrap(), "{stop} {said}");
        assert_eq!(said.contains("! Choose a Google account and a Drive folder first"), stop == 3, "{said}");
        assert!(stop != 3 || said.rsplit_once("Set up").unwrap().1.contains("Direction       Both "), "reset: {said}");
        assert_eq!(stop >= 4, said.contains("Save your changes?"));
        assert!(setup_file(&t).is_empty() && !t.path(".driveignore").exists());
    }
}

#[test]
fn setup_adds_the_account_to_an_older_folder() {
    let t = new_folder();
    let file = format!("folder_id = {}\ninterval = 9\n", t.drive.folder("a"));
    t.write(".drive", &file);
    let (outcome, said) = set_up_with(&t, &People::new(&t, &[ME]), vec![enter(), enter(), escape(), pick("No")]);
    assert!(!outcome.unwrap() && said.contains("  ❯ Google account  None              Enter to choose one\n    Drive folder    Unknown           sign in to see it\n") && said.contains("  ❯ Google account  me@x.com *        signed in · switch or add another\n    Drive folder    Top/a "), "{said}");
    assert_eq!(setup_file(&t), file);
    assert!(set_up_with(&t, &People::new(&t, &[ME]), vec![enter(), enter(), pick("Save")]).0.unwrap());
    assert_eq!(setup_file(&t), format!("account = {ME}\n{file}"));
}

#[test]
fn setup_with_another_account_asks_for_its_folder() {
    let t = new_folder();
    let (a, b) = (t.drive.folder("a"), t.drive.folder("b"));
    let file = format!("account = {ME}\nfolder_id = {a}\n");
    let both = &[ME, "you@x.com"][..];
    let changed = format!("account = you@x.com\nfolder_id = {b}\n");
    // Also when the account of the folder is signed out.
    for here in [both, &both[1..]] {
        t.write(".drive", &file);
        let (outcome, said) = set_up_with(&t, &People::new(&t, here), vec![enter(), pick("you@"), pick("b/"), pick("Save"), enter()]);
        assert!(outcome.unwrap() && said.starts_with("(clear)\n\n  Current settings\n"), "{said}");
        assert_eq!(said.contains("❯ me@x.com  (current)\n    you@x.com\n"), here.len() == 2, "{said}");
        contains!(&said, "Google account  you@x.com *       signed in · switch or add another\n", "Top/b *\n", "2 changes *", "! This is another Google account and Drive folder than before.");
        assert_eq!(setup_file(&t), changed);
    }
    // Without a folder the account stays too, and there and back is no change.
    t.write(".drive", &file);
    let (outcome, said) = set_up_with(&t, &People::new(&t, both), vec![pick("Google"), pick("you@"), escape(), escape()]);
    assert!(outcome.unwrap() && !said.contains(" *"), "{said}");
    let there_and_back = vec![pick("Google"), pick("you@"), pick("b/"), pick("Google"), pick(ME), pick("a/"), escape()];
    assert!(set_up_with(&t, &People::new(&t, both), there_and_back).0.unwrap());
    assert!(set_up_with(&t, &People::new(&t, &both[1..]), vec![enter(), pick("you@"), escape(), escape()]).0.unwrap());
    assert_eq!(setup_file(&t), file);
    // Back to the defaults: the account stays.
    assert!(set_up_with(&t, &People::new(&t, both), vec![pick("Reset"), pick("Yes"), escape()]).0.unwrap());
    let config = gdmon::config::Config::load(&t.root).unwrap();
    assert_eq!((config.account.as_str(), config.folder_id), (ME, a));
}

#[test]
fn setup_signs_in_again() {
    let t = new_folder();
    let file = format!("account = {ME}\nfolder_id = {}\n", t.drive.folder("a"));
    t.write(".drive", &file);
    // Signed out: the account of the folder is offered all the same.
    let people = People::new(&t, &["you@x.com"]);
    people.browser.replace(vec![Ok(ME)]);
    let (outcome, said) = set_up_with(&t, &people, vec![enter(), enter(), escape()]);
    contains!(&said, "  ❯ Google account  me@x.com          signed out · Enter to sign in\n    Drive folder    Unknown           sign in to see it\n", "  ❯ Google account  me@x.com          signed in · switch or add another\n    Drive folder    Top/a ");
    assert!(outcome.unwrap() && said.contains("    you@x.com\n  ❯ me@x.com  (current)  signed out, opens your browser\n"), "{said}");
    // Expired, which only Google can tell.
    let people = People::new(&t, &[ME]);
    people.browser.replace(vec![Ok(ME)]);
    people.expired.replace(vec![ME]);
    let (outcome, said) = set_up_with(&t, &people, vec![enter(), enter(), escape()]);
    assert!(outcome.unwrap() && said.contains("❯ me@x.com  (current)  signed out"), "{said}");
    assert_eq!(*people.opened.borrow(), [ME.to_string(), format!("browser {ME}")]);
    assert_eq!(setup_file(&t), file);
    // While it is signed out: the Drive folder leads there too, and all else can be changed.
    let people = People::new(&t, &[]);
    people.browser.replace(vec![Ok(ME)]);
    let (outcome, said) = set_up_with(&t, &people, vec![pick("Drive"), enter(), enter(), escape()]);
    assert!(outcome.unwrap() && said.contains("Which folder in My Drive?\n\n  ❯ a/  (current)"), "{said}");
    assert!(set_up_with(&t, &People::new(&t, &[]), vec![pick("Deletions"), pick("Always"), pick("Save")]).0.unwrap());
    assert_eq!(setup_file(&t), format!("{file}deletions = always\n"));
    t.write(".drive", &file);
    // Another one that turns out to be expired once its folders are needed.
    let people = People::new(&t, &[ME, "you@x.com"]);
    people.browser.replace(vec![Ok("you@x.com")]);
    people.expired.replace(vec!["you@x.com"]);
    let (outcome, said) = set_up_with(&t, &people, vec![enter(), pick("you@"), pick("you@"), pick("a/"), escape(), pick("No")]);
    assert!(!outcome.unwrap() && said.contains("    you@x.com  signed out, opens your browser\n"), "{said}");
    assert_eq!(*people.opened.borrow(), [ME, "you@x.com", "browser you@x.com"]);
}

// --- new settings while running

fn save_settings(t: &Test, text: &str, age_in_seconds: u64) {
    fs::write(t.path(".drive"), text).unwrap();
    let file = fs::File::options().write(true).open(t.path(".drive")).unwrap();
    file.set_modified(std::time::SystemTime::now() - Duration::from_secs(age_in_seconds)).unwrap();
}

#[test]
fn new_settings_are_noticed() {
    use gdmon::reload::{Reload, Settings};
    let t = Test::new(PLAIN);
    let (a, b, old) = (t.drive.folder("a"), t.drive.folder("b"), t.drive.folder("old"));
    let file = t.drive.file("file", "x");
    t.drive.trash(&old);
    let drive = Shared { fake: t.drive.clone(), turn: Mutex::new(()) };
    let base = format!("folder_id = {a}\n");
    save_settings(&t, &base, 100);
    let start = || Settings::load(&t.root).unwrap().1;
    let mut s = start();
    let warned = |r: Reload| match r { Reload::Warn(text) => text, other => panic!("{other:?}") };
    let reload = Reload::Now(".drive changed, reloading…".into());
    t.drive.calls.borrow_mut().clear();
    assert_eq!(s.look(&drive), Reload::No);
    // Only a comment, and only the date.
    save_settings(&t, &format!("# note\n{base}\n"), 90);
    assert_eq!(s.look(&drive), Reload::No);
    save_settings(&t, &format!("# note\n{base}\n"), 80);
    assert_eq!(s.look(&drive), Reload::No);
    // Each setting, once it is no longer being written.
    for line in ["deletions = always", "interval = 9", "parallel = 3", "recovery_days = 0"] {
        save_settings(&t, &base, 70);
        let mut s = start();
        save_settings(&t, &format!("{base}{line}\n"), 0);
        assert_eq!(s.look(&drive), Reload::No, "still fresh");
        save_settings(&t, &format!("{base}{line}\n"), 60);
        assert_eq!(s.look(&drive), reload, "{line}");
    }
    assert!(t.drive.calls.borrow().is_empty(), "Drive is not asked about these");
    // Another account, even with another folder: end, whatever Drive says.
    for text in [format!("account = {ME}\n{base}"), format!("account = {ME}\nfolder_id = {b}\n")] {
        save_settings(&t, &base, 58);
        let mut s = start();
        save_settings(&t, &text, 57);
        assert!(matches!(s.look(&drive), Reload::Stop(text) if text.contains("another Google account") && text.contains("Start gdmon again")));
    }
    assert!(t.drive.calls.borrow().is_empty());
    // A mistake is told once. The old settings stay until it is corrected.
    save_settings(&t, &base, 55);
    let mut s = start();
    save_settings(&t, &format!("{base}deletions = maybe\n"), 50);
    assert_eq!(warned(s.look(&drive)), "! .drive: line 2: deletions must be never or always\n    Still using the old settings.");
    assert_eq!(s.look(&drive), Reload::No);
    save_settings(&t, &base, 40);
    assert_eq!(s.look(&drive), Reload::No, "as it was");
    // Missing for a moment, and for longer.
    fs::remove_file(t.path(".drive")).unwrap();
    assert_eq!(s.look(&drive), Reload::No);
    save_settings(&t, &base, 30);
    assert_eq!(s.look(&drive), Reload::No);
    fs::remove_file(t.path(".drive")).unwrap();
    assert_eq!(s.look(&drive), Reload::No);
    assert!(warned(s.look(&drive)).contains("the file is missing"));
    assert_eq!(s.look(&drive), Reload::No);
    // Another folder, which must be one.
    for (wrong, age) in [("nothing", 29), (&old, 28), (&file, 27)] {
        save_settings(&t, &format!("folder_id = {wrong}\n"), age);
        assert!(warned(s.look(&drive)).contains("the new Drive folder is not valid"));
        assert_eq!(s.look(&drive), Reload::No);
    }
    save_settings(&t, &format!("folder_id = {b}\n"), 20);
    t.drive.offline.set(true);
    assert_eq!(s.look(&drive), Reload::No, "cannot tell yet");
    t.drive.offline.set(false);
    assert_eq!(s.look(&drive), Reload::Now("Drive folder changed to Top/b, reloading…".into()));
}

/// Watch until the settings change; each step says whether something changed locally.
#[test]
fn new_settings_end_the_watching() {
    use gdmon::reload::Settings;
    struct Steps { left: Vec<Box<dyn FnMut() -> bool>>, waited: Rc<RefCell<Vec<f32>>>, knows: bool }
    impl LocalChanges for Steps {
        fn wait(&mut self, until: Instant, _: &[String]) -> Result<bool> {
            self.waited.borrow_mut().push(until.saturating_duration_since(Instant::now()).as_secs_f32().round());
            if self.left.is_empty() { Err(Error::Stopped) } else { Ok(self.left.remove(0)()) }
        }
        fn knows(&self) -> bool { self.knows }
    }
    for knows in [true, false] {
        let (mut t, shown, _) = watching(PLAIN);
        let folder = t.drive.folder("x");
        save_settings(&t, &format!("folder_id = {folder}\n"), 100);
        t.sync.settings = Some(Settings::load(&t.root).unwrap().1);
        let (path, bad, good) = (t.path("new"), t.path(".drive"), t.path(".drive"));
        let text = format!("folder_id = {folder}\ninterval = ");
        let text2 = text.clone();
        let old = |path: &Path, text: String| {
            fs::write(path, text).unwrap();
            fs::File::options().write(true).open(path).unwrap().set_modified(std::time::SystemTime::now() - Duration::from_secs(9)).unwrap();
        };
        let waited: Rc<RefCell<Vec<f32>>> = Rc::default();
        let mut steps = Steps { knows, waited: waited.clone(), left: vec![
            Box::new(move || { fs::write(&path, "x").unwrap(); false }),
            Box::new(move || { old(&bad, format!("{text}x\n")); false }),
            Box::new(|| false),
            Box::new(move || { old(&good, format!("{text2}7\n")); !knows }),
        ] };
        let begun = t.drive.calls.borrow().len();
        let outcome = watch(&mut t.sync, &mut steps, Duration::from_secs(3600), &|_| Ok(()));
        assert_eq!(outcome.unwrap(), ".drive changed, reloading…");
        assert_eq!(waited.borrow().iter().filter(|w| **w == 5.0).count(), waited.borrow().len(), "{:?}", waited.borrow());
        assert_eq!(shown.borrow().matches("! .drive: line 2: interval").count(), 1, "{}", shown.borrow());
        let changes = t.drive.calls.borrow()[begun..].iter().filter(|c| **c == "changes").count();
        assert!(changes <= 2, "Drive is not checked each time: {changes}");
    }
}

#[test]
fn new_settings_are_noticed_during_a_long_upload() {
    use gdmon::reload::Settings;
    let mut t = Test::new(Setup { parallel: 2, ..PLAIN });
    let folder = t.drive.folder("x");
    save_settings(&t, &format!("folder_id = {folder}\n"), 100);
    t.sync.settings = Some(Settings::load(&t.root).unwrap().1);
    for i in 0..60 { t.write(&format!("up/{i}"), "x"); }
    t.drive.delay.store(200, SeqCst); // 6 seconds in all
    t.sync.slice = Duration::from_secs(1); // it looks after 1 to 4 seconds
    save_settings(&t, &format!("folder_id = {folder}\ninterval = 7\n"), 9);
    struct Never;
    impl LocalChanges for Never {
        fn wait(&mut self, _: Instant, _: &[String]) -> Result<bool> { panic!("the reload comes first") }
    }
    assert_eq!(watch(&mut t.sync, &mut Never, Duration::from_secs(5), &|_| Ok(())).unwrap(), ".drive changed, reloading…");
    t.sync.end();
    let up = |t: &Test| t.drive.tree().keys().filter(|k| k.starts_with("up/")).count();
    println!("{} of 60", up(&t));
    assert!((1..60).contains(&up(&t)), "{}", up(&t));
    // The rest follows after the start.
    t.restart(PLAIN).cycles(2);
    assert_eq!(up(&t), 60);
}
