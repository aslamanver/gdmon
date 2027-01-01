use clap::Parser;
use gdmon::accounts::{Accounts, Browser};
use gdmon::auth::{Auth, Client};
use gdmon::config::{self, Config, Deletions, Direction};
use gdmon::drive::{path_of, Drive, HttpDrive};
use gdmon::error::{check_stop, request_stop, Error, Result};
use gdmon::local::Local;
use gdmon::progress::{About, Progress};
use gdmon::reload::Settings;
use gdmon::remote::Remote;
use gdmon::setup;
use gdmon::state::{identity, State, Target, STATE};
use gdmon::sync::{persist, run_once, watch, Choice, Options, Sync};
use gdmon::system;
use gdmon::terminal;
use gdmon::uninstall;
use gdmon::paths::is_inside;
use gdmon::watch::{LocalChanges, Poll, Watcher};
use std::cell::Cell;
use std::fs::File;
use std::io::{IsTerminal, Write};
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};
use std::sync::mpsc::channel;
use std::sync::Arc;
use std::time::{Duration, Instant};

const FILES: &str = "\
Config files (in the synced folder):
  .drive        Settings: account and folder_id (required), direction, deletions, parallel,
                interval, recovery_days, ignore. Command-line options override them
  .driveignore  Files and folders that should not be synced, one per line (optional)
Both files stay on this computer and are never synced.

Which way to sync (--direction, or direction in .drive):
  both        Changes go both ways
  upload      Only from this computer to Drive. Files here are never changed
  download    Only from Drive to this computer. Files on Drive are never changed
  With upload or download:
  - Changes on the other side stay as they are, and you are told about them.
  - Deletions go the same way only, and only with --deletions always.
  - If both sides changed a file, you choose with --resolve. That may change either side.
  - Back to both: you choose with --resolve what to do about earlier changes.
  Example, a backup that never changes the files here:
    gdmon --apply --direction upload --deletions always

Google accounts:
  Each folder syncs with one account, which you choose with --setup. Folders with
  different accounts can be synced at the same time, each in its own terminal.

What is not synced:
  All three lists count: --ignore, ignore in .drive, and .driveignore.
  If they disagree, --ignore wins, then .drive, then .driveignore.
    node_modules   every file or folder with this name
    *.log          everything that ends with .log
    !keep.log      sync it, although another line says to ignore it";

/// GDMon (Google Drive Monitor) syncs a local folder with Google Drive: both ways, upload only or download only. Shows a preview unless you add --apply.
#[derive(Parser)]
#[command(version, after_help = FILES)]
struct Args {
    /// Folder to sync
    #[arg(default_value = ".")]
    local_folder: PathBuf,
    /// Set up this folder, or see and change its settings
    #[arg(long, conflicts_with_all = ["apply", "once", "resolve"])]
    setup: bool,
    /// Sync for real (without it, only a preview)
    #[arg(long)]
    apply: bool,
    /// Which way to sync: both, upload (only to Drive) or download (only from Drive) [default: both]
    #[arg(long, value_enum, value_name = "WAY", hide_possible_values = true)]
    direction: Option<Direction>,
    /// Sync deletions too: never or always [default: never]
    #[arg(long, value_enum, value_name = "MODE", hide_possible_values = true)]
    deletions: Option<Deletions>,
    /// List every file instead of a progress bar
    #[arg(long)]
    verbose: bool,
    /// Sync once and exit
    #[arg(long)]
    once: bool,
    /// How often to check Drive [default: 5]
    #[arg(long, value_name = "SECONDS")]
    interval: Option<f64>,
    /// Max files to transfer at once, 1-200 [default: auto]
    #[arg(long, value_name = "N", value_parser = clap::value_parser!(u8).range(1..=i64::from(config::MAX_PARALLEL)))]
    parallel: Option<u8>,
    /// Don't sync files or folders with this name, such as 'node_modules' or '*.log'.
    /// Start with ! to sync one anyway: '!node_modules'
    #[arg(long, value_name = "PATTERN")]
    ignore: Vec<String>,
    /// Resolve conflicts in a file or folder: keep local, remote or both
    #[arg(long, num_args = 2, value_names = ["PATH", "KEEP"], action = clap::ArgAction::Append)]
    resolve: Vec<String>,
    /// Days to keep deleted or replaced files, 0 = forever [default: 3]
    #[arg(long, value_name = "DAYS")]
    recovery_days: Option<u32>,
    /// Choose a Google account to sign out on this computer
    #[arg(long, conflicts_with_all = ["apply", "once", "resolve", "setup"])]
    sign_out: bool,
    /// Remove GDMon from this computer. Asks first. Your synced files stay
    #[arg(long, conflicts_with_all = ["local_folder", "apply", "once", "resolve", "setup", "sign_out"])]
    uninstall: bool,
}

