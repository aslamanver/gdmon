//! Google login. The client secret is never printed or saved with the login.

use crate::error::{check_stop, Error, Result};
use crate::paths::random_hex;
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use chrono::{DateTime, NaiveDateTime, Utc};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::io::{ErrorKind, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard};
use std::time::Duration;
use url::Url;

const SCOPE: &str = "https://www.googleapis.com/auth/drive";
const TIME: &str = "%Y-%m-%dT%H:%M:%S";

/// The Google OAuth client that identifies this app.
pub struct Client {
    data: Value,
    /// Where it came from, for messages.
    pub source: &'static str,
}

impl Client {
    /// Use this file if it exists, otherwise the client built into the app.
    /// A file that exists but cannot be used is an error, never skipped.
    pub fn load(file: &Path) -> Result<Client> {
        Self::choose(file, built_in())
    }

    fn choose(file: &Path, built_in: Option<Value>) -> Result<Client> {
        let text = match std::fs::read_to_string(file) {
            Ok(text) => text,
            Err(e) if e.kind() == ErrorKind::NotFound => {
                return built_in.map(|data| Client { data, source: "built-in credentials" }).ok_or_else(|| Error::fatal(
                    format!("{} not found, and this app was built without credentials", file.display())));
            }
            Err(e) => return Err(Error::fatal(format!("Cannot read {}: {e}", file.display()))),
        };
        let all: Value = serde_json::from_str(&text)
            .map_err(|_| Error::fatal(format!("{} is not valid JSON", file.display())))?;
        let data = ["installed", "web"].iter().find_map(|kind| all.get(kind)).cloned().unwrap_or_default();
        if self::text(&data, "client_id").is_empty() {
            return Err(Error::fatal(format!("{} is not a Google OAuth client file", file.display())));
        }
        Ok(Client { data, source: "credentials.json" })
    }
}

/// The client that build.rs put into the app, if there was one.
fn built_in() -> Option<Value> {
    let mixed: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/client.mix"));
    let pad: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/client.pad"));
    // black_box keeps the compiler from storing the unscrambled result.
    let plain: Vec<u8> = std::hint::black_box(mixed).iter().zip(std::hint::black_box(pad)).map(|(a, b)| a ^ b).collect();
    serde_json::from_slice(&plain).ok()
}

pub struct Auth {
    agent: ureq::Agent,
    client: Value,
    path: Option<PathBuf>,
    /// Locked during a refresh, so that parallel transfers wait for it.
    token: Mutex<Value>,
}

fn text<'a>(value: &'a Value, field: &str) -> &'a str {
    value[field].as_str().unwrap_or("")
}

fn expires_at(seconds: i64) -> String {
    (Utc::now() + chrono::Duration::seconds(seconds)).format("%Y-%m-%dT%H:%M:%SZ").to_string()
}

fn save(token: &Value, path: &Path) -> Result<()> {
    let folder = path.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or(Path::new("."));
    std::fs::DirBuilder::new().recursive(true).mode(0o700).create(folder)?; // absent on the first login
    let mut file = tempfile::Builder::new().prefix(".drive-token-").tempfile_in(folder)?; // mode 0600
    file.write_all(token.to_string().as_bytes())?;
    file.persist(path).map_err(|e| e.error)?;
    Ok(())
}

impl Auth {
    /// A fixed token, for tests.
    pub fn fixed(token: &str) -> Self {
        Auth { agent: ureq::agent(), client: Value::Null, path: None, token: Mutex::new(json!({"token": token, "expiry": expires_at(3600)})) }
    }

