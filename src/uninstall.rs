//! `--uninstall`: remove the program, and if the user wants that, also what it has saved on
//! this computer. What is in the synced folders always stays.

use crate::accounts::signed_in;
use crate::config::short;
use crate::error::{Error, Result};
use crate::progress::{clean, grouped, GREEN, YELLOW};
use crate::setup::Console;
use crate::state::syncing;
use crate::system::{off_path, on_path, patiently, remove_program};
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

/// Everything of ours in ~/.gdmon, apart from "state". Whatever else is in there, such as
/// the user's own credentials.json, is not ours to delete.
const SAVED: [&str; 7] = ["accounts", "logs", "secret.key", "logins.lock", "token.enc", "token.json", "google-limits.log"];
const STATES: &str = "state";
const RECOVERY: &str = "recovery";

/// On a Mac, the program is in this app in ~/.gdmon, and what is in PATH is a link to it.
const APP: &str = "GDMon.app";

/// What removes the program if Homebrew installed it.
const BREW: &str = "brew uninstall gdmon";

const CONNECTIONS: &str = "https://myaccount.google.com/connections";

/// What there is to remove.
#[derive(Debug)]
pub struct Found {
    home: PathBuf,
    program: PathBuf,
    /// The app that the program is in, on a Mac.
    app: Option<PathBuf>,
    /// Homebrew installed the program, and removes it. Only what is saved is for us.
    brew: bool,
    /// Where the installer added the program to PATH.
    path: Vec<String>,
    /// Other programs are in the same folder, and need it in PATH too.
    shared: bool,
    accounts: Vec<String>,
    /// There is something in ~/.gdmon.
    saved: bool,
    /// Recovery copies: how many files, and their size.
    copies: (usize, u64),
}

/// What the user wants to be removed besides the program.
#[derive(Debug, Default, PartialEq)]
pub struct Wanted {
    saved: bool,
    copies: bool,
}

/// How many files are in this folder and those in it, and their size.
fn count(folder: &Path) -> (usize, u64) {
    let (mut files, mut bytes, mut folders) = (0, 0, vec![folder.to_path_buf()]);
    while let Some(folder) = folders.pop() {
        for item in fs::read_dir(folder).into_iter().flatten().flatten() {
            match item.metadata() {
                Ok(about) if about.is_dir() => folders.push(item.path()),
                about => (files, bytes) = (files + 1, bytes + about.map_or(0, |about| about.len())),
            }
        }
    }
    (files, bytes)
}

/// What is directly in this folder. Nothing if it does not exist.
fn inside(folder: &Path) -> Result<Vec<PathBuf>> {
    match fs::read_dir(folder) {
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(Vec::new()),
        items => Ok(items?.map(|item| item.map(|item| item.path())).collect::<std::io::Result<_>>()?),
    }
}

fn named(path: &Path, name: &str) -> bool {
    path.file_name().is_some_and(|n| n == name)
}

/// Delete a file or a folder with all that is in it. A link is deleted, not what it leads to.
fn delete(path: &Path) -> Result<()> {
    let done = match path.symlink_metadata() {
        Ok(about) if about.is_dir() => patiently(|| fs::remove_dir_all(path)),
        Ok(_) => patiently(|| fs::remove_file(path)),
        Err(e) => Err(e),
    };
    match done {
        Err(e) if e.kind() != ErrorKind::NotFound => Err(Error::fatal(format!("cannot delete {}: {e}", short(path)))),
        _ => Ok(()),
    }
}

/// Delete what is saved in ~/.gdmon, the recovery copies, or both.
fn clear(home: &Path, wanted: &Wanted) -> Result<()> {
    let states = home.join(STATES);
    for state in inside(&states)? {
        // Beside the folders there are small files, which belong to what is saved.
        if !state.symlink_metadata()?.is_dir() {
            if wanted.saved {
                delete(&state)?;
            }
            continue;
        }
        for item in inside(&state)? {
            if if named(&item, RECOVERY) { wanted.copies || count(&item).0 == 0 } else { wanted.saved } {
                delete(&item)?;
            }
        }
        if wanted.saved {
            let _ = fs::remove_dir(&state); // unless something is left in it
        }
    }
    if wanted.saved {
        for name in SAVED {
            delete(&home.join(name))?;
        }
        // Both stay if something else is in them.
        let _ = fs::remove_dir(states);
        let _ = fs::remove_dir(home);
    }
    Ok(())
}

fn size(bytes: u64) -> String {
    match bytes {
        0..1_000_000 => format!("{} KB", bytes.div_ceil(1000)),
        1_000_000..1_000_000_000 => format!("{} MB", (bytes + 500_000) / 1_000_000),
        _ => format!("{:.1} GB", bytes as f64 / 1e9),
    }
}

