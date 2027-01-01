//! A progress display that stays in place at the bottom of the terminal.

use crate::config::Direction;
use crate::error::check_stop;
use std::cell::RefCell;
use std::collections::VecDeque;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::{Duration, Instant};

/// Files larger than this get a line of their own.
pub const LARGE: u64 = 5 * 1024 * 1024;
/// How many of them to show at once.
const SHOWN: usize = 3;
/// Refusals are normal and pass quickly; mention only longer ones.
const PATIENCE: Duration = Duration::from_secs(5);
/// Time between redraws.
pub const REDRAW: Duration = Duration::from_millis(200);
/// Speed is measured over this much time.
const WINDOW: Duration = Duration::from_secs(120);
/// So many items are named instead of counted, and get no display.
const FEW: usize = 5;
/// Transfers of more items than this, or of large files, get a full window.
const MANY: usize = 100;
/// The speed of the connection is measured over this much time.
const TRAFFIC: Duration = Duration::from_secs(8);
/// For files larger than this on average, only their size decides how long they take.
const HEAVY: f64 = 500_000.0;
/// Say so if nothing arrives for this long.
const QUIET: Duration = Duration::from_secs(20);

/// A large file on its way.
#[derive(Debug)]
pub struct Moving {
    name: String,
    size: u64,
    done: AtomicU64,
    /// Bytes of these that the system still holds.
    waiting: AtomicU64,
}

impl Moving {
    pub fn done(&self) -> u64 {
        self.done.load(Ordering::Relaxed).min(self.size).saturating_sub(self.waiting.load(Ordering::Relaxed))
    }

    /// So many more bytes wait, or none.
    pub fn wait(&self, more: Option<u64>) {
        match more {
            Some(bytes) => _ = self.waiting.fetch_add(bytes, Ordering::Relaxed),
            None => self.waiting.store(0, Ordering::Relaxed),
        }
    }
}

thread_local! {
    static CURRENT: RefCell<Option<Arc<Moving>>> = const { RefCell::new(None) };
}

/// Say which large file, if any, this thread transfers from now on.
pub fn carry(file: Option<Arc<Moving>>) {
    CURRENT.with(|current| *current.borrow_mut() = file);
}

/// The large file that this thread transfers.
pub fn current() -> Option<Arc<Moving>> {
    CURRENT.with(|current| current.borrow().clone())
}

/// So many bytes of this thread's file have been transferred.
pub fn moved(bytes: u64) {
    CURRENT.with(|current| {
        if let Some(file) = &*current.borrow() {
            file.done.store(bytes, Ordering::Relaxed);
        }
    });
}

/// So many more bytes of this thread's file are being sent.
pub fn moving(bytes: u64) {
    CURRENT.with(|current| {
        if let Some(file) = &*current.borrow() {
            file.done.fetch_add(bytes, Ordering::Relaxed);
        }
    });
}

/// Files, folders and bytes.
#[derive(Clone, Copy, Default, PartialEq, Eq, Debug)]
pub struct Tally {
    pub files: usize,
    pub folders: usize,
    pub bytes: u64,
}

impl Tally {
    pub fn add(&mut self, folder: bool, bytes: u64) {
        if folder { self.folders += 1 } else { self.files += 1 }
        self.bytes += bytes;
    }
    fn items(&self) -> usize {
        self.files + self.folders
    }
    fn plus(self, other: Tally) -> Tally {
        Tally { files: self.files + other.files, folders: self.folders + other.folders, bytes: self.bytes + other.bytes }
    }
    /// "1,234 files", or folders if there are no files.
    fn text(&self) -> String {
        let (n, what) = if self.files > 0 { (self.files, "file") } else { (self.folders, "folder") };
        format!("{} {what}{}", grouped(n), if n == 1 { "" } else { "s" })
    }
}

/// What was done, and what the last look at both sides found left to do.
#[derive(Default)]
struct Side {
    done: Tally,
    total: Tally,
    /// The first few names.
    names: Vec<String>,
}

/// How Google treats us at the moment.
#[derive(Clone, Default)]
pub struct Mood {
    pub limited: bool,
    /// How long nothing at all has been accepted.
    pub refusing: Duration,
    /// Bytes sent and received so far.
    pub sent: u64,
    pub received: u64,
    /// Bytes sent of small files that Google has not confirmed yet.
    pub unanswered: u64,
    /// What went wrong, if anything.
    pub trouble: Option<String>,
}

/// Codes for the colors of a line.
const PLAIN: &str = "";
const BOLD: &str = "1";
pub const GREEN: &str = "32";
pub const YELLOW: &str = "33";
/// A grey of its own, because many terminals make "faint" text hard to read.
const GREY: &str = "38;5;247";

/// Whose files these are and where, shown at the top of the window.
#[derive(Default)]
pub struct About {
    pub account: String,
    pub local: String,
    /// The name of the Drive folder, until its whole path is known.
    pub remote: String,
    pub path: Arc<OnceLock<String>>,
    /// How many bytes of storage the account uses, and how many it may use, once that is
    /// known and if there is a limit.
    pub storage: Arc<Mutex<Option<(u64, u64)>>>,
    pub direction: Direction,
    /// Are deletions synced too?
    pub deletions: bool,
}

/// A line for something that takes a while, with a sign that turns.
struct Waiting {
    text: String,
    /// When it began, if that is shown.
    time: Option<String>,
    /// How far the sign has turned; None once the line is gone.
    turns: Arc<(Mutex<Option<usize>>, Condvar)>,
}

/// The line at the bottom that tells how things are, while there is nothing to do.
struct Status {
    color: &'static str,
    parts: Vec<String>,
    /// Columns of the terminal, and of the line.
    columns: usize,
    length: usize,
}

const SIGNS: [char; 4] = ['|', '/', '-', '\\'];
/// Time between turns.
const TURN: Duration = Duration::from_millis(120);

/// Turn the sign, in a thread of its own because the others wait for Drive.
fn turn(turns: &(Mutex<Option<usize>>, Condvar), sign: impl Fn(usize) -> String, write: fn(&str)) {
    let (state, ended) = turns;
    let mut now = state.lock().unwrap();
    loop {
        now = ended.wait_timeout(now, TURN).unwrap().0;
        let Some(n) = now.as_mut() else { return };
        *n += 1;
        write(&sign(*n)); // still locked: never after the line is gone
    }
}

/// Ask no more often than this how much storage is left: while the window is open, and
/// after something was uploaded or put in the trash.
const STORAGE_AGE: Duration = Duration::from_secs(60);
/// Google takes some seconds to count what was uploaded.
const STORAGE_SETTLES: Duration = Duration::from_secs(20);
/// Otherwise ask this often, because the account's other programs use the same storage.
const STORAGE_IDLE: Duration = Duration::from_secs(3600);

fn has_settled(now: Instant, changed: Instant) -> bool {
    now.saturating_duration_since(changed) >= STORAGE_SETTLES
}

/// Is less than 5% of the storage left?
fn is_low(used: u64, limit: u64) -> bool {
    limit.saturating_sub(used) < limit.div_ceil(20)
}

/// The account's line as it was printed at the start, which is kept up to date.
struct Head {
    line: String,
    /// How many columns each line needs that was printed below it.
    below: Vec<usize>,
}

/// After so many lines, it has left the screen for good.
const HEAD_LINES: usize = 500;

/// How many columns this needs, without its colors.
fn columns_of(line: &str) -> usize {
    let mut parts = line.split("\x1b[");
    let first = parts.next().unwrap_or_default();
    std::iter::once(first).chain(parts.map(|p| p.split_once('m').map_or("", |(_, text)| text))).flat_map(str::chars).map(wide).sum()
}

/// Columns for the labels above the bar.
pub const LABEL: usize = 14;

impl About {
    /// What to show, with its label. The storage is shortened or left out if the
    /// account's line would be longer than this.
    pub fn lines(&self, longest: usize) -> Vec<(&'static str, String)> {
        let remote = self.path.get().unwrap_or(&self.remote);
        let (direction, deletions) = match self.direction {
            Direction::Both => (None, "synced both ways"),
            Direction::Upload => (Some("upload only, local files are never changed"), "synced to Drive"),
            Direction::Download => (Some("download only, Drive is never changed"), "synced from Drive"),
        };
        let deletions = if self.deletions { deletions } else { "not synced" };
        let mut account = clean(&self.account);
        if let Some(left) = self.storage_shown(longest) {
            account = format!("{account} · {left}");
        }
        let mut lines = vec![("Signed in as", account), ("Local folder", clean(&self.local)),
         ("Drive folder", clean(remote))];
        lines.extend(direction.map(|text| ("Direction", text.into())));
        lines.push(("Deletions", deletions.into()));
        lines
    }

    /// The same as they are printed at the start.
    pub fn printed(&self, longest: usize, color: bool) -> Vec<String> {
        let mut lines: Vec<String> = self.lines(longest).into_iter().map(|(label, text)| format!("  {label:<LABEL$}{text}")).collect();
        if color {
            lines[0] = self.warn(&lines[0], longest, PLAIN);
        }
        lines
    }

    fn storage_shown(&self, longest: usize) -> Option<String> {
        let (used, limit) = (*self.storage.lock().unwrap())?;
        let room = longest.saturating_sub(clean(&self.account).chars().count() + 3);
        storage_left(used, limit).into_iter().find(|text| text.chars().count() <= room)
    }

