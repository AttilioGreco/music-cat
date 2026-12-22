use std::{
    collections::HashMap,
    sync::{
        Mutex, TryLockError,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

use anyhow::ensure;
use mcat_core::tagger::{Release, Track};
use serde::{Deserialize, de::DeserializeOwned};
use ureq::http::{StatusCode, Uri, header::RETRY_AFTER};

use crate::metadata::{Backend, Error, Priority, ReleaseHit, check_cancel, normalize_uuid};

const VARIOUS_ARTISTS: &str = "89ad4ac3-39f7-470e-963a-56509c546377";
const BODY_LIMIT: u64 = 16 * 1024 * 1024;
const CANCEL_POLL: Duration = Duration::from_millis(50);
const INITIAL_BACKOFF: Duration = Duration::from_millis(1200);
const MAX_BACKOFF: Duration = Duration::from_secs(30);

#[derive(Default, Deserialize)]
pub struct Config {
    pub url: Option<String>,
    pub cover_url: Option<String>,
    pub contact: Option<String>,
}

/// One remote service with its own pacing gate: the 1 request/second limit belongs to
/// MusicBrainz, so slow cover downloads must not delay interactive searches.
struct Service {
    name: &'static str,
    agent: ureq::Agent,
    last_end: Mutex<Option<Instant>>,
    // Background requests yield to waiting users, including those arriving during try_lock.
    waiting_users: AtomicUsize,
}

impl Service {
    fn new(name: &'static str, agent: ureq::Agent) -> Self {
        Self {
            name,
            agent,
            last_end: Mutex::new(None),
            waiting_users: AtomicUsize::new(0),
        }
    }
}

struct WaitingUser<'a>(&'a AtomicUsize);

impl Drop for WaitingUser<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

pub struct Client {
    url: String,
    cover_url: String,
    musicbrainz: Service,
    // Cover Art Archive answers with a redirect to the file's storage.
    cover_art: Service,
    cache: Mutex<HashMap<String, Release>>,
    spacing: Duration,
    initial_backoff: Duration,
    max_backoff: Duration,
}

impl Client {
    pub fn new(config: &Config) -> anyhow::Result<Self> {
        Self::with_proxy(config, ureq::Proxy::try_from_env())
    }

    fn with_proxy(config: &Config, proxy: Option<ureq::Proxy>) -> anyhow::Result<Self> {
        let url = base_url(config.url.as_deref(), "https://musicbrainz.org")?;
        let cover_url = base_url(config.cover_url.as_deref(), "https://coverartarchive.org")?;
        let contact = config
            .contact
            .as_deref()
            .unwrap_or("https://music-cat.crazylinux.it");
        ensure!(
            !contact.chars().any(char::is_control),
            "contact contains a control character"
        );
        let user_agent = format!("music-cat/{} ( {contact} )", env!("CARGO_PKG_VERSION"));
        let agent = |redirects| {
            ureq::Agent::config_builder()
                .proxy(proxy.clone())
                .user_agent(&user_agent)
                .timeout_global(Some(Duration::from_secs(30)))
                .max_redirects(redirects)
                .http_status_as_error(false)
                .build()
                .new_agent()
        };
        Ok(Self {
            url,
            cover_url,
            musicbrainz: Service::new("MusicBrainz", agent(0)),
            cover_art: Service::new("Cover Art Archive", agent(5)),
            cache: Mutex::new(HashMap::new()),
            spacing: Duration::from_secs(1),
            initial_backoff: INITIAL_BACKOFF,
            max_backoff: MAX_BACKOFF,
        })
    }
}

fn base_url(url: Option<&str>, default: &str) -> anyhow::Result<String> {
    let url = url.unwrap_or(default).trim_end_matches('/');
    let uri: Uri = url.parse().map_err(|_| anyhow::anyhow!("invalid URL"))?;
    ensure!(
        matches!(uri.scheme_str(), Some("http" | "https"))
            && uri.authority().is_some_and(|authority| {
                let host = authority.host();
                !host.is_empty()
                    && authority.as_str().strip_prefix(host).is_some_and(|port| {
                        port.is_empty() || (port.starts_with(':') && uri.port_u16().is_some())
                    })
            })
            && !url.contains(['?', '#']),
        "expected an HTTP(S) base URL"
    );
    Ok(url.to_owned())
}

impl Backend for Client {
    fn search(
        &self,
        artist: &str,
        album: &str,
        various_artists: bool,
        priority: Priority,
        cancel: &AtomicBool,
    ) -> Result<Vec<ReleaseHit>, Error> {
        let search = |album| {
            let query = search_query(artist, album, various_artists)?;
            let list: ReleaseList<SearchHit> = self.get(
                "/ws/2/release?fmt=json&limit=5",
                &[("query", &query)],
                priority,
                cancel,
            )?;
            Ok(list
                .releases
                .into_iter()
                .map(ReleaseHit::from)
                .collect::<Vec<_>>())
        };
        let hits = search(album)?;
        if hits.is_empty()
            && let Some(base) = without_note(album)
            && (!base.is_empty() || !artist.trim().is_empty() || various_artists)
        {
            return search(base);
        }
        Ok(hits)
    }

    fn release(&self, id: &str, priority: Priority, cancel: &AtomicBool) -> Result<Release, Error> {
        let id = uuid(id)?;
        check_cancel(cancel)?;
        if let Some(release) = self.cache.lock().unwrap().get(&id).cloned() {
            return Ok(release);
        }
        let path = format!(
            "/ws/2/release/{id}?fmt=json&inc=artist-credits+recordings+release-groups+media"
        );
        let response: ReleaseResponse = self.get(&path, &[], priority, cancel)?;
        let release = Release::from(response);
        let mut cache = self.cache.lock().unwrap();
        cache.insert(id, release.clone());
        // ponytail: Clear the cache above 500 editions instead of tracking usage.
        if cache.len() > 500 {
            cache.clear();
        }
        Ok(release)
    }

    fn editions(
        &self,
        group_id: &str,
        priority: Priority,
        cancel: &AtomicBool,
    ) -> Result<Vec<ReleaseHit>, Error> {
        let group_id = uuid(group_id)?;
        // ponytail: Fetch the first 100 editions only.
        let path = format!("/ws/2/release?fmt=json&release-group={group_id}&inc=media&limit=100");
        let list: ReleaseList<EditionHit> = self.get(&path, &[], priority, cancel)?;
        list.releases
            .into_iter()
            .map(|hit| hit.into_hit(&group_id))
            .collect()
    }

    fn front_cover(
        &self,
        release_id: &str,
        group_id: &str,
        priority: Priority,
        cancel: &AtomicBool,
    ) -> Result<Option<Vec<u8>>, Error> {
        let ids = [
            ("release", uuid(release_id)?),
            ("release-group", uuid(group_id)?),
        ];
        for (kind, id) in ids {
            let url = format!("{}/{kind}/{id}/front-1200", self.cover_url);
            match self.get_bytes(&self.cover_art, &url, &[], priority, cancel) {
                Err(Error::NotFound) => {}
                result => return result.map(Some),
            }
        }
        Ok(None)
    }
}

impl Client {
    fn get<T: DeserializeOwned>(
        &self,
        path: &str,
        query: &[(&str, &str)],
        priority: Priority,
        cancel: &AtomicBool,
    ) -> Result<T, Error> {
        let body = self.get_bytes(
            &self.musicbrainz,
            &format!("{}{path}", self.url),
            query,
            priority,
            cancel,
        )?;
        serde_json::from_slice(&body).map_err(|_| Error::BadResponse("invalid JSON response"))
    }

    fn get_bytes(
        &self,
        service: &Service,
        url: &str,
        query: &[(&str, &str)],
        priority: Priority,
        cancel: &AtomicBool,
    ) -> Result<Vec<u8>, Error> {
        let mut backoff = backoff(self.initial_backoff, self.max_backoff);
        let mut attempt = 0;
        let is_user = priority == Priority::User;
        let has_priority = || is_user || service.waiting_users.load(Ordering::SeqCst) == 0;
        loop {
            attempt += 1;
            let response = {
                let mut waiting_user = is_user.then(|| {
                    service.waiting_users.fetch_add(1, Ordering::SeqCst);
                    WaitingUser(&service.waiting_users)
                });
                // Keep the gate until the response body has been read or discarded.
                let mut last_end = loop {
                    check_cancel(cancel)?;
                    if has_priority() {
                        let guard = match service.last_end.try_lock() {
                            Ok(guard) => Some(guard),
                            Err(TryLockError::WouldBlock) => None,
                            Err(TryLockError::Poisoned(error)) => Some(error.into_inner()),
                        };
                        if let Some(guard) = guard
                            && has_priority()
                        {
                            drop(waiting_user.take());
                            if let Some(end) = *guard {
                                wait(self.spacing.saturating_sub(end.elapsed()), cancel)?;
                            }
                            // A user may have arrived during the spacing wait: give the slot up
                            // without touching last_end, so the spacing stays exact.
                            if has_priority() {
                                break guard;
                            }
                        }
                    }
                    thread::sleep(CANCEL_POLL);
                };
                check_cancel(cancel)?;
                let response = request(&service.agent, url, query);
                *last_end = Some(Instant::now());
                response
            };
            check_cancel(cancel)?;
            let (error, status, retry_after) = match response {
                Ok(Response::Body(body)) => return Ok(body),
                Ok(Response::Retry { status, after }) => (Error::Busy, Some(status), after),
                Err(error) => (error, None, None),
            };
            if matches!(error, Error::Busy | Error::Network(_))
                && let Some(base) = backoff.next()
            {
                let delay = jittered_wait(base, retry_after.unwrap_or_default());
                tracing::warn!(service = service.name, reason = %error, ?status, attempt, wait = ?delay, "Request failed");
                wait(delay, cancel)?;
            } else {
                // A missing cover is the normal outcome, not a failure.
                if matches!(error, Error::NotFound) {
                    tracing::debug!(service = service.name, url, "Not found");
                } else {
                    tracing::warn!(service = service.name, reason = %error, ?status, attempt, "Giving up on request");
                }
                return Err(error);
            }
        }
    }
}

fn request(agent: &ureq::Agent, url: &str, query: &[(&str, &str)]) -> Result<Response, Error> {
    let mut response = agent
        .get(url)
        .query_pairs(query.iter().copied())
        .call()
        .map_err(request_error)?;
    match response.status() {
        status if status == StatusCode::TOO_MANY_REQUESTS || status.is_server_error() => {
            let after = response
                .headers()
                .get(RETRY_AFTER)
                .and_then(|value| retry_after(value.to_str().ok()?));
            Ok(Response::Retry { status, after })
        }
        StatusCode::NOT_FOUND => Err(Error::NotFound),
        status if status.is_success() => response
            .body_mut()
            .with_config()
            .limit(BODY_LIMIT)
            .read_to_vec()
            .map(Response::Body)
            .map_err(request_error),
        status if status.is_redirection() => Err(Error::BadResponse("unexpected redirect")),
        _ => Err(Error::BadResponse("unexpected HTTP status")),
    }
}

enum Response {
    Body(Vec<u8>),
    Retry {
        status: StatusCode,
        after: Option<Duration>,
    },
}

fn request_error(error: ureq::Error) -> Error {
    match error {
        ureq::Error::BodyExceedsLimit(_) => Error::BadResponse("response is too large"),
        ureq::Error::Protocol(_) | ureq::Error::BodyStalled => {
            Error::BadResponse("invalid HTTP response")
        }
        ureq::Error::LargeResponseHeader(..) => {
            Error::BadResponse("response headers are too large")
        }
        ureq::Error::RedirectFailed | ureq::Error::TooManyRedirects => {
            Error::BadResponse("unexpected redirect")
        }
        ureq::Error::Timeout(_) => Error::Network("request timed out"),
        ureq::Error::HostNotFound => Error::Network("host lookup failed"),
        ureq::Error::Io(_) | ureq::Error::ConnectionFailed | ureq::Error::ConnectProxyFailed(_) => {
            Error::Network("connection failed")
        }
        _ => Error::BadResponse("could not make HTTP request"),
    }
}

fn backoff(initial: Duration, max: Duration) -> impl Iterator<Item = Duration> {
    std::iter::successors(Some(initial), move |&delay| {
        (delay < max).then(|| delay.mul_f64(1.4).min(max))
    })
}

fn jittered_wait(base: Duration, retry_after: Duration) -> Duration {
    base.max(retry_after) + base.mul_f64(fastrand::f64() * 0.2)
}

fn wait(delay: Duration, cancel: &AtomicBool) -> Result<(), Error> {
    let start = Instant::now();
    loop {
        check_cancel(cancel)?;
        let remaining = delay.saturating_sub(start.elapsed());
        if remaining.is_zero() {
            return Ok(());
        }
        thread::sleep(remaining.min(CANCEL_POLL));
    }
}

// MusicBrainz sends seconds; the date form of the header falls back to our own waits.
fn retry_after(value: &str) -> Option<Duration> {
    let seconds = value.trim().parse().ok()?;
    Some(Duration::from_secs(seconds).min(Duration::from_secs(60)))
}

fn uuid(id: &str) -> Result<String, Error> {
    normalize_uuid(id).ok_or(Error::BadResponse("invalid MusicBrainz ID"))
}

fn escape_term(term: &str) -> String {
    let mut escaped = String::new();
    for ch in term.trim().to_lowercase().chars() {
        if "+-&|!(){}[]^\"~*?:\\/".contains(ch) {
            escaped.push('\\');
        }
        escaped.push(ch);
    }
    escaped
}

fn search_query(artist: &str, album: &str, various_artists: bool) -> Result<String, Error> {
    let album = escape_term(album);
    let artist = escape_term(artist);
    let mut clauses = Vec::new();
    if !album.is_empty() {
        clauses.push(format!("release:({album})"));
    }
    if various_artists {
        clauses.push(format!("arid:{VARIOUS_ARTISTS}"));
    } else if !artist.is_empty() {
        clauses.push(format!("artist:({artist})"));
    }
    if clauses.is_empty() {
        return Err(Error::BadResponse("enter an artist or album to search"));
    }
    Ok(clauses.join(" AND "))
}

fn without_note(album: &str) -> Option<&str> {
    let album = album.trim_end();
    let close = album.chars().next_back()?;
    let open = match close {
        ')' => '(',
        ']' => '[',
        _ => return None,
    };
    let mut depth = 0;
    for (index, ch) in album.char_indices().rev() {
        if ch == close {
            depth += 1;
        } else if ch == open {
            depth -= 1;
            if depth == 0 {
                return Some(album[..index].trim());
            }
        }
    }
    None
}

#[derive(Deserialize)]
struct ReleaseList<T> {
    releases: Vec<T>,
}

#[derive(Deserialize)]
#[serde(rename_all = "kebab-case")]
struct SearchHit {
    id: String,
    release_group: Group,
    #[serde(default)]
    track_count: u32,
}

impl From<SearchHit> for ReleaseHit {
    fn from(hit: SearchHit) -> Self {
        Self {
            id: hit.id,
            group_id: hit.release_group.id,
            track_count: hit.track_count,
        }
    }
}

#[derive(Deserialize)]
struct EditionHit {
    id: String,
    media: Vec<MediumCount>,
}

impl EditionHit {
    fn into_hit(self, group_id: &str) -> Result<ReleaseHit, Error> {
        let track_count = self
            .media
            .iter()
            .try_fold(0_u32, |count, medium| count.checked_add(medium.track_count))
            .ok_or(Error::BadResponse("invalid edition track count"))?;
        Ok(ReleaseHit {
            id: self.id,
            group_id: group_id.to_owned(),
            track_count,
        })
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "kebab-case")]
struct MediumCount {
    track_count: u32,
}

#[derive(Deserialize)]
#[serde(rename_all = "kebab-case")]
struct Group {
    id: String,
    first_release_date: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "kebab-case")]
