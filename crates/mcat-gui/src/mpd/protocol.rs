use std::{
    collections::BTreeSet,
    fmt,
    io::{self, BufRead, BufReader, Write},
    net::TcpStream,
    sync::atomic::{AtomicBool, Ordering},
};

use super::TIMEOUT;

pub(super) fn quote(value: &str) -> Option<String> {
    let mut result = String::from("\"");
    for ch in value.chars() {
        match ch {
            '\r' | '\n' | '\0' => return None,
            '"' | '\\' => result.push('\\'),
            _ => {}
        }
        result.push(ch);
    }
    result.push('"');
    Some(result)
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub enum Playback {
    Playing,
    Paused,
    #[default]
    Stopped,
}

#[derive(Default)]
pub struct Status {
    pub state: Playback,
    pub volume: Option<u8>,
    pub shuffle: bool,
    pub repeat: bool,
    pub updating_db: Option<u32>,
    pub elapsed: f64,
    pub duration: f64,
    /// Queue position of the current song.
    pub position: Option<usize>,
}

impl Status {
    pub(super) fn from_fields(fields: &Fields) -> Self {
        let field = |key| fields.values(key).next();
        let time = field("time").and_then(|time| time.split_once(':'));
        let seconds = |value: &str| {
            value
                .parse::<f64>()
                .ok()
                .filter(|n| n.is_finite() && *n >= 0.0)
        };
        Self {
            state: match field("state") {
                Some("play") => Playback::Playing,
                Some("pause") => Playback::Paused,
                _ => Playback::Stopped,
            },
            volume: field("volume")
                .and_then(|n| n.parse().ok())
                .filter(|n| *n <= 100),
            shuffle: field("random") == Some("1"),
            repeat: field("repeat") == Some("1"),
            updating_db: field("updating_db").and_then(|n| n.parse().ok()),
            elapsed: field("elapsed")
                .and_then(seconds)
                .or_else(|| seconds(time?.0))
                .unwrap_or_default(),
            duration: field("duration")
                .and_then(seconds)
                .or_else(|| seconds(time?.1))
                .unwrap_or_default(),
            position: field("song").and_then(|n| n.parse().ok()),
        }
    }
}

#[derive(Default)]
pub struct Song {
    pub id: Option<u32>,
    pub file: String,
    pub title: String,
    pub artist: String,
}

impl Song {
    pub(super) fn from_fields(fields: &Fields) -> Self {
        let title = fields.values("Title").next().or_else(|| {
            fields
                .values("file")
                .next()
                .and_then(|file| file.rsplit('/').next())
        });
        Self {
            id: fields.values("Id").next().and_then(|id| id.parse().ok()),
            file: fields.values("file").next().unwrap_or_default().into(),
            title: title.unwrap_or_default().into(),
            artist: fields.values("Artist").collect::<Vec<_>>().join(", "),
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
pub struct Output {
    pub id: u32,
    pub name: String,
    pub enabled: bool,
}

pub(super) fn outputs(fields: &Fields) -> Vec<Output> {
    let mut outputs = Vec::new();
    let mut current = None;
    for (key, value) in &fields.0 {
        if key == "outputid" {
            outputs.extend(current.take());
            current = value.parse().ok().map(|id| Output {
                id,
                name: String::new(),
                enabled: false,
            });
        } else if let Some(output) = &mut current {
            match key.as_str() {
                "outputname" => output.name.clone_from(value),
                "outputenabled" => output.enabled = value == "1",
                _ => {}
            }
        }
    }
    outputs.extend(current);
    outputs
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum DupeState {
    Idle,
    Scanning,
    Trashing,
    Done,
    Cancelled,
    Failed,
}

impl DupeState {
    pub fn busy(self) -> bool {
        matches!(self, Self::Scanning | Self::Trashing)
    }
}

pub type Duplicates = JobStatus<DupeGroup>;
pub type Editions = JobStatus<EditionGroup>;

#[derive(PartialEq, Eq)]
pub struct JobStatus<G> {
    pub scan: Option<u64>,
    pub state: DupeState,
    pub done: u64,
    pub total: u64,
    pub moved: Option<u64>,
    pub skipped: Vec<(String, String)>,
    /// The editions list still contains identical copies because that scan has not run.
    pub identical_unknown: bool,
    pub groups: Vec<G>,
}

impl<G> JobStatus<G> {
    fn parse(
        fields: Fields,
        mut parse_group: impl FnMut(&mut Vec<G>, &str, String) -> Result<()>,
    ) -> Result<Self> {
        let state = match fields.values("state").next() {
            Some("idle") => DupeState::Idle,
            Some("scanning") => DupeState::Scanning,
            Some("trashing") => DupeState::Trashing,
            Some("done") => DupeState::Done,
            Some("cancelled") => DupeState::Cancelled,
            Some("failed") => DupeState::Failed,
            _ => return Err(invalid_duplicates()),
        };
        let mut status = Self {
            scan: None,
            state,
            done: 0,
            total: 0,
            moved: None,
            skipped: Vec::new(),
            identical_unknown: false,
            groups: Vec::new(),
        };
        let mut skipped = None;
        for (key, value) in fields.0 {
            match key.as_str() {
                "scan" => status.scan = Some(dupe_number(&value)?),
                "done" => status.done = dupe_number(&value)?,
                "total" => status.total = dupe_number(&value)?,
                "moved" => status.moved = Some(dupe_number(&value)?),
                "identical_unknown" => status.identical_unknown = value == "1",
                "skipped" => skipped = Some(value),
                "reason" => {
                    if let Some(path) = skipped.take() {
                        status.skipped.push((path, value));
                    }
                }
                key => parse_group(&mut status.groups, key, value)?,
            }
        }
        Ok(status)
    }
}

impl Duplicates {
    pub(super) fn from_fields(fields: Fields) -> Result<Self> {
        Self::parse(fields, |groups, key, value| {
            if key == "group" {
                groups.push(DupeGroup {
                    index: dupe_number(&value)?,
                    songs: 0,
                    bytes: 0,
                    roots: Vec::new(),
                });
            } else if let Some(group) = groups.last_mut() {
                match key {
                    "songs" => group.songs = dupe_number(&value)?,
                    "bytes" => group.bytes = dupe_number(&value)?,
                    "root" => group.roots.push(value),
                    _ => {}
                }
            }
            Ok(())
        })
    }
}

impl Editions {
    pub(super) fn from_fields(fields: Fields) -> Result<Self> {
        Self::parse(fields, |groups, key, value| {
            if key == "group" {
                groups.push(EditionGroup {
                    index: dupe_number(&value)?,
                    ..EditionGroup::default()
                });
            } else if let Some(group) = groups.last_mut() {
                match key {
                    "artist" => group.artist = value,
                    "title" => group.title = value,
                    "edition" => group.editions.push(Edition {
                        index: dupe_number(&value)?,
                        ..Edition::default()
                    }),
                    key => {
                        if let Some(edition) = group.editions.last_mut() {
                            match key {
                                "album" => edition.album = value,
                                "songs" => edition.songs = dupe_number(&value)?,
                                "bytes" => edition.bytes = dupe_number(&value)?,
                                "lossless" => edition.lossless = dupe_number::<u8>(&value)? != 0,
                                "bitrate" => edition.bitrate = dupe_number(&value)?,
                                "folder" => edition.folders.push(value),
                                "frees" => edition.frees = dupe_number(&value)?,
                                "stays" => edition.stays = dupe_number(&value)?,
                                _ => {}
                            }
                        }
                    }
                }
            }
            Ok(())
        })
    }
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct EditionGroup {
    pub index: usize,
    pub artist: String,
    pub title: String,
    pub editions: Vec<Edition>,
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct Edition {
    pub index: usize,
    pub album: String,
    pub songs: u64,
    pub bytes: u64,
    pub lossless: bool,
    pub bitrate: u64,
    pub folders: Vec<String>,
    pub frees: u64,
    pub stays: u64,
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct EditionSong {
    pub edition: usize,
    pub path: String,
    pub title: String,
    pub time: u64,
    pub kept: Option<String>,
}

pub(super) fn edition_songs(fields: Fields) -> Result<Vec<EditionSong>> {
    let mut edition = 0;
    let mut songs = Vec::<EditionSong>::new();
    for (key, value) in fields.0 {
        match key.as_str() {
            "edition" => edition = dupe_number(&value)?,
            "song" => songs.push(EditionSong {
                edition,
                path: value,
                ..EditionSong::default()
            }),
            key => {
                if let Some(song) = songs.last_mut() {
                    match key {
                        "title" => song.title = value,
                        "time" => song.time = dupe_number(&value)?,
                        "kept" => song.kept = Some(value),
                        _ => {}
                    }
                }
            }
        }
    }
    Ok(songs)
}

#[derive(PartialEq, Eq)]
pub struct DupeGroup {
    pub index: usize,
    pub songs: u64,
    pub bytes: u64,
    pub roots: Vec<String>,
}

#[derive(Debug, PartialEq, Eq)]
pub struct DupeSong {
    pub size: u64,
    pub copies: Vec<String>,
}

pub(super) fn dupe_songs(fields: Fields) -> Result<Vec<DupeSong>> {
    let mut songs = Vec::<DupeSong>::new();
    for (key, value) in fields.0 {
        match key.as_str() {
            "size" => songs.push(DupeSong {
                size: dupe_number(&value)?,
                copies: Vec::new(),
            }),
            "copy" => songs
                .last_mut()
                .ok_or_else(invalid_duplicates)?
                .copies
                .push(value),
            _ => {}
        }
    }
    Ok(songs)
}

fn dupe_number<T: std::str::FromStr>(value: &str) -> Result<T> {
    value.parse().map_err(|_| invalid_duplicates())
}

fn invalid_duplicates() -> Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        "invalid MPD duplicate or edition response",
    )
    .into()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TagState {
    Searching,
    Done,
    Failed,
    Cancelled,
}

pub struct TagSearch {
    pub id: u64,
    pub state: TagState,
    pub done: u64,
    pub total: u64,
    pub error: String,
    pub artist: String,
    pub album: String,
    pub songs: usize,
    pub skipped: usize,
    pub ambiguous: bool,
    pub albums: Vec<TagAlbum>,
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct TagQueue {
    pub waiting: bool,
    pub wait_seconds: Option<u64>,
    pub batches: Vec<TagBatch>,
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct TagBatch {
    pub id: u64,
    pub status: String,
    pub label: String,
    pub queued: u64,
    pub running: u64,
    pub written: u64,
    pub unchanged: u64,
    pub review: u64,
    pub failed: u64,
    pub skipped: u64,
    pub undo_remaining: Option<u64>,
    pub current: Option<(String, String)>,
}

impl TagQueue {
    pub(super) fn from_fields(fields: Fields) -> Result<Self> {
        let mut queue = Self::default();
        for (key, value) in fields.0 {
            match key.as_str() {
                "waiting" => queue.waiting = value == "1",
                "wait_seconds" => queue.wait_seconds = Some(tag_number(&value)?),
                "batch" => queue.batches.push(TagBatch {
                    id: tag_number(&value)?,
                    ..TagBatch::default()
                }),
                key => {
                    if let Some(batch) = queue.batches.last_mut() {
                        match key {
                            "status" => batch.status = value,
                            "label" => batch.label = value,
                            "queued" => batch.queued = tag_number(&value)?,
                            "running" => batch.running = tag_number(&value)?,
                            "written" => batch.written = tag_number(&value)?,
                            "unchanged" => batch.unchanged = tag_number(&value)?,
                            "review" => batch.review = tag_number(&value)?,
                            "failed" => batch.failed = tag_number(&value)?,
                            "skipped" => batch.skipped = tag_number(&value)?,
                            "undo_remaining" => batch.undo_remaining = Some(tag_number(&value)?),
                            "current_artist" => batch.current.get_or_insert_default().0 = value,
                            "current_album" => batch.current.get_or_insert_default().1 = value,
                            _ => {}
                        }
                    }
                }
            }
        }
        Ok(queue)
    }
}

#[derive(Default)]
pub struct TagAlbum {
    pub title: String,
    pub artist: String,
    pub year: String,
    pub proposals: Vec<TagProposal>,
}

#[derive(Default)]
pub struct TagProposal {
    pub index: usize,
    pub similarity: f64,
    pub pairs: usize,
    pub extra: usize,
    pub missing: usize,
    pub tracks: usize,
    pub date: String,
    pub country: String,
    pub format: String,
}

impl TagSearch {
    pub(super) fn from_fields(fields: Fields) -> Result<Self> {
        let state = match fields.values("state").next() {
            Some("searching") => TagState::Searching,
            Some("done") => TagState::Done,
            Some("failed") => TagState::Failed,
            Some("cancelled") => TagState::Cancelled,
            _ => return Err(invalid_tags()),
        };
        let mut search = Self {
            id: tag_search_id(&fields)?,
            state,
            done: 0,
            total: 0,
            error: String::new(),
            artist: String::new(),
            album: String::new(),
            songs: 0,
            skipped: 0,
            ambiguous: false,
            albums: Vec::new(),
        };
        let mut listing_albums = false;
        for (key, value) in fields.0 {
            match key.as_str() {
                "done" => search.done = tag_number(&value)?,
                "total" => search.total = tag_number(&value)?,
                "error" => search.error = value,
                "artist" if search.albums.is_empty() => search.artist = value,
                "album" if !listing_albums => search.album = value,
                "songs" => search.songs = tag_number(&value)?,
                "skipped" => search.skipped = tag_number(&value)?,
                "ambiguous" => {
                    listing_albums = true;
                    search.ambiguous = tag_number::<u8>(&value)? != 0;
                }
                "album" => {
                    tag_number::<usize>(&value)?;
                    search.albums.push(TagAlbum::default());
                }
                key => {
                    if let Some(album) = search.albums.last_mut() {
                        match key {
                            "title" => album.title = value,
                            "artist" => album.artist = value,
                            "year" => album.year = value,
                            "proposal" => album.proposals.push(TagProposal {
                                index: tag_number(&value)?,
                                ..TagProposal::default()
                            }),
                            key => {
                                if let Some(proposal) = album.proposals.last_mut() {
                                    match key {
                                        "similarity" => proposal.similarity = tag_number(&value)?,
                                        "pairs" => proposal.pairs = tag_number(&value)?,
                                        "extra" => proposal.extra = tag_number(&value)?,
                                        "missing" => proposal.missing = tag_number(&value)?,
                                        "tracks" => proposal.tracks = tag_number(&value)?,
                                        "date" => proposal.date = value,
                                        "country" => proposal.country = value,
                                        "format" => proposal.format = value,
                                        _ => {}
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
        Ok(search)
    }
}

#[derive(Default)]
pub struct TagTracks {
    pub songs: Vec<TagSong>,
    pub extra: Vec<String>,
    pub missing: Vec<String>,
}

#[derive(Default)]
pub struct TagSong {
    pub file: String,
    pub old: TagValues,
    pub new: TagValues,
    pub changes: Option<usize>,
    pub fields: Option<BTreeSet<String>>,
    pub refused: String,
}

#[derive(Default)]
pub struct TagValues {
    pub title: String,
    pub artist: String,
    pub album: String,
    pub album_artist: String,
    pub year: String,
    pub track: String,
    pub disc: String,
    pub release: String,
    pub release_group: String,
    pub recording: String,
    pub release_track: String,
}

impl TagValues {
    fn set(old: &mut Self, new: &mut Self, key: &str, value: String) {
        let (tags, key) = if let Some(key) = key.strip_prefix("old_") {
            (old, key)
        } else if let Some(key) = key.strip_prefix("new_") {
            (new, key)
        } else {
            return;
        };
        match key {
            "title" => tags.title = value,
            "artist" => tags.artist = value,
            "album" => tags.album = value,
            "albumartist" => tags.album_artist = value,
            "year" => tags.year = value,
            "track" => tags.track = value,
            "disc" => tags.disc = value,
            "release" => tags.release = value,
            "releasegroup" => tags.release_group = value,
            "recording" => tags.recording = value,
            "releasetrack" => tags.release_track = value,
            _ => {}
        }
    }
}

impl TagTracks {
    pub(super) fn from_fields(fields: Fields) -> Self {
        let mut tracks = Self::default();
        for (key, value) in fields.0 {
            match key.as_str() {
                "file" => tracks.songs.push(TagSong {
                    file: value,
                    ..TagSong::default()
                }),
                "extra" => tracks.extra.push(value),
                "missing" => tracks.missing.push(value),
                key => {
                    let Some(song) = tracks.songs.last_mut() else {
                        continue;
                    };
                    match key {
                        "changes" => {
                            song.changes = value.parse().ok();
                            continue;
                        }
                        "fields" => {
                            song.fields =
                                Some(value.split_whitespace().map(String::from).collect());
                            continue;
                        }
                        "refused" => {
                            song.refused = value;
                            continue;
                        }
                        _ => {}
                    }
                    TagValues::set(&mut song.old, &mut song.new, key, value);
                }
            }
        }
        tracks
    }
}

pub(super) fn tag_search_id(fields: &Fields) -> Result<u64> {
    tag_number(fields.values("search").next().ok_or_else(invalid_tags)?)
}

#[derive(Default)]
pub struct TagChange {
    pub id: u64,
    pub created: i64,
    pub running: bool,
    pub label: String,
    pub undo_of: Option<u64>,
    pub total: u64,
    pub done: u64,
    pub written: usize,
    pub skipped: usize,
    pub conflict: usize,
    pub can_undo: bool,
    pub undoable: Option<usize>,
    pub files: Vec<TagChangeFile>,
}

#[derive(Default)]
pub struct TagChangeFile {
    pub path: String,
    pub status: String,
    pub reason: String,
    pub can_undo: Option<bool>,
    pub old: TagValues,
    pub new: TagValues,
}

impl TagChangeFile {
    pub fn can_undo(&self) -> bool {
        self.can_undo.unwrap_or(self.status == "written")
    }
}

impl TagChange {
    pub fn undoable(&self) -> usize {
        self.undoable
            .unwrap_or(if self.can_undo { self.written } else { 0 })
    }

    pub(super) fn list(fields: Fields) -> Result<Vec<Self>> {
        let mut changes = Vec::<Self>::new();
        for (key, value) in fields.0 {
            if key == "change" {
                changes.push(Self {
                    id: tag_number(&value)?,
                    ..Self::default()
                });
                continue;
            }
            let Some(change) = changes.last_mut() else {
                continue;
            };
            if key == "file" {
                change.files.push(TagChangeFile {
                    path: value,
                    ..TagChangeFile::default()
                });
            } else if let Some(file) = change.files.last_mut() {
                match key.as_str() {
                    "status" => file.status = value,
                    "reason" => file.reason = value,
                    "can_undo" => file.can_undo = Some(tag_number::<u8>(&value)? == 1),
                    key => TagValues::set(&mut file.old, &mut file.new, key, value),
                }
            } else {
                match key.as_str() {
                    "created" => change.created = tag_number(&value)?,
                    "state" => change.running = value == "running",
                    "label" => change.label = value,
                    "undo_of" => change.undo_of = Some(tag_number(&value)?),
                    "total" => change.total = tag_number(&value)?,
                    "done" => change.done = tag_number(&value)?,
                    "written" => change.written = tag_number(&value)?,
                    "skipped" => change.skipped = tag_number(&value)?,
                    "conflict" => change.conflict = tag_number(&value)?,
                    "can_undo" => change.can_undo = tag_number::<u8>(&value)? == 1,
                    "undoable" => change.undoable = Some(tag_number(&value)?),
                    _ => {}
                }
            }
        }
        changes.sort_unstable_by_key(|change| std::cmp::Reverse(change.id));
        Ok(changes)
    }

    pub(super) fn reply_id(fields: &Fields) -> Result<u64> {
        tag_number(fields.values("change").next().ok_or_else(invalid_tags)?)
    }
}

fn tag_number<T: std::str::FromStr>(value: &str) -> Result<T> {
    value.parse().map_err(|_| invalid_tags())
}

fn invalid_tags() -> Error {
    io::Error::new(io::ErrorKind::InvalidData, "invalid MPD tag response").into()
}

#[derive(Default)]
pub(super) struct Fields(pub(super) Vec<(String, String)>);

impl Fields {
    pub(super) fn values<'a>(&'a self, key: &'a str) -> impl Iterator<Item = &'a str> {
        self.0
            .iter()
            .filter(move |(name, _)| name.eq_ignore_ascii_case(key))
            .map(|(_, value)| value.as_str())
    }
}

#[derive(Debug, PartialEq, Eq)]
pub(super) struct Ack {
    code: u16,
    index: usize,
    command: String,
    pub(super) message: String,
}

impl Ack {
    pub(super) fn no_exist(&self) -> bool {
        self.code == 50
    }

    fn parse(line: &str) -> Option<Self> {
        let (position, rest) = line.strip_prefix("ACK [")?.split_once("] {")?;
        let (code, index) = position.split_once('@')?;
        let (command, message) = rest.split_once('}')?;
        Some(Self {
            code: code.parse().ok()?,
            index: index.parse().ok()?,
            command: command.into(),
            message: message.strip_prefix(' ').unwrap_or(message).into(),
        })
    }
}

#[derive(Debug)]
pub(super) enum Error {
    Io(io::Error),
    Ack(Ack),
    Argument(&'static str),
}

impl From<io::Error> for Error {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(error) => error.fmt(f),
            Self::Argument(message) => f.write_str(message),
            Self::Ack(ack) => write!(f, "{}: {}", ack.command, ack.message),
        }
    }
}

pub(super) type Result<T> = std::result::Result<T, Error>;

pub(super) struct Connection {
    reader: BufReader<TcpStream>,
}

impl Connection {
    pub(super) fn new(stream: TcpStream) -> io::Result<Self> {
        stream.set_read_timeout(Some(TIMEOUT))?;
        stream.set_write_timeout(Some(TIMEOUT))?;
        let mut reader = BufReader::new(stream);
        if !read_line(&mut reader, None)?.starts_with("OK MPD ") {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "invalid MPD greeting",
            ));
        }
        Ok(Self { reader })
    }

    pub(super) fn set_read_timeout(&self, timeout: std::time::Duration) -> io::Result<()> {
        self.reader.get_ref().set_read_timeout(Some(timeout))
    }

    pub(super) fn write_command(&mut self, command: &str) -> io::Result<()> {
        writeln!(self.reader.get_mut(), "{command}")
    }

    pub(super) fn command(&mut self, command: &str) -> Result<Fields> {
        self.write_command(command)?;
        self.response(None)
    }

    pub(super) fn picture(&mut self, command: &str, uri: &str) -> Result<Vec<u8>> {
        read_picture(|bytes| {
            self.write_command(&format!("{command} {uri} {}", bytes.len()))?;
            read_picture_chunk(&mut self.reader, bytes)
        })
    }

    pub(super) fn response(&mut self, running: Option<&AtomicBool>) -> Result<Fields> {
        read_response(&mut self.reader, running)
    }
}

pub(super) fn read_response(
    reader: &mut impl BufRead,
    running: Option<&AtomicBool>,
) -> Result<Fields> {
    let mut fields = Fields::default();
    loop {
        let line = read_line(reader, running)?;
        if line == "OK" {
            return Ok(fields);
        }
        if let Some(ack) = Ack::parse(&line) {
            return Err(Error::Ack(ack));
        }
        let (key, value) = line.split_once(": ").ok_or_else(|| {
            io::Error::new(io::ErrorKind::InvalidData, "invalid MPD response line")
        })?;
        if key == "binary" {
            return Err(io::Error::new(io::ErrorKind::Unsupported, "binary MPD response").into());
        }
        fields.0.push((key.into(), value.into()));
    }
}

const MAX_PICTURE_BYTES: usize = 32 * 1024 * 1024;

fn read_picture(mut chunk: impl FnMut(&mut Vec<u8>) -> Result<Option<usize>>) -> Result<Vec<u8>> {
    let mut bytes = Vec::new();
    let mut expected = None;
    loop {
        let offset = bytes.len();
        let size = chunk(&mut bytes)?.unwrap_or(0);
        if expected.is_some_and(|expected| expected != size)
            || bytes.len() > size
            || (bytes.len() == offset && offset < size)
        {
            return Err(invalid_picture());
        }
        if bytes.len() == size {
            return Ok(bytes);
        }
        expected = Some(size);
    }
}

fn read_picture_chunk(reader: &mut impl BufRead, bytes: &mut Vec<u8>) -> Result<Option<usize>> {
    let mut size = None;
    let mut has_binary = false;
    loop {
        let line = read_line(reader, None)?;
        if line == "OK" {
            return Ok(size);
        }
        if let Some(ack) = Ack::parse(&line) {
            return Err(Error::Ack(ack));
        }
        match line.split_once(": ") {
            Some(("size", value)) if size.is_none() => {
                size = Some(
                    value
                        .parse::<usize>()
                        .ok()
                        .filter(|&size| size <= MAX_PICTURE_BYTES)
                        .ok_or_else(invalid_picture)?,
                );
            }
            Some(("type", _)) => {}
            Some(("binary", value)) if !has_binary => {
                let offset = bytes.len();
                let count = value
                    .parse::<usize>()
                    .ok()
                    .filter(|&count| size.is_some_and(|size| count <= size.saturating_sub(offset)))
                    .ok_or_else(invalid_picture)?;
                bytes.resize(offset + count, 0);
                reader.read_exact(&mut bytes[offset..])?;
                let mut newline = [0];
                reader.read_exact(&mut newline)?;
                if newline != *b"\n" {
                    return Err(invalid_picture());
                }
                has_binary = true;
            }
            _ => return Err(invalid_picture()),
        }
    }
}

fn invalid_picture() -> Error {
    io::Error::new(io::ErrorKind::InvalidData, "invalid MPD picture response").into()
}

fn read_line(reader: &mut impl BufRead, running: Option<&AtomicBool>) -> io::Result<String> {
    let mut bytes = Vec::new();
    loop {
        match reader.read_until(b'\n', &mut bytes) {
            Ok(_) if bytes.last() == Some(&b'\n') => break,
            Ok(_) => {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "MPD closed the connection",
                ));
            }
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock
                ) && running.is_some_and(|active| active.load(Ordering::Relaxed)) => {}
            Err(error) => return Err(error),
        }
    }
    bytes.pop();
    if bytes.last() == Some(&b'\r') {
        bytes.pop();
    }
    String::from_utf8(bytes).map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tag_queue_parses_batch_summaries() {
        let reply = b"waiting: 1\nwait_seconds: 30\n\
            batch: 2\nstatus: active\nqueued: 8\nrunning: 1\nwritten: 2\nunchanged: 3\n\
            review: 4\nfailed: 5\nskipped: 6\nlabel: All albums\nundo_remaining: 2\n\
            current_directory: records\ncurrent_artist: The Beatles\ncurrent_album: Abbey Road\n\
            batch: 1\nstatus: stopped\nqueued: 1\nrunning: 0\nwritten: 0\nunchanged: 0\n\
            review: 0\nfailed: 0\nskipped: 0\nlabel: Selected albums\nOK\n";
        let fields = read_response(&mut reply.as_slice(), None).unwrap();
        assert_eq!(
            TagQueue::from_fields(fields).unwrap(),
            TagQueue {
                waiting: true,
                wait_seconds: Some(30),
                batches: vec![
                    TagBatch {
                        id: 2,
                        status: "active".into(),
                        label: "All albums".into(),
                        queued: 8,
                        running: 1,
                        written: 2,
                        unchanged: 3,
                        review: 4,
                        failed: 5,
                        skipped: 6,
                        undo_remaining: Some(2),
                        current: Some(("The Beatles".into(), "Abbey Road".into())),
                    },
                    TagBatch {
                        id: 1,
                        status: "stopped".into(),
                        label: "Selected albums".into(),
                        queued: 1,
                        ..TagBatch::default()
                    },
                ],
            }
        );
    }

    #[test]
    fn tag_search_parses_album_groups_and_proposals() {
        let reply = b"search: 42\nstate: done\nuri: records\nartist: Local Artist\nalbum: 3\n\
            songs: 10\nskipped: 2\nconfidence: strong\nambiguous: 1\n\
            album: 0\ntitle: First Album\nartist: First Artist\nyear: 2001\n\
            proposal: 0\nrelease: first\nsimilarity: 97.5\npairs: 9\nextra: 1\nmissing: 2\n\
            date: 2001-02-03\ncountry: IT\nformat: CD\ntracks: 11\n\
            proposal: 1\nrelease: second\nsimilarity: 96.0\ntracks: 10\n\
            album: 1\ntitle: Second Album\nartist: Second Artist\n\
            proposal: 2\nrelease: third\nsimilarity: 95.0\ntracks: 12\nfuture: ignored\nOK\n";
        let fields = read_response(&mut reply.as_slice(), None).unwrap();
        let search = TagSearch::from_fields(fields).unwrap();
        assert_eq!((search.id, search.state), (42, TagState::Done));
        assert_eq!(
            (search.artist.as_str(), search.album.as_str()),
            ("Local Artist", "3")
        );
        assert_eq!((search.songs, search.skipped), (10, 2));
        assert_eq!(
            (search.done, search.total, search.error.as_str()),
            (0, 0, "")
        );
        assert!(search.ambiguous);
        let [first, second] = search.albums.as_slice() else {
            panic!("expected two album groups");
        };
        assert_eq!(
            (
                first.title.as_str(),
                first.artist.as_str(),
                first.year.as_str()
            ),
            ("First Album", "First Artist", "2001")
        );
        assert_eq!(
            (
                second.title.as_str(),
                second.artist.as_str(),
                second.year.as_str()
            ),
            ("Second Album", "Second Artist", "")
        );
        assert_eq!(first.proposals.len(), 2);
        assert_eq!(second.proposals.len(), 1);
        let proposal = &first.proposals[0];
        assert_eq!((proposal.index, proposal.similarity), (0, 97.5));
        assert_eq!(
            (
                proposal.pairs,
                proposal.extra,
                proposal.missing,
                proposal.tracks
            ),
            (9, 1, 2, 11)
        );
        assert_eq!(
            (
                proposal.date.as_str(),
                proposal.country.as_str(),
                proposal.format.as_str()
            ),
            ("2001-02-03", "IT", "CD")
        );
        assert_eq!(first.proposals[1].index, 1);
        assert!(first.proposals[1].format.is_empty());
        assert_eq!(second.proposals[0].index, 2);
    }

    #[test]
    fn tag_tracks_parses_old_and_new_values_and_unmatched_tracks() {
        let reply = b"file: records/one.wav\nold_title: One\nold_album: Local Album\n\
            old_artist: Local Artist\nold_albumartist: Local Album Artist\nold_track: 01\n\
            new_title: First\nnew_artist: Release Artist\nnew_album: Release Album\n\
            new_albumartist: Release Album Artist\nnew_year: 2001\nnew_track: 2\nnew_disc: 1\n\
            old_release: old-release\nnew_release: release\nnew_releasegroup: group\n\
            new_recording: recording\nnew_releasetrack: track\nchanges: 4\nfields: title album artist release\n\
            file: records/two.wav\nold_title: Two\nnew_title: Second\nchanges: invalid\nrefused: unsupported\n\
            file: records/three.wav\nchanges: 0\nfields: \n\
            extra: records/extra.wav\nmissing: 1-3 Third\nOK\n";
        let fields = read_response(&mut reply.as_slice(), None).unwrap();
        let tracks = TagTracks::from_fields(fields);
        let [first, second, third] = tracks.songs.as_slice() else {
            panic!("expected three matched songs");
        };
        assert_eq!(first.file, "records/one.wav");
        assert_eq!(first.old.title, "One");
        assert_eq!(first.old.album, "Local Album");
        assert_eq!(first.old.artist, "Local Artist");
        assert_eq!(first.old.album_artist, "Local Album Artist");
        assert_eq!(first.old.track, "01");
        assert!(first.old.year.is_empty());
        assert!(first.old.disc.is_empty());
        assert_eq!(first.new.title, "First");
        assert_eq!(first.new.artist, "Release Artist");
        assert_eq!(first.new.album, "Release Album");
        assert_eq!(first.new.album_artist, "Release Album Artist");
        assert_eq!(first.new.year, "2001");
        assert_eq!(first.new.track, "2");
        assert_eq!(first.new.disc, "1");
        assert_eq!(first.old.release, "old-release");
        assert_eq!(first.new.release, "release");
        assert_eq!(first.new.release_group, "group");
        assert_eq!(first.new.recording, "recording");
        assert_eq!(first.new.release_track, "track");
        assert_eq!(first.changes, Some(4));
        assert_eq!(
            first.fields,
            Some(
                ["album", "artist", "release", "title"]
                    .map(String::from)
                    .into()
            )
        );
        assert_eq!(second.changes, None);
        assert_eq!(second.fields, None);
        assert_eq!(third.fields, Some(BTreeSet::new()));
        assert_eq!(second.refused, "unsupported");
        assert_eq!(second.file, "records/two.wav");
        assert_eq!(second.old.title, "Two");
        assert_eq!(second.new.title, "Second");
        assert!(second.new.track.is_empty());
        assert_eq!(tracks.extra, ["records/extra.wav"]);
        assert_eq!(tracks.missing, ["1-3 Third"]);
    }

    #[test]
    fn tag_changes_parses_undo_counts_and_file_eligibility() {
        let reply = b"change: 7\nwritten: 2\ncan_undo: 1\nundoable: 1\n\
            file: records/restored.flac\nstatus: written\ncan_undo: 0\n\
            file: records/conflict.flac\nstatus: conflict\ncan_undo: 1\n\
            old_year: 1999-12-31\nnew_year: 2000\nold_track: 01/9\nnew_track: 2\n\
            change: 6\nwritten: 1\ncan_undo: 1\n\
            file: records/legacy.flac\nstatus: written\n\
            file: records/skipped.flac\nstatus: skipped\nOK\n";
        let changes = TagChange::list(read_response(&mut reply.as_slice(), None).unwrap()).unwrap();
        let [current, legacy] = changes.as_slice() else {
            panic!("expected two changes");
        };
        assert_eq!(current.undoable(), 1);
        assert!(!current.files[0].can_undo());
        assert!(current.files[1].can_undo());
        assert_eq!(current.files[1].old.year, "1999-12-31");
        assert_eq!(current.files[1].new.year, "2000");
        assert_eq!(current.files[1].old.track, "01/9");
        assert_eq!(current.files[1].new.track, "2");
        assert_eq!(legacy.undoable(), 1);
        assert!(legacy.files[0].can_undo());
        assert!(!legacy.files[1].can_undo());

        for reply in [
            "change: 7\nundoable: invalid\nOK\n",
            "change: 7\nfile: records/one.flac\ncan_undo: invalid\nOK\n",
        ] {
            let fields = read_response(&mut reply.as_bytes(), None).unwrap();
            assert!(TagChange::list(fields).is_err());
        }
    }

    #[test]
    fn tag_changes_parses_history_details_and_acknowledged_id() {
        let reply = b"file: ignored\nchange: 7\ncreated: 100\nstate: done\nlabel: Old record\n\
            total: 3\ndone: 3\nwritten: 1\nskipped: 1\nconflict: 1\ncan_undo: 1\n\
            file: records/one.flac\nstatus: skipped\nreason: in use\n\
            file: records/two.flac\nstatus: written\nold_album: Old\nnew_album: New\n\
            change: 8\nstate: running\nundo_of: 7\nunknown: ignored\nOK\n";
        let fields = read_response(&mut reply.as_slice(), None).unwrap();
        assert_eq!(TagChange::reply_id(&fields).unwrap(), 7);
        let changes = TagChange::list(fields).unwrap();
        let [undo, write] = changes.as_slice() else {
            panic!("expected two changes")
        };
        assert_eq!((undo.id, undo.undo_of, undo.running), (8, Some(7), true));
        assert_eq!(
            (
                write.created,
                write.total,
                write.done,
                write.written,
                write.skipped,
                write.conflict
            ),
            (100, 3, 3, 1, 1, 1)
        );
        assert!(write.can_undo);
        assert_eq!(write.label, "Old record");
        assert_eq!(write.files[0].path, "records/one.flac");
        assert_eq!(write.files[0].status, "skipped");
        assert_eq!(write.files[0].reason, "in use");
        assert_eq!(write.files[1].old.album, "Old");
        assert_eq!(write.files[1].new.album, "New");
        let invalid = read_response(&mut &b"change: invalid\nOK\n"[..], None).unwrap();
        assert!(TagChange::reply_id(&invalid).is_err());
        assert!(TagChange::list(invalid).is_err());
    }

    #[test]
    fn edition_status_parses_groups_and_trash_report() {
        let reply = b"scan: 42\nstate: done\nmoved: 3\n\
            skipped: B/one.wav\nreason: kept file does not play to the end\n\
            group: 4\nartist: The Band\ntitle: An Album\n\
            edition: 0\nalbum: An Album (Remaster)\nsongs: 12\nbytes: 4000\nlossless: 1\nbitrate: 1100\n\
            folder: A/CD 1\nfolder: A/CD 2\nfrees: 1200\nstays: 0\n\
            edition: 2\nalbum: An Album\nsongs: 10\nbytes: 1200\nlossless: 0\nbitrate: 320\n\
            folder: B\nfrees: 3500\nstays: 2\n\
            group: 8\nartist: Another Band\ntitle: Another Album\n\
            edition: 1\nalbum: Another Album\nsongs: 2\nbytes: 10\nlossless: 0\nbitrate: 0\nfrees: 0\nstays: 0\nOK\n";
        let fields = read_response(&mut reply.as_slice(), None).unwrap();
        let status = Editions::from_fields(fields).unwrap();
        assert_eq!(
            (status.scan, status.state, status.moved),
            (Some(42), DupeState::Done, Some(3))
        );
        assert_eq!(
            status.skipped,
            [(
                "B/one.wav".into(),
                "kept file does not play to the end".into()
            )]
        );
        assert_eq!(status.groups.len(), 2);
        let group = &status.groups[0];
        assert_eq!(group.index, 4);
        assert_eq!(group.artist, "The Band");
        assert_eq!(group.title, "An Album");
        assert_eq!(
            group.editions,
            [
                Edition {
                    index: 0,
                    album: "An Album (Remaster)".into(),
                    songs: 12,
                    bytes: 4000,
                    lossless: true,
                    bitrate: 1_100,
                    folders: vec!["A/CD 1".into(), "A/CD 2".into()],
                    frees: 1200,
                    stays: 0,
                },
                Edition {
                    index: 2,
                    album: "An Album".into(),
                    songs: 10,
                    bytes: 1200,
                    lossless: false,
                    bitrate: 320,
                    folders: vec!["B".into()],
                    frees: 3500,
                    stays: 2,
                },
            ]
        );
        assert_eq!(status.groups[1].index, 8);
        assert_eq!(status.groups[1].editions[0].index, 1);
    }

    #[test]
    fn edition_song_reply_parses_matches_and_unmatched_tracks() {
        let reply = b"edition: 0\nsong: Original/one.flac\ntitle: One\ntime: 95\n\
            edition: 3\nsong: Remaster/one.wav\ntitle: One\ntime: 96\nkept: Original/one.flac\n\
            edition: 3\nsong: Remaster/bonus.wav\ntitle: Bonus\ntime: 120\nOK\n";
        let fields = read_response(&mut reply.as_slice(), None).unwrap();
        assert_eq!(
            edition_songs(fields).unwrap(),
            [
                EditionSong {
                    edition: 0,
                    path: "Original/one.flac".into(),
                    title: "One".into(),
                    time: 95,
                    kept: None
                },
                EditionSong {
                    edition: 3,
                    path: "Remaster/one.wav".into(),
                    title: "One".into(),
                    time: 96,
                    kept: Some("Original/one.flac".into())
                },
                EditionSong {
                    edition: 3,
                    path: "Remaster/bonus.wav".into(),
                    title: "Bonus".into(),
                    time: 120,
                    kept: None
                },
            ]
        );
    }

    #[test]
    fn duplicate_states_and_progress() {
        for (wire, expected, busy) in [
            ("idle", DupeState::Idle, false),
            ("scanning", DupeState::Scanning, true),
            ("trashing", DupeState::Trashing, true),
            ("done", DupeState::Done, false),
            ("cancelled", DupeState::Cancelled, false),
            ("failed", DupeState::Failed, false),
        ] {
            let reply = if wire == "idle" {
                "state: idle\nOK\n".to_owned()
            } else if busy {
                format!("scan: 42\nstate: {wire}\ndone: 12\ntotal: 373\nOK\n")
            } else {
                format!("scan: 42\nstate: {wire}\nOK\n")
            };
            let fields = read_response(&mut reply.as_bytes(), None).unwrap();
            let status = Duplicates::from_fields(fields).unwrap();
            assert_eq!(status.state, expected);
            assert_eq!(status.state.busy(), busy);
            assert_eq!(status.scan, (wire != "idle").then_some(42));
            assert_eq!(
                (status.done, status.total),
                if busy { (12, 373) } else { (0, 0) }
            );
            assert_eq!(status.moved, None);
        }
    }

    #[test]
    fn duplicate_groups_and_trash_report() {
        let reply = b"scan: 42\nstate: done\nmoved: 3\n\
            skipped: B/one.wav\nreason: in use\n\
            skipped: C/two.wav\nreason: trash failed\n\
            group: 0\nsongs: 2\nbytes: 10\nroot: A: Demo\nroot: B\n\
            group: 4\nsongs: 1\nbytes: 8\nroot: C\nroot: D\nOK\n";
        let fields = read_response(&mut reply.as_slice(), None).unwrap();
        let status = Duplicates::from_fields(fields).unwrap();
        assert_eq!(status.moved, Some(3));
        assert_eq!(
            status.skipped,
            [
                ("B/one.wav".into(), "in use".into()),
                ("C/two.wav".into(), "trash failed".into()),
            ]
        );
        assert_eq!(status.groups.len(), 2);
        let first = &status.groups[0];
        assert_eq!((first.index, first.songs, first.bytes), (0, 2, 10));
        assert_eq!(first.roots, ["A: Demo", "B"]);
        let second = &status.groups[1];
        assert_eq!((second.index, second.songs, second.bytes), (4, 1, 8));
        assert_eq!(second.roots, ["C", "D"]);
    }

    #[test]
    fn duplicate_song_sizes_and_copies() {
        let reply = b"size: 5\ncopy: A: Demo/one.wav\ncopy: B/one.wav\n\
            size: 8\ncopy: A: Demo/two.wav\ncopy: B/two.wav\ncopy: C/two.wav\nOK\n";
        let fields = read_response(&mut reply.as_slice(), None).unwrap();
        let songs = dupe_songs(fields).unwrap();
        assert_eq!(songs.len(), 2);
        assert_eq!(songs[0].size, 5);
        assert_eq!(songs[0].copies, ["A: Demo/one.wav", "B/one.wav"]);
        assert_eq!(songs[1].size, 8);
        assert_eq!(
            songs[1].copies,
            ["A: Demo/two.wav", "B/two.wav", "C/two.wav"]
        );
    }

    #[test]
    fn status_parses_optional_updating_db() {
        let active = read_response(&mut &b"state: stop\nupdating_db: 42\nOK\n"[..], None).unwrap();
        let inactive = read_response(&mut &b"state: stop\nOK\n"[..], None).unwrap();
        assert_eq!(Status::from_fields(&active).updating_db, Some(42));
        assert_eq!(Status::from_fields(&inactive).updating_db, None);
    }

    #[test]
    fn reads_picture_across_binary_chunks() {
        let mut reader = BufReader::with_capacity(
            3,
            &b"size: 8\ntype: image/jpeg\nbinary: 4\n\xff\nOK\nOK\nsize: 8\nbinary: 4\n\0ACK\nOK\nvolume: 60\nOK\n"[..],
        );
        let mut offsets = Vec::new();
        let bytes = read_picture(|bytes| {
            offsets.push(bytes.len());
            read_picture_chunk(&mut reader, bytes)
        })
        .unwrap();
        assert_eq!(offsets, [0, 4]);
        assert_eq!(bytes, b"\xff\nOK\0ACK");
        assert_eq!(
            read_response(&mut reader, None)
                .unwrap()
                .values("volume")
                .next(),
            Some("60")
        );
    }

    #[test]
    fn rejects_incomplete_picture_and_supports_missing_art() {
        let mut empty = &b"OK\n"[..];
        assert!(
            read_picture(|bytes| read_picture_chunk(&mut empty, bytes))
                .unwrap()
                .is_empty()
        );
        let mut missing = &b"ACK [50@0] {albumart} No file exists\n"[..];
        assert!(matches!(
            read_picture(|bytes| read_picture_chunk(&mut missing, bytes)),
            Err(Error::Ack(ack)) if ack.no_exist()
        ));
        let mut stalled = &b"size: 5\nbinary: 0\n\nOK\n"[..];
        assert!(read_picture(|bytes| read_picture_chunk(&mut stalled, bytes)).is_err());
        let mut bad_newline = &b"size: 1\nbinary: 1\nxOK\n"[..];
        assert!(read_picture(|bytes| read_picture_chunk(&mut bad_newline, bytes)).is_err());
    }

    #[test]
    fn quotes_mpd_arguments() {
        assert_eq!(
            quote(r#"Road "mix" \ live"#).as_deref(),
            Some(r#""Road \"mix\" \\ live""#)
        );
        assert_eq!(quote(""), Some("\"\"".into()));
        assert_eq!(quote("name\nclear"), None);
    }

    #[test]
    fn parses_status_response() {
        let fields = read_response(&mut &b"volume: 42\nstate: play\nelapsed: 12.75\nduration: 245.5\ntime: 12:245\nrandom: 1\nrepeat: 0\nOK\n"[..], None).unwrap();
        let status = Status::from_fields(&fields);
        assert!(status.state == Playback::Playing);
        assert_eq!(status.volume, Some(42));
        assert!(status.shuffle);
        assert!(!status.repeat);
        assert_eq!(status.elapsed, 12.75);
        assert_eq!(status.duration, 245.5);
    }

    #[test]
    fn parses_outputs() {
        let fields = read_response(&mut &b"outputid: 4\noutputname: USB: DAC\nplugin: alsa\noutputenabled: 1\noutputid: 8\noutputname: Sonos\noutputenabled: 0\nOK\n"[..], None).unwrap();
        assert_eq!(
            outputs(&fields),
            [
                Output {
                    id: 4,
                    name: "USB: DAC".into(),
                    enabled: true
                },
                Output {
                    id: 8,
                    name: "Sonos".into(),
                    enabled: false
                },
            ]
        );
    }

    #[test]
    fn parses_ack() {
        let result = read_response(&mut &b"ACK [50@2] {load} No such playlist\n"[..], None);
        let Err(Error::Ack(ack)) = result else {
            panic!("expected an ACK")
        };
        assert_eq!(
            ack,
            Ack {
                code: 50,
                index: 2,
                command: "load".into(),
                message: "No such playlist".into()
            }
        );
    }
}