const BUSY: &str = "This folder is already being synced by another GDMon";

/// How a run ended.
enum End {
    /// True means that all is well.
    Done(bool),
    /// The settings changed: start again.
    Reload,
}

impl Args {
    /// The same options for starting again. Conflicts were settled only for the first time.
    fn again(&self) -> Vec<OsString> {
        let Args { local_folder, setup: _, apply, direction, deletions, verbose, once, interval, parallel, ignore, resolve: _, recovery_days, sign_out: _, uninstall: _ } = self;
        let mut again: Vec<OsString> = Vec::new();
        for (name, on) in [("--apply", apply), ("--verbose", verbose), ("--once", once)] {
            again.extend(on.then(|| name.into()));
        }
        let deletions = deletions.map(|d| d.name().to_string());
        for (name, value) in [("direction", direction.map(|d| d.name().to_string())), ("deletions", deletions), ("interval", interval.map(|n| n.to_string())),
                              ("parallel", parallel.map(|n| n.to_string())), ("recovery-days", recovery_days.map(|n| n.to_string()))] {
            again.extend(value.map(|v| format!("--{name}={v}").into()));
        }
        again.extend(ignore.iter().map(|pattern| format!("--ignore={pattern}").into()));
        again.extend(["--".into(), local_folder.into()]);
        again
    }

    // What was typed counts first, then the .drive file.
    fn copies_deletions(&self, settings: &Config) -> Deletions {
        self.deletions.or(settings.deletions).unwrap_or(Deletions::Never)
    }

    fn goes(&self, settings: &Config) -> Direction {
        self.direction.or(settings.direction).unwrap_or_default()
    }

    fn keeps_days(&self, settings: &Config) -> u32 {
        self.recovery_days.or(settings.recovery_days).unwrap_or(3)
    }
}

fn sleep(time: Duration) -> Result<()> {
    let end = Instant::now() + time;
    while Instant::now() < end {
        check_stop()?;
        std::thread::sleep(Duration::from_millis(100).min(end.saturating_duration_since(Instant::now())));
    }
    check_stop()
}

fn ask_deletions(_: usize, _: usize) -> bool {
    if !std::io::stdin().is_terminal() {
        return false;
    }
    print!("  Type 'delete' to allow, or press Enter to keep them: ");
    let _ = std::io::stdout().flush();
    let mut answer = String::new();
    let read = std::io::stdin().read_line(&mut answer);
    read.is_ok() && check_stop().is_ok() && answer.trim().eq_ignore_ascii_case("delete")
}

fn no_folder(account: &str) -> String {
    format!("Drive folder not found, or {account} cannot open it.\n\
             Run gdmon --setup to choose another folder or Google account.")
}

/// Can we ask with the arrow keys?
fn can_ask() -> bool {
    terminal::can_draw() && terminal::is_ours()
}

/// The accounts, with a browser that waits until it is `cancelled`.
fn with_accounts<T>(client: &Client, how: &str, cancelled: &dyn Fn() -> Result<bool>, work: impl FnOnce(&Accounts) -> Result<T>) -> Result<T> {
    work(&Accounts { home: config::home(), client, google: &Browser { client, how, cancelled } })
}

const CTRL_C: &str = "Press Ctrl+C to cancel.";

fn wait_for_browser() -> Result<bool> {
    sleep(Duration::from_millis(100)).map(|()| false)
}