struct ReleaseResponse {
    id: String,
    title: String,
    date: Option<String>,
    country: Option<String>,
    release_group: Group,
    #[serde(default)]
    artist_credit: Vec<Credit>,
    media: Vec<Medium>,
}

#[derive(Deserialize)]
struct Medium {
    position: u32,
    format: Option<String>,
    #[serde(default)]
    tracks: Vec<MediumTrack>,
}

#[derive(Deserialize)]
#[serde(rename_all = "kebab-case")]
struct MediumTrack {
    id: String,
    title: String,
    position: u32,
    length: Option<u64>,
    #[serde(default)]
    artist_credit: Vec<Credit>,
    recording: Recording,
}

#[derive(Deserialize)]
struct Recording {
    id: String,
    length: Option<u64>,
    #[serde(default)]
    video: bool,
}

#[derive(Deserialize)]
struct Credit {
    name: String,
    joinphrase: String,
    artist: Artist,
}

#[derive(Deserialize)]
struct Artist {
    id: String,
}

// MusicBrainz uses typographic apostrophes; tags keep the one found on keyboards.
fn credit_name(credits: &[Credit]) -> String {
    credits
        .iter()
        .flat_map(|credit| [&*credit.name, &*credit.joinphrase])
        .collect::<String>()
        .replace(['‘', '’'], "'")
}

