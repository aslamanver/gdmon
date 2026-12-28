//! The Google Drive API, behind a trait so that tests can replace it.

use crate::auth::Auth;
use crate::error::{check_stop, Error, Result};
use crate::paths::random_hex;
use serde_json::{json, Value};
use std::fs::File;
use std::io::{Read, Write};
use std::path::Path;
use std::sync::Mutex;
use std::time::{Duration, Instant};

pub const FOLDER: &str = "application/vnd.google-apps.folder";
const FIELDS: &str = "id,name,mimeType,md5Checksum,size,parents,trashed";
const SIMPLE_LIMIT: u64 = 5 * 1024 * 1024;
const RETRIES: u32 = 3;
/// Tries when Drive says that we send too many requests.
const LIMIT_RETRIES: u32 = 5;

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
    fn start_cursor(&self) -> Result<String>;
    fn changes(&self, cursor: &str) -> Result<Changes>;
    fn create_folder(&self, name: &str, parent: &str) -> Result<Meta>;
    fn create_file(&self, path: &Path, name: &str, parent: &str) -> Result<Meta>;
    fn update_content(&self, id: &str, path: &Path) -> Result<Meta>;
    fn update(&self, id: &str, change: Update) -> Result<Meta>;
    fn download(&self, id: &str, out: &mut dyn Write) -> Result<()>;
}

pub struct HttpDrive {
    auth: Auth,
    agent: ureq::Agent,
    base: String,
    /// No request starts before this time. Shared, so that all transfers slow
    /// down together when Drive says that there are too many requests.
    resume: Mutex<Instant>,
    /// First pause between retries; doubled each time.
    pub pause: Duration,
    /// Piece size for large uploads; must be a multiple of 256 KiB.
    pub chunk: usize,
}

type Pairs<'a> = &'a [(&'a str, &'a str)];

impl HttpDrive {
    pub fn new(auth: Auth) -> Self {
        Self::with_base(auth, "https://www.googleapis.com")
    }

    pub fn with_base(auth: Auth, base: &str) -> Self {
        let agent = ureq::AgentBuilder::new()
            .timeout_connect(Duration::from_secs(30))
            .timeout_read(Duration::from_secs(60))
            .timeout_write(Duration::from_secs(60))
            .max_idle_connections_per_host(16)
            .user_agent("gdrive-sync (gzip)") // Google compresses replies only if this says so
            .redirects(0) // 308 means "continue" during an upload, not "redirect"
            .build();
        HttpDrive { auth, agent, base: base.into(), resume: Mutex::new(Instant::now()), pause: Duration::from_secs(1), chunk: 4 << 20 }
    }

    /// The account's permission ID and email address.
    pub fn user(&self) -> Result<(String, String)> {
        let v = self.json("GET", "/drive/v3/about", &[("fields", "user(permissionId,emailAddress)")], None, RETRIES)?;
        let id = v["user"]["permissionId"].as_str().ok_or_else(|| Error::fatal("Drive did not identify the account"))?;
        Ok((id.into(), v["user"]["emailAddress"].as_str().unwrap_or("Google Drive").into()))
    }

