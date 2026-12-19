use std::{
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

#[derive(PartialEq, Eq)]
pub struct Duplicates {
    pub scan: Option<u64>,
    pub state: DupeState,
    pub done: u64,
    pub total: u64,
    pub moved: Option<u64>,
    pub skipped: Vec<(String, String)>,
    pub groups: Vec<DupeGroup>,
}

impl Duplicates {
    pub(super) fn from_fields(fields: Fields) -> Result<Self> {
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
            groups: Vec::new(),
        };
        let mut skipped = None;
        for (key, value) in fields.0 {
            match key.as_str() {
                "scan" => status.scan = Some(dupe_number(&value)?),
                "done" => status.done = dupe_number(&value)?,
                "total" => status.total = dupe_number(&value)?,
                "moved" => status.moved = Some(dupe_number(&value)?),
                "skipped" => skipped = Some(value),
                "reason" => {
                    if let Some(path) = skipped.take() {
                        status.skipped.push((path, value));
                    }
                }
                "group" => status.groups.push(DupeGroup {
                    index: dupe_number(&value)?,
                    songs: 0,
                    bytes: 0,
                    roots: Vec::new(),
                }),
                key => {
                    if let Some(group) = status.groups.last_mut() {
                        match key {
                            "songs" => group.songs = dupe_number(&value)?,
                            "bytes" => group.bytes = dupe_number(&value)?,
                            "root" => group.roots.push(value),
                            _ => {}
                        }
                    }
                }
            }
        }
        Ok(status)
    }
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
        "invalid MPD duplicates response",
    )
    .into()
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