fn year(date: Option<&str>) -> Option<i32> {
    date?.split('-').next()?.parse().ok()
}

impl From<ReleaseResponse> for Release {
    fn from(response: ReleaseResponse) -> Self {
        let mut tracks = Vec::new();
        let format = response
            .media
            .first()
            .and_then(|medium| medium.format.clone());
        for medium in response.media {
            // Pregaps use position zero, which the matcher treats as missing.
            for track in medium.tracks {
                if track.recording.video || track.title.trim().eq_ignore_ascii_case("[data track]")
                {
                    continue;
                }
                tracks.push(Track {
                    recording_id: track.recording.id,
                    release_track_id: track.id,
                    title: track.title.replace(['‘', '’'], "'"),
                    artist: credit_name(&track.artist_credit),
                    duration: track
                        .length
                        .or(track.recording.length)
                        .map(Duration::from_millis),
                    index: tracks.len() as u32 + 1,
                    disc: medium.position,
                    number: track.position,
                });
            }
        }
        Self {
            id: response.id,
            group_id: response.release_group.id,
            title: response.title.replace(['‘', '’'], "'"),
            artist: credit_name(&response.artist_credit),
            year: year(response.date.as_deref()),
            date: response.date,
            original_year: year(response.release_group.first_release_date.as_deref()),
            country: response.country,
            format,
            various_artists: response
                .artist_credit
                .iter()
                .any(|credit| credit.artist.id == VARIOUS_ARTISTS),
            tracks,
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use Priority::{Background, User};
    use std::{
        io::{self, BufRead, BufReader, Write},
        net::TcpListener,
        sync::mpsc,
    };

    pub(crate) const GROUP_ID: &str = "9162580e-5df4-32de-80cc-f45a8d8a9b1d";
    pub(crate) const RELEASE_ID: &str = "96e230f3-7f79-4a84-9902-b6d8de499d6e";
    const SEARCH: &str = include_str!("../tests/fixtures/musicbrainz/search.json");
    pub(crate) const RELEASE: &str = include_str!("../tests/fixtures/musicbrainz/release.json");
    const BROWSE: &str = include_str!("../tests/fixtures/musicbrainz/browse.json");
    const OK: (&str, &str, &str) = ("200 OK", "", SEARCH);
    pub(crate) const BUSY: (&str, &str, &str) = ("503 Service Unavailable", "", "");

    pub(crate) struct Stub {
        url: String,
        requests: mpsc::Receiver<(String, Instant, Instant)>,
        stop: std::sync::Arc<AtomicBool>,
        worker: Option<thread::JoinHandle<()>>,
    }

    impl Stub {
        pub(crate) fn start(responses: Vec<(&'static str, &'static str, &'static str)>) -> Self {
            Self::with_bodies(
                responses
                    .into_iter()
                    .map(|(status, headers, body)| (status, headers, body.to_owned()))
                    .collect(),
            )
        }

        pub(crate) fn with_bodies(responses: Vec<(&'static str, &'static str, String)>) -> Self {
            Self::with_gate(responses, None)
        }

        pub(crate) fn with_first_response_held(
            responses: Vec<(&'static str, &'static str, String)>,
        ) -> (Self, mpsc::Sender<()>) {
            let (release, gate) = mpsc::channel();
            (Self::with_gate(responses, Some(gate)), release)
        }

        fn with_gate(
            responses: Vec<(&'static str, &'static str, String)>,
            mut gate: Option<mpsc::Receiver<()>>,
        ) -> Self {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let url = format!("http://{}/", listener.local_addr().unwrap());
            listener.set_nonblocking(true).unwrap();
            let (send, requests) = mpsc::channel();
            let stop = std::sync::Arc::new(AtomicBool::new(false));
            let stopped = stop.clone();
            let worker = thread::spawn(move || {
                let mut responses = responses.into_iter();
                while !stopped.load(Ordering::Relaxed) {
                    let (mut stream, _) = match listener.accept() {
                        Ok(connection) => connection,
                        Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                            thread::sleep(Duration::from_millis(2));
                            continue;
                        }
                        Err(error) => panic!("{error}"),
                    };
                    // macOS passes the listener's non-blocking mode on to the connection.
                    stream.set_nonblocking(false).unwrap();
                    stream
                        .set_read_timeout(Some(Duration::from_secs(2)))
                        .unwrap();
                    let mut reader = BufReader::new(&stream);
                    let mut request = String::new();
                    loop {
                        let mut line = String::new();
                        if reader.read_line(&mut line).unwrap() == 0 || line == "\r\n" {
                            break;
                        }
                        request.push_str(&line);
                    }
                    let received = Instant::now();
                    let held = gate.take();
                    if let Some(gate) = &held {
                        send.send((request.clone(), received, received)).unwrap();
                        if gate.recv_timeout(Duration::from_secs(3)).is_err() {
                            return;
                        }
                    }
                    let (status, headers, body) =
                        responses
                            .next()
                            .unwrap_or(("500 Unexpected", "", String::new()));
                    if status.is_empty() {
                        drop(stream);
                        send.send((request, received, Instant::now())).unwrap();
                        continue;
                    }
                    let length = if headers.starts_with("Content-Length:") {
                        String::new()
                    } else {
                        format!("Content-Length: {}\r\n", body.len())
                    };
                    let reply =
                        format!("HTTP/1.1 {status}\r\n{length}Connection: close\r\n{headers}\r\n");
                    stream.write_all(reply.as_bytes()).unwrap();
                    // A distinct final body write makes it possible to measure spacing from completion.
                    if !body.is_empty() {
                        thread::sleep(Duration::from_millis(25));
                    }
                    let replied = Instant::now();
                    stream.write_all(body.as_bytes()).unwrap();
                    if held.is_none() {
                        send.send((request, received, replied)).unwrap();
                    }
                }
            });
            Self {
                url,
                requests,
                stop,
                worker: Some(worker),
            }
        }

        pub(crate) fn client(&self) -> Client {
            let mut client = Client::with_proxy(
                &Config {
                    url: Some(self.url.clone()),
                    cover_url: Some(self.url.clone()),
                    contact: None,
                },
                None,
            )
            .unwrap();
            client.spacing = Duration::ZERO;
            client.initial_backoff = Duration::from_micros(1200);
            client.max_backoff = Duration::from_millis(30);
            client
        }

        pub(crate) fn request(&self) -> (String, Instant, Instant) {
            self.requests.recv_timeout(Duration::from_secs(2)).unwrap()
        }
    }

    impl Drop for Stub {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::Relaxed);
            self.worker.take().unwrap().join().unwrap();
        }
    }

