//! macOS and Linux.

use super::Stamp;
use std::fs::{self, DirBuilder, File, Metadata, OpenOptions, Permissions};
use std::io::{Error, ErrorKind, Result};
use std::net::TcpStream;
use std::os::fd::{AsRawFd, RawFd};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

// Files

pub fn stamp(_: &Path, m: &Metadata) -> Result<Stamp> {
    Ok((m.dev(), m.ino(), m.size(), m.mtime(), m.mtime_nsec(), m.ctime(), m.ctime_nsec()))
}

/// A number that stays with a folder when it is moved. Linux gives the inode number of a
/// deleted folder to the next new one, so there its time of creation is part of it.
#[cfg(target_os = "linux")]
pub fn folder_id(path: &Path, ino: u64) -> u64 {
    use std::os::unix::ffi::OsStrExt;
    let Ok(path) = std::ffi::CString::new(path.as_os_str().as_bytes()) else { return ino };
    let mut about: libc::statx = unsafe { std::mem::zeroed() };
    let done = unsafe { libc::statx(libc::AT_FDCWD, path.as_ptr(), libc::AT_SYMLINK_NOFOLLOW, libc::STATX_BTIME, &mut about) };
    if done != 0 || about.stx_mask & libc::STATX_BTIME == 0 {
        return ino; // this disk does not know
    }
    let born = (about.stx_btime.tv_sec as u64).wrapping_mul(1_000_000_000).wrapping_add(about.stx_btime.tv_nsec.into());
    (ino ^ born.wrapping_mul(0x9E37_79B9_7F4A_7C15)).max(1) // 0 means unknown
}

#[cfg(not(target_os = "linux"))]
pub fn folder_id(_: &Path, ino: u64) -> u64 {
    ino
}

/// The place of this item in the folder. The parts of `rel` are separated by "/".
pub fn place(root: &Path, rel: &str) -> PathBuf {
    root.join(rel)
}

/// The other way round: what is between the folder and this path.
pub fn rel(path: &str) -> std::borrow::Cow<'_, str> {
    path.into()
}

/// A path as people know it.
pub fn plain(path: &str) -> &str {
    path
}

/// Does this error say that another program is using the file?
pub fn in_use(_: &Error) -> bool {
    false
}

/// Is this only the news that something inside a folder has changed, which is told
/// separately anyway?
pub fn only_folders(_: &notify::Event) -> bool {
    false
}

/// Can no file here have this name?
pub fn bad_name(_: &str) -> bool {
    false
}

/// Create a folder, and those above it, that only this user can open.
pub fn private_folder(path: &Path) -> Result<()> {
    DirBuilder::new().recursive(true).mode(0o700).create(path)
}

/// If the file is created, only this user can open it.
pub fn private(options: &mut OpenOptions) -> &mut OpenOptions {
    options.mode(0o600)
}

/// Let the new file be opened by the same people as the one it replaces, or else as usual.
pub fn permit(new: &Path, old: Option<&Path>) -> Result<()> {
    let mode = if let Some(old) = old {
        fs::metadata(old)?.permissions().mode() & 0o7777
    } else {
        // The process umask can only be read by setting it.
        let umask = unsafe { libc::umask(0o077) };
        unsafe { libc::umask(umask) };
        0o666 & !u32::from(umask)
    };
    fs::set_permissions(new, Permissions::from_mode(mode))
}

/// The same for a file with settings, which anyone may read unless it was different before.
pub fn permit_settings(new: &File, old: &Path) -> Result<()> {
    let mode = fs::metadata(old).map_or(0o644, |m| m.permissions().mode());
    new.set_permissions(Permissions::from_mode(mode))
}

/// Here a file that must not be written can be replaced all the same.
pub fn unprotect(_: &Path) -> Option<Permissions> {
    None
}

// Programs

/// Whether there is no program with this number any more.
pub fn has_ended(id: u32) -> bool {
    // Signal 0 only asks whether there is such a program.
    libc::pid_t::try_from(id).is_ok_and(|id| id > 0
        && unsafe { libc::kill(id, 0) } != 0 && Error::last_os_error().raw_os_error() == Some(libc::ESRCH))
}

/// Each transfer needs a connection and a file, and macOS allows only 256 of
/// both together unless a program asks for more.
pub fn allow_open_files(wanted: u32) {
    unsafe {
        let (wanted, mut limit): (libc::rlim_t, libc::rlimit) = (wanted.into(), std::mem::zeroed());
        if libc::getrlimit(libc::RLIMIT_NOFILE, &mut limit) == 0 && limit.rlim_cur < wanted {
            limit.rlim_cur = wanted.min(limit.rlim_max);
            libc::setrlimit(libc::RLIMIT_NOFILE, &limit);
        }
    }
}

/// Become this other program. Returns only if that fails.
pub fn replace_with(mut command: Command) -> Error {
    command.exec()
}

fn opener() -> Command {
    Command::new(if cfg!(target_os = "macos") { "open" } else { "xdg-open" })
}

