//! Times each phase on a large synthetic tree with an in-memory Drive.
//!
//! Run: cargo run --release --example bench

use gdrive_sync::config::Direction;
use gdrive_sync::drive::{Changes, Drive, Meta, Update, FOLDER};
use gdrive_sync::error::Result;
use gdrive_sync::local::{md5_of, Local};
use gdrive_sync::progress::Progress;
use gdrive_sync::remote::Remote;
use gdrive_sync::state::State;
use gdrive_sync::sync::{Options, Sync};
use gdrive_sync::watch::{LocalChanges, Watcher};
use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::io::Write;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const PACKAGES: usize = 2000;

#[derive(Default)]
struct Memory(Mutex<(BTreeMap<String, Meta>, HashMap<String, Vec<String>>)>);

impl Memory {
    fn add(&self, id: &str, name: &str, parent: &str, md5: Option<String>, size: u64) -> Meta {
        let mut all = self.0.lock().unwrap();
        let mime = if md5.is_some() { "text/plain" } else { FOLDER };
        let meta = Meta { id: id.into(), name: name.into(), mime: mime.into(),
                          md5, size, parents: vec![parent.into()], trashed: false };
        all.0.insert(meta.id.clone(), meta.clone());
        all.1.entry(parent.into()).or_default().push(meta.id.clone());
        meta
    }
}

impl Memory {
    /// How many items can be reached from the top folder.
    fn count(&self) -> usize {
        let (all, mut found, mut queue) = (self.0.lock().unwrap(), 0, vec!["ROOT".to_string()]);
        while let Some(folder) = queue.pop() {
            for id in all.1.get(&folder).into_iter().flatten().filter(|id| !all.0[*id].trashed) {
                found += 1;
                queue.push(id.clone());
            }
        }
        found
    }
}

impl Drive for Memory {
    fn children(&self, folder: &str, name: Option<&str>) -> Result<Vec<Meta>> {
        let all = self.0.lock().unwrap();
        let ids = all.1.get(folder).into_iter().flatten();
        Ok(ids.map(|i| all.0[i].clone()).filter(|m| !m.trashed && name.is_none_or(|n| n == m.name)).collect())
    }
    fn get(&self, id: &str) -> Result<Option<Meta>> {
        let root = || Meta { id: "ROOT".into(), mime: FOLDER.into(), ..Meta::default() };
        Ok(if id == "ROOT" { Some(root()) } else { self.0.lock().unwrap().0.get(id).cloned() })
    }
    fn start_cursor(&self) -> Result<String> { Ok("0".into()) }
    fn changes(&self, _: &str) -> Result<Changes> { Ok(Changes { cursor: "0".into(), ..Changes::default() }) }
    fn new_id(&self) -> Result<String> {
        static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        Ok(format!("1AbCdEfGhIjKlMnOpQrStUvW{:09}", NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)))
    }
    fn create_folder(&self, id: &str, name: &str, parent: &str) -> Result<Meta> { Ok(self.add(id, name, parent, None, 0)) }
    fn create_file(&self, id: &str, path: &Path, name: &str, parent: &str) -> Result<Meta> {
        Ok(self.add(id, name, parent, Some(md5_of(path)?), 1))
    }
    fn update_content(&self, id: &str, path: &Path) -> Result<Meta> {
        let mut all = self.0.lock().unwrap();
        let meta = all.0.get_mut(id).unwrap();
        meta.md5 = Some(md5_of(path)?);
        Ok(meta.clone())
    }
    fn update(&self, id: &str, change: Update) -> Result<Meta> {
        let mut all = self.0.lock().unwrap();
        let meta = all.0.get_mut(id).unwrap();
        meta.trashed |= change.trash;
        if let Some(name) = change.name { meta.name = name.into(); }
        Ok(meta.clone())
    }
    fn download(&self, _: &str, _: &mut dyn Write) -> Result<()> { unreachable!() }
}

fn usage() -> (Duration, u64) {
    let mut u: libc::rusage = unsafe { std::mem::zeroed() };
    unsafe { libc::getrusage(libc::RUSAGE_SELF, &mut u) };
    let time = |t: libc::timeval| Duration::new(t.tv_sec as u64, t.tv_usec as u32 * 1000);
    let peak = u.ru_maxrss as u64 / if cfg!(target_os = "macos") { 1 << 20 } else { 1 << 10 };
    (time(u.ru_utime) + time(u.ru_stime), peak)
}

fn phase<T>(name: &str, work: impl FnOnce() -> T) -> T {
    let (cpu, begun) = (usage().0, Instant::now());
    let result = work();
    println!("{name:<34} {:>8.0} ms   cpu {:>8.0} ms   peak {:>4} MB", begun.elapsed().as_secs_f64() * 1e3,
             (usage().0 - cpu).as_secs_f64() * 1e3, usage().1);
    result
}