/// Take over the login of an earlier version, if there is one.
fn take_over(accounts: &Accounts, attempts: Option<u32>) -> Result<()> {
    if !persist(attempts, &sleep, || accounts.take_over())? {
        println!("Your Google sign-in has expired. Please sign in again.");
    }
    Ok(())
}

/// The accounts for the questions of setup.
struct Choices<'a> {
    accounts: &'a Accounts<'a>,
    /// The Drive folder from before, to ask for in time.
    folder: String,
}

impl setup::Accounts for Choices<'_> {
    fn list(&self) -> Result<Vec<String>> {
        self.accounts.list()
    }

    fn saved(&self, email: &str) -> Result<Option<setup::Session>> {
        Ok(self.accounts.saved(email)?.map(|auth| self.session(auth)))
    }

    fn sign_in(&self, email: Option<&str>) -> Result<setup::Opened> {
        Ok(match self.accounts.sign_in(email) {
            Ok(Some(auth)) => setup::Opened::Yes(self.session(auth)),
            Ok(None) => setup::Opened::No(String::new()),
            Err(Error::Temporary(_)) => setup::Opened::No("No connection. Try again.".into()),
            Err(Error::Stopped) => return Err(Error::Stopped),
            Err(e) => setup::Opened::No(e.to_string()),
        })
    }
}

impl Choices<'_> {
    fn session(&self, auth: Auth) -> setup::Session {
        let account = auth.user().1;
        let drive: Arc<dyn Drive> = Arc::new(HttpDrive::new(auth));
        let early = setup::Early::start(&drive, &self.folder);
        setup::Session { account, drive, early }
    }
}

/// Ask for the settings, with the arrow keys.
fn set_up(root: &Path, color: bool) -> Result<bool> {
    if !can_ask() {
        return Err(Error::fatal("--setup needs a terminal, to choose with the arrow keys"));
    }
    let folder = config::saved(root)?.folder_id; // complain about the file before signing in
    let client = Client::load(&config::credentials())?;
    with_accounts(&client, "Press Esc to cancel.", &esc_pressed, |accounts| {
        take_over(accounts, Some(5))?;
        let choices = Choices { accounts, folder };
        in_window(color, |console| setup::run(root, &choices, console))
    })
}

/// Have an account chosen for a folder that has none yet. None if the user would rather not.
fn choose_account(accounts: &Accounts, folder: &str, color: bool) -> Result<Option<String>> {
    let choices = Choices { accounts, folder: folder.into() };
    let chosen = in_window(color, |console| setup::ask_first_account(console, &choices))?;
    Ok(chosen.map(|session| session.account))
}

/// Have an account chosen, and remove its login.
fn sign_out(color: bool) -> Result<bool> {
    if !can_ask() {
        return Err(Error::fatal("--sign-out needs a terminal, to choose with the arrow keys"));
    }
    let client = Client::load(&config::credentials())?;
    with_accounts(&client, CTRL_C, &wait_for_browser, |accounts| {
        take_over(accounts, Some(1))?;
        let emails = accounts.list()?;
        if emails.is_empty() {
            println!("No Google account is signed in.");
            return Ok(true);
        }
        let Some(email) = in_window(color, |console| setup::ask_sign_out(console, &emails))? else {
            println!("Nothing was changed.");
            return Ok(false);
        };
        accounts.sign_out(&email)?;
        println!("{email} is signed out on this computer.\n\
                  Your files and settings stay as they are. Folders that use this account stop syncing.\n\
                  To use it again, run gdmon --setup in one of them.");
        Ok(true)
    })
}

/// Remove the program, and what else the user wants to be gone.
fn remove(color: bool) -> Result<bool> {
    let found = uninstall::look(&config::home(), system::installed())?;
    let say = |line: &str| println!("{line}");
    if !found.asks() {
        return found.remove(&uninstall::Wanted::default(), false, &say);
    }
    if !can_ask() {
        return Err(Error::fatal("--uninstall needs a terminal, to choose with the arrow keys"));
    }
    let Some(wanted) = in_window(color, |console| found.ask(console))? else {
        println!("Nothing was changed.");
        return Ok(false);
    };
    found.remove(&wanted, color && terminal::can_draw(), &say)
}