    /// The account's line with the storage in yellow, if little is left. `around` is the
    /// color of the rest.
    fn warn(&self, line: &str, longest: usize, around: &str) -> String {
        let low = self.storage.lock().unwrap().is_some_and(|(used, limit)| is_low(used, limit));
        match self.storage_shown(longest).filter(|_| low) {
            Some(left) => {
                let after = if around.is_empty() { String::new() } else { format!("\x1b[{around}m") };
                line.replacen(&left, &format!("\x1b[{YELLOW}m{left}\x1b[0m{after}"), 1)
            }
            None => line.into(),
        }
    }
}

pub struct Progress {
    write: Box<dyn FnMut(&str)>,
    /// Columns and rows of the terminal.
    screen: Box<dyn Fn() -> (usize, usize)>,
    pub color: bool,
    /// Opens and closes a full window for long transfers, if there may be one.
    pub window: Option<Box<dyn FnMut(bool)>>,
    is_open: bool,
    pub about: Option<About>,
    /// Asks anew how much storage is left, without waiting for the answer.
    pub ask_storage: Option<Box<dyn Fn()>>,
    asked_storage: Instant,
    /// When something was last uploaded or put in the trash, if we did not ask since.
    storage_changed: Option<Instant>,
    head: Option<Head>,
    /// It was told that little storage is left.
    told_low: bool,
    waiting: Option<Waiting>,
    status: Option<Status>,
    /// Draws from another thread, if signs may turn.
    pub turn: Option<fn(&str)>,
    /// Ignores the keys that are pressed, which would push the line out of place.
    pub quiet: Option<fn(bool)>,
    /// How close together the numbers are.
    tight: u8,
    /// The title now, and the short news that belong in it.
    title: String,
    news: String,
    /// When all will be done, as shown.
    end: Option<Instant>,
    /// Messages to print once the window is closed.
    held: Vec<String>,
    up: Side,
    down: Side,
    /// Files and folders that were in sync before, if the display counts them.
    before: Option<Tally>,
    large: Vec<(String, Arc<Moving>)>,
    /// The file started last, unless it is a large one.
    current: String,
    since: Option<Instant>,
    /// When something last moved, and how many bytes had been sent and received.
    active: (Option<Instant>, [u64; 3]),
    /// Time, items, bytes of files, and bytes sent and received at recent moments.
    samples: VecDeque<(Instant, f64, [u64; 2])>,
    /// Time, and bytes sent and received, at recent moments.
    traffic: VecDeque<(Instant, u64, u64)>,
    drawn: Option<Instant>,
    /// Lines on the screen now.
    lines: usize,
}

impl Progress {
    pub fn new(write: Box<dyn FnMut(&str)>, screen: Box<dyn Fn() -> (usize, usize)>) -> Self {
        Progress {
            write, screen, color: false, window: None, is_open: false, about: None, ask_storage: None, asked_storage: Instant::now(), storage_changed: None, head: None, told_low: false, waiting: None, status: None, turn: None, quiet: None, tight: 0, title: String::new(), news: String::new(), end: None, held: Vec::new(), traffic: VecDeque::new(), up: Side::default(), down: Side::default(), before: None, large: Vec::new(),
            current: String::new(), since: None, active: (None, [0; 3]), samples: VecDeque::new(), drawn: None, lines: 0,
        }
    }

    /// Go on with this much left to upload and download, while so much is in
    /// sync, including what was done since the start.
    pub fn expect(&mut self, up: Tally, down: Tally, synced: Tally) {
        (self.up.total, self.down.total) = (self.up.done.plus(up), self.down.done.plus(down));
        let (done, total) = self.sums();
        if total.items() > 0 {
            self.since.get_or_insert_with(Instant::now);
            self.active.0 = Some(Instant::now());
        }
        let before = Tally {
            files: synced.files.saturating_sub(done.files), folders: synced.folders.saturating_sub(done.folders), bytes: 0,
        };
        // Count the whole folder during a large upload, so that a restart goes on
        // where it was. For a few files that would always say 99%.
        if self.before.is_some() || total.files >= 1000 || total.files * 10 >= before.files + total.files {
            self.before = Some(before);
        }
    }

    /// Start a transfer. Large files are followed on the way.
    pub fn start(&mut self, key: &str, rel: &str, size: u64) -> Option<Arc<Moving>> {
        self.current.clear();
        if size <= LARGE {
            self.current.push_str(rel); // a large one gets a line of its own
        }
        (size > LARGE).then(|| {
            let name = clean(rel.rsplit('/').next().unwrap_or(rel));
            let file = Arc::new(Moving { name, size, done: AtomicU64::new(0), waiting: AtomicU64::new(0) });
            self.large.push((key.into(), file.clone()));
            file
        })
    }

    /// A transfer has ended, well or not.
    pub fn end(&mut self, key: &str) {
        self.large.retain(|(k, _)| k != key);
    }

    pub fn done(&mut self, upload: bool, folder: bool, rel: &str, bytes: u64) {
        let now = Instant::now();
        self.since.get_or_insert(now);
        self.active.0 = Some(now);
        let side = if upload { &mut self.up } else { &mut self.down };
        side.done.add(folder, bytes);
        if upload && bytes > 0 {
            self.storage_changed = Some(now);
        }
        // More may arrive than was expected, but never show more than 100%.
        side.total.files = side.total.files.max(side.done.files);
        side.total.folders = side.total.folders.max(side.done.folders);
        if side.names.len() <= FEW {
            side.names.push(clean(rel) + if folder { "/" } else { "" });
        }
    }

    pub fn is_empty(&self) -> bool {
        self.sums().0.items() == 0
    }

    /// What was done, and all there is to do.
    fn sums(&self) -> (Tally, Tally) {
        (self.up.done.plus(self.down.done), self.up.total.plus(self.down.total))
    }

    /// Draw again if it is time to.
    pub fn draw(&mut self, mood: impl FnOnce() -> Mood) {
        let now = Instant::now();
        // A few small files are done before anyone could read this.
        if self.drawn.is_some_and(|t| now - t < REDRAW) || (self.sums().1.items() <= FEW && self.large.is_empty()) {
            return;
        }
        self.drawn = Some(now);
        self.still();
        let (columns, rows) = (self.screen)();
        if !self.is_open && (self.sums().1.items() > MANY || !self.large.is_empty()) {
            if let Some(window) = &mut self.window {
                if self.lines > 0 {
                    (self.write)(&format!("\r\x1b[{}A\x1b[J", self.lines));
                    self.lines = 0;
                }
                window(true);
                self.is_open = true;
            }
        }
        let text = if self.is_open { self.full(now, columns, rows, mood()) } else { self.inline(now, columns, rows, mood()) };
        (self.write)(&text);
    }

    /// The display below what was printed before.
    fn inline(&mut self, now: Instant, columns: usize, rows: usize, mood: Mood) -> String {
        let mut lines = self.render(now, columns, mood);
        shorten(&mut lines, rows.saturating_sub(1));
        let mut text = self.back();
        for (color, line) in &lines {
            text += &self.paint(color, line);
            text += "\x1b[K\n";
        }
        self.lines = lines.len();
        text + "\x1b[J"
    }

    /// The display in the middle of an empty window.
    fn full(&mut self, now: Instant, columns: usize, rows: usize, mood: Mood) -> String {
        let width = columns.min(72);
        let mut lines = self.render(now, width, mood);
        let foot = if check_stop().is_err() { "Stopping, finishing the current files (Ctrl+C again: at once)" } else { "Press Ctrl+C to stop" };
        let edge = bar_width(width) + 2;
        lines.push((PLAIN, String::new()));
        lines.push((GREY, cut(&format!("{foot:>edge$}"), columns.saturating_sub(1))));
        self.check_storage(now, STORAGE_AGE);
        // First to go if there is no room.
        let about = self.about(width);
        let has_about = !about.is_empty() && about.len() + lines.len() <= rows;
        if has_about {
            lines.splice(0..0, about);
        }
        shorten(&mut lines, rows);
        let (left, top) = (" ".repeat((columns - width) / 2), (rows.saturating_sub(lines.len())) / 2);
        let title = if check_stop().is_err() { "Stopping" } else { &self.news };
        let mut text = String::new();
        if title != self.title {
            text = format!("\x1b]0;{title}\x07");
            self.title = title.into();
        }
        text += "\x1b[H";
        for row in 0..rows {
            if row > 0 {
                text += "\r\n";
            }
            if let Some((i, (color, line))) = row.checked_sub(top).and_then(|i| Some((i, lines.get(i)?))) {
                text += &left;
                let painted = self.paint(color, line);
                text += &match &self.about {
                    Some(about) if self.color && i == 0 && has_about => about.warn(&painted, bar_width(width).saturating_sub(LABEL), color),
                    _ => painted,
                };
            }
            text += "\x1b[K";
        }
        text
    }

    fn about(&self, columns: usize) -> Vec<(&'static str, String)> {
        let Some(about) = &self.about else { return Vec::new() };
        let longest = bar_width(columns).saturating_sub(LABEL);
        about.lines(longest).into_iter().map(|(label, text)| {
            let text = tail(&text, longest);
            (GREY, cut(&format!("  {label:<LABEL$}{text}"), columns.saturating_sub(1)))
        }).collect()
    }

    fn paint(&self, color: &str, line: &str) -> String {
        if self.color && !color.is_empty() { format!("\x1b[{color}m{line}\x1b[0m") } else { line.to_string() }
    }

    /// While the window is open, keep a message for later. Otherwise return it.
    pub fn hold(&mut self, text: &str) -> bool {
        if self.is_open {
            self.held.push(text.into());
        }
        self.is_open
    }

