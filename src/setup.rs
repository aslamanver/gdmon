//! `--setup`: ask for the settings of a new folder one by one, or show those of a folder
//! that has a .drive file, to change any of them. They are in .drive and .driveignore.

use crate::accounts::same;
use crate::config::{self, Config, Deletions, Direction, FILE};
use crate::drive::{path_of, Drive, Meta};
use crate::error::{check_stop, Error, Result};
use crate::paths::{read_rules, rules_in, IGNORE_FILE};
use crate::progress::{clean, cut, GREEN, YELLOW};
use chrono::Datelike;
use std::cell::{Cell, RefCell};
use std::path::Path;
use std::sync::mpsc::{channel, Receiver, Sender, TryRecvError};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};

const DIM: &str = "2";
const UNDERLINED: &str = "2;4";

/// Columns for the names, so that all values and descriptions begin below each other.
const NAMES: usize = 16;

/// Columns for the values, and for the defaults beside them.
const VALUES: usize = 16;
const DEFAULTS: usize = 9;

/// How long to wait before asking Drive again when there is no connection.
const AGAIN: Duration = Duration::from_secs(5);

/// How often to see whether the files were changed in a text editor.
const LOOK: Duration = Duration::from_millis(500);

const OFFLINE: &str = "No connection";

fn paint(color: bool, code: &str, text: &str) -> String {
    if color && !text.is_empty() { format!("\x1b[{code}m{text}\x1b[0m") } else { text.to_string() }
}

/// How setup talks to the user.
pub struct Console<'a> {
    pub say: &'a dyn Fn(&str),
    /// Begin with an empty screen.
    pub clear: &'a dyn Fn(),
    /// Have one line of the menu chosen, or None to cancel.
    pub choose: &'a dyn Fn(Menu) -> Result<Option<usize>>,
    /// Open a file in the text editor. False if that is not possible.
    pub edit: &'a dyn Fn(&Path) -> bool,
    pub color: bool,
}

impl Console<'_> {
    /// Keep an answer on the screen.
    fn note(&self, label: &str, value: &str, meaning: &str) {
        let meaning = if meaning.is_empty() { String::new() } else { format!(" · {meaning}") };
        (self.say)(&format!("  {} {label:<NAMES$}{value}{}", paint(self.color, GREEN, "✓"), paint(self.color, DIM, &meaning)));
    }

    fn warn(&self, text: &str) {
        (self.say)(&format!("\n  {}", paint(self.color, YELLOW, &format!("! {text}"))));
    }

    fn pick(&self, title: Title, answers: &[Answer], now: usize, default: usize) -> Result<Option<usize>> {
        (self.choose)(Menu::of_answers(title, answers, now, default))
    }

    /// A question without a usual answer, beginning at the first one.
    pub fn one_of<const N: usize>(&self, question: &str, list: [(&str, &str); N]) -> Result<Option<usize>> {
        (self.choose)(Menu::new(only(question), list.map(|(name, note)| Row::answer(name, note)).into(), 0))
    }

    /// A question that is answered with yes or no; None to go back.
    fn sure(&self, question: &str, yes: &str, no: &str, default: bool) -> Result<Option<bool>> {
        let mut list = answers([("Yes", yes), ("No", no)]);
        if !default {
            list.reverse();
        }
        Ok(self.pick(only(question), &list, 0, 0)?.map(|at| (at == 0) == default))
    }
}

/// One answer: what it is called, and what it means.
type Answer = (String, String);

fn answers<const N: usize>(list: [(&str, &str); N]) -> Vec<Answer> {
    list.map(|(name, note)| (name.into(), note.into())).into()
}

/// A question, and its less important end.
type Title = (String, String);

/// A question on its own.
fn only(question: &str) -> Title {
    (question.into(), String::new())
}

/// Which question this is, of how many.
struct Steps {
    now: usize,
    of: usize,
}

impl Steps {
    fn title(&mut self, question: &str) -> Title {
        self.now += 1;
        (question.into(), format!("  ({} of {})", self.now, self.of))
    }
}

// --- the questions, each with the answer that holds now

const WHICH_ACCOUNT: &str = "Which Google account should this folder use?";
const WHICH_FOLDER: &str = "Which folder in My Drive?";
const WHICH_WAY: &str = "Which way to sync?";
const DELETIONS: &str = "Sync deletions too?";
const COMMON: &str = "Ignore common files?";
const AT_ONCE: &str = "How many files at once?";
const HOW_OFTEN: &str = "How often to check Drive?";
const HOW_LONG: &str = "How long to keep deleted or replaced files?";

fn directions() -> Vec<Answer> {
    answers([("Both", "changes go both ways"), ("Upload only", "never changes local files"), ("Download only", "never changes Drive")])
}

fn place(direction: Direction) -> usize {
    Direction::ALL.iter().position(|d| *d == direction).unwrap_or(0)
}

/// What never and always mean for this direction.
fn deleting(direction: Direction) -> Vec<Answer> {
    answers(match direction {
        Direction::Both => [("Never", "what you delete on one side stays on the other"), ("Always", "what you delete on one side is deleted on both")],
        Direction::Upload => [("Never", "what you delete here stays on Drive"), ("Always", "what you delete here goes to the Drive trash")],
        Direction::Download => [("Never", "what you delete on Drive stays here"), ("Always", "what you delete on Drive is deleted here")],
    })
}

fn ask_direction(console: &Console, title: Title, now: Direction) -> Result<Option<Direction>> {
    Ok(console.pick(title, &directions(), place(now), 0)?.map(|at| Direction::ALL[at]))
}

fn ask_deletions(console: &Console, title: Title, direction: Direction, now: Deletions) -> Result<Option<Deletions>> {
    let at = console.pick(title, &deleting(direction), usize::from(now == Deletions::Always), 0)?;
    Ok(at.map(|at| [Deletions::Never, Deletions::Always][at]))
}

fn ask_common(console: &Console, title: Title, now: bool) -> Result<Option<bool>> {
    let list = answers([("Yes", ".env, .git, node_modules, .DS_Store and similar"), ("No", "sync everything")]);
    Ok(console.pick(title, &list, usize::from(!now), 0)?.map(|at| at == 0))
}

/// Have one of the usual values chosen, or the one that holds now if it is another.
fn ask_value<T: PartialEq + Copy>(console: &Console, title: Title, usual: &[T], (now, default): (T, T), size: impl Fn(T) -> f64, show: impl Fn(T) -> Answer) -> Result<Option<T>> {
    let mut all = usual.to_vec();
    if !all.contains(&now) {
        let at = all.iter().position(|v| size(*v) > size(now)).unwrap_or(all.len());
        all.insert(at, now);
    }
    let list: Vec<Answer> = all.iter().map(|v| show(*v)).collect();
    let find = |value: T| all.iter().position(|v| *v == value).unwrap_or(0);
    Ok(console.pick(title, &list, find(now), find(default))?.map(|at| all[at]))
}

fn ask_parallel(console: &Console, title: Title, now: Option<u8>) -> Result<Option<Option<u8>>> {
    ask_value(console, title, &[None, Some(16), Some(32), Some(64), Some(128)], (now, None), |n| n.map_or(0.0, f64::from),
              |n| (at_once(n), if n.is_none() { "adjusts itself".into() } else { String::new() }))
}

