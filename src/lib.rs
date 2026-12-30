//! GDMon (Google Drive Monitor): two-way sync between a local folder and a Google Drive folder.

pub mod auth;
pub mod config;
pub mod drive;
pub mod error;
pub mod listing;
pub mod local;
pub mod order;
pub mod pace;
pub mod paths;
pub mod progress;
pub mod reload;
pub mod remote;
pub mod setup;
pub mod state;
pub mod sync;
pub mod terminal;
pub mod watch;
