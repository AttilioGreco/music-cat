use std::{
    env,
    fmt::Write as _,
    io,
    net::{Ipv4Addr, SocketAddrV4, TcpStream, ToSocketAddrs},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc::{self, Receiver, Sender},
    },
    thread,
    time::{Duration, Instant},
};

mod cover;
mod library;
mod protocol;

pub use cover::{Cover, SIZE as COVER_PIXELS};
use library::ArtistTag;
pub use library::{
    Album, AlbumKey, Artist, ArtistDetails, PlaylistTrack, QueueSong, SearchResults, Track,
};
use protocol::{
    Connection, Error, Fields, Result, dupe_songs, edition_songs, outputs, quote, tag_search_id,
};
pub use protocol::{
    DupeGroup, DupeSong, DupeState, Edition, EditionGroup, EditionSong, Editions, JobStatus,
    Output, Playback, Song, Status, TagAlbum, TagChange, TagChangeFile, TagProposal, TagQueue,
    TagSearch, TagSong, TagState, TagTracks, TagValues,
};
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum CoverKey {
    Album(AlbumKey),
    Song(String),
}

const TIMEOUT: Duration = Duration::from_secs(2);
const DISCOVERY_TIMEOUT: Duration = Duration::from_secs(5);
const DISCOVER_COMMAND: &str = "mcat_discover";
const DUPES_COMMAND: &str = "mcat_dupes";
const DUPES_TRASH_COMMAND: &str = "mcat_dupes_trash";
const DUPES_TRASH_ALL_COMMAND: &str = "mcat_dupes_trash_all";
const EDITIONS_COMMAND: &str = "mcat_editions";
const EDITIONS_TRASH_COMMAND: &str = "mcat_editions_trash";
const TAG_COMMAND: &str = "mcat_tag";
const TAG_SEARCH_COMMAND: &str = "mcat_tag_search";
const TAG_APPLY_COMMAND: &str = "mcat_tag_apply";
const TAG_CHANGES_COMMAND: &str = "mcat_tag_changes";
const TAG_JOBS_COMMAND: &str = "mcat_tag_jobs";
const TAG_QUEUE_COMMAND: &str = "mcat_tag_queue";
const TAG_QUEUE_ALL_COMMAND: &str = "mcat_tag_queue_all";
// The daemon abandons a stuck cover read after 10 s; waiting less would drop the connection.
const COVER_TIMEOUT: Duration = Duration::from_secs(12);
const IDLE_TIMEOUT: Duration = Duration::from_secs(1);
const FIRST_RETRY: Duration = Duration::from_millis(250);
const MAX_RETRY: Duration = Duration::from_secs(5);
pub(crate) const DEFAULT_ADDRESS: SocketAddrV4 = SocketAddrV4::new(Ipv4Addr::LOCALHOST, 6600);

struct Config {
    host: String,
    port: u16,
}

impl Config {
    fn from_env() -> Self {
        Self {
            host: env::var("MPD_HOST").unwrap_or_else(|_| DEFAULT_ADDRESS.ip().to_string()),
            port: env::var("MPD_PORT")
                .ok()
                .and_then(|port| port.parse().ok())
                .unwrap_or(DEFAULT_ADDRESS.port()),
        }
    }

    fn address(&self) -> String {
        let host = &self.host;
        if host.contains(':') && !host.starts_with('[') {
            format!("[{host}]:{}", self.port)
        } else {
            format!("{host}:{}", self.port)
        }
    }

    fn connect(&self) -> io::Result<Connection> {
        let mut error = io::Error::other("no MPD addresses resolved");
        for addr in (self.host.as_str(), self.port).to_socket_addrs()? {
            match TcpStream::connect_timeout(&addr, TIMEOUT) {
                Ok(stream) => return Connection::new(stream),
                Err(err) => error = err,
            }
        }
        Err(error)
    }
}

pub struct Client {
    requests: Sender<Request>,
    pub events: Receiver<Event>,
    pub address: String,
    running: Arc<AtomicBool>,
}

impl Client {
    pub fn spawn(repaint: impl Fn() + Send + 'static) -> io::Result<Self> {
        let config = Arc::new(Config::from_env());
        let address = config.address();
        let running = Arc::new(AtomicBool::new(true));
        let (requests, inbox) = mpsc::channel();
        let (outbox, events) = mpsc::channel();

        let idle_config = Arc::clone(&config);
        let idle_running = Arc::clone(&running);
        let idle_requests = requests.clone();
        let command_running = Arc::clone(&running);
        thread::Builder::new()
            .name("mpd-command".into())
            .spawn(move || {
                let publish = |event| {
                    if outbox.send(event).is_ok() {
                        repaint();
                    }
                };
                command_loop(&config, &inbox, &command_running, publish);
            })?;
        if let Err(error) = thread::Builder::new()
            .name("mpd-idle".into())
            .spawn(move || {
                idle_loop(&idle_config, &idle_requests, &idle_running);
            })
        {
            running.store(false, Ordering::Relaxed);
            return Err(error);
        }
        Ok(Self {
            requests,
            events,
            address,
            running,
        })
    }

    pub fn send(&self, action: Action) {
        let _ = self.requests.send(Request::Action(action));
    }
}

impl Drop for Client {
    fn drop(&mut self) {
        self.running.store(false, Ordering::Relaxed);
    }
}

pub enum Action {
    PlayPause(Playback),
    Previous,
    Next,
    Shuffle(bool),
    Repeat(bool),
    Seek(f64),
    Volume(u8),
    Output(u32),
    Discover,
    UpdateLibrary,
    LoadDuplicates,
    LoadTagQueue,
    ChangeTagBatch(TagBatchAction, u64),
    /// An empty list queues the whole library.
    QueueTags {
        albums: Vec<AlbumKey>,
        force: bool,
    },
    ScanDuplicates,
    CancelDuplicates,
    ScanEditions,
    CancelEditions,
    LoadEditionSongs {
        scan: u64,
        group: usize,
        keep: usize,
        revision: u64,
    },
    TrashEditions {
        scan: u64,
        group: usize,
        keep: usize,
        seen: Vec<usize>,
    },
    LoadDuplicateSongs {
        scan: u64,
        group: usize,
    },
    TrashDuplicates {
        scan: u64,
        group: usize,
        keep: usize,
    },
    TrashAllDuplicates {
        scan: u64,
        pairs: Vec<(usize, usize)>,
    },
    SearchTags {
        uri: String,
        only: Option<String>,
        query: TagQuery,
    },
    CancelTags(u64),
    LoadTagTracks {
        search: u64,
        proposal: usize,
    },
    LoadTagChange(u64),
    ChangeTags {
        request: u64,
        mutation: TagMutation,
    },
    Search {
        revision: u64,
        query: String,
    },
    LoadArtist {
        revision: u64,
        name: String,
    },
    PlayArtist {
        name: String,
        shuffle: bool,
        keep: Vec<String>,
    },
    WatchPlaylist(String),
    /// Replaces the queue; `keep` are the manually queued files to put back after the first song.
    PlayPlaylist {
        name: String,
        mode: PlaylistPlay,
        keep: Vec<String>,
    },
    CreatePlaylist {
        name: String,
        seed: Option<String>,
    },
    RenamePlaylist {
        from: String,
        to: String,
    },
    DeletePlaylist(String),
    AddToPlaylist {
        name: String,
        files: Vec<String>,
    },
    RemoveFromPlaylist {
        name: String,
        index: usize,
    },
    MoveInPlaylist {
        name: String,
        from: usize,
        to: usize,
    },
    FetchCover(CoverKey),
    QueueAlbum {
        key: AlbumKey,
        mode: AlbumQueue,
        keep: Vec<String>,
    },
    /// Inserts after the current song and the `pending` manually queued songs after it.
    PlayNext {
        files: Vec<String>,
        pending: usize,
    },
    PlayId(u32),
    AddAndPlay(String),
    DeleteIds(Vec<u32>),
    MoveId {
        id: u32,
        to: usize,
    },
}