/// Was Esc pressed? Waits a moment for it. The keyboard is quiet at that time.
fn esc_pressed() -> Result<bool> {
    check_stop()?;
    Ok(terminal::typed()?.is_none_or(|typed| setup::keys(&typed).contains(&setup::Key::Cancel)))
}

/// Ask something with the arrow keys.
fn in_window<T>(color: bool, ask: impl FnOnce(&setup::Console) -> Result<T>) -> Result<T> {
    // In a window of its own, so that the questions do not stay in the terminal.
    terminal::window(true);
    terminal::quiet(true);
    let used = Cell::new(0);
    let clear = || {
        terminal::write("\x1b[H\x1b[J\n");
        used.set(1);
    };
    clear();
    let done = ask(&setup::Console {
        say: &|text| {
            terminal::write(&format!("{text}\n"));
            used.set(used.get() + 1 + text.matches('\n').count());
        },
        clear: &clear,
        choose: &|menu| {
            // Forget what was pressed before the question could be seen.
            terminal::quiet(false);
            terminal::quiet(true);
            // Keep what is above the list in the window, if there is room for both.
            let room = || {
                let (columns, rows) = terminal::size();
                (columns, rows.saturating_sub(used.get()).max(rows.min(10)))
            };
            setup::choose(menu, color, &room, &terminal::write, &mut || Ok(terminal::typed()?))
        },
        edit: &system::open_in_editor,
        color,
    });
    terminal::quiet(false);
    terminal::window(false);
    if matches!(done, Err(Error::Stopped)) {
        terminal::quit(130); // Ctrl+C is a normal way to leave, with nothing more to say
    }
    done
}

/// The login for this folder: the saved one, or a new one if it is no longer good.
fn sign_in(accounts: &Accounts, account: &str, again: bool, attempts: Option<u32>) -> Result<Auth> {
    if again {
        let auth = persist(attempts, &sleep, || accounts.sign_in(Some(account)))?;
        return auth.ok_or(Error::Stopped);
    }
    accounts.saved(account)?.ok_or_else(|| Error::fatal(format!(
        "This folder uses {account}, which is signed out.\nRun gdmon --setup to sign in again or choose another account.")))
}

