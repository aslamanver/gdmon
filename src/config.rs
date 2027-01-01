//! Settings kept in the .drive file of the synced folder, so that they need
//! not be typed.

use crate::error::{Error, Result};
use crate::paths::{temp_file, IGNORE_FILE};
use crate::system;
use std::fs;
use std::io::{ErrorKind, Write};
use std::path::{Path, PathBuf};

pub const FILE: &str = ".drive";

/// Most transfers at the same time. Drive allows more requests than this, but
/// each one may hold a file of up to 5 MB in memory.
pub const MAX_PARALLEL: u8 = 200;

/// Whether what is deleted on one side is deleted on the other side too.
#[derive(Clone, Copy, Debug, PartialEq, Eq, clap::ValueEnum)]
pub enum Deletions {
    Never,
    Always,
}

/// Which way changes travel.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, clap::ValueEnum)]
pub enum Direction {
    #[default]
    Both,
    /// Only to Drive: local files are never changed.
    Upload,
    /// Only from Drive: nothing on Drive is ever changed.
    Download,
}

impl Deletions {
    pub fn name(self) -> &'static str {
        if self == Deletions::Never { "never" } else { "always" }
    }
}

impl Direction {
    pub const ALL: [Direction; 3] = [Direction::Both, Direction::Upload, Direction::Download];

    pub fn name(self) -> &'static str {
        match self {
            Direction::Both => "both",
            Direction::Upload => "upload",
            Direction::Download => "download",
        }
    }

    pub fn named(name: &str) -> Option<Direction> {
        Direction::ALL.into_iter().find(|d| d.name() == name)
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Config {
    /// The email address of the Google account, or empty if none was chosen yet.
    pub account: String,
    pub folder_id: String,
    pub parallel: Option<u8>,
    pub interval: Option<f64>,
    pub direction: Option<Direction>,
    pub deletions: Option<Deletions>,
    pub recovery_days: Option<u32>,
    pub ignore: Vec<String>,
}

impl Config {
    /// Read the settings again. The error is only what is wrong, for a short message.
    pub fn read(root: &Path) -> std::result::Result<Config, String> {
        let text = fs::read_to_string(root.join(FILE)).map_err(|e| match e.kind() {
            ErrorKind::NotFound => "the file is missing. Run gdmon --setup to set it up again".to_string(),
            _ => format!("cannot read it: {e}"),
        })?;
        parse(&text)
    }

    /// Read the settings of this synced folder.
    pub fn load(root: &Path) -> Result<Config> {
        let path = root.join(FILE);
        let text = fs::read_to_string(&path).map_err(|e| match e.kind() {
            ErrorKind::NotFound => Error::fatal("This folder is not set up yet.\nRun gdmon --setup to set it up."),
            _ => Error::fatal(format!("cannot read {}: {e}", show(&path))),
        })?;
        parse(&text).map_err(|e| Error::fatal(format!("{}: {e}", show(&path))))
    }
}

/// A new .drive file.
const TEMPLATE: &str = r##"# Google account. Run gdmon --setup to change it, because the Drive folder belongs to it
account =

# Google Drive folder ID (required)
folder_id =

# Which way to sync: both, upload (never changes local files) or download (never changes Drive) (default: both)
# direction = upload

# Sync deletions too, in the direction above: never or always (default: never)
# deletions = always

# Max files to transfer at once, 1-200 (default: auto)
# parallel = 64

# How often to check Drive, in seconds, 1-86400 (default: 5)
# interval = 5

# Days to keep deleted or replaced files, 0 = forever (default: 3)
# recovery_days = 3

# More files and folders to ignore, like "name" or "*.log"; "!name" syncs it anyway (default: only --ignore and .driveignore)
# ignore = [".env", ".env.*", "credentials.json", ".git", "node_modules", ".venv", ".next", ".turbo", ".DS_Store", "._*"]
"##;

pub fn exists(root: &Path) -> bool {
    root.join(FILE).symlink_metadata().is_ok()
}

fn read_or_new(root: &Path) -> Result<String> {
    match fs::read_to_string(root.join(FILE)) {
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(TEMPLATE.into()),
        other => other.map_err(|e| Error::fatal(format!("cannot read {FILE}: {e}"))),
    }
}

/// The value of a "name = value" line.
fn value_of<'a>(line: &'a str, name: &str) -> Option<&'a str> {
    let (found, value) = line.trim_start_matches('\u{feff}').split_once('=')?;
    (found.trim() == name).then(|| value.trim())
}