/// What a playback context was started from.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Source {
    Album(AlbumKey),
    Artist(String),
    Playlist(String),
}

pub enum PlaylistPlay {
    All,
    From(usize),
    Shuffled,
}

pub enum AlbumQueue {
    Play,
    PlayFrom(String),
}

#[derive(Clone)]
pub enum TagQuery {
    FromTags,
    Words { artist: String, album: String },
    Release(String),
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum TagMutation {
    Apply {
        search: u64,
        proposal: usize,
        latest_change: u64,
    },
    Undo {
        id: u64,
        undoable: usize,
    },
}

#[derive(Debug, PartialEq, Eq)]
pub struct DaemonInfo {
    pub version: String,
    pub commit: String,
    pub built: String,
    pub exe: Option<String>,
    pub pid: Option<u32>,
    pub config: Option<String>,
}

impl DaemonInfo {
    fn from_fields(fields: &Fields) -> Option<Self> {
        let field = |key| fields.values(key).next().filter(|value| !value.is_empty());
        Some(Self {
            version: field("version")?.into(),
            commit: field("commit").unwrap_or_default().into(),
            built: field("built")?.into(),
            exe: field("exe").map(str::to_owned),
            pid: field("pid").and_then(|pid| pid.parse().ok()),
            config: field("config").map(str::to_owned),
        })
    }
}

#[derive(Clone, Copy)]
pub enum TagBatchAction {
    Stop,
    Resume,
    Undo,
}

impl TagBatchAction {
    fn command_name(self) -> &'static str {
        match self {
            Self::Stop => "mcat_tag_jobs_stop",
            Self::Resume => "mcat_tag_jobs_resume",
            Self::Undo => "mcat_tag_undo_batch",
        }
    }

    fn command(self, batch: u64) -> String {
        format!("{} {batch}", self.command_name())
    }
}

#[derive(Clone, Copy, Default)]
pub struct TagBatchActions {
    stop: bool,
    resume: bool,
    undo: bool,
}

impl TagBatchActions {
    fn from_announced(announced: impl Fn(&str) -> bool) -> Self {
        Self {
            stop: announced(TagBatchAction::Stop.command_name()),
            resume: announced(TagBatchAction::Resume.command_name()),
            undo: announced(TagBatchAction::Undo.command_name()),
        }
    }

    pub fn allows(self, action: TagBatchAction, status: &str) -> bool {
        match action {
            TagBatchAction::Stop => self.stop && status == "active",
            TagBatchAction::Resume => self.resume && status == "stopped",
            TagBatchAction::Undo => self.undo && matches!(status, "done" | "stopped"),
        }
    }
}

pub struct Duplicates {
    pub status: JobStatus<DupeGroup>,
    pub supports_trash_all: bool,
}

pub enum Event {
    Connected {
        can_discover: bool,
        can_list_duplicates: bool,
        can_trash_duplicates: bool,
        can_list_editions: bool,
        can_trash_editions: bool,
        can_fix_tags: bool,
        can_list_tag_queue: bool,
        tag_batch_actions: TagBatchActions,
        can_write_tags: bool,
        can_queue_tags: bool,
        daemon: Option<DaemonInfo>,
        music_directory: Option<String>,
    },
    Disconnected,
    Playback(Status, Song, Instant),
    Playlists(Vec<String>),
    Queue(Vec<QueueSong>),
    /// A context replaced the queue: the ids it loaded and the re-inserted manual songs.
    Started {
        source: Source,
        ids: Vec<u32>,
        manual: Vec<u32>,
    },
    Queued(Vec<u32>),
    /// Contents of the watched playlist; `None` once it no longer exists.
    Playlist(String, Option<Vec<PlaylistTrack>>),
    Outputs(Vec<Output>),
    Albums(Arc<Vec<Album>>),
    Artists(std::result::Result<Arc<Vec<Artist>>, String>),
    Artist(u64, std::result::Result<Arc<ArtistDetails>, String>),
    Search(u64, std::result::Result<Arc<SearchResults>, String>),
    Cover(CoverKey, Option<Cover>),
    DiscoveryFinished,
    DuplicateJobs(Option<Duplicates>, Option<Editions>),
    EditionSongs(usize, usize, u64, Option<Vec<EditionSong>>),
    DuplicateSongs(u64, usize, Option<Vec<DupeSong>>),
    TagQueue(TagQueue),
    TagsQueued {
        queued: u64,
        done: u64,
    },
    TagSearch(Option<TagSearch>),
    TagSearchStarted(std::result::Result<u64, String>),
    TagTracks(u64, usize, std::result::Result<TagTracks, String>),
    TagChanges(Vec<TagChange>, Option<TagChange>),
    TagChangeDetail(u64, std::result::Result<TagChange, String>),
    TagChangeStarted(u64, std::result::Result<u64, String>),
    Error(String),
}

enum Request {
    Action(Action),
    Refresh(Refresh),
}

#[derive(Default)]
struct Library {
    albums: Arc<Vec<Album>>,
    artist_tag: ArtistTag,
    can_list_duplicates: bool,
    supports_trash_all_duplicates: bool,
    can_list_editions: bool,
    can_fix_tags: bool,
    can_list_tag_queue: bool,
    can_write_tags: bool,
    tag_change: Option<u64>,
}

#[derive(Default)]
struct Refresh {
    playback: bool,
    playlists: bool,
    playlist: bool,
    queue: bool,
    outputs: bool,
    database: bool,
    duplicates: bool,
    tags: bool,
    tag_queue: bool,
}

impl Refresh {
    const STATUS: Self = Self {
        playback: true,
        playlists: true,
        playlist: true,
        queue: true,
        outputs: true,
        database: false,
        duplicates: false,
        tags: false,
        tag_queue: false,
    };
    const ALL: Self = Self {
        database: true,
        duplicates: true,
        tags: true,
        tag_queue: true,
        ..Self::STATUS
    };
    const PLAYLISTS: Self = Self {
        playback: false,
        playlists: true,
        playlist: true,
        queue: false,
        outputs: false,
        database: false,
        duplicates: false,
        tags: false,
        tag_queue: false,
    };
    const QUEUE: Self = Self {
        playback: true,
        playlists: false,
        playlist: false,
        queue: true,
        outputs: false,
        database: false,
        duplicates: false,
        tags: false,
        tag_queue: false,
    };