    /// Reuse or refresh the saved login; open the browser only if needed.
    pub fn login(client: &Client, token_path: &Path, force: bool) -> Result<Self> {
        if !force && token_path.is_file() {
            if let Some(auth) = Self::saved(client, token_path)? {
                match auth.token() {
                    Err(Error::Auth(_)) => println!("Your Google sign-in has expired. Please sign in again."),
                    other => return other.map(|_| auth),
                }
            } else {
                println!("You need to sign in to Google again.");
            }
        }
        let (client, agent) = (&client.data, Self::agent());
        let token = browser_login(&agent, client)?;
        save(&token, token_path)?;
        Ok(Auth { agent, client: client.clone(), path: Some(token_path.into()), token: Mutex::new(token) })
    }

    /// The saved login, without asking Google whether it is still good. None if there
    /// is none for this client and this access.
    pub fn saved(client: &Client, token_path: &Path) -> Result<Option<Self>> {
        let client = &client.data;
        let text_of_file = match std::fs::read_to_string(token_path) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            other => other?,
        };
        let mut saved: Value = serde_json::from_str(&text_of_file).unwrap_or_default();
        // Never reuse a login for a different client or different access.
        if saved["client_id"] != client["client_id"] || saved["scopes"] != json!([SCOPE]) || text(&saved, "refresh_token").is_empty() {
            return Ok(None);
        }
        if saved.as_object_mut().is_some_and(|s| s.remove("client_secret").is_some()) {
            save(&saved, token_path)?; // older versions kept a copy here
        }
        Ok(Some(Auth { agent: Self::agent(), client: client.clone(), path: Some(token_path.into()), token: Mutex::new(saved) }))
    }

    fn agent() -> ureq::Agent {
        ureq::AgentBuilder::new().timeout(Duration::from_secs(60)).build()
    }

    fn lock(&self) -> MutexGuard<'_, Value> {
        self.token.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Return an access token, refreshing it first if it is about to expire.
    pub fn token(&self) -> Result<String> {
        let mut token = self.lock();
        let expiry = text(&token, "expiry").trim_end_matches('Z').split('.').next().unwrap_or("");
        let valid = NaiveDateTime::parse_from_str(expiry, TIME).is_ok_and(|t| {
            DateTime::<Utc>::from_naive_utc_and_offset(t, Utc) > Utc::now() + chrono::Duration::seconds(60)
        }) && !text(&token, "token").is_empty();
        if !valid {
            self.renew(&mut token)?;
        }
        Ok(text(&token, "token").to_string())
    }

    /// Replace a token that Drive rejected, unless that has already been done.
    pub fn refresh(&self, rejected: &str) -> Result<()> {
        let mut token = self.lock();
        if text(&token, "token") == rejected { self.renew(&mut token) } else { Ok(()) }
    }

    fn renew(&self, token: &mut Value) -> Result<()> {
        if text(token, "refresh_token").is_empty() {
            return Err(Error::Auth("Your Google sign-in is no longer valid".into()));
        }
        let fresh = token_request(&self.agent, text(&self.client, "token_uri"), &[
            ("grant_type", "refresh_token"), ("refresh_token", text(token, "refresh_token")),
            ("client_id", text(&self.client, "client_id")), ("client_secret", text(&self.client, "client_secret")),
        ])?;
        token["token"] = fresh["access_token"].clone();
        token["expiry"] = json!(expires_at(fresh["expires_in"].as_i64().unwrap_or(3600)));
        if fresh["refresh_token"].is_string() {
            token["refresh_token"] = fresh["refresh_token"].clone();
        }
        self.path.as_ref().map_or(Ok(()), |path| save(token, path))
    }
}