/// Do not wait for it: on some Linux desktops this runs until the browser is closed. It
/// gets its own group, so that Ctrl+C here does not close the browser.
pub fn open_browser(url: &str) {
    let mut command = opener();
    command.arg(url).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).process_group(0);
    if let Ok(mut browser) = command.spawn() {
        std::thread::spawn(move || browser.wait());
    }
}

/// Open a file in the usual text editor, which has a window of its own.
pub fn open_in_editor(path: &Path) -> bool {
    let mut command = opener();
    if cfg!(target_os = "macos") {
        command.arg("-t");
    }
    command.arg(path).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).status().is_ok_and(|s| s.success())
}

/// An ID that stays the same on this computer, if it has one.
#[cfg(target_os = "macos")]
pub fn computer() -> Option<Vec<u8>> {
    let mut id = vec![0u8; 16];
    let wait = libc::timespec { tv_sec: 5, tv_nsec: 0 };
    (unsafe { libc::gethostuuid(id.as_mut_ptr(), &wait) } == 0 && id.iter().any(|b| *b != 0)).then_some(id)
}

#[cfg(not(target_os = "macos"))]
pub fn computer() -> Option<Vec<u8>> {
    let id = fs::read_to_string("/etc/machine-id").ok()?.trim().to_string();
    (id.len() >= 32).then(|| id.into_bytes())
}

// Connections

pub type Socket = RawFd;

pub fn socket(stream: &TcpStream) -> Socket {
    stream.as_raw_fd()
}

/// How many of the bytes written so far the other side has not received yet.
pub fn unsent(socket: Socket, _written: u64) -> u64 {
    let mut bytes: libc::c_int = 0;
    #[cfg(target_vendor = "apple")]
    let result = unsafe {
        let mut size = std::mem::size_of_val(&bytes) as libc::socklen_t;
        libc::getsockopt(socket, libc::SOL_SOCKET, libc::SO_NWRITE, (&raw mut bytes).cast(), &mut size)
    };
    #[cfg(not(target_vendor = "apple"))]
    let result = unsafe { libc::ioctl(socket, libc::TIOCOUTQ, &mut bytes) };
    if result == 0 { bytes.max(0) as u64 } else { 0 }
}

/// Is there something to read, after waiting this long for it?
pub fn readable(socket: Socket, wait: Duration) -> Result<bool> {
    ready(socket, wait)
}

fn ready(file: RawFd, wait: Duration) -> Result<bool> {
    let mut wanted = libc::pollfd { fd: file, events: libc::POLLIN, revents: 0 };
    match unsafe { libc::poll(&mut wanted, 1, wait.as_millis().max(1) as i32) } {
        0 => Ok(false),
        1 => Ok(true),
        _ => match Error::last_os_error() {
            error if error.kind() == ErrorKind::Interrupted => Ok(false),
            error => Err(error),
        },
    }
}

/// From now on writing gives up after this time.
pub fn begin_writing(stream: &TcpStream, wait: Duration) -> Result<()> {
    stream.set_write_timeout(Some(wait))
}

/// After it gave up: can it go on at once? It has already waited.
pub fn writable(_: Socket, _: Duration) -> Result<bool> {
    Ok(false)
}

pub fn end_writing(_: &TcpStream) -> Result<()> {
    Ok(())
}

// The terminal

/// How the keyboard was set.
pub type Keyboard = libc::termios;

/// Columns and rows.
pub fn terminal_size() -> Option<(usize, usize)> {
    let mut size: libc::winsize = unsafe { std::mem::zeroed() };
    let known = unsafe { libc::ioctl(libc::STDOUT_FILENO, libc::TIOCGWINSZ, &mut size) } == 0;
    known.then(|| (size.ws_col.into(), size.ws_row.into()))
}

/// Does the terminal understand how to draw over what is there?
pub fn can_draw() -> bool {
    std::env::var_os("TERM").is_some_and(|t| t != "dumb")
}

/// Is this the program that the terminal belongs to at the moment?
pub fn in_front() -> bool {
    unsafe { libc::tcgetpgrp(libc::STDIN_FILENO) == libc::getpgrp() }
}

/// Drop what was typed or scrolled meanwhile.
pub fn forget_typed() {
    unsafe { libc::tcflush(libc::STDIN_FILENO, libc::TCIFLUSH) };
}

/// Also forgets the keys that were pressed meanwhile.
pub fn restore(keyboard: &Keyboard) {
    unsafe { libc::tcsetattr(libc::STDIN_FILENO, libc::TCSAFLUSH, keyboard) };
}

