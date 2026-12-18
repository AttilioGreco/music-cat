mod http;
mod local;
mod mpd;
pub mod output;
mod player;

pub use http::{Media, local_ip_towards};
pub use mpd::{OutputConfig, serve};
