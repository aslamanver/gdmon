//! The Google Drive API, behind a trait so that tests can replace it.

use crate::auth::Auth;
use crate::config::MAX_PARALLEL;
use crate::pace::{Flow, Pace};
use crate::progress::{moved, moving, Mood, LARGE};
use crate::error::{check_stop, lock, Error, Result};
use crate::queue::Lines;
use crate::system::private;
use crate::paths::random_hex;
use serde_json::{json, Value};
use std::cell::Cell;
use std::fs::File;
use std::io::{ErrorKind, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

pub const FOLDER: &str = "application/vnd.google-apps.folder";
const FIELDS: &str = "id,name,mimeType,md5Checksum,size,parents,trashed";
const SIMPLE_LIMIT: u64 = LARGE;
const RETRIES: u32 = 3;
/// Tries when Drive says that we send too many requests.
const LIMIT_RETRIES: u32 = 8;
/// The lane for pieces of large files.
const PIECES: usize = 2;
/// A download that received nothing for this long before it ran out of time.
const SILENT: Duration = Duration::from_secs(5);
/// Upload sessions to try for one large file.
const SESSIONS: u32 = 4;
/// Time between lines in the log of refusals.
const LOG_EVERY: Duration = Duration::from_secs(10);

#[derive(Clone, Debug, PartialEq, Default)]
pub struct Meta {
    pub id: String,
    pub name: String,
    pub mime: String,
    /// Absent for folders and Google Docs.
    pub md5: Option<String>,
    pub size: u64,
    pub parents: Vec<String>,
    pub trashed: bool,
}

/// "My Drive/Work/Photos": where a folder is, as far as we may know.
pub fn path_of(drive: &dyn Drive, folder: &Meta) -> String {
    let (mut path, mut parent) = (folder.name.clone(), folder.parents.first().cloned());
    for _ in 0..100 {
        let Some(above) = parent.and_then(|id| drive.get(&id).ok().flatten()) else { break };
        path = format!("{}/{path}", above.name);
        parent = above.parents.first().cloned();
    }
    path
}

impl Meta {
    pub fn is_folder(&self) -> bool {
        self.mime == FOLDER
    }

    fn parse(v: &Value) -> Result<Meta> {
        let text = |f: &str| v[f].as_str().map(str::to_string);
        Ok(Meta {
            id: text("id").ok_or_else(|| Error::Temporary("incomplete reply from Drive".into()))?,
            name: text("name").unwrap_or_default(),
            mime: text("mimeType").unwrap_or_default(),
            md5: text("md5Checksum").map(|m| m.to_lowercase()),
            size: v["size"].as_str().and_then(|s| s.parse().ok()).unwrap_or(0),
            parents: v["parents"].as_array().into_iter().flatten()
                .filter_map(|p| p.as_str().map(str::to_string)).collect(),
            trashed: v["trashed"].as_bool().unwrap_or(false),
        })
    }
}

#[derive(Default)]
pub struct Changes {
    /// File ID and its current metadata, or None if it is gone for us.
    pub items: Vec<(String, Option<Meta>)>,
    pub cursor: String,
    pub more: bool,
}

#[derive(Default)]
pub struct Update<'a> {
    pub name: Option<&'a str>,
    pub trash: bool,
    pub add_parent: Option<&'a str>,
    pub remove_parents: Option<&'a str>,
}

