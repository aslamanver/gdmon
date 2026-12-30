use clap::Parser;
use gdmon::auth::{Auth, Client};
use gdmon::config::{self, Config, Deletions, Direction};
use gdmon::drive::{path_of, Drive, HttpDrive};
use gdmon::error::{check_stop, request_stop, Error, Result};
use gdmon::local::Local;
use gdmon::progress::{About, Progress, LABEL};
use gdmon::reload::Settings;
use gdmon::remote::Remote;
use gdmon::setup;
use gdmon::state::{identity, State};
use gdmon::sync::{persist, run_once, watch, Choice, Options, Sync};
use gdmon::terminal;
use gdmon::watch::{LocalChanges, Poll, Watcher};
use std::cell::Cell;
use std::fs::{DirBuilder, File};
use std::io::{IsTerminal, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::DirBuilderExt;
use std::os::unix::process::CommandExt;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Stdio};
use std::sync::mpsc::channel;
use std::sync::Arc;
use std::time::{Duration, Instant};

const FILES: &str = "\
Config files (in the synced folder):
  .drive        Settings: folder_id (required), direction, deletions, parallel,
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

What is not synced:
  All three lists count: --ignore, ignore in .drive, and .driveignore.
  If they disagree, --ignore wins, then .drive, then .driveignore.
    node_modules   every file or folder with this name
    *.log          everything that ends with .log
    !keep.log      sync it, although another line says to skip it";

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
    /// Sign in to Google again
    #[arg(long)]
    reauth: bool,
}

/// How a run ended.
enum End {
    /// True means that all is well.
    Done(bool),
    /// The settings changed: start again.
    Reload,
}