    fn changes(fields: &Fields) -> Self {
        let mut refresh = Self::default();
        for change in fields.values("changed") {
            match change {
                "player" | "mixer" | "options" | "update" => refresh.playback = true,
                "playlist" => refresh.queue = true,
                "stored_playlist" => {
                    refresh.playlists = true;
                    refresh.playlist = true;
                }
                "database" => {
                    refresh.database = true;
                    refresh.queue = true;
                }
                "output" => {
                    refresh.outputs = true;
                    refresh.playback = true;
                }
                DUPES_COMMAND => refresh.duplicates = true,
                TAG_COMMAND => {
                    refresh.tags = true;
                    refresh.tag_queue = true;
                }
                _ => {}
            }
        }
        refresh
    }

    fn run(
        self,
        conn: &mut Connection,
        library: &mut Library,
        watched: Option<&str>,
        publish: &impl Fn(Event),
    ) -> Result<()> {
        if self.duplicates {
            let duplicates = library
                .can_list_duplicates
                .then(|| protocol::Duplicates::from_fields(conn.command(DUPES_COMMAND)?))
                .transpose()?
                .map(|status| Duplicates {
                    status,
                    supports_trash_all: library.supports_trash_all_duplicates,
                });
            let editions = library
                .can_list_editions
                .then(|| Editions::from_fields(conn.command(EDITIONS_COMMAND)?))
                .transpose()?;
            publish(Event::DuplicateJobs(duplicates, editions));
        }
        if self.tag_queue && library.can_list_tag_queue {
            publish(Event::TagQueue(TagQueue::from_fields(
                conn.command(TAG_JOBS_COMMAND)?,
            )?));
        }
        if self.tags && library.can_fix_tags {
            let search = match conn.command(TAG_COMMAND) {
                Ok(fields) => Some(TagSearch::from_fields(fields)?),
                Err(Error::Ack(_)) => None,
                Err(error) => return Err(error),
            };
            publish(Event::TagSearch(search));
        }
        if self.tags && library.can_write_tags {
            let history = TagChange::list(conn.command(TAG_CHANGES_COMMAND)?)?;
            let detail = if let Some(id) = library.tag_change {
                match tag_change_detail(conn, id) {
                    Ok(change) => Some(change),
                    Err(Error::Ack(_) | Error::Argument(_)) => None,
                    Err(error) => return Err(error),
                }
            } else {
                None
            };
            publish(Event::TagChanges(history, detail));
        }
        if self.playback {
            let status = Status::from_fields(&conn.command("status")?);
            let received = Instant::now();
            let song = Song::from_fields(&conn.command("currentsong")?);
            publish(Event::Playback(status, song, received));
        }
        if self.playlists {
            let fields = conn.command("listplaylists")?;
            publish(Event::Playlists(
                fields.values("playlist").map(str::to_owned).collect(),
            ));
        }
        if self.outputs {
            publish(Event::Outputs(outputs(&conn.command("outputs")?)));
        }
        if self.database {
            let fields = conn.command("listallinfo")?;
            library.albums = Arc::new(library::albums(&fields));
            publish(Event::Albums(Arc::clone(&library.albums)));
            let artists = query_result(list_artists(|command| conn.command(command)).map(
                |(tag, names)| {
                    library.artist_tag = tag;
                    Arc::new(library::artist_index(
                        names.into_iter(),
                        tag,
                        &fields,
                        &library.albums,
                    ))
                },
            ))?;
            publish(Event::Artists(artists));
        }
        // A database update can change which album owns a playlist track.
        if (self.playlist || self.database)
            && let Some(name) = watched
        {
            let quoted =
                quote(name).ok_or(Error::Argument("Playlist names must fit on one line"))?;
            match conn.command(&format!("listplaylistinfo {quoted}")) {
                Ok(fields) => publish(Event::Playlist(
                    name.to_owned(),
                    Some(library::playlist_tracks(&fields, &library.albums)),
                )),
                Err(Error::Ack(_)) => publish(Event::Playlist(name.to_owned(), None)),
                Err(error) => return Err(error),
            }
        }
        if self.queue {
            let fields = conn.command("playlistinfo")?;
            publish(Event::Queue(library::queue_songs(&fields, &library.albums)));
        }
        Ok(())
    }
}

fn command_loop(
    config: &Config,
    inbox: &Receiver<Request>,
    running: &AtomicBool,
    publish: impl Fn(Event),
) {
    let mut delay = FIRST_RETRY;
    let mut watched = None::<String>;
    let mut library = Library::default();
    while running.load(Ordering::Relaxed) {
        let mut session = || -> Result<()> {
            let mut conn = config.connect()?;
            library = Library {
                tag_change: library.tag_change,
                ..Library::default()
            };
            let mut commands = Fields::default();
            report_ack(
                conn.command("commands").map(|fields| commands = fields),
                &publish,
            )?;
            let announced = |command: &str| commands.values("command").any(|name| name == command);
            library.can_list_duplicates = announced(DUPES_COMMAND);
            library.supports_trash_all_duplicates = announced(DUPES_TRASH_ALL_COMMAND);
            library.can_list_editions = announced(EDITIONS_COMMAND);
            library.can_fix_tags = announced(TAG_SEARCH_COMMAND);
            library.can_list_tag_queue = library.can_fix_tags && announced(TAG_JOBS_COMMAND);
            library.can_write_tags = announced(TAG_APPLY_COMMAND);
            let mut read_details = |command| {
                if !announced(command) {
                    return Ok(Fields::default());
                }
                match conn.command(command) {
                    Ok(fields) => Ok(fields),
                    Err(Error::Ack(_)) => Ok(Fields::default()),
                    Err(error) => Err(error),
                }
            };
            let daemon = DaemonInfo::from_fields(&read_details("mcat_version")?);
            let music_directory = read_details("config")?
                .values("music_directory")
                .find(|value| !value.is_empty())
                .map(str::to_owned);
            // Fewer round trips, especially when the server reopens the audio file for each chunk.
            if let Err(error) = conn.command("binarylimit 131072")
                && !matches!(error, Error::Ack(_))
            {
                return Err(error);
            }
            publish(Event::Connected {
                can_discover: announced(DISCOVER_COMMAND),
                can_list_duplicates: library.can_list_duplicates,
                can_trash_duplicates: announced(DUPES_TRASH_COMMAND),
                can_list_editions: library.can_list_editions,
                can_trash_editions: announced(EDITIONS_TRASH_COMMAND),
                can_fix_tags: library.can_fix_tags,
                can_list_tag_queue: library.can_list_tag_queue,
                tag_batch_actions: TagBatchActions::from_announced(announced),
                can_write_tags: library.can_write_tags,
                can_queue_tags: announced(TAG_QUEUE_COMMAND) && announced(TAG_QUEUE_ALL_COMMAND),
                daemon,
                music_directory,
            });
            report_ack(
                Refresh::ALL.run(&mut conn, &mut library, watched.as_deref(), &publish),
                &publish,
            )?;
            // Nobody asked for this update, so a server that refuses it is not worth a message.
            if let Err(error) = conn.command("update")
                && !matches!(error, Error::Ack(_))
            {
                return Err(error);
            }
            delay = FIRST_RETRY;
            while running.load(Ordering::Relaxed) {
                match inbox.recv_timeout(IDLE_TIMEOUT) {
                    Ok(Request::Action(Action::WatchPlaylist(name))) => {
                        watched = Some(name);
                        let refresh = Refresh {
                            playlist: true,
                            ..Refresh::default()
                        };
                        report_ack(
                            refresh.run(&mut conn, &mut library, watched.as_deref(), &publish),
                            &publish,
                        )?;
                    }
                    Ok(Request::Action(action)) => {
                        let refresh = action.refresh();
                        let discovering = matches!(action, Action::Discover);
                        let result = action.run(&mut conn, &mut library, &publish);
                        let should_refresh = result.is_ok() || !discovering;
                        report_ack(result, &publish)?;
                        if should_refresh {
                            report_ack(
                                refresh.run(&mut conn, &mut library, watched.as_deref(), &publish),
                                &publish,
                            )?;
                        }
                        if discovering {
                            publish(Event::DiscoveryFinished);
                        }
                    }
                    Ok(Request::Refresh(refresh)) => {
                        report_ack(
                            refresh.run(&mut conn, &mut library, watched.as_deref(), &publish),
                            &publish,
                        )?;
                    }
                    Err(mpsc::RecvTimeoutError::Disconnected) => return Ok(()),
                    Err(mpsc::RecvTimeoutError::Timeout) => {}
                }
            }
            Ok(())
        };
        if session().is_ok() {
            break;
        }
        publish(Event::Disconnected);
        let until = Instant::now() + delay;
        // Actions queued for a lost session may target a different song or output after reconnect.
        while running.load(Ordering::Relaxed) && Instant::now() < until {
            if inbox
                .recv_timeout(until.saturating_duration_since(Instant::now()))
                .is_err()
            {
                break;
            }
        }
        delay = (delay * 2).min(MAX_RETRY);
    }
}

