use std::{
    borrow::Cow,
    collections::{BTreeSet, HashSet},
    fmt::Write as _,
    future::poll_fn,
    io,
    net::IpAddr,
    panic,
    path::PathBuf,
    str::FromStr,
    sync::{Arc, LazyLock, Mutex},
    task::{Poll, Waker},
    time::{Duration, Instant, SystemTime},
};

use mcat_core::{Library, Tag, Track};
use notify::{Event, RecursiveMode, Watcher};
use serde::Deserialize;
use tokio::{
    io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader, Lines},
    net::TcpListener,
    sync::{
        broadcast::{self, error::TryRecvError},
        mpsc, watch,
    },
    time::{Instant as TokioInstant, MissedTickBehavior, interval_at, sleep_until, timeout_at},
};

use crate::{
    http::{self, Media},
    local::{CallbackGuard, LocalOutput, PlaybackSync},
    metadata::Backend,
    output::{NullOutput, Output, OutputEvent},
    player::Player,
    sonos,
};

#[path = "art.rs"]
mod art;
#[path = "dupes.rs"]
mod dupes;
#[path = "editions.rs"]
mod editions;
#[path = "playlists.rs"]
mod playlists;
#[path = "tag_queue.rs"]
mod tag_queue;
#[path = "tag_queue_commands.rs"]
mod tag_queue_commands;
#[path = "tagger.rs"]
mod tagger;

const MANY: usize = usize::MAX;
/// How long the music folder must stay quiet before an automatic scan.
const SCAN_QUIET: Duration = Duration::from_secs(5);
/// Minimum time between automatic scans, and the longest a steady copy can postpone one.
const SCAN_GAP: Duration = Duration::from_secs(30);
const COMMANDS: &[(&str, usize, usize)] = &[
    ("add", 1, 1),
    ("addid", 1, 2),
    ("albumart", 2, 2),
    ("binarylimit", 1, 1),
    ("channels", 0, 0),
    ("clear", 0, 0),
    ("close", 0, 0),
    ("commands", 0, 0),
    ("config", 0, 0),
    ("consume", 1, 1),
    ("count", 0, MANY),
    ("crossfade", 1, 1),
    ("currentsong", 0, 0),
    ("decoders", 0, 0),
    ("delete", 1, 1),
    ("deleteid", 1, 1),
    ("disableoutput", 1, 1),
    ("enableoutput", 1, 1),
    ("find", 1, MANY),
    ("findadd", 1, MANY),
    ("getvol", 0, 0),
    ("idle", 0, MANY),
    ("list", 1, MANY),
    ("listall", 0, 1),
    ("listallinfo", 0, 1),
    ("listplaylist", 1, 2),
    ("listplaylistinfo", 1, 2),
    ("listplaylists", 0, 0),
    ("load", 1, 3),
    ("lsinfo", 0, 1),
    ("mcat_discover", 0, 0),
    ("mcat_dupes", 0, 0),
    ("mcat_dupes_cancel", 0, 0),
    ("mcat_dupes_scan", 0, 0),
    ("mcat_dupes_songs", 2, 2),
    ("mcat_dupes_trash", 3, 3),
    ("mcat_dupes_trash_all", 2, MANY),
    ("mcat_editions", 0, 0),
    ("mcat_editions_cancel", 0, 0),
    ("mcat_editions_scan", 0, 0),
    ("mcat_editions_songs", 3, 3),
    ("mcat_editions_trash", 4, MANY),
    ("mcat_tag", 0, 1),
    ("mcat_tag_apply", 2, 2),
    ("mcat_tag_cancel", 1, 1),
    ("mcat_tag_changes", 0, 1),
    ("mcat_tag_jobs", 0, 3),
    ("mcat_tag_jobs_resume", 1, 1),
    ("mcat_tag_jobs_retry", 1, 1),
    ("mcat_tag_jobs_stop", 1, 1),
    ("mcat_tag_queue", 3, MANY),
    ("mcat_tag_queue_all", 0, 1),
    ("mcat_tag_queue_folders", 1, MANY),
    ("mcat_tag_search", 1, 9),
    ("mcat_tag_tracks", 2, 2),
    ("mcat_tag_undo", 1, 1),
    ("mcat_tag_undo_batch", 1, 1),
    ("mcat_version", 0, 0),
    ("move", 2, 2),
    ("moveid", 2, 2),
    ("next", 0, 0),
    ("noidle", 0, 0),
    ("notcommands", 0, 0),
    ("outputs", 0, 0),
    ("password", 1, 1),
    ("pause", 0, 1),
    ("ping", 0, 0),
    ("play", 0, 1),
    ("playid", 0, 1),
    ("plchanges", 1, 1),
    ("plchangesposid", 1, 1),
    ("playlistadd", 2, 3),
    ("playlistclear", 1, 1),
    ("playlistdelete", 2, 2),
    ("playlistfind", 1, MANY),
    ("playlistid", 0, 1),
    ("playlistinfo", 0, 1),
    ("playlistmove", 3, 3),
    ("playlistsearch", 1, MANY),
    ("previous", 0, 0),
    ("random", 1, 1),
    ("readmessages", 0, 0),
    ("readpicture", 2, 2),
    ("rename", 2, 2),
    ("repeat", 1, 1),
    ("replay_gain_status", 0, 0),
    ("rescan", 0, 1),
    ("rm", 1, 1),
    ("save", 1, 2),
    ("search", 1, MANY),
    ("searchadd", 1, MANY),
    ("seek", 2, 2),
    ("seekcur", 1, 1),
    ("seekid", 2, 2),
    ("setvol", 1, 1),
    ("shuffle", 0, 1),
    ("single", 1, 1),
    ("stats", 0, 0),
    ("status", 0, 0),
    ("stop", 0, 0),
    ("tagtypes", 0, MANY),
    ("toggleoutput", 1, 1),
    ("update", 0, 1),
    ("urlhandlers", 0, 0),
    ("volume", 1, 1),
];
const TAGS: &[(Tag, &str)] = &[
    (Tag::Artist, "Artist"),
    (Tag::AlbumArtist, "AlbumArtist"),
    (Tag::Title, "Title"),
    (Tag::Album, "Album"),
    (Tag::Track, "Track"),
    (Tag::Disc, "Disc"),
    (Tag::Date, "Date"),
    (Tag::Genre, "Genre"),
];
const SUBSYSTEMS: [&str; 8] = [
    "database",
    "update",
    "playlist",
    "stored_playlist",
    "player",
    "mixer",
    "options",
    "output",
];

struct State {
    library: Library,
    player: Player,
    outputs: Vec<OutputSlot>,
    output_waker: Option<Waker>,
    active_output: Option<usize>,
    last_scan: Option<SystemTime>,
    scanning: bool,
    pending_scan: Option<bool>,
    tag_change: Option<i64>,
    tag_recovery_pending: bool,
}

struct OutputSlot {
    name: String,
    plugin: String,
    sonos_ip: Option<IpAddr>,
    inactive: Option<Box<dyn Output>>,
    events: mpsc::UnboundedReceiver<OutputEvent>,
}

struct SonosDiscovery {
    addresses: Option<Vec<IpAddr>>,
    media: Arc<Media>,
    pending: Mutex<Option<watch::Receiver<()>>>,
    #[cfg(test)]
    probe: Option<TestProbe>,
}

#[cfg(test)]
type TestProbe = Box<dyn Fn() -> Vec<sonos::Speaker> + Send + Sync>;

