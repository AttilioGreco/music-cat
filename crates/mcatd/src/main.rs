use std::{
    env, fs, io,
    net::{IpAddr, SocketAddr},
    path::{Path, PathBuf},
    sync::Arc,
};

use anyhow::{Context, Result};
use clap::Parser;
use directories::ProjectDirs;
use mcat_core::Library;
use mcatd::{Media, OutputConfig, OutputsConfig, ServerPaths, musicbrainz};
use serde::Deserialize;
use tokio::net::TcpListener;

#[derive(Parser)]
#[command(version = mcat_version::LONG)]
struct Args {
    #[arg(long)]
    config: Option<PathBuf>,
}

#[derive(Deserialize)]
struct Config {
    music_dir: PathBuf,
    #[serde(default = "default_bind")]
    bind: SocketAddr,
    #[serde(default = "default_http_bind")]
    http_bind: SocketAddr,
    db_path: Option<PathBuf>,
    playlist_dir: Option<PathBuf>,
    #[serde(default)]
    output: OutputConfig,
    sonos: Option<Vec<IpAddr>>,
    #[serde(default)]
    musicbrainz: musicbrainz::Config,
}

fn default_bind() -> SocketAddr {
    SocketAddr::from(([127, 0, 0, 1], 6600))
}

// Speakers fetch tracks over the LAN, so unlike MPD this listens on all interfaces.
fn default_http_bind() -> SocketAddr {
    SocketAddr::from(([0, 0, 0, 0], 6680))
}

async fn bind_media(addr: SocketAddr) -> io::Result<(TcpListener, Arc<Media>)> {
    let listener = TcpListener::bind(addr).await?;
    let media = Media::new(listener.local_addr()?.port())?;
    Ok((listener, Arc::new(media)))
}

fn expand_home(path: &Path) -> Result<PathBuf> {
    if path.as_os_str().as_encoded_bytes().starts_with(b"~/") {
        let home = env::var_os("HOME").context("HOME is required to expand ~/")?;
        return Ok(PathBuf::from(home).join(path.strip_prefix("~")?));
    }
    Ok(path.to_owned())
}

#[tokio::main]
async fn main() -> Result<()> {
    // Decoder and tag crates warn on every slightly malformed file; like MPD,
    // only our own messages are shown unless RUST_LOG asks for more.
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "error,mcatd=info,mcat_core=info".into()),
        )
        .init();
    let args = Args::parse();
    tracing::info!("music-cat {}", mcat_version::LONG);
    let dirs =
        ProjectDirs::from("", "", "music-cat").context("cannot locate project directories")?;
    let config_path = std::path::absolute(
        args.config
            .unwrap_or_else(|| dirs.config_dir().join("config.toml")),
    )?;
    let contents = fs::read_to_string(&config_path)
        .with_context(|| format!("reading {}", config_path.display()))?;
    let config: Config =
        toml::from_str(&contents).with_context(|| format!("parsing {}", config_path.display()))?;
    let musicbrainz = musicbrainz::Client::new(&config.musicbrainz)
        .context("invalid [musicbrainz] configuration")?;
    let music_dir = expand_home(&config.music_dir)?;
    let db_path = config
        .db_path
        .unwrap_or_else(|| dirs.data_dir().join("library.db"));
    let playlist_dir = config
        .playlist_dir
        .as_deref()
        .map(expand_home)
        .transpose()?
        .unwrap_or_else(|| dirs.data_dir().join("playlists"));
    let listener = TcpListener::bind(config.bind)
        .await
        .with_context(|| format!("binding {}", config.bind))?;
    tracing::info!(address = %listener.local_addr()?, "MPD server listening");
    let library = Library::open(&db_path, &music_dir)
        .with_context(|| format!("opening {}", db_path.display()))?;
    // MPD keeps working without the HTTP server, only speakers are lost.
    let media = bind_media(config.http_bind)
        .await
        .inspect(|(listener, _)| tracing::info!(address = ?listener.local_addr(), "HTTP server listening"))
        .inspect_err(|error| tracing::error!(%error, address = %config.http_bind, "cannot start HTTP server"))
        .ok();
    mcatd::serve_with_paths(
        listener,
        library,
        ServerPaths {
            db_path,
            music_dir,
            playlist_dir,
            config_path: Some(config_path),
            musicbrainz: Some(musicbrainz),
        },
        None,
        OutputsConfig::with_sonos(config.output, config.sonos),
        media,
    )
    .await?;
    Ok(())
}
