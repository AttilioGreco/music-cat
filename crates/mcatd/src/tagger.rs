use std::{
    collections::{HashMap, HashSet},
    fs::Metadata,
    io::Write as _,
    panic::{self, AssertUnwindSafe},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{SystemTime, UNIX_EPOCH},
};

use mcat_core::{
    Library, Track,
    jobs::TagAlbum,
    retag::{self, Field, RetagChange, Values},
    tagger::{
        Confidence, Match, Ranking, Release, SearchTerms, Song, rank, read_song, search_terms,
    },
};

use super::{
    Error, Result, Server,
    dupes::VerifiedFile,
    editions::{library_file_metadata, tag},
    number,
};
use crate::metadata::{Error as MetadataError, Priority, check_cancel, normalize_uuid};

pub(super) const SUBSYSTEM: &str = "mcat_tag";
pub(super) const MAX_SONGS: usize = 300;
const MAX_HITS: usize = 5;
const MAX_EXTRA_EDITIONS: usize = 3;
// Distances are compared before rounding similarity for display.
pub(super) const AMBIGUOUS_GAP: f64 = 0.05;
const NO_SEARCH: Error = Error(50, "no such search");
const NO_CHANGE: Error = Error(50, "no such change");
const CHANGE_BUSY: Error = Error(56, "a tag change is already running");

#[derive(Default)]
pub(super) struct Options {
    unattended: Option<TagAlbum>,
    only: Option<String>,
    artist: Option<String>,
    album: Option<String>,
    release: Option<String>,
}

impl Options {
    pub(super) fn unattended(album: TagAlbum) -> Self {
        Self {
            unattended: Some(album),
            ..Self::default()
        }
    }

    fn parse(args: &[String]) -> Result<Self> {
        let mut options = Self::default();
        let (pairs, remainder) = args.as_chunks::<2>();
        if !remainder.is_empty() {
            return Err(Error::arg("expected key and value pairs"));
        }
        for [key, value] in pairs {
            let slot = match key.as_str() {
                "only" => &mut options.only,
                "artist" => &mut options.artist,
                "album" => &mut options.album,
                "release" => &mut options.release,
                _ => return Err(Error::arg("unknown tag search key")),
            };
            if slot.replace(value.clone()).is_some() {
                return Err(Error::arg("duplicate tag search key"));
            }
        }
        if let Some(id) = &mut options.release {
            *id = normalize_uuid(id).ok_or_else(|| Error::arg("invalid MusicBrainz release ID"))?;
        }
        Ok(options)
    }
}

pub(super) struct Search {
    id: u64,
    uri: String,
    artist: String,
    album: String,
    songs: usize,
    skipped: usize,
    done: usize,
    total: usize,
    cancel: Arc<AtomicBool>,
    state: State,
}

enum State {
    Searching,
    Done(Proposals),
    Failed(String),
    Cancelled,
}

pub(super) struct Proposals {
    paths: Vec<String>,
    songs: Vec<Song>,
    frozen: Vec<Frozen>,
    releases: Vec<Release>,
    pub(super) ranking: Ranking,
}

struct Frozen {
    metadata: Metadata,
    values: std::result::Result<Values, String>,
}

pub(super) type Expected = HashMap<String, (Metadata, Option<String>)>;

pub(super) enum Progress<'a> {
    Skipped(usize),
    Terms(&'a str, &'a str),
    Total(usize),
    More(usize),
    Done,
}

#[derive(Debug, thiserror::Error)]
pub(super) enum SearchError {
    #[error(transparent)]
    Metadata(#[from] MetadataError),
    #[error("songs changed or unreadable, update the library")]
    Unreadable,
    #[error("no artist or album in the tags: give them by hand")]
    NoTerms,
}

pub(super) fn ambiguous(gap: Option<f64>) -> bool {
    gap.is_some_and(|gap| gap < AMBIGUOUS_GAP)
}

impl Server {
    pub(super) fn start_tag_search(
        self: &Arc<Self>,
        args: &[String],
        out: &mut Vec<u8>,
    ) -> Result<()> {
        let uri = &args[0];
        let folder = uri.trim_end_matches('/');
        if folder.is_empty() {
            return Err(Error::arg("choose a folder or song"));
        }
        let options = Options::parse(&args[1..])?;
        let mut search = self.tag_search.lock().unwrap();
        if search
            .as_ref()
            .is_some_and(|s| matches!(s.state, State::Searching))
        {
            return Err(Error(56, "a tag search is already running"));
        }
        let mut tracks = {
            let state = self.state.lock().unwrap();
            let library = &state.library;
            match library
                .track_by_path(uri)
                .map_err(|_| Error(52, "library error"))?
            {
                Some(track) => vec![track],
                None => library
                    .tracks_under(folder)
                    .map_err(|_| Error(52, "library error"))?,
            }
        };
        if let Some(album) = &options.only {
            tracks.retain(|track| track.album.as_deref().unwrap_or_default() == album);
        }
        if tracks.is_empty() {
            return Err(Error::MISSING_SONG);
        }
        if tracks.len() > MAX_SONGS {
            return Err(Error::arg("too many songs: choose one album"));
        }
        if options.only.is_none() && options.album.is_none() && options.release.is_none() {
            let mut albums = tracks
                .iter()
                .filter_map(|track| track.album.as_deref())
                .filter(|album| !album.is_empty());
            if let Some(first) = albums.next()
                && albums.any(|album| album != first)
            {
                return Err(Error::arg("several albums here: choose one with only"));
            }
        }
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos() as u64;
        let id = search
            .as_ref()
            .map_or(now, |previous| now.max(previous.id + 1));
        let cancel = Arc::new(AtomicBool::new(false));
        *search = Some(Search {
            id,
            uri: uri.clone(),
            artist: options
                .artist
                .clone()
                .filter(|_| options.release.is_none())
                .unwrap_or_default(),
            album: options
                .album
                .clone()
                .filter(|_| options.release.is_none())
                .unwrap_or_default(),
            songs: tracks.len(),
            skipped: 0,
            done: 0,
            total: usize::from(options.release.is_some()),
            cancel: Arc::clone(&cancel),
            state: State::Searching,
        });
        let _ = self.tag_events.send(());
        drop(search);

        let worker = Arc::clone(self);
        let worker_cancel = Arc::clone(&cancel);
        let task = tokio::task::spawn_blocking(move || {
            worker.find_tag_proposals(tracks, options, &worker_cancel, |progress| {
                worker.update_tag_search(|search| match progress {
                    Progress::Skipped(count) => search.skipped = count,
                    Progress::Terms(artist, album) => {
                        search.artist = artist.to_owned();
                        search.album = album.to_owned();
                    }
                    Progress::Total(count) => search.total = count,
                    Progress::More(count) => search.total += count,
                    Progress::Done => search.done += 1,
                });
            })
        });
        let server = Arc::clone(self);
        tokio::spawn(async move {
            let result = task.await;
            server.update_tag_search(|search| {
                search.state = if cancel.load(Ordering::Relaxed) {
                    State::Cancelled
                } else {
                    match result {
                        Ok(Ok(proposals)) => State::Done(proposals),
                        Ok(Err(error)) => State::Failed(error.to_string()),
                        Err(error) => {
                            tracing::error!(search = id, %error, "Tag search worker failed");
                            State::Failed("tag search worker failed".to_owned())
                        }
                    }
                };
            });
            server.tag_queue.wake();
        });
        let _ = writeln!(out, "search: {id}");
        Ok(())
    }

    fn update_tag_search(&self, update: impl FnOnce(&mut Search)) {
        // A running search owns this slot until its worker has exited.
        let mut slot = self.tag_search.lock().unwrap();
        update(slot.as_mut().unwrap());
        let _ = self.tag_events.send(());
    }

    pub(super) fn tag_search_running(slot: Option<&Search>) -> bool {
        slot.is_some_and(|search| matches!(search.state, State::Searching))
    }

