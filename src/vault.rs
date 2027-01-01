//! Keeps the Google login encrypted (AES-256-GCM). The key is made from a random secret
//! in the same folder and the ID of this computer, and is never saved: a copy of the folder
//! cannot be opened elsewhere. It is no protection from programs that run as this user.

use crate::error::{Error, Result};
use crate::paths::random;
use crate::system::{computer, patiently, private, private_folder, put};
use aes_gcm::aead::{Aead, KeyInit, Payload};
use aes_gcm::{Aes256Gcm, Nonce};
use hkdf::Hkdf;
use sha2::Sha256;
use std::fs;
use std::io::{ErrorKind, Write};
use std::path::{Path, PathBuf};

/// The file: this, how the key was made, the nonce, and the encrypted text with its tag.
const MARK: &[u8] = b"GDMON-1\n";
/// The key contains the ID of the computer, or it has none.
const BOUND: u8 = b'c';
const UNBOUND: u8 = b'-';
const HEAD: usize = MARK.len() + 1;
const NONCE: usize = 12;
const SECRET: usize = 32;

/// Where a login is, and the random secret for it, which all logins share.
#[derive(Clone, Debug)]
pub struct Place {
    pub file: PathBuf,
    pub secret: PathBuf,
}

fn cipher(secret: &[u8], computer: Option<&[u8]>) -> Aes256Gcm {
    let mut key = [0u8; 32];
    let parts = [b"gdmon login 1 ".as_slice(), computer.unwrap_or_default()];
    Hkdf::<Sha256>::new(None, secret).expand_multi_info(&parts, &mut key).expect("a valid length");
    Aes256Gcm::new(&key.into())
}

fn encrypt(text: &[u8], secret: &[u8], computer: Option<&[u8]>) -> Result<Vec<u8>> {
    let mut file = MARK.to_vec();
    file.push(if computer.is_some() { BOUND } else { UNBOUND });
    let nonce = random::<NONCE>()?; // a new one each time
    let sealed = cipher(secret, computer).encrypt(Nonce::from_slice(&nonce), Payload { msg: text, aad: &file })
        .map_err(|_| Error::fatal("cannot encrypt the Google sign-in"))?;
    file.extend(nonce);
    file.extend(sealed);
    Ok(file)
}

/// None if it was changed, or encrypted with another key.
fn decrypt(file: &[u8], secret: &[u8], computer: Option<&[u8]>) -> Option<Vec<u8>> {
    let (head, rest) = file.split_at_checked(HEAD)?;
    let (nonce, sealed) = rest.split_at_checked(NONCE)?;
    let computer = match head.strip_prefix(MARK)? {
        [BOUND] => Some(computer?),
        [UNBOUND] => None,
        _ => return None,
    };
    cipher(secret, computer).decrypt(Nonce::from_slice(nonce), Payload { msg: sealed, aad: head }).ok()
}

/// None if there is no such file.
fn read(path: &Path) -> Result<Option<Vec<u8>>> {
    match patiently(|| fs::read(path)) {
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
        other => other.map(Some).map_err(|e| Error::fatal(format!("cannot read {}: {e}", path.display()))),
    }
}

/// Write a private file in one step. Without `replace`, one that is there already stays.
fn write(path: &Path, bytes: &[u8], replace: bool) -> Result<()> {
    let folder = path.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or(Path::new("."));
    private_folder(folder)?; // absent on the first login
    let mut file = tempfile::Builder::new().prefix(".drive-token-").tempfile_in(folder)?; // mode 0600
    file.write_all(bytes)?;
    file.as_file().sync_all()?;
    put(file, path, replace)?;
    Ok(())
}

fn secret_in(file: &Path) -> Result<Vec<u8>> {
    let known = read(file)?;
    if let Some(secret) = known.as_ref().filter(|secret| secret.len() == SECRET) {
        return Ok(secret.clone());
    }
    // An older gdmon, without the lock, may do the same at this moment: all use the one that is there then.
    write(file, &random::<SECRET>()?, known.is_some())?;
    read(file)?.filter(|secret| secret.len() == SECRET).ok_or_else(|| Error::fatal(format!("cannot save {}", file.display())))
}

/// Encrypt this and save it.
pub fn save(place: &Place, text: &[u8]) -> Result<()> {
    private_folder(place.secret.parent().unwrap_or(Path::new(".")))?; // absent on the first login
    let _lock = lock(place)?;
    save_locked(place, text)
}

fn save_locked(place: &Place, text: &[u8]) -> Result<()> {
    let (secret, computer) = (secret_in(&place.secret)?, computer());
    if computer.is_none() && !place.file.exists() {
        println!("This computer has no ID, so the saved Google sign-in could also be opened elsewhere if ~/.gdmon is copied.");
    }
    write(&place.file, &encrypt(text, &secret, computer.as_deref())?, true)
}

/// None if there is no such file, or if it cannot be opened on this computer.
pub fn load(place: &Place) -> Result<Option<Vec<u8>>> {
    let (Some(file), Some(secret)) = (read(&place.file)?, read(&place.secret)?) else { return Ok(None) };
    Ok(decrypt(&file, &secret, computer().as_deref()))
}

