//! Sync behaviour against an in-memory Drive. No network, no login.

use gdrive_sync::drive::{Changes, Drive, Meta, Update, FOLDER};
use gdrive_sync::error::{Error, Result};
use gdrive_sync::local::Local;
use gdrive_sync::remote::Remote;
use gdrive_sync::state::State;
use gdrive_sync::sync::{deletion_limit, run_once, watch, Choice, Options, Sync};
use gdrive_sync::watch::LocalChanges;
use md5::{Digest, Md5};
use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::Write;
use std::os::unix::fs::{symlink, PermissionsExt};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering::SeqCst};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant, SystemTime};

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
    refuse: RefCell<Option<String>>,
    /// How long each transfer takes, how many are running, and the most at once.
    delay: AtomicU64,
    active: AtomicUsize,
    peak: AtomicUsize,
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
        let mime = if data.is_some() { "text/plain" } else { FOLDER };
        self.items.borrow_mut().insert(id.clone(), Meta {
            id: id.clone(), name: name.into(), mime: mime.into(), parents: vec![parent.into()], ..Meta::default()
        });
        if let Some(data) = data {
            self.data.borrow_mut().insert(id.clone(), data.into());
        }
        self.log.borrow_mut().push(id.clone());
        id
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
    fn children(&self, folder: &str, name: Option<&str>) -> Result<Vec<Meta>> {
        let fake = self.fake();
        fake.calls.borrow_mut().push("list");
        Ok(fake.live().into_iter().filter(|m| m.parents.iter().any(|p| p == folder)
            && name.is_none_or(|n| n.to_lowercase() == m.name.to_lowercase())).collect())
    }
    fn get(&self, id: &str) -> Result<Option<Meta>> {
        let fake = self.fake();
        fake.calls.borrow_mut().push("get");
        Ok(fake.public(id))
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
        // Two changes per page, to exercise paging.
        let (from, log) = (cursor.parse::<usize>().unwrap(), fake.log.borrow().clone());
        let to = log.len().min(from + 2);
        let items = log[from..to].iter().map(|id| (id.clone(), fake.public(id))).collect();
        if to == log.len() {
            Fake::hook(&fake.after_changes)?;
        }
        Ok(Changes { items, cursor: to.to_string(), more: to < log.len() })
    }
    fn create_folder(&self, name: &str, parent: &str) -> Result<Meta> {
        self.transfer_time();
        let fake = self.fake();
        fake.calls.borrow_mut().push("create");
        assert_eq!(fake.items.borrow()[parent].mime, FOLDER, "created inside a file");
        if fake.refuse.borrow().as_deref() == Some(name) {
            return Err(Error::Http(403, "not allowed".into()));
        }
        let id = fake.put(name, None, parent);
        Fake::hook(&fake.after_upload)?;
        Ok(fake.public(&id).unwrap())
    }
    fn create_file(&self, path: &Path, name: &str, parent: &str) -> Result<Meta> {
        self.transfer_time();
        let fake = self.fake();
        fake.calls.borrow_mut().push("create");
        assert_eq!(fake.items.borrow()[parent].mime, FOLDER, "created inside a file");
        if fake.refuse.borrow().as_deref() == Some(name) {
            return Err(Error::Http(403, "not allowed".into()));
        }
        let id = fake.put(name, Some(&fs::read_to_string(path)?), parent);
        Fake::hook(&fake.after_upload)?;
        Ok(fake.public(&id).unwrap())
    }
    fn update_content(&self, id: &str, path: &Path) -> Result<Meta> {
        self.transfer_time();
        let fake = self.fake();
        fake.write(id, &fs::read_to_string(path)?);
        Ok(fake.public(id).unwrap())
    }
    fn update(&self, id: &str, change: Update) -> Result<Meta> {
        let fake = self.fake();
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

struct Setup {
    apply: bool,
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
    Setup { apply: true, delete: false, settle: 0, parallel: 4, confirm: false, ignore: vec![], resolve: vec![] };
const DELETE: Setup =
    Setup { apply: true, delete: true, settle: 0, parallel: 4, confirm: false, ignore: vec![], resolve: vec![] };
const DELETE_ANY: Setup =
    Setup { apply: true, delete: true, settle: 0, parallel: 4, confirm: true, ignore: vec![], resolve: vec![] };

fn resolve(path: &str, choice: Choice) -> Setup {
    Setup { resolve: vec![(path.into(), choice)], ..PLAIN }
}

struct Test {
    tmp: tempfile::TempDir,
    root: PathBuf,
    drive: Rc<Fake>,
    sync: Sync,
    output: Rc<RefCell<Vec<String>>>,
    asked: Rc<RefCell<Vec<(usize, usize)>>>,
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
        Sync::new(
            Local::new(root, &top.join("recovery"), Duration::from_secs(s.settle)).unwrap(),
            Remote::new(Arc::new(Shared { fake: drive.clone(), turn: Mutex::new(()) }), "ROOT"),
            State::open(&top.join("state.sqlite3"), s.apply).unwrap(),
            Options {
                apply: s.apply, delete: s.delete, ignore: s.ignore, resolve: s.resolve,
                parallel: s.parallel,
                delete_wait: Duration::from_secs(s.settle),
                confirm: Box::new(move |n, total| { asked.borrow_mut().push((n, total)); s.confirm }),
                out: Box::new(move |text| out.borrow_mut().push(text.into())),
            },
        )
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
        }
        self.output.borrow().join("\n")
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
    contains!(t.restart(Setup { apply: false, ..DELETE }).cycle(), "would move on Drive", "would trash on Drive");
    t.restart(PLAIN);
    assert_eq!(before, (t.files(), t.drive.tree(), t.sync.state.entries.clone()));
}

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
    contains!(t.cycle(), "--delete");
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
    assert_eq!((t.asked.borrow().as_slice(), t.drive.tree().len()), ([(8, 21)].as_slice(), 12));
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
    symlink("/etc/hosts", t.path("link")).unwrap(); t.write("up", "up");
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
    let left = Cell::new(2);
    // The second upload arrives, but its reply is lost.
    *t.drive.after_upload.borrow_mut() = Some(Box::new(move || {
        left.set(left.get() - 1);
        if left.get() == 0 { Err(Error::Temporary("offline".into())) } else { Ok(()) }
    }));
    let slept = RefCell::new(Vec::new());
    let sleep = |d: Duration| { slept.borrow_mut().push(d.as_secs()); Ok(()) };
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
fn outage_during_parallel_transfers_records_what_finished() {
    let mut t = many(4);
    let left = Cell::new(3);
    // The third upload arrives, but its reply is lost.
    *t.drive.after_upload.borrow_mut() = Some(Box::new(move || {
        left.set(left.get() - 1);
        if left.get() == 0 { Err(Error::Temporary("offline".into())) } else { Ok(()) }
    }));
    assert!(matches!(t.sync.cycle(), Err(Error::Temporary(_))));
    let reported = t.output.borrow().iter().filter(|l| l.starts_with("upload") || l.starts_with("download")).count();
    let recorded = t.sync.state.entries.values()
        .filter(|e| !e.md5.is_empty() && e.rel != ".driveignore").count();
    assert_eq!(reported, recorded);
    assert!((1..24).contains(&recorded), "{recorded}");
    let leftovers = t.names().into_iter().filter(|n| n.contains(".gdrive-sync-")).count();
    assert_eq!(leftovers, 0, "temporary files left behind");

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

#[test]
fn new_folders_need_no_checks() {
    let mut t = nested(4);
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
        let left = Cell::new(lost);
        *t.drive.after_upload.borrow_mut() = Some(Box::new(move || {
            left.set(left.get() - 1);
            if left.get() == 0 { Err(Error::Temporary("offline".into())) } else { Ok(()) }
        }));
        assert!(matches!(t.sync.cycle(), Err(Error::Temporary(_))));
        t.sync.remote.invalidate();
        t.cycle();
        assert!(t.sync.last_notes.as_ref().unwrap().is_empty(), "duplicates on Drive");
        assert_eq!(t.drive.live().len(), 1 + 1 + 5 + 5 + 15);
        t.assert_synced();
    }
}

// --- ignoring and recovery

#[test]
fn only_driveignore_decides() {
    let mut t = Test::bare(PLAIN);
    for rel in [".env", ".git/c", "node_modules/m", "a.log", "out/x", ".gdrive-sync-tmp"] {
        t.write(rel, "x");
    }
    t.write(".driveignore", "*.log\n# note\nout/\n");
    contains!(t.cycle(), "ignoring:", "a.log");
    assert_eq!(t.drive.tree().into_keys().collect::<Vec<_>>(),
               [".driveignore", ".env", ".git", ".git/c", "node_modules", "node_modules/m"]);
}

#[test]
fn everything_is_synced_without_driveignore() {
    let mut t = Test::bare(PLAIN);
    t.write(".env", "e"); t.write("node_modules/m", "m"); t.write(".gdrive-sync-tmp", "ours");
    assert!(!t.cycle().contains("driveignore"));
    assert_eq!(t.drive.tree().into_keys().collect::<Vec<_>>(), [".env", "node_modules", "node_modules/m"]);
}

#[test]
fn removing_driveignore_while_running() {
    // While Drive still has the file, its rules stay in force.
    let mut t = Test::new(PLAIN);
    t.write(".env", "e"); t.cycle();
    t.remove(".driveignore"); t.cycles(2);
    assert!(!t.drive.tree().contains_key(".env"));
    // Once the deletion has reached Drive there are no rules left.
    let mut t = Test::new(DELETE);
    t.write(".env", "e"); t.cycle();
    t.remove(".driveignore"); t.sync.check(true).unwrap();
    assert!(t.sync.check(false).unwrap());
    assert!(t.drive.tree().contains_key(".env"));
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
fn driveignore_from_drive_applies_first() {
    for apply in [false, true] {
        let mut t = Test::bare(Setup { apply, ..PLAIN });
        t.write("secret.key", "s"); t.drive.file(".driveignore", "*.key\n");
        contains!(t.cycle(), "download", "ignoring: secret.key");
        assert_eq!(t.drive.tree().into_keys().collect::<Vec<_>>(), [".driveignore"]);
        assert_eq!(t.path(".driveignore").exists(), apply);
    }
}

#[test]
fn ignoring_a_synced_file_deletes_nothing() {
    let mut t = Test::new(PLAIN);
    t.write("a.tmp", "a"); t.write("b", "b"); t.cycle();
    t.restart(Setup { ignore: vec!["*.tmp".into()], ..DELETE }).cycles(2);
    assert!(t.path("a.tmp").exists() && t.drive.tree().contains_key("a.tmp"));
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
            if r.below(5) == 0 {
                t.restart(setup());
            }
            let agreed: BTreeSet<String> = t.sync.state.entries.values().map(|e| e.md5.clone()).collect();
            let before: BTreeSet<String> = t.files().into_values().chain(t.drive.tree().into_values()).flatten().collect();
            if seed % 3 == 0 {
                t.sync.slice = Duration::ZERO; // one transfer per pass
            }
            t.cycles(5);
            for _ in 0..100 {
                if !t.sync.more { break }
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
fn random_operations_0() { random_seeds(0) }
#[test]
fn random_operations_1() { random_seeds(1) }
#[test]
fn random_operations_2() { random_seeds(2) }
#[test]
fn random_operations_3() { random_seeds(3) }