fn start(args: Args) -> Result<End> {
    let usage = |text: &str| Err(Error::fatal(text));
    let color = std::env::var_os("NO_COLOR").is_none_or(|v| v.is_empty());
    if args.sign_out {
        return sign_out(color).map(End::Done);
    }
    if args.uninstall {
        return remove(color).map(End::Done);
    }
    if !args.local_folder.symlink_metadata().is_ok_and(|m| m.is_dir()) {
        return usage("the local folder must exist and must not be a symlink");
    }
    let mut resolve = Vec::new();
    for pair in args.resolve.chunks(2) {
        resolve.push((pair[0].clone(), match pair[1].as_str() {
            "local" => Choice::Local,
            "remote" => Choice::Remote,
            "both" => Choice::Both,
            _ => return usage("--resolve choice must be local, remote or both"),
        }));
    }

    let root = args.local_folder.canonicalize()?;
    let root_text = root.to_str().ok_or_else(|| Error::fatal("the local folder path is not valid text"))?;
    if args.setup {
        return set_up(&root, color).map(End::Done);
    }
    let (settings, mut watched) = Settings::load(&root)?;
    let (deletions, recovery_days) = (args.copies_deletions(&settings), args.keeps_days(&settings));
    let direction = args.goes(&settings);
    let interval = args.interval.or(settings.interval).unwrap_or(5.0);
    let parallel = args.parallel.or(settings.parallel).unwrap_or(config::MAX_PARALLEL);
    if !(1.0..=86400.0).contains(&interval) {
        return usage("--interval must be between 1 and 86400 seconds");
    }
    let (credentials, base) = (config::credentials(), config::state());
    for file in [&credentials, &config::home().join("accounts")] {
        if is_inside(file, &root) {
            return usage("sign-in files must be kept outside the synced folder, or they could be uploaded");
        }
    }
    system::allow_open_files(100 + 3 * u32::from(parallel));
    let attempts = (args.once || !args.apply).then_some(5);
    let client = Client::load(&credentials)?;
    if args.verbose {
        println!("Using {}.", client.source);
    }
    let (mut drive, folder) = with_accounts(&client, CTRL_C, &wait_for_browser, |accounts| {
        take_over(accounts, attempts)?;
        let (mut account, mut again) = (settings.account.clone(), false);
        if account.is_empty() {
            if !can_ask() {
                return Err(Error::fatal("No Google account is chosen for this folder yet.\nRun gdmon --setup to choose one."));
            }
            account = choose_account(accounts, &settings.folder_id, color)?.ok_or(Error::Stopped)?;
        }
        loop {
            let drive = HttpDrive::new(sign_in(accounts, &account, again, attempts)?);
            // Look the ID up, because "root" is an alias that never appears as a parent.
            match persist(attempts, &sleep, || drive.get(&settings.folder_id)) {
                Err(Error::Auth(why)) if can_ask() && !again => {
                    println!("{why}. Please sign in again.");
                    again = true;
                }
                folder => {
                    let folder = folder?.filter(|f| f.is_folder() && !f.trashed);
                    return Ok((drive, folder.ok_or_else(|| Error::fatal(no_folder(&account)))?));
                }
            }
        }
    })?;
    let (user, email) = drive.account();
    if settings.account.is_empty() {
        // Only now is it certain that it can be used for this folder.
        config::save(&root, &[("account", Some(email.clone()))])?;
        watched = Settings::load(&root)?.1;
    }

    let identity_now = identity(root_text, &folder.id, &user);
    let state_dir = base.join(&identity_now);
    let mark = identity(root_text, "", "");
    let target = Target::new(base.join(format!("{mark}.target")));
    let anew = target.is_new(&identity_now);
    if is_inside(&state_dir, &root) {
        return usage("the state folder cannot be inside the synced folder");
    }

    let mut _locks = None; // held until the program ends
    if args.apply {
        system::private_folder(&state_dir)?;
        if args.verbose {
            println!("State and recovery copies: {}", state_dir.display());
        }
        let file = File::options().write(true).create(true).truncate(false).open(state_dir.join("lock"))?;
        // Only protects against programs using the same state folder.
        if file.try_lock().is_err() {
            return usage(BUSY);
        }
        // The one above is only for this account and Drive folder.
        let Some(only) = target.begin(&identity_now, &state_dir)? else { return usage(BUSY) };
        _locks = Some((file, only));
        target.name(system::plain(root_text));
        let (logs, name) = (config::logs(), format!("{mark}.log"));
        let _ = std::fs::remove_file(config::home().join("google-limits.log")); // from before each folder had its own
        let _ = std::fs::remove_file(logs.join(&name)); // from the last run
        system::private_folder(&logs)?;
        drive.log = Some((logs.join(name), format!("Local folder: {}\nGoogle account: {email}\n", system::plain(root_text))));
    }

    let drive = Arc::new(drive);
    let id = folder.id.clone();
    let about = About { account: email, local: config::short(&root), remote: folder.name.clone(),
                        direction, deletions: deletions != Deletions::Never, ..About::default() };
    // Takes a request for each folder above, and one for the storage, so do not wait
    // long for them.
    let (path, above, (found, wait)) = (about.path.clone(), drive.clone(), channel());
    let (storage, account, told) = (about.storage.clone(), drive.clone(), found.clone());
    let ask_storage = move || {
        let (storage, account, told) = (storage.clone(), account.clone(), told.clone());
        std::thread::spawn(move || {
            if let Ok((used, Some(limit))) = account.storage() {
                *storage.lock().unwrap() = Some((used, limit));
            }
            let _ = told.send(());
        });
    };
    ask_storage();
    std::thread::spawn(move || {
        let _ = path.set(path_of(&*above, &folder));
        let _ = found.send(());
    });
    let until = Instant::now() + Duration::from_secs(2);
    for _ in 0..2 {
        let _ = wait.recv_timeout(until.saturating_duration_since(Instant::now()));
    }
    // What is below the account's line, because that one is kept up to date.
    let mut printed = Vec::new();
    let mut say = |text: String| {
        println!("{text}");
        printed.push(text);
    };
    println!();
    about.printed(usize::MAX, color && terminal::can_draw()).into_iter().for_each(&mut say);
    say(String::new());
    if !args.apply {
        println!("Preview only, no changes made. Use --apply to sync.");
    }

    if anew {
        say("The Google account or Drive folder is another one than last time, so this starts like a first sync.\n".into());
    }
    // A preview must not remove the old state, only leave it out.
    let state = State::open(&state_dir.join(if anew && !args.apply { "none" } else { STATE }), args.apply)?;
    let settle = Duration::from_secs(if args.apply { 1 } else { 0 });
    let every = Duration::from_secs_f64(interval);
    // Start watching before the first scan, so that no change falls in between.
    let mut noticed = None;
    let mut changes: Option<Box<dyn LocalChanges>> = (args.apply && !args.once).then(|| {
        match Watcher::start(&root, settle) {
            Ok(watcher) => {
                noticed = Some(watcher.noticed.clone());
                Box::new(watcher) as Box<dyn LocalChanges>
            }
            Err(e) => {
                say(format!("Cannot watch for local changes ({e}); checking every {interval}s instead."));
                Box::new(Poll)
            }
        }
    });
    let local = Local::new(&root, &state_dir.join("recovery"), settle)?;
    if args.apply {
        local.clean_recovery(recovery_days);
    }
    let mut sync = Sync::new(local, Remote::new(drive, &id), state, Options {
        apply: args.apply,
        direction,
        delete: deletions != Deletions::Never,
        ignore: settings.ignore.into_iter().chain(args.ignore).collect(), // what was typed counts most
        resolve,
        parallel: usize::from(parallel),
        delete_wait: Duration::from_secs(if args.apply { 3 } else { 0 }),
        confirm: Box::new(ask_deletions),
        out: Box::new(|text| println!("{text}")),
    });
    let cache = state_dir.join("drive-cache");
    if args.apply {
        let _ = std::fs::rename(state_dir.join("drive-list"), &cache); // its name in an earlier version
    }
    sync.remote.remember(cache, args.apply);
    // For every Drive folder, because the rules belong to the local one.
    sync.rules_mark = Some(base.join(format!("{mark}.rules")));
    // Nothing asks before many deletions at the moment.
    sync.yes = deletions == Deletions::Always;
    sync.name_symlinks = args.verbose;
    sync.watching = args.apply && !args.once;
    sync.remote.background = sync.watching;
    if let Some(noticed) = noticed {
        sync.noticed = noticed;
    }
    if args.apply && !args.verbose && terminal::can_draw() {
        let mut progress = Progress::new(Box::new(terminal::draw), Box::new(terminal::size));
        if terminal::is_ours() {
            progress.window = Some(Box::new(terminal::window));
        }
        progress.about = Some(about);
        progress.begin_below(&printed);
        progress.ask_storage = Some(Box::new(ask_storage));
        progress.turn = Some(terminal::draw);
        progress.quiet = Some(terminal::quiet);
        progress.color = color;
        sync.progress = Some(progress);
    }
    let result = match &mut changes {
        Some(changes) => {
            sync.settings = Some(watched);
            watch(&mut sync, changes.as_mut(), every, &sleep).map(Err)
        }
        None => run_once(&mut sync, &sleep).map(Ok),
    };
    sync.end();
    Ok(match result? {
        Ok(well) => End::Done(well),
        Err(news) => {
            sync.out_timed(&news);
            End::Reload
        }
    })
}