    pub(super) fn find_tag_proposals(
        &self,
        tracks: Vec<Track>,
        options: Options,
        cancel: &AtomicBool,
        progress: impl Fn(Progress<'_>),
    ) -> std::result::Result<Proposals, SearchError> {
        let root = self.music_dir.canonicalize().ok();
        let mut paths = Vec::new();
        let mut songs = Vec::new();
        let mut frozen = Vec::new();
        let mut skipped = 0;
        for track in tracks {
            if cancel.load(Ordering::Relaxed) {
                break;
            }
            if let Some(root) = &root
                && let Some(metadata) = library_file_metadata(root, &track)
                && let Some(file) = VerifiedFile::from_metadata(root, &track.path, &metadata)
                && let Ok(mut song) = read_song(&file.path)
            {
                if let Some(album) = &options.unattended {
                    if !album.matches(
                        &track.path,
                        Some(&song.album_artist),
                        Some(&song.artist),
                        &song.album,
                    ) {
                        return Err(SearchError::Unreadable);
                    }
                    if song.album_artist.trim().is_empty() {
                        song.album_artist.clear();
                    }
                }
                let values = retag::read_values(&file.path).map_err(|error| error.to_string());
                if file.unchanged() && (options.unattended.is_none() || values.is_ok()) {
                    paths.push(track.path);
                    songs.push(song);
                    frozen.push(Frozen { metadata, values });
                    continue;
                }
            }
            skipped += 1;
        }
        progress(Progress::Skipped(skipped));
        check_cancel(cancel)?;
        if songs.is_empty() || (options.unattended.is_some() && skipped > 0) {
            return Err(SearchError::Unreadable);
        }

        let client = &self.metadata;
        let priority = if options.unattended.is_some() {
            Priority::Background
        } else {
            Priority::User
        };
        let mut releases = Vec::new();
        let fetch = |id: &str, required: bool| match client.release(id, priority, cancel) {
            Ok(release) => {
                progress(Progress::Done);
                Ok(Some(release))
            }
            Err(MetadataError::NotFound) if !required => Ok(None),
            Err(error) => Err(error),
        };
        if let Some(id) = options.release {
            releases.extend(fetch(&id, true)?);
            let ranking = rank(&songs, &releases);
            return Ok(Proposals {
                paths,
                songs,
                frozen,
                releases,
                ranking,
            });
        }

        let SearchTerms {
            release_id,
            mut artist,
            mut album,
            mut various_artists,
        } = search_terms(&songs);
        if options.unattended.is_some() {
            // A tagged release can be fetched, but IDs on disk cannot corroborate it.
            for song in &mut songs {
                song.release_id = None;
                song.recording_id = None;
                song.release_track_id = None;
            }
        }
        if let Some(value) = options.artist {
            various_artists = value.trim().eq_ignore_ascii_case("Various Artists");
            artist = value;
        }
        if let Some(value) = options.album {
            album = value;
        }
        progress(Progress::Terms(&artist, &album));
        let have_words = !artist.trim().is_empty() || !album.trim().is_empty();
        if !have_words && release_id.is_none() {
            return Err(SearchError::NoTerms);
        }

        let mut seen = HashSet::new();
        if let Some(id) = release_id {
            seen.insert(id.to_ascii_lowercase());
            if !have_words {
                progress(Progress::Total(1));
            }
            releases.extend(fetch(&id, false)?);
        }
        if have_words {
            let hits = client.search(&artist, &album, various_artists, priority, cancel)?;
            let hits: Vec<_> = hits
                .into_iter()
                .filter(|hit| seen.insert(hit.id.to_ascii_lowercase()))
                .take(MAX_HITS)
                .collect();
            progress(Progress::Total(seen.len()));
            for hit in hits {
                releases.extend(fetch(&hit.id, false)?);
            }
        }

        let mut ranking = rank(&songs, &releases);
        if let Some(best) = ranking.albums.first()
            && !best.group_id.is_empty()
        {
            let distance = |count: usize| count.abs_diff(songs.len());
            let best_gap = best
                .releases
                .iter()
                .map(|(index, _)| distance(releases[*index].tracks.len()))
                .min()
                .unwrap();
            if best_gap > 0 {
                let mut hits = client.editions(&best.group_id, priority, cancel)?;
                hits.sort_by_key(|hit| distance(hit.track_count as usize));
                let hits: Vec<_> = hits
                    .into_iter()
                    .filter(|hit| {
                        distance(hit.track_count as usize) < best_gap
                            && seen.insert(hit.id.to_ascii_lowercase())
                    })
                    .take(MAX_EXTRA_EDITIONS)
                    .collect();
                if !hits.is_empty() {
                    progress(Progress::More(hits.len()));
                    for hit in hits {
                        releases.extend(fetch(&hit.id, false)?);
                    }
                    ranking = rank(&songs, &releases);
                }
            }
        }
        Ok(Proposals {
            paths,
            songs,
            frozen,
            releases,
            ranking,
        })
    }

    pub(super) fn cancel_tag_search(&self, id: &str) -> Result<()> {
        let id = number::<u64>(id)?;
        let slot = self.tag_search.lock().unwrap();
        let search = slot
            .as_ref()
            .filter(|search| search.id == id)
            .ok_or(NO_SEARCH)?;
        if matches!(search.state, State::Searching) {
            search.cancel.store(true, Ordering::Relaxed);
        }
        Ok(())
    }

    pub(super) fn list_tag_search(&self, args: &[String], out: &mut Vec<u8>) -> Result<()> {
        let id = args.first().map(|arg| number::<u64>(arg)).transpose()?;
        let slot = self.tag_search.lock().unwrap();
        let search = slot
            .as_ref()
            .filter(|search| id.is_none_or(|id| search.id == id))
            .ok_or(NO_SEARCH)?;
        let state = match search.state {
            State::Searching => "searching",
            State::Done(_) => "done",
            State::Failed(_) => "failed",
            State::Cancelled => "cancelled",
        };
        let _ = write!(out, "search: {}\nstate: {state}\n", search.id);
        match &search.state {
            State::Searching => {
                let _ = write!(out, "done: {}\ntotal: {}\n", search.done, search.total);
            }
            State::Failed(error) => text(out, "error", error),
            _ => {}
        }
        text(out, "uri", &search.uri);
        text(out, "artist", &search.artist);
        text(out, "album", &search.album);
        let _ = write!(
            out,
            "songs: {}\nskipped: {}\n",
            search.songs, search.skipped
        );
        if let State::Done(proposals) = &search.state {
            proposals.list(out);
        }
        Ok(())
    }

    pub(super) fn list_tag_tracks(&self, args: &[String], out: &mut Vec<u8>) -> Result<()> {
        let (id, index): (u64, usize) = (number(&args[0])?, number(&args[1])?);
        let slot = self.tag_search.lock().unwrap();
        let (proposals, release, matched) = proposal(slot.as_ref(), id, index)?;
        proposals.list_tracks(release, matched, out);
        Ok(())
    }

    pub(super) fn apply_tag_change(
        self: &Arc<Self>,
        args: &[String],
        out: &mut Vec<u8>,
    ) -> Result<()> {
        let (id, index) = (number(&args[0])?, number(&args[1])?);
        let (release_id, label, edits, expected) = {
            let slot = self.tag_search.lock().unwrap();
            let (proposals, release, matched) = proposal(slot.as_ref(), id, index)?;
            let (edits, expected) = proposals.edits(release, matched);
            (
                release.id.clone(),
                format!("{} - {}", release.artist, release.title),
                edits,
                expected,
            )
        };
        self.start_tag_change(out, expected, |library| {
            if edits.is_empty() {
                return Err(Error(50, "nothing to change"));
            }
            Ok(library.create_retag(&release_id, &label, &edits)?)
        })
    }

    pub(super) fn undo_tag_change(self: &Arc<Self>, id: &str, out: &mut Vec<u8>) -> Result<()> {
        let id = number(id)?;
        self.start_tag_change(out, Expected::new(), |library| {
            library.retag_change(id)?.ok_or(NO_CHANGE)?;
            match library.undo_retag(id) {
                Err(mcat_core::Error::Retag(reason)) if reason == "nothing to undo" => {
                    Err(Error(50, "nothing to undo"))
                }
                result => Ok(result?),
            }
        })
    }

    pub(super) fn tag_change_busy(&self) -> Result<()> {
        let state = self.state.lock().unwrap();
        if state.tag_change.is_some() || state.tag_recovery_pending {
            return Err(CHANGE_BUSY);
        }
        Ok(())
    }

    fn start_tag_change(
        self: &Arc<Self>,
        out: &mut Vec<u8>,
        expected: Expected,
        create: impl FnOnce(&mut Library) -> Result<i64>,
    ) -> Result<()> {
        let id = self.admit_tag_change(create)?;
        let _ = writeln!(out, "change: {id}");
        let server = Arc::clone(self);
        tokio::task::spawn_blocking(move || server.run_tag_change(id, &expected));
        Ok(())
    }

    pub(super) fn admit_tag_change(
        &self,
        create: impl FnOnce(&mut Library) -> Result<i64>,
    ) -> Result<i64> {
        self.with_tag_mutation(|state| {
            if state.tag_recovery_pending {
                return Err(CHANGE_BUSY);
            }
            let id = create(&mut state.library)?;
            self.reserve_tag_change(state, id);
            Ok(id)
        })?
    }

    pub(super) fn with_tag_mutation<T>(
        &self,
        admit: impl FnOnce(&mut super::State) -> T,
    ) -> Result<T> {
        // Mutation admission takes dupes, editions, then state.
        let dupes = self.dupes.lock().unwrap();
        let editions = self.editions.lock().unwrap();
        let mut state = self.state.lock().unwrap();
        if state.tag_change.is_some() {
            return Err(CHANGE_BUSY);
        }
        if let Some(dupes) = dupes.as_ref() {
            dupes.trash_busy()?;
        }
        editions.trash_busy()?;
        if state.scanning {
            return Err(Error(56, "the library is being updated, try again"));
        }
        Ok(admit(&mut state))
    }

    pub(super) fn reserve_tag_change(&self, state: &mut super::State, id: i64) {
        state.tag_change = Some(id);
        state.scanning = true;
        let _ = self.events.send("update");
        let _ = self.tag_events.send(());
    }

    pub(super) fn run_tag_change(self: &Arc<Self>, id: i64, expected: &Expected) {
        match panic::catch_unwind(AssertUnwindSafe(|| self.write_tag_change(id, expected))) {
            Ok(Ok(())) => {}
            Ok(Err(error)) => {
                tracing::error!(change = id, %error, "Tag change failed");
                self.recover_tag_changes();
            }
            Err(_) => {
                tracing::error!(change = id, "Tag change worker panicked");
                self.recover_tag_changes();
            }
        }
        self.scan(false, Some(id));
        let mut state = self.state.lock().unwrap();
        state.tag_change = None;
        let _ = self.tag_events.send(());
        drop(state);
        self.tag_queue.wake();
    }

    pub(super) fn recover_tag_changes(&self) {
        match panic::catch_unwind(AssertUnwindSafe(|| {
            Library::open(&self.db_path, &self.music_dir)
                .and_then(|mut library| library.recover_retags())
        })) {
            Ok(Ok(())) => {}
            Ok(Err(error)) => tracing::error!(%error, "Cannot recover tag changes"),
            Err(_) => tracing::error!("Tag change recovery panicked"),
        }
    }

    pub(super) fn write_tag_change(&self, id: i64, expected: &Expected) -> mcat_core::Result<()> {
        let mut library = Library::open(&self.db_path, &self.music_dir)?;
        let mut interrupted = false;
        for file in library.retag_files(id)? {
            let frozen = expected.get(&file.path);
            let result = if let Some((_, Some(reason))) = frozen {
                library.skip_unstaged_retag(id, &file.path, reason)
            } else {
                self.write_tag_file(&mut library, id, &file.path, frozen.map(|(meta, _)| meta))
            };
            let _ = self.tag_events.send(());
            if let Err(mcat_core::Error::Io(error)) = result {
                // Recovery can tell whether replacement already happened.
                tracing::warn!(change = id, path = %file.path, %error, "Tag file change failed");
                interrupted = true;
            } else {
                result?;
            }
        }
        if interrupted {
            library.recover_retags()?;
        }
        library.finish_retag(id)
    }

    fn write_tag_file(
        &self,
        library: &mut Library,
        id: i64,
        path: &str,
        expected: Option<&Metadata>,
    ) -> mcat_core::Result<()> {
        let Some(staged) = library.stage_retag(id, path, expected)? else {
            return Ok(());
        };
        let transition = self.transitions.lock().unwrap();
        let in_use = {
            let mut state = self.state.lock().unwrap();
            panic::catch_unwind(AssertUnwindSafe(|| {
                let _callback = self.sync_output(&mut state);
                state.player.uses_retag_path(&self.music_dir, path)
            }))
        };
        let result = in_use.and_then(|in_use| {
            panic::catch_unwind(AssertUnwindSafe(|| {
                if in_use {
                    library.skip_retag(staged, "in use")
                } else {
                    library.commit_retag(staged)
                }
            }))
        });
        drop(transition);
        result.unwrap_or_else(|error| panic::resume_unwind(error))
    }

    pub(super) fn list_tag_changes(&self, args: &[String], out: &mut Vec<u8>) -> Result<()> {
        let id = args.first().map(|arg| number(arg)).transpose()?;
        let state = self.state.lock().unwrap();
        let library = &state.library;
        if let Some(id) = id {
            let change = library.retag_change(id)?.ok_or(NO_CHANGE)?;
            list_change(&change, state.tag_change, out);
            for file in library.retag_files(id)? {
                text(out, "file", &file.path);
                text(out, "status", &file.status);
                optional_text(out, "reason", file.reason.as_deref());
                for (field, key) in TAG_FIELDS {
                    if has_tag_field(&file.new_tags, field) {
                        let display = |values: &Values| {
                            if field == Field::Date {
                                year_value(values)
                            } else {
                                tag_value(values, field)
                            }
                        };
                        let old = file.original_tags.as_ref().and_then(display);
                        let new = display(&file.new_tags);
                        optional_text(out, &format!("old_{key}"), old.as_deref());
                        optional_text(out, &format!("new_{key}"), new.as_deref());
                    }
                }
                let _ = writeln!(
                    out,
                    "can_undo: {}",
                    u8::from(file.can_undo && state.tag_change != Some(id)),
                );
            }
        } else {
            for change in library.retag_changes(20)? {
                list_change(&change, state.tag_change, out);
            }
        }
        Ok(())
    }
}

fn proposal(
    search: Option<&Search>,
    id: u64,
    index: usize,
) -> Result<(&Proposals, &Release, &Match)> {
    let search = search.filter(|search| search.id == id).ok_or(NO_SEARCH)?;
    if let State::Done(proposals) = &search.state
        && let Some((release, matched)) = proposals
            .ranking
            .albums
            .iter()
            .flat_map(|album| &album.releases)
            .nth(index)
    {
        return Ok((proposals, &proposals.releases[*release], matched));
    }
    Err(Error(50, "no such proposal"))
}

const TAG_FIELDS: [(Field, &str); 11] = [
    (Field::Title, "title"),
    (Field::Artist, "artist"),
    (Field::Album, "album"),
    (Field::AlbumArtist, "albumartist"),
    (Field::Date, "year"),
    (Field::Track, "track"),
    (Field::Disc, "disc"),
    (Field::ReleaseId, "release"),
    (Field::ReleaseGroupId, "releasegroup"),
    (Field::RecordingId, "recording"),
    (Field::ReleaseTrackId, "releasetrack"),
];

/// Only letter case and punctuation may differ: spaces and accents separate different titles.
fn title_key(title: &[String]) -> String {
    let words: String = title
        .join(" ")
        .to_lowercase()
        .chars()
        .filter(|ch| {
            !(ch.is_ascii_punctuation()
                || matches!(ch, '\u{2010}'..='\u{2027}' | '\u{2030}'..='\u{205e}')
                || "\u{a1}\u{bf}\u{ab}\u{bb}\u{b7}".contains(*ch))
        })
        .collect();
    words.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn has_tag_field(values: &Values, field: Field) -> bool {
    values.contains_key(&field) || (field == Field::Date && values.contains_key(&Field::Year))
}

fn tag_value(values: &Values, field: Field) -> Option<String> {
    values.get(&field).and_then(|values| {
        let value = values
            .iter()
            .map(String::as_str)
            .filter(|value| !value.is_empty())
            .collect::<Vec<_>>()
            .join("; ");
        (!value.is_empty()).then_some(value)
    })
}

fn year_value(values: &Values) -> Option<String> {
    match (
        tag_value(values, Field::Date),
        tag_value(values, Field::Year),
    ) {
        (Some(date), Some(year)) => Some(format!("{date}; {year}")),
        (date, year) => date.or(year),
    }
}

pub(super) fn list_change(change: &RetagChange, active: Option<i64>, out: &mut Vec<u8>) {
    // The journal can finish before the scan has published the new tags.
    let running = active == Some(change.id);
    let _ = writeln!(out, "change: {}\ncreated: {}", change.id, change.created_at);
    text(
        out,
        "state",
        if running { "running" } else { &change.status },
    );
    text(out, "label", &change.label);
    optional_number(out, "undo_of", change.undo_of);
    let done = change.written + change.skipped + change.conflict;
    let _ = write!(
        out,
        "total: {}\ndone: {done}\nwritten: {}\nskipped: {}\nconflict: {}\ncan_undo: {}\nundoable: {}\n",
        change.pending + done,
        change.written,
        change.skipped,
        change.conflict,
        u8::from(change.can_undo && !running),
        if running { 0 } else { change.undoable },
    );
}

pub(super) fn text(out: &mut Vec<u8>, key: &str, value: &str) {
    let _ = writeln!(out, "{key}: {}", tag(value));
}

pub(super) fn optional_text(out: &mut Vec<u8>, key: &str, value: Option<&str>) {
    if let Some(value) = value.filter(|value| !value.is_empty()) {
        text(out, key, value);
    }
}

pub(super) fn optional_number(out: &mut Vec<u8>, key: &str, value: Option<impl std::fmt::Display>) {
    if let Some(value) = value {
        let _ = writeln!(out, "{key}: {value}");
    }
}

impl Proposals {
    pub(super) fn best_group(&self) -> impl Iterator<Item = (&Release, &Match)> {
        self.ranking.albums.first().into_iter().flat_map(|album| {
            album
                .releases
                .iter()
                .map(|(index, matched)| (&self.releases[*index], matched))
        })
    }

    /// Titles without letters or digits all compare equal, so they cannot confirm a match.
    pub(super) fn has_untitled_song(&self) -> bool {
        self.frozen.iter().any(|frozen| {
            frozen.values.as_ref().is_ok_and(|values| {
                let title = values.get(&Field::Title).map(|title| title.join(" "));
                mcat_core::tagger::text_key(title.as_deref().unwrap_or_default()).is_empty()
            })
        })
    }

    pub(super) fn paths(&self) -> &[String] {
        &self.paths
    }

    pub(super) fn files_unchanged(&self, root: &std::path::Path) -> bool {
        root.canonicalize().is_ok_and(|root| {
            self.paths.iter().zip(&self.frozen).all(|(path, frozen)| {
                VerifiedFile::from_metadata(&root, path, &frozen.metadata)
                    .is_some_and(|file| file.unchanged())
            })
        })
    }

    pub(super) fn edits(
        &self,
        release: &Release,
        matched: &Match,
    ) -> (Vec<(String, Values)>, Expected) {
        let mut edits = Vec::new();
        let mut expected = Expected::new();
        for &(song, track) in &matched.pairs {
            let path = &self.paths[song];
            let frozen = &self.frozen[song];
            let (values, refusal) = match &frozen.values {
                Ok(old) => {
                    let new = retag::changes(old, release, &release.tracks[track]);
                    if new.is_empty() {
                        continue;
                    }
                    (new, None)
                }
                Err(reason) => (Values::new(), Some(reason.clone())),
            };
            edits.push((path.clone(), values));
            expected.insert(path.clone(), (frozen.metadata.clone(), refusal));
        }
        (edits, expected)
    }

    /// Keeps the edits every close pressing agrees on. A title may only change in case or
    /// punctuation: other pressings add "(remix)" or merge parts, which only a person can judge.
    /// Release-specific IDs are never written.
    pub(super) fn unattended_edits(
        &self,
        candidates: &[(&Release, &Match)],
    ) -> (Vec<(String, Values)>, Expected) {
        let Some((&(release, matched), others)) = candidates.split_first() else {
            return (Vec::new(), Expected::new());
        };
        let (mut edits, mut expected) = self.edits(release, matched);
        for &(release, matched) in others {
            let (other, _) = self.edits(release, matched);
            let other: HashMap<_, _> = other.into_iter().collect();
            edits.retain_mut(|(path, values)| {
                values.retain(|field, value| {
                    other.get(path).and_then(|values| values.get(field)) == Some(value)
                });
                if values.is_empty() {
                    expected.remove(path);
                }
                !values.is_empty()
            });
        }
        edits.retain_mut(|(path, values)| {
            if values.is_empty() {
                return true;
            }
            // Only a few search hits are fetched, so an identical pressing may be missing.
            values.remove(&Field::ReleaseId);
            values.remove(&Field::ReleaseTrackId);
            if let Some(title) = values.get(&Field::Title) {
                let index = self.paths.iter().position(|known| known == path);
                let old = index.and_then(|index| self.frozen[index].values.as_ref().ok());
                let old = old.and_then(|old| old.get(&Field::Title));
                // Different words can mean another recording, such as a remix or a live take.
                if !old.is_some_and(|old| title_key(old) == title_key(title)) {
                    values.remove(&Field::Title);
                    values.remove(&Field::RecordingId);
                }
            }
            if values.is_empty() {
                expected.remove(path);
            }
            !values.is_empty()
        });
        (edits, expected)
    }

    fn list(&self, out: &mut Vec<u8>) {
        let confidence = if self.ranking.albums.is_empty() {
            "none"
        } else {
            match self.ranking.confidence {
                Confidence::Strong => "strong",
                Confidence::Medium => "medium",
                Confidence::Low => "low",
            }
        };
        let ambiguous = ambiguous(self.ranking.runner_up_gap);
        let _ = write!(
            out,
            "confidence: {confidence}\nambiguous: {}\n",
            u8::from(ambiguous)
        );
        let mut proposal = 0;
        for (index, album) in self.ranking.albums.iter().enumerate() {
            let best = &self.releases[album.releases[0].0];
            let _ = writeln!(out, "album: {index}");
            text(out, "title", &best.title);
            text(out, "artist", &best.artist);
            optional_number(out, "year", best.original_year.or(best.year));
            for (release, matched) in &album.releases {
                let release = &self.releases[*release];
                let _ = writeln!(out, "proposal: {proposal}");
                text(out, "release", &release.id);
                // Preserve whole-percent boundaries for display, including 100%.
                let similarity = (matched.similarity() * 10.0).floor() / 10.0;
                let _ = write!(
                    out,
                    "similarity: {similarity:.1}\npairs: {}\nextra: {}\nmissing: {}\n",
                    matched.pairs.len(),
                    matched.extra_songs.len(),
                    matched.missing_tracks.len()
                );
                optional_text(out, "date", release.date.as_deref());
                optional_text(out, "country", release.country.as_deref());
                optional_text(out, "format", release.format.as_deref());
                let _ = writeln!(out, "tracks: {}", release.tracks.len());
                proposal += 1;
            }
        }
    }

    fn list_tracks(&self, release: &Release, matched: &Match, out: &mut Vec<u8>) {
        let mut pairs = matched.pairs.clone();
        pairs.sort_unstable_by_key(|&(_, track)| track);
        for (song, track) in pairs {
            text(out, "file", &self.paths[song]);
            let frozen = &self.frozen[song].values;
            let (song, track) = (&self.songs[song], &release.tracks[track]);
            let changes = frozen
                .as_ref()
                .map(|values| retag::changes(values, release, track));
            let old = |field, fallback: Option<&str>| match frozen {
                Ok(values) => tag_value(values, field),
                Err(_) => fallback.map(str::to_owned),
            };
            for (field, key, fallback) in [
                (Field::Title, "old_title", &song.title),
                (Field::Artist, "old_artist", &song.artist),
                (Field::Album, "old_album", &song.album),
                (Field::AlbumArtist, "old_albumartist", &song.album_artist),
            ] {
                text(out, key, &old(field, Some(fallback)).unwrap_or_default());
            }
            for (field, key, scalar) in [
                (Field::Date, "old_year", song.year.map(i64::from)),
                (Field::Track, "old_track", song.track.map(i64::from)),
                (Field::Disc, "old_disc", song.disc.map(i64::from)),
            ] {
                let value = match frozen {
                    Ok(values) if field == Field::Date => {
                        if changes
                            .as_ref()
                            .is_ok_and(|changes| changes.contains_key(&Field::Year))
                        {
                            year_value(values)
                        } else {
                            // Date takes precedence when a separate Year is outside the edit.
                            tag_value(values, Field::Date)
                                .or_else(|| tag_value(values, Field::Year))
                        }
                    }
                    Ok(values) => tag_value(values, field),
                    Err(_) => scalar.map(|value| value.to_string()),
                };
                optional_text(out, key, value.as_deref());
            }
            text(out, "new_title", &track.title);
            text(out, "new_artist", &track.artist);
            text(out, "new_album", &release.title);
            text(out, "new_albumartist", &release.artist);
            optional_number(out, "new_year", release.original_year.or(release.year));
            let _ = write!(
                out,
                "new_track: {}\nnew_disc: {}\n",
                track.number, track.disc
            );
            for (field, key, new, fallback) in [
                (
                    Field::ReleaseId,
                    "release",
                    &release.id,
                    song.release_id.as_deref(),
                ),
                (
                    Field::ReleaseGroupId,
                    "releasegroup",
                    &release.group_id,
                    None,
                ),
                (
                    Field::RecordingId,
                    "recording",
                    &track.recording_id,
                    song.recording_id.as_deref(),
                ),
                (
                    Field::ReleaseTrackId,
                    "releasetrack",
                    &track.release_track_id,
                    song.release_track_id.as_deref(),
                ),
            ] {
                optional_text(out, &format!("old_{key}"), old(field, fallback).as_deref());
                text(out, &format!("new_{key}"), new);
            }
            let count = match changes {
                Ok(changes) => {
                    let fields = TAG_FIELDS
                        .into_iter()
                        .filter_map(|(field, key)| has_tag_field(&changes, field).then_some(key))
                        .collect::<Vec<_>>();
                    text(out, "fields", &fields.join(" "));
                    fields.len()
                }
                Err(reason) => {
                    text(out, "refused", reason);
                    0
                }
            };
            let _ = writeln!(out, "changes: {count}");
        }
        for &song in &matched.extra_songs {
            text(out, "extra", &self.paths[song]);
        }
        for &track in &matched.missing_tracks {
            let track = &release.tracks[track];
            let _ = writeln!(
                out,
                "missing: {}-{} {}",
                track.disc,
                track.number,
                tag(&track.title)
            );
        }
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn title_guard_allows_only_case_and_punctuation() {
        let key = |title: &str| title_key(&[title.to_owned()]);
        assert_ne!(key("Año"), key("Ano"));
        assert_ne!(key("ano"), key("Año"));
        assert_eq!(key("año"), key("Año"));
        assert_eq!(key("Ano,"), key("Ano"));
        assert_ne!(key("Now Here"), key("Nowhere"));
        assert_ne!(key("An\u{303}o"), key("Ano"));
        assert_eq!(key("Don't"), key("Don\u{2019}t"));
    }

    use std::{fs, time::Duration};

    use lofty::{
        config::WriteOptions,
        tag::{Accessor, ItemKey, ItemValue, Tag, TagExt, TagItem, TagType},
    };
    use mcat_core::Library;
    use serde_json::{Value, json};
    use tokio::{
        io::{AsyncBufReadExt, AsyncWriteExt, BufReader, DuplexStream},
        time::{sleep, timeout},
    };

    use super::*;
    use crate::{
        mpd::{
            OutputConfig, ServerPaths, create_server,
            tests::{connect, connect_as, read_response},
        },
        musicbrainz::{
            self,
            tests::{BUSY, GROUP_ID, RELEASE, RELEASE_ID, Stub},
        },
    };

    const NEAREST: &str = "11111111-1111-1111-1111-111111111111";
    const CLOSER: &str = "22222222-2222-2222-2222-222222222222";
    const TIED: &str = "33333333-3333-3333-3333-333333333333";
    type Client = BufReader<DuplexStream>;

    fn fixture(
        songs: &[(&str, &str, &str, u32)],
        musicbrainz: Option<musicbrainz::Client>,
    ) -> (tempfile::TempDir, Arc<Server>) {
        let temp = tempfile::tempdir().unwrap();
        let music = temp.path().join("music");
        fs::create_dir_all(music.join("records")).unwrap();
        for &(name, title, album, track) in songs {
            let path = music.join("records").join(name);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            let kind = if name.ends_with(".flac") {
                fs::write(
                    &path,
                    include_bytes!("../../mcat-core/tests/data/fixture.flac"),
                )
                .unwrap();
                TagType::VorbisComments
            } else if name.ends_with(".mp3") {
                fs::write(
                    &path,
                    include_bytes!("../../mcat-core/tests/data/id3v24.mp3"),
                )
                .unwrap();
                TagType::Id3v2
            } else {
                let mut wav = b"RIFF".to_vec();
                wav.extend(16_036_u32.to_le_bytes());
                wav.extend(b"WAVEfmt \x10\0\0\0\x01\0\x01\0");
                wav.extend(8_000_u32.to_le_bytes());
                wav.extend(16_000_u32.to_le_bytes());
                wav.extend(b"\x02\0\x10\0data");
                wav.extend(16_000_u32.to_le_bytes());
                wav.resize(16_044, 0);
                fs::write(&path, wav).unwrap();
                TagType::Id3v2
            };
            let mut tag = Tag::new(kind);
            tag.set_title(title.into());
            tag.set_artist("The Beatles".into());
            if !album.is_empty() {
                tag.set_album(album.into());
            }
            tag.set_track(track);
            tag.insert_text(ItemKey::AlbumArtist, "The Beatles".into());
            if kind == TagType::VorbisComments {
                tag.push(TagItem::new(
                    ItemKey::TrackArtist,
                    ItemValue::Text("Guest".into()),
                ));
                for key in [
                    ItemKey::MusicBrainzReleaseId,
                    ItemKey::MusicBrainzReleaseGroupId,
                    ItemKey::MusicBrainzRecordingId,
                    ItemKey::MusicBrainzTrackId,
                ] {
                    tag.insert_text(key, NEAREST.into());
                }
            }
            tag.save_to_path(&path, WriteOptions::default()).unwrap();
        }
        let db_path = temp.path().join("library.db");
        let mut library = Library::open(&db_path, &music).unwrap();
        library.update().unwrap();
        (temp, fixture_server(library, db_path, music, musicbrainz))
    }

    fn fixture_server(
        library: Library,
        db_path: std::path::PathBuf,
        music: std::path::PathBuf,
        musicbrainz: Option<musicbrainz::Client>,
    ) -> Arc<Server> {
        let playlist_dir = db_path.with_file_name("playlists");
        create_server(
            library,
            ServerPaths {
                db_path,
                music_dir: music,
                playlist_dir,
                config_path: None,
                metadata: Box::new(
                    musicbrainz
                        .unwrap_or_else(|| musicbrainz::Client::new(&Default::default()).unwrap()),
                ),
            },
            None,
            OutputConfig::Null.into(),
            None,
        )
        .unwrap()
    }

    #[path = "tag_queue_tests.rs"]
    mod queue_tests;

    #[path = "tag_queue_protocol_tests.rs"]
    mod queue_protocol_tests;

    async fn greet(client: &mut Client) {
        let mut line = String::new();
        client.read_line(&mut line).await.unwrap();
        assert_eq!(line, "OK MPD 0.24.0\n");
    }

    async fn command(client: &mut Client, line: &str) -> String {
        client
            .write_all(format!("{line}\n").as_bytes())
            .await
            .unwrap();
        timeout(Duration::from_secs(2), read_response(client))
            .await
            .unwrap()
            .unwrap()
    }

    async fn start(client: &mut Client, line: &str) -> u64 {
        let response = command(client, line).await;
        response
            .strip_prefix("search: ")
            .unwrap_or_else(|| panic!("{response}"))
            .lines()
            .next()
            .unwrap()
            .parse()
            .unwrap()
    }

    async fn finished(client: &mut Client, id: u64) -> String {
        timeout(Duration::from_secs(2), async {
            loop {
                let status = command(client, &format!("mcat_tag {id}")).await;
                if !status.contains("state: searching\n") {
                    break status;
                }
                sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap()
    }

    fn release(id: &str, tracks: usize) -> Value {
        let mut value: Value = serde_json::from_str(RELEASE).unwrap();
        value["id"] = json!(id);
        value["date"] = json!("1987-10-19");
        value["media"][0]["tracks"]
            .as_array_mut()
            .unwrap()
            .truncate(tracks);
        value
    }

    fn ok(body: Value) -> (&'static str, &'static str, String) {
        ("200 OK", "", body.to_string())
    }

    async fn search_release(client: &mut Client) -> u64 {
        let id = start(
            client,
            &format!("mcat_tag_search records release {RELEASE_ID}"),
        )
        .await;
        let status = finished(client, id).await;
        assert!(status.contains("state: done\n"), "{status}");
        id
    }

    async fn change(client: &mut Client, line: &str) -> i64 {
        let response = command(client, line).await;
        let (id, rest) = response
            .strip_prefix("change: ")
            .and_then(|response| response.split_once('\n'))
            .unwrap_or_else(|| panic!("{response}"));
        assert_eq!(rest, "OK\n");
        id.parse().unwrap()
    }

    async fn change_finished(client: &mut Client, id: i64) -> String {
        timeout(Duration::from_secs(5), async {
            loop {
                assert_eq!(
                    command(client, "idle mcat_tag").await,
                    "changed: mcat_tag\nOK\n"
                );
                let detail = command(client, &format!("mcat_tag_changes {id}")).await;
                if detail.contains("\nstate: done\n") {
                    return detail;
                }
                assert!(detail.contains("\nstate: running\n"), "{detail}");
            }
        })
        .await
        .unwrap()
    }

    async fn hold_transitions(server: &Arc<Server>) -> tokio::sync::oneshot::Sender<()> {
        let (held, ready) = tokio::sync::oneshot::channel();
        let (release, wait) = tokio::sync::oneshot::channel();
        let server = Arc::clone(server);
        tokio::task::spawn_blocking(move || {
            let _guard = server.transitions.lock().unwrap();
            held.send(()).unwrap();
            let _ = wait.blocking_recv();
        });
        ready.await.unwrap();
        release
    }

    #[tokio::test]
    async fn tag_tracks_preview_reports_frozen_values_and_exact_fields() {
        let (_temp, server) = fixture(&[("one.flac", "Come Togethr", "Abbey Road", 1)], None);
        let path = "records/one.flac";
        let disk = server.music_dir.join(path);
        let mut song = read_song(&disk).unwrap();
        song.year = Some(1999);
        song.disc = Some(1);
        let values = [
            (Field::Date, vec!["1999-12-31".into()]),
            (Field::Year, vec!["1998".into()]),
            (Field::Track, vec!["1/12".into(), "1/12".into()]),
            (Field::Disc, vec!["1/2".into()]),
        ]
        .into();
        let mut release = Release {
            id: RELEASE_ID.into(),
            group_id: GROUP_ID.into(),
            title: "Abbey Road".into(),
            artist: "The Beatles".into(),
            year: Some(2000),
            date: None,
            original_year: None,
            country: None,
            format: None,
            various_artists: false,
            tracks: vec![mcat_core::tagger::Track {
                recording_id: String::new(),
                release_track_id: String::new(),
                title: "Come Together".into(),
                artist: "The Beatles".into(),
                duration: None,
                index: 0,
                disc: 1,
                number: 1,
            }],
        };
        let matched = Match {
            distance: 0.0,
            pairs: vec![(0, 0)],
            pair_distances: vec![0.0],
            extra_songs: vec![],
            missing_tracks: vec![],
        };
        let mut proposals = Proposals {
            paths: vec![path.into()],
            songs: vec![song],
            frozen: vec![Frozen {
                metadata: fs::metadata(disk).unwrap(),
                values: Ok(values),
            }],
            releases: vec![],
            ranking: Ranking {
                albums: vec![],
                confidence: Confidence::Strong,
                runner_up_gap: None,
            },
        };
        let preview = |proposals: &Proposals, release: &Release| {
            let mut out = Vec::new();
            proposals.list_tracks(release, &matched, &mut out);
            String::from_utf8(out).unwrap()
        };
        let changed = preview(&proposals, &release);
        assert!(
            changed.contains("old_year: 1999-12-31; 1998\n"),
            "{changed}"
        );
        assert!(changed.contains("old_track: 1/12; 1/12\n"), "{changed}");
        assert!(changed.contains("old_disc: 1/2\n"), "{changed}");
        assert!(
            changed.contains("fields: title artist album albumartist year track release releasegroup\nchanges: 8\n"),
            "{changed}"
        );

        release.year = Some(1999);
        release.tracks[0].disc = 2;
        let values = proposals.frozen[0].values.as_mut().unwrap();
        values.insert(Field::Track, vec!["1/12".into()]);
        values.insert(Field::Disc, vec!["1".into(), "2".into()]);
        let changed = preview(&proposals, &release);
        assert!(changed.contains("old_year: 1999-12-31\n"), "{changed}");
        assert!(changed.contains("old_track: 1/12\n"), "{changed}");
        assert!(changed.contains("old_disc: 1; 2\n"), "{changed}");

        proposals.frozen[0]
            .values
            .as_mut()
            .unwrap()
            .remove(&Field::Date);
        let changed = preview(&proposals, &release);
        assert!(changed.contains("old_year: 1998\n"), "{changed}");
        assert!(
            changed.contains("fields: title artist album albumartist year disc release releasegroup\nchanges: 8\n"),
            "{changed}"
        );

        proposals.frozen[0].values = Err("unsupported".into());
        let refused = preview(&proposals, &release);
        assert!(!refused.contains("fields:"), "{refused}");
        assert!(refused.contains("refused: unsupported\nchanges: 0\n"));
    }

    #[tokio::test]
    async fn tag_change_detail_shows_date_and_separate_year() {
        let path = "records/one.flac";
        let (_temp, server) = fixture(&[("one.flac", "First", "Album", 1)], None);
        for (date, year, expected) in [
            (
                vec!["1999-12-31".into()],
                vec!["1998".into()],
                "new_year: 1999-12-31; 1998\n",
            ),
            (
                vec![],
                vec!["2000".into()],
                "old_year: 1999-12-31; 1998\nnew_year: 2000\n",
            ),
            (
                vec!["2001-01-01".into()],
                vec![],
                "old_year: 2000\nnew_year: 2001-01-01\n",
            ),
        ] {
            let id = {
                let mut state = server.state.lock().unwrap();
                let library = &mut state.library;
                let edits = [(
                    path.into(),
                    [(Field::Date, date), (Field::Year, year)].into(),
                )];
                let id = library.create_retag(RELEASE_ID, "Album", &edits).unwrap();
                let staged = library.stage_retag(id, path, None).unwrap().unwrap();
                library.commit_retag(staged).unwrap();
                library.finish_retag(id).unwrap();
                id
            };
            let mut out = Vec::new();
            server
                .list_tag_changes(&[id.to_string()], &mut out)
                .unwrap();
            let detail = String::from_utf8(out).unwrap();
            assert!(detail.contains(expected), "{detail}");
        }
    }

    #[tokio::test]
    async fn tag_change_reports_undoable_counts_in_history_and_detail() {
        let path = "records/one.flac";
        let (_temp, server) = fixture(&[("one.flac", "First", "Album", 1)], None);
        let id = {
            let mut state = server.state.lock().unwrap();
            let library = &mut state.library;
            let edits = [(path.into(), [(Field::Title, vec!["Fixed".into()])].into())];
            let id = library.create_retag(RELEASE_ID, "Album", &edits).unwrap();
            let staged = library.stage_retag(id, path, None).unwrap().unwrap();
            library.commit_retag(staged).unwrap();
            library.finish_retag(id).unwrap();
            state.tag_change = Some(id);
            id
        };
        let mut client = connect(&server);
        greet(&mut client).await;
        for (running, flag) in [(true, 0), (false, 1)] {
            if !running {
                server.state.lock().unwrap().tag_change = None;
            }
            let list = command(&mut client, "mcat_tag_changes").await;
            let detail = command(&mut client, &format!("mcat_tag_changes {id}")).await;
            let header = format!("can_undo: {flag}\nundoable: {flag}\n");
            assert!(list.contains(&header), "{list}");
            let (change, file) = detail.split_once("file: ").unwrap();
            assert!(change.contains(&header), "{detail}");
            assert!(file.contains(&format!("can_undo: {flag}\n")), "{detail}");
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn tag_change_skips_playing_alias_and_gapless_next() {
        let (temp, server) = fixture(
            &[
                ("one.flac", "Come Togethr", "Abbey Road", 1),
                ("two.mp3", "Somethin", "Abbey Road", 2),
            ],
            None,
        );
        let music = &server.music_dir;
        let alias = "alias.flac";
        std::os::unix::fs::symlink("records/one.flac", music.join(alias)).unwrap();
        let mut library = Library::open(&temp.path().join("library.db"), music).unwrap();
        library.update().unwrap();
        let mut client = connect(&server);
        greet(&mut client).await;
        for line in ["add alias.flac", "add records/two.mp3", "play", "pause 1"] {
            assert_eq!(command(&mut client, line).await, "OK\n", "{line}");
        }
        let files = ["records/one.flac", "records/two.mp3"];
        let paths = files.map(|path| music.join(path));
        let before = paths.each_ref().map(|path| fs::read(path).unwrap());
        let edits = files.map(|path| (path.into(), [(Field::Title, vec!["Fixed".into()])].into()));
        let id = library
            .create_retag(RELEASE_ID, "Abbey Road", &edits)
            .unwrap();
        for path in files {
            server.write_tag_file(&mut library, id, path, None).unwrap();
        }
        let results = library.retag_files(id).unwrap();
        assert!(
            results
                .iter()
                .all(|file| file.reason.as_deref() == Some("in use")),
            "{results:?}"
        );
        assert_eq!(paths.each_ref().map(|path| fs::read(path).unwrap()), before);
    }

    #[tokio::test]
    async fn tag_change_writes_preview_updates_library_and_undoes() {
        let stub = Stub::with_bodies(vec![ok(release(RELEASE_ID, 3))]);
        let (_temp, server) = fixture(
            &[
                ("one.flac", "Come Togethr", "Abbey Road", 1),
                ("two.mp3", "Somethin", "Abbey Road", 2),
                ("three.wav", "Maxwell’s Silver Hammer", "Abbey Road", 3),
            ],
            Some(stub.client()),
        );
        let mut client = connect(&server);
        greet(&mut client).await;
        let files = ["one.flac", "two.mp3", "three.wav"].map(|name| format!("records/{name}"));
        let paths = files.each_ref().map(|name| server.music_dir.join(name));
        let before = paths[..2]
            .iter()
            .map(|path| retag::read_values(path).unwrap())
            .collect::<Vec<_>>();
        let wav = fs::read(&paths[2]).unwrap();
        let search = search_release(&mut client).await;
        let preview = command(&mut client, &format!("mcat_tag_tracks {search} 0")).await;
        assert!(
            preview.contains("old_artist: The Beatles; Guest\n"),
            "{preview}"
        );
        for key in ["release", "releasegroup", "recording", "releasetrack"] {
            assert!(
                preview.contains(&format!("old_{key}: {NEAREST}\n")),
                "{preview}"
            );
        }
        assert!(
            preview.contains("refused: Unsupported audio format\nchanges: 0\n"),
            "{preview}"
        );
        assert_eq!(
            command(&mut client, &format!("mcat_tag_apply {search} 1")).await,
            "ACK [50@0] {mcat_tag_apply} no such proposal\n"
        );
        let apply = format!("mcat_tag_apply {search} 0");
        let id = change(&mut client, &apply).await;
        let detail = change_finished(&mut client, id).await;
        assert!(detail.contains("label: The Beatles - Abbey Road\ntotal: 3\ndone: 3\nwritten: 2\nskipped: 1\nconflict: 0\ncan_undo: 1\n"), "{detail}");
        assert!(
            detail.contains(
                "file: records/three.wav\nstatus: skipped\nreason: Unsupported audio format\n"
            ),
            "{detail}"
        );
        assert_eq!(fs::read(&paths[2]).unwrap(), wav);
        for (file, path) in files[..2].iter().zip(&paths) {
            let preview = preview.split_once(&format!("file: {file}\n")).unwrap().1;
            let preview = preview.split("file: ").next().unwrap();
            let values = retag::read_values(path).unwrap();
            for (field, key) in TAG_FIELDS {
                let (_, tail) = preview.split_once(&format!("\nnew_{key}: ")).unwrap();
                assert_eq!(
                    tag_value(&values, field).as_deref(),
                    tail.lines().next(),
                    "{file} {key}"
                );
            }
            let title = tag_value(&values, Field::Title).unwrap();
            let info = command(&mut client, &format!("lsinfo {file}")).await;
            assert!(info.contains(&format!("Title: {title}\n")), "{info}");
            assert!(info.contains("Date: 1969\n"), "{info}");
        }

        let after = paths.each_ref().map(|path| fs::read(path).unwrap());
        let repeated = change(&mut client, &apply).await;
        let detail = change_finished(&mut client, repeated).await;
        assert!(detail.contains("written: 0\nskipped: 3\n"), "{detail}");
        assert_eq!(
            detail.matches("reason: changed since the search\n").count(),
            2
        );
        assert_eq!(after, paths.each_ref().map(|path| fs::read(path).unwrap()));

        let held = hold_transitions(&server).await;
        let undo = change(&mut client, &format!("mcat_tag_undo {id}")).await;
        assert_eq!(
            command(&mut client, &format!("mcat_tag_undo {id}")).await,
            "ACK [56@0] {mcat_tag_undo} a tag change is already running\n"
        );
        for (trash, args) in [
            ("mcat_dupes_trash", "1 0 0"),
            ("mcat_dupes_trash_all", "1 0:0"),
            ("mcat_editions_trash", "1 0 0 0"),
        ] {
            assert_eq!(
                command(&mut client, &format!("{trash} {args}")).await,
                format!("ACK [56@0] {{{trash}}} a tag change is already running\n")
            );
        }
        server.start_scan(true);
        assert_eq!(server.state.lock().unwrap().pending_scan, Some(true));
        held.send(()).unwrap();
        let detail = change_finished(&mut client, undo).await;
        assert!(
            detail.contains(&format!("undo_of: {id}\ntotal: 2\ndone: 2\nwritten: 2\n")),
            "{detail}"
        );
        assert!(!server.state.lock().unwrap().scanning);
        for (path, old) in paths.iter().zip(before) {
            assert_eq!(retag::read_values(path).unwrap(), old);
        }
        let info = command(&mut client, "lsinfo records/one.flac").await;
        assert!(info.contains("Title: Come Togethr\n"), "{info}");
        assert_eq!(
            command(&mut client, &format!("mcat_tag_undo {id}")).await,
            "ACK [50@0] {mcat_tag_undo} nothing to undo\n"
        );
    }

    #[tokio::test]
    async fn tag_change_skips_loaded_file_and_later_applies_it() {
        let stub = Stub::with_bodies(vec![ok(release(RELEASE_ID, 2))]);
        let (_temp, server) = fixture(
            &[
                ("one.flac", "Come Togethr", "Abbey Road", 1),
                ("two.mp3", "Somethin", "Abbey Road", 2),
            ],
            Some(stub.client()),
        );
        let mut client = connect(&server);
        greet(&mut client).await;
        let search = search_release(&mut client).await;
        let apply = format!("mcat_tag_apply {search} 0");
        server.state.lock().unwrap().scanning = true;
        assert_eq!(
            command(&mut client, &apply).await,
            "ACK [56@0] {mcat_tag_apply} the library is being updated, try again\n"
        );
        server.state.lock().unwrap().scanning = false;
        for line in ["add records/one.flac", "play", "pause 1"] {
            assert_eq!(command(&mut client, line).await, "OK\n");
        }
        let path = server.music_dir.join("records/one.flac");
        let before = fs::read(&path).unwrap();
        let id = change(&mut client, &apply).await;
        let detail = change_finished(&mut client, id).await;
        assert!(detail.contains("written: 1\nskipped: 1\n"), "{detail}");
        assert!(
            detail.contains("file: records/one.flac\nstatus: skipped\nreason: in use\n"),
            "{detail}"
        );
        assert_eq!(fs::read(&path).unwrap(), before);
        assert_eq!(command(&mut client, "stop").await, "OK\n");

        let next = search_release(&mut client).await;
        assert_eq!(
            command(&mut client, &apply).await,
            "ACK [50@0] {mcat_tag_apply} no such search\n"
        );
        let id = change(&mut client, &format!("mcat_tag_apply {next} 0")).await;
        let detail = change_finished(&mut client, id).await;
        assert!(
            detail.contains("total: 1\ndone: 1\nwritten: 1\nskipped: 0\n"),
            "{detail}"
        );
        assert_eq!(
            retag::read_values(&path).unwrap()[&Field::Title],
            ["Come Together"]
        );
        let current = search_release(&mut client).await;
        assert_eq!(
            command(&mut client, &format!("mcat_tag_apply {current} 0")).await,
            "ACK [50@0] {mcat_tag_apply} nothing to change\n"
        );
    }

    #[tokio::test]
    async fn tag_change_skips_external_edit_after_preview() {
        let stub = Stub::with_bodies(vec![ok(release(RELEASE_ID, 1))]);
        let (_temp, server) = fixture(
            &[("one.mp3", "Come Togethr", "Abbey Road", 1)],
            Some(stub.client()),
        );
        let mut client = connect(&server);
        greet(&mut client).await;
        let search = search_release(&mut client).await;
        let path = server.music_dir.join("records/one.mp3");
        let mut external = Tag::new(TagType::Id3v2);
        external.set_title("External edit".into());
        external
            .save_to_path(&path, WriteOptions::default())
            .unwrap();
        let edited = fs::read(&path).unwrap();
        let id = change(&mut client, &format!("mcat_tag_apply {search} 0")).await;
        let detail = change_finished(&mut client, id).await;
        assert!(detail.contains("written: 0\nskipped: 1\n"), "{detail}");
        assert!(
            detail.contains("reason: changed since the search\n"),
            "{detail}"
        );
        assert_eq!(fs::read(&path).unwrap(), edited);
    }

    #[tokio::test]
    async fn tag_change_refuses_while_duplicate_trash_is_running() {
        let fixture = super::super::dupes::tests::Fixture::new(&[
            ("A/one.wav", 16_000),
            ("B/one.wav", 16_000),
        ]);
        let mut client = connect(&fixture.server);
        greet(&mut client).await;
        for line in ["add B/one.wav", "play", "pause 1"] {
            assert_eq!(command(&mut client, line).await, "OK\n");
        }
        let held = hold_transitions(&fixture.server).await;
        fixture
            .server
            .start_trash_group(&["1".into(), "0".into(), "0".into()], |_| {
                panic!("a loaded song must not reach the trash")
            })
            .unwrap();
        assert_eq!(
            command(&mut client, "mcat_tag_undo 1").await,
            "ACK [56@0] {mcat_tag_undo} duplicate trash already running\n"
        );
        held.send(()).unwrap();
        timeout(Duration::from_secs(2), async {
            loop {
                let progress = command(&mut client, "mcat_dupes").await;
                if progress.contains("state: done\n") {
                    assert!(progress.contains("reason: in use\n"), "{progress}");
                    break;
                }
                sleep(Duration::from_millis(5)).await;
            }
            while fixture.server.state.lock().unwrap().scanning {
                sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn tag_change_recovers_pending_file_on_startup() {
        let (_temp, server) = fixture(&[("one.flac", "Come Togethr", "Abbey Road", 1)], None);
        let (db, music) = (server.db_path.clone(), server.music_dir.clone());
        drop(server);
        let file = "records/one.flac";
        let before = fs::read(music.join(file)).unwrap();
        let mut library = Library::open(&db, &music).unwrap();
        let edits = [(
            file.to_owned(),
            [(Field::Title, vec!["Changed".into()])].into(),
        )];
        let id = library.create_retag(RELEASE_ID, "Pending", &edits).unwrap();
        assert!(library.stage_retag(id, file, None).unwrap().is_some());
        assert_eq!(fs::read_dir(music.join("records")).unwrap().count(), 2);
        let server = fixture_server(library, db, music, None);
        let mut client = connect(&server);
        greet(&mut client).await;
        let detail = command(&mut client, &format!("mcat_tag_changes {id}")).await;
        assert!(detail.contains("state: done\n"), "{detail}");
        assert!(
            detail.contains("status: skipped\nreason: interrupted\n"),
            "{detail}"
        );
        assert_eq!(fs::read(server.music_dir.join(file)).unwrap(), before);
        assert_eq!(
            fs::read_dir(server.music_dir.join("records"))
                .unwrap()
                .count(),
            1
        );
    }

    #[tokio::test]
    async fn tag_change_history_limits_list_and_escapes_text() {
        let (_temp, server) = fixture(&[], None);
        let edits = [("records/one.flac".to_owned(), Values::new())];
        let oldest = {
            let mut state = server.state.lock().unwrap();
            let library = &mut state.library;
            let oldest = library
                .create_retag(RELEASE_ID, "label\nchange: 99", &edits)
                .unwrap();
            library
                .skip_unstaged_retag(oldest, &edits[0].0, "reason\r\nstatus: written")
                .unwrap();
            library.finish_retag(oldest).unwrap();
            for _ in 0..20 {
                let id = library.create_retag(RELEASE_ID, "Other", &edits).unwrap();
                library
                    .skip_unstaged_retag(id, &edits[0].0, "Other")
                    .unwrap();
                library.finish_retag(id).unwrap();
            }
            oldest
        };
        let mut client = connect(&server);
        greet(&mut client).await;
        let list = command(&mut client, "mcat_tag_changes").await;
        assert_eq!(list.matches("change: ").count(), 20);
        assert!(
            list.starts_with(&format!("change: {}\ncreated: ", oldest + 20)),
            "{list}"
        );
        assert!(!list.contains(&format!("change: {oldest}\n")));
        let detail = command(&mut client, &format!("mcat_tag_changes {oldest}")).await;
        assert!(detail.contains("label: label change: 99\n"), "{detail}");
        assert!(
            detail.contains("reason: reason  status: written\n"),
            "{detail}"
        );
        assert!(!detail.contains("\nchange: 99\n"));
        assert!(!detail.contains("\nstatus: written\n"));
    }

    #[tokio::test]
    async fn tag_search_lists_read_only_proposals_and_replaces_finished_search() {
        let stub = Stub::with_bodies(vec![
            ok(json!({"releases": [
                {"id": RELEASE_ID, "track-count": 2, "release-group": {"id": GROUP_ID}},
                {"id": RELEASE_ID, "track-count": 2, "release-group": {"id": GROUP_ID}}
            ]})),
            ok(release(RELEASE_ID, 2)),
        ]);
        let (_temp, server) = fixture(
            &[
                ("a.wav", "Something", "Abbey Road", 2),
                ("z.wav", "Come Together", "Abbey Road", 1),
                ("other.wav", "Other", "Another Album", 1),
                ("untagged.wav", "Untitled", "", 1),
            ],
            Some(stub.client()),
        );
        let files = ["a.wav", "z.wav", "other.wav", "untagged.wav"]
            .map(|name| server.music_dir.join("records").join(name));
        let before = files.each_ref().map(|path| fs::read(path).unwrap());
        let mut client = connect(&server);
        greet(&mut client).await;
        let id = start(
            &mut client,
            r#"mcat_tag_search records only "Abbey Road" album "Abbey Road""#,
        )
        .await;
        let done = finished(&mut client, id).await;
        assert!(done.contains("state: done\nuri: records\nartist: The Beatles\nalbum: Abbey Road\nsongs: 2\nskipped: 0\n"), "{done}");
        assert!(
            done.contains(
                "ambiguous: 0\nalbum: 0\ntitle: Abbey Road\nartist: The Beatles\nyear: 1969\n"
            ),
            "{done}"
        );
        assert!(done.contains("pairs: 2\nextra: 0\nmissing: 0\ndate: 1987-10-19\ncountry: CA\nformat: CD\ntracks: 2\n"), "{done}");
        assert_eq!(command(&mut client, "mcat_tag").await, done);
        let tracks = command(&mut client, &format!("mcat_tag_tracks {id} 0")).await;
        assert!(
            tracks.starts_with("file: records/z.wav\nold_title: Come Together\n"),
            "{tracks}"
        );
        assert!(
            tracks.contains("new_year: 1969\nnew_track: 1\nnew_disc: 1\n"),
            "{tracks}"
        );
        assert!(tracks.contains(&format!("new_release: {RELEASE_ID}\nnew_releasegroup: {GROUP_ID}\nnew_recording: 485bbe7f-d0f7-4ffe-8adb-0f1093dd2dbf\nnew_releasetrack: 0ac8c02b-3c7b-43d4-8eb9-29fe839de8b3\n")), "{tracks}");
        assert!(
            tracks.contains("file: records/a.wav\nold_title: Something\n"),
            "{tracks}"
        );
        assert_eq!(
            command(&mut client, &format!("mcat_tag_cancel {id}")).await,
            "OK\n"
        );

        let next = start(
            &mut client,
            &format!(r#"mcat_tag_search records only "" release {RELEASE_ID}"#),
        )
        .await;
        assert!(next > id);
        let done = finished(&mut client, next).await;
        assert!(
            done.contains("state: done\n") && done.contains("songs: 1\n"),
            "{done}"
        );
        for (command_name, args) in [
            ("mcat_tag", id.to_string()),
            ("mcat_tag_tracks", format!("{id} 0")),
            ("mcat_tag_cancel", "0".into()),
        ] {
            assert_eq!(
                command(&mut client, &format!("{command_name} {args}")).await,
                format!("ACK [50@0] {{{command_name}}} no such search\n")
            );
        }
        assert_eq!(before, files.each_ref().map(|path| fs::read(path).unwrap()));
        assert!(stub.request().0.contains("query="));
        assert!(
            stub.request()
                .0
                .contains(&format!("/ws/2/release/{RELEASE_ID}?"))
        );
    }

    #[tokio::test]
    async fn tag_search_fails_when_busy_and_can_cancel_a_retrying_request() {
        let stub = Stub::start(
            [
                vec![BUSY; 12],
                vec![("429 Too Many Requests", "Retry-After: 1\r\n", "")],
            ]
            .concat(),
        );
        let (_temp, server) = fixture(
            &[("song.wav", "Come Together", "Abbey Road", 1)],
            Some(stub.client()),
        );
        let mut client = connect(&server);
        greet(&mut client).await;
        let request = "mcat_tag_search records/song.wav";
        let id = start(&mut client, request).await;
        let failed = finished(&mut client, id).await;
        assert!(
            failed.contains("state: failed\nerror: Metadata service is busy, try again later\n"),
            "{failed}"
        );
        for _ in 0..12 {
            stub.request();
        }
        let id = start(&mut client, request).await;
        stub.request();
        assert_eq!(
            command(&mut client, request).await,
            "ACK [56@0] {mcat_tag_search} a tag search is already running\n"
        );
        assert_eq!(
            command(&mut client, &format!("mcat_tag_cancel {id}")).await,
            "OK\n"
        );
        let cancelled = finished(&mut client, id).await;
        assert!(cancelled.contains("state: cancelled\n"), "{cancelled}");
    }

    #[tokio::test]
    async fn tag_search_browses_for_editions_with_nearer_track_counts() {
        let stub = Stub::with_bodies(vec![
            ok(
                json!({"releases": [{"id": RELEASE_ID, "track-count": 3, "release-group": {"id": GROUP_ID}}]}),
            ),
            ok(release(RELEASE_ID, 3)),
            ok(json!({"releases": [
                {"id": CLOSER, "media": [{"track-count": 2}]},
                {"id": TIED, "media": [{"track-count": 3}]},
                {"id": NEAREST, "media": [{"track-count": 1}]},
                {"id": NEAREST, "media": [{"track-count": 1}]}
            ]})),
            ok(release(NEAREST, 1)),
            ok(release(CLOSER, 2)),
        ]);
        let (_temp, server) = fixture(
            &[("song.wav", "Come Together", "Abbey Road", 1)],
            Some(stub.client()),
        );
        let mut client = connect(&server);
        greet(&mut client).await;
        let id = start(&mut client, "mcat_tag_search records").await;
        let done = finished(&mut client, id).await;
        assert!(done.contains("state: done\n"), "{done}");
        assert!(
            done.contains(&format!("proposal: 0\nrelease: {NEAREST}\n")),
            "{done}"
        );
        assert_eq!(done.matches("proposal: ").count(), 3);
        stub.request();
        stub.request();
        assert!(
            stub.request()
                .0
                .contains(&format!("release-group={GROUP_ID}"))
        );
        assert!(
            stub.request()
                .0
                .contains(&format!("/ws/2/release/{NEAREST}?"))
        );
        assert!(
            stub.request()
                .0
                .contains(&format!("/ws/2/release/{CLOSER}?"))
        );
    }

    #[tokio::test]
    async fn tag_search_is_local_and_idle_requires_the_subsystem() {
        let (_temp, server) = fixture(
            &[
                ("song.wav", "Come Together", "Abbey Road", 1),
                ("other.wav", "Other", "Another Album", 1),
            ],
            None,
        );
        // Windows refuses to change the time through a read-only handle.
        let file = fs::File::options()
            .write(true)
            .open(server.music_dir.join("records/song.wav"))
            .unwrap();
        file.set_modified(UNIX_EPOCH + Duration::from_secs(1))
            .unwrap();
        let mut local = connect(&server);
        let mut observer = connect(&server);
        let mut remote = connect_as(&server, false);
        for client in [&mut local, &mut observer, &mut remote] {
            greet(client).await;
        }
        let commands = command(&mut remote, "commands").await;
        assert!(!commands.contains("mcat_tag"));
        for (name, args) in [
            ("mcat_tag", ""),
            ("mcat_tag_apply", "1 0"),
            ("mcat_tag_cancel", "1"),
            ("mcat_tag_changes", "1"),
            ("mcat_tag_search", "records"),
            ("mcat_tag_tracks", "1 0"),
            ("mcat_tag_undo", "1"),
        ] {
            assert_eq!(
                command(&mut remote, &format!("{name} {args}")).await,
                format!("ACK [4@0] {{{name}}} permission denied\n")
            );
        }
        let commands = command(&mut local, "commands").await;
        for name in ["mcat_tag_apply", "mcat_tag_changes", "mcat_tag_undo"] {
            assert!(
                commands.contains(&format!("command: {name}\n")),
                "{commands}"
            );
        }
        for name in ["mcat_tag_changes", "mcat_tag_undo"] {
            assert_eq!(
                command(&mut local, &format!("{name} 1")).await,
                format!("ACK [50@0] {{{name}}} no such change\n")
            );
        }

        assert_eq!(
            command(&mut local, "mcat_tag_search records").await,
            "ACK [2@0] {mcat_tag_search} several albums here: choose one with only\n"
        );
        for bad in [
            r#"mcat_tag_search """#,
            "mcat_tag_search records only",
            "mcat_tag_search records unknown x",
            "mcat_tag_search records only x only y",
            "mcat_tag_search records release invalid",
        ] {
            assert!(
                command(&mut local, bad).await.starts_with("ACK [2@0]"),
                "{bad}"
            );
        }
        assert!(
            command(&mut local, "mcat_tag_search records only absent")
                .await
                .starts_with("ACK [50@0]")
        );

        observer.write_all(b"idle\n").await.unwrap();
        let id = start(&mut local, r#"mcat_tag_search records only "Abbey Road""#).await;
        let status = finished(&mut local, id).await;
        assert!(
            status.contains(
                "state: failed\nerror: songs changed or unreadable, update the library\n"
            ),
            "{status}"
        );
        assert!(status.contains("songs: 1\nskipped: 1\n"), "{status}");
        assert!(
            timeout(Duration::from_millis(40), read_response(&mut observer))
                .await
                .is_err()
        );
        assert_eq!(command(&mut observer, "noidle").await, "OK\n");
        assert_eq!(
            command(&mut observer, "idle mcat_tag").await,
            "changed: mcat_tag\nOK\n"
        );
    }
}