fn publish_song_reply<T>(
    result: Result<Vec<T>>,
    publish: impl FnOnce(Option<Vec<T>>),
) -> Result<()> {
    match result {
        Ok(songs) => {
            publish(Some(songs));
            Ok(())
        }
        Err(error) => {
            publish(None);
            Err(error)
        }
    }
}

fn report_ack(result: Result<()>, publish: &impl Fn(Event)) -> Result<()> {
    match result {
        Err(Error::Ack(ack)) => {
            publish(Event::Error(ack.message));
            Ok(())
        }
        Err(Error::Argument(message)) => {
            publish(Event::Error(message.into()));
            Ok(())
        }
        other => other,
    }
}

fn idle_command(commands: &Fields) -> &'static str {
    let duplicates = commands
        .values("command")
        .any(|name| matches!(name, DUPES_COMMAND | EDITIONS_COMMAND));
    let tags = commands
        .values("command")
        .any(|name| matches!(name, TAG_SEARCH_COMMAND | TAG_APPLY_COMMAND));
    match (duplicates, tags) {
        (false, false) => "idle",
        (true, false) => {
            "idle player mixer options playlist stored_playlist output database update mcat_dupes"
        }
        (false, true) => {
            "idle player mixer options playlist stored_playlist output database update mcat_tag"
        }
        (true, true) => {
            "idle player mixer options playlist stored_playlist output database update mcat_dupes mcat_tag"
        }
    }
}

fn idle_loop(config: &Config, requests: &Sender<Request>, running: &AtomicBool) {
    let mut delay = FIRST_RETRY;
    while running.load(Ordering::Relaxed) {
        let mut subscribed = false;
        let mut session = || -> Result<()> {
            let mut conn = config.connect()?;
            let command = match conn.command("commands") {
                Ok(commands) => idle_command(&commands),
                Err(Error::Ack(_)) => idle_command(&Fields::default()),
                Err(error) => return Err(error),
            };
            conn.set_read_timeout(IDLE_TIMEOUT)?;
            while running.load(Ordering::Relaxed) {
                conn.write_command(command)?;
                if !subscribed {
                    // A scan can finish before this idle connection exists.
                    requests
                        .send(Request::Refresh(Refresh::ALL))
                        .map_err(io::Error::other)?;
                    subscribed = true;
                }
                let changes = conn.response(Some(running))?;
                requests
                    .send(Request::Refresh(Refresh::changes(&changes)))
                    .map_err(io::Error::other)?;
            }
            Ok(())
        };
        if session().is_ok() || !running.load(Ordering::Relaxed) {
            break;
        }
        if subscribed {
            // An idle socket closing can be the first indication that the server restarted.
            let _ = requests.send(Request::Refresh(Refresh::STATUS));
            delay = FIRST_RETRY;
        }
        thread::sleep(delay);
        delay = (delay * 2).min(MAX_RETRY);
    }
}

impl Action {
    fn refresh(&self) -> Refresh {
        match self {
            Self::FetchCover(_)
            | Self::WatchPlaylist(_)
            | Self::Search { .. }
            | Self::LoadDuplicateSongs { .. }
            | Self::LoadEditionSongs { .. }
            | Self::LoadTagTracks { .. }
            | Self::LoadTagChange(_)
            | Self::LoadArtist { .. } => Refresh::default(),
            Self::LoadDuplicates
            | Self::ScanDuplicates
            | Self::CancelDuplicates
            | Self::ScanEditions
            | Self::CancelEditions
            | Self::TrashEditions { .. }
            | Self::TrashDuplicates { .. }
            | Self::TrashAllDuplicates { .. } => Refresh {
                duplicates: true,
                ..Refresh::default()
            },
            Self::LoadTagQueue | Self::ChangeTagBatch(..) | Self::QueueTags { .. } => Refresh {
                tag_queue: true,
                ..Refresh::default()
            },
            Self::SearchTags { .. } | Self::CancelTags(_) | Self::ChangeTags { .. } => Refresh {
                tags: true,
                ..Refresh::default()
            },
            Self::CreatePlaylist { .. }
            | Self::RenamePlaylist { .. }
            | Self::DeletePlaylist(_)
            | Self::AddToPlaylist { .. }
            | Self::RemoveFromPlaylist { .. }
            | Self::MoveInPlaylist { .. } => Refresh::PLAYLISTS,
            Self::PlayPlaylist { .. }
            | Self::PlayArtist { .. }
            | Self::QueueAlbum { .. }
            | Self::PlayNext { .. }
            | Self::AddAndPlay(_)
            | Self::PlayId(_)
            | Self::DeleteIds(_)
            | Self::MoveId { .. } => Refresh::QUEUE,
            Self::Output(_) => Refresh {
                outputs: true,
                playback: true,
                ..Refresh::default()
            },
            Self::Discover => Refresh {
                outputs: true,
                ..Refresh::default()
            },
            _ => Refresh {
                playback: true,
                ..Refresh::default()
            },
        }
    }

