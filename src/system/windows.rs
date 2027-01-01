//! Windows 10 and later.

use super::Stamp;
use std::fs::{self, File, Metadata, OpenOptions, Permissions};
use std::io::{Error, ErrorKind, Result};
use std::net::TcpStream;
use std::os::windows::fs::OpenOptionsExt;
use std::os::windows::io::{AsRawHandle, AsRawSocket, RawSocket};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};
use windows_sys::Win32::Foundation::{CloseHandle, ERROR_ACCESS_DENIED, ERROR_INVALID_PARAMETER, ERROR_LOCK_VIOLATION, ERROR_SHARING_VIOLATION, ERROR_USER_MAPPED_FILE, HANDLE, INVALID_HANDLE_VALUE, STILL_ACTIVE, WAIT_OBJECT_0};
use windows_sys::Win32::Networking::WinSock as net;
use windows_sys::Win32::Storage::FileSystem as disk;
use windows_sys::Win32::System::Console as console;
use windows_sys::Win32::System::Registry as registry;
use windows_sys::Win32::System::Threading as threads;

// Files

pub fn stamp(path: &Path, _: &Metadata) -> Result<Stamp> {
    // Only asks about the item itself, also if it is a folder or a link.
    let file = OpenOptions::new().access_mode(disk::FILE_READ_ATTRIBUTES)
        .custom_flags(disk::FILE_FLAG_BACKUP_SEMANTICS | disk::FILE_FLAG_OPEN_REPARSE_POINT).open(path)?;
    let (mut about, mut times): (disk::BY_HANDLE_FILE_INFORMATION, disk::FILE_BASIC_INFO) = unsafe { std::mem::zeroed() };
    let handle = file.as_raw_handle() as HANDLE;
    if unsafe { disk::GetFileInformationByHandle(handle, &mut about) } == 0
        || unsafe { disk::GetFileInformationByHandleEx(handle, disk::FileBasicInfo, (&raw mut times).cast(), size_of_val(&times) as u32) } == 0 {
        return Err(Error::last_os_error());
    }
    let long = |high: u32, low: u32| (u64::from(high) << 32) | u64::from(low);
    Ok((about.dwVolumeSerialNumber.into(), long(about.nFileIndexHigh, about.nFileIndexLow), long(about.nFileSizeHigh, about.nFileSizeLow),
        times.LastWriteTime, 0, times.ChangeTime, 0))
}

/// A number that stays with a folder when it is moved.
pub fn folder_id(_: &Path, ino: u64) -> u64 {
    ino
}

/// The place of this item in the folder. The parts of `rel` are separated by "/", which
/// a canonical path does not understand.
pub fn place(root: &Path, rel: &str) -> PathBuf {
    root.join(rel.replace('/', "\\"))
}

/// The other way round: what is between the folder and this path.
pub fn rel(path: &str) -> std::borrow::Cow<'_, str> {
    path.replace('\\', "/").into()
}

/// A path as people know it, not \\?\C:\folder.
pub fn plain(path: &str) -> &str {
    path.strip_prefix(r"\\?\").filter(|rest| rest.as_bytes().get(1) == Some(&b':')).unwrap_or(path)
}

/// Does this error say that another program is using the file?
pub fn in_use(error: &Error) -> bool {
    let code = error.raw_os_error().map(|code| code as u32);
    matches!(code, Some(ERROR_ACCESS_DENIED | ERROR_SHARING_VIOLATION | ERROR_LOCK_VIOLATION | ERROR_USER_MAPPED_FILE))
}

/// Is this only the news that something inside a folder has changed, which is told
/// separately anyway?
pub fn only_folders(event: &notify::Event) -> bool {
    use notify::event::{EventKind, ModifyKind};
    matches!(event.kind, EventKind::Modify(ModifyKind::Any)) && event.paths.iter().all(|path| path.is_dir())
}

/// Can no file here have this name?
pub fn bad_name(name: &str) -> bool {
    super::refused_by_windows(name)
}

/// Create a folder, and those above it. In the home folder only this user, the system
/// and administrators can open it anyway.
pub fn private_folder(path: &Path) -> Result<()> {
    fs::create_dir_all(path)
}

pub fn private(options: &mut OpenOptions) -> &mut OpenOptions {
    options
}

/// A new file is open to the same people as the folder it is in.
pub fn permit(_: &Path, _: Option<&Path>) -> Result<()> {
    Ok(())
}

pub fn permit_settings(_: &File, _: &Path) -> Result<()> {
    Ok(())
}

/// Let a read-only file be replaced. The result is how it was, to be set again.
pub fn unprotect(path: &Path) -> Option<Permissions> {
    let before = fs::metadata(path).ok()?.permissions();
    let mut open = before.clone();
    open.set_readonly(false);
    (before.readonly() && fs::set_permissions(path, open).is_ok()).then_some(before)
}

// Programs

/// Whether there is no program with this number any more.
pub fn has_ended(id: u32) -> bool {
    unsafe {
        let program = threads::OpenProcess(threads::PROCESS_QUERY_LIMITED_INFORMATION, 0, id);
        if program.is_null() {
            return Error::last_os_error().raw_os_error() == Some(ERROR_INVALID_PARAMETER as i32);
        }
        let mut code = 0;
        let known = threads::GetExitCodeProcess(program, &mut code) != 0;
        CloseHandle(program);
        known && code != STILL_ACTIVE as u32
    }
}

/// There is no such limit here.
pub fn allow_open_files(_: u32) {}

/// Run this other program instead. Returns only if that fails.
pub fn replace_with(mut command: Command) -> Error {
    match command.status() {
        Ok(status) => std::process::exit(status.code().unwrap_or(1)),
        Err(error) => error,
    }
}

pub fn open_browser(url: &str) {
    let _ = Command::new("rundll32").args(["url.dll,FileProtocolHandler", url]).status();
}

/// Open a file in the usual text editor, which has a window of its own.
pub fn open_in_editor(path: &Path) -> bool {
    let path = path.to_string_lossy();
    Command::new("notepad").arg(plain(&path)).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).spawn().is_ok()
}