fn ask_interval(console: &Console, title: Title, now: f64) -> Result<Option<f64>> {
    ask_value(console, title, &[5.0, 10.0, 30.0, 60.0], (now, INTERVAL), |n| n, |n| (seconds(n), String::new()))
}

fn ask_keep(console: &Console, title: Title, now: u32) -> Result<Option<u32>> {
    ask_value(console, title, &[3, 7, 30, 0], (now, KEEP), |n| if n == 0 { f64::INFINITY } else { f64::from(n) }, |n| (days(n), String::new()))
}

const INTERVAL: f64 = 5.0;
const KEEP: u32 = 3;

fn at_once(parallel: Option<u8>) -> String {
    parallel.map_or("Auto".into(), |n| n.to_string())
}

fn seconds(interval: f64) -> String {
    if interval == 1.0 { "1 second".into() } else { format!("{interval} seconds") }
}

fn days(days: u32) -> String {
    match days {
        0 => "Forever".into(),
        1 => "1 day".into(),
        n => format!("{n} days"),
    }
}

// --- the Google account

/// An account that is signed in, its Drive, and what was already asked for from there.
pub struct Session {
    pub account: String,
    pub drive: Arc<dyn Drive>,
    pub early: Early,
}

/// What came of opening an account.
pub enum Opened {
    Yes(Session),
    /// Why not; empty if the user would rather not.
    No(String),
}

/// The Google accounts on this computer.
pub trait Accounts {
    /// The email addresses of those that are signed in.
    fn list(&self) -> Result<Vec<String>>;
    /// Use this account, if it is signed in. Whether that is still good turns out later.
    fn saved(&self, email: &str) -> Result<Option<Session>>;
    /// Have the user sign in with the browser, to this account or to any.
    fn sign_in(&self, email: Option<&str>) -> Result<Opened>;
}

/// The lines to choose an account from, and the address in each of them. The last one
/// adds an account.
fn account_rows(mut emails: Vec<String>, now: &str, expired: &[String]) -> (Vec<Row>, Vec<String>) {
    let signed_in = emails.len();
    if !now.is_empty() && !emails.iter().any(|email| same(email, now)) {
        emails.push(now.into());
    }
    let mut rows: Vec<Row> = emails.iter().enumerate().map(|(i, email)| {
        let out = i >= signed_in || expired.iter().any(|e| same(e, email));
        let notes = [(same(email, now), "(current)"), (out, "signed out, opens your browser")];
        let notes: String = notes.into_iter().filter(|(on, _)| *on).map(|(_, note)| format!("  {note}")).collect();
        let name = clean(email);
        Row { name: name.len(), text: format!("{name}{notes}"), quiet: false, fixed: false, heading: false }
    }).collect();
    let add = if rows.is_empty() { "Add an account" } else { "Add another account" };
    rows.push(Row { name: add.len(), text: format!("{add}  opens your browser"), quiet: false, fixed: false, heading: false });
    (rows, emails)
}

/// Have an account chosen, even if there is only one, and sign in if needed. None to
/// go back. `begin` empties the screen for it. `expired` are those whose sign-in turned out to be no longer good.
fn ask_account(console: &Console, begin: &dyn Fn(), title: Title, accounts: &dyn Accounts, now: &str, expired: &mut Vec<String>) -> Result<Option<Session>> {
    let mut at = None;
    loop {
        let (rows, emails) = account_rows(accounts.list()?, now, expired);
        let first = at.unwrap_or_else(|| emails.iter().position(|email| same(email, now)).unwrap_or(0));
        let Some(chosen) = (console.choose)(Menu::new(title.clone(), rows, first))? else { return Ok(None) };
        at = Some(chosen);
        begin();
        (console.say)("");
        let email = emails.get(chosen).map(String::as_str);
        let saved = match email {
            Some(email) if !expired.iter().any(|e| same(e, email)) => accounts.saved(email)?,
            _ => None,
        };
        let opened = saved.map_or_else(|| accounts.sign_in(email), |session| Ok(Opened::Yes(session)))?;
        begin();
        match opened {
            Opened::Yes(session) => {
                expired.retain(|email| !same(email, &session.account));
                return Ok(Some(session));
            }
            Opened::No(why) if why.is_empty() => {}
            Opened::No(why) => (console.say)(&format!("\n  {}", paint(console.color, "31", &format!("✗ {why}")))),
        }
    }
}

/// Which account to sign out; None to change nothing.
pub fn ask_sign_out(console: &Console, emails: &[String]) -> Result<Option<String>> {
    let mut rows: Vec<Row> = emails.iter().map(|email| Row::answer(&clean(email), "")).collect();
    rows.push(Row::answer("Cancel", ""));
    let at = (console.choose)(Menu::new(only("Which Google account do you want to sign out?"), rows, 0))?;
    Ok(at.and_then(|at| emails.get(at)).cloned())
}

/// The ID and the path of a Drive folder.
type Folder = (String, String);

/// Have an account chosen, together with one of its folders if `ask` says so for this
/// account. None to leave everything as it is.
fn switch(console: &Console, accounts: &dyn Accounts, now: &str, ask: impl Fn(&str) -> bool, expired: &mut Vec<String>) -> Result<Option<(Session, Option<Folder>)>> {
    loop {
        let Some(new) = ask_account(console, console.clear, only(WHICH_ACCOUNT), accounts, now, expired)? else { return Ok(None) };
        if !ask(&new.account) {
            return Ok(Some((new, None)));
        }
        match ask_folder(console, console.clear, only(WHICH_FOLDER), &*new.drive, &new.early, "") {
            // Turns out only now.
            Err(Error::Auth(_)) => {
                expired.push(new.account);
                (console.clear)();
            }
            folder => return Ok(folder?.map(|folder| (new, Some(folder)))),
        }
    }
}

// --- what comes from Drive

/// Something that is on its way from Drive.
struct Soon<T> {
    from: Receiver<Result<T>>,
    here: RefCell<Option<T>>,
    /// There was no connection the last time. It is being tried again.
    offline: Cell<bool>,
}

impl<T: Clone> Soon<T> {
    fn new(from: Receiver<Result<T>>) -> Soon<T> {
        Soon { from, here: RefCell::default(), offline: Cell::new(false) }
    }

    /// None if it is not here yet.
    fn look(&self) -> Result<Option<T>> {
        let mut here = self.here.borrow_mut();
        while here.is_none() {
            match self.from.try_recv() {
                Ok(Err(Error::Temporary(_))) => self.offline.set(true),
                Ok(found) => *here = Some(found?),
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => return Err(Error::Temporary("no connection".into())),
            }
        }
        Ok(here.clone())
    }

    /// What to show until it is here.
    fn state(&self) -> (&'static str, &'static str) {
        if self.offline.get() { (OFFLINE, "trying again") } else { ("Loading…", "") }
    }
}

/// Ask in the background, again and again while there is no connection.
fn fetch<T: Send + 'static>(send: Sender<Result<T>>, ask: impl Fn() -> Result<T> + Send + 'static) {
    std::thread::spawn(move || loop {
        let found = ask();
        let again = matches!(found, Err(Error::Temporary(_)));
        if send.send(found).is_err() || !again {
            return;
        }
        std::thread::sleep(AGAIN);
    });
}

/// My Drive, and the folders in its main directory.
type Top = (Meta, Vec<Meta>);

/// The Drive folder from before.
#[derive(Clone)]
struct Old {
    folder: Meta,
    path: String,
    /// When it was created and modified, to show.
    dates: String,
}

