//! The terminal: its size, and a full window that gives way to the normal
//! screen again, however the program ends.

use std::io::{IsTerminal, Write};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;
use std::time::Duration;
use crate::system::{self, Keyboard};

/// While the window is open: how the keyboard was set before, if it was changed.
static WINDOW: Mutex<Option<Option<Keyboard>>> = Mutex::new(None);

/// Have the terminal send us the mouse wheel, which we ignore. Otherwise it would
/// scroll away from the window, to what was printed before.
const MOUSE_ON: &str = "\x1b[?1000h\x1b[?1006h";
const MOUSE_OFF: &str = "\x1b[?1006l\x1b[?1000l";

/// The window has a title of its own. Terminals that cannot bring back the one
/// from before show their usual one when it is empty.
const KEEP_TITLE: &str = "\x1b[22;0t";
const OLD_TITLE: &str = "\x1b]0;\x07\x1b[23;0t";

/// The program is about to end: nothing may be drawn over the normal screen.
static ENDING: AtomicBool = AtomicBool::new(false);

/// Columns and rows.
pub fn size() -> (usize, usize) {
    system::terminal_size().filter(|(columns, rows)| *columns > 0 && *rows > 0).unwrap_or((80, 24))
}

/// Can text be drawn over here?
pub fn can_draw() -> bool {
    std::io::stdout().is_terminal() && system::can_draw()
}

/// Is this the program that the terminal belongs to at the moment?
pub fn is_ours() -> bool {
    std::io::stdin().is_terminal() && system::in_front()
}

/// Like `draw`, but keeps what was typed.
pub fn write(text: &str) {
    let mut out = std::io::stdout().lock();
    let _ = out.write_all(text.as_bytes()).and_then(|_| out.flush());
}

pub fn draw(text: &str) {
    let mut out = std::io::stdout().lock();
    if ENDING.load(Ordering::SeqCst) {
        return;
    }
    let _ = out.write_all(text.as_bytes()).and_then(|_| out.flush());
    // Drop what was typed or scrolled meanwhile. If it piled up, not even Ctrl+C
    // would get through any more.
    let window = WINDOW.try_lock().is_ok_and(|window| matches!(*window, Some(Some(_))));
    if window || KEYS.try_lock().is_ok_and(|keys| keys.is_some()) {
        system::forget_typed();
    }
}

/// Switch to an empty screen without cursor, or back to the normal one, which is
/// then as it was. Doing the same twice does no harm.
pub fn window(open: bool) {
    let mut window = WINDOW.lock().unwrap_or_else(|p| p.into_inner());
    if open && window.is_none() && !ENDING.load(Ordering::SeqCst) {
        let keyboard = quiet_keyboard(true);
        write(KEEP_TITLE);
        write("\x1b[?1049h\x1b[?25l\x1b[H\x1b[J");
        if keyboard.is_some() {
            write(MOUSE_ON);
        }
        *window = Some(keyboard);
    } else if let Some(keyboard) = if open { None } else { window.take() } {
        if keyboard.is_some() {
            write(MOUSE_OFF);
        }
        write("\x1b[?25h\x1b[?1049l");
        write(OLD_TITLE);
        if let Some(before) = keyboard {
            // Scrolling may still be on its way to us.
            std::thread::sleep(Duration::from_millis(50));
            // Also forgets the keys that were pressed meanwhile.
            system::restore(&before);
        }
    }
}

/// How the keyboard was set before a line that keys would push out of place.
static KEYS: Mutex<Option<Keyboard>> = Mutex::new(None);

/// Ignore the keys that are pressed, except Ctrl+C, or go back to normal.
pub fn quiet(on: bool) {
    let mut keys = KEYS.lock().unwrap_or_else(|p| p.into_inner());
    if on {
        if keys.is_none() && !ENDING.load(Ordering::SeqCst) {
            // If whole lines were still read, macOS would show a key as the cursor,
            // as for a password.
            *keys = quiet_keyboard(false);
        }
    } else if let Some(before) = keys.take() {
        // Also forgets the keys that were pressed meanwhile.
        system::restore(&before);
    }
}

/// None if the terminal belongs to another program.
fn quiet_keyboard(lines: bool) -> Option<Keyboard> {
    if is_ours() { system::quiet_keyboard(lines) } else { None }
}

/// What was typed, after waiting a moment for it; None if the terminal is gone.
/// The keyboard must be `quiet`, or only whole lines arrive.
pub fn typed() -> std::io::Result<Option<Vec<u8>>> {
    let mut found = Vec::new();
    let mut wait = 100;
    // Esc alone cancels, but it also begins what the arrow keys send, and that
    // may arrive in pieces.
    while found.is_empty() || found.ends_with(b"\x1b") || found.ends_with(b"\x1b[") {
        match system::typed(&mut found, Duration::from_millis(wait))? {
            None => return Ok(None),
            Some(false) => break,
            Some(true) => wait = 50,
        }
    }
    Ok(Some(found))
}

/// Close the window and end at once, while another thread may still be drawing.
pub fn quit(code: i32) -> ! {
    ENDING.store(true, Ordering::SeqCst);
    // The other way round as in setup, where the window was opened first.
    quiet(false);
    window(false);
    let _no_more_drawing = std::io::stdout().lock();
    std::process::exit(code)
}

/// Close the window before the message of a crash is printed.
pub fn close_on_crash() {
    let print = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        // Crashes in other threads are caught, and the program goes on.
        if std::thread::current().name() == Some("main") {
            quiet(false);
            window(false);
        }
        print(info);
    }));
}
