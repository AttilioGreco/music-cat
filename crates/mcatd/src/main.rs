#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

use std::{
    fs, io,
    net::{IpAddr, SocketAddr},
    path::{Path, PathBuf},
    process::ExitCode,
    sync::Arc,
};

use anyhow::{Context, Result};
use clap::{Parser, Subcommand};
use directories::{BaseDirs, ProjectDirs, UserDirs};
use mcat_core::Library;
use mcatd::{Media, OutputConfig, OutputsConfig, ServerPaths, metadata, musicbrainz};
use serde::Deserialize;
use tokio::net::TcpListener;

mod service;

#[derive(Parser)]
#[command(version = mcat_version::LONG)]
struct Args {
    #[arg(long)]
    config: Option<PathBuf>,
    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Subcommand)]
enum Command {
    /// Manage the per-user daemon service
    Service {
        #[command(subcommand)]
        action: service::Action,
    },
}

#[derive(Deserialize)]
struct Config {
    music_dir: Option<PathBuf>,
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
    metadata: metadata::Config,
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

fn home_dir() -> Result<PathBuf> {
    let dirs = BaseDirs::new().context("cannot locate the home directory")?;
    Ok(dirs.home_dir().to_owned())
}

fn default_music_dir(
    audio: Option<&Path>,
    home: impl FnOnce() -> Result<PathBuf>,
) -> Result<PathBuf> {
    match audio {
        Some(path) => Ok(path.to_owned()),
        None => Ok(home()?.join("Music")),
    }
}

fn expand_home(path: &Path, home: impl FnOnce() -> Result<PathBuf>) -> Result<PathBuf> {
    let bytes = path.as_os_str().as_encoded_bytes();
    if bytes.starts_with(b"~/") || (cfg!(windows) && bytes.starts_with(b"~\\")) {
        return Ok(home()?.join(path.strip_prefix("~")?));
    }
    Ok(path.to_owned())
}

fn parse_config(path: &Path, explicit: bool, contents: io::Result<String>) -> Result<Config> {
    let contents = match contents {
        Err(error) if !explicit && error.kind() == io::ErrorKind::NotFound => String::new(),
        contents => contents.with_context(|| format!("reading {}", path.display()))?,
    };
    toml::from_str(&contents).with_context(|| format!("parsing {}", path.display()))
}

#[cfg(windows)]
fn log_file(dirs: &ProjectDirs) -> std::sync::Mutex<Box<dyn io::Write + Send>> {
    let dir = dirs.data_local_dir();
    let file = fs::create_dir_all(dir).and_then(|()| fs::File::create(dir.join("mcatd.log")));
    std::sync::Mutex::new(match file {
        Ok(file) => Box::new(file),
        Err(_) => Box::new(io::sink()),
    })
}

fn main() -> Result<ExitCode> {
    #[cfg(windows)]
    if std::env::args_os().nth(1).is_some() {
        service::attach_parent_console();
    }
    let args = Args::parse();
    if let Some(Command::Service { action }) = args.command {
        return Ok(ExitCode::from(service::run(action)));
    }

    let dirs =
        ProjectDirs::from("", "", "music-cat").context("cannot locate project directories")?;
    // Decoder and tag crates warn on every slightly malformed file; like MPD,
    // only our own messages are shown unless RUST_LOG asks for more.
    let fmt = tracing_subscriber::fmt().with_env_filter(
        tracing_subscriber::EnvFilter::try_from_default_env()
            .unwrap_or_else(|_| "error,mcatd=info,mcat_core=info".into()),
    );
    #[cfg(not(windows))]
    fmt.init();
    #[cfg(windows)]
    let log_to_file = !service::has_stderr();
    #[cfg(windows)]
    if log_to_file {
        fmt.with_ansi(false).with_writer(log_file(&dirs)).init();
    } else {
        fmt.with_writer(io::stderr).init();
    }
    let result = run(args.config, dirs);
    #[cfg(windows)]
    if log_to_file && let Err(error) = &result {
        tracing::error!("{error:#}");
    }
    result.map(|()| ExitCode::SUCCESS)
}

#[tokio::main]
async fn run(config_arg: Option<PathBuf>, dirs: ProjectDirs) -> Result<()> {
    tracing::info!("music-cat {}", mcat_version::LONG);
    let explicit = config_arg.is_some();
    let config_path =
        std::path::absolute(config_arg.unwrap_or_else(|| dirs.config_dir().join("config.toml")))?;
    let config = parse_config(&config_path, explicit, fs::read_to_string(&config_path))?;
    let backend: Box<dyn metadata::Backend> = match config.metadata.backend {
        metadata::BackendName::MusicBrainz => Box::new(
            musicbrainz::Client::new(&config.musicbrainz)
                .context("invalid [musicbrainz] configuration")?,
        ),
    };
    let music_dir = match config.music_dir {
        Some(path) => expand_home(&path, home_dir)?,
        None => {
            let dirs = UserDirs::new();
            default_music_dir(dirs.as_ref().and_then(UserDirs::audio_dir), home_dir)?
        }
    };
    tracing::info!(path = %music_dir.display(), "Using music folder");
    let db_path = config
        .db_path
        .unwrap_or_else(|| dirs.data_dir().join("library.db"));
    let playlist_dir = config
        .playlist_dir
        .as_deref()
        .map(|path| expand_home(path, home_dir))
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
            metadata: backend,
        },
        None,
        OutputsConfig::with_sonos(config.output, config.sonos),
        media,
    )
    .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn metadata_backend_config_defaults_to_musicbrainz_and_rejects_unknown_names() -> Result<()> {
        let path = Path::new("config.toml");
        for contents in ["", "[metadata]", "[metadata]\nbackend = 'musicbrainz'"] {
            let config = parse_config(path, true, Ok(contents.into()))?;
            assert_eq!(config.metadata.backend, metadata::BackendName::MusicBrainz);
        }
        assert!(parse_config(path, true, Ok("[metadata]\nbackend = 'unknown'".into())).is_err());
        Ok(())
    }

    #[test]
    fn default_config_is_used_only_when_the_default_file_is_missing() -> Result<()> {
        let path = Path::new("config.toml");
        let missing = || Err(io::ErrorKind::NotFound.into());
        let config = parse_config(path, false, missing())?;
        assert!(config.music_dir.is_none());
        assert_eq!(config.bind, default_bind());
        assert_eq!(config.http_bind, default_http_bind());
        assert!(parse_config(path, true, missing()).is_err());
        assert!(parse_config(path, false, Err(io::ErrorKind::PermissionDenied.into())).is_err());
        assert!(
            parse_config(path, false, Ok("output = \"null\"".into()))?
                .music_dir
                .is_none()
        );
        Ok(())
    }

    #[test]
    fn default_music_folder_prefers_the_user_audio_folder() -> Result<()> {
        let home = Path::new("home");
        let audio = home.join("My Music");
        assert_eq!(default_music_dir(Some(&audio), || unreachable!())?, audio);
        assert_eq!(
            default_music_dir(None, || Ok(home.into()))?,
            home.join("Music")
        );
        Ok(())
    }

    #[test]
    fn expands_only_home_relative_paths() -> Result<()> {
        let home = Path::new("home");
        assert_eq!(
            expand_home(Path::new("~/My Music"), || Ok(home.into()))?,
            home.join("My Music")
        );
        for path in ["~", "~someone/Music", "relative/path"] {
            assert_eq!(
                expand_home(Path::new(path), || unreachable!())?,
                Path::new(path)
            );
        }
        let backslash = Path::new(r"~\My Music");
        let expanded = expand_home(backslash, || Ok(home.into()))?;
        if cfg!(windows) {
            assert_eq!(expanded, home.join("My Music"));
        } else {
            assert_eq!(expanded, backslash);
        }
        Ok(())
    }
}