/// What setup needs from Drive, asked for before it is needed, so that nobody waits.
pub struct Early {
    id: String,
    /// The Drive folder from before, unless it is gone.
    old: Soon<Option<Old>>,
    top: Soon<Top>,
}

impl Early {
    /// Ask in the background.
    pub fn start(drive: &Arc<dyn Drive>, id: &str) -> Early {
        let (one, two, old) = (drive.clone(), drive.clone(), id.to_string());
        let ((send_old, old_from), (send_top, top_from)) = (channel(), channel());
        fetch(send_old, move || old_folder(&*one, &old));
        fetch(send_top, move || top_folders(&*two));
        Early { id: id.into(), old: Soon::new(old_from), top: Soon::new(top_from) }
    }

    /// Nothing but this error, for tests.
    pub fn failed(id: &str, error: impl Fn() -> Error) -> Early {
        let ((send_old, old_from), (send_top, top_from)) = (channel(), channel());
        let _ = (send_old.send(Err(error())), send_top.send(Err(error())));
        Early { id: id.into(), old: Soon::new(old_from), top: Soon::new(top_from) }
    }

    /// Ask now and wait for it.
    pub fn now(drive: &dyn Drive, id: &str) -> Early {
        let ((send_old, old_from), (send_top, top_from)) = (channel(), channel());
        let _ = (send_old.send(old_folder(drive, id)), send_top.send(top_folders(drive)));
        Early { id: id.into(), old: Soon::new(old_from), top: Soon::new(top_from) }
    }

    /// The folders to choose from: those in the main directory, and first the one from
    /// before if it is elsewhere, with its path as its name. None if not here yet.
    fn folders(&self) -> Result<Option<(Top, bool)>> {
        let Some((top, mut folders)) = self.top.look()? else { return Ok(None) };
        if self.id.is_empty() || folders.iter().any(|f| f.id == self.id) {
            return Ok(Some(((top, folders), false)));
        }
        let Some(old) = self.old.look()? else { return Ok(None) };
        let elsewhere = old.is_some();
        folders.splice(0..0, old.map(|old| Meta { name: old.path, ..old.folder }));
        Ok(Some(((top, folders), elsewhere)))
    }

    /// The Drive folder from before and its dates, or why they are not here yet.
    fn place(&self) -> Result<(String, String)> {
        Ok(match self.old.look()? {
            Some(Some(old)) => (old.path, old.dates),
            Some(None) => ("Not found".into(), "choose another one".into()),
            None => { let (value, rest) = self.old.state(); (value.into(), rest.into()) }
        })
    }
}

/// "created 3 May 2025 · modified 30 Dec", in the time of this computer. The year is
/// left out if it is this one.
fn dates([created, modified]: &[String; 2]) -> String {
    let now = chrono::Local::now().year();
    let day = |label: &str, date: &str| {
        let date = chrono::DateTime::parse_from_rfc3339(date).ok()?.with_timezone(&chrono::Local);
        Some(format!("{label} {}", date.format(if date.year() == now { "%-d %b" } else { "%-d %b %Y" })))
    };
    [day("created", created), day("modified", modified)].into_iter().flatten().collect::<Vec<_>>().join(" · ")
}

fn old_folder(drive: &dyn Drive, id: &str) -> Result<Option<Old>> {
    if !config::is_id(id) {
        return Ok(None); // nothing yet, or something else such as a web address
    }
    Ok(drive.get_dated(id)?.filter(|(f, _)| f.is_folder() && !f.trashed).map(|(folder, times)| {
        Old { path: clean(&path_of(drive, &folder)), folder, dates: dates(&times) }
    }))
}

fn top_folders(drive: &dyn Drive) -> Result<Top> {
    let top = drive.get("root")?.ok_or_else(|| Error::Temporary("Drive did not say what My Drive is".into()))?;
    let mut folders: Vec<Meta> = drive.children(&top.id, None)?.into_iter().filter(Meta::is_folder).collect();
    folders.sort_by_cached_key(|f| (f.name.to_lowercase(), f.name.clone(), f.id.clone()));
    Ok((top, folders))
}

/// The ID and the path of the chosen folder. `now` is the ID of the one to begin at,
/// and `begin` empties the screen for it.
fn ask_folder(console: &Console, begin: &dyn Fn(), title: Title, drive: &dyn Drive, early: &Early, now: &str) -> Result<Option<Folder>> {
    loop {
        let Some(at) = (console.choose)(Menu::of_folders(title.clone(), early, now)?)? else { return Ok(None) };
        let Some(((top, folders), elsewhere)) = early.folders()? else { return Ok(None) };
        // It may have been changed while the list was shown.
        begin();
        (console.say)("\n  Checking…");
        let found = drive.get(&folders[at].id);
        begin();
        let problem = match found {
            Ok(Some(folder)) if folder.is_folder() && !folder.trashed => {
                let path = if elsewhere && at == 0 { folders[0].name.clone() } else { format!("{}/{}", clean(&top.name), clean(&folder.name)) };
                return Ok(Some((folder.id, path)));
            }
            Ok(_) => {
                if elsewhere && at == 0 {
                    *early.old.here.borrow_mut() = Some(None);
                }
                match top_folders(drive) {
                    Ok(now) => *early.top.here.borrow_mut() = Some(now),
                    Err(Error::Temporary(_)) => {}
                    Err(e) => return Err(e),
                }
                "✗ This folder is not valid. Choose another one."
            }
            Err(Error::Temporary(_)) => "✗ No connection. Try again.",
            Err(e) => return Err(e),
        };
        (console.say)(&format!("\n  {}", paint(console.color, "31", problem)));
    }
}

/// Which account to use for a folder that has none yet.
pub fn ask_first_account(console: &Console, accounts: &dyn Accounts) -> Result<Option<Session>> {
    ask_account(console, console.clear, only(WHICH_ACCOUNT), accounts, "", &mut Vec::new())
}

/// Ask for everything if there is no .drive file, or show the settings. Returns false if nothing was changed because the user
/// did not want to.
pub fn run(root: &Path, accounts: &dyn Accounts, console: &Console) -> Result<bool> {
    let saved = config::saved(root)?;
    if !config::exists(root) {
        return first_time(root, saved, accounts, console);
    }
    let session = if saved.account.is_empty() { None } else { accounts.saved(&saved.account)? };
    change(root, saved, session, accounts, console)
}

/// Changes that are not saved yet.
#[derive(Default)]
struct Edits {
    account: Option<String>,
    folder: Option<Folder>,
    direction: Option<Direction>,
    deletions: Option<Deletions>,
    /// Create .driveignore.
    rules: bool,
    parallel: Option<Option<u8>>,
    interval: Option<f64>,
    keep: Option<u32>,
}

/// What is chosen, unless it is what holds anyway.
fn differs<T: PartialEq>(chosen: T, saved: T) -> Option<T> {
    (chosen != saved).then_some(chosen)
}

fn direction_in(config: &Config) -> Direction {
    config.direction.unwrap_or_default()
}

fn deletions_in(config: &Config) -> Deletions {
    config.deletions.unwrap_or(Deletions::Never)
}

fn interval_in(config: &Config) -> f64 {
    config.interval.unwrap_or(INTERVAL)
}

fn keep_in(config: &Config) -> u32 {
    config.recovery_days.unwrap_or(KEEP)
}