/// Used from several threads at once during transfers.
pub trait Drive: Send + Sync {
    /// Live children of a folder, optionally only those with this name.
    fn children(&self, folder: &str, name: Option<&str>) -> Result<Vec<Meta>>;
    /// Live children of several folders.
    fn children_of(&self, folders: &[String]) -> Result<Vec<Meta>> {
        let mut found = Vec::new();
        for folder in folders {
            found.extend(self.children(folder, None)?);
        }
        Ok(found)
    }
    /// Current metadata, or None if the file does not exist for us.
    fn get(&self, id: &str) -> Result<Option<Meta>>;
    /// The same, and when it was created and last modified, as Drive writes it.
    fn get_dated(&self, id: &str) -> Result<Option<(Meta, [String; 2])>> {
        Ok(self.get(id)?.map(|meta| (meta, Default::default())))
    }
    fn start_cursor(&self) -> Result<String>;
    fn changes(&self, cursor: &str) -> Result<Changes>;
    /// An unused ID for a new item. Drive creates only one item with it, however often
    /// it is asked to.
    fn new_id(&self) -> Result<String>;
    fn create_folder(&self, id: &str, name: &str, parent: &str) -> Result<Meta>;
    fn create_file(&self, id: &str, path: &Path, name: &str, parent: &str) -> Result<Meta>;
    fn update_content(&self, id: &str, path: &Path) -> Result<Meta>;
    fn update(&self, id: &str, change: Update) -> Result<Meta>;
    fn download(&self, id: &str, out: &mut dyn Write) -> Result<()>;
    /// How many small uploads at once are of any use at the moment.
    fn useful(&self) -> usize {
        usize::MAX
    }
    /// How many bytes of files to upload at once are of any use at the moment.
    fn room(&self) -> u64 {
        u64::MAX
    }
    /// Whether Drive limits our speed, and how long it has refused everything.
    fn mood(&self) -> Mood {
        Mood::default()
    }
}

/// Requests that share a limit.
#[derive(Default)]
struct Lane {
    pace: Mutex<Pace>,
    /// Held by the one that waits for the next turn; the others queue behind it.
    gate: Mutex<()>,
    refusals: Mutex<Refusals>,
    /// Requests that were refused and wait to try again.
    resting: AtomicUsize,
}

#[derive(Default)]
struct Refusals {
    accepted: u32,
    refused: u32,
    written: Option<Instant>,
}

pub struct HttpDrive {
    auth: Auth,
    /// Keeps connections open. The number changes with each new one.
    agent: Mutex<(u64, ureq::Agent)>,
    lines: Arc<Lines>,
    base: String,
    /// IDs for new items, reserved in advance.
    ids: Mutex<Vec<String>>,
    /// Reading, changing and sending pieces of large files are limited separately.
    lanes: [Lane; 3],
    /// Bytes of requests sent, and of files received.
    sent: AtomicU64,
    received: AtomicU64,
    /// Bytes sent of requests that are not answered yet, except pieces of large files.
    unanswered: AtomicU64,
    flow: Mutex<Flow>,
    /// Where to write down why Drive refuses requests, and what to write above that.
    pub log: Option<(PathBuf, String)>,
    /// First pause between retries; doubled each time.
    pub pause: Duration,
    /// How long to wait for the reply to a small request.
    pub patience: Duration,
    /// Piece size for large uploads; must be a multiple of 256 KiB.
    pub chunk: usize,
}

type Pairs<'a> = &'a [(&'a str, &'a str)];

/// The body of a request, counted while it is sent.
struct Counted<'a> {
    rest: &'a [u8],
    sent: &'a AtomicU64,
    /// The bytes of this request, unless it is a piece of a large file.
    unanswered: Option<(&'a AtomicU64, &'a Cell<u64>)>,
}

impl Read for Counted<'_> {
    fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
        let n = self.rest.read(buffer)?;
        self.sent.fetch_add(n as u64, Ordering::Relaxed);
        if let Some((all, own)) = self.unanswered {
            all.fetch_add(n as u64, Ordering::Relaxed);
            own.set(own.get() + n as u64);
        } else {
            moving(n as u64);
        }
        Ok(n)
    }
}

impl HttpDrive {
    pub fn new(auth: Auth) -> Self {
        Self::with_base(auth, "https://www.googleapis.com")
    }