/// The text with another value for one setting, and everything else as it was. None
/// switches the setting off. An example such as "# interval = 5" is replaced.
fn with_setting(text: &str, name: &str, value: Option<&str>) -> String {
    let lines: Vec<&str> = text.split_inclusive('\n').collect();
    let with = |at: usize, line: String| {
        let end = &lines[at][lines[at].trim_end_matches(['\r', '\n']).len()..];
        let (before, after) = (lines[..at].concat(), lines[at + 1..].concat());
        format!("{before}{line}{end}{after}")
    };
    if let Some(at) = lines.iter().position(|line| value_of(line, name).is_some()) {
        let line = lines[at].trim_end_matches(['\r', '\n']);
        return with(at, match value {
            Some(value) => format!("{} {value}", &line[..line.find('=').map_or(0, |at| at + 1)]),
            None => match line.strip_prefix('\u{feff}') {
                Some(line) => format!("\u{feff}# {line}"),
                None => format!("# {line}"),
            },
        });
    }
    let Some(value) = value else { return text.into() };
    // Only a real example, and not a remark that looks like one or a line of a list.
    let example = |line: &str| line.trim().strip_prefix('#').is_some_and(|line| {
        value_of(line, name).is_some() && parse(&format!("folder_id = a\n{}", line.trim())).is_ok()
    });
    if let Some(at) = lines.iter().position(|line| example(line)) {
        let new = with(at, format!("{name} = {value}"));
        if parse(&with_setting(&new, "folder_id", Some("a"))).is_ok() || name == "folder_id" {
            return new;
        }
    }
    if name == "account" {
        // The first thing to know about a folder.
        let (mark, rest) = text.strip_prefix('\u{feff}').map_or(("", text), |rest| ("\u{feff}", rest));
        return format!("{mark}account = {value}\n{rest}");
    }
    let gap = if text.is_empty() || text.ends_with('\n') { "" } else { "\n" };
    format!("{text}{gap}{name} = {value}\n")
}

/// The settings so far, with an empty account or folder ID if there is none. An error if
/// something other than these two is wrong.
pub fn saved(root: &Path) -> Result<Config> {
    let text = read_or_new(root)?;
    let find = |name| text.lines().find_map(|line| value_of(line, name)).unwrap_or_default();
    let account = Some(find("account")).filter(|account| is_email(account)).unwrap_or_default().to_string();
    let mut plain = with_setting(&text, "folder_id", Some("any"));
    if account.is_empty() && !find("account").is_empty() {
        plain = with_setting(&plain, "account", Some("")); // setup asks for it anyway
    }
    let config = parse(&plain).map_err(|e| Error::fatal(format!("{FILE}: {e}")))?;
    Ok(Config { account, folder_id: find("folder_id").into(), ..config })
}

/// Change these settings. None switches one off.
pub fn save(root: &Path, changes: &[(&str, Option<String>)]) -> Result<()> {
    let text = changes.iter().fold(read_or_new(root)?, |text, (name, value)| with_setting(&text, name, value.as_deref()));
    write_settings(root, &text)
}

/// A new file, as after the first setup, for the same account and Drive folder.
pub fn reset(root: &Path, account: &str, folder_id: &str) -> Result<()> {
    write_settings(root, &with_setting(&with_setting(TEMPLATE, "account", Some(account)), "folder_id", Some(folder_id)))
}