/// An ID that stays the same on this computer, if it has one.
pub fn computer() -> Option<Vec<u8>> {
    let wide = |text: &str| text.encode_utf16().chain([0]).collect::<Vec<u16>>();
    let (key, name, mut id) = (wide(r"SOFTWARE\Microsoft\Cryptography"), wide("MachineGuid"), [0u16; 64]);
    let mut size = size_of_val(&id) as u32;
    // A program for another kind of processor would otherwise see another registry.
    let flags = registry::RRF_RT_REG_SZ | registry::RRF_SUBKEY_WOW6464KEY;
    let result = unsafe {
        registry::RegGetValueW(registry::HKEY_LOCAL_MACHINE, key.as_ptr(), name.as_ptr(), flags, std::ptr::null_mut(), id.as_mut_ptr().cast(), &mut size)
    };
    let id = String::from_utf16_lossy(&id[..id.iter().position(|c| *c == 0)?]);
    (result == 0 && id.len() >= 32).then(|| id.into_bytes())
}

// Connections

pub type Socket = RawSocket;

pub fn socket(stream: &TcpStream) -> Socket {
    stream.as_raw_socket()
}

/// How many of the bytes written so far the other side has not received yet.
pub fn unsent(socket: Socket, written: u64) -> u64 {
    const SIO_TCP_INFO: u32 = net::IOC_INOUT | net::IOC_VENDOR | 39;
    let (version, mut about, mut size) = (0u32, unsafe { std::mem::zeroed::<net::TCP_INFO_v0>() }, 0);
    let result = unsafe {
        net::WSAIoctl(socket as net::SOCKET, SIO_TCP_INFO, (&raw const version).cast(), size_of_val(&version) as u32,
                      (&raw mut about).cast(), size_of_val(&about) as u32, &mut size, std::ptr::null_mut(), None)
    };
    let arrived = about.BytesOut.saturating_sub(about.BytesRetrans.into()).saturating_sub(about.BytesInFlight.into());
    if result == 0 { written.saturating_sub(arrived) } else { 0 }
}

fn poll(socket: Socket, events: i16, wait: Duration) -> Result<bool> {
    let mut wanted = net::WSAPOLLFD { fd: socket as net::SOCKET, events, revents: 0 };
    match unsafe { net::WSAPoll(&mut wanted, 1, wait.as_millis().max(1) as i32) } {
        0 => Ok(false),
        1 => Ok(true),
        _ => Err(Error::from_raw_os_error(unsafe { net::WSAGetLastError() })),
    }
}

/// Is there something to read, after waiting this long for it?
pub fn readable(socket: Socket, wait: Duration) -> Result<bool> {
    poll(socket, net::POLLRDNORM, wait)
}

/// Until `end_writing`, writing never waits. A time limit would be of no use: once it
/// has passed, the connection must not be used any more.
pub fn begin_writing(stream: &TcpStream, _: Duration) -> Result<()> {
    stream.set_nonblocking(true)
}

/// Can it go on, after waiting this long?
pub fn writable(socket: Socket, wait: Duration) -> Result<bool> {
    poll(socket, net::POLLWRNORM, wait)
}

pub fn end_writing(stream: &TcpStream) -> Result<()> {
    stream.set_nonblocking(false)
}

// The terminal

/// How the keyboard was set.
pub type Keyboard = u32;