    pub fn with_base(auth: Auth, base: &str) -> Self {
        let lines = Arc::new(Lines::new());
        HttpDrive { auth, agent: Mutex::new((0, Self::connections(&lines))), lines, base: base.into(), ids: Mutex::default(), lanes: Default::default(), sent: AtomicU64::new(0), received: AtomicU64::new(0), unanswered: AtomicU64::new(0), flow: Mutex::default(), log: None, pause: Duration::from_secs(1), patience: Duration::from_secs(30), chunk: 4 << 20 }
    }

    fn connections(lines: &Arc<Lines>) -> ureq::Agent {
        ureq::AgentBuilder::new()
            .tls_connector(lines.clone())
            .timeout_connect(Duration::from_secs(30))
            .timeout_read(Duration::from_secs(60))
            .timeout_write(Duration::from_secs(60))
            .max_idle_connections(MAX_PARALLEL.into())
            .max_idle_connections_per_host(MAX_PARALLEL.into())
            .user_agent("gdmon (gzip)") // Google compresses replies only if this says so
            .redirects(0) // 308 means "continue" during an upload, not "redirect"
            .build()
    }

    /// After an outage or a change of network the open connections are dead, but each
    /// of them would only show that after a long wait. Do not use them again.
    fn reconnect(&self, failed: u64) {
        let mut agent = lock(&self.agent);
        if agent.0 == failed {
            *agent = (failed + 1, Self::connections(&self.lines));
        }
    }

    /// The permission ID and email address of the account, as saved with its login.
    pub fn account(&self) -> (String, String) {
        self.auth.user()
    }

    /// The account's permission ID and email address, from Google.
    pub fn user(&self) -> Result<(String, String)> {
        let v = self.json("GET", "/drive/v3/about", &[("fields", "user(permissionId,emailAddress)")], None, RETRIES)?;
        let id = v["user"]["permissionId"].as_str().ok_or_else(|| Error::fatal("Drive did not identify the account"))?;
        Ok((id.into(), v["user"]["emailAddress"].as_str().unwrap_or_default().into()))
    }

    /// How many bytes the account uses, and how many it may use, if there is a limit.
    pub fn storage(&self) -> Result<(u64, Option<u64>)> {
        let v = self.json("GET", "/drive/v3/about", &[("fields", "storageQuota(limit,usage)")], None, 1)?;
        let bytes = |name: &str| v["storageQuota"][name].as_str().and_then(|n| n.parse().ok());
        Ok((bytes("usage").ok_or_else(|| Error::fatal("Drive did not say how much storage is used"))?, bytes("limit")))
    }

    fn once(&self, method: &str, url: &str, query: Pairs, headers: Pairs, body: Option<&[u8]>) -> Result<ureq::Response> {
        let lane = &self.lanes[match method { "GET" => 0, "PUT" => PIECES, _ => 1 }];
        let (mut refreshed, mut limited) = (false, 0);
        loop {
            wait_for_turn(lane)?;
            let sent = Instant::now();
            let token = self.auth.token()?;
            let (number, agent) = lock(&self.agent).clone();
            let mut request = agent.request(method, url).set("Authorization", &format!("Bearer {token}"));
            // Without this there is no time limit at all on a connection that is used
            // again, and one that has died would hold everything up. Allow for a
            // slow line that many transfers share.
            let size = body.map_or(0, |b| b.len() as u64);
            request = request.timeout(self.patience + Duration::from_millis(size / 10));
            for (k, v) in query {
                request = request.query(k, v);
            }
            for (k, v) in headers {
                request = request.set(k, v);
            }
            let own = Cell::new(0);
            let reply = match body {
                None => request.call(),
                Some([]) => request.send_bytes(&[]),
                // With its length given it is sent as it is, not in chunks.
                Some(rest) => request.set("Content-Length", &size.to_string()).send(Counted {
                    rest, sent: &self.sent, unanswered: (method != "PUT").then_some((&self.unanswered, &own)),
                }),
            };
            self.unanswered.fetch_sub(own.get(), Ordering::Relaxed);
            match reply {
                Err(ureq::Error::Status(401, _)) if !refreshed => {
                    refreshed = true;
                    self.auth.refresh(&token)?;
                }
                Err(error) => {
                    if matches!(error, ureq::Error::Transport(_)) {
                        self.reconnect(number);
                    }
                    let (reason, error) = classify(error);
                    let Some(reason) = reason else {
                        if matches!(error, Error::Http(..)) {
                            lock(&lane.pace).accepted(sent, Instant::now());
                        }
                        return Err(error);
                    };
                    lock(&lane.pace).refused(sent, Instant::now());
                    self.note_refusal(lane, method, &reason);
                    if method == "PUT" {
                        return Err(Error::Http(429, reason)); // the upload session decides what to do
                    }
                    if limited >= LIMIT_RETRIES {
                        return Err(error);
                    }
                    // Refused before doing anything, so repeating is always safe.
                    // Only this one waits; the others go on, a little slower.
                    lane.resting.fetch_add(1, Ordering::Relaxed);
                    let rested = sleep(self.pause * 2u32.pow(limited.min(4)));
                    lane.resting.fetch_sub(1, Ordering::Relaxed);
                    rested?;
                    limited += 1;
                }
                Ok(response) => {
                    lock(&lane.pace).accepted(sent, Instant::now());
                    lock(&lane.refusals).accepted += 1;
                    return Ok(response);
                }
            }
        }
    }

