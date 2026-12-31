use std::fmt;
use std::io;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, MutexGuard};

pub type Result<T> = std::result::Result<T, Error>;

#[derive(Debug)]
pub enum Error {
    /// Continuing would be unsafe or pointless.
    Fatal(String),
    /// The Google login is no longer accepted.
    Auth(String),
    /// A network or server failure that is worth waiting out.
    Temporary(String),
    /// Ctrl+C.
    Stopped,
    /// One item cannot be synced; the others can.
    Item(String),
    /// An item changed between planning and acting; look at it again.
    Changed(String),
    /// Drive refused a request for good.
    Http(u16, String),
    Io(io::Error),
}

impl Error {
    pub fn item(text: impl Into<String>) -> Self {
        Error::Item(text.into())
    }
    pub fn changed(text: impl Into<String>) -> Self {
        Error::Changed(text.into())
    }
    pub fn fatal(text: impl Into<String>) -> Self {
        Error::Fatal(text.into())
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        match self {
            Error::Fatal(t) | Error::Auth(t) | Error::Temporary(t) | Error::Item(t) | Error::Changed(t) => {
                f.write_str(t)
            }
            Error::Stopped => f.write_str("stopped"),
            Error::Http(status, text) => write!(f, "{text} (HTTP {status})"),
            Error::Io(e) => e.fmt(f),
        }
    }
}

impl std::error::Error for Error {}

impl From<io::Error> for Error {
    fn from(e: io::Error) -> Self {
        Error::Io(e)
    }
}

impl From<rusqlite::Error> for Error {
    fn from(e: rusqlite::Error) -> Self {
        Error::Fatal(format!("cannot use the saved sync state: {e}"))
    }
}

static STOP: AtomicBool = AtomicBool::new(false);

/// Ask the program to stop at the next safe point. Returns true if already asked.
pub fn request_stop() -> bool {
    STOP.swap(true, Ordering::SeqCst)
}

pub fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|p| p.into_inner())
}

pub fn check_stop() -> Result<()> {
    if STOP.load(Ordering::SeqCst) {
        Err(Error::Stopped)
    } else {
        Ok(())
    }
}
