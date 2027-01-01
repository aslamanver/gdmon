//! The Google accounts that are signed in on this computer. Each has an encrypted file of
//! its own, and each synced folder says in .drive which account it uses.

use crate::auth::{browser_login, text, usable, Auth, Client};
use crate::drive::HttpDrive;
use crate::error::{Error, Result};
use crate::paths::hex;
use crate::vault::{self, Place};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

/// What only Google can do.
pub trait Google {
    /// Have the user sign in, best with this account. None if they would rather not.
    fn sign_in(&self, email: Option<&str>) -> Result<Option<Value>>;
    /// The permission ID and email address of the account.
    fn who(&self, login: &Value) -> Result<(String, String)>;
}

/// The real one.
pub struct Browser<'a> {
    pub client: &'a Client,
    /// How to give up, to tell the user.
    pub how: &'a str,
    /// Waits a moment, and says whether to give up.
    pub cancelled: &'a dyn Fn() -> Result<bool>,
}

impl Google for Browser<'_> {
    fn sign_in(&self, email: Option<&str>) -> Result<Option<Value>> {
        browser_login(self.client, email, self.how, self.cancelled)
    }

    fn who(&self, login: &Value) -> Result<(String, String)> {
        HttpDrive::new(Auth::new(self.client, None, login.clone())).user()
    }
}

pub fn same(one: &str, other: &str) -> bool {
    one.to_lowercase() == other.to_lowercase()
}

fn load(place: &Place) -> Result<Option<Value>> {
    Ok(vault::load(place)?.and_then(|file| serde_json::from_slice(&file).ok()))
}

/// The email addresses of all accounts that are signed in, sorted.
pub fn signed_in(home: &Path) -> Result<Vec<String>> {
    let files = match std::fs::read_dir(home.join("accounts")) {
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
        files => files?,
    };
    let mut found = Vec::new();
    for file in files {
        let file = file?.path();
        if file.extension().is_some_and(|end| end == "enc") {
            // One that cannot be opened here, such as a copy from another computer, does not count.
            let login = load(&Place { file, secret: home.join("secret.key") })?;
            found.extend(login.map(|login| text(&login, "email").to_string()).filter(|email| !email.is_empty()));
        }
    }
    found.sort_by_key(|email| email.to_lowercase());
    Ok(found)
}

pub struct Accounts<'a> {
    /// Where everything of gdmon is.
    pub home: PathBuf,
    pub client: &'a Client,
    pub google: &'a dyn Google,
}

