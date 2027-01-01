//! How much of what we sent still waits in this computer. The system takes megabytes for
//! each connection at once, and on a slow line needs minutes to really send them.
//! This also tells a slow connection from a dead one, which no time limit could.

use crate::error::lock;
use crate::progress::{current, Moving};
use crate::system::{self, unsent, Socket};
use std::io::{Error, ErrorKind, IoSlice, Read, Result, Write};
use std::net::TcpStream;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use ureq::{ReadWrite, TlsConnector};

/// Look this often whether anything moves.
const LOOK: Duration = Duration::from_secs(1);
/// Less than this is no movement: the system goes on offering a dead connection single bytes.
const REAL: u64 = 1024;

/// How long to wait for a connection on which nothing moves.
#[derive(Clone, Copy, Debug)]
struct Limits {
    /// While something is still to be sent.
    dead: Duration,
    /// When all has arrived: Google may need a moment for a large file.
    silent: Duration,
}

/// Makes encrypted connections and keeps an eye on them.
pub struct Lines {
    tls: Arc<rustls::ClientConfig>,
    open: Arc<Open>,
    limits: Limits,
}

#[derive(Default, Debug)]
struct Open(Mutex<Vec<Arc<Line>>>);

#[derive(Debug)]
struct Line {
    socket: Socket,
    /// Bytes given to the system.
    written: AtomicU64,
    /// The large file that was sent last.
    file: Mutex<Option<Arc<Moving>>>,
}

#[derive(Debug)]
struct Watched {
    inner: Box<dyn ReadWrite>,
    line: Option<Arc<Line>>,
    open: Arc<Open>,
    limits: Limits,
    watch: Watch,
    /// Given up. The encryption hides an error at first and would try again.
    dead: bool,
}

impl Lines {
    pub fn new() -> Self {
        let roots = rustls::RootCertStore { roots: webpki_roots::TLS_SERVER_ROOTS.to_vec() };
        #[allow(deprecated)] // ureq uses this one by itself
        let tls = rustls::ClientConfig::builder_with_provider(rustls::crypto::ring::default_provider().into())
            .with_protocol_versions(&[&rustls::version::TLS12, &rustls::version::TLS13])
            .expect("the provider supports both versions")
            .with_root_certificates(roots).with_no_client_auth();
        // A very slow line that many files share can rest for half a minute.
        let limits = Limits { dead: Duration::from_secs(60), silent: Duration::from_secs(60) };
        Lines { tls: Arc::new(tls), open: Arc::default(), limits }
    }

    /// Bytes that wait: of everything, and of large files alone, which also learn their part.
    pub fn waiting(&self) -> (u64, u64) {
        let open = lock(&self.open.0); // so none of them is closed meanwhile
        // The pieces of one file may take different connections.
        open.iter().filter_map(|l| lock(&l.file).clone()).for_each(|f| f.wait(None));
        let (mut all, mut large) = (0, 0);
        for line in open.iter() {
            let bytes = line.unsent();
            all += bytes;
            if let (1.., Some(file)) = (bytes, &*lock(&line.file)) {
                large += bytes;
                file.wait(Some(bytes));
            }
        }
        (all, large)
    }

    fn watch(&self, inner: Box<dyn ReadWrite>) -> Watched {
        let line = inner.socket().map(|s| Arc::new(Line { socket: system::socket(s), written: AtomicU64::new(0), file: Mutex::default() }));
        lock(&self.open.0).extend(line.clone());
        Watched { inner, line, open: self.open.clone(), limits: self.limits, watch: Watch::new(), dead: false }
    }
}

impl TlsConnector for Lines {
    fn connect(&self, name: &str, io: Box<dyn ReadWrite>) -> std::result::Result<Box<dyn ReadWrite>, ureq::Error> {
        self.tls.connect(name, Box::new(self.watch(io)))
    }
}

impl Line {
    /// Bytes the other side has not received yet.
    fn unsent(&self) -> u64 {
        unsent(self.socket, self.written.load(Ordering::Relaxed))
    }
}