impl Edits {
    /// The defaults, which for a new folder include the rules for common files.
    fn new(root: &Path, saved: &Config) -> Edits {
        Edits { rules: saved.folder_id.is_empty() && !config::has_rules(root), ..Edits::default() }
    }

    fn count(&self) -> usize {
        [self.account.is_some(), self.folder.is_some(), self.direction.is_some(), self.deletions.is_some(), self.rules, self.parallel.is_some(),
         self.interval.is_some(), self.keep.is_some()].into_iter().filter(|changed| *changed).count()
    }

    /// The rules first: a sync that is running must not see the new settings without them.
    fn save(&self, root: &Path) -> Result<()> {
        let mut lines: Vec<(&str, Option<String>)> = Vec::new();
        lines.extend(self.account.as_ref().map(|email| ("account", Some(email.clone()))));
        lines.extend(self.folder.as_ref().map(|(id, _)| ("folder_id", Some(id.clone()))));
        lines.extend(self.direction.map(|d| ("direction", Some(d.name().into()))));
        lines.extend(self.deletions.map(|d| ("deletions", Some(d.name().into()))));
        lines.extend(self.parallel.map(|n| ("parallel", n.map(|n| n.to_string()))));
        lines.extend(self.interval.map(|n| ("interval", Some(n.to_string()))));
        lines.extend(self.keep.map(|n| ("recovery_days", Some(n.to_string()))));
        let created = self.rules && config::create_rules(root)?;
        if lines.is_empty() {
            return Ok(());
        }
        config::save(root, &lines).inspect_err(|_| if created {
            let _ = std::fs::remove_file(root.join(IGNORE_FILE));
        })
    }
}

/// Ask one question after the other. Nothing is saved before the last one.
fn first_time(root: &Path, old: Config, accounts: &dyn Accounts, console: &Console) -> Result<bool> {
    let had_rules = config::has_rules(root);
    let mut steps = Steps { now: 0, of: if had_rules { 5 } else { 6 } };
    let begin = || {
        (console.clear)();
        console.note("Local folder", &config::short(root), "");
    };
    let (which_account, which_folder, mut expired) = (steps.title(WHICH_ACCOUNT), steps.title(WHICH_FOLDER), Vec::new());
    let (account, folder) = loop {
        begin();
        let Some(Session { account, drive, early }) = ask_account(console, &begin, which_account.clone(), accounts, "", &mut expired)? else { return Ok(false) };
        let begin = || {
            begin();
            console.note("Google account", &clean(&account), "");
        };
        begin();
        match ask_folder(console, &begin, which_folder.clone(), &*drive, &early, "") {
            Err(Error::Auth(_)) => expired.push(account), // turns out only now
            folder => match folder? {
                Some(folder) => break (account, folder),
                None => return Ok(false),
            },
        }
    };
    console.note("Drive folder", &folder.1, "");
    let mut edits = Edits { account: Some(account), folder: Some(folder), ..Edits::default() };

    let Some(direction) = ask_direction(console, steps.title(WHICH_WAY), direction_in(&old))? else { return Ok(false) };
    let (name, meaning) = &directions()[place(direction)];
    console.note("Direction", name, meaning);
    edits.direction = differs(direction, direction_in(&old));

    let Some(deletions) = ask_deletions(console, steps.title(DELETIONS), direction, deletions_in(&old))? else { return Ok(false) };
    let (name, meaning) = &deleting(direction)[usize::from(deletions == Deletions::Always)];
    console.note("Deletions", name, meaning);
    edits.deletions = differs(deletions, deletions_in(&old));

    if had_rules {
        console.note("Ignore files", "Your .driveignore", "stays as it is");
    } else {
        let Some(common) = ask_common(console, steps.title(COMMON), true)? else { return Ok(false) };
        let (name, meaning) = if common { ("Yes", "listed in .driveignore") } else { ("No", "sync everything") };
        console.note("Ignore files", name, meaning);
        edits.rules = common;
    }

    let (parallel, interval, keep) = (old.parallel, interval_in(&old), keep_in(&old));
    let list = answers([("No", "keep them as they are"), ("Yes", "files at once, checking Drive, keeping deleted files")]);
    match console.pick(steps.title("Change advanced settings?"), &list, 0, 0)? {
        None => return Ok(false),
        Some(0) => console.note("Advanced", &format!("{} files at once · check every {interval} s · keep deleted files {}", at_once(parallel), days(keep).to_lowercase()), ""),
        Some(_) => {
            steps.of += 3;
            let Some(chosen) = ask_parallel(console, steps.title(AT_ONCE), parallel)? else { return Ok(false) };
            console.note("Files at once", &at_once(chosen), "");
            edits.parallel = differs(chosen, parallel);
            let Some(chosen) = ask_interval(console, steps.title(HOW_OFTEN), interval)? else { return Ok(false) };
            console.note("Check every", &seconds(chosen), "");
            edits.interval = differs(chosen, interval);
            let Some(chosen) = ask_keep(console, steps.title(HOW_LONG), keep)? else { return Ok(false) };
            console.note("Keep deleted", &days(chosen), "");
            edits.keep = differs(chosen, keep);
        }
    }
    if console.sure("Save these settings?", "", "change nothing", true)? != Some(true) {
        return Ok(false);
    }
    edits.save(root).map(|()| true)
}

// --- the settings

#[derive(Clone, Copy, PartialEq)]
enum Item {
    Local,
    Account,
    Drive,
    Direction,
    Deletions,
    Skip,
    Parallel,
    Interval,
    Keep,
    Space,
    /// The names of the columns.
    Head,
    Save,
    Reset,
}

const ITEMS: [Item; 14] = [Item::Local, Item::Account, Item::Drive, Item::Space, Item::Head, Item::Direction, Item::Deletions,
                           Item::Parallel, Item::Interval, Item::Keep, Item::Skip, Item::Space, Item::Save, Item::Reset];

/// Where the mark is at first: the first line that can be changed.
const START: usize = 1;