    fn run(
        self,
        conn: &mut Connection,
        library: &mut Library,
        publish: &impl Fn(Event),
    ) -> Result<()> {
        let albums = &library.albums;
        let command = match self {
            Self::LoadDuplicates | Self::LoadTagQueue => return Ok(()),
            Self::ChangeTagBatch(action, batch) => action.command(batch),
            Self::QueueTags { albums, force } => {
                let fields = conn.command(&tag_queue_command(&albums, force)?)?;
                let count = |name| {
                    fields
                        .values(name)
                        .next()
                        .and_then(|value| value.parse().ok())
                        .unwrap_or(0)
                };
                publish(Event::TagsQueued {
                    queued: count("queued"),
                    done: count("done"),
                });
                return Ok(());
            }
            Self::ScanDuplicates => "mcat_dupes_scan".into(),
            Self::CancelDuplicates => "mcat_dupes_cancel".into(),
            Self::ScanEditions => "mcat_editions_scan".into(),
            Self::CancelEditions => "mcat_editions_cancel".into(),
            Self::TrashEditions {
                scan,
                group,
                keep,
                seen,
            } => editions_trash_command(scan, group, keep, &seen),
            Self::LoadEditionSongs {
                scan,
                group,
                keep,
                revision,
            } => {
                let result = conn
                    .command(&format!("mcat_editions_songs {scan} {group} {keep}"))
                    .and_then(edition_songs);
                return publish_song_reply(result, |songs| {
                    publish(Event::EditionSongs(group, keep, revision, songs));
                });
            }
            Self::TrashDuplicates { scan, group, keep } => {
                format!("{DUPES_TRASH_COMMAND} {scan} {group} {keep}")
            }
            Self::TrashAllDuplicates { scan, pairs } => {
                let mut command = format!("{DUPES_TRASH_ALL_COMMAND} {scan}");
                for (group, keep) in pairs {
                    let _ = write!(command, " {group}:{keep}");
                }
                command
            }
            Self::LoadDuplicateSongs { scan, group } => {
                let result = conn
                    .command(&format!("mcat_dupes_songs {scan} {group}"))
                    .and_then(dupe_songs);
                return publish_song_reply(result, |songs| {
                    publish(Event::DuplicateSongs(scan, group, songs));
                });
            }
            Self::SearchTags { uri, only, query } => {
                let result = tag_search_command(&uri, only.as_deref(), query)
                    .and_then(|command| conn.command(&command))
                    .and_then(|fields| tag_search_id(&fields));
                publish(Event::TagSearchStarted(query_result(result)?));
                return Ok(());
            }
            Self::CancelTags(id) => format!("mcat_tag_cancel {id}"),
            Self::LoadTagTracks { search, proposal } => {
                let result = conn
                    .command(&format!("mcat_tag_tracks {search} {proposal}"))
                    .map(TagTracks::from_fields);
                publish(Event::TagTracks(search, proposal, query_result(result)?));
                return Ok(());
            }
            Self::LoadTagChange(id) => {
                publish(Event::TagChangeDetail(
                    id,
                    tag_change_detail(conn, id).map_err(|error| error.to_string()),
                ));
                return Ok(());
            }
            Self::ChangeTags { request, mutation } => {
                let result = query_result(change_tags(conn, library.can_write_tags, mutation))?;
                if let Ok(id) = result {
                    library.tag_change = Some(id);
                }
                publish(Event::TagChangeStarted(request, result));
                return Ok(());
            }
            Self::PlayPause(state) => match state {
                Playback::Playing => "pause 1",
                Playback::Paused => "pause 0",
                Playback::Stopped => "play",
            }
            .into(),
            Self::Previous => "previous".into(),
            Self::Next => "next".into(),
            Self::Shuffle(active) => format!("random {}", u8::from(active)),
            Self::Repeat(active) => format!("repeat {}", u8::from(active)),
            Self::Seek(seconds) => format!("seekcur {seconds:.3}"),
            Self::Volume(volume) => format!("setvol {volume}"),
            Self::UpdateLibrary => "update".into(),
            Self::Discover => {
                // The daemon can spend up to three seconds probing speakers before it replies.
                conn.set_read_timeout(DISCOVERY_TIMEOUT)?;
                let result = conn.command(DISCOVER_COMMAND);
                conn.set_read_timeout(TIMEOUT)?;
                return result.map(|_| ());
            }
            Self::WatchPlaylist(_) => return Ok(()),
            Self::Search { revision, query } => {
                let result = search_command(&query)
                    .and_then(|command| conn.command(&command))
                    .map(|fields| {
                        Arc::new(library::search_results(&fields, library.artist_tag, &query))
                    });
                let results = query_result(result)?;
                publish(Event::Search(revision, results));
                return Ok(());
            }
            Self::LoadArtist { revision, name } => {
                let result = find_artist(conn, library.artist_tag, &name)
                    .map(|fields| Arc::new(library::artist_details(&fields, albums)));
                publish(Event::Artist(revision, query_result(result)?));
                return Ok(());
            }
            Self::PlayArtist {
                name,
                shuffle,
                keep,
            } => {
                let fields = find_artist(conn, library.artist_tag, &name)?;
                let mut files = library::song_files(&fields).peekable();
                if files.peek().is_none() {
                    return Err(Error::Argument("This artist has no songs in the library"));
                }
                replace_with_files(conn, files, shuffle)?;
                return start(conn, Source::Artist(name), 0, &keep, publish);
            }
            Self::PlayPlaylist { name, mode, keep } => {
                let quoted = playlist_name(&name)?;
                let shuffle = if matches!(mode, PlaylistPlay::Shuffled) {
                    "shuffle\n"
                } else {
                    ""
                };
                conn.command(&format!(
                    "command_list_begin\nclear\nload {quoted}\n{shuffle}command_list_end"
                ))?;
                let from = match mode {
                    PlaylistPlay::From(index) => index,
                    _ => 0,
                };
                return start(conn, Source::Playlist(name), from, &keep, publish);
            }
            Self::CreatePlaylist { name, seed } => {
                let quoted = playlist_name(&name)?;
                // `playlistadd`/`playlistclear` on a missing name would silently reuse an
                // existing playlist, so check first.
                let existing = conn.command("listplaylists")?;
                if existing.values("playlist").any(|existing| existing == name) {
                    return Err(Error::Argument("A playlist with this name already exists"));
                }
                // MPD has no "create empty playlist": `playlistclear` needs an existing one and
                // `save` stores the queue. Both MPD and mcatd create a playlist on `playlistadd`,
                // so add any song and clear it again. Without a library song the queue is empty
                // anyway, so `save` yields the empty playlist.
                match seed {
                    Some(file) => {
                        let file = quote(&file).ok_or(Error::Argument("Invalid track URI"))?;
                        format!(
                            "command_list_begin\nplaylistadd {quoted} {file}\nplaylistclear {quoted}\ncommand_list_end"
                        )
                    }
                    None => format!("save {quoted}"),
                }
            }
            Self::RenamePlaylist { from, to } => {
                format!("rename {} {}", playlist_name(&from)?, playlist_name(&to)?)
            }
            Self::DeletePlaylist(name) => format!("rm {}", playlist_name(&name)?),
            Self::AddToPlaylist { name, files } => {
                let name = playlist_name(&name)?;
                let mut list = String::from("command_list_begin\n");
                for file in files {
                    let file = quote(&file).ok_or(Error::Argument("Invalid track URI"))?;
                    let _ = writeln!(list, "playlistadd {name} {file}");
                }
                list.push_str("command_list_end");
                list
            }
            Self::RemoveFromPlaylist { name, index } => {
                format!("playlistdelete {} {index}", playlist_name(&name)?)
            }
            Self::MoveInPlaylist { name, from, to } => {
                format!("playlistmove {} {from} {to}", playlist_name(&name)?)
            }
            Self::Output(id) => {
                let available = outputs(&conn.command("outputs")?);
                conn.command(&format!("enableoutput {id}"))?;
                for output in available.into_iter().filter(|output| output.id != id) {
                    conn.command(&format!("disableoutput {}", output.id))?;
                }
                return Ok(());
            }
            Self::QueueAlbum { key, mode, keep } => {
                let album = albums
                    .iter()
                    .find(|album| album.key == key)
                    .ok_or(Error::Argument("This album is no longer in the library"))?;
                return queue_album(conn, album, mode, &keep, publish);
            }
            Self::PlayNext { files, pending } => {
                let status = Status::from_fields(&conn.command("status")?);
                let at = play_next_position(status.state, status.position, pending);
                let added = conn.command(&play_next_list(&files, at)?)?;
                publish(Event::Queued(ids(&added)));
                return Ok(());
            }
            Self::PlayId(id) => format!("playid {id}"),
            Self::AddAndPlay(file) => {
                let file = quote(&file).ok_or(Error::Argument("Invalid track URI"))?;
                let added = conn.command(&format!("addid {file}"))?;
                let ids = ids(&added);
                let id = *ids
                    .first()
                    .ok_or(Error::Argument("MPD did not return a song ID"))?;
                publish(Event::Queued(ids));
                format!("playid {id}")
            }
            Self::DeleteIds(queue_ids) => {
                let mut list = String::from("command_list_begin\n");
                for id in queue_ids {
                    let _ = writeln!(list, "deleteid {id}");
                }
                list.push_str("command_list_end");
                list
            }
            Self::MoveId { id, to } => format!("moveid {id} {to}"),
            Self::FetchCover(key) => {
                conn.set_read_timeout(COVER_TIMEOUT)?;
                let uri = match &key {
                    CoverKey::Album(key) => albums
                        .iter()
                        .find(|album| &album.key == key)
                        .map(Album::cover_uri),
                    CoverKey::Song(file) => Some(file.as_str()),
                };
                let result = uri.map_or(Ok(None), |uri| cover::fetch(conn, &key, uri));
                conn.set_read_timeout(TIMEOUT)?;
                // Missing art is common, so only a broken connection is worth reporting.
                return match result {
                    Ok(cover) => {
                        publish(Event::Cover(key, cover));
                        Ok(())
                    }
                    Err(Error::Ack(_) | Error::Argument(_)) => {
                        publish(Event::Cover(key, None));
                        Ok(())
                    }
                    Err(error) => {
                        publish(Event::Cover(key, None));
                        Err(error)
                    }
                };
            }
        };
        conn.command(&command)?;
        Ok(())
    }
}