    fn once(&self, method: &str, url: &str, query: Pairs, headers: Pairs, body: Option<&[u8]>) -> Result<ureq::Response> {
        let (mut refreshed, mut limited) = (false, 0);
        loop {
            self.wait_for_turn()?;
            let token = self.auth.token()?;
            let mut request = self.agent.request(method, url).set("Authorization", &format!("Bearer {token}"));
            for (k, v) in query {
                request = request.query(k, v);
            }
            for (k, v) in headers {
                request = request.set(k, v);
            }
            match body.map_or_else(|| request.clone().call(), |b| request.clone().send_bytes(b)) {
                Err(ureq::Error::Status(401, _)) if !refreshed => {
                    refreshed = true;
                    self.auth.refresh(&token)?;
                }
                Err(error) => match classify(error) {
                    // Refused before doing anything, so repeating is always safe.
                    (true, _) if limited < LIMIT_RETRIES => {
                        let mut resume = self.resume.lock().unwrap_or_else(|p| p.into_inner());
                        *resume = (*resume).max(Instant::now() + self.pause * 2u32.pow(limited));
                        limited += 1;
                    }
                    (_, error) => return Err(error),
                },
                Ok(response) => return Ok(response),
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

    fn wait_for_turn(&self) -> Result<()> {
        loop {
            check_stop()?;
            let resume = *self.resume.lock().unwrap_or_else(|p| p.into_inner());
            let left = resume.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Ok(());
            }
            std::thread::sleep(left.min(Duration::from_millis(100)));
        }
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
        let boundary = format!("gdrive-sync-{}", random_hex(16)?);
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

    /// Upload in pieces, continuing where Drive left off after a failure.
    fn send_large(&self, method: &str, url: &str, metadata: Value, stream: &mut File, total: u64, mime: &str)
        -> Result<Meta> {
        use std::io::{Seek, SeekFrom};
        let length = total.to_string();
        let start = self.call(method, url, &[("uploadType", "resumable"), ("fields", FIELDS)], &[
            ("Content-Type", "application/json; charset=UTF-8"),
            ("X-Upload-Content-Type", mime), ("X-Upload-Content-Length", &length),
        ], Some(metadata.to_string().as_bytes()), RETRIES)?;
        let session = start.header("Location")
            .ok_or_else(|| Error::Temporary("Drive did not start the upload".into()))?.to_string();
        let (mut offset, mut tries, mut ask) = (0u64, 0, false);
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
                        return Err(Error::Temporary("Drive did not finish the upload".into()));
                    }
                    if next > offset {
                        tries = 0;
                    } else if !ask {
                        if tries >= RETRIES {
                            return Err(Error::Temporary("the upload is not progressing".into()));
                        }
                        self.wait(&mut tries);
                    }
                    (offset, ask) = (next, false);
                }
                Ok(r) => return Meta::parse(&read_json(r)?),
                Err(Error::Temporary(_)) if tries < RETRIES => {
                    self.wait(&mut tries);
                    ask = true;
                }
                // The upload session expired: start over on the next pass.
                Err(Error::Http(404 | 410, _)) => return Err(Error::Temporary("the upload session expired".into())),
                Err(e) => return Err(e),
            }
        }
    }
}

fn read_json(response: ureq::Response) -> Result<Value> {
    response.into_json().map_err(|_| Error::Temporary("the reply from Drive was cut off".into()))
}

/// Translate an error, and tell whether it means "too many requests".
fn classify(error: ureq::Error) -> (bool, Error) {
    match error {
        ureq::Error::Transport(e) => (false, Error::Temporary(e.kind().to_string())),
        ureq::Error::Status(status, response) => {
            let body = response.into_string().unwrap_or_default();
            // Drive reports some rate limits as 403 rather than 429.
            let limited = status == 429 || (status == 403 && body.to_lowercase().contains("ratelimitexceeded"));
            if limited || status == 408 || status >= 500 {
                return (limited, Error::Temporary(format!("HTTP {status}")));
            }
            if status == 401 {
                return (false, Error::Auth("Google login is no longer valid".into()));
            }
            let message = serde_json::from_str::<Value>(&body).ok()
                .and_then(|v| v["error"]["message"].as_str().map(str::to_string))
                .unwrap_or_else(|| "Drive refused the request".into());
            (false, Error::Http(status, message))
        }
    }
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

    fn create_folder(&self, name: &str, parent: &str) -> Result<Meta> {
        // Not retried: if only the reply was lost, a repeat would make a duplicate.
        let body = json!({"name": name, "mimeType": FOLDER, "parents": [parent]});
        Meta::parse(&self.json("POST", "/drive/v3/files", &[("fields", FIELDS)], Some(body), 0)?)
    }

    fn create_file(&self, path: &Path, name: &str, parent: &str) -> Result<Meta> {
        self.send_file("POST", "/drive/v3/files", json!({"name": name, "parents": [parent]}), path, 0)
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
            let complete = loop {
                check_stop()?;
                match reader.read(&mut buffer) {
                    Ok(0) => break expected.is_none_or(|n| n == done),
                    Ok(n) => {
                        out.write_all(&buffer[..n])?;
                        done += n as u64;
                    }
                    Err(_) => break false,
                }
            };
            if complete {
                return Ok(());
            }
            if tries >= RETRIES {
                return Err(Error::Temporary("the download was cut off".into()));
            }
            self.wait(&mut tries);
        }
    }
}