pub(crate) struct Server {
    state: Mutex<State>,
    dupes: Mutex<Option<dupes::Search>>,
    editions: Mutex<editions::Search>,
    tag_search: Mutex<Option<tagger::Search>>,
    tag_queue: tag_queue::Queue,
    // Extension events must not wake bare idle, even if the standard event queue lags.
    dupes_events: watch::Sender<()>,
    tag_events: watch::Sender<()>,
    metadata: Box<dyn Backend>,
    transitions: Arc<Mutex<()>>,
    local: Option<Arc<PlaybackSync>>,
    sonos: Option<SonosDiscovery>,
    events: broadcast::Sender<&'static str>,
    db_path: PathBuf,
    music_dir: PathBuf,
    config_path: Option<PathBuf>,
    playlists: playlists::Store,
    started: Instant,
}

#[derive(Debug)]
pub(crate) struct Error(u8, &'static str);

pub(crate) type Result<T> = std::result::Result<T, Error>;

impl Error {
    pub(crate) const UNKNOWN: Self = Self(5, "unknown command");
    pub(crate) const NOT_PLAYING: Self = Self(55, "Not playing");
    pub(crate) const NO_OUTPUT: Self = Self(52, "No audio output enabled");
    pub(crate) const MISSING_SONG: Self = Self(50, "no such song");

    pub(crate) fn arg(message: &'static str) -> Self {
        Self(2, message)
    }

    fn ack(self, out: &mut Vec<u8>, index: usize, command: &str) {
        use io::Write as _;
        let _ = writeln!(out, "ACK [{}@{index}] {{{command}}} {}", self.0, self.1);
    }
}

impl From<mcat_core::Error> for Error {
    fn from(error: mcat_core::Error) -> Self {
        if matches!(error, mcat_core::Error::UnknownTag(_)) {
            return Self::arg("unknown tag");
        }
        tracing::error!(%error, "MPD library command failed");
        Self(52, "library operation failed")
    }
}

impl From<anyhow::Error> for Error {
    fn from(error: anyhow::Error) -> Self {
        tracing::error!(%error, "MPD output command failed");
        Self(52, "output operation failed")
    }
}

#[derive(Default, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum OutputConfig {
    #[default]
    Local,
    Null,
}

pub struct OutputsConfig {
    local: OutputConfig,
    sonos: Option<Vec<IpAddr>>,
    #[cfg(test)]
    probe: Option<TestProbe>,
}

impl OutputsConfig {
    pub fn with_sonos(local: OutputConfig, addresses: Option<Vec<IpAddr>>) -> Self {
        Self {
            local,
            sonos: addresses,
            #[cfg(test)]
            probe: None,
        }
    }
}

impl From<OutputConfig> for OutputsConfig {
    fn from(local: OutputConfig) -> Self {
        Self::with_sonos(local, Some(Vec::new()))
    }
}

impl Server {
    pub(crate) fn track(&self, id: i64) -> Option<Track> {
        self.state.lock().unwrap().library.track(id).ok().flatten()
    }
}

pub struct ServerPaths {
    pub db_path: PathBuf,
    pub music_dir: PathBuf,
    pub playlist_dir: PathBuf,
    pub config_path: Option<PathBuf>,
    pub metadata: Box<dyn Backend>,
}

pub async fn serve_with_paths(
    listener: TcpListener,
    library: Library,
    paths: ServerPaths,
    last_scan: Option<SystemTime>,
    output_config: impl Into<OutputsConfig>,
    media: Option<(TcpListener, Arc<Media>)>,
) -> io::Result<()> {
    let server = create_server(
        library,
        paths,
        last_scan,
        output_config.into(),
        media.as_ref().map(|(_, media)| media),
    )?;
    server.discover_sonos().await;
    if server
        .sonos
        .as_ref()
        .is_some_and(|sonos| sonos.addresses.is_none())
    {
        server.start_periodic_discovery();
    }
    let _http = media.map(|(listener, media)| {
        http::spawn(
            listener,
            media,
            Arc::clone(&server),
            server.music_dir.clone(),
        )
    });
    if last_scan.is_none() {
        server.start_scan(false);
    }
    let _tag_worker = server.start_tag_worker()?;
    let mut watcher = tokio::task::JoinSet::new();
    let watch_server = Arc::clone(&server);
    watcher.spawn(async move {
        if let Err(error) = watch_server.watch_music(SCAN_QUIET, SCAN_GAP).await {
            tracing::warn!(path = %watch_server.music_dir.display(), %error, "Cannot watch music library");
        }
    });
    let weak = Arc::downgrade(&server);
    tokio::spawn(poll_fn(move |cx| {
        let Some(server) = weak.upgrade() else {
            return Poll::Ready(());
        };
        let _transition = server.transitions.lock().unwrap();
        let mut state = server.state.lock().unwrap();
        state.output_waker = Some(cx.waker().clone());
        let active = state.active_output;
        for (id, slot) in state.outputs.iter_mut().enumerate() {
            if let Poll::Ready(Some(event)) = slot.events.poll_recv(cx) {
                if active == Some(id) {
                    state.player.output_event(event, &server.events);
                    cx.waker().wake_by_ref();
                    return Poll::Pending;
                }
                cx.waker().wake_by_ref();
            }
        }
        Poll::Pending
    }));
    loop {
        let (socket, peer) = listener.accept().await?;
        let server = Arc::clone(&server);
        let events = server.events.subscribe();
        let local = matches!(
            (socket.peer_addr(), socket.local_addr()),
            (Ok(peer), Ok(own)) if is_local(peer.ip(), own.ip())
        );
        tokio::spawn(async move {
            let (read, write) = socket.into_split();
            if let Err(error) = connection(read, write, &server, events, local).await {
                tracing::debug!(%peer, %error, "MPD connection closed");
            }
        });
    }
}

fn create_server(
    mut library: Library,
    paths: ServerPaths,
    last_scan: Option<SystemTime>,
    output_config: OutputsConfig,
    media: Option<&Arc<Media>>,
) -> io::Result<Arc<Server>> {
    let ServerPaths {
        db_path,
        music_dir,
        playlist_dir,
        config_path,
        metadata,
    } = paths;
    let tag_recovery_pending = tag_queue::recover(&mut library).is_err();
    let music_dir = std::path::absolute(music_dir)?;
    let playlists = playlists::Store::new(playlist_dir)?;
    let (events, _) = broadcast::channel(64);
    let (output_tx, output_events) = mpsc::unbounded_channel();
    let local_output = match output_config.local {
        OutputConfig::Local => match LocalOutput::new(music_dir.clone(), output_tx.clone()) {
            Ok(output) => Some(output),
            Err(error) => {
                tracing::error!(error = %format_args!("{error:#}"), "Cannot open local audio output, using null output");
                None
            }
        },
        OutputConfig::Null => None,
    };
    let local = local_output.as_ref().map(LocalOutput::playback_sync);
    let transitions = local
        .as_ref()
        .map_or_else(|| Arc::new(Mutex::new(())), |local| local.transitions());
    let output: Box<dyn Output> = match local_output {
        Some(output) => Box::new(output),
        None => Box::new(NullOutput::new(output_tx, Arc::clone(&transitions))),
    };
    let outputs = vec![OutputSlot {
        name: output.name().to_owned(),
        plugin: output.name().to_owned(),
        sonos_ip: None,
        inactive: None,
        events: output_events,
    }];
    let sonos = match (media, output_config.sonos) {
        (_, Some(addresses)) if addresses.is_empty() => None,
        (Some(media), addresses) => Some(SonosDiscovery {
            addresses,
            media: Arc::clone(media),
            pending: Mutex::default(),
            #[cfg(test)]
            probe: output_config.probe,
        }),
        (None, _) => {
            tracing::warn!("Sonos outputs require the HTTP media server");
            None
        }
    };
    Ok(Arc::new(Server {
        state: Mutex::new(State {
            library,
            player: Player::new(output),
            outputs,
            output_waker: None,
            active_output: Some(0),
            last_scan,
            scanning: false,
            pending_scan: None,
            tag_change: None,
            tag_recovery_pending,
        }),
        dupes: Mutex::default(),
        editions: Mutex::default(),
        tag_search: Mutex::default(),
        tag_queue: tag_queue::Queue::default(),
        dupes_events: watch::Sender::new(()),
        tag_events: watch::Sender::new(()),
        metadata,
        transitions,
        local,
        sonos,
        events,
        db_path,
        music_dir,
        config_path,
        playlists,
        started: Instant::now(),
    }))
}

