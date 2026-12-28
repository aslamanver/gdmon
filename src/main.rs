use clap::Parser;
use gdrive_sync::auth::{Auth, Client};
use gdrive_sync::config::{self, Config};
use gdrive_sync::drive::{Drive, HttpDrive};
use gdrive_sync::error::{check_stop, request_stop, Error, Result};
use gdrive_sync::local::Local;
use gdrive_sync::remote::Remote;
use gdrive_sync::state::{identity, State};
use gdrive_sync::sync::{persist, run_once, watch, Choice, Options, Sync};
use gdrive_sync::watch::{LocalChanges, Poll, Watcher};
use std::fs::{DirBuilder, File};
use std::io::{IsTerminal, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::DirBuilderExt;
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;
use std::time::{Duration, Instant};

/// Two-way sync between a local folder and a Google Drive folder.
///
/// Run it inside the folder to sync, or give the path of that folder. Its .drive
/// file holds the settings, one "name = value" per line: folder_id (required),
/// parallel and interval. Options given here win.
///
/// Previews by default. Nothing changes on either side without --apply, and
/// deletions are only copied across when --delete is given as well.
///
/// The .driveignore file in the local folder lists what is not synced: one glob
/// per line, matched against each name and each path from the top folder.
/// Nothing else is ignored, so without this file everything is synced.
#[derive(Parser)]
#[command(version)]
struct Args {
    /// Folder to sync
    #[arg(default_value = ".")]
    local_folder: PathBuf,
    /// Make changes; without this, only preview
    #[arg(long)]
    apply: bool,
    /// Also copy deletions across
    #[arg(long)]
    delete: bool,
    /// Exit after syncing instead of watching
    #[arg(long)]
    once: bool,
    /// Time between checks of Drive; local changes are noticed as they happen [default: 5]
    #[arg(long, value_name = "SECONDS")]
    interval: Option<f64>,
    /// How many files to transfer, or Drive folders to create, at the same time [default: 4]
    #[arg(long, value_name = "N", value_parser = clap::value_parser!(u8).range(1..=16))]
    parallel: Option<u8>,
    /// Ignore pattern for this run only, besides .driveignore; repeatable
    #[arg(long, value_name = "GLOB")]
    ignore: Vec<String>,
    /// Settle a conflict by keeping: local, remote or both; repeatable
    #[arg(long, num_args = 2, value_names = ["PATH", "CHOICE"], action = clap::ArgAction::Append)]
    resolve: Vec<String>,
    /// Keep recovery copies this many days; 0 keeps them forever
    #[arg(long, default_value_t = 30, value_name = "DAYS")]
    recovery_days: u32,
    /// Log in to Google again
    #[arg(long)]
    reauth: bool,
}

fn sleep(time: Duration) -> Result<()> {
    let end = Instant::now() + time;
    while Instant::now() < end {
        check_stop()?;
        std::thread::sleep(Duration::from_millis(100).min(end.saturating_duration_since(Instant::now())));
    }
    check_stop()
}

fn ask_deletions(count: usize, tracked: usize) -> bool {
    if !std::io::stdin().is_terminal() {
        return false;
    }
    print!("{count} of {tracked} tracked items would be deleted. Type 'delete' to allow: ");
    let _ = std::io::stdout().flush();
    let mut answer = String::new();
    let read = std::io::stdin().read_line(&mut answer);
    read.is_ok() && check_stop().is_ok() && answer.trim().eq_ignore_ascii_case("delete")
}

fn start(args: Args) -> Result<bool> {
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
    let settings = Config::load(&root)?;
    let interval = args.interval.or(settings.interval).unwrap_or(5.0);
    let parallel = args.parallel.or(settings.parallel).unwrap_or(4);
    if !(1.0..=86400.0).contains(&interval) {
        return usage("--interval must be between 1 and 86400 seconds");
    }
    let (credentials, token, base) = (config::credentials(), config::token(), config::state());
    for file in [&credentials, &token] {
        if file.starts_with(&root) || file.parent().and_then(|p| p.canonicalize().ok()).is_some_and(|p| p.starts_with(&root)) {
            return usage("the login files cannot be inside the synced folder, where they could be uploaded");
        }
    }
    let attempts = (args.once || !args.apply).then_some(5);
    let client = Client::load(&credentials)?;
    println!("Using {}.", client.source);
    let auth = persist(attempts, &sleep, || Auth::login(&client, &token, args.reauth))?;
    let drive = HttpDrive::new(auth);
    let (user, email) = persist(attempts, &sleep, || drive.user())?;
    // Look the ID up, because "root" is an alias that never appears as a parent.
    let folder = persist(attempts, &sleep, || drive.get(&settings.folder_id))?
        .ok_or_else(|| Error::fatal("Drive folder not found, or this account cannot open it"))?;

    let state_dir = base.join(identity(root_text, &folder.id, &user));
    if state_dir.starts_with(&root) || base.canonicalize().is_ok_and(|b| b.starts_with(&root)) {
        return usage("the state folder cannot be inside the synced folder");
    }
    println!("{root_text}  <->  {} ({email})", folder.name);
    println!("{}", if args.apply { "Syncing." } else { "PREVIEW: nothing will be changed. Use --apply to sync." });

    let mut _lock = None; // held until the program ends
    if args.apply {
        DirBuilder::new().recursive(true).mode(0o700).create(&state_dir)?;
        println!("State and recovery copies: {}", state_dir.display());
        let file = File::options().append(true).create(true).open(state_dir.join("lock"))?;
        // Only protects against programs using the same state folder.
        if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
            return usage("This pair of folders is already being synced");
        }
        _lock = Some(file);
    }

    let state = State::open(&state_dir.join("state.sqlite3"), args.apply)?;
    let settle = Duration::from_secs(if args.apply { 1 } else { 0 });
    let every = Duration::from_secs_f64(interval);
    // Start watching before the first scan, so that no change falls in between.
    let mut changes: Option<Box<dyn LocalChanges>> = (args.apply && !args.once).then(|| {
        match Watcher::start(&root, settle) {
            Ok(watcher) => Box::new(watcher) as Box<dyn LocalChanges>,
            Err(e) => {
                println!("Cannot watch for local changes ({e}); checking every {interval}s instead.");
                Box::new(Poll)
            }
        }
    });
    let local = Local::new(&root, &state_dir.join("recovery"), settle)?;
    if args.apply {
        local.clean_recovery(args.recovery_days);
    }
    let mut sync = Sync::new(local, Remote::new(Arc::new(drive), &folder.id), state, Options {
        apply: args.apply,
        delete: args.delete,
        ignore: args.ignore,
        resolve,
        parallel: usize::from(parallel),
        delete_wait: Duration::from_secs(if args.apply { 3 } else { 0 }),
        confirm: Box::new(ask_deletions),
        out: Box::new(|text| println!("{text}")),
    });
    match &mut changes {
        Some(changes) => watch(&mut sync, changes.as_mut(), every, &sleep).map(|_| true),
        None => run_once(&mut sync, &sleep),
    }
}

fn main() -> ExitCode {
    let args = Args::parse();
    // The first Ctrl+C stops at a safe point; a second one stops at once.
    let _ = ctrlc::set_handler(|| {
        if request_stop() {
            std::process::exit(130);
        }
    });
    match start(args) {
        Ok(true) => ExitCode::SUCCESS,
        Ok(false) => ExitCode::from(1),
        Err(Error::Stopped) => {
            println!("\nStopped.");
            ExitCode::from(130)
        }
        Err(Error::Auth(e)) => {
            eprintln!("Stopped: {e}. Run again with --reauth.");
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
