//! Noticing local changes as they happen.
//!
//! Notifications only say that something changed; a scan then finds out what.
//! They can be merged, delayed or dropped, so they are never trusted further.

use crate::error::{check_stop, Result};
use crate::system;
use crate::paths::{ignored, key_of, IGNORE_FILE};
use notify::{Event, EventHandler, RecommendedWatcher, RecursiveMode, Watcher as _};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{sync_channel, Receiver, SyncSender};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// Events kept while the program is busy; beyond this it simply scans.
const QUEUE: usize = 10_000;
/// Scan at least this often while changes never stop.
const LONGEST_WAIT: Duration = Duration::from_secs(10);

pub trait LocalChanges {
    /// Wait until the given time, or until local files changed and have been
    /// quiet for a moment. Returns true if a scan is needed.
    fn wait(&mut self, until: Instant, patterns: &[String]) -> Result<bool>;

    /// Whether `wait` really knows, and returns early when something changes.
    fn knows(&self) -> bool {
        true
    }
}

/// Used when watching is not possible: assume a change every time.
pub struct Poll;

impl LocalChanges for Poll {
    fn wait(&mut self, until: Instant, _: &[String]) -> Result<bool> {
        while Instant::now() < until {
            check_stop()?;
            std::thread::sleep(slice(until));
        }
        check_stop().map(|_| true)
    }

    fn knows(&self) -> bool {
        false
    }
}

/// Sleep in short pieces, so that Ctrl+C is noticed.
fn slice(until: Instant) -> Duration {
    until.saturating_duration_since(Instant::now()).min(Duration::from_millis(100))
}

struct Handler {
    queue: SyncSender<Vec<PathBuf>>,
    lost: Arc<AtomicBool>,
    noticed: Arc<AtomicBool>,
}

impl EventHandler for Handler {
    fn handle_event(&mut self, event: notify::Result<Event>) {
        match event {
            // Our own scans read files; that is not a change.
            Ok(event) if event.kind.is_access() && !event.need_rescan() => {}
            Ok(event) if !event.need_rescan() && !event.paths.is_empty() => {
                if system::only_folders(&event) {
                    return;
                }
                self.noticed.store(true, Ordering::Relaxed);
                if self.queue.try_send(event.paths).is_err() {
                    self.lost.store(true, Ordering::SeqCst);
                }
            }
            // Dropped events, or trouble with the watcher itself.
            _ => self.lost.store(true, Ordering::SeqCst),
        }
    }
}

pub struct Watcher {
    root: PathBuf,
    quiet: Duration,
    queue: Receiver<Vec<PathBuf>>,
    lost: Arc<AtomicBool>,
    /// Set at every event, for those who cannot wait here.
    pub noticed: Arc<AtomicBool>,
    _watcher: Option<RecommendedWatcher>,
}

impl Watcher {
    /// Start watching. The root must be a canonical path.
    pub fn start(root: &Path, quiet: Duration) -> notify::Result<Self> {
        let (mut this, handler) = Self::parts(root, quiet);
        let mut watcher = notify::recommended_watcher(handler)?;
        watcher.watch(root, RecursiveMode::Recursive)?;
        this._watcher = Some(watcher);
        Ok(this)
    }

    fn parts(root: &Path, quiet: Duration) -> (Self, Handler) {
        let (sender, queue) = sync_channel(QUEUE);
        let lost = Arc::new(AtomicBool::new(false));
        let noticed = Arc::new(AtomicBool::new(false));
        let handler = Handler { queue: sender, lost: lost.clone(), noticed: noticed.clone() };
        (Watcher { root: root.into(), quiet, queue, lost, noticed, _watcher: None }, handler)
    }

    fn matters(&self, path: &Path, patterns: &[String]) -> bool {
        let Some(rel) = path.strip_prefix(&self.root).ok().and_then(Path::to_str) else {
            return true; // cannot tell, so look
        };
        // Something inside an ignored folder is ignored too.
        if rel == IGNORE_FILE {
            return true; // it is not synced, but says what is
        }
        let rel = key_of(&system::rel(rel));
        let ends = rel.match_indices('/').map(|(i, _)| i).chain([rel.len()]);
        !ends.into_iter().any(|end| ignored(&rel[..end], patterns))
    }
}

impl LocalChanges for Watcher {
    fn wait(&mut self, until: Instant, patterns: &[String]) -> Result<bool> {
        let mut changed: Option<(Instant, Instant)> = None; // first and latest
        let mut early = None;
        loop {
            check_stop()?;
            let mut news = self.lost.swap(false, Ordering::SeqCst);
            while let Some(paths) = early.take().or_else(|| self.queue.try_recv().ok()) {
                news = news || paths.iter().any(|p| self.matters(p, patterns));
            }
            let now = Instant::now();
            if news {
                changed = Some((changed.map_or(now, |(first, _)| first), now));
            }
            let wake = match changed {
                Some((first, latest)) => (latest + self.quiet).min(first + LONGEST_WAIT),
                None => until,
            };
            if now >= wake {
                return Ok(changed.is_some());
            }
            if changed.is_some() {
                std::thread::sleep(slice(wake)); // let a burst of changes pass
            } else {
                // Sleep until something happens. Wake now and then for Ctrl+C.
                early = self.queue.recv_timeout((wake - now).min(Duration::from_millis(500))).ok();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use notify::event::{AccessKind, CreateKind, Flag};
    use notify::EventKind;

    fn wait(w: &mut Watcher) -> bool {
        w.wait(Instant::now() + Duration::from_millis(5), &["node_modules".into(), "*.tmp".into()]).unwrap()
    }

    #[test]
    fn filters_events() {
        let (mut w, mut h) = Watcher::parts(Path::new("/r"), Duration::from_millis(1));
        let mut send = |kind, path: &str| h.handle_event(Ok(Event::new(kind).add_path(path.into())));
        let create = EventKind::Create(CreateKind::File);
        for path in ["/r/x.tmp", "/r/node_modules", "/r/a/node_modules/b/c"] {
            send(create, path);
        }
        send(EventKind::Access(AccessKind::Read), "/r/a");
        assert!(!wait(&mut w));
        for path in ["/r/a", "/r/a/node_modules2", "/r", "/elsewhere"] {
            send(create, path);
            assert!(wait(&mut w), "{path}");
            assert!(!wait(&mut w), "{path} reported twice");
        }
    }

    #[test]
    fn dropped_events_force_a_scan() {
        let (mut w, mut h) = Watcher::parts(Path::new("/r"), Duration::from_millis(1));
        h.handle_event(Ok(Event::new(EventKind::Other).set_flag(Flag::Rescan)));
        assert!(wait(&mut w));
        h.handle_event(Err(notify::Error::generic("trouble")));
        assert!(wait(&mut w));
        // Even when every queued event is about ignored files.
        for _ in 0..QUEUE + 1 {
            h.handle_event(Ok(Event::new(EventKind::Any).add_path("/r/x.tmp".into())));
        }
        assert!(wait(&mut w));
        assert!(!wait(&mut w));
    }
}