    fn call(&self, method: &str, url: &str, query: Pairs, headers: Pairs, body: Option<&[u8]>, retries: u32)
        -> Result<ureq::Response> {
        let mut tries = 0;
        loop {
            check_stop()?;
            match self.once(method, url, query, headers, body) {
                Err(Error::Temporary(_)) if tries < retries => self.wait(&mut tries),
                other => return other,
            }
        }
    }

    /// Write down now and then why requests are refused, and at what speed.
    fn note_refusal(&self, lane: &Lane, method: &str, reason: &str) {
        let Some((path, about)) = &self.log else { return };
        let mut seen = lock(&lane.refusals);
        seen.refused += 1;
        if seen.written.is_some_and(|t| t.elapsed() < LOG_EVERY) {
            return;
        }
        let line = format!("{} {method}: {} refused, {} accepted since the last line; now {:.1} per second; {reason}\n",
                           chrono::Local::now().format("%F %T"), seen.refused, seen.accepted, lock(&lane.pace).rate());
        *seen = Refusals { written: Some(Instant::now()), ..Refusals::default() };
        // Only for information, so it may fail.
        let _ = match private(File::options().append(true).create_new(true)).open(path) {
            Ok(mut file) => file.write_all(format!("{about}\n{line}").as_bytes()),
            Err(_) => File::options().append(true).open(path).and_then(|mut f| f.write_all(line.as_bytes())),
        };
    }

    fn wait(&self, tries: &mut u32) {
        std::thread::sleep(self.pause * 2u32.pow(*tries));
        *tries += 1;
    }

    fn json(&self, method: &str, path: &str, query: Pairs, body: Option<Value>, retries: u32) -> Result<Value> {
        let url = format!("{}{path}", self.base);
        let body = body.map(|b| b.to_string());
        let headers: Pairs = if body.is_some() { &[("Content-Type", "application/json; charset=UTF-8")] } else { &[] };
        read_json(self.call(method, &url, query, headers, body.as_deref().map(str::as_bytes), retries)?)
    }

    /// Every page of a file search.
    fn list(&self, q: &str) -> Result<Vec<Meta>> {
        let fields = format!("nextPageToken,incompleteSearch,files({FIELDS})");
        let (mut found, mut page) = (Vec::new(), None::<String>);
        loop {
            let mut query = vec![("q", q), ("fields", &fields), ("pageSize", "1000")];
            if let Some(page) = &page {
                query.push(("pageToken", page));
            }
            let v = self.json("GET", "/drive/v3/files", &query, None, RETRIES)?;
            if v["incompleteSearch"] == true || !v["files"].is_array() {
                return Err(Error::Temporary("Drive returned an incomplete listing".into()));
            }
            for file in v["files"].as_array().unwrap() {
                found.push(Meta::parse(file)?);
            }
            page = v["nextPageToken"].as_str().map(str::to_string);
            if page.is_none() {
                return Ok(found);
            }
        }
    }

