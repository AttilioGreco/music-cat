use std::{
    collections::{BTreeSet, HashMap},
    fs, io,
    path::{Path, PathBuf},
    str::FromStr,
    time::{Duration, UNIX_EPOCH},
};

use lofty::{
    config::{ParseOptions, ParsingMode},
    error::FileParseError,
    file::{AudioFile, TaggedFile, TaggedFileExt},
    probe::Probe,
    tag::{Accessor, ItemKey},
};
use rusqlite::{
    Connection, OptionalExtension, Row, TransactionBehavior, functions::FunctionFlags, params,
    params_from_iter,
};
use walkdir::WalkDir;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error(transparent)]
    Database(#[from] rusqlite::Error),
    #[error(transparent)]
    Io(#[from] io::Error),
    #[error(transparent)]
    Audio(#[from] FileParseError),
    #[error(transparent)]
    Walk(#[from] walkdir::Error),
    #[error("not a music directory: {0}")]
    InvalidRoot(PathBuf),
    #[error("unknown MPD tag: {0}")]
    UnknownTag(String),
    #[error("{0}")]
    Retag(String),
    #[error("{0}")]
    TagQueue(String),
    #[error(transparent)]
    RetagJson(#[from] serde_json::Error),
}

pub type Result<T> = std::result::Result<T, Error>;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Track {
    pub id: i64,
    pub path: String,
    pub mtime: i64,
    pub title: Option<String>,
    pub artist: Option<String>,
    pub album: Option<String>,
    pub album_artist: Option<String>,
    pub genre: Option<String>,
    pub date: Option<String>,
    pub track_no: Option<u32>,
    pub disc_no: Option<u32>,
    pub duration: Duration,
}

pub struct Library {
    pub(crate) conn: Connection,
    pub(crate) root: PathBuf,
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct UpdateStats {
    pub added: usize,
    pub updated: usize,
    pub removed: usize,
}

#[derive(Debug, PartialEq, Eq)]
pub struct Stats {
    pub artists: usize,
    pub albums: usize,
    pub songs: usize,
    pub total_duration: Duration,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tag {
    Artist,
    AlbumArtist,
    Album,
    Title,
    Track,
    Disc,
    Genre,
    Date,
}

impl FromStr for Tag {
    type Err = Error;

    fn from_str(name: &str) -> Result<Self> {
        match name.to_ascii_lowercase().as_str() {
            "artist" => Ok(Self::Artist),
            "albumartist" => Ok(Self::AlbumArtist),
            "album" => Ok(Self::Album),
            "title" => Ok(Self::Title),
            "track" => Ok(Self::Track),
            "disc" => Ok(Self::Disc),
            "genre" => Ok(Self::Genre),
            "date" => Ok(Self::Date),
            _ => Err(Error::UnknownTag(name.to_owned())),
        }
    }
}

impl Tag {
    fn column(self) -> &'static str {
        match self {
            Self::Artist => "artist",
            Self::AlbumArtist => "album_artist",
            Self::Album => "album",
            Self::Title => "title",
            Self::Track => "CAST(track_no AS TEXT)",
            Self::Disc => "CAST(disc_no AS TEXT)",
            Self::Genre => "genre",
            Self::Date => "date",
        }
    }
}

const SELECT_TRACKS: &str = "SELECT id, path, mtime, title, artist, album, album_artist,
    genre, date, track_no, disc_no, duration_ms FROM tracks";

impl Track {
    fn from_row(row: &Row<'_>) -> rusqlite::Result<Self> {
        Ok(Self {
            id: row.get(0)?,
            path: row.get(1)?,
            mtime: row.get(2)?,
            title: row.get(3)?,
            artist: row.get(4)?,
            album: row.get(5)?,
            album_artist: row.get(6)?,
            genre: row.get(7)?,
            date: row.get(8)?,
            track_no: row.get(9)?,
            disc_no: row.get(10)?,
            duration: Duration::from_millis(row.get::<_, i64>(11)? as u64),
        })
    }
}

impl Library {
    pub fn open(db_path: &Path, root: &Path) -> Result<Self> {
        if let Some(parent) = db_path.parent().filter(|path| !path.as_os_str().is_empty()) {
            fs::create_dir_all(parent)?;
        }
        let mut conn = Connection::open(db_path)?;
        conn.pragma_update(None, "journal_mode", "WAL")?;
        // The journal must survive a power loss once replacement is allowed.
        conn.pragma_update(None, "synchronous", "FULL")?;
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS tracks (
                id INTEGER PRIMARY KEY,
                path TEXT NOT NULL UNIQUE,
                mtime INTEGER NOT NULL,
                title TEXT,
                artist TEXT,
                album TEXT,
                album_artist TEXT,
                genre TEXT,
                date TEXT,
                track_no INTEGER,
                disc_no INTEGER,
                duration_ms INTEGER NOT NULL
            );
            CREATE TABLE IF NOT EXISTS retag_operations (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                created_at INTEGER NOT NULL,
                status TEXT NOT NULL CHECK(status IN ('running', 'done')),
                release_mbid TEXT NOT NULL,
                label TEXT NOT NULL,
                undo_of INTEGER REFERENCES retag_operations(id)
            );
            CREATE TABLE IF NOT EXISTS retag_files (
                operation_id INTEGER NOT NULL REFERENCES retag_operations(id),
                path TEXT NOT NULL,
                original_tags TEXT,
                new_tags TEXT NOT NULL,
                hash_before BLOB,
                hash_after BLOB,
                status TEXT NOT NULL CHECK(status IN ('pending', 'written', 'skipped', 'conflict')),
                reason TEXT,
                PRIMARY KEY(operation_id, path)
            )",
        )?;
        crate::jobs::migrate(&mut conn)?;
        // SQLite's built-in lower() only handles ASCII.
        conn.create_scalar_function(
            "unicode_lower",
            1,
            FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC,
            |ctx| {
                Ok(ctx
                    .get::<Option<String>>(0)?
                    .map(|value| value.to_lowercase()))
            },
        )?;
        Ok(Self {
            conn,
            root: root.to_owned(),
        })
    }

    pub fn update(&mut self) -> Result<UpdateStats> {
        self.scan(false)
    }

    pub fn rescan(&mut self) -> Result<UpdateStats> {
        self.scan(true)
    }

    fn scan(&mut self, force: bool) -> Result<UpdateStats> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let mut stats = UpdateStats::default();
        {
            let mut select = tx.prepare("SELECT path, mtime FROM tracks")?;
            let mut unseen = select
                .query_map([], |row| {
                    Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
                })?
                .collect::<rusqlite::Result<HashMap<_, _>>>()?;
            let mut save = tx.prepare(SAVE_TRACK)?;
            for entry in WalkDir::new(&self.root).follow_links(true) {
                let entry = match entry {
                    Ok(entry) => entry,
                    Err(error)
                        if error.loop_ancestor().is_some()
                            || (error.depth() > 0
                                && error
                                    .io_error()
                                    .is_some_and(|err| err.kind() == io::ErrorKind::NotFound)) =>
                    {
                        tracing::warn!(%error, "Skipping unavailable path");
                        continue;
                    }
                    // Roll back if we cannot tell which entries are still present.
                    Err(error) => return Err(error.into()),
                };
                if entry.depth() == 0 && !entry.file_type().is_dir() {
                    return Err(Error::InvalidRoot(self.root.clone()));
                }
                if !entry.file_type().is_file() || !is_audio(entry.path()) {
                    continue;
                }

                let relative = entry
                    .path()
                    .strip_prefix(&self.root)
                    .expect("walk root prefix");
                let Some(path) = relative.to_str() else {
                    tracing::warn!(path = %relative.display(), "Skipping non-UTF-8 path");
                    continue;
                };
                // A line break would split the protocol's replies, as in MPD.
                if path.contains(['\n', '\r']) {
                    tracing::warn!(path = ?path, "Skipping path with a line break");
                    continue;
                }
                let path = path.replace(std::path::MAIN_SEPARATOR, "/");
                let modified = entry.metadata()?.modified()?;
                let mtime = track_mtime(modified);
                // A failed tag read leaves the previous row available for the next scan.
                let previous = unseen.remove(&path);
                if !force && previous == Some(mtime) {
                    continue;
                }
                let audio = match read_audio(entry.path()) {
                    Ok(audio) => audio,
                    Err(error) => {
                        tracing::warn!(path, %error, "Skipping unreadable audio");
                        continue;
                    }
                };
                save_track(&mut save, &path, mtime, &audio)?;
                if previous.is_some() {
                    stats.updated += 1;
                } else {
                    stats.added += 1;
                }
            }

            let mut delete = tx.prepare("DELETE FROM tracks WHERE path = ?1")?;
            for path in unseen.keys() {
                stats.removed += delete.execute([path])?;
            }
        }
        tx.commit()?;
        Ok(stats)
    }

    /// Reindex the written paths, including replacements within the same second.
    /// Startup also picks up rows invalidated by an interrupted journal operation.
    pub fn refresh_retagged_tracks(&mut self, operation: Option<i64>) -> Result<usize> {
        let paths = match operation {
            Some(id) => {
                let mut query = self.conn.prepare(
                    "SELECT path FROM retag_files WHERE operation_id = ?1 AND status = 'written'",
                )?;
                query
                    .query_map([id], |row| row.get::<_, String>(0))?
                    .collect::<rusqlite::Result<Vec<_>>>()?
            }
            None => {
                let mut query = self
                    .conn
                    .prepare("SELECT path FROM tracks WHERE mtime = ?1")?;
                query
                    .query_map([i64::MIN], |row| row.get::<_, String>(0))?
                    .collect::<rusqlite::Result<Vec<_>>>()?
            }
        };
        let mut updated = 0;
        let mut save = self.conn.prepare(SAVE_TRACK)?;
        for path in paths {
            let file = self.root.join(&path);
            let audio = fs::metadata(&file)
                .map_err(Error::from)
                .and_then(|meta| Ok((track_mtime(meta.modified()?), read_audio(&file)?)));
            match audio {
                Ok((mtime, audio)) => {
                    save_track(&mut save, &path, mtime, &audio)?;
                    updated += 1;
                }
                // Follow the scan's policy for unreadable audio. The invalidated row
                // remains eligible for refresh when the file is available again.
                Err(error) => tracing::warn!(path, %error, "Cannot refresh retagged track"),
            }
        }
        Ok(updated)
    }

    pub fn track(&self, id: i64) -> Result<Option<Track>> {
        let sql = format!("{SELECT_TRACKS} WHERE id = ?1");
        Ok(self
            .conn
            .query_row(&sql, [id], Track::from_row)
            .optional()?)
    }

    pub fn track_by_path(&self, path: &str) -> Result<Option<Track>> {
        let sql = format!("{SELECT_TRACKS} WHERE path = ?1");
        Ok(self
            .conn
            .query_row(&sql, [path], Track::from_row)
            .optional()?)
    }

    pub fn list_dir(&self, dir: &str) -> Result<(Vec<String>, Vec<Track>)> {
        let dir = dir.trim_end_matches('/');
        let offset = if dir.is_empty() { 0 } else { dir.len() + 1 };
        let mut dirs = BTreeSet::new();
        let mut tracks = Vec::new();
        for track in self.tracks_under(dir)? {
            if let Some(slash) = track.path[offset..].find('/') {
                dirs.insert(track.path[..offset + slash].to_owned());
            } else {
                tracks.push(track);
            }
        }
        Ok((dirs.into_iter().collect(), tracks))
    }

    pub fn tracks_under(&self, dir: &str) -> Result<Vec<Track>> {
        let dir = dir.trim_end_matches('/');
        if dir.is_empty() {
            return self.query_tracks(&format!("{SELECT_TRACKS} ORDER BY path"), []);
        }
        // In SQLite's binary collation, '0' immediately follows '/'.
        self.query_tracks(
            &format!("{SELECT_TRACKS} WHERE path >= ?1 AND path < ?2 ORDER BY path"),
            [format!("{dir}/"), format!("{dir}0")],
        )
    }

    pub fn find(&self, filters: &[(Tag, String)]) -> Result<Vec<Track>> {
        let mut sql = format!("{SELECT_TRACKS} WHERE 1");
        append_filters(&mut sql, filters, false);
        sql.push_str(" ORDER BY path");
        self.query_tracks(
            &sql,
            params_from_iter(filters.iter().map(|(_, value)| value)),
        )
    }

    pub fn search(&self, filters: &[(Tag, String)]) -> Result<Vec<Track>> {
        let mut sql = format!("{SELECT_TRACKS} WHERE 1");
        append_filters(&mut sql, filters, true);
        sql.push_str(" ORDER BY path");
        self.query_tracks(
            &sql,
            params_from_iter(filters.iter().map(|(_, value)| value)),
        )
    }

    pub fn list_values(&self, tag: Tag, filters: &[(Tag, String)]) -> Result<Vec<String>> {
        let column = tag.column();
        let mut sql = format!("SELECT DISTINCT {column} FROM tracks WHERE {column} IS NOT NULL");
        append_filters(&mut sql, filters, false);
        sql.push_str(&format!(" ORDER BY {column}"));
        let mut stmt = self.conn.prepare(&sql)?;
        let rows = stmt.query_map(
            params_from_iter(filters.iter().map(|(_, value)| value)),
            |row| row.get(0),
        )?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    pub fn stats(&self) -> Result<Stats> {
        Ok(self.conn.query_row(
            "SELECT count(DISTINCT artist), count(DISTINCT album), count(*),
                coalesce(sum(duration_ms), 0) FROM tracks",
            [],
            |row| {
                Ok(Stats {
                    artists: row.get::<_, i64>(0)? as usize,
                    albums: row.get::<_, i64>(1)? as usize,
                    songs: row.get::<_, i64>(2)? as usize,
                    total_duration: Duration::from_millis(row.get::<_, i64>(3)? as u64),
                })
            },
        )?)
    }

    fn query_tracks(&self, sql: &str, params: impl rusqlite::Params) -> Result<Vec<Track>> {
        let mut stmt = self.conn.prepare(sql)?;
        let rows = stmt.query_map(params, Track::from_row)?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }
}

fn append_filters(sql: &mut String, filters: &[(Tag, String)], substring: bool) {
    for (tag, _) in filters {
        let column = tag.column();
        if substring {
            sql.push_str(&format!(
                " AND instr(unicode_lower({column}), unicode_lower(?)) > 0"
            ));
        } else {
            sql.push_str(&format!(" AND {column} = ?"));
        }
    }
}

const SAVE_TRACK: &str =
    "INSERT INTO tracks (path, mtime, title, artist, album, album_artist, genre,
                    date, track_no, disc_no, duration_ms)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)
                 ON CONFLICT(path) DO UPDATE SET
                    mtime = excluded.mtime, title = excluded.title, artist = excluded.artist,
                    album = excluded.album, album_artist = excluded.album_artist,
                    genre = excluded.genre, date = excluded.date, track_no = excluded.track_no,
                    disc_no = excluded.disc_no, duration_ms = excluded.duration_ms";

fn track_mtime(modified: std::time::SystemTime) -> i64 {
    match modified.duration_since(UNIX_EPOCH) {
        Ok(elapsed) => elapsed.as_secs() as i64,
        Err(error) => {
            let elapsed = error.duration();
            -(elapsed.as_secs() as i64) - i64::from(elapsed.subsec_nanos() != 0)
        }
    }
}

fn save_track(
    save: &mut rusqlite::Statement<'_>,
    path: &str,
    mtime: i64,
    audio: &TaggedFile,
) -> Result<()> {
    let tag = audio_tag(audio);
    let date = tag.and_then(tag_date);
    save.execute(params![
        path,
        mtime,
        tag.and_then(Accessor::title).as_deref(),
        tag.and_then(Accessor::artist).as_deref(),
        tag.and_then(Accessor::album).as_deref(),
        tag.and_then(|tag| tag.get_string(ItemKey::AlbumArtist)),
        tag.and_then(Accessor::genre).as_deref(),
        date,
        tag.and_then(Accessor::track),
        tag.and_then(Accessor::disk),
        audio.properties().duration().as_millis() as i64,
    ])?;
    Ok(())
}

pub(crate) fn read_audio(path: &Path) -> Result<TaggedFile> {
    // Older rips can have slightly broken tags that MPD still reads.
    Ok(Probe::open(path)?
        .options(ParseOptions::new().parsing_mode(ParsingMode::Relaxed))
        .read()?)
}

pub(crate) fn audio_tag(audio: &TaggedFile) -> Option<&lofty::tag::Tag> {
    audio.primary_tag().or_else(|| audio.first_tag())
}

pub(crate) fn tag_date(tag: &lofty::tag::Tag) -> Option<&str> {
    tag.get_string(ItemKey::RecordingDate)
        .or_else(|| tag.get_string(ItemKey::ReleaseDate))
        .or_else(|| tag.get_string(ItemKey::Year))
}

pub(crate) fn is_audio(path: &Path) -> bool {
    path.extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| {
            ["flac", "mp3", "ogg", "opus", "m4a", "wav"]
                .iter()
                .any(|supported| ext.eq_ignore_ascii_case(supported))
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{fs::File, io::Write};

    fn write_wav(path: &Path, samples: u32) -> io::Result<()> {
        let data_len = samples * 2;
        let mut file = File::create(path)?;
        file.write_all(b"RIFF")?;
        file.write_all(&(36 + data_len).to_le_bytes())?;
        file.write_all(b"WAVEfmt ")?;
        file.write_all(&16_u32.to_le_bytes())?;
        file.write_all(&1_u16.to_le_bytes())?;
        file.write_all(&1_u16.to_le_bytes())?;
        file.write_all(&8_000_u32.to_le_bytes())?;
        file.write_all(&16_000_u32.to_le_bytes())?;
        file.write_all(&2_u16.to_le_bytes())?;
        file.write_all(&16_u16.to_le_bytes())?;
        file.write_all(b"data")?;
        file.write_all(&data_len.to_le_bytes())?;
        file.write_all(&vec![0; data_len as usize])
    }

    fn paths(tracks: &[Track]) -> Vec<&str> {
        tracks.iter().map(|track| track.path.as_str()).collect()
    }

    #[test]
    fn read_song_from_wav() -> std::result::Result<(), Box<dyn std::error::Error>> {
        use lofty::tag::{TagExt, TagType};

        let temp = tempfile::tempdir()?;
        let path = temp.path().join("song.wav");
        write_wav(&path, 8_000)?;
        let song = crate::tagger::read_song(&path)?;
        assert_eq!(song.title, "");
        assert_eq!(song.track, None);
        assert_eq!(song.release_id, None);

        let mut tag = lofty::tag::Tag::new(TagType::Id3v2);
        tag.set_title("Come Together".into());
        tag.set_artist("The Beatles".into());
        tag.set_album("Abbey Road".into());
        tag.set_track(1);
        tag.set_disk(2);
        for (key, value) in [
            (ItemKey::AlbumArtist, "The Beatles"),
            (ItemKey::RecordingDate, "1969-09-26"),
            (
                ItemKey::MusicBrainzReleaseId,
                "96e230f3-7f79-4a84-9902-b6d8de499d6e",
            ),
            (
                ItemKey::MusicBrainzRecordingId,
                "485bbe7f-d0f7-4ffe-8adb-0f1093dd2dbf",
            ),
            (
                ItemKey::MusicBrainzTrackId,
                "0ac8c02b-3c7b-43d4-8eb9-29fe839de8b3",
            ),
        ] {
            assert!(tag.insert_text(key, value.into()));
        }
        tag.save_to_path(&path, lofty::config::WriteOptions::default())?;
        let song = crate::tagger::read_song(&path)?;
        assert_eq!(
            song,
            crate::tagger::Song {
                title: "Come Together".into(),
                artist: "The Beatles".into(),
                album: "Abbey Road".into(),
                album_artist: "The Beatles".into(),
                year: Some(1969),
                track: Some(1),
                disc: Some(2),
                duration: Duration::from_secs(1),
                release_id: Some("96e230f3-7f79-4a84-9902-b6d8de499d6e".into()),
                recording_id: Some("485bbe7f-d0f7-4ffe-8adb-0f1093dd2dbf".into()),
                release_track_id: Some("0ac8c02b-3c7b-43d4-8eb9-29fe839de8b3".into()),
            }
        );
        assert!(tag.insert_text(ItemKey::MusicBrainzReleaseId, "  ".into()));
        tag.save_to_path(&path, lofty::config::WriteOptions::default())?;
        assert_eq!(crate::tagger::read_song(&path)?.release_id, None);
        Ok(())
    }

    #[test]
    fn scans_music_library() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let root = temp.path().join("music");
        fs::create_dir_all(root.join("a%/disc"))?;
        fs::create_dir_all(root.join("ab"))?;
        write_wav(&root.join("root.wav"), 2_000)?;
        write_wav(&root.join("a%/track.WAV"), 2_000)?;
        write_wav(&root.join("a%/disc/track.wav"), 2_000)?;
        write_wav(&root.join("ab/track.wav"), 2_000)?;
        fs::write(root.join("ignore.txt"), "not music")?;
        fs::write(root.join("broken.wav"), "not a WAV")?;

        let mut library = Library::open(&temp.path().join("data/library.db"), &root)?;
        assert_eq!(
            library.update()?,
            UpdateStats {
                added: 4,
                ..UpdateStats::default()
            }
        );
        assert_eq!(library.update()?, UpdateStats::default());
        assert_eq!(
            library.rescan()?,
            UpdateStats {
                updated: 4,
                ..UpdateStats::default()
            }
        );

        let (dirs, tracks) = library.list_dir("")?;
        assert_eq!(dirs, ["a%", "ab"]);
        assert_eq!(paths(&tracks), ["root.wav"]);
        let track = &tracks[0];
        let expected = Duration::from_millis(250);
        assert!(track.duration.abs_diff(expected) <= Duration::from_millis(1));
        assert_eq!(library.track(track.id)?.as_ref(), Some(track));
        assert_eq!(library.track_by_path("root.wav")?.as_ref(), Some(track));
        assert!(library.track_by_path("ignore.txt")?.is_none());
        assert!(library.track_by_path("broken.wav")?.is_none());

        let (dirs, tracks) = library.list_dir("a%")?;
        assert_eq!(dirs, ["a%/disc"]);
        assert_eq!(paths(&tracks), ["a%/track.WAV"]);
        assert_eq!(
            paths(&library.tracks_under("")?),
            [
                "a%/disc/track.wav",
                "a%/track.WAV",
                "ab/track.wav",
                "root.wav"
            ]
        );
        assert_eq!(
            paths(&library.tracks_under("a%")?),
            ["a%/disc/track.wav", "a%/track.WAV"]
        );

        let root_track = root.join("root.wav");
        write_wav(&root_track, 4_000)?;
        File::options()
            .write(true)
            .open(&root_track)?
            .set_modified(UNIX_EPOCH + Duration::from_secs(track.mtime as u64 + 2))?;
        fs::remove_file(root.join("a%/disc/track.wav"))?;
        assert_eq!(
            library.update()?,
            UpdateStats {
                added: 0,
                updated: 1,
                removed: 1,
            }
        );
        assert_eq!(
            library.track(track.id)?.unwrap().duration,
            Duration::from_millis(500)
        );
        assert_eq!(library.stats()?.songs, 3);
        assert!(library.list_dir("a%")?.0.is_empty());
        Ok(())
    }

    #[test]
    fn parses_mpd_tags_case_insensitively() {
        for (name, tag) in [
            ("ARTIST", Tag::Artist),
            ("AlbumArtist", Tag::AlbumArtist),
            ("album", Tag::Album),
            ("Title", Tag::Title),
            ("track", Tag::Track),
            ("Disc", Tag::Disc),
            ("GeNrE", Tag::Genre),
            ("DATE", Tag::Date),
        ] {
            assert_eq!(name.parse::<Tag>().unwrap(), tag);
        }
        assert!("album_artist".parse::<Tag>().is_err());
    }
}