/// An error if it is still in use.
fn nothing_runs(home: &Path) -> Result<()> {
    let running = syncing(&home.join(STATES))?;
    if running.is_empty() {
        return Ok(());
    }
    let what = if running.len() == 1 { "a folder".into() } else { format!("{} folders", running.len()) };
    let known: String = running.iter().flatten().map(|name| format!("\n  {}", clean(&short(Path::new(name))))).collect();
    Err(Error::fatal(format!("GDMon is still syncing {what}{}{known}\nStop it with Ctrl+C there, then run gdmon --uninstall again.",
                             if known.is_empty() { "." } else { ":" })))
}

/// Is this, without links, a program that Homebrew installed?
fn brewed(program: &Path) -> bool {
    let names: Vec<_> = program.iter().collect();
    names.windows(2).any(|pair| pair[0] == "Cellar" && pair[1] == "gdmon")
}

/// See what there is. `program` is where the installer puts it. Changes nothing.
pub fn look(home: &Path, program: Option<PathBuf>) -> Result<Found> {
    let this = std::env::current_exe()?;
    // One from elsewhere, such as from a package manager, is not for us to delete.
    let program = program.filter(|p| matches!((p.canonicalize(), this.canonicalize()), (Ok(one), Ok(other)) if one == other));
    let brew = program.is_none() && this.canonicalize().is_ok_and(|this| brewed(&this));
    let Some(program) = program.or_else(|| brew.then(|| this.clone())) else {
        return Err(Error::fatal(format!("this GDMon was not installed with install.sh, so remove it the way you installed it. It is here:\n  {}", short(&this))));
    };
    nothing_runs(home)?;
    let app = home.join(APP);
    let app = (!brew && matches!((app.canonicalize(), this.canonicalize()), (Ok(app), Ok(this)) if this.starts_with(&app))).then_some(app);
    // What the installer leaves for a moment does not count as another program.
    let other = |path: &PathBuf| !path.file_name().is_some_and(|n| n.to_str().is_some_and(|n| n == ".DS_Store" || n.starts_with(".gdmon-") || n.starts_with("gdmon-old-")));
    let shared = !brew && inside(program.parent().unwrap_or(home))?.iter().any(|path| *path != program && other(path));
    let states = inside(&home.join(STATES))?;
    let copies = states.iter().map(|state| count(&state.join(RECOVERY))).fold((0, 0), |sum, one| (sum.0 + one.0, sum.1 + one.1));
    Ok(Found {
        path: if brew { Vec::new() } else { on_path(&program) },
        brew, shared, copies, program, app,
        accounts: signed_in(home).unwrap_or_default(),
        saved: !states.is_empty() || SAVED.iter().any(|name| home.join(name).symlink_metadata().is_ok()),
        home: home.into(),
    })
}

impl Found {
    fn copies_text(&self) -> String {
        let (files, bytes) = self.copies;
        format!("{} {} ({})", grouped(files), if files == 1 { "file" } else { "files" }, size(bytes))
    }

    /// Is there something to choose? If not, `remove` may be called right away.
    pub fn asks(&self) -> bool {
        !self.brew || self.saved || self.copies.0 > 0
    }

    /// None if the user would rather not. Nothing is removed before all is answered.
    pub fn ask(&self, console: &Console) -> Result<Option<Wanted>> {
        let say = console.say;
        if self.brew {
            say("  GDMon was installed with Homebrew. This removes only what it has saved on\n  this computer. Homebrew removes the program afterwards.");
        } else {
            say("  This removes:");
            say(&format!("    Program   {}", short(&self.program)));
            if let Some(app) = &self.app {
                say(&format!("    App       {}", short(app)));
            }
        }
        for file in self.path.iter().filter(|_| !self.shared) {
            say(&format!("    PATH      the GDMon entry in {}", short(Path::new(file))));
        }
        say("\n  Your synced files stay on this computer and on Google Drive, and so do\n  the settings in those folders (.drive and .driveignore).");
        let question = format!("Uninstall GDMon {}?", env!("CARGO_PKG_VERSION"));
        if !self.brew && console.one_of(&question, [("Cancel", "change nothing"), ("Uninstall", "")])? != Some(1) {
            return Ok(None);
        }
        let mut wanted = Wanted::default();
        if self.saved {
            if !self.brew {
                (console.clear)();
            }
            if !self.accounts.is_empty() {
                if self.brew {
                    say("");
                }
                say("  Signed in on this computer:");
                self.accounts.iter().for_each(|email| say(&format!("    {}", clean(email))));
            }
            let answers = [("Keep them", "if you may install GDMon again"), ("Remove them", "you will have to sign in again")];
            let question = if self.brew { "Remove your sign-ins, sync history and logs?" } else { "Also remove your sign-ins, sync history and logs?" };
            let Some(at) = console.one_of(question, answers)? else { return Ok(None) };
            wanted.saved = at == 1;
        }
        if self.copies.0 > 0 {
            if self.brew && !self.saved { say("") } else { (console.clear)() }
            say(&format!("  GDMon still has copies of {} that it deleted or\n  replaced on this computer.", self.copies_text()));
            let place = format!("in {}", short(&self.home.join(STATES)));
            let Some(at) = console.one_of("What should happen to these copies?", [("Keep them", &place), ("Delete them", "this cannot be undone")])? else { return Ok(None) };
            wanted.copies = at == 1;
        }
        Ok(Some(wanted))
    }

