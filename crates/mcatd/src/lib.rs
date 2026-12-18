mod local;
mod mpd;
pub mod output;
mod player;

pub use mpd::{OutputConfig, serve};