/// The MPD port has no authentication. These commands are reserved to
/// clients on this machine.
fn local_only(command: &str) -> bool {
    matches!(
        command,
        "config"
            | "mcat_dupes_trash"
            | "mcat_dupes_trash_all"
            | "mcat_editions_trash"
            | "mcat_tag"
            | "mcat_tag_apply"
            | "mcat_tag_cancel"
            | "mcat_tag_changes"
            | "mcat_tag_jobs"
            | "mcat_tag_jobs_resume"
            | "mcat_tag_jobs_retry"
            | "mcat_tag_jobs_stop"
            | "mcat_tag_queue"
            | "mcat_tag_queue_all"
            | "mcat_tag_queue_folders"
            | "mcat_tag_search"
            | "mcat_tag_tracks"
            | "mcat_tag_undo"
            | "mcat_tag_undo_batch"
            | "mcat_version"
    )
}

fn is_local(peer: IpAddr, own: IpAddr) -> bool {
    let peer = peer.to_canonical();
    peer.is_loopback() || peer == own.to_canonical()
}

/// A browser can be made to POST MPD commands to this port. Like MPD, hang up
/// on the request line so the body is never run.
fn is_http_request(command: &str, args: &str) -> bool {
    command.bytes().all(|byte| byte.is_ascii_uppercase())
        && args
            .rsplit(' ')
            .next()
            .is_some_and(|version| version.starts_with("HTTP/"))
}

async fn connection(
    read: impl AsyncRead + Unpin,
    mut write: impl AsyncWrite + Unpin,
    server: &Arc<Server>,
    mut events: broadcast::Receiver<&'static str>,
    local: bool,
) -> io::Result<()> {
    let mut lines = BufReader::new(read).lines();
    let mut pending = BTreeSet::new();
    let mut list: Option<(bool, Vec<String>)> = None;
    let mut binary_limit = art::DEFAULT_LIMIT;
    let mut extension_events = [
        server.dupes_events.subscribe(),
        server.tag_events.subscribe(),
    ];
    write.write_all(b"OK MPD 0.24.0\n").await?;

    'connection: while let Some(line) = lines.next_line().await? {
        let (command, args) = split_command(&line);
        if is_http_request(command, args) {
            break;
        }
        let mut out = Vec::new();
        let mut ok = true;
        if let Some((_, commands)) = &mut list
            && !(command == "command_list_end" && args.is_empty())
        {
            commands.push(line);
            continue;
        }
        if let Some((list_ok, commands)) = list.take() {
            for (index, line) in commands.iter().enumerate() {
                let (command, args) = split_command(line);
                let result = match parse_args(command, args) {
                    Ok(args) => {
                        server
                            .dispatch(command, args, local, &mut binary_limit, &mut out)
                            .await
                    }
                    Err(error) => Err(error),
                };
                match result {
                    Ok(false) if list_ok => out.extend_from_slice(b"list_OK\n"),
                    Ok(false) => {}
                    Ok(true) => {
                        write.write_all(&out).await?;
                        break 'connection;
                    }
                    Err(error) => {
                        error.ack(&mut out, index, command);
                        ok = false;
                        break;
                    }
                }
            }
        } else if matches!(command, "command_list_begin" | "command_list_ok_begin") {
            if args.is_empty() {
                list = Some((command == "command_list_ok_begin", Vec::new()));
                continue;
            }
            Error::arg("wrong number of arguments").ack(&mut out, 0, command);
            ok = false;
        } else {
            match parse_args(command, args) {
                Ok(args) if command == "idle" => {
                    if !idle(
                        &args,
                        &mut lines,
                        &mut events,
                        &mut extension_events,
                        &mut pending,
                        &mut out,
                        local,
                    )
                    .await?
                    {
                        break;
                    }
                    write.write_all(&out).await?;
                    continue;
                }
                Ok(_) if command == "noidle" => continue,
                Ok(args) => match server
                    .dispatch(command, args, local, &mut binary_limit, &mut out)
                    .await
                {
                    Ok(true) => break,
                    Ok(false) => {}
                    Err(error) => {
                        error.ack(&mut out, 0, command);
                        ok = false;
                    }
                },
                Err(error) => {
                    error.ack(&mut out, 0, command);
                    ok = false;
                }
            }
        }
        if ok {
            out.extend_from_slice(b"OK\n");
        }
        write.write_all(&out).await?;
    }
    Ok(())
}

async fn idle(
    args: &[String],
    lines: &mut Lines<BufReader<impl AsyncRead + Unpin>>,
    events: &mut broadcast::Receiver<&'static str>,
    extension_events: &mut [watch::Receiver<()>; 2],
    pending: &mut BTreeSet<&'static str>,
    out: &mut Vec<u8>,
    local: bool,
) -> io::Result<bool> {
    use io::Write as _;
    let requested = |name: &str| args.is_empty() || args.iter().any(|arg| arg == name);
    let [dupes_events, tag_events] = extension_events;
    let wants_dupes = args.iter().any(|arg| arg == dupes::SUBSYSTEM);
    let wants_tag = local && args.iter().any(|arg| arg == tagger::SUBSYSTEM);
    loop {
        loop {
            match events.try_recv() {
                Ok(name) => {
                    pending.insert(name);
                }
                Err(TryRecvError::Lagged(_)) => pending.extend(SUBSYSTEMS),
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Closed) => return Ok(false),
            }
        }
        for (name, wanted, receiver) in [
            (dupes::SUBSYSTEM, wants_dupes, &mut *dupes_events),
            (tagger::SUBSYSTEM, wants_tag, &mut *tag_events),
        ] {
            if wanted && receiver.has_changed().unwrap_or(false) {
                drop(receiver.borrow_and_update());
                pending.insert(name);
            }
        }
        if pending.iter().copied().any(requested) {
            pending.retain(|name| {
                if requested(name) {
                    let _ = writeln!(out, "changed: {name}");
                    return false;
                }
                true
            });
            out.extend_from_slice(b"OK\n");
            return Ok(true);
        }
        tokio::select! {
            biased;
            line = lines.next_line() => {
                let Some(line) = line? else { return Ok(false) };
                let (command, args) = split_command(&line);
                match (command, args) {
                    ("close", "") => return Ok(false),
                    ("noidle", "") => out.extend_from_slice(b"OK\n"),
                    _ => Error::arg("expected noidle while idling").ack(out, 0, command),
                }
                return Ok(true);
            }
            event = events.recv() => match event {
                Ok(name) => { pending.insert(name); }
                Err(broadcast::error::RecvError::Lagged(_)) => pending.extend(SUBSYSTEMS),
                Err(broadcast::error::RecvError::Closed) => return Ok(false),
            },
            (name, event) = async {
                tokio::select! {
                    event = dupes_events.changed(), if wants_dupes => (dupes::SUBSYSTEM, event),
                    event = tag_events.changed(), if wants_tag => (tagger::SUBSYSTEM, event),
                }
            }, if wants_dupes || wants_tag => {
                if event.is_err() {
                    return Ok(false);
                }
                pending.insert(name);
            }
        }
    }
}

fn split_command(line: &str) -> (&str, &str) {
    let line = line.trim_start_matches([' ', '\t']);
    let (command, args) = line.split_once([' ', '\t']).unwrap_or((line, ""));
    (command, args.trim_matches([' ', '\t']))
}

