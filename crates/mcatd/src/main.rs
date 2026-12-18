use std::{
    env, fs,
    net::SocketAddr,
    path::{Path, PathBuf},
    time::SystemTime,
};

use anyhow::{Context, Result};
use clap::Parser;
use directories::ProjectDirs;
use mcat_core::Library;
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

#[derive(Default, Deserialize)]
#[serde(rename_all = "lowercase")]
enum OutputConfig {
    Local,
    #[default]
    Null,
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
    tracing_subscriber::fmt::init();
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
    if matches!(config.output, OutputConfig::Local) {
        anyhow::bail!("local output is not available yet");
    }
    let music_dir = expand_home(&config.music_dir)?;
    let db_path = config
        .db_path
        .unwrap_or_else(|| dirs.data_dir().join("library.db"));
    let mut library = Library::open(&db_path, &music_dir)
        .with_context(|| format!("opening {}", db_path.display()))?;
    let stats = library
        .update()
        .with_context(|| format!("scanning {}", music_dir.display()))?;
    let last_scan = SystemTime::now();
    tracing::info!(
        added = stats.added,
        updated = stats.updated,
        removed = stats.removed,
        "Music library scan complete"
    );
    let listener = TcpListener::bind(config.bind)
        .await
        .with_context(|| format!("binding {}", config.bind))?;
    tracing::info!(address = %listener.local_addr()?, "MPD server listening");
    mcatd::serve(listener, library, db_path, music_dir, Some(last_scan)).await?;
    Ok(())
}
