use std::{io, path::PathBuf, sync::Arc, time::SystemTime};

use mcat_core::Library;
use tokio::net::TcpListener;

mod http;
mod local;
pub mod metadata;
mod mpd;
pub mod musicbrainz;
pub mod output;
mod player;
mod sonos;

pub use http::{Media, local_ip_towards};
pub use mpd::{OutputConfig, OutputsConfig, ServerPaths, serve_with_paths};

pub async fn serve(
    listener: TcpListener,
    library: Library,
    db_path: PathBuf,
    music_dir: PathBuf,
    last_scan: Option<SystemTime>,
    output_config: impl Into<OutputsConfig>,
    media: Option<(TcpListener, Arc<Media>)>,
) -> io::Result<()> {
    let playlist_dir = db_path.with_file_name("playlists");
    let backend =
        musicbrainz::Client::new(&musicbrainz::Config::default()).map_err(io::Error::other)?;
    serve_with_paths(
        listener,
        library,
        ServerPaths {
            db_path,
            music_dir,
            playlist_dir,
            config_path: None,
            metadata: Box::new(backend),
        },
        last_scan,
        output_config,
        media,
    )
    .await
}
