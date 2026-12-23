// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Shared folder constants and the WebDAV server used by hosts that serve a folder to a guest
//! over HTTP on a local socket or stdin/stdout.

use std::time::Duration;

#[cfg(unix)]
mod anchored;
#[cfg(unix)]
pub mod drive;
#[cfg(unix)]
mod http;
#[cfg(unix)]
mod inside;
#[cfg(unix)]
mod listener;
#[cfg(unix)]
mod listing;
#[cfg(unix)]
mod server;

#[cfg(unix)]
pub use listener::serve_listener;
#[cfg(unix)]
pub use server::{SelectedFolder, Share, limit_quiet, run_stdio, run_stdio_confined};

#[cfg(all(test, unix))]
mod tests;

/// The user-network guest-forward address where the WebDAV share is exposed to the guest.
pub const SHARE_ADDRESS: &str = "10.0.2.4";

/// File inside a machine's folder holding its persistent random WebDAV share key.
pub const SHARE_KEY_FILE: &str = "share.key";

/// Binary name of the WebDAV share helper.
pub const SHARE_PROGRAM: &str = "guesthouse-share";

/// How long a connection may say nothing before it ends. The guest's client opens a new
/// one when it wants the share again.
pub const MOST_QUIET: Duration = Duration::from_secs(60);

/// Where the guest finds the machine's WebDAV shared folder.
pub fn share_address(key: &str) -> String {
    format!("http://{SHARE_ADDRESS}/{key}/")
}

/// Whether a share may be changed by the guest.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Access {
    ReadWrite,
    ReadOnly,
}

impl Access {
    /// Include the policy in the access word so an older server rejects an unknown grant.
    #[cfg(unix)]
    pub fn policy(word: &str) -> Option<(Self, bool)> {
        #[cfg(target_os = "macos")]
        if let Some(word) = word.strip_suffix("-quarantine") {
            return Self::from_word(word).map(|access| (access, true));
        }
        Self::from_word(word).map(|access| (access, false))
    }

    /// The words the app and the share's program pass it in.
    pub fn word(self) -> &'static str {
        match self {
            Self::ReadWrite => "read-write",
            Self::ReadOnly => "read-only",
        }
    }

    pub fn from_word(word: &str) -> Option<Self> {
        [Self::ReadWrite, Self::ReadOnly].into_iter().find(|access| access.word() == word)
    }
}