fn finish(sync: &mut Sync) {
    while { sync.cycle().unwrap(); sync.unfinished() } {}
}

fn main() {
    let tmp = tempfile::tempdir().unwrap();
    let top = tmp.path().canonicalize().unwrap();
    let root = top.join("local");
    let text = "module.exports = function () { return 42; };\n".repeat(200);
    for p in 0..PACKAGES {
        for (dir, files) in [("", 5), ("lib", 10), ("lib/Internal", 5)] {
            let folder = root.join(format!("node_modules/package-{p}")).join(dir);
            fs::create_dir_all(&folder).unwrap();
            for f in 0..files {
                fs::write(folder.join(format!("File-{f}.js")), format!("{p} {f}\n{text}")).unwrap();
            }
        }
    }
    fs::write(root.join(".driveignore"), ".git\n.venv\n.next\n.turbo\n.DS_Store\n._*\n.env\n.env.*\ncredentials.json\n").unwrap();
    let drive = Arc::new(Memory::default());
    let start = |drive: &Arc<Memory>| Sync::new(
        Local::new(&root, &top.join("recovery"), Duration::ZERO).unwrap(), Remote::new(drive.clone(), "ROOT"),
        State::open(&top.join("state.sqlite3"), true).unwrap(),
        Options { apply: true, direction: Default::default(), delete: true, ignore: vec![], resolve: vec![], parallel: 16, delete_wait: Duration::ZERO,
                  confirm: Box::new(|_, _| true), out: Box::new(|_| ()) });

    let mut sync = start(&drive);
    if std::env::var_os("WINDOW").is_some() { // with the progress display, drawn into nothing
        let mut progress = Progress::new(Box::new(|text| { std::hint::black_box(text); }), Box::new(|| (200, 60)));
        progress.color = true;
        progress.window = Some(Box::new(|_| ()));
        sync.progress = Some(progress);
    }
    phase("first sync, everything is new", || finish(&mut sync));
    phase("scan, nothing changed", || finish(&mut sync));
    fs::write(root.join("node_modules/package-7/lib/File-1.js"), "edited").unwrap();
    phase("one file edited", || finish(&mut sync));
    for p in 0..200 {
        fs::rename(root.join(format!("node_modules/package-{p}")), root.join(format!("node_modules/moved-{p}"))).unwrap();
    }
    phase("200 folders renamed", || finish(&mut sync));
    for p in 200..300 {
        fs::remove_dir_all(root.join(format!("node_modules/package-{p}"))).unwrap();
    }
    phase("2300 items deleted locally", || finish(&mut sync));
    let on_drive = drive.count();
    assert_eq!(on_drive, sync.state.entries.len(), "Drive and the saved state differ");
    assert!(sync.state.entries.keys().any(|k| k.starts_with("node_modules/moved-1/")));
    assert!(!sync.state.entries.keys().any(|k| k.starts_with("node_modules/package-250/")));
    let mut watcher = Watcher::start(&root, Duration::from_secs(1)).unwrap();
    std::thread::sleep(Duration::from_secs(2));
    let _ = watcher.wait(Instant::now(), &[]);
    phase("idle for 10 s", || watcher.wait(Instant::now() + Duration::from_secs(10), &[]).unwrap());
    drop(watcher);
    let list = top.join("drive-cache");
    sync.remote.remember(list.clone(), true);
    phase("save the list of Drive", || sync.remote.save());
    println!("{:<34} {:>8.1} MB", "", fs::metadata(&list).unwrap().len() as f64 / 1e6);
    drop(sync);
    let mut sync = start(&drive);
    phase("read the list of Drive", || sync.remote.remember(list, true));
    drop(sync);
    let mut sync = phase("restart: open state", || start(&drive));
    phase("restart: first scan", || finish(&mut sync));
    drop(sync);
    fs::remove_file(top.join("state.sqlite3")).unwrap();
    let mut sync = start(&drive);
    phase("both sides equal, no saved state", || finish(&mut sync));
    drop(sync);
    for (what, direction) in [("download only, all left alone", Direction::Download), ("back to both", Direction::Both)] {
        // Nothing of it is on the other side.
        let mut sync = Sync::new(
            Local::new(&root, &top.join("recovery"), Duration::ZERO).unwrap(), Remote::new(Arc::new(Memory::default()), "ROOT"),
            State::open(&top.join("other.sqlite3"), true).unwrap(),
            Options { apply: true, direction, delete: true, ignore: vec![], resolve: vec![], parallel: 16, delete_wait: Duration::ZERO,
                      confirm: Box::new(|_, _| true), out: Box::new(|_| ()) });
        phase(what, || finish(&mut sync));
        if direction == Direction::Download {
            assert_eq!(sync.problems, 0);
            phase("again", || finish(&mut sync));
        }
    }
}