    fn send_file(&self, method: &str, path: &str, metadata: Value, file: &Path, retries: u32) -> Result<Meta> {
        let mime = mime_guess::from_path(file).first_or_octet_stream().to_string();
        let mut stream = File::open(file)?;
        let total = stream.metadata()?.len();
        let url = format!("{}/upload{path}", self.base);
        if total > SIMPLE_LIMIT {
            return self.send_large(method, &url, metadata, &mut stream, total, &mime);
        }
        let boundary = format!("gdmon-{}", random_hex(16)?);
        let head = format!(
            "--{boundary}\r\nContent-Type: application/json; charset=UTF-8\r\n\r\n{metadata}\r\n\
             --{boundary}\r\nContent-Type: {mime}\r\n\r\n");
        let mut body = Vec::with_capacity(head.len() + total as usize + 100);
        body.extend_from_slice(head.as_bytes());
        stream.read_to_end(&mut body)?;
        body.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());
        let kind = format!("multipart/related; boundary={boundary}");
        Meta::parse(&read_json(self.call(method, &url, &[("uploadType", "multipart"), ("fields", FIELDS)],
                                         &[("Content-Type", &kind)], Some(&body), retries)?)?)
    }

    /// Upload in pieces. Once Drive has turned against an upload session it never
    /// accepts anything more for it, so then start a new one.
    fn send_large(&self, method: &str, url: &str, metadata: Value, stream: &mut File, total: u64, mime: &str)
        -> Result<Meta> {
        for session in 1..=SESSIONS {
            if let Some(meta) = self.send_pieces(method, url, &metadata, stream, total, mime)? {
                return Ok(meta);
            }
            moved(0);
            if session < SESSIONS {
                sleep(self.pause * 4u32.pow(session))?;
            }
        }
        Err(Error::item("Google keeps refusing this large file; it will be tried again"))
    }

    /// One upload session, continuing where Drive left off after a failure.
    /// Returns None if the session is of no more use.
    fn send_pieces(&self, method: &str, url: &str, metadata: &Value, stream: &mut File, total: u64, mime: &str)
        -> Result<Option<Meta>> {
        use std::io::{Seek, SeekFrom};
        let length = total.to_string();
        let start = self.call(method, url, &[("uploadType", "resumable"), ("fields", FIELDS)], &[
            ("Content-Type", "application/json; charset=UTF-8"),
            ("X-Upload-Content-Type", mime), ("X-Upload-Content-Length", &length),
        ], Some(metadata.to_string().as_bytes()), RETRIES)?;
        let session = start.header("Location")
            .ok_or_else(|| Error::Temporary("Drive did not start the upload".into()))?.to_string();
        let (mut offset, mut tries, mut ask, mut refused) = (0u64, 0, false, false);
        let mut buffer = vec![0; self.chunk];
        loop {
            check_stop()?;
            let reply = if ask {
                self.once("PUT", &session, &[], &[("Content-Range", &format!("bytes */{total}"))], Some(&[]))
            } else {
                let size = (total - offset).min(self.chunk as u64) as usize;
                stream.seek(SeekFrom::Start(offset))?;
                stream.read_exact(&mut buffer[..size])
                    .map_err(|_| Error::changed("file became shorter during upload"))?;
                let range = format!("bytes {offset}-{}/{total}", offset + size as u64 - 1);
                self.once("PUT", &session, &[], &[("Content-Range", &range)], Some(&buffer[..size]))
            };
            match reply {
                Ok(r) if r.status() == 308 => {
                    let received = r.header("Range").and_then(|h| h.rsplit('-').next()?.parse::<u64>().ok());
                    let next = received.map_or(0, |last| last + 1);
                    if next >= total {
                        return Ok(None); // it has everything, but did not finish
                    }
                    if next > offset {
                        (tries, refused) = (0, false);
                    } else if !ask {
                        if tries >= RETRIES {
                            return Err(Error::Temporary("the upload is not progressing".into()));
                        }
                        self.wait(&mut tries);
                    }
                    (offset, ask) = (next, false);
                    moved(offset);
                }
                Ok(r) => return Meta::parse(&read_json(r)?).map(Some),
                Err(Error::Temporary(_)) if tries < RETRIES => {
                    self.wait(&mut tries);
                    ask = true;
                }
                // Too many requests: ask once more, a little later.
                Err(Error::Http(429, _)) if !refused => {
                    sleep(self.pause * 2)?;
                    (ask, refused) = (true, true);
                }
                // Refused again, or the session expired.
                Err(Error::Http(404 | 410 | 429, _)) => return Ok(None),
                Err(e) => return Err(e),
            }
        }
    }
}