fn parse_args(command: &str, input: &str) -> Result<Vec<String>> {
    static UNSUPPORTED: LazyLock<Mutex<HashSet<String>>> = LazyLock::new(Mutex::default);

    let Some((_, min, max)) = COMMANDS.iter().find(|&&(name, _, _)| name == command) else {
        let first_seen = UNSUPPORTED.lock().unwrap().insert(command.to_owned());
        if first_seen {
            tracing::info!(command, "unsupported MPD command");
        }
        return Err(Error::UNKNOWN);
    };
    let args = tokenize(input)?;
    if !(*min..=*max).contains(&args.len()) {
        return Err(Error::arg(if command == "mcat_editions_trash" {
            editions::TRASH_USAGE
        } else {
            "wrong number of arguments"
        }));
    }
    Ok(args)
}

fn tokenize(input: &str) -> Result<Vec<String>> {
    let mut args = Vec::new();
    let mut chars = input.chars().peekable();
    while let Some(first) = chars.next() {
        let mut arg = String::new();
        match first {
            ' ' | '\t' => continue,
            '"' => {
                loop {
                    match chars.next() {
                        Some('"') => break,
                        Some('\\') => match chars.next() {
                            Some(escaped @ ('"' | '\\')) => arg.push(escaped),
                            _ => return Err(Error::arg("invalid escape")),
                        },
                        Some(ch) => arg.push(ch),
                        None => return Err(Error::arg("unterminated quoted argument")),
                    }
                }
                if chars.peek().is_some_and(|ch| !matches!(ch, ' ' | '\t')) {
                    return Err(Error::arg("expected an argument separator"));
                }
            }
            ch => {
                arg.push(ch);
                while let Some(&ch) = chars.peek().filter(|ch| !matches!(ch, ' ' | '\t')) {
                    chars.next();
                    arg.push(ch);
                }
            }
        }
        args.push(arg);
    }
    Ok(args)
}

pub(crate) fn number<T: FromStr>(arg: &str) -> Result<T> {
    arg.parse().map_err(|_| Error::arg("invalid number"))
}

impl Server {
    async fn discover_sonos(self: &Arc<Self>) {
        let Some(sonos) = &self.sonos else {
            return;
        };
        let mut done = {
            let mut pending = sonos.pending.lock().unwrap();
            if let Some(done) = pending.as_ref().filter(|done| done.has_changed().is_ok()) {
                done.clone()
            } else {
                let (finished, done) = watch::channel(());
                *pending = Some(done.clone());
                let server = Arc::clone(self);
                tokio::spawn(async move {
                    server.probe_sonos().await;
                    // Closing the channel releases every caller after the outputs are updated.
                    drop(finished);
                });
                done
            }
        };
        let _ = done.changed().await;
    }

    async fn probe_sonos(&self) {
        let sonos = self.sonos.as_ref().unwrap();
        #[cfg(test)]
        let fake = sonos.probe.as_ref().map(|probe| probe());
        #[cfg(not(test))]
        let fake = None;
        let speakers = match fake {
            Some(speakers) => speakers,
            None => sonos::speakers(sonos.addresses.clone()).await,
        };

        let mut state = self.state.lock().unwrap();
        let previous_count = state.outputs.len();
        for speaker in speakers {
            let ip = speaker.ip();
            // Identity is IP-based. A DHCP address change leaves the old slot listed
            // and adds a new one. Matching UDNs would require retargeting the worker.
            if state.outputs.iter().any(|slot| slot.sonos_ip == Some(ip)) {
                continue;
            }
            let (tx, rx) = mpsc::unbounded_channel();
            let output = sonos::SonosOutput::new(
                speaker,
                Arc::clone(&sonos.media),
                tx,
                Arc::clone(&self.transitions),
            );
            state.outputs.push(OutputSlot {
                name: output.name().to_owned(),
                plugin: "sonos".to_owned(),
                sonos_ip: Some(ip),
                inactive: Some(Box::new(output)),
                events: rx,
            });
        }
        if state.outputs.len() != previous_count {
            if let Some(waker) = state.output_waker.take() {
                waker.wake();
            }
            let _ = self.events.send("output");
        }
    }

    fn start_periodic_discovery(self: &Arc<Self>) {
        let server = Arc::downgrade(self);
        let started = TokioInstant::now();
        tokio::spawn(async move {
            sleep_until(started + Duration::from_secs(5)).await;
            if let Some(server) = server.upgrade() {
                server.discover_sonos().await;
            } else {
                return;
            }

            let period = Duration::from_secs(60);
            let mut ticks = interval_at(started + period, period);
            ticks.set_missed_tick_behavior(MissedTickBehavior::Skip);
            loop {
                ticks.tick().await;
                let Some(server) = server.upgrade() else {
                    break;
                };
                server.discover_sonos().await;
            }
        });
    }