    #[test]
    fn parses_fixtures() {
        let mut search: ReleaseList<SearchHit> = serde_json::from_str(SEARCH).unwrap();
        assert_eq!(search.releases.len(), 2);
        assert_eq!(
            ReleaseHit::from(search.releases.remove(0)),
            ReleaseHit {
                id: "5cad988d-c2c1-4caf-985b-e13c703b8ab1".into(),
                group_id: GROUP_ID.into(),
                track_count: 40,
            }
        );
        let release = Release::from(serde_json::from_str::<ReleaseResponse>(RELEASE).unwrap());
        assert_eq!(release.title, "Abbey Road");
        assert_eq!(release.artist, "The Beatles");
        assert_eq!(release.group_id, GROUP_ID);
        assert_eq!(
            (release.year, release.original_year),
            (Some(1987), Some(1969))
        );
        assert_eq!(release.country.as_deref(), Some("CA"));
        assert_eq!(release.format.as_deref(), Some("CD"));
        assert!(!release.various_artists);
        assert_eq!(
            release.tracks[0],
            Track {
                recording_id: "485bbe7f-d0f7-4ffe-8adb-0f1093dd2dbf".into(),
                release_track_id: "0ac8c02b-3c7b-43d4-8eb9-29fe839de8b3".into(),
                title: "Come Together".into(),
                artist: "The Beatles".into(),
                duration: Some(Duration::from_secs(261)),
                index: 1,
                disc: 1,
                number: 1,
            }
        );
        let mut editions: ReleaseList<EditionHit> = serde_json::from_str(BROWSE).unwrap();
        assert_eq!(
            editions.releases.remove(1).into_hit(GROUP_ID).unwrap(),
            ReleaseHit {
                id: "53e9fb0d-b10a-4317-8702-47eb9b727dee".into(),
                group_id: GROUP_ID.into(),
                track_count: 33,
            }
        );
    }