/// Keep other programs from saving, replacing or removing logins until the result is dropped.
fn lock(place: &Place) -> Result<fs::File> {
    let file = private(fs::File::options().write(true).create(true).truncate(false)).open(place.secret.with_file_name("logins.lock"))?;
    file.lock()?;
    Ok(file)
}

/// Save a newer version of a login. False if it was removed meanwhile: it must not come back.
pub fn update(place: &Place, text: &[u8]) -> Result<bool> {
    let _lock = lock(place)?;
    if !place.file.try_exists()? {
        return Ok(false);
    }
    save_locked(place, text).map(|()| true)
}

/// Remove a login, if it is there.
pub fn remove(place: &Place) -> Result<()> {
    let _lock = lock(place)?;
    match patiently(|| fs::remove_file(&place.file)) {
        Err(e) if e.kind() != ErrorKind::NotFound => Err(Error::fatal(format!("cannot remove {}: {e}", place.file.display()))),
        _ => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matches_other_programs() {
        // Made with the crypto module of Node.js, to be sure that this is the usual AES-256-GCM.
        let hex = |text: &str| -> Vec<u8> { (0..text.len()).step_by(2).map(|i| u8::from_str_radix(&text[i..i + 2], 16).unwrap()).collect() };
        let file = hex(include_str!("../tests/vault.hex").trim());
        assert_eq!(decrypt(&file, &[7; SECRET], Some(&[9; 16])).unwrap(), b"a login");
    }

    #[test]
    fn opens_only_with_the_same_secret_on_the_same_computer() {
        let (secret, here) = ([1u8; SECRET], [2u8; 16]);
        for computer in [Some(&here[..]), None] {
            let file = encrypt(b"a login", &secret, computer).unwrap();
            assert_eq!(decrypt(&file, &secret, computer).unwrap(), b"a login");
            assert!(decrypt(&file, &[3; SECRET], computer).is_none(), "another secret");
            for at in 0..file.len() {
                let mut changed = file.clone();
                changed[at] ^= 1;
                assert!(decrypt(&changed, &secret, Some(&here)).is_none(), "byte {at} was changed");
                assert!(decrypt(&file[..at], &secret, computer).is_none(), "cut off at {at}");
            }
            assert_ne!(encrypt(b"a login", &secret, computer).unwrap(), file, "never the same twice");
        }
        let file = encrypt(b"a login", &secret, Some(&here)).unwrap();
        assert!(decrypt(&file, &secret, Some(&[4; 16])).is_none() && decrypt(&file, &secret, None).is_none(), "another computer");
    }

    #[test]
    fn the_files_are_private_and_unreadable() {
        let home = tempfile::tempdir().unwrap();
        let path = Place { file: home.path().join("new/accounts/a.enc"), secret: home.path().join("new/secret.key") };
        assert!(load(&path).unwrap().is_none());
        save(&path, b"a login").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = |p: &Path| p.metadata().unwrap().permissions().mode() & 0o777;
            assert_eq!((mode(path.file.parent().unwrap()), mode(&path.file), mode(&path.secret)), (0o700, 0o600, 0o600));
        }
        assert!(!fs::read(&path.file).unwrap().windows(5).any(|part| part == b"login"));
        let secret = fs::read(&path.secret).unwrap();
        save(&path, b"another").unwrap();
        assert_eq!((load(&path).unwrap().unwrap(), fs::read(&path.secret).unwrap()), (b"another".to_vec(), secret));
        // Without the secret there is only a new sign-in, which works again.
        fs::remove_file(&path.secret).unwrap();
        assert!(load(&path).unwrap().is_none());
        for broken in [&b""[..], b"short"] {
            fs::write(&path.secret, broken).unwrap();
            assert!(load(&path).unwrap().is_none());
            save(&path, b"new").unwrap();
            assert_eq!(load(&path).unwrap().unwrap(), b"new");
        }
    }

    #[test]
    fn many_at_once_agree_on_the_secret() {
        let home = tempfile::tempdir().unwrap();
        let path = Place { file: home.path().join("a.enc"), secret: home.path().join("secret.key") };
        std::thread::scope(|s| for _ in 0..16 { s.spawn(|| save(&path, b"a login").unwrap()); });
        assert_eq!(load(&path).unwrap().unwrap(), b"a login");
    }

    #[test]
    fn what_was_removed_does_not_come_back() {
        let home = tempfile::tempdir().unwrap();
        let place = Place { file: home.path().join("a.enc"), secret: home.path().join("secret.key") };
        save(&place, b"one").unwrap();
        assert!(update(&place, b"two").unwrap() && load(&place).unwrap().unwrap() == b"two");
        remove(&place).unwrap();
        remove(&place).unwrap();
        assert!(!update(&place, b"three").unwrap() && load(&place).unwrap().is_none());
    }

    #[test]
    #[cfg(any(target_os = "macos", windows))]
    fn this_computer_has_an_id() {
        assert!(computer().is_some() && computer() == computer());
    }
}