    fn sync_output(&self, state: &mut State) -> Option<CallbackGuard<'_>> {
        let id = state.active_output?;
        let callback = self
            .local
            .as_ref()
            .filter(|_| id == 0)
            .map(|local| local.lock_and_flush());
        while let Ok(event) = state.outputs[id].events.try_recv() {
            state.player.output_event(event, &self.events);
        }
        callback
    }

    async fn dispatch(
        self: &Arc<Self>,
        command: &str,
        args: Vec<String>,
        local: bool,
        binary_limit: &mut usize,
        out: &mut Vec<u8>,
    ) -> Result<bool> {
        if !local && local_only(command) {
            return Err(Error(4, "permission denied"));
        }
        match command {
            "binarylimit" => art::set_limit(binary_limit, &args[0])?,
            "mcat_discover" => self.discover_sonos().await,
            "mcat_dupes" => self.list_dupes(out),
            "mcat_dupes_cancel" => self.cancel_dupes(),
            "mcat_dupes_scan" => self.start_dupes()?,
            "mcat_dupes_songs" => self.list_dupe_songs(&args, out)?,
            "mcat_dupes_trash" => self.trash_dupes(&args)?,
            "mcat_dupes_trash_all" => self.trash_all_dupes(&args)?,
            "mcat_editions" => self.list_editions(out),
            "mcat_editions_cancel" => self.cancel_editions(),
            "mcat_editions_scan" => self.start_editions()?,
            "mcat_editions_songs" => self.list_edition_songs(&args, out)?,
            "mcat_editions_trash" => self.trash_editions(&args)?,
            "mcat_tag" => self.list_tag_search(&args, out)?,
            "mcat_tag_apply" => self.apply_tag_change(&args, out)?,
            "mcat_tag_cancel" => self.cancel_tag_search(&args[0])?,
            "mcat_tag_changes" => self.list_tag_changes(&args, out)?,
            "mcat_tag_jobs" => self.list_tag_jobs(&args, out)?,
            "mcat_tag_jobs_resume" => self.resume_tag_jobs(&args[0]).await?,
            "mcat_tag_jobs_retry" => self.retry_tag_job(&args[0]).await?,
            "mcat_tag_jobs_stop" => self.stop_tag_jobs(&args[0]).await?,
            "mcat_tag_queue" => self.queue_tags(&args, out).await?,
            "mcat_tag_queue_all" => self.queue_all_tags(&args, out).await?,
            "mcat_tag_queue_folders" => self.queue_folder_tags(&args, out).await?,
            "mcat_tag_search" => self.start_tag_search(&args, out)?,
            "mcat_tag_tracks" => self.list_tag_tracks(&args, out)?,
            "mcat_tag_undo" => self.undo_tag_change(&args[0], out)?,
            "mcat_tag_undo_batch" => {
                self.undo_tag_batch(&args[0], out, dupes::trash_path)
                    .await?
            }
            "mcat_version" => self.write_version(out),
            "albumart" | "readpicture" => {
                self.artwork(command, &args, *binary_limit, out).await?;
            }
            "listplaylists" | "listplaylist" | "listplaylistinfo" | "load" | "save" | "rm"
            | "rename" | "playlistadd" | "playlistclear" | "playlistdelete" | "playlistmove" => {
                let server = Arc::clone(self);
                let command = command.to_owned();
                let text = tokio::task::spawn_blocking(move || server.playlist(&command, &args))
                    .await
                    .map_err(|_| Error(52, "playlist operation failed"))??;
                out.extend(text.into_bytes());
            }
            _ => {
                // MPD lists stored playlists in the root `lsinfo`; mpc's
                // `lsplaylists` relies on it.
                let root = command == "lsinfo"
                    && args.first().is_none_or(|uri| uri.is_empty() || uri == "/");
                let mut text = String::new();
                let result = self.command(command, &args, local, &mut text);
                if root && result.is_ok() {
                    let server = Arc::clone(self);
                    text +=
                        &tokio::task::spawn_blocking(move || server.playlist("listplaylists", &[]))
                            .await
                            .ok()
                            .and_then(Result::ok)
                            .unwrap_or_default();
                }
                out.extend(text.into_bytes());
                return result;
            }
        }
        Ok(false)
    }

    fn write_version(&self, out: &mut Vec<u8>) {
        use std::io::Write as _;

        let _ = writeln!(out, "version: {}", editions::tag(mcat_version::VERSION));
        if !mcat_version::COMMIT.is_empty() {
            let _ = writeln!(out, "commit: {}", editions::tag(mcat_version::COMMIT));
        }
        let _ = writeln!(out, "built: {}", editions::tag(mcat_version::BUILT));
        if let Ok(exe) = std::env::current_exe() {
            let _ = writeln!(out, "exe: {}", editions::tag(&exe.to_string_lossy()));
        }
        let _ = writeln!(out, "pid: {}", std::process::id());
        let _ = writeln!(out, "uptime: {}", self.started.elapsed().as_secs());
        if let Some(path) = &self.config_path {
            let _ = writeln!(out, "config: {}", editions::tag(&path.to_string_lossy()));
        }
    }

    fn command(
        self: &Arc<Self>,
        command: &str,
        args: &[String],
        local: bool,
        out: &mut String,
    ) -> Result<bool> {
        let _transition = self.transitions.lock().unwrap();
        let mut state = self.state.lock().unwrap();
        let uri = args.first().map_or("", String::as_str);
        match command {
            "close" => return Ok(true),
            "idle" | "noidle" => {
                return Err(Error::arg("command is not allowed in a command list"));
            }
            "ping" | "password" | "notcommands" | "urlhandlers" | "decoders" | "channels"
            | "readmessages" => {}
            "config" => {
                let directory = self
                    .music_dir
                    .to_str()
                    .filter(|directory| !directory.contains(['\r', '\n']))
                    .ok_or(Error(52, "music directory cannot be represented in MPD"))?;
                let _ = writeln!(out, "music_directory: {directory}");
            }
            "commands" => {
                for &(name, _, _) in COMMANDS {
                    if local || !local_only(name) {
                        let _ = writeln!(out, "command: {name}");
                    }
                }
            }
            "tagtypes" if args.is_empty() => {
                for name in [
                    "Artist",
                    "AlbumArtist",
                    "Album",
                    "Title",
                    "Track",
                    "Disc",
                    "Date",
                    "Genre",
                ] {
                    let _ = writeln!(out, "tagtype: {name}");
                }
            }
            "tagtypes" if matches!(uri, "clear" | "all" | "enable" | "disable") => {}
            "tagtypes" => return Err(Error::arg("unknown tagtypes operation")),
            "outputs" => {
                for (id, slot) in state.outputs.iter().enumerate() {
                    let OutputSlot { name, plugin, .. } = slot;
                    let enabled = u8::from(state.active_output == Some(id));
                    let _ = write!(
                        out,
                        "outputid: {id}\noutputname: {name}\nplugin: {plugin}\noutputenabled: {enabled}\n"
                    );
                }
            }
            "enableoutput" | "disableoutput" | "toggleoutput" => {
                let id = number::<usize>(uri)?;
                if id >= state.outputs.len() {
                    return Err(Error(50, "no such output"));
                }
                let active = state.active_output;
                let next = match command {
                    "disableoutput" if active != Some(id) => active,
                    "disableoutput" => None,
                    "toggleoutput" if active == Some(id) => None,
                    _ => Some(id),
                };
                if active != next {
                    let _callback = self.sync_output(&mut state);
                    // MPD can enable multiple outputs. Ours would play out of sync.
                    let mut output = next.and_then(|id| {
                        let slot = &mut state.outputs[id];
                        while slot.events.try_recv().is_ok() {}
                        slot.inactive.take()
                    });
                    let result = state.player.switch_output(&mut output, &self.events);
                    if let Some(id) = active {
                        state.outputs[id].inactive = output;
                    }
                    state.active_output = next;
                    let _ = self.events.send("output");
                    result?;
                }
            }
            "replay_gain_status" => out.push_str("replay_gain_mode: off\n"),
            "status" => {
                let _callback = self.sync_output(&mut state);
                state.player.status(out);
                if state.scanning {
                    out.push_str("updating_db: 1\n");
                }
            }
            "stats" => {
                let stats = state.library.stats()?;
                let db_update = state
                    .last_scan
                    .and_then(|time| time.duration_since(SystemTime::UNIX_EPOCH).ok())
                    .map_or(0, |time| time.as_secs());
                let _ = write!(
                    out,
                    "artists: {}\nalbums: {}\nsongs: {}\nuptime: {}\nplaytime: 0\ndb_playtime: {}\ndb_update: {db_update}\n",
                    stats.artists,
                    stats.albums,
                    stats.songs,
                    self.started.elapsed().as_secs(),
                    stats.total_duration.as_secs(),
                );
            }
            "update" | "rescan" => {
                out.push_str("updating_db: 1\n");
                drop(state);
                self.start_scan(command == "rescan");
            }
            "add" | "addid" => {
                let track = state.library.track_by_path(uri)?;
                let tracks = match track {
                    Some(track) => vec![track],
                    None if command == "addid" => return Err(Error::MISSING_SONG),
                    None => tracks_under(&state.library, uri)?,
                };
                let pos = args.get(1).map(|arg| number(arg)).transpose()?;
                let _callback = self.sync_output(&mut state);
                let id = state.player.add(tracks, pos, &self.events)?;
                if command == "addid" {
                    let _ = writeln!(out, "Id: {id}");
                }
            }
            "lsinfo" | "listall" | "listallinfo" => browse(&state.library, command, uri, out)?,
            "find" | "search" | "count" | "findadd" | "searchadd" => {
                let search = matches!(command, "search" | "searchadd");
                let add = matches!(command, "findadd" | "searchadd");
                let (args, pos) = match args {
                    [filters @ .., keyword, pos]
                        if add && keyword.eq_ignore_ascii_case("position") =>
                    {
                        if filters.is_empty() {
                            return Err(Error::arg("expected a filter"));
                        }
                        (filters, Some(number(pos)?))
                    }
                    _ => (args, None),
                };
                let filters = filters(args, search)?;
                let tracks = filtered_tracks(&state.library, &filters, search)?;
                if add {
                    if !tracks.is_empty() {
                        let _callback = self.sync_output(&mut state);
                        state.player.add(tracks, pos, &self.events)?;
                    }
                } else if command == "count" {
                    let duration: Duration = tracks.iter().map(|track| track.duration).sum();
                    let _ = write!(
                        out,
                        "songs: {}\nplaytime: {}\n",
                        tracks.len(),
                        duration.as_secs()
                    );
                } else {
                    for track in &tracks {
                        song(out, track);
                    }
                }
            }
            "list" => list_values(&state.library, args, out)?,
            _ => {
                let _callback = self.sync_output(&mut state);
                state.player.command(command, args, out, &self.events)?;
            }
        }
        Ok(false)
    }

    async fn watch_music(self: &Arc<Self>, quiet: Duration, gap: Duration) -> anyhow::Result<()> {
        let music_dir = self.music_dir.clone();
        let (tx, mut changes) = mpsc::unbounded_channel();
        let _watcher = tokio::task::spawn_blocking(move || {
            let mut watcher = notify::recommended_watcher(move |event: notify::Result<Event>| {
                match event {
                    // Scanning opens files, so reacting to access events would never end.
                    Ok(event) if event.kind.is_access() && !event.need_rescan() => return,
                    Ok(_) => {}
                    // One unwatchable folder must not stop the others.
                    Err(error) => tracing::warn!(%error, "Cannot watch part of the music library"),
                }
                let _ = tx.send(());
            })?;
            watcher.watch(&music_dir, RecursiveMode::Recursive)?;
            Ok::<_, notify::Error>(watcher)
        })
        .await??;

        // A copy may have reached a directory before its watch was installed.
        self.start_scan(false);
        let mut earliest = TokioInstant::now();
        while changes.recv().await.is_some() {
            let limit = TokioInstant::now() + gap;
            let mut settled = TokioInstant::now() + quiet;
            loop {
                let due = settled.min(limit).max(earliest);
                // `timeout_at` never expires while changes keep arriving.
                if TokioInstant::now() >= due {
                    break;
                }
                match timeout_at(due, changes.recv()).await {
                    Ok(Some(())) => settled = TokioInstant::now() + quiet,
                    Ok(None) => return Ok(()),
                    Err(_) => break,
                }
            }
            self.start_scan(false);
            earliest = TokioInstant::now() + gap;
        }
        Ok(())
    }

    fn start_scan(self: &Arc<Self>, force: bool) {
        let mut state = self.state.lock().unwrap();
        if state.scanning {
            state.pending_scan = Some(force || state.pending_scan == Some(true));
            return;
        }
        state.scanning = true;
        let _ = self.events.send("update");
        let server = Arc::clone(self);
        tokio::task::spawn_blocking(move || server.scan(force, None));
    }

    fn scan(&self, mut force: bool, mut tag_change: Option<i64>) {
        let (db_path, music_dir) = (&self.db_path, &self.music_dir);
        loop {
            let result = panic::catch_unwind(|| {
                let mut library = Library::open(db_path, music_dir)?;
                if force {
                    library.rescan()
                } else {
                    library.update()
                }
            })
            .unwrap_or_else(|_| Err(io::Error::other("library scan panicked").into()));
            if let Err(error) = &result
                && let Some(id) = tag_change.take()
            {
                tracing::error!(change = id, %error, "Tag change scan failed, retrying");
                self.recover_tag_changes();
                continue;
            }
            let mut state = self.state.lock().unwrap();
            match result {
                Ok(stats) => {
                    state.last_scan = Some(SystemTime::now());
                    if stats.added + stats.updated + stats.removed > 0 {
                        tracing::info!(
                            added = stats.added,
                            updated = stats.updated,
                            removed = stats.removed,
                            "Music library scan complete"
                        );
                        let _ = self.events.send("database");
                    } else {
                        tracing::debug!("Music library scan complete");
                    }
                }
                Err(error) => tracing::error!(%error, "Music library scan failed"),
            }
            let pending = state.pending_scan.take();
            state.scanning = pending.is_some();
            let _ = self.events.send("update");
            let Some(next) = pending else {
                drop(state);
                self.tag_queue.wake();
                return;
            };
            force = next;
            let _ = self.events.send("update");
        }
    }
}