fn editions_trash_command(scan: u64, group: usize, keep: usize, seen: &[usize]) -> String {
    let mut command = format!("{EDITIONS_TRASH_COMMAND} {scan} {group} {keep}");
    for edition in seen {
        let _ = write!(command, " {edition}");
    }
    command
}

fn search_command(query: &str) -> Result<String> {
    let query = quote(query).ok_or(Error::Argument("Invalid search query"))?;
    Ok(format!("search any {query}"))
}

fn tag_queue_command(albums: &[AlbumKey], force: bool) -> Result<String> {
    let mut command = String::from(if albums.is_empty() {
        TAG_QUEUE_ALL_COMMAND
    } else {
        TAG_QUEUE_COMMAND
    });
    if force {
        command.push_str(" --force");
    }
    for album in albums {
        for argument in [&album.directory, &album.artist, &album.title] {
            command.push(' ');
            command.push_str(
                &quote(argument).ok_or(Error::Argument("Invalid album name for the tag queue"))?,
            );
        }
    }
    Ok(command)
}

fn tag_search_command(uri: &str, only: Option<&str>, query: TagQuery) -> Result<String> {
    let mut command = TAG_SEARCH_COMMAND.to_owned();
    let mut push = |argument: &str| -> Result<()> {
        let argument = quote(argument).ok_or(Error::Argument("Invalid tag search argument"))?;
        command.push(' ');
        command.push_str(&argument);
        Ok(())
    };
    push(uri)?;
    if let Some(only) = only {
        push("only")?;
        push(only)?;
    }
    match query {
        TagQuery::FromTags => {}
        TagQuery::Words { artist, album } => {
            for (key, value) in [("artist", &artist), ("album", &album)] {
                if !value.trim().is_empty() {
                    push(key)?;
                    push(value)?;
                }
            }
        }
        TagQuery::Release(id) => {
            push("release")?;
            push(&id)?;
        }
    }
    Ok(command)
}

fn tag_change_detail(conn: &mut Connection, id: u64) -> Result<TagChange> {
    TagChange::list(conn.command(&format!("{TAG_CHANGES_COMMAND} {id}"))?)?
        .into_iter()
        .find(|change| change.id == id)
        .ok_or(Error::Argument(
            "The details of this change are no longer available.",
        ))
}

fn change_tags(conn: &mut Connection, can_write: bool, mutation: TagMutation) -> Result<u64> {
    if !can_write {
        return Err(Error::Argument(
            "This daemon does not support writing tags.",
        ));
    }
    let history = TagChange::list(conn.command(TAG_CHANGES_COMMAND)?)?;
    if history.iter().any(|change| change.running) {
        return Err(Error::Argument("A tag change is already running."));
    }
    let command = match mutation {
        TagMutation::Apply {
            search,
            proposal,
            latest_change,
        } => {
            if history.first().map_or(0, |change| change.id) != latest_change {
                return Err(Error::Argument(
                    "Tags have changed. Search again to refresh the preview.",
                ));
            }
            format!("{TAG_APPLY_COMMAND} {search} {proposal}")
        }
        TagMutation::Undo { id, undoable } => {
            if !history
                .iter()
                .any(|change| change.id == id && change.can_undo && change.undoable() == undoable)
            {
                return Err(Error::Argument("The songs available to undo have changed."));
            }
            format!("mcat_tag_undo {id}")
        }
    };
    TagChange::reply_id(&conn.command(&command)?)
}

fn query_result<T>(result: Result<T>) -> Result<std::result::Result<T, String>> {
    match result {
        Ok(value) => Ok(Ok(value)),
        Err(error @ Error::Io(_)) => Err(error),
        Err(error) => Ok(Err(error.to_string())),
    }
}