/// The lines of the table: the settings, what they are by default, and what else they
/// could be. The ignore list in .drive is for those who edit that file. A star marks what is not saved yet.
fn table(root: &Path, saved: &Config, edits: &Edits, signed_in: bool, (path, about): (&str, &str)) -> Vec<Row> {
    let count = |text: &str| match rules_in(text).count() {
        0 => "None".into(),
        1 => "1 rule".into(),
        n => format!("{n} rules"),
    };
    let row = |label: &str, value: &str, changed: bool, default: &str, choices: &str| {
        let value = format!("{value}{}", if changed { " *" } else { "" });
        let first = format!("{label:<NAMES$}{value:<VALUES$}  ");
        Row { name: first.len(), text: format!("{first}{default:<DEFAULTS$}  {choices}").trim_end().into(), quiet: true, fixed: false, heading: false }
    };
    let direction = edits.direction.unwrap_or(direction_in(saved));
    let deletions = edits.deletions.unwrap_or(deletions_in(saved));
    ITEMS.map(|item| match item {
        Item::Local => Row { fixed: true, ..row("Local folder", &config::short(root), false, "can't be changed here", "") },
        Item::Account => {
            let account = clean(edits.account.as_ref().unwrap_or(&saved.account));
            let (value, about) = match (account.as_str(), signed_in) {
                ("", _) => ("None", "Enter to choose one"),
                (account, false) => (account, "signed out · Enter to sign in"),
                (account, true) => (account, "signed in · switch or add another"),
            };
            row("Google account", value, edits.account.is_some(), about, "")
        }
        Item::Drive => match &edits.folder {
            Some((_, path)) => row("Drive folder", path, true, "", ""),
            None => row("Drive folder", path, false, about, ""),
        },
        Item::Direction => row("Direction", &directions()[place(direction)].0, edits.direction.is_some(), "Both", "Both / Upload / Download"),
        Item::Deletions => row("Deletions", if deletions == Deletions::Always { "Always" } else { "Never" }, edits.deletions.is_some(), "Never", "Never / Always"),
        Item::Skip => {
            let common = count(config::RULES);
            let rules = if edits.rules { common.clone() } else { count(&read_rules(root).ok().flatten().unwrap_or_default()) };
            row("Ignore files", &rules, edits.rules, &common, if config::has_rules(root) { "Names, in .driveignore" } else { "Common files / None" })
        }
        Item::Parallel => row("Files at once", &at_once(edits.parallel.unwrap_or(saved.parallel)), edits.parallel.is_some(), "Auto", &format!("Auto / 1-{}", config::MAX_PARALLEL)),
        Item::Interval => row("Check every", &seconds(edits.interval.unwrap_or(interval_in(saved))), edits.interval.is_some(), "5 seconds", "1-86400 seconds"),
        Item::Keep => row("Keep deleted", &days(edits.keep.unwrap_or(keep_in(saved))), edits.keep.is_some(), "3 days", "Any number of days / Forever"),
        Item::Head => Row { text: format!("{:<width$}{:<DEFAULTS$}  Choices", "", "Default", width = NAMES + VALUES + 2), name: 0, quiet: true, fixed: true, heading: true },
        Item::Space => Row { text: String::new(), name: 0, quiet: true, fixed: true, heading: false },
        Item::Save => Row::answer("Save", &match edits.count() {
            _ if saved.folder_id.is_empty() && edits.folder.is_none() => "choose a Google account and a Drive folder first".into(),
            0 => "nothing changed".into(),
            1 => "1 change *".into(),
            n => format!("{n} changes *"),
        }),
        Item::Reset => Row::answer("Reset", "back to the defaults"),
    }).into()
}

/// When the files were last changed.
fn stamps(root: &Path) -> [Option<SystemTime>; 2] {
    [FILE, IGNORE_FILE].map(|name| std::fs::metadata(root.join(name)).and_then(|m| m.modified()).ok())
}

/// Show all settings and change any of them, until they are saved. Without a session
/// there is no account, or it is signed out; the user can choose one here.
fn change(root: &Path, saved: Config, mut session: Option<Session>, accounts: &dyn Accounts, console: &Console) -> Result<bool> {
    let (mut edits, mut expired) = (Edits::new(root, &saved), Vec::new());
    let (saved, mut at, mut problem) = (RefCell::new(saved), START, None);
    loop {
        // It may have been changed in a text editor by now.
        if let Some(config) = config::saved(root).ok().filter(|c| !c.folder_id.is_empty()) {
            saved.replace(config);
        }
        (console.clear)();
        if let Some(text) = problem.take() {
            (console.say)(&format!("  {}", paint(console.color, YELLOW, text)));
        }
        let menu = settings_menu(root, &saved, &edits, session.as_ref().map(|s| &s.early), at);
        let chosen = match menu.and_then(|menu| (console.choose)(menu)) {
            // Turns out only now. What was changed so far stays.
            Err(Error::Auth(_)) if session.is_some() => {
                expired.extend(session.take().map(|s| s.account));
                continue;
            }
            chosen => chosen?,
        };
        let now = saved.borrow().clone();
        let complete = !now.folder_id.is_empty() || edits.folder.is_some();
        let direction = edits.direction.unwrap_or(direction_in(&now));
        if let Some(chosen) = chosen {
            at = chosen;
        }
        (console.clear)();
        match chosen.map(|at| ITEMS[at]) {
            None if !complete => return Ok(false),
            None => match edits.count() {
                0 => return Ok(true),
                _ => match console.sure("Save your changes?", "", "forget them", true)? {
                    Some(true) if save(root, &now, &edits, console)? => return Ok(true),
                    Some(false) => return Ok(false),
                    _ => {}
                },
            },
            Some(Item::Save) if !complete => problem = Some("! Choose a Google account and a Drive folder first"),
            Some(Item::Save) => if save(root, &now, &edits, console)? {
                return Ok(true);
            },
            Some(Item::Reset) => if now.folder_id.is_empty() || reset(root, &now, console)? {
                // The account and the Drive folder have no default.
                (edits, at) = (Edits { account: edits.account, folder: edits.folder, ..Edits::new(root, &now) }, START);
                saved.replace(config::saved(root)?);
            },
            Some(item @ (Item::Account | Item::Drive)) => {
                let mut folder_chosen = false;
                if item == Item::Account || session.is_none() {
                    let account = edits.account.clone().unwrap_or(now.account.clone());
                    // Another account has other folders. Without one so far, the folder may well be one of this account.
                    let ask = |new: &str| !complete || (!account.is_empty() && !same(new, &account));
                    let Some((new, folder)) = switch(console, accounts, &account, ask, &mut expired)? else { continue };
                    edits.account = Some(new.account.clone()).filter(|account| !same(account, &now.account));
                    if let Some(folder) = folder {
                        edits.folder = Some(folder).filter(|(id, _)| *id != now.folder_id);
                        folder_chosen = true;
                    }
                    session = Some(new);
                }
                if let Some(open) = session.as_ref().filter(|_| item == Item::Drive && !folder_chosen) {
                    let current = edits.folder.as_ref().map_or(now.folder_id.as_str(), |(id, _)| id);
                    match ask_folder(console, console.clear, only(WHICH_FOLDER), &*open.drive, &open.early, current) {
                        Err(Error::Auth(_)) => expired.extend(session.take().map(|s| s.account)),
                        folder => if let Some(folder) = folder? {
                            edits.folder = Some(folder).filter(|(id, _)| *id != now.folder_id);
                        },
                    }
                }
            }
            Some(Item::Direction) => if let Some(new) = ask_direction(console, only(WHICH_WAY), direction)? {
                edits.direction = differs(new, direction_in(&now));
            },
            Some(Item::Deletions) => {
                let current = edits.deletions.unwrap_or(deletions_in(&now));
                if let Some(new) = ask_deletions(console, only(DELETIONS), direction, current)? {
                    edits.deletions = differs(new, deletions_in(&now));
                }
            }
            Some(Item::Skip) if !config::has_rules(root) => if let Some(common) = ask_common(console, only(COMMON), edits.rules)? {
                edits.rules = common;
            },
            Some(Item::Skip) => if !(console.edit)(&root.join(IGNORE_FILE)) {
                problem = Some("! Open .driveignore in a text editor to change this");
            },
            Some(Item::Parallel) => if let Some(new) = ask_parallel(console, only(AT_ONCE), edits.parallel.unwrap_or(now.parallel))? {
                edits.parallel = differs(new, now.parallel);
            },
            Some(Item::Interval) => if let Some(new) = ask_interval(console, only(HOW_OFTEN), edits.interval.unwrap_or(interval_in(&now)))? {
                edits.interval = differs(new, interval_in(&now));
            },
            Some(Item::Keep) => if let Some(new) = ask_keep(console, only(HOW_LONG), edits.keep.unwrap_or(keep_in(&now)))? {
                edits.keep = differs(new, keep_in(&now));
            },
            Some(Item::Local | Item::Space | Item::Head) => {}
        }
    }
}

