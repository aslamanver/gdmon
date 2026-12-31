//! Google login. The client secret is never printed or saved with the login.

use crate::error::{check_stop, Error, Result};
use crate::paths::random_hex;
use crate::vault::{self, Place};
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use chrono::{DateTime, NaiveDateTime, Utc};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::io::{ErrorKind, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::Path;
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

/// The login of one account.
pub struct Auth {
    agent: ureq::Agent,
    client: Value,
    /// Where it is saved, if it is.
    place: Option<Place>,
    /// Locked during a refresh, so that parallel transfers wait for it.
    token: Mutex<Value>,
}

pub(crate) fn text<'a>(value: &'a Value, field: &str) -> &'a str {
    value[field].as_str().unwrap_or("")
}

fn expires_at(seconds: i64) -> String {
    (Utc::now() + chrono::Duration::seconds(seconds)).format("%Y-%m-%dT%H:%M:%SZ").to_string()
}

/// Can this access token still be used for a while?
fn fresh(token: &Value) -> bool {
    let expiry = text(token, "expiry").trim_end_matches('Z').split('.').next().unwrap_or("");
    !text(token, "token").is_empty() && NaiveDateTime::parse_from_str(expiry, TIME).is_ok_and(|t| {
        DateTime::<Utc>::from_naive_utc_and_offset(t, Utc) > Utc::now() + chrono::Duration::seconds(60)
    })
}

/// Never reuse a login for a different client or different access.
pub fn usable(client: &Client, saved: &Value) -> bool {
    saved["client_id"] == client.data["client_id"] && saved["scopes"] == json!([SCOPE]) && !text(saved, "refresh_token").is_empty()
}

fn agent() -> ureq::Agent {
    ureq::AgentBuilder::new().timeout(Duration::from_secs(60)).build()
}

impl Auth {
    /// A fixed token, for tests.
    pub fn fixed(token: &str) -> Self {
        Auth { agent: ureq::agent(), client: Value::Null, place: None, token: Mutex::new(json!({"token": token, "expiry": expires_at(3600)})) }
    }

    /// A login as it was saved. Nobody asks Google yet whether it is still good.
    pub fn new(client: &Client, place: Option<Place>, token: Value) -> Self {
        Auth { agent: agent(), client: client.data.clone(), place, token: Mutex::new(token) }
    }

    /// The account's permission ID and email address.
    pub fn user(&self) -> (String, String) {
        let token = self.lock();
        (text(&token, "user").into(), text(&token, "email").into())
    }