fn main() -> ExitCode {
    let args = Args::parse();
    terminal::close_on_crash();
    // The first Ctrl+C stops at a safe point; a second one stops at once.
    let _ = ctrlc::set_handler(|| {
        if request_stop() {
            terminal::quit(130);
        }
    });
    let again = args.again();
    // By then everything is saved and closed, and the lock is released.
    let outcome = start(args).and_then(|end| match end {
        End::Done(well) => Ok(well),
        End::Reload => {
            check_stop()?;
            let mut command = Command::new(std::env::current_exe()?);
            command.args(again);
            let error = system::replace_with(command);
            Err(Error::fatal(format!("cannot start again: {error}")))
        }
    });
    match outcome {
        Ok(true) => ExitCode::SUCCESS,
        Ok(false) => ExitCode::from(1),
        Err(Error::Stopped) => {
            println!("\nStopped.");
            ExitCode::from(130)
        }
        Err(Error::Auth(e)) => {
            eprintln!("Stopped: {e}.\nRun gdmon --setup to sign in again.");
            ExitCode::from(2)
        }
        Err(Error::Temporary(e)) => {
            eprintln!("Stopped: Drive is unavailable ({e}).");
            ExitCode::from(2)
        }
        Err(e) => {
            eprintln!("Stopped: {e}");
            ExitCode::from(2)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn starts_again_with_the_same_options() {
        for (options, expected) in [
            ("--apply", "--apply -- ."),
            ("--apply --resolve a local /x/y", "--apply -- /x/y"),
            ("--verbose --apply --direction upload --deletions always --interval 2.5 --parallel 9 --recovery-days 0 --ignore=-a --ignore *.b dir",
             "--apply --verbose --direction=upload --deletions=always --interval=2.5 --parallel=9 --recovery-days=0 --ignore=-a --ignore=*.b -- dir"),
        ] {
            let again = typed(options).again();
            assert_eq!(again, expected.split(' ').collect::<Vec<_>>());
            let args = Args::try_parse_from(std::iter::once("gdmon".into()).chain(again.clone())).unwrap_or_else(|e| panic!("{e}"));
            assert_eq!(args.again(), again, "and once more");
        }
    }

    fn typed(options: &str) -> Args {
        Args::try_parse_from(std::iter::once("gdmon").chain(options.split_whitespace())).unwrap_or_else(|e| panic!("{e}"))
    }

    #[test]
    fn a_missing_folder_leads_to_setup() {
        let text = no_folder("me@x.com");
        assert!(text.contains("me@x.com cannot open it") && text.contains("Run gdmon --setup to choose"));
        assert!(typed("--setup").setup && typed("--sign-out").sign_out);
        assert!(typed("--uninstall").uninstall);
        for wrong in ["--sign-out --apply", "--sign-out --setup", "--uninstall --apply", "--uninstall --sign-out", "--uninstall folder"] {
            assert!(Args::try_parse_from(std::iter::once("gdmon").chain(wrong.split(' '))).is_err());
        }
    }

    #[test]
    fn typed_options_win_over_the_file() {
        use Deletions::*;
        let file = |deletions, recovery_days| Config { deletions, recovery_days, ..Config::default() };
        for (options, in_file, expected) in [
            ("", None, Never), ("", Some(Always), Always), ("", Some(Never), Never),
            ("--deletions never", Some(Always), Never),
            ("--deletions always", None, Always), ("--deletions=always", Some(Never), Always),
        ] {
            assert_eq!(typed(options).copies_deletions(&file(in_file, None)), expected, "{options} {in_file:?}");
        }
        for wrong in [&["--deletions", "yes"][..], &["--deletions", "ask"], &["--deletions"], &["--delete"], &["--no-delete"], &["--yes"]] {
            assert!(Args::try_parse_from([&["gdmon"], wrong].concat()).is_err(), "{wrong:?}");
        }
        for (options, in_file, expected) in [
            ("", None, Direction::Both), ("", Some(Direction::Upload), Direction::Upload),
            ("--direction both", Some(Direction::Upload), Direction::Both), ("--direction=download", None, Direction::Download),
        ] {
            assert_eq!(typed(options).goes(&Config { direction: in_file, ..Config::default() }), expected);
        }
        assert!(Args::try_parse_from(["gdmon", "--direction", "up"]).is_err());
        for (options, in_file, expected) in [("", None, 3), ("", Some(0), 0), ("--recovery-days 7", Some(0), 7), ("--recovery-days 0", Some(9), 0)] {
            assert_eq!(typed(options).keeps_days(&file(None, in_file)), expected);
        }
    }
}