impl Accounts<'_> {
    fn place(&self, email: &str) -> Place {
        // Any address is a valid file name this way.
        let name = &hex(&Sha256::digest(email.to_lowercase().as_bytes()))[..24];
        Place { file: self.home.join("accounts").join(format!("{name}.enc")), secret: self.home.join("secret.key") }
    }

    fn load(&self, place: &Place) -> Result<Option<Value>> {
        load(place)
    }

    /// The email addresses of all accounts that are signed in, sorted.
    pub fn list(&self) -> Result<Vec<String>> {
        signed_in(&self.home)
    }

    /// The login of this account. None if it is not signed in, or was with another
    /// Google client. Whether it is still good turns out when it is used.
    pub fn saved(&self, email: &str) -> Result<Option<Auth>> {
        let place = self.place(email);
        let login = self.load(&place)?.filter(|login| usable(self.client, login));
        Ok(login.map(|login| Auth::new(self.client, Some(place), login)))
    }

    /// Sign in with the browser, to this account or to any. None if the user would rather
    /// not. An error if it is another account than this one; nothing is changed then.
    pub fn sign_in(&self, email: Option<&str>) -> Result<Option<Auth>> {
        let Some(login) = self.google.sign_in(email)? else { return Ok(None) };
        let (user, found) = self.google.who(&login)?;
        if let Some(wanted) = email.filter(|wanted| !same(wanted, &found)) {
            return Err(Error::fatal(format!("You signed in as {found}, but {wanted} is needed. Nothing was changed.")));
        }
        self.keep(login, &user, &found).map(Some)
    }

    fn keep(&self, mut login: Value, user: &str, email: &str) -> Result<Auth> {
        if !email.contains('@') {
            return Err(Error::fatal("Google did not say which account this is"));
        }
        (login["user"], login["email"]) = (json!(user), json!(email));
        let place = self.place(email);
        vault::save(&place, login.to_string().as_bytes())?;
        Ok(Auth::new(self.client, Some(place), login))
    }

    /// Remove the login of this account from this computer.
    pub fn sign_out(&self, email: &str) -> Result<()> {
        vault::remove(&self.place(email))
    }

    /// Take over the one login of an earlier version, which may not be encrypted. This asks
    /// Google whose it is; without a connection everything stays as it is. False if it
    /// has expired, so that it is gone now.
    pub fn take_over(&self) -> Result<bool> {
        let (sealed, plain) = (self.home.join("token.enc"), self.home.join("token.json"));
        let mut old: Vec<(Value, PathBuf)> = Vec::new();
        if let Ok(file) = std::fs::read(&plain) {
            old.extend(serde_json::from_slice(&file).ok().map(|login| (login, plain)));
        }
        if sealed.exists() {
            let login = self.load(&Place { file: sealed.clone(), secret: self.home.join("secret.key") })?;
            old.extend(login.map(|login| (login, sealed)));
        }
        let mut well = true;
        for (mut login, file) in old {
            if !usable(self.client, &login) {
                continue; // of another client: leave it alone
            }
            match self.google.who(&login) {
                Ok((user, email)) => {
                    // A newer login of this account is not replaced.
                    let known = self.load(&self.place(&email))?.filter(|known| usable(self.client, known));
                    if known.is_none_or(|known| text(&known, "expiry") < text(&login, "expiry")) {
                        if let Some(fields) = login.as_object_mut() {
                            fields.remove("client_secret"); // some versions kept a copy here
                        }
                        self.keep(login, &user, &email)?;
                    }
                    // Only once it is certain that the new one can be opened.
                    if self.saved(&email)?.is_none() {
                        return Err(Error::fatal("cannot save the Google sign-in"));
                    }
                }
                Err(Error::Auth(_)) => well = false,
                Err(e) => return Err(e),
            }
            match std::fs::remove_file(&file) {
                Err(e) if e.kind() != ErrorKind::NotFound => return Err(Error::fatal(format!("cannot remove {}: {e}", file.display()))),
                _ => {}
            }
        }
        Ok(well)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::{Cell, RefCell};
    use std::fs;

    /// Google with these accounts; the access token is the email address.
    #[derive(Default)]
    struct Fake {
        /// What the user picks in the browser.
        picks: RefCell<Vec<Option<&'static str>>>,
        hints: RefCell<Vec<Option<String>>>,
        offline: Cell<bool>,
        expired: Cell<bool>,
    }

    fn login(email: &str, expiry: &str) -> Value {
        json!({"token": email, "refresh_token": "r", "client_id": "a", "client_secret": "hidden-value",
               "scopes": ["https://www.googleapis.com/auth/drive"], "expiry": expiry})
    }

    impl Google for Fake {
        fn sign_in(&self, email: Option<&str>) -> Result<Option<Value>> {
            self.hints.borrow_mut().push(email.map(str::to_string));
            Ok(self.picks.borrow_mut().remove(0).map(|email| login(email, "2999-01-01T00:00:00Z")))
        }
        fn who(&self, login: &Value) -> Result<(String, String)> {
            if self.offline.get() {
                return Err(Error::Temporary("no connection".into()));
            }
            if self.expired.get() {
                return Err(Error::Auth("expired".into()));
            }
            let email = text(login, "token");
            Ok((format!("id of {}", email.to_lowercase()), email.into()))
        }
    }

    fn with(test: impl Fn(&Accounts, &Fake)) {
        let (home, google) = (tempfile::tempdir().unwrap(), Fake::default());
        let file = home.path().join("credentials.json");
        fs::write(&file, r#"{"installed": {"client_id": "a"}}"#).unwrap();
        let client = Client::load(&file).unwrap();
        test(&Accounts { home: home.path().into(), client: &client, google: &google }, &google);
    }

    #[test]
    fn several_accounts_side_by_side() {
        with(|accounts, google| {
            assert!(accounts.list().unwrap().is_empty() && accounts.saved("b@x.com").unwrap().is_none());
            google.picks.replace(vec![Some("b@x.com"), Some("A@x.com"), Some("b@x.com"), None]);
            for expected in [&["b@x.com"][..], &["A@x.com", "b@x.com"], &["A@x.com", "b@x.com"]] {
                assert!(accounts.sign_in(None).unwrap().is_some());
                assert_eq!(accounts.list().unwrap(), expected, "the same one again is no other account");
            }
            assert!(accounts.sign_in(None).unwrap().is_none(), "cancelled");
            for (typed, user) in [("a@X.com", ("id of a@x.com", "A@x.com")), ("b@x.com", ("id of b@x.com", "b@x.com"))] {
                let auth = accounts.saved(typed).unwrap().unwrap();
                assert_eq!((auth.user(), auth.token().unwrap()), ((user.0.into(), user.1.into()), user.1.into()));
            }
            let auth = accounts.saved("b@x.com").unwrap().unwrap();
            accounts.sign_out("B@x.com").unwrap();
            assert_eq!(accounts.list().unwrap(), ["A@x.com"]);
            assert!(accounts.saved("b@x.com").unwrap().is_none() && matches!(auth.token(), Err(Error::Auth(_))));
            assert!(accounts.saved("a@x.com").unwrap().unwrap().token().is_ok(), "the other one goes on");
            // One that cannot be opened, and a file that is no login.
            for name in ["copied.enc", "notes.txt"] {
                fs::write(accounts.home.join("accounts").join(name), "GDMON-1\nc and something else").unwrap();
            }
            assert_eq!(accounts.list().unwrap(), ["A@x.com"]);
        });
    }

    #[test]
    fn another_account_than_wanted_changes_nothing() {
        with(|accounts, google| {
            google.picks.replace(vec![Some("b@x.com"), Some("a@x.com")]);
            let error = accounts.sign_in(Some("a@x.com")).err().unwrap().to_string();
            assert_eq!(error, "You signed in as b@x.com, but a@x.com is needed. Nothing was changed.");
            assert!(accounts.list().unwrap().is_empty());
            assert!(accounts.sign_in(Some("A@X.com")).unwrap().is_some(), "large letters make no difference");
            assert_eq!(*google.hints.borrow(), [Some("a@x.com".into()), Some("A@X.com".into())]);
            google.offline.set(true);
            google.picks.replace(vec![Some("c@x.com")]);
            assert!(matches!(accounts.sign_in(None), Err(Error::Temporary(_))));
            assert_eq!(accounts.list().unwrap(), ["a@x.com"], "nothing without knowing whose it is");
        });
    }

    #[test]
    fn a_login_of_another_client_needs_a_new_sign_in() {
        with(|accounts, google| {
            google.picks.replace(vec![Some("a@x.com")]);
            accounts.sign_in(None).unwrap();
            let file = accounts.home.join("credentials.json");
            fs::write(&file, r#"{"installed": {"client_id": "other"}}"#).unwrap();
            let client = Client::load(&file).unwrap();
            let other = Accounts { home: accounts.home.clone(), client: &client, google };
            assert!(other.saved("a@x.com").unwrap().is_none());
            assert_eq!(other.list().unwrap(), ["a@x.com"], "it can still be signed out");
        });
    }

    #[test]
    fn takes_over_the_login_of_an_earlier_version() {
        with(|accounts, google| {
            let (sealed, plain) = (accounts.home.join("token.enc"), accounts.home.join("token.json"));
            let seal = |login: Value| vault::save(&Place { file: sealed.clone(), secret: accounts.home.join("secret.key") }, login.to_string().as_bytes()).unwrap();
            let expiry = || text(&accounts.load(&accounts.place("a@x.com")).unwrap().unwrap(), "expiry").to_string();
            assert!(accounts.take_over().unwrap(), "there is none");
            google.offline.set(true);
            seal(login("a@x.com", "2030"));
            assert!(matches!(accounts.take_over(), Err(Error::Temporary(_))) && sealed.exists() && accounts.list().unwrap().is_empty());
            google.offline.set(false);
            assert!(accounts.take_over().unwrap() && !sealed.exists());
            assert_eq!((accounts.list().unwrap(), expiry()), (vec!["a@x.com".to_string()], "2030".into()));
            let inside = accounts.load(&accounts.place("a@x.com")).unwrap().unwrap().to_string();
            assert!(!inside.contains("hidden-value"));
            // An old version was used again. The newer login wins, whichever it is.
            for (new, expected) in [("2031", "2031"), ("2029", "2031")] {
                fs::write(&plain, login("a@x.com", new).to_string()).unwrap();
                seal(login("b@x.com", new));
                assert!(accounts.take_over().unwrap() && !plain.exists() && !sealed.exists());
                assert_eq!((accounts.list().unwrap().len(), expiry()), (2, expected.into()));
            }
            // What is of no use to us stays.
            fs::write(&plain, "{").unwrap();
            fs::write(&sealed, "GDMON-1\nc and something else").unwrap();
            assert!(accounts.take_over().unwrap() && plain.exists() && sealed.exists());
            // Expired.
            google.expired.set(true);
            fs::write(&plain, login("a@x.com", "2040").to_string()).unwrap();
            assert!(!accounts.take_over().unwrap() && !plain.exists() && accounts.list().unwrap().len() == 2);
        });
    }
}