    #[test]
    fn sends_expected_requests_and_caches_lookup() {
        let stub = Stub::start(vec![OK, ("200 OK", "", RELEASE), ("200 OK", "", BROWSE)]);
        let client = stub.client();
        let cancel = AtomicBool::new(false);
        client
            .search("The Beatles", "Abbey Road", false, User, &cancel)
            .unwrap();
        let release = client.release(RELEASE_ID, User, &cancel).unwrap();
        assert_eq!(
            client
                .release(&RELEASE_ID.to_uppercase(), User, &cancel)
                .unwrap(),
            release
        );
        client.editions(GROUP_ID, User, &cancel).unwrap();
        let (search, _, _) = stub.request();
        assert!(search.starts_with("GET /ws/2/release?fmt=json&limit=5&query="));
        assert!(search.to_ascii_lowercase().contains(&format!(
            "user-agent: music-cat/{} ( https://music-cat.crazylinux.it )",
            env!("CARGO_PKG_VERSION")
        )));
        assert!(stub.request().0.starts_with(&format!(
            "GET /ws/2/release/{RELEASE_ID}?fmt=json&inc=artist-credits+recordings+release-groups+media "
        )));
        assert!(stub.request().0.starts_with(&format!(
            "GET /ws/2/release?fmt=json&release-group={GROUP_ID}&inc=media&limit=100 "
        )));
        assert!(stub.requests.try_recv().is_err());
    }