impl Watched {
    fn note(&self) {
        let Some(line) = &self.line else { return };
        let (now, mut file) = (current(), lock(&line.file));
        if now.as_ref().map(Arc::as_ptr) != file.as_ref().map(Arc::as_ptr) {
            if let Some(before) = std::mem::replace(&mut *file, now) {
                before.wait(None);
            }
        }
    }
}

/// Notices when nothing moves on a connection any more.
#[derive(Debug)]
struct Watch {
    /// How many bytes had arrived when it last moved.
    arrived: u64,
    since: Instant,
}

impl Watch {
    fn new() -> Self {
        Watch { arrived: 0, since: Instant::now() }
    }

    /// Something is sent or awaited. If nothing was on its way, the time starts now.
    fn begin(&mut self, written: u64, unsent: u64) {
        if unsent == 0 {
            (self.arrived, self.since) = (written, Instant::now());
        }
    }

    fn look(&mut self, written: u64, unsent: u64, limits: Limits) -> Result<()> {
        let arrived = written.saturating_sub(unsent);
        if arrived >= self.arrived + REAL || (unsent == 0 && arrived > self.arrived) {
            (self.arrived, self.since) = (arrived, Instant::now());
        }
        let limit = if unsent > 0 { limits.dead } else { limits.silent };
        if self.since.elapsed() < limit { Ok(()) } else { Err(dead()) }
    }
}

fn dead() -> Error {
    Error::new(ErrorKind::TimedOut, "nothing moves on this connection")
}

impl Watched {
    /// Send, for as long as anything moves.
    fn send(&mut self, write: impl FnMut(&mut dyn ReadWrite) -> Result<usize>) -> Result<usize> {
        if self.dead {
            return Err(dead());
        }
        let result = self.try_send(write);
        self.dead = matches!(&result, Err(e) if e.kind() == ErrorKind::TimedOut);
        result
    }

    fn try_send(&mut self, mut write: impl FnMut(&mut dyn ReadWrite) -> Result<usize>) -> Result<usize> {
        self.note();
        let Some(line) = self.line.clone() else { return write(&mut *self.inner) };
        // Each time, because ureq sets its own limit, of minutes or none at all, after
        // the encryption has begun and whenever a connection is used again.
        let look = LOOK.min(self.limits.dead);
        self.inner.socket().map_or(Ok(()), |s| system::begin_writing(s, look))?;
        self.watch.begin(line.written.load(Ordering::Relaxed), line.unsent());
        let result = loop {
            match write(&mut *self.inner) {
                Ok(n) => {
                    line.written.fetch_add(n as u64, Ordering::Relaxed);
                    break Ok(n);
                }
                Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {
                    let more = system::writable(line.socket, look);
                    if let Err(error) = more.and_then(|more| if more { Ok(()) } else { self.look(&line) }) {
                        break Err(error);
                    }
                }
                other => break other,
            }
        };
        self.inner.socket().map_or(Ok(()), system::end_writing)?;
        result
    }

    fn look(&mut self, line: &Line) -> Result<()> {
        self.watch.look(line.written.load(Ordering::Relaxed), line.unsent(), self.limits)
    }
}

impl Watched {
    fn try_read(&mut self, buffer: &mut [u8]) -> Result<usize> {
        let Some(line) = self.line.clone() else { return self.inner.read(buffer) };
        // The time left for the whole request.
        let end = self.inner.socket().and_then(|s| s.read_timeout().ok()?).map(|t| Instant::now() + t);
        self.watch.begin(line.written.load(Ordering::Relaxed), line.unsent());
        loop {
            let left = end.map_or(LOOK, |end| end.saturating_duration_since(Instant::now()));
            if left.is_zero() {
                return Err(dead());
            }
            let look = left.min(LOOK).min(self.limits.dead);
            if system::readable(line.socket, look)? {
                return self.inner.read(buffer);
            }
            self.look(&line)?;
        }
    }
}

impl Drop for Watched {
    fn drop(&mut self) {
        if let Some(line) = &self.line {
            lock(&self.open.0).retain(|l| !Arc::ptr_eq(l, line));
            if let Some(file) = &*lock(&line.file) {
                file.wait(None);
            }
        }
    }
}