/// The table as a menu. It follows what arrives from Drive, and what is changed in
/// the files meanwhile.
fn settings_menu<'a>(root: &'a Path, saved: &'a RefCell<Config>, edits: &'a Edits, early: Option<&'a Early>, at: usize) -> Result<Menu<'a>> {
    let place = move || -> Result<(String, String)> {
        let id = &saved.borrow().folder_id;
        if id.is_empty() {
            return Ok(("None".into(), String::new()));
        }
        let Some(early) = early else { return Ok(("Unknown".into(), "sign in to see it".into())) };
        if *id == early.id { early.place() } else { Ok((id.clone(), String::new())) }
    };
    let rows = move |(path, about): &(String, String)| table(root, &saved.borrow(), edits, early.is_some(), (path, about));
    let (mut shown, mut seen, mut looked) = (place()?, stamps(root), Instant::now());
    let title = if saved.borrow().folder_id.is_empty() { "Set up this folder" } else { "Current settings" };
    let mut menu = Menu::new(only(title), rows(&shown), at);
    menu.keys = "Enter change   Esc close";
    menu.news = Some(Box::new(move || {
        let mut new = false;
        if looked.elapsed() >= LOOK {
            looked = Instant::now();
            let now = stamps(root);
            if now != seen {
                seen = now;
                // It may be only half written, or have a mistake that is still being corrected.
                if let Some(config) = config::saved(root).ok().filter(|c| !c.folder_id.is_empty()) {
                    saved.replace(config);
                }
                new = true;
            }
        }
        let now = place()?;
        if new || now != shown {
            shown = now;
            return Ok(Some((rows(&shown), None)));
        }
        Ok(None)
    }));
    Ok(menu)
}

/// False if the user would rather not.
fn save(root: &Path, saved: &Config, edits: &Edits, console: &Console) -> Result<bool> {
    if edits.folder.is_some() && !saved.folder_id.is_empty() {
        let what = if edits.account.is_some() { "another Google account and Drive folder" } else { "another Drive folder" };
        console.warn(&format!("This is {what} than before. Your local folder will sync with it."));
        if console.sure("Save these settings?", "", "go back", true)? != Some(true) {
            return Ok(false);
        }
    }
    edits.save(root).map(|()| true)
}

/// Everything back to the defaults, except the account and the Drive folder, which have none, and the
/// rules in .driveignore, which may protect passwords.
fn reset(root: &Path, old: &Config, console: &Console) -> Result<bool> {
    if direction_in(old) != Direction::Both {
        console.warn("Changes will go both ways again.");
    }
    if old.ignore.iter().any(|rule| !rule.starts_with('!')) {
        console.warn("ignore in .drive will be removed: what only it ignores will be synced.");
    }
    if console.sure("Reset to the defaults?", "all but the account, the Drive folder and .driveignore", "keep them as they are", false)? != Some(true) {
        return Ok(false);
    }
    config::reset(root, &old.account, &old.folder_id).map(|()| true)
}

// --- the menu

struct Row {
    text: String,
    /// Where the name ends and the less important rest begins.
    name: usize,
    /// The rest stays less important when the line is marked.
    quiet: bool,
    /// It cannot be marked.
    fixed: bool,
    /// The names of columns, which are underlined.
    heading: bool,
}

impl Row {
    fn answer(name: &str, note: &str) -> Row {
        Row { name: name.len(), text: format!("{name:<NAMES$}{note}").trim_end().into(), quiet: false, fixed: false, heading: false }
    }
}

/// New lines, and which one to mark if that changes.
type News = Option<(Vec<Row>, Option<usize>)>;

/// A list with one line marked.
pub struct Menu<'a> {
    title: Title,
    rows: Vec<Row>,
    at: usize,
    /// The first one that is shown.
    top: usize,
    /// What the keys do.
    keys: &'static str,
    /// Asked now and then whether the lines have changed.
    news: Option<Box<dyn FnMut() -> Result<News> + 'a>>,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Key {
    Up,
    Down,
    Enter,
    Cancel,
}

/// Lines around the list: title, space, help, and where the cursor stands. With
/// more room there is also space above and below the title.
const AROUND: usize = 4;
const SPACE: usize = 2;

impl<'a> Menu<'a> {
    fn new(title: Title, rows: Vec<Row>, at: usize) -> Self {
        Menu { title, rows, at, top: 0, keys: "Enter choose   Esc cancel", news: None }
    }

    /// The folders to choose from, once they are here.
    fn of_folders(title: Title, early: &'a Early, now: &'a str) -> Result<Self> {
        let state = |(text, rest): (&str, &str)| {
            let text = if rest.is_empty() { text.to_string() } else { format!("{text} · {rest}") };
            vec![Row { name: 0, text, quiet: true, fixed: true, heading: false }]
        };
        let here = move || match early.folders()? {
            Some(((_, folders), _)) if folders.is_empty() => Err(Error::fatal("No folders in My Drive. Create one in Drive and try again")),
            Some(((_, folders), _)) => Ok(Some((folder_rows(&folders, now), folders.iter().position(|f| f.id == now).unwrap_or(0)))),
            None => Ok(None),
        };
        if let Some((rows, at)) = here()? {
            return Ok(Menu::new(title, rows, at));
        }
        let mut menu = Menu::new(title, state(early.top.state()), 0);
        let (mut shown, mut done) = (early.top.state(), false);
        menu.news = Some(Box::new(move || {
            if done {
                return Ok(None);
            }
            if let Some((rows, at)) = here()? {
                done = true;
                return Ok(Some((rows, Some(at))));
            }
            let now = early.top.state();
            Ok((now != shown).then(|| { shown = now; (state(now), None) }))
        }));
        Ok(menu)
    }

    /// The answers to a question, starting at the one that holds now.
    fn of_answers(title: Title, answers: &[Answer], now: usize, default: usize) -> Self {
        let rows = answers.iter().enumerate().map(|(i, (name, note))| {
            let mark = if i == now && now != default { "(current)" } else if i == default { "(default)" } else { "" };
            let rest: Vec<&str> = [note.as_str(), mark].into_iter().filter(|s| !s.is_empty()).collect();
            Row::answer(name, &rest.join("  "))
        }).collect();
        Menu::new(title, rows, now)
    }

    pub fn chosen(&self) -> usize {
        self.at
    }

    pub fn press(&mut self, key: Key) {
        let free = |i: &usize| !self.rows[*i].fixed;
        let next = match key {
            Key::Up => (0..self.at).rev().find(free),
            Key::Down => (self.at + 1..self.rows.len()).find(free),
            Key::Enter | Key::Cancel => None,
        };
        self.at = next.unwrap_or(self.at);
    }