fn write_settings(root: &Path, text: &str) -> Result<()> {
    parse(text).map_err(|e| Error::fatal(format!("{FILE}: {e}")))?;
    let path = root.join(FILE);
    let path = path.canonicalize().unwrap_or(path); // it may be a link to another place
    write_whole(&path, text, true).map(|_| ())
}

/// A new .driveignore file.
pub const RULES: &str = "\
# Files and folders to ignore, one name or pattern per line; \"!name\" syncs it anyway

# Secrets and logins
.env
.env.*
credentials.json

# Development folders
.git
node_modules
.venv
.next
.turbo

# macOS
.DS_Store
._*
";

pub fn has_rules(root: &Path) -> bool {
    root.join(IGNORE_FILE).symlink_metadata().is_ok()
}

/// Create the .driveignore file. False if there is one already, which stays as it is.
pub fn create_rules(root: &Path) -> Result<bool> {
    write_whole(&root.join(IGNORE_FILE), RULES, false)
}

/// Write a file in one step: it is never half written. False if it exists and must not be replaced.
pub fn write_whole(path: &Path, text: &str, replace: bool) -> Result<bool> {
    let failed = |e: std::io::Error| Error::fatal(format!("cannot save {}: {e}", show(path)));
    let mut file = temp_file(path.parent().unwrap_or(path)).map_err(failed)?;
    file.write_all(text.as_bytes()).map_err(failed)?;
    system::permit_settings(file.as_file(), path).map_err(failed)?;
    file.as_file().sync_all().map_err(failed)?;
    if replace {
        return system::put(file, path).map(|_| true).map_err(failed);
    }
    match file.persist_noclobber(path) {
        Ok(_) => Ok(true),
        Err(e) if e.error.kind() == ErrorKind::AlreadyExists => Ok(false),
        Err(e) => Err(failed(e.error)),
    }
}

/// "~/Documents" instead of the whole path.
pub fn short(path: &Path) -> String {
    let home = std::env::home_dir().and_then(|h| h.canonicalize().ok());
    match home.as_ref().and_then(|h| path.strip_prefix(h).ok()) {
        Some(rest) if rest.as_os_str().is_empty() => "~".into(),
        Some(rest) => format!("~{}{}", std::path::MAIN_SEPARATOR, rest.display()),
        None => show(path),
    }
}

/// The whole path, for a message.
pub fn show(path: &Path) -> String {
    system::plain(&path.display().to_string()).to_string()
}

/// Where the login files and the sync state are kept, inside the user's home
/// folder. To move them, change only this.
const HOME: &str = ".gdmon";

/// The home folder (~) is looked up when the app runs, so that no user name is
/// built into it.
pub fn home() -> PathBuf {
    std::env::home_dir().filter(|h| h.is_absolute()).expect("this user has no home folder").join(HOME)
}

/// Google OAuth client file. If it is absent, the app uses its built-in client.
pub fn credentials() -> PathBuf {
    home().join("credentials.json")
}

/// Why Google refused requests: a file for each synced folder, about its last run.
pub fn logs() -> PathBuf {
    home().join("logs")
}

/// Sync state and recovery copies.
pub fn state() -> PathBuf {
    home().join("state")
}

/// The names in ["one", "two"], which may go on over several lines.
fn list<'a>(first: &'a str, start: usize, lines: &mut impl Iterator<Item = (usize, &'a str)>) -> std::result::Result<Vec<String>, String> {
    let wrong = |number: usize, text: &str| Err(format!("line {}: {text}", number + 1));
    let open = "ignore has no closing ]";
    let Some(mut text) = first.strip_prefix('[') else {
        return wrong(start, "ignore must be a list, such as [\"node_modules\", \"*.log\"]");
    };
    let (mut names, mut number, mut ready) = (Vec::new(), start, true);
    loop {
        text = text.trim();
        match text.chars().next() {
            None | Some('#') => match lines.next() {
                Some(next) => (number, text) = next,
                None => return wrong(start, open),
            },
            Some(']') => {
                let rest = text[1..].trim();
                return if rest.is_empty() || rest.starts_with('#') { Ok(names) } else { wrong(number, "nothing may follow the ]") };
            }
            Some(',') if !ready => (text, ready) = (&text[1..], true),
            Some('"' | '\'') if !ready => return wrong(number, "a comma is missing between two names"),
            Some(quote @ ('"' | '\'')) => {
                let Some(end) = text[1..].find(quote) else { return wrong(number, "a closing quote is missing") };
                names.push(text[1..=end].to_string());
                (text, ready) = (&text[end + 2..], false);
            }
            _ if number > start && text.contains('=') => return wrong(start, open),
            _ => return wrong(number, "put each name in quotes, such as \"node_modules\""),
        }
    }
}