/// Do not show the keys that are pressed. Ctrl+C still works; Ctrl+Z does not,
/// because it would leave the shell in our window.
pub fn quiet_keyboard(lines: bool) -> Option<Keyboard> {
    let mut before: libc::termios = unsafe { std::mem::zeroed() };
    if unsafe { libc::tcgetattr(libc::STDIN_FILENO, &mut before) } != 0 {
        return None;
    }
    let mut quiet = before;
    quiet.c_lflag &= !(libc::ECHO | libc::ECHONL);
    if !lines {
        quiet.c_lflag &= !libc::ICANON;
    }
    // No beeps when a lot is scrolled at once.
    quiet.c_iflag &= !libc::IMAXBEL;
    quiet.c_cc[libc::VSUSP] = libc::_POSIX_VDISABLE;
    #[cfg(target_os = "macos")]
    {
        quiet.c_cc[libc::VDSUSP] = libc::_POSIX_VDISABLE;
    }
    unsafe { libc::tcsetattr(libc::STDIN_FILENO, libc::TCSANOW, &quiet) };
    Some(before)
}

/// Add what was typed, after waiting this long for it. None if the terminal is gone,
/// and false if nothing was typed.
pub fn typed(found: &mut Vec<u8>, wait: Duration) -> Result<Option<bool>> {
    if !ready(libc::STDIN_FILENO, wait).unwrap_or(false) {
        return Ok(Some(false));
    }
    let mut buffer = [0u8; 256];
    match unsafe { libc::read(libc::STDIN_FILENO, buffer.as_mut_ptr().cast(), buffer.len()) } {
        n if n > 0 => found.extend_from_slice(&buffer[..n as usize]),
        0 => return Ok(None),
        _ => {
            let error = Error::last_os_error();
            if error.kind() != ErrorKind::Interrupted {
                return Err(error);
            }
        }
    }
    Ok(Some(true))
}

// Uninstalling

/// Where install.sh puts the program.
pub fn installed() -> Option<PathBuf> {
    std::env::home_dir().map(|home| home.join(".local/bin/gdmon"))
}

/// The files that install.sh may have added the folder of the program to, and what it
/// wrote there.
fn path_files() -> Vec<(PathBuf, &'static str)> {
    const SH: &str = "\n# GDMon\nexport PATH=\"$HOME/.local/bin:$PATH\"\n";
    const FISH: &str = "\n# GDMon\nset -gx PATH \"$HOME/.local/bin\" $PATH\n";
    let Some(home) = std::env::home_dir() else { return Vec::new() };
    let set = |name: &str| std::env::var_os(name).filter(|v| !v.is_empty()).map(PathBuf::from);
    let mut files: Vec<_> = set("ZDOTDIR").filter(|dir| *dir != home).map(|dir| dir.join(".zshrc")).into_iter().collect();
    files.extend([".zshrc", ".bash_profile", ".bashrc", ".profile"].map(|name| home.join(name)));
    let mut files: Vec<_> = files.into_iter().map(|file| (file, SH)).collect();
    files.push((set("XDG_CONFIG_HOME").unwrap_or(home.join(".config")).join("fish/conf.d/gdmon.fish"), FISH));
    files
}

/// The text without what install.sh added to it. None if that is not there.
fn without(text: &str, added: &str) -> Option<String> {
    // At the beginning there may be no empty line above it.
    let (before, after) = text.split_once(added).or_else(|| text.strip_prefix(&added[1..]).map(|rest| ("", rest)))?;
    // Do not join the lines around it.
    let between = if before.is_empty() || before.ends_with('\n') || after.is_empty() { "" } else { "\n" };
    Some(format!("{before}{between}{after}"))
}

/// Where install.sh added this folder to PATH, for the user.
pub fn on_path(_: &Path) -> Vec<String> {
    path_files().into_iter().filter(|(file, added)| fs::read_to_string(file).is_ok_and(|text| without(&text, added).is_some()))
        .map(|(file, _)| file.display().to_string()).collect()
}

/// Take the folder out of PATH again, where install.sh added it.
pub fn off_path(_: &Path) -> crate::error::Result<()> {
    for (file, added) in path_files() {
        let Some(text) = fs::read_to_string(&file).ok().and_then(|text| without(&text, added)) else { continue };
        if text.is_empty() && added.contains("set -gx") {
            fs::remove_file(&file)?; // it was only for us
        } else {
            // The file itself, if this is a link to it.
            crate::config::write_whole(&file.canonicalize()?, &text, true)?;
        }
    }
    Ok(())
}

/// Remove the program, which may be this one.
pub fn remove_program(program: &Path) -> Result<()> {
    fs::remove_file(program)
}

#[cfg(test)]
mod tests {
    use super::without;

    #[test]
    fn takes_back_what_the_installer_added() {
        let added = "\n# GDMon\nline\n";
        for (text, expected) in [
            ("", None), ("# GDMon\nother\n", None), ("# GDMon\nline 2\n", None),
            ("\n# GDMon\nline\n", Some("")), ("# GDMon\nline\na\n", Some("a\n")),
            ("a\n\n# GDMon\nline\n", Some("a\n")), ("a\n\n# GDMon\nline\nb\n", Some("a\nb\n")),
            ("a\n# GDMon\nline\n", Some("a")), ("a\n# GDMon\nline\nb\n", Some("a\nb\n")),
        ] {
            assert_eq!(without(text, added).as_deref(), expected, "{text:?}");
        }
    }
}