    /// Move to the first line of the display.
    fn back(&self) -> String {
        if self.lines > 0 { format!("\r\x1b[{}A", self.lines) } else { String::new() }
    }

    /// Clear the display, so that something else can be printed: first of all the
    /// messages returned.
    #[must_use]
    pub fn hide(&mut self) -> Vec<String> {
        self.still();
        if self.is_open {
            if let Some(window) = &mut self.window {
                window(false);
            }
            (self.is_open, self.drawn) = (false, None);
            self.title.clear();
        } else if self.lines > 0 {
            let text = self.back() + "\x1b[J";
            (self.write)(&text);
            (self.lines, self.drawn) = (0, None);
        }
        std::mem::take(&mut self.held)
    }

    /// End the display and sum up what was done, if anything. `attention`: how many
    /// items still have a problem that was listed before. The display must be
    /// hidden before.
    pub fn finish(&mut self, all_done: bool, attention: usize) -> Option<String> {
        let (up, down) = (std::mem::take(&mut self.up), std::mem::take(&mut self.down));
        let took = self.since.take().map_or(0, |t| t.elapsed().as_secs());
        (self.before, self.active, self.end) = (None, (None, [0; 3]), None);
        self.large.clear();
        self.samples.clear();
        self.traffic.clear();
        self.drawn = None;
        let items = up.done.items() + down.done.items();
        if items == 0 {
            return None;
        }
        let sides = [("uploaded", &up), ("downloaded", &down)];
        let sides = sides.iter().filter(|(_, side)| side.done.items() > 0);
        let mut text = if items <= FEW {
            let parts: Vec<String> = sides.map(|(verb, side)| format!("{verb} {}", side.names.join(", "))).collect();
            format!("✓ {}", capital(&parts.join("; ")))
        } else {
            let parts: Vec<String> = sides.map(|(verb, side)| format!("{} {verb}", side.done.text())).collect();
            let bytes = up.done.bytes + down.done.bytes;
            let size = if bytes > 0 { format!(" ({})", size(bytes)) } else { String::new() };
            format!("✓ {}{} in {}{size}", if all_done { "All done. " } else { "" }, parts.join(", "), time(took))
        };
        if attention > 0 && items > FEW {
            text += &format!("\n  {} item{} attention (listed before)", grouped(attention), if attention == 1 { " still needs" } else { "s still need" });
        }
        Some(if self.color { format!("\x1b[{GREEN}m{text}\x1b[0m") } else { text })
    }

    /// A list of what needs attention: names and reasons.
    pub fn problems(&self, title: &str, items: &[(String, String)]) -> String {
        let mut text = self.paint(YELLOW, &format!("! {title}:"));
        for (name, reason) in items {
            text += &format!("\n    {}: {}", clean(name), clean(reason));
        }
        text
    }

    /// Show a line until there is something else to show.
    pub fn meanwhile(&mut self, text: &str, timed: bool) {
        if self.is_open || self.waiting.as_ref().is_some_and(|w| w.text == text) {
            return;
        }
        self.unrest();
        let before = self.stop_turning();
        let time = timed.then(|| {
            before.as_ref().and_then(|w| w.time.clone()).unwrap_or_else(|| chrono::Local::now().format("%H:%M").to_string())
        });
        let turned = before.map_or(0, |w| w.turns.0.lock().unwrap().take().unwrap_or(0));
        // The sign stands where the ✓ will be.
        let (start, column) = time.as_ref().map_or((String::new(), 1), |t| (self.grey(t) + "  ", t.len() + 3));
        let sign = self.paint(YELLOW, &SIGNS[turned % 4].to_string());
        // A line that wraps could not be replaced.
        let shown = cut(&clean(text), (self.screen)().0.saturating_sub(column + 2));
        let line = format!("{}{start}{sign} {shown}\x1b[K\n\x1b[J", self.back());
        if let Some(quiet) = self.quiet {
            quiet(true);
        }
        (self.write)(&line);
        self.lines = 1;
        let turns = Arc::new((Mutex::new(Some(turned)), Condvar::new()));
        if let Some(write) = self.turn {
            let (turns, color) = (turns.clone(), self.color);
            std::thread::spawn(move || turn(&turns, |n| {
                let sign = SIGNS[n % 4];
                let sign = if color { format!("\x1b[{YELLOW}m{sign}\x1b[0m") } else { sign.into() };
                format!("\x1b[1A\x1b[{column}G{sign}\r\n")
            }, write));
        }
        self.waiting = Some(Waiting { text: text.into(), time, turns });
    }

    /// Stop turning the sign. The line itself is still there.
    fn still(&mut self) {
        let (turning, resting) = (self.stop_turning().is_some(), self.unrest());
        if let Some(quiet) = self.quiet.filter(|_| turning || resting) {
            quiet(false);
        }
    }

    /// Show how things are, below all messages, until there is something else to show.
    /// The first part is the most important one: the last ones are left out if there
    /// is no room for them.
    pub fn rest(&mut self, color: &'static str, parts: Vec<String>) {
        if self.is_open {
            return;
        }
        let columns = (self.screen)().0;
        if self.status.as_ref().is_some_and(|s| (s.color, &s.parts, s.columns) == (color, &parts, columns)) {
            // Draws nothing, but drops the keys that were pressed meanwhile.
            return (self.write)("");
        }
        self.unrest();
        self.stop_turning();
        // A line that wraps could not be replaced.
        let room = columns.saturating_sub(3);
        let mut text = String::new();
        for part in &parts {
            let longer = if text.is_empty() { cut(&clean(part), room) } else { format!("{text} · {}", clean(part)) };
            if longer.chars().map(wide).sum::<usize>() > room {
                break;
            }
            text = longer;
        }
        let length = 2 + text.chars().map(wide).sum::<usize>();
        if let Some(quiet) = self.quiet {
            quiet(true);
        }
        let line = format!("{}\x1b[K\n{} {}\x1b[K\n\x1b[J", self.back(), self.paint(color, "●"), self.grey(&text));
        (self.write)(&line);
        (self.lines, self.drawn) = (2, None);
        self.status = Some(Status { color, parts, columns, length });
    }

    /// These lines were printed at the start: the account's, and all below it.
    pub fn begin_below(&mut self, lines: &[String]) {
        self.head = lines.first().map(|line| Head { line: line.clone(), below: Vec::new() });
        lines.iter().skip(1).for_each(|line| self.printed(line));
        self.told_low = self.storage().is_some_and(|(used, limit)| is_low(used, limit)); // that line says so
    }

    /// This was printed as well.
    pub fn printed(&mut self, text: &str) {
        if let Some(head) = &mut self.head {
            head.below.extend(text.split('\n').map(columns_of));
            if head.below.len() > HEAD_LINES {
                self.head = None;
            }
        }
    }

    /// Something else was printed, so it is no longer certain where the account's line is.
    pub fn lose_head(&mut self) {
        self.head = None;
    }

    /// Something was put in the trash on Drive.
    pub fn trashed(&mut self) {
        self.storage_changed = Some(Instant::now());
    }

    fn storage(&self) -> Option<(u64, u64)> {
        self.about.as_ref().and_then(|about| *about.storage.lock().unwrap())
    }

    /// What to say if little storage is left by now: once, until there is more again.
    pub fn storage_news(&mut self) -> Option<String> {
        let (used, limit) = self.storage()?;
        if !is_low(used, limit) {
            // Not again and again if it goes up and down a little.
            self.told_low &= limit - used < limit.div_ceil(100) * 6;
            return None;
        }
        if std::mem::replace(&mut self.told_low, true) {
            return None;
        }
        Some(self.yellow(&if used >= limit {
            "! Google storage is full, uploads will fail".into()
        } else {
            format!("! Google storage is almost full: {}", storage_left(used, limit)[0])
        }))
    }

    /// While there is nothing to do: ask how much storage is left if it is time, and
    /// show what is known now.
    pub fn follow_storage(&mut self, now: Instant) {
        self.check_storage(now, if self.storage_changed.is_some_and(|t| has_settled(now, t)) { STORAGE_AGE } else { STORAGE_IDLE });
        self.renew_head();
    }

    fn check_storage(&mut self, now: Instant, age: Duration) {
        if let Some(ask) = self.ask_storage.as_ref().filter(|_| now.saturating_duration_since(self.asked_storage) >= age) {
            self.asked_storage = now;
            self.storage_changed = self.storage_changed.filter(|t| !has_settled(now, *t));
            ask();
        }
    }

    /// Write the account's line again where it stands, if it has changed and is still on
    /// the screen.
    fn renew_head(&mut self) {
        let (Some(head), Some(about), Some(status), false) = (&mut self.head, &self.about, &self.status, self.is_open) else { return };
        let (columns, rows) = (self.screen)();
        let line = about.printed(columns.saturating_sub(LABEL + 3), self.color).swap_remove(0);
        // A line that wraps could not be replaced.
        if line == head.line || columns_of(&line) >= columns || columns_of(&head.line) > columns {
            return;
        }
        let height = |needs: usize| needs.saturating_sub(1) / columns + 1;
        let up = self.lines - 1 + height(status.length) + head.below.iter().map(|needs| height(*needs)).sum::<usize>() + 1;
        if up < rows {
            (self.write)(&format!("\x1b7\x1b[{up}A\r{line}\x1b[K\x1b8"));
            head.line = line;
        }
    }

    /// Is that line shown at the moment?
    pub fn is_resting(&self) -> bool {
        self.status.is_some()
    }