impl Read for Watched {
    fn read(&mut self, buffer: &mut [u8]) -> Result<usize> {
        if self.dead {
            return Err(dead());
        }
        let result = self.try_read(buffer);
        self.dead = matches!(&result, Err(e) if e.kind() == ErrorKind::TimedOut);
        result
    }
}

impl Write for Watched {
    fn write(&mut self, bytes: &[u8]) -> Result<usize> {
        self.send(|to| to.write(bytes))
    }
    fn write_vectored(&mut self, parts: &[IoSlice]) -> Result<usize> {
        self.send(|to| to.write_vectored(parts))
    }
    fn flush(&mut self) -> Result<()> {
        self.inner.flush()
    }
}

impl ReadWrite for Watched {
    fn socket(&self) -> Option<&TcpStream> {
        self.inner.socket()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::progress::{carry, moving, Progress};
    use std::time::Duration;

    #[test]
    fn knows_what_has_not_left_yet() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let stream = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        stream.set_nonblocking(true).unwrap();
        let (mut other, _) = listener.accept().unwrap();
        let mut lines = Lines::new();
        lines.limits.dead = Duration::from_millis(20); // to see soon that it is full
        let mut line = lines.watch(Box::new(stream));
        let mut progress = Progress::new(Box::new(|_| ()), Box::new(|| (80, 24)));
        let file = progress.start("k", "f", 100_000_000).unwrap();
        carry(Some(file.clone()));
        let mut total = 0;
        // The other side may take some of it later, so go on until nothing moves.
        let mut fill = |line: &mut Watched| loop {
            let before = total;
            while let Ok(n) = line.write(&[7; 10_000]) {
                total += n as u64;
                moving(n as u64);
            }
            line.dead = false; // only full
            if total == before {
                return total;
            }
            std::thread::sleep(Duration::from_millis(100));
        };
        let sent = fill(&mut line);
        let (all, large) = lines.waiting();
        assert!(all > 0 && all == large && all <= sent, "{all} {large} {sent}");
        assert_eq!(file.done(), sent - all);
        other.read_exact(&mut vec![0; sent as usize]).unwrap();
        std::thread::sleep(Duration::from_millis(100));
        assert_eq!((lines.waiting(), file.done()), ((0, 0), sent));

        // A small file on the same connection is not part of the large one.
        carry(None);
        fill(&mut line);
        let (all, large) = lines.waiting();
        assert!(all > 0 && large == 0 && file.done() == sent, "{all} {large}");
        drop(line);
        assert_eq!(lines.waiting(), (0, 0), "closed");
    }

    /// Our end, watched with short limits, and the other end.
    fn pair(dead: u64, silent: u64) -> (Lines, Watched, TcpStream) {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let stream = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let mut lines = Lines::new();
        lines.limits = Limits { dead: Duration::from_millis(dead), silent: Duration::from_millis(silent) };
        let line = lines.watch(Box::new(stream));
        (lines, line, listener.accept().unwrap().0)
    }

    fn ended(result: Result<()>, begun: Instant, least: u64) {
        assert_eq!(result.unwrap_err().kind(), ErrorKind::TimedOut);
        let took = begun.elapsed();
        assert!(took >= Duration::from_millis(least) && took < Duration::from_millis(least + 3000), "{took:?} instead of {least} ms");
    }

    #[test]
    fn a_dead_connection_is_given_up_while_sending() {
        let (_lines, mut line, _other) = pair(500, 60_000);
        // Written to before, and then ureq removes the limit.
        line.write_all(b"x").unwrap();
        line.socket().unwrap().set_write_timeout(None).unwrap();
        let begun = Instant::now();
        // In pieces, because Windows would take any amount at once.
        ended((0..5000).try_for_each(|_| line.write_all(&[7; 10_000])), begun, 500);
        // And not tried again, whatever the encryption makes of the error.
        let begun = Instant::now();
        assert!(line.write(b"x").is_err() && line.write_vectored(&[IoSlice::new(b"x")]).is_err() && line.read(&mut [0; 10]).is_err());
        assert!(begun.elapsed() < Duration::from_millis(100));
    }

