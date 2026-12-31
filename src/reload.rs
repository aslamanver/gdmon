//! Notices changes to the .drive file while the sync is running.

use crate::accounts::same;
use crate::config::{Config, FILE};
use crate::drive::{path_of, Drive};
use crate::error::Error;
use crate::progress::clean;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

/// A file that changed this recently may still be being written.
const FRESH: Duration = Duration::from_secs(1);

#[derive(Debug, PartialEq)]
pub enum Reload {
    No,
    /// Go on as before, but tell the user this.
    Warn(String),
    /// Start again, and say so.
    Now(String),
    /// End, and say why.
    Stop(String),
}

/// Which version of a file this is: ID, size and time.
type Version = Option<(u64, u64, i64, i64)>;

pub struct Settings {
    root: PathBuf,
    /// What the sync is running with.
    current: Config,
    /// The version that was last read.
    seen: Version,
    /// It was not there the last time we looked.
    gone: bool,
}

impl Settings {
    /// Read the settings, and remember which version of the file they are from.
    pub fn load(root: &Path) -> crate::error::Result<(Config, Settings)> {
        let seen = version(root).0;
        let current = Config::load(root)?;
        Ok((current.clone(), Settings { root: root.into(), current, seen, gone: false }))
    }

    /// Is there anything new? This only looks at the file's date most of the time.
    pub fn look(&mut self, drive: &dyn Drive) -> Reload {
        let (version, changed) = version(&self.root);
        // Some programs remove a file for a moment to save it.
        let gone_before = std::mem::replace(&mut self.gone, version.is_none());
        let settling = match version {
            None => !gone_before,
            Some(_) => changed.and_then(|t| t.elapsed().ok()).is_some_and(|age| age < FRESH),
        };
        if version == self.seen || settling {
            return Reload::No;
        }
        let new = match Config::read(&self.root) {
            Ok(new) => new,
            Err(mistake) => {
                self.seen = version;
                return warning(&mistake);
            }
        };
        if !same(&new.account, &self.current.account) {
            // Never go on by ourselves with files of someone else.
            return Reload::Stop(format!("{FILE} has another Google account now.\nStart gdmon again to sync with it."));
        }
        let mut text = format!("{FILE} changed, reloading…");
        if new.folder_id != self.current.folder_id {
            let folder = match drive.get(&new.folder_id) {
                Ok(folder) => folder.filter(|f| f.is_folder() && !f.trashed),
                Err(Error::Http(..)) => None,
                Err(_) => return Reload::No, // no connection: look again later
            };
            let Some(folder) = folder else {
                self.seen = version;
                return warning("the new Drive folder is not valid. Run gdmon --setup to choose another one");
            };
            text = format!("Drive folder changed to {}, reloading…", clean(&path_of(drive, &folder)));
        }
        self.seen = version;
        if (Config { account: self.current.account.clone(), ..new }) == self.current { Reload::No } else { Reload::Now(text) }
    }
}

fn warning(mistake: &str) -> Reload {
    Reload::Warn(format!("! {FILE}: {mistake}\n    Still using the old settings."))
}

fn version(root: &Path) -> (Version, Option<SystemTime>) {
    let path = root.join(FILE).canonicalize().unwrap_or_default(); // it may be a link to another place
    let meta = std::fs::metadata(&path).ok();
    (meta.as_ref().and_then(|m| crate::system::stamp(&path, m).ok()).map(|s| (s.1, s.2, s.3, s.4)), meta.and_then(|m| m.modified().ok()))
}