fn read_json(response: ureq::Response) -> Result<Value> {
    response.into_json().map_err(|_| Error::Temporary("the reply from Drive was cut off".into()))
}

/// Translate an error, and tell whether it means "too many requests".
/// Sleep, but not through a request to stop.
fn sleep(time: Duration) -> Result<()> {
    let end = Instant::now() + time;
    loop {
        check_stop()?;
        let left = end.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Ok(());
        }
        std::thread::sleep(left.min(Duration::from_millis(100)));
    }
}

fn wait_for_turn(lane: &Lane) -> Result<()> {
    check_stop()?;
    if !lock(&lane.pace).is_limited() {
        return Ok(());
    }
    let _gate = lock(&lane.gate);
    loop {
        check_stop()?;
        let wait = lock(&lane.pace).turn(Instant::now());
        let Some(wait) = wait else { return Ok(()) };
        std::thread::sleep(wait.min(Duration::from_millis(100)));
    }
}

/// The error, and the reason given if there were too many requests.
fn classify(error: ureq::Error) -> (Option<String>, Error) {
    match error {
        ureq::Error::Transport(e) => (None, Error::Temporary(e.kind().to_string())),
        ureq::Error::Status(status, response) => {
            let body = response.into_string().unwrap_or_default();
            // Drive reports some rate limits as 403 rather than 429.
            let limited = status == 429 || (status == 403 && body.to_lowercase().contains("ratelimitexceeded"));
            if limited || status == 408 || status >= 500 {
                return (limited.then(|| reason(status, &body)), Error::Temporary(format!("HTTP {status}")));
            }
            if status == 401 {
                return (None, Error::Auth("Your Google sign-in is no longer valid".into()));
            }
            let message = serde_json::from_str::<Value>(&body).ok()
                .and_then(|v| v["error"]["message"].as_str().map(str::to_string))
                .unwrap_or_else(|| "Drive refused the request".into());
            (None, Error::Http(status, message))
        }
    }
}

/// "403 userRateLimitExceeded: User rate limit exceeded."
fn reason(status: u16, body: &str) -> String {
    let error = serde_json::from_str::<Value>(body).map(|v| v["error"].clone()).unwrap_or_default();
    let text = format!("{status} {}: {}", error["errors"][0]["reason"].as_str().unwrap_or("no reason"),
                       error["message"].as_str().unwrap_or("no message"));
    text.chars().map(|c| if c.is_control() { ' ' } else { c }).take(300).collect()
}

/// Quote text for use inside a Drive search query.
fn quote(text: &str) -> String {
    format!("'{}'", text.replace('\\', "\\\\").replace('\'', "\\'"))
}