    /// From now on the line is one like any other. False if there was none.
    fn unrest(&mut self) -> bool {
        let Some(status) = self.status.take() else { return false };
        // In a window that became narrower, it takes more than one line.
        self.lines += status.length.saturating_sub(1) / (self.screen)().0.max(1);
        true
    }

    fn stop_turning(&mut self) -> Option<Waiting> {
        let waiting = self.waiting.take()?;
        let turned = waiting.turns.0.lock().unwrap().take();
        waiting.turns.1.notify_all();
        Some(Waiting { turns: Arc::new((Mutex::new(turned), Condvar::new())), ..waiting })
    }

    /// Is there a window that has to be closed first?
    pub fn is_open(&self) -> bool {
        self.is_open
    }

    pub fn green(&self, text: &str) -> String {
        self.paint(GREEN, text)
    }

    pub fn yellow(&self, text: &str) -> String {
        self.paint(YELLOW, text)
    }

    pub fn grey(&self, text: &str) -> String {
        self.paint(GREY, text)
    }

    /// "02:41  ✓ Uploaded a.txt"
    pub fn timed(&self, text: &str) -> String {
        format!("{}  {text}", self.grey(&chrono::Local::now().format("%H:%M").to_string()))
    }

    /// Keep to the time shown before, unless it has become clearly wrong.
    fn steady(&mut self, now: Instant, left: f64) -> f64 {
        if !left.is_finite() || left <= 0.0 {
            self.end = None;
            return left;
        }
        let shown = self.end.map(|end| end.saturating_duration_since(now).as_secs_f64());
        if let Some(shown) = shown.filter(|shown| (shown - left).abs() <= (left * 0.1).max(2.0)) {
            return shown.max(1.0);
        }
        self.end = now.checked_add(Duration::from_secs_f64(left.min(1e8)));
        left
    }

    /// Bring the numbers closer together if they are wider than the bar. They stay so,
    /// because a line that goes back and forth is hard to read.
    fn within(&mut self, line: String, width: usize) -> String {
        loop {
            let line = match self.tight {
                0 => line.clone(),
                1 => line.replace("   ·   ", "  ·  "),
                2 => line.replace("   ·   ", " · "),
                _ => line.replace("   ·   ", " · ").replace(" per second", "/s").replace("files and folders", "items"),
            };
            if self.tight >= 3 || line.chars().count() <= width {
                return line;
            }
            self.tight += 1;
        }
    }

    /// The lines to show, each with its color.
    fn render(&mut self, now: Instant, columns: usize, mood: Mood) -> Vec<(&'static str, String)> {
        let (done, total) = self.sums();
        let before = self.before.unwrap_or_default();
        // Large files count in part while they are on their way.
        // They are only complete once Google has confirmed them.
        let part: f64 = self.large.iter().map(|(_, f)| (f.done() as f64 / f.size as f64).min(0.99)).sum();
        let moving: u64 = self.large.iter().map(|(_, f)| f.done()).sum();
        let items = done.items() as f64 + part;
        let (speed, flow) = self.speed(now, items, [done.bytes + moving + mood.unanswered, mood.sent + mood.received]);
        let moved = [moving, mood.sent, mood.received];
        if moved != self.active.1 {
            self.active = (Some(now), moved);
        }

        // Many folders take as long as files, so they are counted too: the bar goes on
        // steadily while a tree of folders is created.
        let folders = total.files == 0;
        let both = !folders && total.folders >= 50;
        let title = match (self.up.total.items(), self.down.total.items()) {
            _ if folders => "Creating folders",
            (_, 0) => "↑ Uploading to Google Drive",
            (0, _) => "↓ Downloading from Google Drive",
            _ => "↕ Syncing with Google Drive",
        };
        // Only what is complete is counted. The bar moves on the way there, too.
        let (have, all, what) = if folders {
            (before.folders + done.folders, before.folders + total.folders, "folders")
        } else if both {
            (before.items() + done.items(), before.items() + total.items(), "files and folders")
        } else {
            (before.files + done.files, before.files + total.files, "files")
        };
        let what = if all == 1 { &what[..what.len() - 1] } else { what };
        let share = ((have as f64 + part) / all.max(1) as f64).clamp(0.0, 1.0);
        let width = bar_width(columns);
        let percent = format!("{}%", (share * 100.0 + 1e-9) as u32);
        let gap = width.saturating_sub(title.chars().count() + percent.len()).max(1);
        let mut lines = vec![
            (PLAIN, String::new()), // apart from what was printed before
            (BOLD, format!("{title}{}{percent}", " ".repeat(gap))),
            (GREEN, bar(share, width)),
            (PLAIN, String::new()),
        ];

        self.news = percent;

        let mut count = format!("{} of {} {what}", grouped(have), grouped(all));
        let line = self.line_speed(now, &mood);
        if let Some(speed) = speed {
            if speed >= 1.0 {
                count += &format!("   ·   {speed:.0} per second");
            }
            count += &line;
            // The rest may be few files, but large ones.
            let rest = total.bytes.saturating_sub(done.bytes + moving + mood.unanswered);
            let by_bytes = if rest > 0 { rest as f64 / flow } else { 0.0 };
            // Of large files, their number says nothing.
            let few = total.items() as f64 - items;
            let left = if rest as f64 > few * HEAVY { by_bytes } else { (few / speed).max(by_bytes) };
            let left = self.steady(now, left);
            lines.push((PLAIN, self.within(count, width)));
            if left.is_finite() && left > 0.0 {
                let mut text = format!("About {} left", time(left.ceil() as u64));
                self.news += &format!(" · {} left", time(left.ceil() as u64));
                if (60.0..86400.0).contains(&left) {
                    let end = chrono::Local::now() + chrono::Duration::seconds(left as i64);
                    text += &format!(", done around {}", end.format("%H:%M"));
                }
                lines.push((PLAIN, text));
            }
        } else {
            lines.push((PLAIN, self.within(count + &line, width)));
        }
        lines.push((PLAIN, String::new()));

        let room = (columns / 3).clamp(10, 36);
        for (_, file) in self.large.iter().take(SHOWN) {
            let share = file.done() as f64 / file.size as f64;
            lines.push((PLAIN, format!("{} {} {:>3.0}%  {}", fit(&file.name, room), bar(share, 14), (share * 100.0).floor(),
                                       of(file.done(), file.size))));
        }
        if self.large.len() > SHOWN {
            lines.push((PLAIN, format!("and {} more large files", self.large.len() - SHOWN)));
        }
        if !self.current.is_empty() {
            lines.push((GREY, format!("Now: {}", tail(&clean(&self.current), width.min(columns.saturating_sub(4)).saturating_sub(5)))));
        }
        let quiet = self.active.0.map_or(Duration::ZERO, |t| now.saturating_duration_since(t));
        if mood.refusing >= PATIENCE {
            lines.push((YELLOW, format!("Google accepts nothing at the moment, waiting for {} s", mood.refusing.as_secs())));
        } else if quiet >= QUIET {
            lines.push((YELLOW, format!("No answer for {} s, still trying", quiet.as_secs())));
        } else if mood.limited {
            lines.push((GREY, "Google is limiting the speed, this is normal".into()));
        }
        if let Some(trouble) = mood.trouble {
            lines.push((PLAIN, String::new()));
            lines.push((YELLOW, format!("! {trouble}, details at the end")));
        }
        // A line that wraps could not be drawn over.
        lines.into_iter().map(|(color, line)| {
            (color, if line.is_empty() { line } else { cut(&format!("  {line}"), columns.saturating_sub(1)) })
        }).collect()
    }

    /// "   ·   ↑ 1.2 MB/s": how much of the internet connection is in use.
    fn line_speed(&mut self, now: Instant, mood: &Mood) -> String {
        while self.traffic.len() > 1 && now - self.traffic[0].0 > TRAFFIC {
            self.traffic.pop_front();
        }
        self.traffic.push_back((now, mood.sent, mood.received));
        let (then, sent, received) = self.traffic[0];
        let seconds = (now - then).as_secs_f64();
        let mut text = String::new();
        for (arrow, side, bytes) in [('↑', &self.up, mood.sent.saturating_sub(sent)), ('↓', &self.down, mood.received.saturating_sub(received))] {
            if side.total.items() > 0 && seconds >= 2.0 {
                text += &format!("   ·   {arrow} {}", rate(bytes as f64 / seconds));
            }
        }
        text
    }

    /// Items and bytes per second, once there is enough to tell.
    fn speed(&mut self, now: Instant, items: f64, bytes: [u64; 2]) -> (Option<f64>, f64) {
        // Google lets the first files through faster than the rest. Soon leave them
        // out, or the end would seem nearer than it is.
        let span = self.since.map_or(WINDOW, |t| (now.saturating_duration_since(t) / 2).clamp(Duration::from_secs(5), WINDOW));
        while self.samples.len() > 1 && now - self.samples[0].0 > span {
            self.samples.pop_front();
        }
        if self.samples.back().is_none_or(|s| now - s.0 >= Duration::from_secs(1)) {
            self.samples.push_back((now, items, bytes));
        }
        let (then, items_then, bytes_then) = self.samples[0];
        let seconds = (now - then).as_secs_f64();
        if seconds < 3.0 {
            return (None, 0.0);
        }
        // A failed large file takes its part back.
        let bytes = bytes[0].saturating_sub(bytes_then[0]).max(bytes[1].saturating_sub(bytes_then[1]));
        (Some((items - items_then).max(0.0) / seconds), bytes as f64 / seconds)
    }
}

