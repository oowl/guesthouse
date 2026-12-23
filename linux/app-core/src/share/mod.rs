//! The shared folder's server, which every host has, and how long this one waits for it.

pub use guesthouse_share_core::*;
use std::time::Duration;

/// How long the folder may take to open, as its drive may have to spin up first. `guesthouse-share` waits
/// for its server this long, and a start for `guesthouse-share`.
pub const FOLDER_OPENS_WITHIN: Duration = Duration::from_secs(10);