impl Args {
    /// The same options for starting again. Conflicts were settled and the sign-in
    /// was renewed only for the first time.
    fn again(&self) -> Vec<OsString> {
        let Args { local_folder, setup: _, apply, direction, deletions, verbose, once, interval, parallel, ignore, resolve: _, recovery_days, reauth: _ } = self;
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

/// Each transfer needs a connection and a file, and macOS allows only 256 of
/// both together unless a program asks for more.
fn allow_open_files(wanted: libc::rlim_t) {
    unsafe {
        let mut limit: libc::rlimit = std::mem::zeroed();
        if libc::getrlimit(libc::RLIMIT_NOFILE, &mut limit) == 0 && limit.rlim_cur < wanted {
            limit.rlim_cur = wanted.min(limit.rlim_max);
            libc::setrlimit(libc::RLIMIT_NOFILE, &limit);
        }
    }
}

fn no_folder(account: &str) -> String {
    format!("Drive folder not found, or {account} cannot open it.\n\
             Run gdmon --setup to choose a folder, or gdmon --setup --reauth to use another Google account.")
}

/// Ask for the settings, with the arrow keys.
fn set_up(root: &Path, reauth: bool, color: bool) -> Result<bool> {
    if !terminal::can_draw() || !terminal::is_ours() {
        return Err(Error::fatal("--setup needs a terminal, to choose with the arrow keys"));
    }
    config::saved(root)?; // complain about the file before signing in
    let (client, token) = (Client::load(&config::credentials())?, config::token());
    let mut renew = reauth;
    // Show the settings at once. Whether the login is still good turns out later.
    if let Some(auth) = if reauth { None } else { Auth::saved(&client, &token)? } {
        match ask_settings(root, auth, color) {
            Err(Error::Auth(_)) => {
                println!("Your Google sign-in has expired. Please sign in again.");
                renew = true;
            }
            done => return done,
        }
    }
    let auth = persist(Some(5), &sleep, || Auth::login(&client, &token, renew))?;
    ask_settings(root, auth, color)
}

/// Open a file in the usual text editor, which has a window of its own.
fn open_in_editor(path: &Path) -> bool {
    let mut command = if cfg!(target_os = "macos") { Command::new("open") } else { Command::new("xdg-open") };
    if cfg!(target_os = "macos") {
        command.arg("-t");
    }
    command.arg(path).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).status().is_ok_and(|s| s.success())
}

fn ask_settings(root: &Path, auth: Auth, color: bool) -> Result<bool> {
    let drive: Arc<dyn Drive> = Arc::new(HttpDrive::new(auth));
    let early = setup::Early::start(&drive, &config::saved(root)?.folder_id);
    // In a window of its own, so that the questions do not stay in the terminal.
    terminal::window(true);
    terminal::quiet(true);
    let used = Cell::new(0);
    let clear = || {
        terminal::write("\x1b[H\x1b[J\n");
        used.set(1);
    };
    clear();
    let done = setup::run(root, &*drive, &early, &setup::Console {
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
        edit: &open_in_editor,
        color,
    });
    terminal::quiet(false);
    terminal::window(false);
    if matches!(done, Err(Error::Stopped)) {
        terminal::quit(130); // Ctrl+C is a normal way to leave, with nothing more to say
    }
    done
}

fn start(args: Args) -> Result<End> {
    let usage = |text: &str| Err(Error::fatal(text));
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
    let color = std::env::var_os("NO_COLOR").is_none_or(|v| v.is_empty());
    if args.setup {
        return set_up(&root, args.reauth, color).map(End::Done);
    }
    let (settings, watched) = Settings::load(&root)?;
    let (deletions, recovery_days) = (args.copies_deletions(&settings), args.keeps_days(&settings));
    let direction = args.goes(&settings);
    let interval = args.interval.or(settings.interval).unwrap_or(5.0);
    let parallel = args.parallel.or(settings.parallel).unwrap_or(config::MAX_PARALLEL);
    if !(1.0..=86400.0).contains(&interval) {
        return usage("--interval must be between 1 and 86400 seconds");
    }
    let (credentials, token, base) = (config::credentials(), config::token(), config::state());
    for file in [&credentials, &token] {
        if file.starts_with(&root) || file.parent().and_then(|p| p.canonicalize().ok()).is_some_and(|p| p.starts_with(&root)) {
            return usage("sign-in files must be kept outside the synced folder, or they could be uploaded");
        }
    }
    allow_open_files(100 + 3 * libc::rlim_t::from(parallel));
    let attempts = (args.once || !args.apply).then_some(5);
    let client = Client::load(&credentials)?;
    if args.verbose {
        println!("Using {}.", client.source);
    }
    let auth = persist(attempts, &sleep, || Auth::login(&client, &token, args.reauth))?;
    let mut drive = HttpDrive::new(auth);
    let (user, email) = persist(attempts, &sleep, || drive.user())?;
    // Look the ID up, because "root" is an alias that never appears as a parent.
    let folder = persist(attempts, &sleep, || drive.get(&settings.folder_id))?
        .filter(|f| f.is_folder() && !f.trashed)
        .ok_or_else(|| Error::fatal(no_folder(&email)))?;

    let state_dir = base.join(identity(root_text, &folder.id, &user));
    if state_dir.starts_with(&root) || base.canonicalize().is_ok_and(|b| b.starts_with(&root)) {
        return usage("the state folder cannot be inside the synced folder");
    }

    let mut _lock = None; // held until the program ends
    if args.apply {
        DirBuilder::new().recursive(true).mode(0o700).create(&state_dir)?;
        if args.verbose {
            println!("State and recovery copies: {}", state_dir.display());
        }
        let file = File::options().append(true).create(true).open(state_dir.join("lock"))?;
        // Only protects against programs using the same state folder.
        if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
            return usage("This folder is already being synced by another GDMon");
        }
        _lock = Some(file);
        let log = config::limits_log();
        let _ = std::fs::remove_file(&log); // from the last run
        drive.log = Some(log);
    }

    let drive = Arc::new(drive);
    let id = folder.id.clone();
    let about = About { account: email, local: config::short(&root), remote: folder.name.clone(),
                        direction, deletions: deletions != Deletions::Never, ..About::default() };
    // Takes a request for each folder above, so do not wait long for it.
    let (path, above, (found, wait)) = (about.path.clone(), drive.clone(), channel());
    std::thread::spawn(move || {
        let _ = path.set(path_of(&*above, &folder));
        let _ = found.send(());
    });
    let _ = wait.recv_timeout(Duration::from_secs(2));
    println!();
    for (label, text) in about.lines() {
        println!("  {label:<LABEL$}{text}");
    }
    println!();
    if !args.apply {
        println!("Preview only, no changes made. Use --apply to sync.");
    }

    let state = State::open(&state_dir.join("state.sqlite3"), args.apply)?;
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
                println!("Cannot watch for local changes ({e}); checking every {interval}s instead.");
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
    sync.rules_mark = Some(base.join(format!("{}.rules", identity(root_text, "", ""))));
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
            println!("{}", sync.progress.as_ref().map_or(news.clone(), |p| p.timed(&news)));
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
            let error = Command::new(std::env::current_exe()?).args(again).exec();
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
            ("--apply --resolve a local --reauth /x/y", "--apply -- /x/y"),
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
        for command in ["--setup", "--setup --reauth"] {
            assert!(typed(command).setup, "it can be typed like that");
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
