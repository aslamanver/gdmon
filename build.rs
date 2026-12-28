//! Builds the Google client from credentials.json in this folder into the app, as the default
//! for when ~/.gdrive-sync/credentials.json is absent. Only a scrambled copy is written, to the build
//! folder. This hides it from plain view; it cannot stop a determined person.

use serde_json::{json, Value};
use std::fs::{self, File};
use std::io::{ErrorKind, Read};
use std::path::Path;

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    let file = Path::new(&std::env::var("CARGO_MANIFEST_DIR").unwrap()).join("credentials.json");
    println!("cargo:rerun-if-changed=credentials.json");
    let plain = match fs::read_to_string(file) {
        Ok(text) => client(&text).expect("credentials.json is not a Google OAuth client file"),
        Err(e) if e.kind() == ErrorKind::NotFound => {
            println!("cargo:warning=credentials.json not found: this app will have no built-in Google client");
            Vec::new()
        }
        Err(e) => panic!("cannot read credentials.json: {e}"),
    };
    let mut pad = vec![0; plain.len()];
    File::open("/dev/urandom").and_then(|mut f| f.read_exact(&mut pad)).expect("random data");
    let mixed: Vec<u8> = plain.iter().zip(&pad).map(|(a, b)| a ^ b).collect();
    let out = std::env::var("OUT_DIR").unwrap();
    fs::write(Path::new(&out).join("client.pad"), pad).unwrap();
    fs::write(Path::new(&out).join("client.mix"), mixed).unwrap();
}

/// Keep only what a login needs. Never report the contents.
fn client(text: &str) -> Option<Vec<u8>> {
    let all: Value = serde_json::from_str(text).ok()?;
    let from = all.get("installed").or(all.get("web"))?;
    let field = |name: &str| from[name].as_str().filter(|v| !v.is_empty());
    Some(json!({
        "client_id": field("client_id")?, "client_secret": field("client_secret")?,
        "token_uri": field("token_uri").unwrap_or(""),
    }).to_string().into_bytes())
}