    fn lock(&self) -> MutexGuard<'_, Value> {
        self.token.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Return an access token, refreshing it first if it is about to expire. An error if
    /// this account was signed out meanwhile.
    pub fn token(&self) -> Result<String> {
        let mut token = self.lock();
        if self.place.as_ref().is_some_and(|place| matches!(place.file.try_exists(), Ok(false))) {
            return Err(signed_out(&token));
        }
        if !fresh(&token) {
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
        // Another gdmon with this account may have done it, or signed in again.
        if let Some(place) = &self.place {
            let saved = vault::load(place)?.and_then(|file| serde_json::from_slice::<Value>(&file).ok());
            if let Some(saved) = saved.filter(|saved| saved["client_id"] == token["client_id"] && saved["token"] != token["token"]) {
                *token = saved;
                if fresh(token) {
                    return Ok(());
                }
            }
        }
        let expired = |token: &Value| Error::Auth(match text(token, "email") {
            "" => "Your Google sign-in is no longer valid".into(),
            email => format!("The Google sign-in of {email} is no longer valid"),
        });
        if text(token, "refresh_token").is_empty() {
            return Err(expired(token));
        }
        let new = token_request(&self.agent, text(&self.client, "token_uri"), &[
            ("grant_type", "refresh_token"), ("refresh_token", text(token, "refresh_token")),
            ("client_id", text(&self.client, "client_id")), ("client_secret", text(&self.client, "client_secret")),
        ]).map_err(|e| if matches!(e, Error::Auth(_)) { expired(token) } else { e })?;
        token["token"] = new["access_token"].clone();
        token["expiry"] = json!(expires_at(new["expires_in"].as_i64().unwrap_or(3600)));
        if new["refresh_token"].is_string() {
            token["refresh_token"] = new["refresh_token"].clone();
        }
        match &self.place {
            Some(place) if !vault::update(place, token.to_string().as_bytes())? => Err(signed_out(token)),
            _ => Ok(()),
        }
    }
}

fn signed_out(token: &Value) -> Error {
    Error::Auth(format!("{} is signed out", text(token, "email")))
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

/// Have the user sign in with the browser, best with this account. `how` says how to
/// cancel. `cancelled` waits a moment and says whether they would rather not; the result is None then.
pub fn browser_login(client: &Client, email: Option<&str>, how: &str, cancelled: &dyn Fn() -> Result<bool>) -> Result<Option<Value>> {
    let (agent, client) = (&agent(), &client.data);
    let listener = TcpListener::bind("127.0.0.1:0")?;
    listener.set_nonblocking(true)?;
    let redirect = format!("http://127.0.0.1:{}/", listener.local_addr()?.port());
    let (state, verifier) = (random_hex(16)?, random_hex(32)?);
    let url = login_address(client, email, &redirect, &state, &verifier);

    println!("Opening your browser to sign in to Google. If it doesn't open, visit:\n\n{url}\n\n{how}");
    crate::system::open_browser(url.as_str());

    let code = loop {
        check_stop()?;
        match listener.accept() {
            Ok((stream, _)) => {
                if let Some(answer) = read_callback(stream, &state) {
                    break answer?;
                }
            }
            Err(e) if e.kind() == ErrorKind::WouldBlock => if cancelled()? {
                return Ok(None);
            },
            Err(e) => return Err(e.into()),
        }
    };
    let reply = token_request(agent, text(client, "token_uri"), &[
        ("grant_type", "authorization_code"), ("code", &code), ("redirect_uri", &redirect),
        ("client_id", text(client, "client_id")), ("client_secret", text(client, "client_secret")),
        ("code_verifier", &verifier),
    ])?;
    if !text(&reply, "scope").split(' ').any(|s| s == SCOPE) {
        return Err(Error::fatal("Google Drive access was not allowed. Try again, and tick the Drive box when you sign in."));
    }
    Ok(Some(json!({
        "token": reply["access_token"], "refresh_token": reply["refresh_token"],
        "client_id": client["client_id"], "scopes": [SCOPE],
        "expiry": expires_at(reply["expires_in"].as_i64().unwrap_or(3600)),
    })))
}

fn login_address(client: &Value, email: Option<&str>, redirect: &str, state: &str, verifier: &str) -> Url {
    let challenge = URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()));
    let mut url = Url::parse_with_params("https://accounts.google.com/o/oauth2/v2/auth", [
        ("response_type", "code"), ("client_id", text(client, "client_id")), ("redirect_uri", redirect),
        ("scope", SCOPE), ("access_type", "offline"), ("state", state),
        // Without an account in mind, Google must not just take the one that the browser uses.
        ("prompt", if email.is_some() { "consent" } else { "consent select_account" }),
        ("code_challenge", &challenge), ("code_challenge_method", "S256"),
    ]).expect("constant URL");
    if let Some(email) = email {
        url.query_pairs_mut().append_pair("login_hint", email);
    }
    url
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
        Some(Ok(_)) => "Done. You can close this tab and go back to GDMon.",
        Some(Err(_)) => "Sign-in failed. Go back to GDMon.",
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
        return Some(Err(Error::fatal(format!("Google sign-in was not completed: {error}"))));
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
    fn google_is_told_which_account() {
        let address = |email| login_address(&client("a"), email, "http://127.0.0.1:1/", "s", "v").to_string();
        assert!(address(None).contains("prompt=consent+select_account") && !address(None).contains("login_hint"));
        assert!(address(Some("me@x.com")).contains("prompt=consent&") && address(Some("me@x.com")).contains("login_hint=me%40x.com"));
    }

    #[test]
    fn accounts_share_their_login() {
        let home = tempfile::tempdir().unwrap();
        let place = Place { file: home.path().join("a.enc"), secret: home.path().join("secret.key") };
        let login = |token: &str, seconds| json!({"token": token, "refresh_token": "", "email": "me@x.com", "client_id": "a", "expiry": expires_at(seconds)});
        let save = |token: Value| vault::save(&place, token.to_string().as_bytes()).unwrap();
        save(login("old", 0));
        let auth = Auth::new(&Client { data: client("a"), source: "test" }, Some(place.clone()), login("old", 0));
        assert_eq!(auth.token().unwrap_err().to_string(), "The Google sign-in of me@x.com is no longer valid");
        save(login("new", 3600));
        assert_eq!(auth.token().unwrap(), "new", "another program renewed it");
        save(login("newer", 3600));
        auth.refresh("new").unwrap();
        assert_eq!(auth.token().unwrap(), "newer");
        vault::remove(&place).unwrap();
        let error = auth.token().unwrap_err();
        assert!(matches!(&error, Error::Auth(why) if why == "me@x.com is signed out"), "at once, not when it expires: {error}");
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