impl Drive for HttpDrive {
    fn children(&self, folder: &str, name: Option<&str>) -> Result<Vec<Meta>> {
        let mut q = format!("{} in parents and trashed = false", quote(folder));
        if let Some(name) = name {
            q += &format!(" and name = {}", quote(name));
        }
        self.list(&q)
    }

    fn children_of(&self, folders: &[String]) -> Result<Vec<Meta>> {
        let any: Vec<String> = folders.iter().map(|f| format!("{} in parents", quote(f))).collect();
        self.list(&format!("({}) and trashed = false", any.join(" or ")))
    }

    fn get(&self, id: &str) -> Result<Option<Meta>> {
        match self.json("GET", &format!("/drive/v3/files/{id}"), &[("fields", FIELDS)], None, RETRIES) {
            Err(Error::Http(404, _)) => Ok(None),
            other => Meta::parse(&other?).map(Some),
        }
    }

    fn get_dated(&self, id: &str) -> Result<Option<(Meta, [String; 2])>> {
        let fields = format!("{FIELDS},createdTime,modifiedTime");
        match self.json("GET", &format!("/drive/v3/files/{id}"), &[("fields", &fields)], None, RETRIES) {
            Err(Error::Http(404, _)) => Ok(None),
            other => {
                let v = other?;
                let date = |name: &str| v[name].as_str().unwrap_or_default().to_string();
                Ok(Some((Meta::parse(&v)?, [date("createdTime"), date("modifiedTime")])))
            }
        }
    }

    fn start_cursor(&self) -> Result<String> {
        let v = self.json("GET", "/drive/v3/changes/startPageToken", &[], None, RETRIES)?;
        v["startPageToken"].as_str().map(str::to_string)
            .ok_or_else(|| Error::Temporary("incomplete reply from Drive".into()))
    }

    fn changes(&self, cursor: &str) -> Result<Changes> {
        let fields = format!("nextPageToken,newStartPageToken,changes(fileId,removed,file({FIELDS}))");
        let v = self.json("GET", "/drive/v3/changes", &[
            ("pageToken", cursor), ("includeRemoved", "true"), ("pageSize", "1000"), ("fields", &fields),
        ], None, RETRIES)?;
        let mut items = Vec::new();
        for change in v["changes"].as_array().into_iter().flatten() {
            if let Some(id) = change["fileId"].as_str() {
                let live = change["removed"] != true && change["file"].is_object();
                items.push((id.to_string(), if live { Some(Meta::parse(&change["file"])?) } else { None }));
            }
        }
        let next = v["nextPageToken"].as_str();
        let cursor = next.or(v["newStartPageToken"].as_str())
            .ok_or_else(|| Error::Temporary("incomplete reply from Drive".into()))?;
        Ok(Changes { items, cursor: cursor.into(), more: next.is_some() })
    }

    fn new_id(&self) -> Result<String> {
        let mut ids = lock(&self.ids); // the others wait, instead of asking too
        if ids.is_empty() {
            let v = self.json("GET", "/drive/v3/files/generateIds", &[("count", "1000"), ("space", "drive"), ("type", "files")], None, RETRIES)?;
            ids.extend(v["ids"].as_array().into_iter().flatten().filter_map(|id| id.as_str().map(String::from)));
        }
        ids.pop().ok_or_else(|| Error::Temporary("incomplete reply from Drive".into()))
    }

    fn create_folder(&self, id: &str, name: &str, parent: &str) -> Result<Meta> {
        // Not retried here: the caller looks first whether only the reply was lost.
        let body = json!({"id": id, "name": name, "mimeType": FOLDER, "parents": [parent]});
        Meta::parse(&self.json("POST", "/drive/v3/files", &[("fields", FIELDS)], Some(body), 0)?)
    }

    fn create_file(&self, id: &str, path: &Path, name: &str, parent: &str) -> Result<Meta> {
        self.send_file("POST", "/drive/v3/files", json!({"id": id, "name": name, "parents": [parent]}), path, 0)
    }

