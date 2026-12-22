use std::sync::atomic::{AtomicBool, Ordering};

use mcat_core::tagger::Release;
use serde::Deserialize;

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Priority {
    User,
    Background,
}

pub trait Backend: Send + Sync {
    fn search(
        &self,
        artist: &str,
        album: &str,
        various_artists: bool,
        priority: Priority,
        cancel: &AtomicBool,
    ) -> Result<Vec<ReleaseHit>, Error>;

    fn release(&self, id: &str, priority: Priority, cancel: &AtomicBool) -> Result<Release, Error>;

    fn editions(
        &self,
        group_id: &str,
        priority: Priority,
        cancel: &AtomicBool,
    ) -> Result<Vec<ReleaseHit>, Error>;

    /// The release's front cover, else its release group's; `None` when neither has one.
    fn front_cover(
        &self,
        release_id: &str,
        group_id: &str,
        priority: Priority,
        cancel: &AtomicBool,
    ) -> Result<Option<Vec<u8>>, Error>;
}

#[derive(Default, Deserialize)]
pub struct Config {
    #[serde(default)]
    pub backend: BackendName,
}

#[derive(Debug, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum BackendName {
    #[default]
    MusicBrainz,
}

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum Error {
    #[error("Metadata service is busy, try again later")]
    Busy,
    #[error("Metadata request cancelled")]
    Cancelled,
    #[error("Release not found")]
    NotFound,
    #[error("Metadata network error: {0}")]
    Network(&'static str),
    #[error("Metadata request failed: {0}")]
    BadResponse(&'static str),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReleaseHit {
    pub id: String,
    pub group_id: String,
    pub track_count: u32,
}

pub fn check_cancel(cancel: &AtomicBool) -> Result<(), Error> {
    if cancel.load(Ordering::Relaxed) {
        return Err(Error::Cancelled);
    }
    Ok(())
}

pub(crate) fn normalize_uuid(id: &str) -> Option<String> {
    (id.len() == 36
        && id.bytes().enumerate().all(|(index, byte)| match index {
            8 | 13 | 18 | 23 => byte == b'-',
            _ => byte.is_ascii_hexdigit(),
        }))
    .then(|| id.to_ascii_lowercase())
}