fn tracks_under(library: &Library, path: &str) -> Result<Vec<Track>> {
    let tracks = library.tracks_under(path)?;
    if tracks.is_empty() && !path.trim_end_matches('/').is_empty() {
        return Err(Error(50, "no such directory"));
    }
    Ok(tracks)
}

fn browse(library: &Library, command: &str, path: &str, out: &mut String) -> Result<()> {
    let recursive = command != "lsinfo";
    let (directories, tracks) = if let Some(track) = library.track_by_path(path)? {
        (Vec::new(), vec![track])
    } else if recursive {
        let tracks = tracks_under(library, path)?;
        let mut dirs = BTreeSet::new();
        let offset = path.trim_end_matches('/').len();
        for track in &tracks {
            for (slash, _) in track
                .path
                .match_indices('/')
                .filter(|&(slash, _)| slash > offset || offset == 0)
            {
                dirs.insert(&track.path[..slash]);
            }
        }
        for dir in dirs {
            let _ = writeln!(out, "directory: {dir}");
        }
        (Vec::new(), tracks)
    } else {
        let (dirs, tracks) = library.list_dir(path)?;
        if dirs.is_empty() && tracks.is_empty() && !path.trim_end_matches('/').is_empty() {
            return Err(Error(50, "no such directory"));
        }
        (dirs, tracks)
    };
    for dir in directories {
        let _ = writeln!(out, "directory: {dir}");
    }
    for track in &tracks {
        if command == "listall" {
            let _ = writeln!(out, "file: {}", track.path);
        } else {
            song(out, track);
        }
    }
    Ok(())
}

#[derive(Clone, Copy)]
pub(crate) enum Field {
    Tag(Tag),
    File,
    Any,
}

pub(crate) fn filters(args: &[String], search: bool) -> Result<Vec<(Field, String)>> {
    if let [expression] = args
        && expression.starts_with('(')
    {
        return Err(Error::arg("filter expressions not supported yet"));
    }
    let (pairs, remainder) = args.as_chunks::<2>();
    if !remainder.is_empty() {
        return Err(Error::arg("expected tag/value pairs"));
    }
    pairs
        .iter()
        .map(|[name, value]| {
            let field = match name.to_ascii_lowercase().as_str() {
                "file" => Field::File,
                "any" if search => Field::Any,
                "any" => return Ok(None),
                name => Field::Tag(name.parse()?),
            };
            let value = if search {
                value.to_lowercase()
            } else {
                value.clone()
            };
            Ok(Some((field, value)))
        })
        .filter_map(Result::transpose)
        .collect()
}

fn tag_value(track: &Track, tag: Tag) -> Option<Cow<'_, str>> {
    let value = match tag {
        Tag::Artist => &track.artist,
        Tag::AlbumArtist => &track.album_artist,
        Tag::Title => &track.title,
        Tag::Album => &track.album,
        Tag::Track => return track.track_no.map(|n| Cow::Owned(n.to_string())),
        Tag::Disc => return track.disc_no.map(|n| Cow::Owned(n.to_string())),
        Tag::Date => &track.date,
        Tag::Genre => &track.genre,
    };
    value.as_deref().map(Cow::Borrowed)
}

pub(crate) fn matches_filters(track: &Track, filters: &[(Field, String)], search: bool) -> bool {
    filters.iter().all(|(field, value)| {
        let matches = |candidate: &str| {
            if search {
                candidate.to_lowercase().contains(value)
            } else {
                candidate == value
            }
        };
        match field {
            Field::Tag(tag) => tag_value(track, *tag).is_some_and(|tag| matches(&tag)),
            Field::File => matches(&track.path),
            Field::Any => [&track.artist, &track.album, &track.title]
                .into_iter()
                .flatten()
                .any(|tag| matches(tag)),
        }
    })
}

fn tag_filters(filters: &[(Field, String)]) -> Vec<(Tag, String)> {
    filters
        .iter()
        .filter_map(|(field, value)| match field {
            Field::Tag(tag) => Some((*tag, value.clone())),
            _ => None,
        })
        .collect()
}

