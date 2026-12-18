use std::{
    env, fs,
    net::SocketAddr,
    path::{Path, PathBuf},
};

use anyhow::{Context, Result};
use clap::Parser;
use directories::ProjectDirs;
use mcat_core::Library;
use mcatd::OutputConfig;
use serde::Deserialize;
use tokio::net::TcpListener;

#[derive(Parser)]
struct Args {
    #[arg(long)]
    config: Option<PathBuf>,
}

#[derive(Deserialize)]
struct Config {
    music_dir: PathBuf,
    #[serde(default = "default_bind")]
    bind: SocketAddr,
    db_path: Option<PathBuf>,
    #[serde(default)]
    output: OutputConfig,
}

fn default_bind() -> SocketAddr {
    SocketAddr::from(([127, 0, 0, 1], 6600))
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
    let dirs =
        ProjectDirs::from("", "", "music-cat").context("cannot locate project directories")?;
    let config_path = args
        .config
        .unwrap_or_else(|| dirs.config_dir().join("config.toml"));
    let contents = fs::read_to_string(&config_path)
        .with_context(|| format!("reading {}", config_path.display()))?;
    let config: Config =
        toml::from_str(&contents).with_context(|| format!("parsing {}", config_path.display()))?;
    let music_dir = expand_home(&config.music_dir)?;
    let db_path = config
        .db_path
        .unwrap_or_else(|| dirs.data_dir().join("library.db"));
    let listener = TcpListener::bind(config.bind)
        .await
        .with_context(|| format!("binding {}", config.bind))?;
    tracing::info!(address = %listener.local_addr()?, "MPD server listening");
    let library = Library::open(&db_path, &music_dir)
        .with_context(|| format!("opening {}", db_path.display()))?;
    mcatd::serve(listener, library, db_path, music_dir, None, config.output).await?;
    Ok(())
}