    #[test]
    fn maps_audio_tracks_across_media() {
        let mut response: serde_json::Value = serde_json::from_str(RELEASE).unwrap();
        response["artist-credit"][0]["artist"]["id"] = VARIOUS_ARTISTS.into();
        let mut first = response["media"][0]["tracks"][0].clone();
        first["length"] = serde_json::Value::Null;
        first["artist-credit"][0]["joinphrase"] = " & ".into();
        first["artist-credit"]
            .as_array_mut()
            .unwrap()
            .push(serde_json::json!({
                "name": "Guest’s", "joinphrase": "", "artist": {"id": "guest"}
            }));
        first["title"] = "Don’t Stop".into();
        response["title"] = "It’s Live".into();
        let mut video = first.clone();
        video["recording"]["video"] = true.into();
        let mut data = first.clone();
        data["title"] = "[data track]".into();
        response["media"] = serde_json::json!([
            {"position": 1, "format": "CD", "pregap": first, "tracks": [first, video, data]},
            {"position": 2, "format": "DVD", "tracks": [first], "data-tracks": [first]},
        ]);
        let release = Release::from(serde_json::from_value::<ReleaseResponse>(response).unwrap());
        assert!(release.various_artists);
        assert_eq!(release.title, "It's Live");
        assert_eq!(release.tracks.len(), 2);
        let track = &release.tracks[1];
        assert_eq!(track.title, "Don't Stop");
        assert_eq!((track.index, track.disc, track.number), (2, 2, 1));
        assert_eq!(track.artist, "The Beatles & Guest's");
        assert_eq!(track.duration, Some(Duration::from_millis(259_360)));
    }