fn list_artists(
    mut command: impl FnMut(&str) -> Result<Fields>,
) -> Result<(ArtistTag, Vec<String>)> {
    let names = |fields: Fields, tag: ArtistTag| {
        fields
            .values(tag.name())
            .filter(|name| !name.trim().is_empty())
            .map(str::to_owned)
            .collect::<Vec<_>>()
    };
    let album_artists = names(command("list albumartist")?, ArtistTag::AlbumArtist);
    if album_artists.is_empty() {
        Ok((
            ArtistTag::Artist,
            names(command("list artist")?, ArtistTag::Artist),
        ))
    } else {
        Ok((ArtistTag::AlbumArtist, album_artists))
    }
}

fn find_artist(conn: &mut Connection, tag: ArtistTag, name: &str) -> Result<Fields> {
    let name = quote(name).ok_or(Error::Argument("Artist names must fit on one line"))?;
    conn.command(&format!("find {} {name}", tag.name()))
}

fn playlist_name(name: &str) -> Result<String> {
    quote(name).ok_or(Error::Argument("Playlist names must fit on one line"))
}

fn queue_album(
    conn: &mut Connection,
    album: &Album,
    mode: AlbumQueue,
    keep: &[String],
    publish: &impl Fn(Event),
) -> Result<()> {
    let from = match mode {
        AlbumQueue::Play => 0,
        AlbumQueue::PlayFrom(file) => album
            .tracks
            .iter()
            .position(|track| track.file == file)
            .ok_or(Error::Argument("This track is no longer on the album"))?,
    };
    replace_with_files(
        conn,
        album.tracks.iter().map(|track| track.file.as_str()),
        false,
    )?;
    start(conn, Source::Album(album.key.clone()), from, keep, publish)
}

fn replace_with_files<'a>(
    conn: &mut Connection,
    files: impl Iterator<Item = &'a str>,
    shuffle: bool,
) -> Result<()> {
    let mut list = String::from("command_list_begin\nclear\n");
    for file in files {
        let file = quote(file).ok_or(Error::Argument("Invalid track URI"))?;
        let _ = writeln!(list, "add {file}");
    }
    if shuffle {
        list.push_str("shuffle\n");
    }
    list.push_str("command_list_end");
    conn.command(&list)?;
    Ok(())
}

/// Plays `from` in the freshly loaded queue, then puts the manually queued songs back right
/// after it. The context ids are read first so they do not include those songs.
fn start(
    conn: &mut Connection,
    source: Source,
    from: usize,
    keep: &[String],
    publish: &impl Fn(Event),
) -> Result<()> {
    let loaded = ids(&conn.command("playlistinfo")?);
    let added = conn.command(&start_list(from, keep)?)?;
    publish(Event::Started {
        source,
        ids: loaded,
        manual: ids(&added),
    });
    Ok(())
}

fn ids(fields: &Fields) -> Vec<u32> {
    fields
        .values("Id")
        .filter_map(|id| id.parse().ok())
        .collect()
}

fn start_list(from: usize, keep: &[String]) -> Result<String> {
    let mut list = format!("command_list_begin\nplay {from}\n");
    for (offset, file) in keep.iter().enumerate() {
        let file = quote(file).ok_or(Error::Argument("Invalid track URI"))?;
        let _ = writeln!(list, "addid {file} {}", from + 1 + offset);
    }
    list.push_str("command_list_end");
    Ok(list)
}

/// Spotify's "play next": after the current song and the manual songs still waiting after it.
/// `None` appends, which keeps a stopped player stopped.
fn play_next_position(state: Playback, current: Option<usize>, pending: usize) -> Option<usize> {
    match (state, current) {
        (Playback::Stopped, _) | (_, None) => None,
        (_, Some(current)) => Some(current + 1 + pending),
    }
}

fn play_next_list(files: &[String], at: Option<usize>) -> Result<String> {
    let mut list = String::from("command_list_begin\n");
    for (offset, file) in files.iter().enumerate() {
        let file = quote(file).ok_or(Error::Argument("Invalid track URI"))?;
        match at {
            Some(at) => writeln!(list, "addid {file} {}", at + offset),
            None => writeln!(list, "addid {file}"),
        }
        .expect("writing to a String cannot fail");
    }
    list.push_str("command_list_end");
    Ok(list)
}

