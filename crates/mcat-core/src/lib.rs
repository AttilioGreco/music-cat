pub mod dupes;
pub mod editions;
mod library;
pub mod retag;
pub mod tagger;

pub use library::{Error, Library, Result, Stats, Tag, Track, UpdateStats};