fn filtered_tracks(
    library: &Library,
    filters: &[(Field, String)],
    search: bool,
) -> Result<Vec<Track>> {
    let tags = tag_filters(filters);
    let mut tracks = if search {
        library.search(&tags)?
    } else {
        library.find(&tags)?
    };
    if tags.len() != filters.len() {
        tracks.retain(|track| matches_filters(track, filters, search));
    }
    Ok(tracks)
}

fn list_values(library: &Library, args: &[String], out: &mut String) -> Result<()> {
    let tag: Tag = args[0].parse()?;
    let name = TAGS.iter().find(|&&(field, _)| tag == field).unwrap().1;
    let mut args = args[1..].to_vec();
    if let [artist, groups @ ..] = args.as_slice()
        && tag == Tag::Album
        && !artist.starts_with('(')
        && groups.len().is_multiple_of(2)
        && groups
            .iter()
            .step_by(2)
            .all(|arg| arg.eq_ignore_ascii_case("group"))
    {
        args.insert(0, "artist".into());
    }
    let mut i = 0;
    while i + 1 < args.len() {
        if args[i].eq_ignore_ascii_case("group") {
            args.drain(i..i + 2);
        } else {
            i += 2;
        }
    }
    let filters = filters(&args, false)?;
    let tags = tag_filters(&filters);
    if tags.len() == filters.len() {
        for value in library.list_values(tag, &tags)? {
            let _ = writeln!(out, "{name}: {value}");
        }
    } else {
        let tracks = filtered_tracks(library, &filters, false)?;
        let values: BTreeSet<_> = tracks
            .iter()
            .filter_map(|track| tag_value(track, tag))
            .collect();
        for value in values {
            let _ = writeln!(out, "{name}: {value}");
        }
    }
    Ok(())
}

pub(crate) fn song(out: &mut String, track: &Track) {
    let _ = write!(
        out,
        "file: {}\nLast-Modified: {}\n",
        track.path,
        utc_timestamp(track.mtime)
    );
    for &(tag, name) in TAGS {
        if let Some(value) = tag_value(track, tag) {
            let _ = writeln!(out, "{name}: {value}");
        }
    }
    let _ = write!(
        out,
        "Time: {}\nduration: {:.3}\n",
        track.duration.as_secs(),
        track.duration.as_secs_f64(),
    );
}