#[cfg(test)]
pub(crate) fn test_library(response: &str) -> Vec<Album> {
    let fields = protocol::read_response(&mut response.as_bytes(), None).unwrap();
    library::albums(&fields)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_mcat_version_reply() -> Result<()> {
        let reply = concat!(
            "version: 0.1.0\ncommit: ee51bc8\nbuilt: 2026-01-02\n",
            "exe: /Applications/music-cat/mcatd\npid: 1234\nuptime: 42\n",
            "config: /settings/music-cat.toml\nOK\n",
        );
        let fields = protocol::read_response(&mut reply.as_bytes(), None)?;
        assert_eq!(
            DaemonInfo::from_fields(&fields),
            Some(DaemonInfo {
                version: "0.1.0".into(),
                commit: "ee51bc8".into(),
                built: "2026-01-02".into(),
                exe: Some("/Applications/music-cat/mcatd".into()),
                pid: Some(1234),
                config: Some("/settings/music-cat.toml".into()),
            })
        );
        assert_eq!(DaemonInfo::from_fields(&Fields::default()), None);
        Ok(())
    }

    #[test]
    fn idle_subscription_requires_advertised_support() {
        let mut commands = Fields(vec![("command".into(), "idle".into())]);
        assert_eq!(idle_command(&commands), "idle");
        for command in [DUPES_COMMAND, EDITIONS_COMMAND] {
            commands.0.push(("command".into(), command.into()));
            assert_eq!(
                idle_command(&commands),
                "idle player mixer options playlist stored_playlist output database update mcat_dupes"
            );
            commands.0.pop();
        }
        commands
            .0
            .push(("command".into(), TAG_SEARCH_COMMAND.into()));
        assert_eq!(
            idle_command(&commands),
            "idle player mixer options playlist stored_playlist output database update mcat_tag"
        );
        for command in [DUPES_COMMAND, EDITIONS_COMMAND] {
            commands.0.push(("command".into(), command.into()));
            assert_eq!(
                idle_command(&commands),
                "idle player mixer options playlist stored_playlist output database update mcat_dupes mcat_tag"
            );
            commands.0.pop();
        }
        let changes = Fields(vec![("changed".into(), "mcat_dupes".into())]);
        assert!(Refresh::changes(&changes).duplicates);
        assert!(!Refresh::changes(&changes).tags);
        assert!(!Refresh::changes(&changes).tag_queue);
        let changes = Fields(vec![("changed".into(), "mcat_tag".into())]);
        assert!(Refresh::changes(&changes).tags);
        assert!(Refresh::changes(&changes).tag_queue);
        assert!(!Refresh::changes(&changes).duplicates);
    }

    #[test]
    fn tag_batch_actions_use_announced_commands_and_batch_status() {
        for (action, name, command, statuses) in [
            (
                TagBatchAction::Stop,
                "mcat_tag_jobs_stop",
                "mcat_tag_jobs_stop 17",
                &["active"][..],
            ),
            (
                TagBatchAction::Resume,
                "mcat_tag_jobs_resume",
                "mcat_tag_jobs_resume 17",
                &["stopped"][..],
            ),
            (
                TagBatchAction::Undo,
                "mcat_tag_undo_batch",
                "mcat_tag_undo_batch 17",
                &["stopped", "done"][..],
            ),
        ] {
            assert_eq!(action.command(17), command);
            assert!(Action::ChangeTagBatch(action, 17).refresh().tag_queue);
            let supported = TagBatchActions::from_announced(|command| command == name);
            let unsupported = TagBatchActions::from_announced(|command| command != name);
            for status in ["active", "stopped", "done", "unknown"] {
                assert_eq!(supported.allows(action, status), statuses.contains(&status));
                assert!(!unsupported.allows(action, status));
            }
        }
    }

    #[test]
    fn editions_trash_command_includes_displayed_indices() {
        assert_eq!(
            editions_trash_command(17, 4, 3, &[0, 3, 8]),
            "mcat_editions_trash 17 4 3 0 3 8"
        );
    }

    #[test]
    fn tag_queue_command_quotes_album_keys() {
        let key = AlbumKey {
            artist: "The \"Band\"".into(),
            title: "Live at home".into(),
            directory: "my records/Live".into(),
        };
        assert_eq!(
            tag_queue_command(&[key], true).unwrap(),
            r#"mcat_tag_queue --force "my records/Live" "The \"Band\"" "Live at home""#
        );
        assert_eq!(tag_queue_command(&[], false).unwrap(), "mcat_tag_queue_all");
        assert_eq!(
            tag_queue_command(&[], true).unwrap(),
            "mcat_tag_queue_all --force"
        );
        let bad = AlbumKey {
            artist: String::new(),
            title: "a\nb".into(),
            directory: "d".into(),
        };
        assert!(tag_queue_command(&[bad], false).is_err());
    }

    #[test]
    fn tag_search_command_quotes_arguments_and_omits_blank_words() {
        let album = r#"Say "Yes""#;
        assert_eq!(
            tag_search_command("my records", Some(album), TagQuery::FromTags).unwrap(),
            r#"mcat_tag_search "my records" "only" "Say \"Yes\"""#
        );
        assert_eq!(
            tag_search_command(
                "my records",
                Some(album),
                TagQuery::Words {
                    artist: "The Band".into(),
                    album: album.into(),
                },
            )
            .unwrap(),
            r#"mcat_tag_search "my records" "only" "Say \"Yes\"" "artist" "The Band" "album" "Say \"Yes\"""#
        );
        assert_eq!(
            tag_search_command(
                "my records",
                Some(album),
                TagQuery::Words {
                    artist: "The Band".into(),
                    album: " \t".into(),
                },
            )
            .unwrap(),
            r#"mcat_tag_search "my records" "only" "Say \"Yes\"" "artist" "The Band""#
        );
        assert_eq!(
            tag_search_command(
                "my records",
                Some(album),
                TagQuery::Release("release-id".into())
            )
            .unwrap(),
            r#"mcat_tag_search "my records" "only" "Say \"Yes\"" "release" "release-id""#
        );
        assert!(matches!(
            tag_search_command("bad\nuri", Some(album), TagQuery::FromTags),
            Err(Error::Argument(_))
        ));
        assert_eq!(
            tag_search_command("records", None, TagQuery::FromTags).unwrap(),
            r#"mcat_tag_search "records""#
        );
        assert_eq!(
            tag_search_command("records", Some(""), TagQuery::FromTags).unwrap(),
            r#"mcat_tag_search "records" "only" """#
        );
    }

    #[test]
    fn update_idle_change_refreshes_status() {
        let fields = Fields(vec![("changed".into(), "update".into())]);
        let refresh = Refresh::changes(&fields);
        assert!(refresh.playback);
        assert!(!refresh.database);
    }

    #[test]
    fn artist_list_falls_back_only_when_album_artist_is_empty() {
        let mut commands = Vec::new();
        let (tag, names) = list_artists(|command| {
            commands.push(command.to_owned());
            Ok(Fields(vec![
                ("AlbumArtist".into(), "".into()),
                ("AlbumArtist".into(), "Björk".into()),
            ]))
        })
        .unwrap();
        assert_eq!(tag, ArtistTag::AlbumArtist);
        assert_eq!(names, ["Björk"]);
        assert_eq!(commands, ["list albumartist"]);

        commands.clear();
        let (tag, names) = list_artists(|command| {
            commands.push(command.to_owned());
            let (key, value) = match command {
                "list albumartist" => ("AlbumArtist", " "),
                "list artist" => ("Artist", "Track credit"),
                other => panic!("unexpected command: {other}"),
            };
            Ok(Fields(vec![(key.into(), value.into())]))
        })
        .unwrap();
        assert_eq!(tag, ArtistTag::Artist);
        assert_eq!(names, ["Track credit"]);
        assert_eq!(commands, ["list albumartist", "list artist"]);
    }

    #[test]
    fn search_quotes_mpd_arguments() {
        assert_eq!(
            search_command(r#"Road "mix" \ live"#).unwrap(),
            r#"search any "Road \"mix\" \\ live""#
        );
        assert!(search_command("name\nclear").is_err());
    }

    #[test]
    fn play_next_goes_after_current_and_pending_manual_songs() {
        assert_eq!(play_next_position(Playback::Playing, Some(4), 0), Some(5));
        assert_eq!(play_next_position(Playback::Paused, Some(4), 2), Some(7));
        assert_eq!(play_next_position(Playback::Stopped, Some(4), 2), None);
        assert_eq!(play_next_position(Playback::Playing, None, 0), None);
    }

    #[test]
    fn play_next_inserts_in_order() {
        let files = ["a.mp3".to_owned(), "b.mp3".to_owned()];
        assert_eq!(
            play_next_list(&files, Some(6)).unwrap(),
            "command_list_begin\naddid \"a.mp3\" 6\naddid \"b.mp3\" 7\ncommand_list_end"
        );
        assert_eq!(
            play_next_list(&files[..1], None).unwrap(),
            "command_list_begin\naddid \"a.mp3\"\ncommand_list_end"
        );
    }

    #[test]
    fn replacing_the_queue_reinserts_manual_songs_after_the_new_first_song() {
        let keep = ["m1.mp3".to_owned(), "m2.mp3".to_owned()];
        assert_eq!(
            start_list(0, &keep).unwrap(),
            "command_list_begin\nplay 0\naddid \"m1.mp3\" 1\naddid \"m2.mp3\" 2\ncommand_list_end"
        );
        assert_eq!(
            start_list(3, &keep[..1]).unwrap(),
            "command_list_begin\nplay 3\naddid \"m1.mp3\" 4\ncommand_list_end"
        );
        assert_eq!(
            start_list(2, &[]).unwrap(),
            "command_list_begin\nplay 2\ncommand_list_end"
        );
    }
}
