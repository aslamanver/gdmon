//! Real file changes, reported by the operating system.

use gdrive_sync::watch::{LocalChanges, Watcher};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

const QUIET: Duration = Duration::from_millis(300);

fn start() -> (tempfile::TempDir, PathBuf, Watcher) {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    fs::create_dir_all(root.join("sub/deep")).unwrap();
    fs::create_dir(root.join("node_modules")).unwrap();
    fs::write(root.join("old"), "old").unwrap();
    std::thread::sleep(Duration::from_millis(500));
    let mut watcher = Watcher::start(&root, QUIET).unwrap();
    while noticed(&mut watcher, 1) {} // late news about the setup above
    (tmp, root, watcher)
}

fn noticed(watcher: &mut Watcher, seconds: u64) -> bool {
    let patterns = ["node_modules".to_string(), ".gdrive-sync-*".to_string(), ".driveignore".to_string()];
    watcher.wait(Instant::now() + Duration::from_secs(seconds), &patterns).unwrap()
}

#[test]
fn every_kind_of_change_is_noticed() {
    let (_tmp, root, mut watcher) = start();
    let steps: [(&str, fn(&Path)); 6] = [
        ("create", |r| fs::write(r.join("new"), "1").unwrap()),
        ("edit", |r| fs::write(r.join("old"), "changed").unwrap()),
        ("nested", |r| fs::write(r.join("sub/deep/x"), "1").unwrap()),
        ("rename", |r| fs::rename(r.join("new"), r.join("sub/moved")).unwrap()),
        ("folder", |r| fs::create_dir(r.join("made")).unwrap()),
        ("delete", |r| fs::remove_file(r.join("old")).unwrap()),
    ];
    for (name, step) in steps {
        step(&root);
        let begun = Instant::now();
        assert!(noticed(&mut watcher, 10), "{name} was not noticed");
        println!("{name}: ready to scan after {:?}, of which {QUIET:?} is the quiet wait", begun.elapsed());
        assert!(begun.elapsed() < Duration::from_secs(5), "{name} was slow");
    }
}

#[test]
fn ignored_files_and_reading_are_not_changes() {
    let (_tmp, root, mut watcher) = start();
    fs::write(root.join("node_modules/x"), "1").unwrap();
    fs::write(root.join(".gdrive-sync-abc"), "1").unwrap();
    fs::write(root.join("sub/.driveignore"), "1").unwrap();
    fs::read(root.join("old")).unwrap();
    assert!(!noticed(&mut watcher, 2));
    fs::write(root.join(".driveignore"), "x").unwrap();
    assert!(noticed(&mut watcher, 10), "not synced, but it says what is ignored");
    fs::remove_file(root.join(".driveignore")).unwrap();
    assert!(noticed(&mut watcher, 10));
}

#[test]
fn a_burst_of_edits_causes_one_scan() {
    let (_tmp, root, mut watcher) = start();
    let writer = std::thread::spawn(move || {
        for i in 0..10 {
            fs::write(root.join("old"), i.to_string()).unwrap();
            std::thread::sleep(QUIET / 6);
        }
        Instant::now()
    });
    assert!(noticed(&mut watcher, 10));
    assert!(writer.is_finished(), "did not wait for the edits to stop");
    writer.join().unwrap();
    assert!(!noticed(&mut watcher, 2));
}