fn token_request(agent: &ureq::Agent, url: &str, form: &[(&str, &str)]) -> Result<Value> {
    let url = if url.is_empty() { "https://oauth2.googleapis.com/token" } else { url };
    if !url.starts_with("https://") {
        return Err(Error::fatal("The Google token address is not secure (https)"));
    }
    match agent.post(url).send_form(form) {
        Ok(response) => {
            let value: Value = response.into_json().map_err(|_| Error::Temporary("unreadable sign-in reply".into()))?;
            if text(&value, "access_token").is_empty() {
                return Err(Error::fatal("Google returned no access token"));
            }
            Ok(value)
        }
        Err(ureq::Error::Status(status, response)) if status < 500 && status != 429 => {
            let body: Value = response.into_json().unwrap_or_default();
            let reason = text(&body, "error").to_string();
            Err(if reason == "invalid_grant" {
                Error::Auth("Your Google sign-in is no longer valid".into())
            } else {
                Error::fatal(format!("Google refused the sign-in: {reason} (HTTP {status})"))
            })
        }
        Err(ureq::Error::Status(status, _)) => Err(Error::Temporary(format!("Google sign-in server error {status}"))),
        Err(ureq::Error::Transport(e)) => Err(Error::Temporary(e.kind().to_string())),
    }
}

fn browser_login(agent: &ureq::Agent, client: &Value) -> Result<Value> {
    let listener = TcpListener::bind("127.0.0.1:0")?;
    listener.set_nonblocking(true)?;
    let redirect = format!("http://127.0.0.1:{}/", listener.local_addr()?.port());
    let (state, verifier) = (random_hex(16)?, random_hex(32)?);
    let challenge = URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()));
    let url = Url::parse_with_params("https://accounts.google.com/o/oauth2/v2/auth", [
        ("response_type", "code"), ("client_id", text(client, "client_id")), ("redirect_uri", &redirect),
        ("scope", SCOPE), ("access_type", "offline"), ("prompt", "consent"), ("state", &state),
        ("code_challenge", &challenge), ("code_challenge_method", "S256"),
    ]).expect("constant URL");

    println!("Opening your browser to sign in to Google. If it doesn't open, visit:\n{url}");
    let opener = if cfg!(target_os = "macos") { "open" } else { "xdg-open" };
    let _ = std::process::Command::new(opener).arg(url.as_str()).status();

    let code = loop {
        check_stop()?;
        match listener.accept() {
            Ok((stream, _)) => {
                if let Some(answer) = read_callback(stream, &state) {
                    break answer?;
                }
            }
            Err(e) if e.kind() == ErrorKind::WouldBlock => std::thread::sleep(Duration::from_millis(100)),
            Err(e) => return Err(e.into()),
        }
    };
    let reply = token_request(agent, text(client, "token_uri"), &[
        ("grant_type", "authorization_code"), ("code", &code), ("redirect_uri", &redirect),
        ("client_id", text(client, "client_id")), ("client_secret", text(client, "client_secret")),
        ("code_verifier", &verifier),
    ])?;
    if !text(&reply, "scope").split(' ').any(|s| s == SCOPE) {
        return Err(Error::fatal("Google Drive access was not allowed.\nRun gdmon --setup to try again, and tick the Drive box when you sign in."));
    }
    Ok(json!({
        "token": reply["access_token"], "refresh_token": reply["refresh_token"],
        "client_id": client["client_id"], "scopes": [SCOPE],
        "expiry": expires_at(reply["expires_in"].as_i64().unwrap_or(3600)),
    }))
}

/// Return the login code, or None for unrelated requests such as favicon.ico.
fn read_callback(mut stream: TcpStream, state: &str) -> Option<Result<String>> {
    stream.set_nonblocking(false).ok()?;
    stream.set_read_timeout(Some(Duration::from_secs(5))).ok()?;
    let (mut request, mut buffer) = (Vec::new(), [0; 4096]);
    while !request.windows(4).any(|w| w == b"\r\n\r\n") && request.len() < 65536 {
        match stream.read(&mut buffer) {
            Ok(n) if n > 0 => request.extend_from_slice(&buffer[..n]),
            _ => break,
        }
    }
    let answer = parse_callback(&String::from_utf8_lossy(&request), state);
    let message = match &answer {
        Some(Ok(_)) => "You're signed in. You can close this tab.",
        Some(Err(_)) => "Sign-in failed. See the terminal.",
        None => "Nothing here.",
    };
    let _ = write!(stream, "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: {}\r\n\
                            Connection: close\r\n\r\n{message}", message.len());
    answer
}