    /// The lines to draw in a terminal of this size.
    pub fn lines(&mut self, (columns, height): (usize, usize), color: bool) -> Vec<String> {
        let spacious = height >= AROUND + SPACE + self.rows.len().min(4);
        let room = height.saturating_sub(AROUND + if spacious { SPACE } else { 0 }).max(1);
        // Move the list no more than needed to keep the marked line in it, together
        // with lines before the first one that can be marked.
        let first = if self.rows[..self.at].iter().all(|row| row.fixed) { 0 } else { self.at };
        self.top = self.top.min(first).max((self.at + 1).saturating_sub(room));
        self.top = self.top.min(self.rows.len().saturating_sub(room));
        let columns = columns.saturating_sub(1);
        // Cut before painting: the codes for the colors take no room.
        let two = |first: String, rest: &str, codes: (&str, &str)| {
            let text = cut(&format!("{first}{rest}"), columns);
            let (first, rest) = text.split_at(first.len().min(text.len()));
            format!("{}{}", paint(color, codes.0, first), paint(color, codes.1, rest))
        };
        let space = || spacious.then(String::new);
        let mut lines: Vec<String> = space().into_iter().collect();
        lines.push(two(format!("  {}", self.title.0), &self.title.1, ("1", DIM)));
        lines.extend(space());
        for (i, row) in self.rows.iter().enumerate().skip(self.top).take(room) {
            let (name, rest) = row.text.split_at(row.name.min(row.text.len()));
            lines.push(match i == self.at && !row.fixed {
                _ if row.text.is_empty() => String::new(),
                _ if row.heading => {
                    let text = cut(&format!("    {}", row.text), columns);
                    text.split(' ').map(|word| paint(color, UNDERLINED, word)).collect::<Vec<_>>().join(" ")
                }
                true => two(format!("  ❯ {name}"), rest, (GREEN, if row.quiet { DIM } else { "0" })),
                false => two(format!("    {name}"), rest, ("0", DIM)),
            });
        }
        lines.push(String::new());
        let hidden = self.rows.len() > room;
        let place = if hidden { format!("   {} of {}", self.at + 1, self.rows.len()) } else { String::new() };
        lines.push(two(String::new(), &format!("  ↑↓ move   {}{place}", self.keys), ("0", DIM)));
        lines
    }
}

fn folder_rows(folders: &[Meta], current: &str) -> Vec<Row> {
    folders.iter().enumerate().map(|(i, f)| {
        // Drive allows the same name twice, so tell them apart by the end of the ID.
        let twin = |j: Option<usize>| j.and_then(|j| folders.get(j)).is_some_and(|o| o.name == f.name);
        let same = twin(i.checked_sub(1)) || twin(Some(i + 1));
        let end = f.id.char_indices().rev().nth(5).map_or(f.id.as_str(), |(at, _)| &f.id[at..]);
        let id = if same { format!("  (ID …{end})") } else { String::new() };
        let mark = if current == f.id { "  (current)" } else { "" };
        let name = format!("{}/", clean(&f.name));
        Row { name: name.len(), text: format!("{name}{id}{mark}"), quiet: false, fixed: false, heading: false }
    }).collect()
}

/// The keys in what the terminal sent. Anything else that is typed is ignored.
pub fn keys(bytes: &[u8]) -> Vec<Key> {
    let (mut found, mut rest) = (Vec::new(), bytes);
    while let Some((first, after)) = rest.split_first() {
        rest = after;
        match first {
            b'\r' | b'\n' => found.push(Key::Enter),
            0x1b => match after {
                [] => found.push(Key::Cancel),
                [b'[' | b'O', more @ ..] => {
                    // A sequence ends with a letter or ~, for example ESC [ 1 ; 2 A.
                    let end = more.iter().position(|b| (0x40..=0x7e).contains(b));
                    match end.map(|end| (end, more[end])) {
                        Some((0, b'A')) => found.push(Key::Up),
                        Some((0, b'B')) => found.push(Key::Down),
                        _ => {}
                    }
                    rest = end.map_or(&[], |end| &more[end + 1..]);
                }
                [0x1b, ..] => found.push(Key::Cancel),
                [_, more @ ..] => rest = more, // Alt with a key
            },
            _ => {}
        }
    }
    found
}