fn utc_timestamp(timestamp: i64) -> String {
    // A March-based year puts the leap day at the end of the Gregorian cycle.
    let days = timestamp.div_euclid(86_400) + 719_468;
    let era = days.div_euclid(146_097);
    let day_of_era = days.rem_euclid(146_097);
    let year_of_era =
        (day_of_era - day_of_era / 1_460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let month_from_march = (5 * day_of_year + 2) / 153;
    let month = (month_from_march + 2) % 12 + 1;
    let day = day_of_year - (153 * month_from_march + 2) / 5 + 1;
    let year = era * 400 + year_of_era + i64::from(month < 3);
    let secs = timestamp.rem_euclid(86_400);
    let (hour, minute, second) = (secs / 3600, secs / 60 % 60, secs % 60);
    format!("{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}Z")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::io::DuplexStream;

    pub(super) fn connect(server: &Arc<Server>) -> BufReader<DuplexStream> {
        connect_as(server, true)
    }

    pub(super) fn connect_as(server: &Arc<Server>, local: bool) -> BufReader<DuplexStream> {
        let (client, stream) = tokio::io::duplex(4096);
        let (read, write) = tokio::io::split(stream);
        let events = server.events.subscribe();
        let server = Arc::clone(server);
        tokio::spawn(async move { connection(read, write, &server, events, local).await });
        BufReader::new(client)
    }

    pub(super) async fn read_response(client: &mut BufReader<DuplexStream>) -> io::Result<String> {
        let mut response = String::new();
        loop {
            let start = response.len();
            if client.read_line(&mut response).await? == 0 {
                return Err(io::Error::from(io::ErrorKind::UnexpectedEof));
            }
            let line = &response[start..];
            if line == "OK\n" || line.starts_with("ACK ") {
                return Ok(response);
            }
        }
    }

    async fn wait_for(events: &mut broadcast::Receiver<&'static str>, name: &str) {
        while events.recv().await.unwrap() != name {}
    }

    #[tokio::test]
    async fn watcher_follows_the_music_folder_and_spaces_out_scans() -> anyhow::Result<()> {
        const GAP: Duration = Duration::from_millis(400);
        tokio::time::timeout(Duration::from_secs(10), async {
            let temp = tempfile::tempdir()?;
            let music_dir = temp.path().join("music");
            std::fs::create_dir(&music_dir)?;
            let db_path = temp.path().join("library.db");
            let server = create_server(
                Library::open(&db_path, &music_dir)?,
                ServerPaths {
                    db_path,
                    music_dir: music_dir.clone(),
                    playlist_dir: temp.path().join("playlists"),
                    config_path: None,
                    metadata: Box::new(crate::musicbrainz::Client::new(&Default::default())?),
                },
                None,
                OutputConfig::Null.into(),
                None,
            )?;
            let mut events = server.events.subscribe();
            let watching = Arc::clone(&server);
            let watcher =
                tokio::spawn(
                    async move { watching.watch_music(Duration::from_millis(20), GAP).await },
                );
            // The catch-up scan starts and ends before the folder changes.
            wait_for(&mut events, "update").await;
            wait_for(&mut events, "update").await;

            let mut wav = b"RIFF\x2c\0\0\0WAVEfmt \x10\0\0\0\x01\0\x01\0".to_vec();
            wav.extend(8_000_u32.to_le_bytes());
            wav.extend(16_000_u32.to_le_bytes());
            wav.extend(b"\x02\0\x10\0data\x08\0\0\0\0\0\0\0\0\0\0\0");
            let album = music_dir.join("album");
            let started = Instant::now();
            std::fs::create_dir(&album)?;
            std::fs::write(album.join("track.wav"), wav)?;
            wait_for(&mut events, "database").await;
            let tracks = || server.state.lock().unwrap().library.tracks_under("");
            assert_eq!(tracks()?[0].path, "album/track.wav");

            std::fs::remove_dir_all(album)?;
            wait_for(&mut events, "database").await;
            assert!(tracks()?.is_empty());
            assert!(started.elapsed() >= GAP);

            watcher.abort();
            Ok(())
        })
        .await?
    }

    #[tokio::test]
    async fn mcat_discover_appends_outputs_and_wakes_idle() -> anyhow::Result<()> {
        tokio::time::timeout(Duration::from_secs(5), async {
            let temp = tempfile::tempdir()?;
            let db_path = temp.path().join("library.db");
            let library = Library::open(&db_path, temp.path())?;
            let mut config = OutputsConfig::with_sonos(
                OutputConfig::Null,
                Some(vec![[127, 0, 0, 2].into(), [127, 0, 0, 3].into()]),
            );
            let scans = Arc::new(AtomicUsize::new(0));
            let probe_count = Arc::clone(&scans);
            config.probe = Some(Box::new(move || {
                let living_room = || sonos::Speaker::fake([127, 0, 0, 3].into(), "Living room");
                let kitchen = || sonos::Speaker::fake([127, 0, 0, 2].into(), "Kitchen");
                match probe_count.fetch_add(1, Ordering::Relaxed) {
                    0 => vec![living_room()],
                    1 => vec![kitchen(), living_room()],
                    _ => vec![kitchen()],
                }
            }));
            let server = create_server(
                library,
                ServerPaths {
                    db_path,
                    music_dir: temp.path().to_owned(),
                    playlist_dir: temp.path().join("playlists"),
                    config_path: None,
                    metadata: Box::new(crate::musicbrainz::Client::new(&Default::default())?),
                },
                Some(SystemTime::now()),
                config,
                Some(&Arc::new(Media::new(6601)?)),
            )?;
            server.discover_sonos().await;
            let mut client = connect(&server);
            let mut observer = connect(&server);
            for connection in [&mut client, &mut observer] {
                let mut greeting = String::new();
                connection.read_line(&mut greeting).await?;
                assert_eq!(greeting, "OK MPD 0.24.0\n");
            }

            client.write_all(b"commands\noutputs\n").await?;
            assert!(
                read_response(&mut client)
                    .await?
                    .contains("command: mcat_discover\n")
            );
            let initial = read_response(&mut client).await?;
            assert!(initial.starts_with("outputid: 0\n"));
            assert!(initial.contains("outputid: 1\noutputname: Living room\n"));
            assert!(!initial.contains("outputid: 2\n"));

            observer.write_all(b"idle output\n").await?;
            client.write_all(b"mcat_discover\noutputs\n").await?;
            assert_eq!(read_response(&mut client).await?, "OK\n");
            let updated = read_response(&mut client).await?;
            assert_eq!(
                updated,
                format!(
                    "{}outputid: 2\noutputname: Kitchen\nplugin: sonos\noutputenabled: 0\nOK\n",
                    initial.strip_suffix("OK\n").unwrap()
                )
            );
            assert_eq!(read_response(&mut observer).await?, "changed: output\nOK\n");

            tokio::join!(server.discover_sonos(), server.discover_sonos());
            assert_eq!(scans.load(Ordering::Relaxed), 3);
            client.write_all(b"outputs\n").await?;
            assert_eq!(read_response(&mut client).await?, updated);
            observer.write_all(b"idle output\nnoidle\n").await?;
            assert_eq!(read_response(&mut observer).await?, "OK\n");
            Ok(())
        })
        .await?
    }

    #[tokio::test]
    async fn local_commands_are_restricted_and_http_requests_are_dropped() -> anyhow::Result<()> {
        let temp = tempfile::tempdir()?;
        let db_path = temp.path().join("library.db");
        let server = create_server(
            Library::open(&db_path, temp.path())?,
            ServerPaths {
                db_path,
                music_dir: temp.path().to_owned(),
                playlist_dir: temp.path().join("playlists"),
                config_path: Some(PathBuf::from("config\r\nfile.toml")),
                metadata: Box::new(crate::musicbrainz::Client::new(&Default::default())?),
            },
            Some(SystemTime::now()),
            OutputConfig::Null.into(),
            None,
        )?;
        let denied = "ACK [4@0] {mcat_dupes_trash} permission denied\n";
        let denied_all = "ACK [4@0] {mcat_dupes_trash_all} permission denied\n";
        let mut remote = connect_as(&server, false);
        let mut local = connect(&server);
        for client in [&mut remote, &mut local] {
            client.read_line(&mut String::new()).await?;
        }
        remote
            .write_all(b"commands\nconfig\nmcat_dupes_trash 1 0 0\nmcat_dupes_trash_all 1 0:0\nmcat_version\n")
            .await?;
        let commands = read_response(&mut remote).await?;
        assert!(commands.contains("command: mcat_dupes\n"));
        assert!(!commands.contains("command: config\n"));
        assert!(!commands.contains("mcat_dupes_trash"));
        assert!(!commands.contains("mcat_version"));
        assert_eq!(
            read_response(&mut remote).await?,
            "ACK [4@0] {config} permission denied\n"
        );
        assert_eq!(read_response(&mut remote).await?, denied);
        assert_eq!(read_response(&mut remote).await?, denied_all);
        assert_eq!(
            read_response(&mut remote).await?,
            "ACK [4@0] {mcat_version} permission denied\n"
        );
        remote
            .write_all(b"command_list_begin\nmcat_dupes_trash 1 0 0\ncommand_list_end\n")
            .await?;
        assert_eq!(read_response(&mut remote).await?, denied);
        remote
            .write_all(b"command_list_begin\nmcat_dupes_trash_all 1 0:0\ncommand_list_end\n")
            .await?;
        assert_eq!(read_response(&mut remote).await?, denied_all);
        local
            .write_all(b"commands\nconfig\nmcat_dupes_trash 1 0 0\nmcat_version\n")
            .await?;
        let commands = read_response(&mut local).await?;
        assert!(commands.contains("command: mcat_dupes_trash\n"));
        assert!(commands.contains("command: mcat_dupes_trash_all\n"));
        assert!(commands.contains("command: config\n"));
        assert!(commands.contains("command: mcat_version\n"));
        assert_eq!(
            read_response(&mut local).await?,
            format!("music_directory: {}\nOK\n", temp.path().display())
        );
        assert!(!read_response(&mut local).await?.starts_with("ACK [4@"));
        let version = read_response(&mut local).await?;
        assert!(version.starts_with(&format!("version: {}\n", mcat_version::VERSION)));
        assert!(version.contains(&format!("built: {}\n", mcat_version::BUILT)));
        assert!(version.contains(&format!("pid: {}\n", std::process::id())));
        assert!(version.ends_with("config: config  file.toml\nOK\n"));

        let mut browser = connect(&server);
        browser.read_line(&mut String::new()).await?;
        browser.write_all(b"POST / HTTP/1.1\nping\n").await?;
        assert_eq!(browser.read_line(&mut String::new()).await?, 0);
        Ok(())
    }

    #[tokio::test]
    async fn trash_all_protocol_reads_thousands_of_pairs() -> anyhow::Result<()> {
        use std::fmt::Write as _;

        let fixture = super::dupes::tests::Fixture::new(&[("A/one.wav", 16), ("B/one.wav", 16)]);
        let mut client = connect(&fixture.server);
        client.read_line(&mut String::new()).await?;
        let mut command = String::from("mcat_dupes_trash_all 1");
        for group in 0..10_000 {
            write!(command, " {group}:0")?;
        }
        command.push_str(" malformed\nping\n");
        client.write_all(command.as_bytes()).await?;
        assert_eq!(
            read_response(&mut client).await?,
            "ACK [2@0] {mcat_dupes_trash_all} expected duplicate group:keep pair\n"
        );
        assert_eq!(read_response(&mut client).await?, "OK\n");
        Ok(())
    }

    #[test]
    fn local_clients_are_loopback_or_use_the_machine_own_address() {
        let ip = |text: &str| text.parse::<IpAddr>().unwrap();
        for peer in ["127.0.0.1", "127.9.9.9", "::1", "::ffff:127.0.0.1"] {
            assert!(is_local(ip(peer), ip("192.168.1.5")), "{peer}");
        }
        assert!(is_local(ip("192.168.1.5"), ip("192.168.1.5")));
        assert!(is_local(ip("::ffff:192.168.1.5"), ip("192.168.1.5")));
        assert!(!is_local(ip("192.168.1.9"), ip("192.168.1.5")));
        assert!(!is_local(ip("fe80::1"), ip("192.168.1.5")));
    }

    #[test]
    fn recognises_http_request_lines() {
        for line in ["GET / HTTP/1.1", "POST /x?y=1 HTTP/1.0"] {
            let (command, args) = split_command(line);
            assert!(is_http_request(command, args), "{line}");
        }
        for line in [
            "ping",
            "find title \"HTTP/1\"",
            "GET",
            "mcat_dupes_trash 1 0 0",
            "mcat_dupes_trash_all 1 0:0",
        ] {
            let (command, args) = split_command(line);
            assert!(!is_http_request(command, args), "{line}");
        }
    }

    #[test]
    fn tokenizes_mpd_arguments() {
        assert_eq!(
            tokenize(r#"  "two words" "\"" "\\" "" café  "#).unwrap(),
            ["two words", "\"", "\\", "", "café"]
        );
        assert!(tokenize(r#""unterminated"#).is_err());
        assert!(tokenize(r#""joined"word"#).is_err());
    }
}