fn parse_callback(request: &str, state: &str) -> Option<Result<String>> {
    let target = request.split(' ').nth(1)?;
    let url = Url::parse("http://127.0.0.1").ok()?.join(target).ok()?;
    let get = |name: &str| url.query_pairs().find(|(k, _)| k == name).map(|(_, v)| v.into_owned());
    if get("state")? != state {
        return None;
    }
    if let Some(error) = get("error") {
        return Some(Err(Error::fatal(format!("Google sign-in was not completed: {error}.\nRun gdmon --setup to try again."))));
    }
    get("code").map(Ok)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_rejected_token_is_replaced_only_once() {
        let auth = Auth::fixed("new");
        assert!(auth.refresh("old").is_ok(), "another transfer already replaced it");
        assert!(matches!(auth.refresh("new"), Err(Error::Auth(_))), "this one cannot be renewed");
    }

    fn client(id: &str) -> Value {
        json!({"client_id": id, "client_secret": "hidden-value", "token_uri": ""})
    }

    #[test]
    fn the_file_comes_first_then_the_built_in_client() {
        let home = tempfile::tempdir().unwrap();
        let file = home.path().join("credentials.json");
        let choose = |built_in| Client::choose(&file, built_in);

        let found = choose(Some(client("inside"))).ok().unwrap();
        assert_eq!((text(&found.data, "client_id"), found.source), ("inside", "built-in credentials"));
        assert!(choose(None).err().unwrap().to_string().contains("not found"));

        std::fs::write(&file, json!({"installed": client("file")}).to_string()).unwrap();
        let found = choose(Some(client("inside"))).ok().unwrap();
        assert_eq!((text(&found.data, "client_id"), found.source), ("file", "credentials.json"));

        for broken in ["", "{", "{}", "[]", r#"{"installed": {"client_secret": "hidden-value"}}"#] {
            std::fs::write(&file, broken).unwrap();
            let error = choose(Some(client("inside"))).err().expect("a broken file is never skipped").to_string();
            assert!(!error.contains("hidden-value"));
        }
    }

    #[test]
    fn the_secret_is_removed_from_a_saved_login() {
        let home = tempfile::tempdir().unwrap();
        let path = home.path().join("token.json");
        let old = json!({"token": "t", "refresh_token": "r", "client_id": "a", "client_secret": "hidden-value",
                         "scopes": [SCOPE], "expiry": expires_at(3600)});
        std::fs::write(&path, old.to_string()).unwrap();
        let auth = Auth::login(&Client { data: client("a"), source: "test" }, &path, false).ok().unwrap();
        assert_eq!(auth.token().unwrap(), "t");
        let saved = std::fs::read_to_string(&path).unwrap();
        assert!(!saved.contains("hidden-value") && saved.contains("refresh_token"));
    }

    #[test]
    fn the_first_login_creates_a_private_folder() {
        use std::os::unix::fs::PermissionsExt;
        let home = tempfile::tempdir().unwrap();
        let path = home.path().join("new/token.json");
        save(&json!({}), &path).unwrap();
        let mode = |p: &Path| p.metadata().unwrap().permissions().mode() & 0o777;
        assert_eq!((mode(path.parent().unwrap()), mode(&path)), (0o700, 0o600));
    }

    #[test]
    fn callback() {
        let ok = parse_callback("GET /?state=s&code=4%2Fab HTTP/1.1\r\n\r\n", "s");
        assert_eq!(ok.unwrap().unwrap(), "4/ab");
        assert!(parse_callback("GET /?state=forged&code=x HTTP/1.1", "s").is_none());
        assert!(parse_callback("GET /favicon.ico HTTP/1.1", "s").is_none());
        assert!(parse_callback("", "s").is_none());
        assert!(parse_callback("GET /?state=s&error=access_denied HTTP/1.1", "s").unwrap().is_err());
    }
}
