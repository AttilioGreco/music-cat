use std::{
    env,
    fmt::Write as _,
    io,
    net::{TcpStream, ToSocketAddrs},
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
pub use library::{Album, AlbumKey, PlaylistTrack, Track};
use protocol::{Connection, Error, Fields, Result, outputs, quote};
pub use protocol::{Output, Playback, Song, Status};

const TIMEOUT: Duration = Duration::from_secs(2);
const DISCOVERY_TIMEOUT: Duration = Duration::from_secs(5);
const DISCOVER_COMMAND: &str = "mcat_discover";
// The daemon abandons a stuck cover read after 10 s; waiting less would drop the connection.
const COVER_TIMEOUT: Duration = Duration::from_secs(12);
const IDLE_TIMEOUT: Duration = Duration::from_secs(1);
const FIRST_RETRY: Duration = Duration::from_millis(250);
const MAX_RETRY: Duration = Duration::from_secs(5);

struct Config {
    host: String,
    port: u16,
}

impl Config {
    fn from_env() -> Self {
        Self {
            host: env::var("MPD_HOST").unwrap_or_else(|_| "127.0.0.1".into()),
            port: env::var("MPD_PORT")
                .ok()
                .and_then(|port| port.parse().ok())
                .unwrap_or(6600),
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
    running: Arc<AtomicBool>,
}

impl Client {
    pub fn spawn(repaint: impl Fn() + Send + 'static) -> io::Result<Self> {
        let config = Arc::new(Config::from_env());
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
    WatchPlaylist(String),
    PlayPlaylist {
        name: String,
        mode: PlaylistPlay,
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
    FetchCover(AlbumKey),
    QueueAlbum {
        key: AlbumKey,
        mode: AlbumQueue,
    },
}

pub enum PlaylistPlay {
    All,
    From(usize),
    Shuffled,
}

pub enum AlbumQueue {
    Play,
    PlayFrom(String),
    Append,
}

pub enum Event {
    Connected {
        can_discover: bool,
    },
    Disconnected,
    Playback(Status, Song, Instant),
    Playlists(Vec<String>),
    /// Contents of the watched playlist; `None` once it no longer exists.
    Playlist(String, Option<Vec<PlaylistTrack>>),
    Outputs(Vec<Output>),
    Albums(Arc<Vec<Album>>),
    Cover(AlbumKey, Option<Cover>),
    DiscoveryFinished,
    Error(String),
}

enum Request {
    Action(Action),
    Refresh(Refresh),
}

#[derive(Default)]
struct Refresh {
    playback: bool,
    playlists: bool,
    playlist: bool,
    outputs: bool,
    database: bool,
}

impl Refresh {
    const STATUS: Self = Self {
        playback: true,
        playlists: true,
        playlist: true,
        outputs: true,
        database: false,
    };
    const PLAYLISTS: Self = Self {
        playback: false,
        playlists: true,
        playlist: true,
        outputs: false,
        database: false,
    };

    fn changes(fields: &Fields) -> Self {
        let mut refresh = Self::default();
        for change in fields.values("changed") {
            match change {
                "player" | "mixer" | "options" => refresh.playback = true,
                "stored_playlist" => {
                    refresh.playlists = true;
                    refresh.playlist = true;
                }
                "database" => refresh.database = true,
                "output" => {
                    refresh.outputs = true;
                    refresh.playback = true;
                }
                _ => {}
            }
        }
        refresh
    }

    fn run(
        self,
        conn: &mut Connection,
        albums: &mut Arc<Vec<Album>>,
        watched: Option<&str>,
        publish: &impl Fn(Event),
    ) -> Result<()> {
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
        if self.playlist
            && let Some(name) = watched
        {
            let quoted =
                quote(name).ok_or(Error::Argument("Playlist names must fit on one line"))?;
            match conn.command(&format!("listplaylistinfo {quoted}")) {
                Ok(fields) => publish(Event::Playlist(
                    name.to_owned(),
                    Some(library::playlist_tracks(&fields, albums)),
                )),
                Err(Error::Ack(_)) => publish(Event::Playlist(name.to_owned(), None)),
                Err(error) => return Err(error),
            }
        }
        if self.outputs {
            publish(Event::Outputs(outputs(&conn.command("outputs")?)));
        }
        if self.database {
            *albums = Arc::new(library::albums(&conn.command("listallinfo")?));
            publish(Event::Albums(Arc::clone(albums)));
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
    while running.load(Ordering::Relaxed) {
        let mut session = || -> Result<()> {
            let mut conn = config.connect()?;
            let mut albums = Arc::default();
            let mut can_discover = false;
            report_ack(
                conn.command("commands").map(|fields| {
                    can_discover = fields
                        .values("command")
                        .any(|name| name == DISCOVER_COMMAND);
                }),
                &publish,
            )?;
            // Fewer round trips, especially when the server reopens the audio file for each chunk.
            if let Err(error) = conn.command("binarylimit 131072")
                && !matches!(error, Error::Ack(_))
            {
                return Err(error);
            }
            publish(Event::Connected { can_discover });
            let initial = Refresh {
                database: true,
                ..Refresh::STATUS
            };
            report_ack(
                initial.run(&mut conn, &mut albums, watched.as_deref(), &publish),
                &publish,
            )?;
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
                            refresh.run(&mut conn, &mut albums, watched.as_deref(), &publish),
                            &publish,
                        )?;
                    }
                    Ok(Request::Action(action)) => {
                        let refresh = action.refresh();
                        let discovering = matches!(action, Action::Discover);
                        let result = action.run(&mut conn, &albums, &publish);
                        let should_refresh = result.is_ok() || !discovering;
                        report_ack(result, &publish)?;
                        if should_refresh {
                            report_ack(
                                refresh.run(&mut conn, &mut albums, watched.as_deref(), &publish),
                                &publish,
                            )?;
                        }
                        if discovering {
                            publish(Event::DiscoveryFinished);
                        }
                    }
                    Ok(Request::Refresh(refresh)) => {
                        report_ack(
                            refresh.run(&mut conn, &mut albums, watched.as_deref(), &publish),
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

fn idle_loop(config: &Config, requests: &Sender<Request>, running: &AtomicBool) {
    let mut delay = FIRST_RETRY;
    while running.load(Ordering::Relaxed) {
        let mut subscribed = false;
        let mut session = || -> Result<()> {
            let mut conn = config.connect()?;
            conn.set_read_timeout(IDLE_TIMEOUT)?;
            while running.load(Ordering::Relaxed) {
                conn.write_command(
                    "idle player mixer options playlist stored_playlist output database",
                )?;
                if !subscribed {
                    requests
                        .send(Request::Refresh(Refresh::STATUS))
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
            Self::FetchCover(_) | Self::WatchPlaylist(_) => Refresh::default(),
            Self::CreatePlaylist { .. }
            | Self::RenamePlaylist { .. }
            | Self::DeletePlaylist(_)
            | Self::AddToPlaylist { .. }
            | Self::RemoveFromPlaylist { .. }
            | Self::MoveInPlaylist { .. } => Refresh::PLAYLISTS,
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

    fn run(self, conn: &mut Connection, albums: &[Album], publish: &impl Fn(Event)) -> Result<()> {
        let command = match self {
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
            Self::Discover => {
                // The daemon can spend up to three seconds probing speakers before it replies.
                conn.set_read_timeout(DISCOVERY_TIMEOUT)?;
                let result = conn.command(DISCOVER_COMMAND);
                conn.set_read_timeout(TIMEOUT)?;
                return result.map(|_| ());
            }
            Self::WatchPlaylist(_) => return Ok(()),
            Self::PlayPlaylist { name, mode } => {
                let name = playlist_name(&name)?;
                let mut list = format!("command_list_begin\nclear\nload {name}\n");
                match mode {
                    PlaylistPlay::All => list.push_str("play\n"),
                    PlaylistPlay::From(index) => {
                        let _ = writeln!(list, "play {index}");
                    }
                    PlaylistPlay::Shuffled => list.push_str("shuffle\nplay\n"),
                }
                list.push_str("command_list_end");
                list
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
            Self::QueueAlbum { key, mode } => {
                let album = albums
                    .iter()
                    .find(|album| album.key == key)
                    .ok_or(Error::Argument("This album is no longer in the library"))?;
                return queue_album(conn, album, mode);
            }
            Self::FetchCover(key) => {
                conn.set_read_timeout(COVER_TIMEOUT)?;
                let result = albums
                    .iter()
                    .find(|album| album.key == key)
                    .map_or(Ok(None), |album| cover::fetch(conn, album));
                conn.set_read_timeout(TIMEOUT)?;
                // An album the daemon cannot read art for just shows the placeholder;
                // only a broken connection is worth reporting.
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

fn playlist_name(name: &str) -> Result<String> {
    quote(name).ok_or(Error::Argument("Playlist names must fit on one line"))
}

fn queue_album(conn: &mut Connection, album: &Album, mode: AlbumQueue) -> Result<()> {
    let play = match mode {
        AlbumQueue::Play => Some("play".to_owned()),
        AlbumQueue::PlayFrom(file) => {
            let index = album
                .tracks
                .iter()
                .position(|track| track.file == file)
                .ok_or(Error::Argument("This track is no longer on the album"))?;
            Some(format!("play {index}"))
        }
        AlbumQueue::Append => None,
    };
    let mut list = String::from("command_list_begin\n");
    if play.is_some() {
        list.push_str("clear\n");
    }
    for track in &album.tracks {
        let file = quote(&track.file).ok_or(Error::Argument("Invalid track URI"))?;
        let _ = writeln!(list, "add {file}");
    }
    if let Some(play) = play {
        let _ = writeln!(list, "{play}");
    }
    list.push_str("command_list_end");
    conn.command(&list)?;
    Ok(())
}

#[cfg(test)]
pub(crate) fn test_library(response: &str) -> Vec<Album> {
    let fields = protocol::read_response(&mut response.as_bytes(), None).unwrap();
    library::albums(&fields)
}