/// Could this be a Drive folder ID?
pub fn is_id(text: &str) -> bool {
    !text.is_empty() && text.chars().all(|c| c.is_ascii_alphanumeric() || "-_".contains(c))
}

/// Could this be an email address?
pub fn is_email(text: &str) -> bool {
    text.split_once('@').is_some_and(|(name, place)| !name.is_empty() && !place.is_empty())
        && !text.chars().any(|c| c.is_whitespace() || c.is_control() || "\"',#".contains(c))
}

/// One "name = value" per line; lines starting with # are comments.
fn parse(text: &str) -> std::result::Result<Config, String> {
    let (mut config, mut seen) = (Config::default(), Vec::new());
    let mut lines = text.trim_start_matches('\u{feff}').lines().enumerate();
    while let Some((number, line)) = lines.next() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let at = |text: &str| format!("line {}: {text}", number + 1);
        let (name, value) = line.split_once('=').ok_or_else(|| at("expected name = value"))?;
        let (name, value) = (name.trim(), value.trim());
        if seen.contains(&name) {
            return Err(at(&format!("{name} is set twice")));
        }
        seen.push(name);
        match name {
            "folder_id" => {
                if !is_id(value) {
                    return Err(at("folder_id must be a Drive folder ID, not a URL. Run gdmon --setup to choose the folder"));
                }
                config.folder_id = value.into();
            }
            "account" => {
                if !value.is_empty() && !is_email(value) {
                    return Err(at("account must be the email address of a Google account. Run gdmon --setup to choose it"));
                }
                config.account = value.into();
            }
            "parallel" => {
                let n = value.parse().ok().filter(|n| (1..=MAX_PARALLEL).contains(n));
                config.parallel = Some(n.ok_or_else(|| at(&format!("parallel must be from 1 to {MAX_PARALLEL}")))?);
            }
            "interval" => {
                let n = value.parse().ok().filter(|n| (1.0..=86400.0).contains(n));
                config.interval = Some(n.ok_or_else(|| at("interval must be from 1 to 86400 seconds"))?);
            }
            "direction" => {
                let direction = Direction::named(value).ok_or_else(|| at("direction must be both, upload or download"))?;
                config.direction = Some(direction);
            }
            "deletions" => config.deletions = Some(match value {
                "never" => Deletions::Never,
                "always" => Deletions::Always,
                _ => return Err(at("deletions must be never or always")),
            }),
            "delete" => return Err(at("delete is now called deletions; use deletions = never or deletions = always")),
            "recovery_days" => {
                let days = value.parse().map_err(|_| at("recovery_days must be a whole number of days, 0 = forever"))?;
                config.recovery_days = Some(days);
            }
            "ignore" => config.ignore = list(value, number, &mut lines)?,
            // --apply changes files, so it must be typed each time.
            other => return Err(at(&format!("unknown setting \"{other}\""))),
        }
    }
    if config.folder_id.is_empty() {
        return Err("folder_id is missing. Run gdmon --setup to choose the folder".into());
    }
    Ok(config)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_settings() {
        let home = tempfile::tempdir().unwrap();
        assert!(Config::load(home.path()).unwrap_err().to_string().contains("Run gdmon --setup"));
        fs::write(home.path().join(FILE), "# note\r\nfolder_id = a-B_1\r\n\nparallel=16\n").unwrap();
        let config = Config::load(home.path()).unwrap();
        assert_eq!(config, Config { folder_id: "a-B_1".into(), parallel: Some(16), ..Config::default() });
        let config = parse("folder_id = a\ninterval = 5\ndeletions = always\nrecovery_days = 0").unwrap();
        assert_eq!((config.interval, config.deletions, config.recovery_days), (Some(5.0), Some(Deletions::Always), Some(0)));
        assert_eq!(parse("folder_id = a\ndeletions = never").unwrap().deletions, Some(Deletions::Never));
        assert_eq!(parse("folder_id = a").unwrap().direction, None);
        for direction in Direction::ALL {
            assert_eq!(parse(&format!("folder_id = a\ndirection = {}", direction.name())).unwrap().direction, Some(direction));
        }
        for wrong in ["folder_id =", "folder_id = https://drive.google.com/drive/folders/a", "parallel = 2"] {
            assert!(parse(wrong).unwrap_err().ends_with("Run gdmon --setup to choose the folder"), "{wrong}");
            fs::write(home.path().join(FILE), wrong).unwrap();
            assert!(saved(home.path()).is_ok(), "setup can open it: {wrong}");
        }
        assert!(!parse("folder_id = a\nparallel = x").unwrap_err().contains("--setup"), "setup cannot open this one");
        assert!(parse("folder_id = a\ndirection = up").unwrap_err().contains("line 2: direction must be both, upload or download"));
        assert!(parse("folder_id = a\ndelete = true").unwrap_err().contains("deletions = always"));
    }

    #[test]
    fn reads_what_to_ignore() {
        let ignore = |text: &str| parse(&format!("folder_id = a\nignore = {text}\ninterval = 7\n")).map(|c| {
            assert_eq!(c.interval, Some(7.0), "goes on after the list");
            c.ignore
        });
        for text in ["[\"a b\", '*.log', \"!x\"]", "[\n  \"a b\",\n\n  # note\n  '*.log', # why\r\n  \"!x\",\n]  # end", "[\"a b\"\n,'*.log','!x']"] {
            assert_eq!(ignore(text).unwrap(), ["a b", "*.log", "!x"], "{text}");
        }
        assert_eq!(ignore("[]").unwrap(), [""; 0]);
        assert_eq!(ignore("[\"[a]=#,\"]").unwrap(), ["[a]=#,"]);
        for (text, mistake) in [
            ("", "line 2: ignore must be a list"), ("node_modules", "line 2: ignore must be a list"), ("[a]", "line 2: put each name in quotes"),
            ("[\"a\"", "line 2: ignore has no closing ]"), ("[\n\"a\",", "line 2: ignore has no closing ]"), ("[\n\"a\" \"b\"]", "line 3: a comma"),
            ("[\"a]", "line 2: a closing quote"), ("[\"a\"] b", "line 2: nothing may follow"), ("[,]", "line 2: put each"), ("[é]", "line 2: put each"),
            ("[]\nignore = []", "line 3: ignore is set twice"),
        ] {
            let said = ignore(text).unwrap_err();
            assert!(said.starts_with(mistake), "{text}: {said}");
        }
        assert!(parse("folder_id = a\nignore = [").unwrap_err().contains("no closing ]"));
    }

    #[test]
    fn saves_only_the_folder() {
        let folder = |id: &str| [("folder_id", Some(id.to_string()))];
        let home = tempfile::tempdir().unwrap();
        let (root, path) = (home.path(), home.path().join(FILE));
        assert_eq!(saved(root).unwrap().folder_id, "");
        save(root, &folder("first")).unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), TEMPLATE.replace("folder_id =", "folder_id = first"));
        assert_eq!(Config::load(root).unwrap(), Config { folder_id: "first".into(), ..Config::default() });
        for (before, after) in [
            ("# mine\r\ninterval = 9\r\n  folder_id=old\r\n#folder_id = x\r\n", "# mine\r\ninterval = 9\r\n  folder_id= new-1\r\n#folder_id = x\r\n"),
            ("folder_id = old", "folder_id = new-1"), ("\u{feff}folder_id = old\n", "\u{feff}folder_id = new-1\n"),
            ("interval = 9", "interval = 9\nfolder_id = new-1\n"), ("", "folder_id = new-1\n"),
            ("folder_id = https://x/y\n", "folder_id = new-1\n"),
        ] {
            fs::write(&path, before).unwrap();
            #[cfg(unix)]
            fs::set_permissions(&path, std::os::unix::fs::PermissionsExt::from_mode(0o600)).unwrap();
            save(root, &folder("new-1")).unwrap();
            assert_eq!(fs::read_to_string(&path).unwrap(), after);
            #[cfg(unix)]
            assert_eq!(std::os::unix::fs::PermissionsExt::mode(&fs::metadata(&path).unwrap().permissions()) & 0o777, 0o600);
            assert_eq!(saved(root).unwrap().folder_id, "new-1");
        }
        // Another mistake in the file: say so and leave it alone.
        fs::write(&path, "folder_id = a\ninterval = x\n").unwrap();
        assert!(saved(root).unwrap_err().to_string().contains("line 2: interval"));
        assert!(save(root, &folder("b")).is_err());
        assert_eq!(fs::read_to_string(&path).unwrap(), "folder_id = a\ninterval = x\n");
        assert_eq!(fs::read_dir(root).unwrap().count(), 1, "nothing left behind");
    }

    #[test]
    fn changes_only_the_lines_of_a_setting() {
        for (before, name, value, after) in [
            ("# interval = 5\r\n#x\r\n", "interval", Some("9"), "interval = 9\r\n#x\r\n"),
            ("#interval=5", "interval", Some("9"), "interval = 9"),
            ("# interval = how often\n", "interval", Some("9"), "# interval = how often\ninterval = 9\n"),
            ("# interval = 5\n interval =7\n", "interval", Some("9"), "# interval = 5\n interval = 9\n"),
            ("a", "interval", Some("9"), "a\ninterval = 9\n"), ("a\n", "interval", None, "a\n"),
            ("\u{feff}parallel = 9\nx", "parallel", None, "\u{feff}# parallel = 9\nx"), ("parallel = 9", "parallel", None, "# parallel = 9"),
            ("ignore = [\"a\",\n# interval = 5\n\"b\"]\n", "interval", Some("9"), "ignore = [\"a\",\n# interval = 5\n\"b\"]\ninterval = 9\n"),
        ] {
            assert_eq!(with_setting(before, name, value), after, "{before:?}");
        }
        // All of them in a new file: every example is used, nothing is added.
        let home = tempfile::tempdir().unwrap();
        let values = [("account", "me@x.com"), ("folder_id", "a"), ("direction", "upload"), ("deletions", "always"), ("parallel", "16"), ("interval", "1.5"), ("recovery_days", "0")];
        save(home.path(), &values.map(|(name, value)| (name, Some(value.to_string())))).unwrap();
        let text = fs::read_to_string(home.path().join(FILE)).unwrap();
        assert_eq!(text.lines().count(), TEMPLATE.lines().count());
        assert_eq!(Config::load(home.path()).unwrap(), Config {
            account: "me@x.com".into(), folder_id: "a".into(), parallel: Some(16), interval: Some(1.5), direction: Some(Direction::Upload),
            deletions: Some(Deletions::Always), recovery_days: Some(0), ignore: vec![],
        });
        reset(home.path(), "me@x.com", "b").unwrap();
        assert_eq!(fs::read_to_string(home.path().join(FILE)).unwrap(), TEMPLATE.replace("folder_id =", "folder_id = b").replace("account =", "account = me@x.com"));
    }

    #[test]
    fn the_account_is_an_email_address() {
        let home = tempfile::tempdir().unwrap();
        let (root, path) = (home.path(), home.path().join(FILE));
        for (text, account) in [("folder_id = a", ""), ("account =\nfolder_id = a", ""), ("account = Me.b+c@x.co\nfolder_id = a", "Me.b+c@x.co")] {
            assert_eq!(parse(text).unwrap().account, account);
            fs::write(&path, text).unwrap();
            assert_eq!(saved(root).unwrap(), Config { account: account.into(), folder_id: "a".into(), ..Config::default() });
        }
        for wrong in ["me", "@x", "me@", "a b@x", "a@x, b@x", "\"a@x\""] {
            let text = format!("folder_id = a\naccount = {wrong}\n");
            assert!(parse(&text).unwrap_err().starts_with("line 2: account must be"), "{wrong}");
            fs::write(&path, &text).unwrap();
            assert_eq!(saved(root).unwrap().account, "", "setup asks for it");
            save(root, &[("account", Some("me@x.com".into()))]).unwrap();
            assert_eq!(fs::read_to_string(&path).unwrap(), "folder_id = a\naccount = me@x.com\n");
        }
        for (before, after) in [("# mine\nfolder_id = a\n", "account = me@x.com\n# mine\nfolder_id = a\n"), ("\u{feff}folder_id = a\n", "\u{feff}account = me@x.com\nfolder_id = a\n")] {
            assert_eq!(with_setting(before, "account", Some("me@x.com")), after, "on top if it is new");
        }
    }

    #[test]
    fn creates_rules_only_once() {
        let home = tempfile::tempdir().unwrap();
        let path = home.path().join(IGNORE_FILE);
        assert!(!has_rules(home.path()) && create_rules(home.path()).unwrap() && has_rules(home.path()));
        let rules: Vec<&str> = crate::paths::rules_in(RULES).collect();
        let example = TEMPLATE.lines().find_map(|line| line.strip_prefix("# ignore")).unwrap();
        assert_eq!(parse(&format!("folder_id = a\nignore{example}")).unwrap().ignore, rules, "the example in .drive has them all");
        assert!(rules.contains(&".env") && rules.contains(&"node_modules") && rules.contains(&"._*"), "{rules:?}");
        fs::write(&path, "mine").unwrap();
        assert!(!create_rules(home.path()).unwrap());
        assert_eq!(fs::read_to_string(&path).unwrap(), "mine");
        fs::remove_file(&path).unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink("nowhere", &path).unwrap();
        #[cfg(windows)]
        std::os::windows::fs::symlink_file("nowhere", &path).unwrap();
        assert!(has_rules(home.path()) && !create_rules(home.path()).unwrap());
        assert_eq!(fs::read_dir(home.path()).unwrap().count(), 1, "nothing left behind");
    }

    #[test]
    fn shortens_the_home_folder() {
        let home = std::env::home_dir().unwrap().canonicalize().unwrap();
        assert_eq!(short(&home), "~");
        assert_eq!(short(&home.join("a").join("b")), if cfg!(windows) { r"~\a\b" } else { "~/a/b" });
        assert_eq!(short(Path::new("/tmp/x")), "/tmp/x");
        assert_eq!(short(&PathBuf::from(format!("{}-other", home.display()))), format!("{}-other", show(&home)));
    }

    #[test]
    fn refuses_bad_settings() {
        for text in ["", "folder_id", "folder_id =", "parallel = 4", "folder_id = https://x/y", "folder_id = a\nparallel = 201", "folder_id = a\nparallel = 0",
                     "folder_id = a\ninterval = NaN", "folder_id = a\nfolder_id = b", "folder_id = a\napply = true", "folder_id = a\nyes = true",
                     "folder_id = a\ndirection = up", "folder_id = a\ndirection =", "folder_id = a\ndirection = Upload", "folder_id = a\ndeletions = yes", "folder_id = a\ndeletions = ask", "folder_id = a\ndeletions =", "folder_id = a\nrecovery_days = -1", "folder_id = a\nrecovery_days = 1.5"] {
            assert!(parse(text).is_err(), "{text}");
        }
    }
}
