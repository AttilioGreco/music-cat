mod http;
mod local;
mod mpd;
pub mod musicbrainz;
pub mod output;
mod player;
mod sonos;

pub use http::{Media, local_ip_towards};
pub use mpd::{OutputConfig, OutputsConfig, ServerPaths, serve, serve_with_paths};