fn handle(which: u32) -> Option<HANDLE> {
    let handle = unsafe { console::GetStdHandle(which) };
    (!handle.is_null() && handle != INVALID_HANDLE_VALUE).then_some(handle)
}

fn mode(handle: HANDLE) -> Option<u32> {
    let mut mode = 0;
    (unsafe { console::GetConsoleMode(handle, &mut mode) } != 0).then_some(mode)
}

/// Columns and rows.
pub fn terminal_size() -> Option<(usize, usize)> {
    let mut about: console::CONSOLE_SCREEN_BUFFER_INFO = unsafe { std::mem::zeroed() };
    let known = unsafe { console::GetConsoleScreenBufferInfo(handle(console::STD_OUTPUT_HANDLE)?, &mut about) } != 0;
    let window = about.srWindow;
    let count = |from: i16, to: i16| usize::try_from(i32::from(to) - i32::from(from) + 1).unwrap_or(0);
    known.then(|| (count(window.Left, window.Right), count(window.Top, window.Bottom)))
}

/// Does the terminal understand how to draw over what is there? It may have to be told.
pub fn can_draw() -> bool {
    let Some(out) = handle(console::STD_OUTPUT_HANDLE) else { return false };
    mode(out).is_some_and(|mode| unsafe {
        console::SetConsoleMode(out, mode | console::ENABLE_PROCESSED_OUTPUT | console::ENABLE_VIRTUAL_TERMINAL_PROCESSING) != 0
    })
}

/// There is no such thing as a program in the background of a terminal here.
pub fn in_front() -> bool {
    true
}

/// Drop what was typed or scrolled meanwhile.
pub fn forget_typed() {
    if let Some(input) = handle(console::STD_INPUT_HANDLE) {
        unsafe { console::FlushConsoleInputBuffer(input) };
    }
}

/// Also forgets the keys that were pressed meanwhile.
pub fn restore(keyboard: &Keyboard) {
    forget_typed();
    if let Some(input) = handle(console::STD_INPUT_HANDLE) {
        unsafe { console::SetConsoleMode(input, *keyboard) };
    }
}

/// Do not show the keys that are pressed. Ctrl+C still works. The arrow keys arrive
/// in the same way as on other systems.
pub fn quiet_keyboard(_lines: bool) -> Option<Keyboard> {
    let input = handle(console::STD_INPUT_HANDLE)?;
    let before = mode(input)?;
    let quiet = before & !(console::ENABLE_ECHO_INPUT | console::ENABLE_LINE_INPUT)
        | console::ENABLE_PROCESSED_INPUT | console::ENABLE_VIRTUAL_TERMINAL_INPUT;
    (unsafe { console::SetConsoleMode(input, quiet) } != 0).then_some(before)
}

/// Add what was typed, after waiting this long for it. None if the terminal is gone,
/// and false if nothing was typed.
pub fn typed(found: &mut Vec<u8>, wait: Duration) -> Result<Option<bool>> {
    let Some(input) = handle(console::STD_INPUT_HANDLE) else { return Ok(None) };
    let end = Instant::now() + wait;
    loop {
        let left = end.saturating_duration_since(Instant::now());
        if unsafe { threads::WaitForSingleObject(input, left.as_millis() as u32) } != WAIT_OBJECT_0 {
            return Ok(Some(false));
        }
        // Something happened, but perhaps only that a key was released.
        let (mut events, mut count) = (unsafe { std::mem::zeroed::<[console::INPUT_RECORD; 64]>() }, 0);
        if unsafe { console::ReadConsoleInputW(input, events.as_mut_ptr(), events.len() as u32, &mut count) } == 0 {
            return match Error::last_os_error() {
                error if error.kind() == ErrorKind::Interrupted => Ok(Some(false)),
                _ => Ok(None),
            };
        }
        let units = events[..count as usize].iter().filter(|e| u32::from(e.EventType) == console::KEY_EVENT)
            .map(|e| unsafe { e.Event.KeyEvent }).filter(|key| key.bKeyDown != 0)
            .map(|key| unsafe { key.uChar.UnicodeChar }).filter(|unit| *unit != 0);
        let before = found.len();
        for c in char::decode_utf16(units) {
            found.extend_from_slice(c.unwrap_or(char::REPLACEMENT_CHARACTER).encode_utf8(&mut [0; 4]).as_bytes());
        }
        if found.len() > before {
            return Ok(Some(true));
        }
        if Instant::now() >= end {
            return Ok(Some(false));
        }
    }
}

// Uninstalling

/// Where install.sh puts the program.
pub fn installed() -> Option<PathBuf> {
    std::env::var_os("LOCALAPPDATA").filter(|v| !v.is_empty()).map(|data| PathBuf::from(data).join(r"Programs\gdmon\gdmon.exe"))
}

fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain([0]).collect()
}

/// PATH of this user as it is saved, with names such as %USERPROFILE%, and its type.
fn saved_path() -> Option<(String, u32)> {
    let (key, name, flags) = (wide("Environment"), wide("Path"), registry::RRF_RT_REG_SZ | registry::RRF_RT_REG_EXPAND_SZ | registry::RRF_NOEXPAND);
    let (mut kind, mut size) = (0, 0);
    let mut read = |text: *mut u16, size: &mut u32| unsafe {
        registry::RegGetValueW(registry::HKEY_CURRENT_USER, key.as_ptr(), name.as_ptr(), flags, &mut kind, text.cast(), size)
    };
    if read(std::ptr::null_mut(), &mut size) != 0 {
        return None;
    }
    let mut text = vec![0u16; size as usize / 2 + 1];
    size = size_of_val(&text[..]) as u32;
    if read(text.as_mut_ptr(), &mut size) != 0 {
        return None;
    }
    let end = text.iter().position(|c| *c == 0)?;
    Some((String::from_utf16(&text[..end]).ok()?, kind))
}

/// PATH without this folder. None if it is not in there.
fn without(path: &str, folder: &str) -> Option<String> {
    let same = |entry: &&str| entry.trim_end_matches('\\').to_lowercase() == folder.trim_end_matches('\\').to_lowercase();
    path.split(';').any(|entry| same(&entry)).then(|| path.split(';').filter(|entry| !same(entry)).collect::<Vec<_>>().join(";"))
}

fn folder_of(program: &Path) -> String {
    plain(&program.parent().unwrap_or(program).to_string_lossy()).to_string()
}

/// Where install.sh added this folder to PATH, for the user.
pub fn on_path(program: &Path) -> Vec<String> {
    let listed = saved_path().is_some_and(|(path, _)| without(&path, &folder_of(program)).is_some());
    listed.then(|| "your user settings".into()).into_iter().collect()
}

/// Take the folder out of PATH again.
pub fn off_path(program: &Path) -> crate::error::Result<()> {
    use windows_sys::Win32::UI::WindowsAndMessaging as windows;
    let Some((path, kind)) = saved_path() else { return Ok(()) };
    let Some(path) = without(&path, &folder_of(program)) else { return Ok(()) };
    let (key, name, text) = (wide("Environment"), wide("Path"), wide(&path));
    let result = unsafe {
        registry::RegSetKeyValueW(registry::HKEY_CURRENT_USER, key.as_ptr(), name.as_ptr(), kind, text.as_ptr().cast(), size_of_val(&text[..]) as u32)
    };
    if result != 0 {
        return Err(Error::from_raw_os_error(result as i32).into());
    }
    // Tells running programs, so that new terminals know it.
    unsafe {
        windows::SendMessageTimeoutW(windows::HWND_BROADCAST, windows::WM_SETTINGCHANGE, 0, key.as_ptr() as isize,
                                     windows::SMTO_ABORTIFHUNG, 1000, std::ptr::null_mut());
    }
    Ok(())
}

/// Remove the program, which may be this one. Windows does not delete a program that is
/// running, but lets us rename it. Another one deletes it as soon as we have ended; if
/// that fails, install.sh does the next time.
pub fn remove_program(program: &Path) -> Result<()> {
    use std::os::windows::process::CommandExt;
    let folder = program.parent().unwrap_or(program);
    super::patiently(|| fs::rename(program, folder.join(format!("gdmon-old-{}.exe", std::process::id()))))?;
    let old = r#""%GDMON_FOLDER%\gdmon-old-*.exe""#;
    let _ = Command::new("cmd")
        .raw_arg(format!(r#"/d /c "(for /l %i in (1,1,30) do @if exist {old} (del /q /f {old} & if exist {old} ping -n 2 127.0.0.1)) & rmdir "%GDMON_FOLDER%"""#))
        .env("GDMON_FOLDER", folder_of(program)).current_dir(std::env::temp_dir())
        .stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null())
        .creation_flags(threads::CREATE_NO_WINDOW).spawn();
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::without;

    #[test]
    fn takes_the_folder_out_of_path() {
        let folder = r"C:\Users\a\gdmon";
        for (path, expected) in [
            ("", None), (r"C:\x;%USERPROFILE%\bin", None), (r"C:\Users\a\gdmon2", None),
            (r"C:\Users\a\gdmon", Some("")), (r"C:\x;%A%\b;c:\users\A\gdmon\", Some(r"C:\x;%A%\b")), (r"C:\Users\a\gdmon;C:\x;", Some(r"C:\x;")),
        ] {
            assert_eq!(without(path, folder).as_deref(), expected, "{path}");
        }
    }
}