    #[test]
    fn builds_search_queries() {
        assert_eq!(
            search_query(" BÉLA + A/B ", "A: [B] && C", false).unwrap(),
            r"release:(a\: \[b\] \&\& c) AND artist:(béla \+ a\/b)"
        );
        assert_eq!(
            escape_term(r#"+-&|!(){}[]^"~*?:\/"#),
            r#"\+\-\&\|\!\(\)\{\}\[\]\^\"\~\*\?\:\\\/"#
        );
        assert_eq!(
            search_query("", " Abbey Road ", false).unwrap(),
            "release:(abbey road)"
        );
        assert_eq!(search_query("Béla", "", false).unwrap(), "artist:(béla)");
        assert_eq!(
            search_query("ignored", "Abbey Road", true).unwrap(),
            format!("release:(abbey road) AND arid:{VARIOUS_ARTISTS}")
        );
        assert_eq!(without_note("Album [Edition (2022)] "), Some("Album"));
    }

    #[test]
    fn retries_search_without_note() {
        let stub = Stub::start(vec![("200 OK", "", r#"{"releases":[]}"#), OK]);
        let client = stub.client();
        let cancel = AtomicBool::new(false);
        assert!(client.search(" ", " ", false, User, &cancel).is_err());
        assert!(client.release("../release", User, &cancel).is_err());
        assert_eq!(
            client
                .search("", "Café (édition)", false, User, &cancel)
                .unwrap()
                .len(),
            2
        );
        let first = stub.request().0;
        assert!(first.contains("query=release%3A(caf%C3%A9%20%5C(%C3%A9dition%5C))"));
        assert!(stub.request().0.contains("query=release%3A(caf%C3%A9) "));
        assert!(stub.requests.try_recv().is_err());
    }

    #[test]
    fn retries_busy_response() {
        let stub = Stub::start(vec![BUSY, OK]);
        let client = stub.client();
        assert_eq!(
            client
                .search("", "Abbey Road", false, User, &AtomicBool::new(false))
                .unwrap()
                .len(),
            2
        );
        let (first, _, replied) = stub.request();
        let (second, received, _) = stub.request();
        assert_eq!(first, second);
        assert!(received.duration_since(replied) >= client.initial_backoff);
    }

    #[test]
    fn retries_server_error_and_dropped_connections() {
        for failure in [
            ("500 Internal Server Error", "", ""),
            ("", "", ""),
            ("200 OK", "Content-Length: 100\r\n", "{"),
        ] {
            let stub = Stub::start(vec![failure, OK]);
            assert_eq!(
                stub.client()
                    .search("", "Abbey Road", false, User, &AtomicBool::new(false))
                    .unwrap()
                    .len(),
                2
            );
            assert_eq!(stub.request().0, stub.request().0);
            assert!(stub.requests.try_recv().is_err());
        }
    }

    #[test]
    fn does_not_retry_not_found_or_invalid_responses() {
        for (response, error) in [
            (("404 Not Found", "", ""), Error::NotFound),
            (
                ("400 Bad Request", "", ""),
                Error::BadResponse("unexpected HTTP status"),
            ),
            (
                ("200 OK", "", "{"),
                Error::BadResponse("invalid JSON response"),
            ),
        ] {
            let stub = Stub::start(vec![response, OK]);
            assert_eq!(
                stub.client()
                    .search("", "Abbey Road", false, User, &AtomicBool::new(false)),
                Err(error)
            );
            stub.request();
            assert!(stub.requests.try_recv().is_err());
        }
    }

    #[test]
    fn stops_retrying_after_twelve_attempts() {
        for (failure, error) in [
            (BUSY, Error::Busy),
            (("", "", ""), Error::Network("connection failed")),
        ] {
            let stub = Stub::start(vec![failure; 12]);
            assert_eq!(
                stub.client()
                    .search("", "Abbey Road", false, User, &AtomicBool::new(false)),
                Err(error)
            );
            for _ in 0..12 {
                stub.request();
            }
            assert!(stub.requests.try_recv().is_err());
        }
    }

    #[test]
    fn computes_eleven_backoff_waits() {
        let waits: Vec<_> = backoff(INITIAL_BACKOFF, MAX_BACKOFF).collect();
        assert_eq!(waits.len(), 11);
        assert_eq!(waits[0], Duration::from_millis(1200));
        assert_eq!(waits[1], Duration::from_millis(1680));
        assert_eq!(waits[2], Duration::from_micros(2_352_000));
        assert_eq!(waits[10], Duration::from_secs(30));
    }

    #[test]
    fn jittered_wait_stays_within_bounds() {
        let base = INITIAL_BACKOFF;
        let retry_after = Duration::from_secs(5);
        for _ in 0..32 {
            let delay = jittered_wait(base, Duration::ZERO);
            assert!((base..=base.mul_f64(1.2)).contains(&delay));
            let delay = jittered_wait(base, retry_after);
            assert!((retry_after..=retry_after + base.mul_f64(0.2)).contains(&delay));
        }
    }

    #[test]
    fn honors_longer_retry_after() {
        let stub = Stub::start(vec![("502 Bad Gateway", "Retry-After: 1\r\n", ""), OK]);
        let client = stub.client();
        client
            .search("", "Abbey Road", false, User, &AtomicBool::new(false))
            .unwrap();
        let (_, _, replied) = stub.request();
        let (_, received, _) = stub.request();
        assert!(received.duration_since(replied) >= Duration::from_secs(1));
        assert!(stub.requests.try_recv().is_err());
    }

    #[test]
    fn reads_and_caps_retry_after() {
        assert_eq!(retry_after("90"), Some(Duration::from_secs(60)));
        assert_eq!(retry_after("invalid"), None);
    }

    #[test]
    fn cancels_during_retry_after() {
        let stub = Stub::start(vec![("429 Too Many Requests", "Retry-After: 10\r\n", "")]);
        let client = stub.client();
        let cancel = AtomicBool::new(false);
        thread::scope(|scope| {
            let worker = scope.spawn(|| client.search("", "Abbey Road", false, User, &cancel));
            stub.request();
            thread::sleep(Duration::from_millis(60));
            let start = Instant::now();
            cancel.store(true, Ordering::Relaxed);
            assert_eq!(worker.join().unwrap(), Err(Error::Cancelled));
            assert!(start.elapsed() < Duration::from_millis(250));
        });
        assert!(stub.requests.try_recv().is_err());
    }

    #[test]
    fn spaces_concurrent_requests_from_completion() {
        let stub = Stub::start(vec![OK, OK]);
        let mut client = stub.client();
        client.spacing = Duration::from_secs(1);
        let cancel = AtomicBool::new(false);
        thread::scope(|scope| {
            let first = scope.spawn(|| client.search("", "First", false, User, &cancel));
            let second = scope.spawn(|| client.search("", "Second", false, User, &cancel));
            assert!(first.join().unwrap().is_ok());
            assert!(second.join().unwrap().is_ok());
        });
        let (_, _, replied) = stub.request();
        let (_, received, _) = stub.request();
        assert!(received.duration_since(replied) >= Duration::from_secs(1));
    }

    #[test]
    fn waiting_user_is_served_before_background() {
        let (stub, release) =
            Stub::with_first_response_held(vec![(OK.0, OK.1, OK.2.to_owned()); 3]);
        let client = stub.client();
        let cancel = AtomicBool::new(false);
        let search = |album, priority| client.search("", album, false, priority, &cancel);
        thread::scope(|scope| {
            let release = release;
            let first = scope.spawn(|| search("First", Background));
            stub.request();

            let (started, background_started) = mpsc::sync_channel(0);
            let background = scope.spawn(move || {
                started.send(()).unwrap();
                search("Background", Background)
            });
            background_started
                .recv_timeout(Duration::from_secs(1))
                .unwrap();
            let user = scope.spawn(|| search("Interactive", User));
            let waiting = wait_for_user(&client.musicbrainz);
            release.send(()).unwrap();
            assert!(waiting, "user did not wait for the gate");

            first.join().unwrap().unwrap();
            user.join().unwrap().unwrap();
            background.join().unwrap().unwrap();
        });
        assert!(stub.request().0.contains("interactive"));
        assert!(stub.request().0.contains("background"));
    }

    #[test]
    fn user_arriving_during_background_spacing_goes_first() {
        let stub = Stub::start(vec![(OK.0, OK.1, OK.2); 3]);
        let mut client = stub.client();
        client.spacing = Duration::from_millis(400);
        let cancel = AtomicBool::new(false);
        let search = |album, priority| client.search("", album, false, priority, &cancel);
        search("First", Background).unwrap();
        stub.request();
        thread::scope(|scope| {
            let background = scope.spawn(|| search("Background", Background));
            // The background request holds the gate while it waits out the spacing.
            let deadline = Instant::now() + Duration::from_secs(1);
            while client.musicbrainz.last_end.try_lock().is_ok() {
                assert!(
                    Instant::now() < deadline,
                    "background did not start waiting"
                );
                thread::sleep(Duration::from_millis(1));
            }
            let user = scope.spawn(|| search("Interactive", User));
            assert!(wait_for_user(&client.musicbrainz), "user did not wait");
            user.join().unwrap().unwrap();
            background.join().unwrap().unwrap();
        });
        let (user, _, user_end) = stub.request();
        let (background, background_start, _) = stub.request();
        assert!(user.contains("interactive"));
        assert!(background.contains("background"));
        assert!(background_start >= user_end + Duration::from_millis(390));
    }

    #[test]
    fn cancelled_user_stops_waiting_for_gate() {
        let client = Client::with_proxy(&Config::default(), None).unwrap();
        let service = &client.musicbrainz;
        let _held = service.last_end.lock().unwrap();
        let cancel = AtomicBool::new(false);
        thread::scope(|scope| {
            let user = scope.spawn(|| client.search("", "Interactive", false, User, &cancel));
            let waiting = wait_for_user(service);
            cancel.store(true, Ordering::Relaxed);
            assert!(waiting, "user did not wait for the gate");
            assert_eq!(user.join().unwrap(), Err(Error::Cancelled));
            assert_eq!(service.waiting_users.load(Ordering::SeqCst), 0);
        });
    }

    fn wait_for_user(service: &Service) -> bool {
        let deadline = Instant::now() + Duration::from_secs(1);
        while service.waiting_users.load(Ordering::SeqCst) == 0 {
            if Instant::now() >= deadline {
                return false;
            }
            thread::sleep(Duration::from_millis(1));
        }
        true
    }

    #[test]
    fn does_not_follow_redirects() {
        let stub = Stub::start(vec![("302 Found", "Location: /unexpected\r\n", "")]);
        let client = stub.client();
        assert!(matches!(
            client.release(RELEASE_ID, User, &AtomicBool::new(false)),
            Err(Error::BadResponse("unexpected redirect"))
        ));
        stub.request();
        assert!(stub.requests.try_recv().is_err());
    }

    #[test]
    fn held_cover_request_does_not_block_musicbrainz() {
        let (covers, release) = Stub::with_first_response_held(vec![("200 OK", "", String::new())]);
        let musicbrainz = Stub::start(vec![OK]);
        let mut client = musicbrainz.client();
        client.cover_url = covers.url.clone();
        let cancel = AtomicBool::new(false);
        thread::scope(|scope| {
            let cover = scope.spawn(|| client.front_cover(RELEASE_ID, GROUP_ID, User, &cancel));
            covers.request();
            assert!(client.search("", "First", false, User, &cancel).is_ok());
            release.send(()).unwrap();
            assert!(cover.join().unwrap().is_ok());
        });
    }

    #[test]
    fn front_cover_falls_back_to_the_release_group() {
        let stub = Stub::start(vec![
            ("404 Not Found", "", ""),
            ("200 OK", "", "group-bytes"),
        ]);
        let cover = stub
            .client()
            .front_cover(RELEASE_ID, GROUP_ID, User, &AtomicBool::new(false));
        assert_eq!(cover, Ok(Some(b"group-bytes".to_vec())));
        assert!(
            stub.request()
                .0
                .starts_with(&format!("GET /release/{RELEASE_ID}/front-1200 "))
        );
        assert!(
            stub.request()
                .0
                .starts_with(&format!("GET /release-group/{GROUP_ID}/front-1200 "))
        );
    }

    #[test]
    fn front_cover_is_none_when_nothing_has_one() {
        let stub = Stub::start(vec![("404 Not Found", "", ""); 2]);
        let cover = stub
            .client()
            .front_cover(RELEASE_ID, GROUP_ID, User, &AtomicBool::new(false));
        assert_eq!(cover, Ok(None));
    }

    #[test]
    fn front_cover_follows_redirects() {
        let stub = Stub::start(vec![
            ("307 Temporary Redirect", "Location: /stored/cover\r\n", ""),
            ("200 OK", "", "release-bytes"),
        ]);
        let cover = stub
            .client()
            .front_cover(RELEASE_ID, GROUP_ID, User, &AtomicBool::new(false));
        assert_eq!(cover, Ok(Some(b"release-bytes".to_vec())));
        stub.request();
        assert!(stub.request().0.starts_with("GET /stored/cover "));
    }

    #[test]
    fn validates_config_without_requests() {
        assert!(Client::new(&Config::default()).is_ok());
        assert!(
            Client::new(&Config {
                url: Some("http://[::1]:8080/mirror///".into()),
                contact: None,
                ..Config::default()
            })
            .is_ok()
        );
        for url in [
            "ftp://host",
            "http://",
            "https://host:99999",
            "https://host/#fragment",
            "https://user@host",
        ] {
            assert!(
                Client::new(&Config {
                    url: Some(url.into()),
                    contact: None,
                    ..Config::default()
                })
                .is_err(),
                "{url}"
            );
        }
        assert!(
            Client::new(&Config {
                url: None,
                contact: Some("contact\r\nInjected: yes".into()),
                ..Config::default()
            })
            .is_err()
        );
    }
}