/// "1.2 MB/s"
fn rate(bytes: f64) -> String {
    if bytes < 95_000.0 { format!("{:.0} KB/s", bytes / 1e3) } else { format!("{:.1} MB/s", bytes / 1e6) }
}

fn bar_width(columns: usize) -> usize {
    columns.saturating_sub(5).clamp(10, if columns == 72 { 64 } else { 50 })
}

/// Leave out empty lines, and then the last ones, if there is no room.
fn shorten(lines: &mut Vec<(&'static str, String)>, rows: usize) {
    if lines.len() > rows {
        lines.retain(|(_, line)| !line.is_empty());
        lines.truncate(rows.max(1));
    }
}

/// "███░░░"
fn bar(share: f64, width: usize) -> String {
    let full = (share.clamp(0.0, 1.0) * width as f64) as usize;
    "█".repeat(full) + &"░".repeat(width - full)
}

fn capital(text: &str) -> String {
    let mut text = text.to_string();
    if let Some(first) = text.get_mut(..1) {
        first.make_ascii_uppercase();
    }
    text
}

pub fn grouped(n: usize) -> String {
    let digits = n.to_string();
    let mut text = String::with_capacity(digits.len() + digits.len() / 3);
    for (i, c) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i) % 3 == 0 {
            text.push(',');
        }
        text.push(c);
    }
    text
}

fn unit(bytes: u64) -> (f64, &'static str) {
    match bytes {
        0..1_000_000 => (1e3, "KB"),
        1_000_000..1_000_000_000 => (1e6, "MB"),
        _ => (1e9, "GB"),
    }
}

fn number(value: f64) -> String {
    if value < 10.0 && value > 0.0 { format!("{value:.1}") } else { format!("{value:.0}") }
}

/// "(39%) 5.9 GB of 15 GB left" and shorter ways to say it, for this many bytes used and
/// allowed. Counted like Google does: 1 GB is 1024 MB.
fn storage_left(used: u64, limit: u64) -> Vec<String> {
    if used >= limit {
        return vec!["storage full, uploads will fail".into(), "storage full".into()];
    }
    let size = |bytes: u64| {
        let (mut value, mut names) = (bytes as f64 / 1048576.0, ["MB", "GB", "TB"].into_iter());
        let mut name = names.next().unwrap();
        while value >= 1023.95 {
            let Some(next) = names.next() else { break };
            (value, name) = (value / 1024.0, next);
        }
        let text = format!("{value:.1}");
        format!("{} {name}", text.strip_suffix(".0").unwrap_or(&text))
    };
    let percent = (limit - used) as f64 / limit as f64 * 100.0;
    let (percent, left) = (if percent < 1.0 { "<1%".into() } else { format!("{:.0}%", percent.floor()) }, size(limit - used));
    vec![format!("({percent}) {left} of {} left", size(limit)), format!("({percent}) {left} left"), format!("{percent} left")]
}

/// "48 MB"
fn size(bytes: u64) -> String {
    let (per, name) = unit(bytes);
    format!("{} {name}", number((bytes as f64 / per).max(0.1)))
}

/// "66 of 120 MB"
fn of(done: u64, total: u64) -> String {
    let (per, name) = unit(total);
    format!("{} of {} {name}", number(done as f64 / per), number(total as f64 / per))
}

pub fn time(seconds: u64) -> String {
    match seconds {
        0..60 => format!("{} s", seconds.max(1)),
        60..3600 => format!("{} min", (seconds + 30) / 60),
        _ => format!("{} h {} min", seconds / 3600, seconds % 3600 / 60),
    }
}

/// File names may hold anything, even codes that control the terminal.
pub fn clean(name: &str) -> String {
    name.chars().map(|c| if c.is_control() { '?' } else { c }).collect()
}

/// Columns that a character may take. Too many does no harm.
fn wide(c: char) -> usize {
    if c.is_ascii() || matches!(c, '█' | '░' | '·' | '…' | '↑' | '↓' | '↕' | '●') { 1 } else { 2 }
}

pub fn cut(text: &str, columns: usize) -> String {
    let mut used = 0;
    text.chars().take_while(|c| { used += wide(*c); used <= columns }).collect()
}

/// The end of a path, which says more than its beginning.
fn tail(path: &str, columns: usize) -> String {
    if path.chars().map(wide).sum::<usize>() <= columns {
        return path.to_string();
    }
    let mut used = 1;
    let kept = path.char_indices().rev().take_while(|(_, c)| { used += wide(*c); used <= columns }).last();
    kept.map_or(String::new(), |(at, _)| format!("…{}", &path[at..]))
}