    /// Do it, and say what was done. False if something could not be removed.
    pub fn remove(&self, wanted: &Wanted, color: bool, say: &dyn Fn(&str)) -> Result<bool> {
        nothing_runs(&self.home)?; // one may have been started since
        let mark = |code: &str, mark: &str| if color { format!("\x1b[{code}m{mark}\x1b[0m") } else { mark.into() };
        let well = std::cell::Cell::new(true);
        let step = |done: Result<()>, text: &str| match done {
            Ok(()) => say(&format!("{} {text} removed", mark(GREEN, "✓"))),
            Err(e) => {
                well.set(false);
                say(&format!("{} {text} not removed: {e}", mark("31", "✗")));
            }
        };
        // The program first: if that fails, nothing else is lost.
        if !self.brew {
            if let Err(e) = remove_program(&self.program) {
                return Err(Error::fatal(format!("cannot remove {}: {e}\nNothing was changed.", short(&self.program))));
            }
            step(Ok(()), "Program");
            if let Some(app) = &self.app {
                step(delete(app), "App");
                let _ = fs::remove_dir(&self.home); // unless something is saved in it
            }
        }
        if !self.path.is_empty() {
            if self.shared {
                say(&format!("{} PATH entry kept, because other programs are in {} too", mark(YELLOW, "·"), short(self.program.parent().unwrap_or(&self.program))));
            } else {
                step(off_path(&self.program), "PATH entry");
            }
        }
        let text = match (wanted.saved, wanted.copies) {
            (true, true) => format!("Sign-ins, sync history, logs and copies of {}", self.copies_text()),
            (true, false) => "Sign-ins, sync history and logs".into(),
            (false, true) => format!("Copies of {}", self.copies_text()),
            (false, false) => String::new(),
        };
        if !text.is_empty() {
            step(clear(&self.home, wanted), &text);
        }
        let mut kept = Vec::new();
        kept.extend((self.saved && !wanted.saved).then(|| "sign-ins, sync history and logs".to_string()));
        kept.extend((self.copies.0 > 0 && !wanted.copies).then(|| format!("copies of {}", self.copies_text())));
        if !kept.is_empty() {
            say(&format!("{} Kept in {}: {}", mark(YELLOW, "·"), short(&self.home), kept.join(", ")));
        }
        if wanted.saved && !self.accounts.is_empty() {
            say(&format!("\nGDMon can still be listed in your Google account. To remove it there:\n  {CONNECTIONS}"));
        }
        if self.brew {
            say(&format!("\nTo remove the program, run:\n  {BREW}"));
        }
        Ok(well.get())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::setup::{Key, Menu};
    use std::cell::RefCell;

    /// A ~/.gdmon in use: two synced folders, one of them with recovery copies.
    fn home() -> tempfile::TempDir {
        let home = tempfile::tempdir().unwrap();
        for (file, text) in [("accounts/a.enc", "x"), ("logs/1.log", "x"), ("secret.key", "x"), ("logins.lock", ""), ("state/1.target", "a"), ("state/1.folder", "/f"),
                             ("state/a/state.sqlite3", "x"), ("state/a/recovery/20270101-000000-ab/deep/one.txt", "12345"), ("state/a/recovery/20270101-000001-ab/two.txt", "123"),
                             ("state/b/state.sqlite3", "x")] {
            let file = home.path().join(file);
            fs::create_dir_all(file.parent().unwrap()).unwrap();
            fs::write(file, text).unwrap();
        }
        fs::create_dir_all(home.path().join("state/b/recovery/20270101-000000-ab")).unwrap();
        home
    }

    fn found(home: &Path) -> Found {
        let states = home.join("state");
        Found { home: home.into(), program: home.join("bin/gdmon"), app: None, brew: false, path: vec!["/home/.zshrc".into()], shared: false,
                accounts: vec!["a@x.com".into()], saved: states.exists(), copies: count(&states.join("a/recovery")) }
    }

    fn files(folder: &Path) -> Vec<String> {
        let mut all: Vec<String> = Vec::new();
        for item in inside(folder).unwrap() {
            let name = item.file_name().unwrap().to_str().unwrap().to_string();
            match item.is_dir() {
                true => all.extend(files(&item).into_iter().map(|rest| format!("{name}/{rest}"))),
                false => all.push(name),
            }
        }
        all.sort();
        all
    }

    /// Answer with these keys, and return what was asked and chosen.
    fn answer(found: &Found, answers: &[&[Key]]) -> (Option<Wanted>, String) {
        let (shown, turn) = (RefCell::new(String::new()), RefCell::new(answers.iter()));
        let wanted = found.ask(&Console {
            say: &|text| shown.borrow_mut().push_str(&format!("{text}\n")),
            clear: &|| {},
            choose: &|mut menu: Menu| {
                shown.borrow_mut().push_str(&menu.lines((100, 30), false).join("\n"));
                let keys = turn.borrow_mut().next().expect("no more questions");
                keys.iter().for_each(|key| menu.press(*key));
                Ok((keys.last() == Some(&Key::Enter)).then(|| menu.chosen()))
            },
            edit: &|_| false,
            color: false,
        }).unwrap();
        assert!(turn.borrow_mut().next().is_none(), "a question is missing");
        (wanted, shown.into_inner())
    }

    #[test]
    fn nothing_is_removed_by_just_pressing_enter() {
        use Key::*;
        let home = home();
        let found = found(home.path());
        assert!(answer(&found, &[&[Enter]]).0.is_none());
        let (wanted, shown) = answer(&found, &[&[Down, Enter], &[Enter], &[Enter]]);
        assert_eq!(wanted, Some(Wanted::default()));
        for text in ["the GDMon entry in /home/.zshrc", "a@x.com", "copies of 2 files (1 KB)", "this cannot be undone"] {
            assert!(shown.contains(text) || cfg!(windows) && text.contains("/home"), "{text}: {shown}");
        }
        assert_eq!(answer(&found, &[&[Down, Enter], &[Down, Enter], &[Down, Enter]]).0, Some(Wanted { saved: true, copies: true }));
        for cancelled in [&[&[Cancel][..]][..], &[&[Down, Enter], &[Cancel]], &[&[Down, Enter], &[Down, Enter], &[Down, Cancel]]] {
            assert!(answer(&found, cancelled).0.is_none());
        }
        let nothing = Found { saved: false, copies: (0, 0), shared: true, ..found };
        let (wanted, shown) = answer(&nothing, &[&[Down, Enter]]);
        assert!(wanted == Some(Wanted::default()) && !shown.contains("PATH"));
    }

    #[test]
    fn removes_only_what_is_wanted() {
        let copies = ["state/a/recovery/20270101-000000-ab/deep/one.txt", "state/a/recovery/20270101-000001-ab/two.txt"];
        for (saved, copied) in [(false, false), (false, true), (true, false), (true, true)] {
            let home = home();
            let before = files(home.path());
            clear(home.path(), &Wanted { saved, copies: copied }).unwrap();
            let left = files(home.path());
            let expected: Vec<String> = before.into_iter().filter(|f| if copies.contains(&f.as_str()) { !copied } else { !saved }).collect();
            assert_eq!(left, expected, "{saved} {copied}");
            assert_eq!(home.path().exists(), !(saved && copied));
        }
        // What the user put there stays.
        let home = home();
        fs::write(home.path().join("credentials.json"), "x").unwrap();
        clear(home.path(), &Wanted { saved: true, copies: true }).unwrap();
        assert_eq!(files(home.path()), ["credentials.json"]);
        clear(&home.path().join("none"), &Wanted { saved: true, copies: true }).unwrap();
        // Signed in, but never synced.
        let home = tempfile::tempdir().unwrap();
        fs::write(home.path().join("secret.key"), "x").unwrap();
        clear(home.path(), &Wanted { saved: true, copies: true }).unwrap();
        assert!(!home.path().exists());
    }

    #[cfg(unix)]
    #[test]
    fn does_not_follow_links() {
        let (home, other) = (home(), tempfile::tempdir().unwrap());
        fs::write(other.path().join("mine"), "x").unwrap();
        for link in ["accounts/link", "state/link", "state/a/recovery/link"] {
            std::os::unix::fs::symlink(other.path(), home.path().join(link)).unwrap();
        }
        clear(home.path(), &Wanted { saved: true, copies: true }).unwrap();
        assert!(!home.path().exists() && other.path().join("mine").exists());
    }

    #[test]
    fn not_while_syncing_and_only_what_the_installer_installed() {
        let home = home();
        let error = look(home.path(), Some(home.path().join("bin/gdmon"))).unwrap_err().to_string();
        assert!(error.contains("not installed with install.sh"), "{error}");
        let this = std::env::current_exe().unwrap();
        let found = look(home.path(), Some(this.clone())).unwrap();
        assert!(found.saved && found.copies == (2, 8), "{found:?}");
        let held = fs::File::options().write(true).open(home.path().join("state/1.target")).unwrap();
        held.try_lock().unwrap();
        for error in [look(home.path(), Some(this)).unwrap_err(), found.remove(&Wanted { saved: true, copies: true }, false, &|_| {}).unwrap_err()] {
            let error = error.to_string();
            assert!(error.contains("still syncing a folder:\n") && error.contains("f\nStop it"), "{error}");
        }
        assert!(files(home.path()).len() > 9, "nothing was removed");
    }

    #[cfg(unix)]
    #[test]
    fn the_app_goes_with_the_program() {
        for saved in [true, false] {
            let home = if saved { home() } else { tempfile::tempdir().unwrap() };
            let bin = tempfile::tempdir().unwrap();
            let (app, program) = (home.path().join(APP), bin.path().join("gdmon"));
            fs::create_dir_all(app.join("Contents/MacOS")).unwrap();
            fs::write(app.join("Contents/MacOS/gdmon"), "x").unwrap();
            std::os::unix::fs::symlink(app.join("Contents/MacOS/gdmon"), &program).unwrap();
            let before = files(home.path()).len();
            let found = Found { program: program.clone(), app: Some(app.clone()), path: Vec::new(), ..found(home.path()) };
            assert!(answer(&found, &[&[Key::Enter]]).1.contains("App  "));
            let said = RefCell::new(String::new());
            assert!(found.remove(&Wanted::default(), false, &|line| said.borrow_mut().push_str(&format!("{line}\n"))).unwrap());
            assert!(said.into_inner().starts_with("✓ Program removed\n✓ App removed\n"));
            assert!(program.symlink_metadata().is_err() && !app.exists());
            assert_eq!(home.path().exists(), saved, "an empty ~/.gdmon goes too");
            assert!(!saved || files(home.path()).len() == before - 1, "what is saved stays");
        }
    }

    #[test]
    fn homebrew_removes_the_program_itself() {
        use Key::*;
        for (path, brew) in [("/opt/homebrew/Cellar/gdmon/0.1.2/bin/gdmon", true), ("/home/linuxbrew/.linuxbrew/Cellar/gdmon/0.1.2/bin/gdmon", true),
                             ("/opt/homebrew/Cellar/other/1/bin/gdmon", false), ("/home/a/.local/bin/gdmon", false)] {
            assert_eq!(brewed(Path::new(path)), brew, "{path}");
        }
        let home = home();
        fs::create_dir(home.path().join("bin")).unwrap();
        fs::write(home.path().join("bin/gdmon"), "x").unwrap();
        let found = Found { brew: true, path: Vec::new(), ..found(home.path()) };
        let (wanted, shown) = answer(&found, &[&[Enter], &[Enter]]);
        assert!(wanted == Some(Wanted::default()) && found.asks());
        assert!(shown.contains("installed with Homebrew") && shown.contains("a@x.com") && !shown.contains("Program ") && !shown.contains("Uninstall GDMon"), "{shown}");
        assert!(answer(&found, &[&[Down, Cancel]]).0.is_none());
        let (wanted, _) = answer(&found, &[&[Down, Enter], &[Down, Enter]]);
        let said = RefCell::new(String::new());
        assert!(found.remove(&wanted.unwrap(), false, &|line| said.borrow_mut().push_str(&format!("{line}\n"))).unwrap());
        assert_eq!(files(home.path()), ["bin/gdmon"], "the program stays");
        let said = said.into_inner();
        assert!(said.starts_with("✓ Sign-ins") && said.ends_with("run:\n  brew uninstall gdmon\n"), "{said}");
        // Nothing is saved: nothing to ask.
        assert!(!Found { saved: false, copies: (0, 0), ..found }.asks());
    }

    #[test]
    fn sizes() {
        for (bytes, text) in [(0, "0 KB"), (1, "1 KB"), (48_200_000, "48 MB"), (1_250_000_000, "1.2 GB")] {
            assert_eq!(size(bytes), text);
        }
    }
}
