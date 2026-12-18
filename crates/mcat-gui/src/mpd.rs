use std::{
    env, io,
    net::{TcpStream, ToSocketAddrs},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc::{self, Receiver, Sender},
    },
    thread,
    time::{Duration, Instant},
};

mod protocol;

use protocol::{Connection, Error, Fields, Result, outputs, quote};
pub use protocol::{Output, Playback, Song, Status};

const TIMEOUT: Duration = Duration::from_secs(2);
const DISCOVERY_TIMEOUT: Duration = Duration::from_secs(5);
const DISCOVER_COMMAND: &str = "mcat_discover";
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
    SavePlaylist(String),
}

pub enum Event {
    Connected { can_discover: bool },
    Disconnected,
    Playback(Status, Song, Instant),
    Playlists(Vec<String>),
    Outputs(Vec<Output>),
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
    outputs: bool,
}

impl Refresh {
    const ALL: Self = Self {
        playback: true,
        playlists: true,
        outputs: true,
    };

    fn changes(fields: &Fields) -> Self {
        let mut refresh = Self::default();
        for change in fields.values("changed") {
            match change {
                "player" | "mixer" | "options" => refresh.playback = true,
                "stored_playlist" => refresh.playlists = true,
                "output" => {
                    refresh.outputs = true;
                    refresh.playback = true;
                }
                _ => {}
            }
        }
        refresh
    }

    fn run(self, conn: &mut Connection, publish: &impl Fn(Event)) -> Result<()> {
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
    while running.load(Ordering::Relaxed) {
        let mut session = || -> Result<()> {
            let mut conn = config.connect()?;
            let mut can_discover = false;
            report_ack(
                conn.command("commands").map(|fields| {
                    can_discover = fields
                        .values("command")
                        .any(|name| name == DISCOVER_COMMAND);
                }),
                &publish,
            )?;
            publish(Event::Connected { can_discover });
            report_ack(Refresh::ALL.run(&mut conn, &publish), &publish)?;
            delay = FIRST_RETRY;
            while running.load(Ordering::Relaxed) {
                match inbox.recv_timeout(IDLE_TIMEOUT) {
                    Ok(Request::Action(action)) => {
                        let refresh = action.refresh();
                        let discovering = matches!(action, Action::Discover);
                        let result = action.run(&mut conn);
                        let should_refresh = result.is_ok() || !discovering;
                        report_ack(result, &publish)?;
                        if should_refresh {
                            report_ack(refresh.run(&mut conn, &publish), &publish)?;
                        }
                        if discovering {
                            publish(Event::DiscoveryFinished);
                        }
                    }
                    Ok(Request::Refresh(refresh)) => {
                        report_ack(refresh.run(&mut conn, &publish), &publish)?;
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
                conn.write_command("idle player mixer options playlist stored_playlist output")?;
                if !subscribed {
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
            let _ = requests.send(Request::Refresh(Refresh::ALL));
            delay = FIRST_RETRY;
        }
        thread::sleep(delay);
        delay = (delay * 2).min(MAX_RETRY);
    }
}

impl Action {
    fn refresh(&self) -> Refresh {
        match self {
            Self::SavePlaylist(_) => Refresh {
                playlists: true,
                ..Refresh::default()
            },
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

    fn run(self, conn: &mut Connection) -> Result<()> {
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
            Self::SavePlaylist(name) => {
                let name =
                    quote(&name).ok_or(Error::Argument("Playlist names must fit on one line"))?;
                format!("save {name}")
            }
            Self::Output(id) => {
                let available = outputs(&conn.command("outputs")?);
                conn.command(&format!("enableoutput {id}"))?;
                for output in available.into_iter().filter(|output| output.id != id) {
                    conn.command(&format!("disableoutput {}", output.id))?;
                }
                return Ok(());
            }
        };
        conn.command(&command)?;
        Ok(())
    }
}