/// Exactly this many columns wide.
fn fit(name: &str, columns: usize) -> String {
    let length = |s: &str| s.chars().map(wide).sum::<usize>();
    let mut text = if length(name) > columns { cut(name, columns - 1) + "…" } else { name.to_string() };
    text.extend(std::iter::repeat_n(' ', columns - length(&text)));
    text
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;
    use std::rc::Rc;

    fn progress() -> Progress {
        Progress::new(Box::new(|_| ()), Box::new(|| (100, 30)))
    }
    fn files(files: usize) -> Tally {
        Tally { files, ..Tally::default() }
    }
    fn text(lines: Vec<(&'static str, String)>) -> String {
        lines.into_iter().map(|(_, line)| line + "\n").collect()
    }
    fn after(seconds: u64) -> Instant {
        Instant::now() + Duration::from_secs(seconds)
    }

    #[test]
    fn the_numbers_are_no_wider_than_the_bar() {
        let mut p = Progress::new(Box::new(|_| {}), Box::new(|| (100, 30)));
        let mut line = |files: &str, speed: &str| p.within(format!("{files} files and folders   ·   {speed} per second   ·   ↑ 0.2 MB/s"), 64);
        assert_eq!(line("41 of 746", "9"), "41 of 746 files and folders   ·   9 per second   ·   ↑ 0.2 MB/s");
        assert_eq!(line("410 of 746", "16"), "410 of 746 files and folders  ·  16 per second  ·  ↑ 0.2 MB/s");
        assert_eq!(line("1,177 of 1,585", "6"), "1,177 of 1,585 files and folders  ·  6 per second  ·  ↑ 0.2 MB/s");
        assert_eq!(line("41 of 746", "9"), "41 of 746 files and folders  ·  9 per second  ·  ↑ 0.2 MB/s", "it does not go back");
        assert_eq!(line("1,177 of 1,585", "16"), "1,177 of 1,585 files and folders · 16 per second · ↑ 0.2 MB/s");
        assert_eq!(line("101,177 of 101,585", "16"), "101,177 of 101,585 items · 16/s · ↑ 0.2 MB/s");
    }

    #[test]
    fn the_direction_is_shown_unless_it_is_both() {
        let shown = |direction, deletions| About { direction, deletions, ..About::default() }.lines(50).split_off(3)
            .into_iter().map(|(label, text)| format!("{label}: {text}")).collect::<Vec<_>>().join("; ");
        assert_eq!(shown(Direction::Both, true), "Deletions: synced both ways");
        assert_eq!(shown(Direction::Both, false), "Deletions: not synced");
        assert_eq!(shown(Direction::Upload, true), "Direction: upload only, local files are never changed; Deletions: synced to Drive");
        assert_eq!(shown(Direction::Download, true), "Direction: download only, Drive is never changed; Deletions: synced from Drive");
        assert_eq!(shown(Direction::Download, false), "Direction: download only, Drive is never changed; Deletions: not synced");
    }

    #[test]
    fn the_storage_is_counted_like_google_does() {
        const GB: u64 = 1 << 30;
        assert_eq!(storage_left(9_720_000_000, 15 * GB), ["(39%) 5.9 GB of 15 GB left", "(39%) 5.9 GB left", "39% left"]);
        assert_eq!(storage_left(300 * GB, 2048 * GB)[0], "(85%) 1.7 TB of 2 TB left");
        assert_eq!(storage_left(15 * GB - GB / 20, 15 * GB)[0], "(<1%) 51.2 MB of 15 GB left");
        assert_eq!(storage_left(0, 15 * GB)[0], "(100%) 15 GB of 15 GB left");
        assert_eq!(storage_left(16 * GB, 15 * GB), ["storage full, uploads will fail", "storage full"]);
        assert_eq!(storage_left(0, 0)[1], "storage full");
    }

    #[test]
    fn the_storage_is_asked_for_once_a_minute_while_the_window_is_open() {
        let mut p = progress();
        p.expect(files(500), Tally::default(), Tally::default());
        let about = About { account: "me@example.com".into(), ..About::default() };
        let (text, asked) = (about.storage.clone(), Rc::new(Cell::new(0)));
        let count = asked.clone();
        p.about = Some(about);
        p.ask_storage = Some(Box::new(move || count.set(count.get() + 1)));
        assert!(!p.full(Instant::now(), 100, 30, Mood::default()).contains("left"), "not known yet");
        assert_eq!(asked.get(), 0);
        *text.lock().unwrap() = Some((1 << 30, 15 << 30));
        for seconds in [61, 62, 100, 122] {
            assert!(p.full(after(seconds), 100, 30, Mood::default()).contains("  Signed in as  me@example.com · (93%) 14 GB of 15 GB left\x1b[K"));
        }
        assert_eq!(asked.get(), 2);
        for (length, left) in [(22, " · (93%) 14 GB of 15 GB left"), (23, " · (93%) 14 GB left"), (31, " · (93%) 14 GB left"),
                               (32, " · 93% left"), (39, " · 93% left"), (40, "")] {
            let long = format!("{}@example.com", "a".repeat(length - 12));
            p.about.as_mut().unwrap().account = long.clone();
            let shown = p.full(after(123), 100, 30, Mood::default());
            assert!(shown.contains(&format!("  Signed in as  {long}{left}\x1b[K")), "{length}: {shown}");
        }
    }

    #[test]
    fn little_storage_is_yellow_and_told_once() {
        const MB: u64 = 1 << 20;
        let (all, log) = (15 * 1024 * MB, Rc::new(RefCell::new(String::new())));
        let out = log.clone();
        let mut p = Progress::new(Box::new(move |t| *out.borrow_mut() += t), Box::new(|| (80, 30)));
        p.color = true;
        let about = About { account: "me@example.com".into(), ..About::default() };
        let storage = about.storage.clone();
        let left = |bytes: u64| *storage.lock().unwrap() = Some((all - bytes, all));
        left(769 * MB);
        assert!(!about.printed(usize::MAX, true)[0].contains('\x1b'), "5% is enough");
        let mut head = about.printed(usize::MAX, true);
        head.push(String::new());
        p.about = Some(about);
        p.begin_below(&head);
        assert_eq!(p.storage_news(), None);
        left(600 * MB);
        let yellow = "  Signed in as  me@example.com · \x1b[33m(3%) 600 MB of 15 GB left\x1b[0m";
        assert_eq!(p.storage_news().unwrap(), "\x1b[33m! Google storage is almost full: (3%) 600 MB of 15 GB left\x1b[0m");
        p.rest(GREEN, vec!["Monitoring".into()]);
        p.follow_storage(Instant::now());
        assert!(log.borrow().contains(&format!("\r{yellow}\x1b[K")), "{:?}", log.borrow());
        // Once, however it goes on, until there is clearly more.
        for bytes in [500, 0, 780, 700] {
            left(bytes * MB);
            assert_eq!(p.storage_news(), None);
        }
        left(2000 * MB);
        assert_eq!(p.storage_news(), None);
        left(0);
        assert_eq!(p.storage_news().unwrap(), "\x1b[33m! Google storage is full, uploads will fail\x1b[0m");
        // The address keeps its color in the window, and so does all without colors.
        left(600 * MB);
        p.expect(files(500), Tally::default(), Tally::default());
        let shown = p.full(Instant::now(), 80, 30, Mood::default());
        assert!(shown.contains(&format!("me@example.com · \x1b[33m(3%) 600 MB of 15 GB left\x1b[0m\x1b[{GREY}m\x1b[0m")), "{shown:?}");
        p.color = false;
        assert!(!p.full(Instant::now(), 80, 30, Mood::default()).contains("\x1b[33m"));
        // What the line at the start says already is not told again.
        p.begin_below(&head);
        assert_eq!(p.storage_news(), None);
    }

    #[test]
    fn the_account_line_is_kept_up_to_date() {
        // A small terminal: what each row shows, and where the cursor is.
        fn show(text: &str, rows: usize) -> Vec<String> {
            let (mut screen, mut row, mut column, mut kept) = (vec![String::new(); rows], 0usize, 0usize, (0, 0));
            let mut chars = text.chars().peekable();
            while let Some(c) = chars.next() {
                match c {
                    '\r' => column = 0,
                    '\n' => {
                        (row, column) = (row + 1, 0);
                        if row == rows {
                            screen.remove(0);
                            screen.push(String::new());
                            row -= 1;
                        }
                    }
                    '\x1b' => match chars.next().unwrap() {
                        '7' => kept = (row, column),
                        '8' => (row, column) = kept,
                        _ => {
                            let mut n = String::new();
                            while let Some(d) = chars.next_if(char::is_ascii_digit) {
                                n.push(d);
                            }
                            match chars.next().unwrap() {
                                'A' => row = row.saturating_sub(n.parse().unwrap()),
                                'K' => screen[row] = screen[row].chars().take(column).collect(),
                                'J' => {
                                    screen[row] = screen[row].chars().take(column).collect();
                                    screen[row + 1..].fill(String::new());
                                }
                                other => panic!("{other}"),
                            }
                        }
                    },
                    c => {
                        let mut line: Vec<char> = screen[row].chars().collect();
                        line.resize(line.len().max(column + 1), ' ');
                        line[column] = c;
                        (screen[row], column) = (line.into_iter().collect(), column + 1);
                    }
                }
            }
            screen
        }
        let log = Rc::new(RefCell::new(String::new()));
        let out = log.clone();
        let mut p = Progress::new(Box::new(move |t| *out.borrow_mut() += t), Box::new(|| (80, 12)));
        let about = About { account: "me@example.com".into(), local: "~/a".into(), remote: "Photos".into(), ..About::default() };
        let (storage, asked) = (about.storage.clone(), Rc::new(Cell::new(0)));
        let (count, gb) = (asked.clone(), 1u64 << 30);
        *storage.lock().unwrap() = Some((5 * gb, 15 * gb));
        let mut head: Vec<String> = about.lines(usize::MAX).into_iter().map(|(label, text)| format!("  {label:<LABEL$}{text}")).collect();
        head.push(String::new());
        *log.borrow_mut() += &(head.join("\n") + "\n");
        p.begin_below(&head);
        p.about = Some(about);
        p.ask_storage = Some(Box::new(move || count.set(count.get() + 1)));
        let rest = |p: &mut Progress, seconds| {
            p.rest(GREEN, vec!["Monitoring".into()]);
            p.follow_storage(after(seconds));
        };
        let say = |p: &mut Progress, text: &str| {
            assert!(p.hide().is_empty());
            *log.borrow_mut() += &format!("{text}\n");
            p.printed(text);
        };
        rest(&mut p, 0);
        let before = show(&log.borrow(), 12);
        assert_eq!(before[0], "  Signed in as  me@example.com · (66%) 10 GB of 15 GB left");
        assert_eq!((before[6].as_str(), asked.get()), ("● Monitoring", 0));
        // Nothing is asked for an hour, unless something was uploaded or deleted.
        rest(&mut p, 3500);
        assert_eq!(asked.get(), 0);
        rest(&mut p, 3601);
        assert_eq!(asked.get(), 1);
        p.done(true, false, "a", 5);
        rest(&mut p, 3650);
        assert_eq!(asked.get(), 1, "at most once a minute");
        for seconds in [3662, 3800] {
            rest(&mut p, seconds);
            assert_eq!(asked.get(), 2);
        }
        p.trashed();
        rest(&mut p, 3900);
        p.done(false, false, "a", 5);
        rest(&mut p, 4000);
        assert_eq!(asked.get(), 3, "a download takes no storage");
        // Not before Google has counted it.
        p.storage_changed = Some(after(4100));
        rest(&mut p, 4115);
        assert_eq!(asked.get(), 3);
        rest(&mut p, 4121);
        assert_eq!(asked.get(), 4);
        // The answer changes that line, and nothing else.
        *storage.lock().unwrap() = Some((12 * gb, 15 * gb));
        rest(&mut p, 4131);
        let now = show(&log.borrow(), 12);
        assert_eq!(now[0], "  Signed in as  me@example.com · (20%) 3 GB of 15 GB left");
        assert_eq!(now[1..], before[1..]);
        let length = log.borrow().len();
        rest(&mut p, 4132);
        assert_eq!(log.borrow().len(), length, "drawn only when it is new");
        // Below messages with colors and several lines, and only while it is on the screen.
        say(&mut p, "\x1b[32m✓ Uploaded a\x1b[0m\n    b");
        *storage.lock().unwrap() = Some((15 * gb, 15 * gb));
        rest(&mut p, 4133);
        // The colors are nothing that the small terminal knows.
        let text = log.borrow().replace("\x1b[32m", "").replace("\x1b[0m", "");
        let now = show(&text, 12);
        assert_eq!((now[0].as_str(), now[5].as_str(), now[6].as_str(), now[8].as_str()),
                   ("  Signed in as  me@example.com · storage full, uploads will fail", "✓ Uploaded a", "    b", "● Monitoring"));
        (0..3).for_each(|_| say(&mut p, "more"));
        rest(&mut p, 4134);
        let length = log.borrow().len();
        *storage.lock().unwrap() = Some((0, 15 * gb));
        rest(&mut p, 4135);
        assert_eq!(log.borrow().len(), length, "it is no longer there");
        p.printed(&"x\n".repeat(HEAD_LINES));
        assert!(p.head.is_none());
    }

    #[test]
    fn numbers_are_readable() {
        assert_eq!([0, 999, 1000, 43240, 1234567].map(grouped), ["0", "999", "1,000", "43,240", "1,234,567"]);
        assert_eq!([0.0, 9_400.0, 120_000.0, 25e6].map(rate), ["0 KB/s", "9 KB/s", "0.1 MB/s", "25.0 MB/s"]);
        assert_eq!(of(66_000_000, 120_000_000), "66 of 120 MB");
        assert_eq!([0, 59, 90, 4800].map(time), ["1 s", "59 s", "2 min", "1 h 20 min"]);
        assert_eq!(bar(0.5, 4), "██░░");
        assert_eq!(fit("long-name.txt", 6), "long-…");
        assert_eq!(tail("node_modules/a/b.js", 7), "…a/b.js");
        assert_eq!(tail("b.js", 7), "b.js");
        assert_eq!(clean("a\x1b[2Jb"), "a?[2Jb");
    }

    #[test]
    fn a_restart_goes_on_where_it_was() {
        let mut p = progress();
        p.expect(files(3000), Tally::default(), files(1000));
        for _ in 0..1000 {
            p.done(true, false, "x", 10);
        }
        let shown = text(p.render(after(0), 100, Mood::default()));
        assert!(shown.starts_with("\n  ↑ Uploading") && shown.contains("50%") && shown.contains("2,000 of 4,000 files"), "{shown}");
        // The next look finds the same, with 1,000 of them now in sync.
        p.expect(files(2000), Tally::default(), files(2000));
        assert_eq!(text(p.render(after(0), 100, Mood::default())), shown);
        // A few files in a large folder are counted by themselves.
        let mut p = progress();
        p.expect(files(20), Tally::default(), files(40_000));
        assert!(text(p.render(after(0), 100, Mood::default())).contains("0 of 20 files"));
    }

    #[test]
    fn shows_speed_time_left_and_large_files() {
        let mut p = progress();
        p.expect(files(1000), Tally::default(), Tally::default());
        p.render(after(0), 100, Mood::default());
        for _ in 0..100 {
            p.done(true, false, "x", 1000);
        }
        carry(p.start("big", "films/big.mp4", 80_000_000));
        moved(40_000_000);
        carry(None);
        assert!(p.start("small", "docs/small.txt", 10).is_none());
        let shown = text(p.render(after(10), 100, Mood { limited: true, ..Mood::default() }));
        for part in ["↑ Uploading to Google Drive", "10%", "100 of 1,000 files  ·  10 per second", "About 2 min left, done around ",
                     "big.mp4 ", "50%  40 of 80 MB", "Now: docs/small.txt", "Google is limiting the speed, this is normal"] {
            assert!(shown.contains(part), "{part} is not in {shown}");
        }
        let shown = text(p.render(after(11), 100, Mood { limited: true, refusing: Duration::from_millis(7100), ..Mood::default() }));
        assert!(shown.contains("Google accepts nothing at the moment, waiting for 7 s"), "{shown}");
        let shown = text(p.render(after(41), 100, Mood::default()));
        assert!(shown.contains("No answer for ") && shown.contains("still trying"), "{shown}");
        for columns in 0..100 {
            assert!(p.render(after(42), columns, Mood::default()).iter().all(|(_, l)| l.chars().count() < columns.max(1)));
        }
    }

    #[test]
    fn shows_the_speed_of_the_connection() {
        let mut p = progress();
        p.expect(files(1000), files(1), Tally::default());
        p.render(after(0), 100, Mood::default());
        p.render(after(4), 100, Mood { sent: 8_000_000, received: 40_000, ..Mood::default() });
        let shown = text(p.render(after(5), 100, Mood { sent: 10_000_000, received: 50_000, ..Mood::default() }));
        assert!(shown.contains("·   ↑ 2.0 MB/s   ·   ↓ 10 KB/s"), "{shown}");
    }

    #[test]
    fn a_slow_connection_is_not_silence() {
        let mut p = progress();
        p.expect(Tally { files: 100, folders: 0, bytes: 400_000_000 }, Tally::default(), Tally::default());
        p.render(after(0), 100, Mood::default());
        (0..50).for_each(|_| p.done(true, false, "x", 1000)); // small ones go first
        let mut shown = String::new();
        for second in 1..=60 {
            let sent = second * 1_000_000;
            shown = text(p.render(after(second), 100, Mood { sent, unanswered: sent, ..Mood::default() }));
            assert!(!shown.contains("No answer"), "{shown}");
        }
        assert!(shown.contains("↑ 1.0 MB/s") && shown.contains("About 6 min left"), "340 MB at 1 MB/s: {shown}");
        // They are confirmed all at once, which does not make the line faster.
        (0..15).for_each(|_| p.done(true, false, "x", 4_000_000));
        let shown = text(p.render(after(61), 100, Mood { sent: 61_000_000, unanswered: 1_000_000, ..Mood::default() }));
        assert!(shown.contains("About 6 min left"), "{shown}");
        carry(p.start("big", "big.mp4", 80_000_000));
        moving(80_000_000);
        carry(None);
        let shown = text(p.render(after(62), 100, Mood { sent: 61_000_000, unanswered: 1_000_000, ..Mood::default() }));
        assert!(shown.contains("65 of 100 files") && shown.contains("80 of 80 MB"), "sent, but not confirmed: {shown}");
        p.end("big");
        p.render(after(60), 100, Mood { sent: 60_000_000, unanswered: 60_000_000, ..Mood::default() });
        // Now nothing moves any more.
        let shown = text(p.render(after(85), 100, Mood { sent: 60_000_000, unanswered: 60_000_000, ..Mood::default() }));
        assert!(shown.contains("No answer for 25 s"), "{shown}");
    }

    #[test]
    fn only_complete_files_are_counted() {
        // Complete, all, percent sent of each large file, and what to show.
        for (complete, all, large, percent, count) in [
            (0, 10, vec![17; 8], "13%", "0 of 10 files"), (0, 10, vec![50; 8], "40%", "0 of 10 files"),
            (0, 10, vec![100; 8], "79%", "0 of 10 files"), (0, 2, vec![60; 2], "60%", "0 of 2 files"),
            (3, 5, vec![60; 2], "84%", "3 of 5 files"), (5, 1000, vec![50; 8], "0%", "5 of 1,000 files"),
            (0, 1, vec![67], "67%", "0 of 1 file"), (0, 1, vec![100], "99%", "0 of 1 file"), (1, 1, vec![], "100%", "1 of 1 file"),
        ] {
            let mut p = progress();
            p.expect(files(all), Tally::default(), Tally::default());
            (0..complete).for_each(|_| p.done(true, false, "x", 10));
            for (i, sent) in large.iter().enumerate() {
                carry(p.start(&format!("{i}"), &format!("{i}.bin"), 20_000_000));
                moved(sent * 200_000);
            }
            carry(None);
            let shown = text(p.render(after(1), 100, Mood::default()));
            let lines: Vec<&str> = shown.lines().map(str::trim).collect();
            assert!(lines[1].ends_with(&format!(" {percent}")) && lines.contains(&count), "{percent} {count}: {shown}");
            assert!(!shown.contains("Now:"), "it has a line of its own: {shown}");
        }
        // Folders are counted the same way, and a small file is still named.
        let mut p = progress();
        p.expect(Tally { files: 100, folders: 60, bytes: 0 }, Tally::default(), Tally::default());
        (0..60).for_each(|_| p.done(true, true, "d", 0));
        for i in 0..4 {
            carry(p.start(&format!("{i}"), "big.bin", 20_000_000));
            moved(10_000_000);
        }
        carry(None);
        p.start("s", "docs/small.txt", 10);
        let shown = text(p.render(after(1), 100, Mood::default()));
        assert!(shown.contains("60 of 160 files and folders") && shown.contains("38%") && shown.contains("Now: docs/small.txt"), "{shown}");
        let mut p = progress();
        p.expect(Tally { files: 0, folders: 1, bytes: 0 }, Tally::default(), Tally::default());
        assert!(text(p.render(after(0), 100, Mood::default())).contains("0 of 1 folder\n"));
    }

    #[test]
    fn a_long_transfer_opens_a_window_and_keeps_messages() {
        let (log, screen) = (std::rc::Rc::new(RefCell::new(String::new())), std::rc::Rc::new(std::cell::Cell::new((100, 30))));
        let (a, b, c) = (log.clone(), log.clone(), screen.clone());
        let mut p = Progress::new(Box::new(move |t| *a.borrow_mut() += t), Box::new(move || c.get()));
        p.window = Some(Box::new(move |open| *b.borrow_mut() += if open { "<open>" } else { "<close>" }));
        p.expect(files(50), Tally::default(), Tally::default());
        p.draw(Mood::default);
        assert!(!log.borrow().contains("<open>") && !p.hold("shown at once"));
        p.expect(files(500), Tally::default(), Tally::default());
        p.start("k", &"long/".repeat(40), 1);
        for size in [(100, 30), (72, 24), (40, 10), (20, 3), (1, 1)] {
            screen.set(size);
            (p.drawn, *log.borrow_mut()) = (None, String::new());
            p.draw(Mood::default);
            let shown = log.borrow().replace("<open>", "");
            let shown = &shown[shown.find("\x1b[H").unwrap() + 3..];
            let rows: Vec<String> = shown.split("\r\n").map(|l| l.replace("\x1b[K", "")).collect();
            assert_eq!(rows.len(), size.1);
            assert!(rows.iter().all(|r| r.chars().count() < size.0.max(2)), "{size:?} {rows:?}");
            if size.0 >= 72 {
                let end = |part: &str| rows.iter().find(|r| r.contains(part)).unwrap().chars().count();
                assert_eq!(end("Now: …"), end("░"), "ends where the bar does");
                assert!(rows.iter().any(|r| r.contains("0 of 500 files")) && rows.iter().any(|r| r.ends_with("Press Ctrl+C to stop")));
                assert!(rows[0].is_empty() && rows[size.1 - 1].is_empty(), "in the middle");
            }
        }
        assert!(p.hold("for later"));
        assert_eq!(p.hide(), ["for later"]);
        assert!(log.borrow().ends_with("<close>"));
        assert!(p.hide().is_empty() && !log.borrow().ends_with("<close><close>"));
    }

    #[test]
    fn the_title_tells_the_news() {
        let log = std::rc::Rc::new(RefCell::new(String::new()));
        let a = log.clone();
        let mut p = Progress::new(Box::new(move |t| *a.borrow_mut() += t), Box::new(|| (100, 30)));
        p.window = Some(Box::new(|_| ()));
        p.expect(files(500), Tally::default(), Tally::default());
        for _ in 0..2 {
            p.drawn = None;
            p.draw(|| Mood { trouble: Some("2 files could not be uploaded".into()), ..Mood::default() });
        }
        assert_eq!(log.borrow().matches("\x1b]0;0%\x07").count(), 1, "only when it changes");
        assert!(log.borrow().contains("! 2 files could not be uploaded, details at the end"));
        let start = Instant::now();
        p.render(start, 72, Mood::default());
        (0..100).for_each(|_| p.done(true, false, "x", 10));
        p.render(start + Duration::from_secs(10), 72, Mood::default());
        assert!(["20% · 40 s left", "20% · 41 s left"].contains(&p.news.as_str()), "{}", p.news);
    }

    #[test]
    fn the_window_says_whose_files_and_where() {
        let mut p = progress();
        p.expect(files(500), Tally::default(), Tally::default());
        let path = Arc::new(OnceLock::new());
        p.about = Some(About { account: "me@example.com".into(), local: "~/a\x1b[2J".into(), remote: "Photos".into(), path: path.clone(), direction: Direction::Both, deletions: true, ..About::default() });
        let mut shown = |columns, rows| p.full(Instant::now(), columns, rows, Mood::default());
        let text = shown(100, 30);
        for part in ["  Signed in as  me@example.com\x1b[K", "  Local folder  ~/a?[2J\x1b[K", "  Drive folder  Photos\x1b[K", "  Deletions     synced both ways\x1b[K"] {
            assert!(text.contains(part), "{part} is not in {text:?}");
        }
        assert!(text.find("Drive folder  Photos") < text.find("Uploading"));
        path.set(format!("My Drive/{}Photos", "long/".repeat(30))).unwrap();
        let text = shown(100, 30);
        let line = text.split("\r\n").map(|l| l.replace("\x1b[K", "")).find(|l| l.contains("Drive folder  …")).unwrap();
        assert!(line.ends_with("/Photos"));
        assert_eq!(line.trim_start().chars().count(), 64, "ends where the bar does");
        assert!(!shown(100, 10).contains("Signed in") && shown(100, 10).contains("0 of 500 files"), "the first to go");
        for columns in 1..100 {
            assert!(shown(columns, 30).split("\r\n").all(|l| l.replace("\x1b[H", "").replace("\x1b[K", "").split('\x07').next_back().unwrap().chars().count() < columns.max(2)));
        }
    }

    #[test]
    fn a_sign_turns_until_the_line_is_gone() {
        static DRAWN: Mutex<String> = Mutex::new(String::new());
        let log = std::rc::Rc::new(RefCell::new(String::new()));
        let a = log.clone();
        let mut p = Progress::new(Box::new(move |t| *a.borrow_mut() += t), Box::new(|| (30, 30)));
        p.turn = Some(|t| *DRAWN.lock().unwrap() += t);
        p.meanwhile("Moving a very long name to the Drive trash", true);
        let line = log.borrow().clone();
        assert_eq!((&line[5..9], line.split("\x1b").next().unwrap().chars().count()), ("  | ", 29), "{line:?}");
        std::thread::sleep(TURN * 5);
        p.meanwhile("Moving a very long name to the Drive trash", true);
        assert_eq!(*log.borrow(), line, "the same line is not drawn again");
        let _ = p.hide();
        let drawn = DRAWN.lock().unwrap().clone();
        assert!(drawn.starts_with("\x1b[1A\x1b[8G/\r\n\x1b[1A\x1b[8G-\r\n"), "{drawn:?}");
        std::thread::sleep(TURN * 3);
        assert_eq!(*DRAWN.lock().unwrap(), drawn, "nothing is drawn afterwards");
    }

    #[test]
    fn the_last_line_tells_how_things_are() {
        let (log, columns) = (std::rc::Rc::new(RefCell::new(String::new())), std::rc::Rc::new(std::cell::Cell::new(60)));
        let (a, b) = (log.clone(), columns.clone());
        let mut p = Progress::new(Box::new(move |t| *a.borrow_mut() += t), Box::new(move || (b.get(), 30)));
        let drawn = || std::mem::take(&mut *log.borrow_mut());
        let parts = || ["Monitoring", "2 files, 1 folder in sync", "Ctrl+C to stop"].map(String::from).to_vec();
        p.rest(GREEN, parts());
        assert_eq!(drawn(), "\x1b[K\n● Monitoring · 2 files, 1 folder in sync · Ctrl+C to stop\x1b[K\n\x1b[J");
        p.rest(GREEN, parts());
        assert_eq!(drawn(), "", "drawn only when something is new");
        // A message takes its place, and it is drawn again below that.
        assert!(p.is_resting() && p.hide().is_empty() && !p.is_resting());
        assert_eq!(drawn(), "\r\x1b[2A\x1b[J");
        p.rest(GREEN, parts());
        drawn();
        // The terminal has broken the line in two, and there is less room.
        columns.set(42);
        p.rest(GREEN, parts());
        assert_eq!(drawn(), "\r\x1b[3A\x1b[K\n● Monitoring · 2 files, 1 folder in sync\x1b[K\n\x1b[J");
        columns.set(9);
        p.rest(GREEN, parts());
        assert!(drawn().contains("● Monito\x1b[K"));
        columns.set(60);
        p.rest(GREEN, parts());
        drawn();
        // Something that takes a while, and transfers, are shown instead of it.
        p.meanwhile("Checking", false);
        assert!(!p.is_resting() && drawn().starts_with("\r\x1b[2A| Checking"));
        p.rest(YELLOW, parts());
        assert!(drawn().starts_with("\r\x1b[1A\x1b[K\n● "));
        p.expect(files(50), Tally::default(), Tally::default());
        p.draw(Mood::default);
        assert!(!p.is_resting() && drawn().starts_with("\r\x1b[2A"));
        for columns_now in 0..8 {
            columns.set(columns_now);
            p.rest(GREEN, parts());
        }
    }

    #[test]
    fn the_time_left_is_steady() {
        // A quick start, then 12 files per second, now a little more, now less.
        let (mut p, start) = (progress(), Instant::now());
        p.expect(files(12_000), Tally::default(), Tally::default());
        let (mut ends, mut sent) = (Vec::new(), 0.0);
        for second in 0..600_u64 {
            sent += if second < 15 { 40.0 } else { 12.0 + 4.0 * (second as f64 / 7.0).sin() };
            while (p.up.done.files as f64) < sent {
                p.done(true, false, "x", 10);
            }
            let now = start + Duration::from_secs(second);
            p.render(now, 100, Mood::default());
            if let Some(end) = p.end.filter(|_| second >= 40) {
                ends.push((end - start).as_secs_f64());
            }
        }
        let right = 15.0 + (12_000.0 - 600.0) / 12.0;
        assert!(ends.iter().all(|end| (end - right).abs() < right * 0.2), "{right} {ends:?}");
        ends.dedup_by(|a, b| (*a - *b).abs() < 1.0);
        assert!(ends.len() <= 8, "changed {} times: {ends:?}", ends.len());
    }

    #[test]
    fn many_folders_are_counted_with_the_files() {
        let mut p = progress();
        p.expect(Tally { files: 500, folders: 100, bytes: 0 }, Tally::default(), Tally::default());
        for i in 0..150 {
            p.done(true, i % 5 == 0, "d", 0);
        }
        let shown = text(p.render(after(0), 100, Mood::default()));
        assert!(shown.contains("↑ Uploading to Google Drive") && shown.contains("25%") && shown.contains("150 of 600 files and folders"), "{shown}");
        assert!(!shown.contains("Step"), "{shown}");
        for i in 0..450 {
            p.done(true, i % 45 < 7, "d", 0);
        }
        assert!(text(p.render(after(0), 100, Mood::default())).contains("600 of 600 files and folders"));
        // A few folders are not worth a word, and without files there is nothing else.
        for (files, folders, right) in [(500, 49, "0 of 500 files"), (0, 60, "0 of 60 folders")] {
            let mut p = progress();
            p.expect(Tally { files, folders, bytes: 0 }, Tally::default(), Tally::default());
            let shown = text(p.render(after(0), 100, Mood::default()));
            assert!(shown.lines().any(|l| l.trim() == right), "{shown}");
        }
    }

    #[test]
    fn the_end_is_clear() {
        let mut p = progress();
        for _ in 0..7 {
            p.done(true, false, "a", 10);
        }
        assert_eq!(p.finish(true, 0).unwrap(), "✓ All done. 7 files uploaded in 1 s (0.1 KB)");
        assert_eq!(p.finish(true, 0), None);
        for _ in 0..7 {
            p.done(true, false, "a", 10);
        }
        p.done(false, false, "b", 10);
        assert_eq!(p.finish(false, 2).unwrap(), "✓ 7 files uploaded, 1 file downloaded in 1 s (0.1 KB)\n  2 items still need attention (listed before)");
        for _ in 0..7 {
            p.done(true, false, "a", 7_000_000);
        }
        assert_eq!(p.finish(false, 0).unwrap(), "✓ 7 files uploaded in 1 s (49 MB)");
        let list = [("a\x1b[2J.txt".to_string(), "denied".to_string()), ("b".to_string(), "changed".to_string())];
        assert_eq!(p.problems("2 files could not be uploaded", &list), "! 2 files could not be uploaded:\n    a?[2J.txt: denied\n    b: changed");
        p.done(true, false, "docs/a.txt", 10);
        p.done(true, true, "new", 0);
        assert_eq!(p.finish(true, 0).unwrap(), "✓ Uploaded docs/a.txt, new/");
    }
}