    #[test]
    fn a_dead_connection_is_given_up_while_waiting_for_the_reply() {
        // Some of it never leaves, although the request may take ten minutes.
        let (_lines, mut line, mut other) = pair(500, 60_000);
        line.socket().unwrap().set_nonblocking(true).unwrap();
        let mut quiet = 0;
        while quiet < 3 {
            // Directly, because the watched one would wait.
            if let Ok(n) = line.inner.write(&[7; 100_000]) {
                line.line.as_ref().unwrap().written.fetch_add(n as u64, Ordering::Relaxed);
                quiet = 0;
            } else {
                quiet += 1;
                std::thread::sleep(Duration::from_millis(50));
            }
        }
        line.socket().unwrap().set_nonblocking(false).unwrap();
        line.socket().unwrap().set_read_timeout(Some(Duration::from_secs(600))).unwrap();
        // Within one computer, Windows Server 2022 lets all of it arrive. That is the next case.
        if line.line.as_ref().unwrap().unsent() > 0 {
            let begun = Instant::now();
            ended(line.read(&mut [0; 10]).map(drop), begun, 500);
        } else {
            assert!(cfg!(windows), "something should be stuck");
        }

        // All of it has arrived, but there is no answer.
        let (_lines, mut line, _other) = pair(100, 900);
        line.write_all(b"question").unwrap();
        let begun = Instant::now();
        ended(line.read(&mut [0; 10]).map(drop), begun, 900);

        // The time for the whole request still counts.
        let (_lines, mut line, _other) = pair(60_000, 60_000);
        line.socket().unwrap().set_read_timeout(Some(Duration::from_millis(300))).unwrap();
        let begun = Instant::now();
        ended(line.read(&mut [0; 10]).map(drop), begun, 300);
        other.set_nonblocking(true).unwrap();
        assert!(other.read(&mut [0; 10]).is_ok());
    }

    #[test]
    fn single_bytes_are_no_movement() {
        let limits = Limits { dead: Duration::from_secs(30), silent: Duration::from_secs(60) };
        let ago = |s| Instant::now() - Duration::from_secs(s);
        let mut watch = Watch { arrived: 200_000, since: ago(29) };
        assert!(watch.look(500_000, 299_999, limits).is_ok());
        watch.since = ago(31);
        assert!(watch.look(500_000, 299_990, limits).is_err(), "only offered, not taken");
        assert!(watch.look(500_000, 298_000, limits).is_ok(), "slow, but it moves");
        watch.since = ago(29);
        // More is written meanwhile, which is no movement either.
        watch.begin(505_000, 303_000);
        watch.since = ago(31);
        assert!(watch.look(505_000, 303_000, limits).is_err());

        // The rest leaves, however little it is, and then Google has a minute.
        let mut watch = Watch { arrived: 900, since: ago(100) };
        assert!(watch.look(1000, 0, limits).is_ok());
        watch.since = ago(59);
        assert!(watch.look(1000, 0, limits).is_ok());
        watch.since = ago(61);
        assert!(watch.look(1000, 0, limits).is_err());
        // A connection used again after a long rest starts anew.
        watch.begin(1000, 0);
        assert!(watch.look(1000, 0, limits).is_ok());
    }

    #[test]
    fn a_slow_connection_is_not_dead() {
        let (_lines, mut line, mut other) = pair(3000, 3000);
        let total = 6_000_000;
        let reader = std::thread::spawn(move || {
            // Takes several times as long as the limit, with pauses.
            let (mut taken, mut buffer) = (0, vec![0; 600_000]);
            while taken < total {
                std::thread::sleep(Duration::from_millis(400));
                let mut now = 0;
                while now < buffer.len() && taken < total {
                    let n = other.read(&mut buffer).unwrap();
                    (now, taken) = (now + n, taken + n);
                }
            }
            std::thread::sleep(Duration::from_millis(700));
            other.write_all(b"done").unwrap();
        });
        let begun = Instant::now();
        line.write_all(&vec![7; total]).unwrap();
        let mut answer = [0; 4];
        line.read_exact(&mut answer).unwrap();
        assert!(&answer == b"done" && begun.elapsed() > Duration::from_secs(3), "{:?}", begun.elapsed());
        reader.join().unwrap();
    }
}
