use std::{
    collections::BTreeSet,
    net::{IpAddr, SocketAddr},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use anyhow::{Context, Result, ensure};
use axum::{
    body::Bytes,
    http::{Method, Request, StatusCode},
};
use http_body_util::{BodyExt, Full, Limited};
use hyper_util::{
    client::legacy::{Client, connect::HttpConnector},
    rt::TokioExecutor,
};
use mcat_core::Track;
use quick_xml::{Reader, escape, events::Event};
use tokio::{
    net::UdpSocket,
    sync::mpsc::{self, UnboundedSender},
    task::JoinHandle,
    time::{Instant as TokioInstant, MissedTickBehavior, interval_at, timeout, timeout_at},
};

use crate::{
    http::{Media, extension, local_ip_towards},
    output::{Output, OutputEvent},
};

const ZONE_PLAYER: &str = "urn:schemas-upnp-org:device:ZonePlayer:1";
const AV_TRANSPORT: &str = "AVTransport";
const RENDERING_CONTROL: &str = "RenderingControl";
const POLL_INTERVAL: Duration = Duration::from_secs(1);

async fn discover(deadline: TokioInstant) -> Result<BTreeSet<IpAddr>> {
    let socket = timeout_at(deadline, UdpSocket::bind("0.0.0.0:0")).await??;
    let request = format!(
        "M-SEARCH * HTTP/1.1\r\nHOST: 239.255.255.250:1900\r\nMAN: \"ssdp:discover\"\r\nMX: 2\r\nST: {ZONE_PLAYER}\r\n\r\n"
    );
    timeout_at(
        deadline,
        socket.send_to(request.as_bytes(), "239.255.255.250:1900"),
    )
    .await??;
    let mut found = BTreeSet::new();
    let mut buf = [0; 4096];
    let deadline = deadline.min(TokioInstant::now() + Duration::from_secs(2));
    while let Ok(result) = timeout_at(deadline, socket.recv_from(&mut buf)).await {
        let (len, peer) = result?;
        let Ok(response) = std::str::from_utf8(&buf[..len]) else {
            continue;
        };
        if response.starts_with("HTTP/1.1 200 ")
            && response
                .lines()
                .filter_map(|line| line.split_once(':'))
                .any(|(key, value)| key.eq_ignore_ascii_case("ST") && value.trim() == ZONE_PLAYER)
        {
            found.insert(peer.ip());
        }
    }
    Ok(found)
}

pub(crate) struct Speaker {
    soap: Soap,
    host: IpAddr,
    name: String,
}

impl Speaker {
    pub(crate) fn ip(&self) -> IpAddr {
        self.soap.peer.ip()
    }

    #[cfg(test)]
    pub(crate) fn fake(ip: IpAddr, name: &str) -> Self {
        Self {
            soap: Soap {
                peer: SocketAddr::new(ip, 1400),
                client: Client::builder(TokioExecutor::new()).build_http(),
            },
            host: IpAddr::V4(std::net::Ipv4Addr::LOCALHOST),
            name: name.to_owned(),
        }
    }
}

pub(crate) async fn speakers(addresses: Option<Vec<IpAddr>>) -> Vec<Speaker> {
    let deadline = TokioInstant::now() + Duration::from_secs(3);
    let addresses = match addresses {
        Some(addresses) => addresses.into_iter().collect(),
        None => match discover(deadline).await {
            Ok(found) => found,
            Err(error) => {
                tracing::warn!(%error, "Sonos discovery failed");
                return Vec::new();
            }
        },
    };
    let client = Client::builder(TokioExecutor::new()).build_http();
    let mut probes = tokio::task::JoinSet::new();
    for ip in addresses {
        let soap = Soap {
            peer: SocketAddr::new(ip, 1400),
            client: client.clone(),
        };
        probes.spawn(async move {
            match soap.speaker(deadline).await {
                Ok(speaker) => Some(speaker),
                Err(error) => {
                    tracing::warn!(%ip, %error, "Cannot add Sonos output");
                    None
                }
            }
        });
    }
    let mut speakers: Vec<_> = probes.join_all().await.into_iter().flatten().collect();
    speakers.sort_by_key(|speaker| speaker.soap.peer);
    speakers
}

struct Soap {
    peer: SocketAddr,
    client: Client<HttpConnector, Full<Bytes>>,
}

impl Soap {
    async fn speaker(self, deadline: TokioInstant) -> Result<Speaker> {
        let host = local_ip_towards(self.peer)?;
        let request = Request::get(format!("http://{}/xml/device_description.xml", self.peer))
            .body(Full::default())?;
        let (status, body) = timeout_at(deadline, self.request(request))
            .await
            .context("Sonos device description timed out")??;
        ensure!(
            status.is_success(),
            "device description returned HTTP {status}"
        );
        let name = field(&body, "roomName")?.context("missing roomName")?;
        let name = name.trim().replace(['\r', '\n'], " ");
        ensure!(!name.is_empty(), "empty roomName");
        Ok(Speaker {
            soap: self,
            host,
            name,
        })
    }

    async fn request(&self, request: Request<Full<Bytes>>) -> Result<(StatusCode, String)> {
        timeout(Duration::from_secs(3), async {
            let response = self.client.request(request).await?;
            let status = response.status();
            let body = Limited::new(response.into_body(), 256 * 1024)
                .collect()
                .await
                .map_err(anyhow::Error::from_boxed)?
                .to_bytes();
            Ok((status, String::from_utf8(body.to_vec())?))
        })
        .await
        .context("Sonos request timed out")?
    }

    async fn action(&self, service: &str, action: &str, args: &[(&str, &str)]) -> Result<Reply> {
        let namespace = format!("urn:schemas-upnp-org:service:{service}:1");
        let request = Request::builder()
            .method(Method::POST)
            .uri(format!(
                "http://{}/MediaRenderer/{service}/Control",
                self.peer
            ))
            .header("Content-Type", "text/xml; charset=\"utf-8\"")
            .header("SOAPACTION", format!("\"{namespace}#{action}\""))
            .body(Full::new(envelope(&namespace, action, args).into()))?;
        let (status, body) = self
            .request(request)
            .await
            .with_context(|| format!("{action} failed"))?;
        if field(&body, "Fault")?.is_some() {
            return Ok(Reply::Fault(
                field(&body, "errorCode")?.and_then(|code| code.parse().ok()),
            ));
        }
        ensure!(status.is_success(), "{action} returned HTTP {status}");
        Ok(Reply::Success(body))
    }

    async fn transport(&self, action: &str, args: &[(&str, &str)]) -> Result<String> {
        self.action(AV_TRANSPORT, action, args).await?.body(action)
    }

    async fn play(&self, item: &Item, start: Duration) -> Result<()> {
        self.transport(
            "SetAVTransportURI",
            &[
                ("CurrentURI", &item.url),
                ("CurrentURIMetaData", &item.didl),
            ],
        )
        .await?;
        if !start.is_zero() {
            self.seek(start).await?;
        }
        self.transport("Play", &[("Speed", "1")]).await?;
        Ok(())
    }

    async fn seek(&self, pos: Duration) -> Result<()> {
        let target = seek_target(pos);
        self.transport("Seek", &[("Unit", "REL_TIME"), ("Target", &target)])
            .await?;
        Ok(())
    }

    async fn position(&self) -> Result<Position> {
        Position::parse(&self.transport("GetPositionInfo", &[]).await?)
    }

    async fn state(&self) -> Result<Transport> {
        Transport::parse(&self.transport("GetTransportInfo", &[]).await?)
    }
}

enum Reply {
    Success(String),
    Fault(Option<u16>),
}

impl Reply {
    fn body(self, action: &str) -> Result<String> {
        match self {
            Self::Success(body) => Ok(body),
            Self::Fault(code) => anyhow::bail!("{action} returned a SOAP fault ({code:?})"),
        }
    }
}

fn envelope(namespace: &str, action: &str, args: &[(&str, &str)]) -> String {
    use std::fmt::Write as _;
    let mut body = format!(
        r#"<?xml version="1.0" encoding="utf-8"?><s:Envelope xmlns:s="http://schemas.xmlsoap.org/soap/envelope/" s:encodingStyle="http://schemas.xmlsoap.org/soap/encoding/"><s:Body><u:{action} xmlns:u="{namespace}"><InstanceID>0</InstanceID>"#
    );
    for (name, value) in args {
        let _ = write!(body, "<{name}>{}</{name}>", xml_escape(value));
    }
    let _ = write!(body, "</u:{action}></s:Body></s:Envelope>");
    body
}

fn xml_escape(value: &str) -> String {
    let mut value = value.to_owned();
    value.retain(|c| matches!(c, '\t' | '\n' | '\r' | '\u{20}'..='\u{d7ff}' | '\u{e000}'..='\u{fffd}' | '\u{10000}'..='\u{10ffff}'));
    let escaped = escape::escape(value);
    if escaped.contains('\r') {
        return escaped.replace('\r', "&#13;");
    }
    escaped.into_owned()
}

fn field(xml: &str, name: &str) -> Result<Option<String>> {
    let mut reader = Reader::from_str(xml);
    loop {
        match reader.read_event()? {
            Event::Start(tag) if tag.local_name().as_ref() == name => {
                let text = reader.read_text(tag.name())?;
                return Ok(Some(escape::unescape(&text.into_inner())?.into_owned()));
            }
            Event::Empty(tag) if tag.local_name().as_ref() == name => {
                return Ok(Some(String::new()));
            }
            Event::Eof => return Ok(None),
            _ => {}
        }
    }
}

fn seek_target(pos: Duration) -> String {
    let secs = pos.as_secs();
    format!("{}:{:02}:{:02}", secs / 3600, secs / 60 % 60, secs % 60)
}

fn didl_duration(pos: Duration) -> String {
    format!("{}.{:03}", seek_target(pos), pos.subsec_millis())
}

fn parse_time(time: &str) -> Option<Duration> {
    let (hours, rest) = time.split_once(':')?;
    let (minutes, seconds) = rest.split_once(':')?;
    let hours: u64 = hours.parse().ok()?;
    let minutes: u64 = minutes.parse().ok()?;
    let seconds: f64 = seconds.parse().ok()?;
    if minutes >= 60 || !(0.0..60.0).contains(&seconds) {
        return None;
    }
    let whole = hours.checked_mul(3600)?.checked_add(minutes * 60)?;
    Duration::from_secs(whole).checked_add(Duration::try_from_secs_f64(seconds).ok()?)
}

struct Position {
    uri: String,
    elapsed: Option<Duration>,
}

impl Position {
    fn parse(xml: &str) -> Result<Self> {
        Ok(Self {
            uri: field(xml, "TrackURI")?.context("missing TrackURI")?,
            elapsed: field(xml, "RelTime")?.as_deref().and_then(parse_time),
        })
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Transport {
    Playing,
    Paused,
    Stopped,
    Other,
}

impl Transport {
    fn parse(xml: &str) -> Result<Self> {
        Ok(
            match field(xml, "CurrentTransportState")?
                .context("missing CurrentTransportState")?
                .trim()
            {
                "PLAYING" => Self::Playing,
                "PAUSED_PLAYBACK" => Self::Paused,
                "STOPPED" | "NO_MEDIA_PRESENT" => Self::Stopped,
                _ => Self::Other,
            },
        )
    }
}

#[derive(Clone)]
struct Item {
    id: i64,
    url: String,
    didl: String,
    duration: Duration,
}

impl Item {
    fn new(track: &Track, url: String) -> Self {
        let mime = match extension(&track.path).to_ascii_lowercase().as_str() {
            "flac" => "audio/flac",
            "mp3" => "audio/mpeg",
            "m4a" => "audio/mp4",
            "ogg" | "opus" => "audio/ogg",
            "wav" => "audio/wav",
            _ => "application/octet-stream",
        };
        let duration = didl_duration(track.duration);
        let title = xml_escape(track.title.as_deref().unwrap_or(&track.path));
        let artist = xml_escape(track.artist.as_deref().unwrap_or_default());
        let album = xml_escape(track.album.as_deref().unwrap_or_default());
        let resource = xml_escape(&url);
        let id = track.id;
        let didl = format!(
            r#"<DIDL-Lite xmlns="urn:schemas-upnp-org:metadata-1-0/DIDL-Lite/" xmlns:dc="http://purl.org/dc/elements/1.1/" xmlns:upnp="urn:schemas-upnp-org:metadata-1-0/upnp/"><item id="{id}" parentID="0" restricted="1"><dc:title>{title}</dc:title><upnp:artist>{artist}</upnp:artist><upnp:album>{album}</upnp:album><dc:creator>{artist}</dc:creator><upnp:class>object.item.audioItem.musicTrack</upnp:class><res protocolInfo="http-get:*:{mime}:*" duration="{duration}">{resource}</res></item></DIDL-Lite>"#
        );
        Self {
            id,
            url,
            didl,
            duration: track.duration,
        }
    }
}

#[derive(Default)]
struct Clock {
    revision: u64,
    duration: Duration,
    position: Duration,
    since: Option<Instant>,
    pending_seek: Option<(Duration, usize)>,
}

impl Clock {
    fn elapsed(&self) -> Duration {
        let running = self.since.map_or(Duration::ZERO, |start| start.elapsed());
        self.position.saturating_add(running).min(self.duration)
    }
}

enum Command {
    Active(bool),
    Play(u64, Item, Duration),
    Next(Option<Item>),
    Pause,
    Resume,
    Stop(u64),
    Seek(u64, Duration),
    Volume(u8),
}

#[derive(Default)]
struct Volume {
    confirmed: Option<u8>,
    requested: Option<(u8, usize)>,
}

pub(crate) struct SonosOutput {
    name: String,
    media: Arc<Media>,
    host: IpAddr,
    clock: Arc<Mutex<Clock>>,
    volume: Arc<Mutex<Volume>>,
    commands: UnboundedSender<Command>,
    worker: JoinHandle<()>,
}

impl SonosOutput {
    pub(crate) fn new(
        speaker: Speaker,
        media: Arc<Media>,
        events: UnboundedSender<OutputEvent>,
        transitions: Arc<Mutex<()>>,
    ) -> Self {
        let (commands, rx) = mpsc::unbounded_channel();
        let clock = Arc::new(Mutex::new(Clock::default()));
        let volume = Arc::default();
        let worker = tokio::spawn(
            Worker {
                soap: speaker.soap,
                clock: Arc::clone(&clock),
                volume: Arc::clone(&volume),
                transitions,
                events,
                current: None,
                next: None,
                armed: None,
                previously_armed: Vec::new(),
                supports_next: true,
                active: false,
                state: Transport::Stopped,
                revision: 0,
            }
            .run(rx),
        );
        Self {
            name: speaker.name,
            host: speaker.host,
            media,
            clock,
            volume,
            commands,
            worker,
        }
    }

    fn send(&self, command: Command) -> Result<()> {
        self.commands
            .send(command)
            .map_err(|_| anyhow::anyhow!("Sonos worker exited"))
    }

    fn item(&self, track: &Track) -> Item {
        Item::new(track, self.media.track_url(self.host, track))
    }

    fn replace(
        &self,
        duration: Duration,
        position: Duration,
        command: impl FnOnce(u64) -> Command,
    ) -> Result<()> {
        let mut clock = self.clock.lock().unwrap();
        let revision = clock.revision.wrapping_add(1);
        self.send(command(revision))?;
        *clock = Clock {
            revision,
            duration,
            position,
            ..Clock::default()
        };
        Ok(())
    }
}

impl Drop for SonosOutput {
    fn drop(&mut self) {
        self.worker.abort();
    }
}

impl Output for SonosOutput {
    fn name(&self) -> &str {
        &self.name
    }

    fn set_active(&mut self, active: bool) {
        if let Err(error) = self.send(Command::Active(active)) {
            tracing::warn!(%error, "Cannot change Sonos output activation");
        }
    }

    fn play(&mut self, track: &Track, start: Duration) -> Result<()> {
        let item = self.item(track);
        self.replace(item.duration, start, |revision| {
            Command::Play(revision, item, start)
        })
    }

    fn set_next(&mut self, track: Option<&Track>) -> Result<()> {
        self.send(Command::Next(track.map(|track| self.item(track))))
    }

    fn pause(&mut self) -> Result<()> {
        self.send(Command::Pause)
    }

    fn resume(&mut self) -> Result<()> {
        self.send(Command::Resume)
    }

    fn stop(&mut self) -> Result<()> {
        self.replace(Duration::ZERO, Duration::ZERO, Command::Stop)
    }

    fn seek(&mut self, pos: Duration) -> Result<()> {
        let mut clock = self.clock.lock().unwrap();
        let pos = pos.min(clock.duration);
        self.send(Command::Seek(clock.revision, pos))?;
        clock.pending_seek = Some((pos, clock.pending_seek.map_or(1, |(_, count)| count + 1)));
        Ok(())
    }

    fn elapsed(&self) -> Duration {
        let clock = self.clock.lock().unwrap();
        clock
            .pending_seek
            .map_or_else(|| clock.elapsed(), |(pos, _)| pos)
    }

    fn volume(&self) -> Option<u8> {
        let volume = self.volume.lock().unwrap();
        volume
            .requested
            .map(|(percent, _)| percent)
            .or(volume.confirmed)
    }

    fn set_volume(&mut self, percent: u8) {
        let mut volume = self.volume.lock().unwrap();
        if let Err(error) = self.send(Command::Volume(percent)) {
            tracing::warn!(%error, "Cannot set Sonos volume");
        } else {
            volume.requested = Some((percent, volume.requested.map_or(1, |(_, count)| count + 1)));
        }
    }
}

struct Worker {
    soap: Soap,
    clock: Arc<Mutex<Clock>>,
    volume: Arc<Mutex<Volume>>,
    transitions: Arc<Mutex<()>>,
    events: UnboundedSender<OutputEvent>,
    current: Option<Item>,
    next: Option<Item>,
    armed: Option<Item>,
    previously_armed: Vec<Item>,
    supports_next: bool,
    active: bool,
    state: Transport,
    revision: u64,
}

impl Worker {
    async fn run(mut self, mut commands: mpsc::UnboundedReceiver<Command>) {
        let mut ticks = interval_at(tokio::time::Instant::now() + POLL_INTERVAL, POLL_INTERVAL);
        ticks.set_missed_tick_behavior(MissedTickBehavior::Delay);
        loop {
            let result = tokio::select! {
                biased;
                command = commands.recv() => {
                    let Some(command) = command else { return };
                    self.command(command).await
                }
                _ = ticks.tick(), if self.active || self.current.is_some() => {
                    let playback = if self.current.is_some() {
                        self.poll(&commands).await
                    } else {
                        Ok(())
                    };
                    let volume = if self.active && commands.is_empty() {
                        self.refresh_volume().await
                    } else {
                        Ok(())
                    };
                    playback.and(volume)
                }
            };
            if let Err(error) = result {
                tracing::warn!(peer = %self.soap.peer, error = %format_args!("{error:#}"), "Sonos request failed");
            }
        }
    }

    async fn refresh_volume(&self) -> Result<()> {
        let body = self
            .soap
            .action(RENDERING_CONTROL, "GetVolume", &[("Channel", "Master")])
            .await?
            .body("GetVolume")?;
        let volume = field(&body, "CurrentVolume")?
            .and_then(|value| value.parse::<u8>().ok())
            .filter(|&value| value <= 100)
            .context("invalid Sonos volume")?;
        self.volume.lock().unwrap().confirmed = Some(volume);
        Ok(())
    }

    fn update_clock(&self, position: Option<Duration>) {
        let mut clock = self.clock.lock().unwrap();
        if clock.revision != self.revision {
            return;
        }
        let duration = self
            .current
            .as_ref()
            .map_or(Duration::ZERO, |item| item.duration);
        *clock = Clock {
            revision: self.revision,
            duration,
            position: position.unwrap_or_else(|| clock.elapsed()).min(duration),
            since: (self.state == Transport::Playing).then(Instant::now),
            pending_seek: clock.pending_seek,
        };
    }

    async fn start(&mut self, item: Item, start: Duration, advanced: bool) {
        let result = self.soap.play(&item, start).await;
        let transitions = Arc::clone(&self.transitions);
        let _transition = transitions.lock().unwrap();
        let id = item.id;
        self.state = if result.is_ok() {
            Transport::Playing
        } else {
            Transport::Stopped
        };
        self.current = result.as_ref().ok().map(|_| item);
        self.update_clock(Some(start));
        if self.clock.lock().unwrap().revision != self.revision {
            return;
        }
        let event = match result {
            Err(error) => Some(OutputEvent::Error(format!(
                "Sonos {}: {error:#}",
                self.soap.peer
            ))),
            Ok(()) if advanced => Some(OutputEvent::Started(id)),
            Ok(()) => None,
        };
        if let Some(event) = event {
            let _ = self.events.send(event);
        }
    }

    async fn command(&mut self, command: Command) -> Result<()> {
        match command {
            Command::Active(active) => {
                self.active = active;
                if active {
                    self.refresh_volume().await?;
                }
            }
            Command::Play(revision, item, start) => {
                self.revision = revision;
                self.next = None;
                self.armed = None;
                self.previously_armed.clear();
                self.start(item, start, false).await;
            }
            Command::Next(next) => {
                self.next = next;
                if self.supports_next && self.current.is_some() {
                    let candidate = self
                        .next
                        .as_ref()
                        // Equal URLs cannot identify a gapless transition in GetPositionInfo.
                        .filter(|next| {
                            self.current
                                .as_ref()
                                .is_some_and(|item| item.url != next.url)
                        });
                    let (uri, didl) =
                        candidate.map_or(("", ""), |item| (item.url.as_str(), item.didl.as_str()));
                    let reply = self
                        .soap
                        .action(
                            AV_TRANSPORT,
                            "SetNextAVTransportURI",
                            &[("NextURI", uri), ("NextURIMetaData", didl)],
                        )
                        .await?;
                    if let Reply::Fault(code) = reply {
                        self.supports_next = false;
                        tracing::warn!(peer = %self.soap.peer, ?code, "Sonos rejected SetNextAVTransportURI, using software track transitions");
                    } else {
                        let previous = std::mem::replace(&mut self.armed, candidate.cloned());
                        if let Some(previous) = previous
                            && previous.url != uri
                            && !self
                                .previously_armed
                                .iter()
                                .any(|item| item.url == previous.url)
                        {
                            self.previously_armed.push(previous);
                        }
                    }
                }
            }
            Command::Pause if self.current.is_some() => {
                self.state = Transport::Paused;
                self.update_clock(None);
                self.soap.transport("Pause", &[]).await?;
            }
            Command::Resume if self.current.is_some() => {
                self.state = Transport::Playing;
                self.update_clock(None);
                self.soap.transport("Play", &[("Speed", "1")]).await?;
            }
            Command::Stop(revision) => {
                self.revision = revision;
                self.next = None;
                self.armed = None;
                self.previously_armed.clear();
                self.state = Transport::Stopped;
                if let Err(error) = self.soap.transport("Stop", &[]).await {
                    tracing::error!(peer = %self.soap.peer, error = %format_args!("{error:#}"), "Cannot stop Sonos, retrying");
                    if let Err(error) = self.soap.transport("Stop", &[]).await {
                        tracing::error!(peer = %self.soap.peer, error = %format_args!("{error:#}"), "Cannot stop Sonos after retry");
                    }
                }
                self.current = None;
                self.update_clock(Some(Duration::ZERO));
            }
            Command::Seek(revision, pos) => {
                let result = if self.current.is_some() {
                    self.soap.seek(pos).await
                } else {
                    Ok(())
                };
                {
                    let mut clock = self.clock.lock().unwrap();
                    if clock.revision == revision {
                        if result.is_ok() {
                            clock.position = Duration::from_secs(pos.as_secs());
                            clock.since = (self.state == Transport::Playing).then(Instant::now);
                        }
                        if let Some((latest, count)) = clock.pending_seek {
                            clock.pending_seek = (count > 1).then_some((latest, count - 1));
                        }
                    }
                }
                result?;
            }
            Command::Volume(percent) => {
                let result = self
                    .soap
                    .action(
                        RENDERING_CONTROL,
                        "SetVolume",
                        &[
                            ("Channel", "Master"),
                            ("DesiredVolume", &percent.to_string()),
                        ],
                    )
                    .await
                    .and_then(|reply| reply.body("SetVolume"));
                let mut volume = self.volume.lock().unwrap();
                if result.is_ok() {
                    volume.confirmed = Some(percent);
                }
                if let Some((latest, count)) = volume.requested {
                    volume.requested = (count > 1).then_some((latest, count - 1));
                }
                result?;
            }
            _ => {}
        }
        Ok(())
    }

    async fn poll(&mut self, commands: &mpsc::UnboundedReceiver<Command>) -> Result<()> {
        let position = self.soap.position().await?;
        let state = self.soap.state().await?;
        let next = {
            let transitions = Arc::clone(&self.transitions);
            let _transition = transitions.lock().unwrap();
            // The samples precede any newly queued command. Let the command win.
            if !commands.is_empty() || state == Transport::Other {
                return Ok(());
            }
            let current = self.current.as_ref().expect("polling a track");
            // ponytail: A sub-second successor can start and end between polls.
            let matches_uri = |item: &Item| position.uri == item.url && item.url != current.url;
            let armed_current = self.armed.as_ref().is_some_and(matches_uri);
            let advanced = if armed_current {
                self.armed.take()
            } else {
                self.previously_armed
                    .iter()
                    .find(|item| matches_uri(item))
                    .cloned()
            };
            let owns_uri = position.uri == current.url
                || advanced.is_some()
                || (position.uri.is_empty() && state == Transport::Stopped);
            self.previously_armed.clear();
            let ended = state == Transport::Stopped
                && owns_uri
                && advanced.is_none()
                && !(self.supports_next && self.armed.is_some())
                && current
                    .duration
                    .saturating_sub(self.clock.lock().unwrap().elapsed())
                    <= Duration::from_secs(3);
            let switched = advanced.is_some();
            if let Some(item) = advanced {
                if self.next.as_ref().is_some_and(|next| next.url == item.url) {
                    self.next = None;
                }
                let id = item.id;
                self.current = Some(item);
                let _ = self.events.send(OutputEvent::Started(id));
            }
            if !owns_uri || state == Transport::Stopped {
                self.current = None;
                self.armed = None;
                self.state = Transport::Stopped;
                self.update_clock(Some(Duration::ZERO));
                let next = self.next.take().filter(|_| ended);
                if next.is_none() {
                    let _ = self.events.send(if ended {
                        OutputEvent::Finished
                    } else {
                        OutputEvent::Stopped
                    });
                }
                next
            } else {
                let changed = self.state != state;
                self.state = state;
                self.update_clock(position.elapsed.or(switched.then_some(Duration::ZERO)));
                if state == Transport::Paused && (changed || switched) {
                    let _ = self.events.send(OutputEvent::Paused);
                } else if state == Transport::Playing && changed && !switched {
                    let _ = self.events.send(OutputEvent::Resumed);
                }
                None
            }
        };
        if let Some(next) = next {
            // Commands queued during the start, including Pause, run against the new item.
            self.start(next, Duration::ZERO, true).await;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{Router, extract::State, http::HeaderMap, routing::post};
    use tokio::net::TcpListener;

    const AV_NAMESPACE: &str = "urn:schemas-upnp-org:service:AVTransport:1";
    const SPECIAL_TITLE: &str = "AC/DC <Live> & \"Friends\"";

    fn track(id: i64) -> Track {
        Track {
            id,
            path: format!("{id}.flac"),
            mtime: 0,
            title: Some(SPECIAL_TITLE.to_owned()),
            artist: Some("One & Two".to_owned()),
            album: None,
            album_artist: None,
            genre: None,
            date: None,
            track_no: None,
            disc_no: None,
            duration: Duration::from_millis(65_234),
        }
    }

    fn position_response(uri: &str, relative: &str) -> String {
        format!(
            r#"<?xml version="1.0" encoding="utf-8"?>
<s:Envelope xmlns:s="http://schemas.xmlsoap.org/soap/envelope/" s:encodingStyle="http://schemas.xmlsoap.org/soap/encoding/">
<s:Body><u:GetPositionInfoResponse xmlns:u="{AV_NAMESPACE}">
<Track>1</Track><TrackDuration>0:01:05</TrackDuration><TrackMetaData></TrackMetaData>
<TrackURI>{uri}</TrackURI><RelTime>{relative}</RelTime><AbsTime>NOT_IMPLEMENTED</AbsTime>
<RelCount>2147483647</RelCount><AbsCount>2147483647</AbsCount>
</u:GetPositionInfoResponse></s:Body></s:Envelope>"#
        )
    }

    fn transport_response(state: &str) -> String {
        format!(
            r#"<?xml version="1.0" encoding="utf-8"?>
<s:Envelope xmlns:s="http://schemas.xmlsoap.org/soap/envelope/" s:encodingStyle="http://schemas.xmlsoap.org/soap/encoding/">
<s:Body><u:GetTransportInfoResponse xmlns:u="{AV_NAMESPACE}">
<CurrentTransportState>{state}</CurrentTransportState><CurrentTransportStatus>OK</CurrentTransportStatus>
<CurrentSpeed>1</CurrentSpeed></u:GetTransportInfoResponse></s:Body></s:Envelope>"#
        )
    }

    #[test]
    fn sonos_escapes_didl_and_soap() -> Result<()> {
        let uri = "http://127.0.0.1/track/1.flac?a=1&b=2";
        let item = Item::new(&track(1), uri.to_owned());
        let soap = envelope(
            AV_NAMESPACE,
            "SetAVTransportURI",
            &[
                ("CurrentURI", &item.url),
                ("CurrentURIMetaData", &item.didl),
            ],
        );
        assert!(soap.starts_with(
            r#"<?xml version="1.0" encoding="utf-8"?><s:Envelope xmlns:s="http://schemas.xmlsoap.org/soap/envelope/" s:encodingStyle="http://schemas.xmlsoap.org/soap/encoding/"><s:Body><u:SetAVTransportURI xmlns:u="urn:schemas-upnp-org:service:AVTransport:1"><InstanceID>0</InstanceID>"#
        ));
        assert!(
            soap.ends_with("</CurrentURIMetaData></u:SetAVTransportURI></s:Body></s:Envelope>")
        );
        assert!(soap.contains("AC/DC &amp;lt;Live&amp;gt; &amp;amp; &amp;quot;Friends&amp;quot;"));
        assert_eq!(field(&soap, "CurrentURI")?.as_deref(), Some(uri));

        let didl = field(&soap, "CurrentURIMetaData")?.context("missing DIDL")?;
        assert_eq!(didl, item.didl);
        assert!(didl.contains(r#"protocolInfo="http-get:*:audio/flac:*" duration="0:01:05.234""#));
        assert_eq!(field(&didl, "title")?.as_deref(), Some(SPECIAL_TITLE));
        assert_eq!(field(&didl, "creator")?.as_deref(), Some("One & Two"));
        assert_eq!(field(&didl, "res")?.as_deref(), Some(uri));
        assert_eq!(xml_escape("a\0\u{ffff}b"), "ab");
        Ok(())
    }

    #[test]
    fn sonos_parses_poll_responses_and_formats_time() -> Result<()> {
        let uri = "http://127.0.0.1/track/1.flac?a=1&amp;b=2";
        let position = Position::parse(&position_response(uri, "1:02:03.456"))?;
        assert_eq!(position.uri, "http://127.0.0.1/track/1.flac?a=1&b=2");
        let elapsed = position.elapsed.context("missing elapsed")?;
        assert_eq!(elapsed, Duration::from_millis(3_723_456));
        assert_eq!(seek_target(elapsed), "1:02:03");
        assert_eq!(didl_duration(elapsed), "1:02:03.456");
        assert_eq!(didl_duration(Duration::ZERO), "0:00:00.000");
        let stopped = Position::parse(&position_response("", "NOT_IMPLEMENTED"))?;
        assert!(stopped.uri.is_empty());
        assert_eq!(stopped.elapsed, None);
        for (state, expected) in [
            ("PLAYING", Transport::Playing),
            ("PAUSED_PLAYBACK", Transport::Paused),
            ("STOPPED", Transport::Stopped),
            ("TRANSITIONING", Transport::Other),
        ] {
            assert_eq!(Transport::parse(&transport_response(state))?, expected);
        }
        Ok(())
    }

    #[derive(Clone)]
    struct Fake {
        actions: UnboundedSender<String>,
        uri: Arc<Mutex<String>>,
        state: Arc<Mutex<&'static str>>,
        fail_stop: Arc<Mutex<bool>>,
    }

    async fn control(State(fake): State<Fake>, headers: HeaderMap) -> String {
        let action = headers["SOAPACTION"].to_str().unwrap();
        let _ = fake.actions.send(action.to_owned());
        let action = action.trim_matches('"').split_once('#').unwrap().1;
        match action {
            "GetPositionInfo" => position_response(&fake.uri.lock().unwrap(), "0:01:04"),
            "GetTransportInfo" => transport_response(*fake.state.lock().unwrap()),
            "GetVolume" => {
                "<GetVolumeResponse><CurrentVolume>37</CurrentVolume></GetVolumeResponse>".into()
            }
            "Stop" if std::mem::take(&mut *fake.fail_stop.lock().unwrap()) => {
                "<Fault><errorCode>701</errorCode></Fault>".into()
            }
            _ => format!(
                r#"<s:Envelope xmlns:s="http://schemas.xmlsoap.org/soap/envelope/"><s:Body><u:{action}Response xmlns:u="{AV_NAMESPACE}"/></s:Body></s:Envelope>"#
            ),
        }
    }

    #[tokio::test]
    async fn sonos_worker_orders_actions_and_detects_gapless_transition() -> Result<()> {
        let media = Arc::new(Media::new(6680)?);
        let host = IpAddr::from([127, 0, 0, 1]);
        let first = track(1);
        let next = track(2);
        let replacement = track(3);
        let (actions, mut recorded) = mpsc::unbounded_channel();
        let uri = Arc::new(Mutex::new(media.track_url(host, &first)));
        let state = Arc::new(Mutex::new("PAUSED_PLAYBACK"));
        let app = Router::new()
            .route("/MediaRenderer/AVTransport/Control", post(control))
            .route("/MediaRenderer/RenderingControl/Control", post(control))
            .with_state(Fake {
                actions,
                uri: Arc::clone(&uri),
                state: Arc::clone(&state),
                fail_stop: Arc::new(Mutex::new(true)),
            });
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .context("binding fake Sonos to loopback")?;
        let peer = listener.local_addr()?;
        let server = tokio::spawn(async move { axum::serve(listener, app).await });
        let (tx, mut events) = mpsc::unbounded_channel();
        let mut output = SonosOutput::new(
            Speaker {
                soap: Soap {
                    peer,
                    client: Client::builder(TokioExecutor::new()).build_http(),
                },
                host,
                name: "Test speaker".to_owned(),
            },
            Arc::clone(&media),
            tx,
            Arc::default(),
        );
        output.set_active(true);
        let actual = timeout(Duration::from_secs(3), recorded.recv()).await?;
        assert_eq!(
            actual.as_deref(),
            Some("\"urn:schemas-upnp-org:service:RenderingControl:1#GetVolume\"")
        );
        output.stop()?;
        output.play(&first, Duration::from_secs(10))?;
        output.set_next(Some(&next))?;
        *uri.lock().unwrap() = media.track_url(host, &next);
        output.set_next(Some(&replacement))?;
        output.pause()?;
        let seek = Duration::from_secs(64);
        output.seek(seek)?;
        assert_eq!(output.elapsed(), seek);
        for action in [
            "Stop",
            "Stop",
            "SetAVTransportURI",
            "Seek",
            "Play",
            "SetNextAVTransportURI",
            "SetNextAVTransportURI",
            "Pause",
            "Seek",
        ] {
            let actual = timeout(Duration::from_secs(3), recorded.recv()).await?;
            assert_eq!(
                actual.as_deref(),
                Some(format!("\"{AV_NAMESPACE}#{action}\"").as_str())
            );
        }
        assert_eq!(output.volume(), Some(37));

        assert!(matches!(
            timeout(Duration::from_secs(3), events.recv()).await?,
            Some(OutputEvent::Started(2))
        ));
        assert!(matches!(events.try_recv(), Ok(OutputEvent::Paused)));

        assert_eq!(output.elapsed(), Duration::from_secs(64));
        *state.lock().unwrap() = "STOPPED";
        assert!(matches!(
            timeout(Duration::from_secs(3), events.recv()).await?,
            Some(OutputEvent::Stopped)
        ));
        drop(output);
        server.abort();
        Ok(())
    }
}