    fn update_content(&self, id: &str, path: &Path) -> Result<Meta> {
        self.send_file("PATCH", &format!("/drive/v3/files/{id}"), json!({}), path, RETRIES)
    }

    fn update(&self, id: &str, change: Update) -> Result<Meta> {
        let mut body = json!({});
        if let Some(name) = change.name {
            body["name"] = json!(name);
        }
        if change.trash {
            body["trashed"] = json!(true);
        }
        let mut query = vec![("fields", FIELDS)];
        query.extend(change.add_parent.map(|p| ("addParents", p)));
        query.extend(change.remove_parents.map(|p| ("removeParents", p)));
        Meta::parse(&self.json("PATCH", &format!("/drive/v3/files/{id}"), &query, Some(body), RETRIES)?)
    }

    fn useful(&self) -> usize {
        let changing = &self.lanes[1];
        lock(&changing.pace).useful().saturating_add(changing.resting.load(Ordering::Relaxed))
    }

    fn room(&self) -> u64 {
        let (now, mut flow) = (Instant::now(), lock(&self.flow));
        if flow.is_due(now) {
            flow.measure(now, self.sent.load(Ordering::Relaxed).saturating_sub(self.lines.waiting().0));
        }
        flow.room()
    }

    fn mood(&self) -> Mood {
        // What the system still holds has not been sent.
        let (waiting, large) = self.lines.waiting();
        let mut mood = Mood {
            sent: self.sent.load(Ordering::Relaxed).saturating_sub(waiting), received: self.received.load(Ordering::Relaxed),
            unanswered: self.unanswered.load(Ordering::Relaxed).saturating_sub(waiting - large), ..Mood::default()
        };
        for lane in &self.lanes[..PIECES] {
            let pace = lock(&lane.pace);
            mood.limited |= pace.is_limited();
            mood.refusing = mood.refusing.max(pace.stuck(Instant::now()));
        }
        mood
    }

    fn download(&self, id: &str, out: &mut dyn Write) -> Result<()> {
        let url = format!("{}/drive/v3/files/{id}", self.base);
        let (mut done, mut tries, mut buffer) = (0u64, 0, vec![0; 1 << 16]);
        loop {
            let range = format!("bytes={done}-");
            // File contents must arrive as they are, so that they can be resumed.
            let plain = ("Accept-Encoding", "identity");
            let headers: Pairs = if done > 0 { &[plain, ("Range", &range)] } else { &[plain] };
            let response = self.call("GET", &url, &[("alt", "media")], headers, None, RETRIES)?;
            if response.status() != if done > 0 { 206 } else { 200 } {
                return Err(Error::Temporary(format!("unexpected download reply {}", response.status())));
            }
            let expected = response.header("Content-Length").and_then(|n| n.parse::<u64>().ok()).map(|n| n + done);
            let mut reader = response.into_reader();
            let number = lock(&self.agent).0;
            let (before, mut last) = (done, Instant::now());
            let complete = loop {
                check_stop()?;
                match reader.read(&mut buffer) {
                    Ok(0) => break expected.is_none_or(|n| n == done),
                    Ok(n) => {
                        out.write_all(&buffer[..n])?;
                        (done, last) = (done + n as u64, Instant::now());
                        moved(done);
                        self.received.fetch_add(n as u64, Ordering::Relaxed);
                    }
                    Err(error) => {
                        // Only slow, and out of time? Otherwise the other connections
                        // are probably dead as well.
                        if last.elapsed() >= SILENT || !matches!(error.kind(), ErrorKind::TimedOut | ErrorKind::WouldBlock) {
                            self.reconnect(number);
                        }
                        break false;
                    }
                }
            };
            if complete {
                return Ok(());
            }
            if done > before {
                tries = 0; // a long download takes several requests
            }
            if tries >= RETRIES {
                return Err(Error::Temporary("the download was cut off".into()));
            }
            self.wait(&mut tries);
        }
    }
}
