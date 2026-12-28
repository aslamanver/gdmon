//! Settings kept in the .drive file of the synced folder, so that they need
//! not be typed.

use crate::error::{Error, Result};
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

pub const FILE: &str = ".drive";

#[derive(Debug, Default, PartialEq)]
pub struct Config {
    pub folder_id: String,
    pub parallel: Option<u8>,
    pub interval: Option<f64>,
}

impl Config {
    /// Read the settings of this synced folder.
    pub fn load(root: &Path) -> Result<Config> {
        let path = root.join(FILE);
        let text = fs::read_to_string(&path).map_err(|e| match e.kind() {
            ErrorKind::NotFound => Error::fatal(format!(
                "{} not found. Create it with this line: folder_id = YOUR_DRIVE_FOLDER_ID", path.display())),
            _ => Error::fatal(format!("cannot read {}: {e}", path.display())),
        })?;
        parse(&text).map_err(|e| Error::fatal(format!("{}: {e}", path.display())))
    }
}

/// Where the login files and the sync state are kept, inside the user's home
/// folder. To move them, change only this.
const HOME: &str = ".gdrive-sync";

/// The home folder (~) is looked up when the app runs, so that no user name is
/// built into it.
fn home() -> PathBuf {
    std::env::home_dir().filter(|h| h.is_absolute()).expect("this user has no home folder").join(HOME)
}

/// Google OAuth client file. If it is absent, the app uses its built-in client.
pub fn credentials() -> PathBuf {
    home().join("credentials.json")
}

/// Saved Google login.
pub fn token() -> PathBuf {
    home().join("token.json")
}

/// Sync state and recovery copies.
pub fn state() -> PathBuf {
    home().join("state")
}

/// One "name = value" per line; lines starting with # are comments.
fn parse(text: &str) -> std::result::Result<Config, String> {
    let (mut config, mut seen) = (Config::default(), Vec::new());
    for (number, line) in text.trim_start_matches('\u{feff}').lines().enumerate() {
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
                if value.is_empty() || !value.chars().all(|c| c.is_ascii_alphanumeric() || "-_".contains(c)) {
                    return Err(at("folder_id must be a Drive folder ID, not a URL"));
                }
                config.folder_id = value.into();
            }
            "parallel" => {
                let n = value.parse().ok().filter(|n| (1..=16).contains(n));
                config.parallel = Some(n.ok_or_else(|| at("parallel must be from 1 to 16"))?);
            }
            "interval" => {
                let n = value.parse().ok().filter(|n| (1.0..=86400.0).contains(n));
                config.interval = Some(n.ok_or_else(|| at("interval must be from 1 to 86400 seconds"))?);
            }
            // --apply and --delete change files, so they must be typed each time.
            other => return Err(at(&format!("unknown setting \"{other}\""))),
        }
    }
    if config.folder_id.is_empty() {
        return Err("folder_id is missing".into());
    }
    Ok(config)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_settings() {
        let home = tempfile::tempdir().unwrap();
        assert!(Config::load(home.path()).unwrap_err().to_string().contains("not found"));
        fs::write(home.path().join(FILE), "# note\r\nfolder_id = a-B_1\r\n\nparallel=16\n").unwrap();
        let config = Config::load(home.path()).unwrap();
        assert_eq!(config, Config { folder_id: "a-B_1".into(), parallel: Some(16), interval: None });
    }

    #[test]
    fn refuses_bad_settings() {
        for text in ["", "folder_id", "folder_id =", "parallel = 4", "folder_id = https://x/y", "folder_id = a\nparallel = 17",
                     "folder_id = a\ninterval = NaN", "folder_id = a\nfolder_id = b", "folder_id = a\napply = true"] {
            assert!(parse(text).is_err(), "{text}");
        }
    }
}