/// Show the menu until something is chosen. `read` waits a moment for keys and
/// returns None once there is no one to type any more.
pub fn choose(mut menu: Menu, color: bool, size: &dyn Fn() -> (usize, usize), draw: &dyn Fn(&str),
              read: &mut dyn FnMut() -> Result<Option<Vec<u8>>>) -> Result<Option<usize>> {
    let (mut shown, mut drawn_for) = (0, None);
    let back = |shown: usize| if shown > 0 { format!("\x1b[{shown}A\r\x1b[J") } else { String::new() };
    loop {
        if let Some((rows, at)) = menu.news.as_mut().map_or(Ok(None), |news| news())? {
            (menu.rows, menu.at, drawn_for) = (rows, at.unwrap_or(menu.at), None);
        }
        let now = (size(), menu.chosen());
        if drawn_for != Some(now) {
            let lines = menu.lines(now.0, color);
            draw(&format!("{}{}\n", back(shown), lines.join("\n")));
            (shown, drawn_for) = (lines.len(), Some(now));
        }
        check_stop()?;
        let Some(typed) = read()? else {
            draw(&back(shown));
            return Ok(None);
        };
        for key in keys(&typed) {
            match key {
                Key::Enter if menu.rows[menu.at].fixed => {} // nothing to choose yet
                Key::Enter | Key::Cancel => {
                    draw(&back(shown));
                    return Ok((key == Key::Enter).then(|| menu.chosen()));
                }
                _ => menu.press(key),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    fn soon<T: Clone>() -> (Sender<Result<T>>, Soon<T>) {
        let (send, from) = channel();
        (send, Soon::new(from))
    }

    #[test]
    fn folders_appear_when_they_arrive() {
        let ((_old, old), (send, top)) = (soon(), soon());
        let early = Early { id: String::new(), old, top };
        let folder = |id: &str| Meta { id: id.into(), name: id.into(), mime: crate::drive::FOLDER.into(), ..Meta::default() };
        let screen = RefCell::new(String::new());
        let mut step = 0;
        let chosen = choose(Menu::of_folders(only("Which?"), &early, "b").unwrap(), false, &|| (80, 24), &|t| *screen.borrow_mut() += t, &mut || {
            step += 1;
            Ok(Some(match step {
                1 => b"\n\x1b[B".to_vec(), // nothing to choose yet
                2 => { send.send(Err(Error::Temporary("x".into()))).unwrap(); vec![] }
                3 => { send.send(Ok((folder("top"), vec![folder("a"), folder("b"), folder("c")]))).unwrap(); vec![] }
                4 => b"\x1b[B".to_vec(),
                _ => b"\n".to_vec(),
            }))
        }).unwrap();
        let screen = screen.into_inner();
        assert_eq!(chosen, Some(2), "{screen}");
        for shown in ["    Loading…\n", "    No connection · trying again\n", "    a/\n  ❯ b/  (current)\n    c/\n"] {
            assert!(screen.contains(shown), "{shown} {screen}");
        }
    }

    #[test]
    fn the_table_follows_drive_and_the_files() {
        let home = tempfile::tempdir().unwrap();
        let root = home.path();
        config::save(root, &[("folder_id", Some("x".into()))]).unwrap();
        let ((send, old), (_top, top)) = (soon(), soon());
        let (early, saved, edits) = (Early { id: "x".into(), old, top }, RefCell::new(config::saved(root).unwrap()), Edits::default());
        let mut menu = settings_menu(root, &saved, &edits, Some(&early), START).unwrap();
        let mut news = menu.news.take().unwrap();
        let mut next = || news().unwrap().map(|(rows, _)| rows.into_iter().map(|r| r.text + "\n").collect::<String>());
        assert!(menu.rows[2].text.ends_with("Loading…") && next().is_none());
        send.send(Err(Error::Temporary("x".into()))).unwrap();
        assert!(next().unwrap().contains("No connection     trying again\n"));
        assert!(next().is_none(), "only once");
        send.send(Ok(Some(Old { folder: Meta::default(), path: "My Drive/x".into(), dates: "created 1 May".into() }))).unwrap();
        assert!(next().unwrap().contains("My Drive/x        created 1 May\n"));
        // Changed in a text editor; a mistake is not taken over.
        std::fs::write(root.join(FILE), "folder_id = x\ninterval = 9\n").unwrap();
        std::fs::write(root.join(IGNORE_FILE), "a\nb\n").unwrap();
        std::thread::sleep(LOOK);
        let now = next().unwrap();
        assert!(now.contains("Check every     9 seconds ") && now.contains("Ignore files    2 rules "), "{now}");
        std::fs::write(root.join(FILE), "folder_id = x\nignore = [\n").unwrap();
        std::thread::sleep(LOOK);
        assert!(next().unwrap().contains("Check every     9 seconds "));
    }

    #[test]
    fn lines_that_cannot_be_marked_are_skipped() {
        let home = tempfile::tempdir().unwrap();
        let mut m = Menu::new(only("T"), table(home.path(), &Config::default(), &Edits::default(), true, ("p", "")), 1);
        m.press(Key::Up);
        assert_eq!(m.chosen(), 1, "the local folder cannot be changed");
        for height in (5..30).rev() {
            for _ in 0..13 { m.press(Key::Down); }
            assert!(ITEMS[m.chosen()] == Item::Reset);
            let lines = m.lines((80, height), false);
            assert!(lines.len() < height && lines.iter().any(|l| l.starts_with("  ❯ Reset")), "{height} {lines:?}");
            for _ in 0..13 { m.press(Key::Up); }
            let lines = m.lines((80, height), false);
            assert!(lines.iter().any(|l| l.starts_with("  ❯ Google account")), "{height} {lines:?}");
            assert!(height < 6 || lines.iter().any(|l| l.contains("Local folder")), "{height} {lines:?}");
        }
        assert!(m.lines((80, 30), true).contains(&format!("{:38}\x1b[2;4mDefault\x1b[0m    \x1b[2;4mChoices\x1b[0m", "")));
        for _ in 0..8 { m.press(Key::Down); }
        assert!(ITEMS[m.chosen()] == Item::Save, "the empty line is passed over");
        assert!(m.rows[0].text.starts_with("Local folder ") && m.rows[0].text.ends_with("  can't be changed here"));
    }

    #[test]
    fn dates_are_short() {
        let year = chrono::Local::now().year();
        let times = |created: &str, modified: &str| dates(&[created.into(), modified.into()]);
        assert_eq!(times("2024-05-03T12:00:00.123Z", &format!("{year}-12-28T12:00:00.000Z")), "created 3 May 2024 · modified 28 Dec");
        assert_eq!(times("", "2024-05-03T12:00:00Z"), "modified 3 May 2024");
        assert_eq!(times("", "?"), "");
    }

    #[test]
    fn no_endless_waiting() {
        let (send, soon) = soon::<u8>();
        assert_eq!(soon.look().unwrap(), None);
        drop(send);
        assert!(soon.look().is_err());
    }

    fn menu(names: &[&str], current: Option<&str>) -> Menu<'static> {
        let folders: Vec<Meta> = names.iter().enumerate()
            .map(|(i, n)| Meta { id: format!("id-number-{i}"), name: n.to_string(), ..Meta::default() }).collect();
        let at = folders.iter().position(|f| current == Some(f.id.as_str())).unwrap_or(0);
        Menu::new(only("My Drive"), folder_rows(&folders, current.unwrap_or("")), at)
    }

    #[test]
    fn the_list_moves_and_fits() {
        let mut m = menu(&["a", "b", "c", "d", "e"], None);
        assert_eq!(m.lines((80, 24), false), ["", "  My Drive", "", "  ❯ a/", "    b/", "    c/", "    d/", "    e/", "", "  ↑↓ move   Enter choose   Esc cancel"]);
        m.press(Key::Up);
        assert_eq!(m.chosen(), 0);
        for _ in 0..3 { m.press(Key::Down); }
        // Room for two of them.
        assert_eq!(m.lines((80, 6), false), ["  My Drive", "    c/", "  ❯ d/", "", "  ↑↓ move   Enter choose   Esc cancel   4 of 5"]);
        for _ in 0..9 { m.press(Key::Down); }
        assert_eq!(m.lines((80, 6), false)[1..3], ["    d/", "  ❯ e/"]);
        m.press(Key::Up);
        assert_eq!(m.lines((80, 6), false)[1..3], ["  ❯ d/", "    e/"], "no more movement than needed");
        // A larger window shows the others again.
        assert_eq!(m.lines((80, 24), false).len(), 10);
        for size in [(0, 0), (1, 1), (10, 3), (200, 5)] {
            let lines = m.lines(size, false);
            assert!(lines.iter().all(|l| l.chars().count() < size.0.max(1) || l.is_empty()), "{size:?} {lines:?}");
            assert!(lines.len() < size.1.max(5), "{size:?}");
        }
        let painted = m.lines((80, 24), true);
        assert!(painted[6].starts_with("\x1b[32m  ❯ d/") && painted[1] == "\x1b[1m  My Drive\x1b[0m", "{painted:?}");
    }

    #[test]
    fn names_are_told_apart() {
        let mut m = menu(&["a\x1b[2J", "same", "same"], Some("id-number-2"));
        assert_eq!(m.chosen(), 2, "starts at the current one");
        assert_eq!(m.lines((80, 24), false)[3..6], ["    a?[2J/", "    same/  (ID …mber-1)", "  ❯ same/  (ID …mber-2)  (current)"]);
    }

    #[test]
    fn keys_are_recognized() {
        use Key::*;
        for (typed, expected) in [
            (&b"\x1b[A\x1b[B\n"[..], vec![Up, Down, Enter]), (b"\x1bOA\x1bOB\r", vec![Up, Down, Enter]),
            (b"\x1b", vec![Cancel]), (b"abc 1", vec![]), (b"\x1b[C\x1b[3~\x1b[1;2A\x1b[B", vec![Down]), (b"\x1bx\x1b[", vec![]),
            (b"\xc3\xa9\x1b[B", vec![Down]), (b"\x1b\x1b", vec![Cancel, Cancel]),
        ] {
            assert_eq!(keys(typed), expected, "{typed:?}");
        }
    }

    #[test]
    fn choosing_clears_the_list() {
        let run = |typed: &[&[u8]]| {
            let (screen, mut typed) = (RefCell::new(String::new()), typed.to_vec().into_iter());
            let chosen = choose(menu(&["a", "b", "c"], None), false, &|| (80, 24), &|t| *screen.borrow_mut() += t,
                                &mut || Ok(typed.next().map(<[u8]>::to_vec))).unwrap();
            assert!(screen.borrow().ends_with("\x1b[8A\r\x1b[J"), "{:?}", screen.borrow());
            chosen
        };
        assert_eq!(run(&[b"\n"]), Some(0));
        assert_eq!(run(&[b"\x1b[B", b"", b"\x1b[B\n"]), Some(2));
        assert_eq!(run(&[b"\x1b[B", b"\x1b"]), None);
        assert_eq!(run(&[b"\x1b[B"]), None, "no one there any more");
    }
}
