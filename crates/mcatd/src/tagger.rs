use std::{
    collections::HashSet,
    io::Write as _,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{SystemTime, UNIX_EPOCH},
};

use mcat_core::{
    Track,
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
use crate::musicbrainz::{self, Error as MusicBrainzError};

pub(super) const SUBSYSTEM: &str = "mcat_tag";
const MAX_SONGS: usize = 300;
const MAX_HITS: usize = 5;
const MAX_EXTRA_EDITIONS: usize = 3;
// Distances are compared before rounding similarity for display.
const AMBIGUOUS_GAP: f64 = 0.05;
const NO_SEARCH: Error = Error(50, "no such search");

#[derive(Default)]
struct Options {
    only: Option<String>,
    artist: Option<String>,
    album: Option<String>,
    release: Option<String>,
}

impl Options {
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
            *id =
                musicbrainz::uuid(id).map_err(|_| Error::arg("invalid MusicBrainz release ID"))?;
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

struct Proposals {
    paths: Vec<String>,
    songs: Vec<Song>,
    releases: Vec<Release>,
    ranking: Ranking,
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
            worker.find_tag_proposals(tracks, options, &worker_cancel)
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

    fn find_tag_proposals(
        &self,
        tracks: Vec<Track>,
        options: Options,
        cancel: &AtomicBool,
    ) -> anyhow::Result<Proposals> {
        let root = self.music_dir.canonicalize().ok();
        let mut paths = Vec::new();
        let mut songs = Vec::new();
        let mut skipped = 0;
        for track in tracks {
            if cancel.load(Ordering::Relaxed) {
                break;
            }
            if let Some(root) = &root
                && let Some(metadata) = library_file_metadata(root, &track)
                && let Some(file) = VerifiedFile::from_metadata(root, &track.path, &metadata)
                && let Ok(song) = read_song(&file.path)
                && file.unchanged()
            {
                paths.push(track.path);
                songs.push(song);
            } else {
                skipped += 1;
            }
        }
        self.update_tag_search(|search| search.skipped = skipped);
        musicbrainz::check_cancel(cancel)?;
        anyhow::ensure!(
            !songs.is_empty(),
            "songs changed or unreadable, update the library"
        );

        let client = &self.musicbrainz;
        let mut releases = Vec::new();
        let fetch = |id: &str, required: bool| match client.release(id, cancel) {
            Ok(release) => {
                self.update_tag_search(|search| search.done += 1);
                Ok(Some(release))
            }
            Err(MusicBrainzError::NotFound) if !required => Ok(None),
            Err(error) => Err(error),
        };
        if let Some(id) = options.release {
            releases.extend(fetch(&id, true)?);
            let ranking = rank(&songs, &releases);
            return Ok(Proposals {
                paths,
                songs,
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
        if let Some(value) = options.artist {
            various_artists = value.trim().eq_ignore_ascii_case("Various Artists");
            artist = value;
        }
        if let Some(value) = options.album {
            album = value;
        }
        self.update_tag_search(|search| {
            search.artist.clone_from(&artist);
            search.album.clone_from(&album);
        });
        let have_words = !artist.trim().is_empty() || !album.trim().is_empty();
        anyhow::ensure!(
            have_words || release_id.is_some(),
            "no artist or album in the tags: give them by hand"
        );

        let mut seen = HashSet::new();
        if let Some(id) = release_id {
            seen.insert(id.to_ascii_lowercase());
            if !have_words {
                self.update_tag_search(|search| search.total = 1);
            }
            releases.extend(fetch(&id, false)?);
        }
        if have_words {
            let hits = client.search(&artist, &album, various_artists, cancel)?;
            let hits: Vec<_> = hits
                .into_iter()
                .filter(|hit| seen.insert(hit.id.to_ascii_lowercase()))
                .take(MAX_HITS)
                .collect();
            self.update_tag_search(|search| search.total = seen.len());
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
                let mut hits = client.editions(&best.group_id, cancel)?;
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
                    self.update_tag_search(|search| search.total += hits.len());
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
        let search = slot
            .as_ref()
            .filter(|search| search.id == id)
            .ok_or(NO_SEARCH)?;
        if let State::Done(proposals) = &search.state
            && let Some((release, matched)) = proposals
                .ranking
                .albums
                .iter()
                .flat_map(|album| &album.releases)
                .nth(index)
        {
            proposals.list_tracks(&proposals.releases[*release], matched, out);
            return Ok(());
        }
        Err(Error(50, "no such proposal"))
    }
}

fn text(out: &mut Vec<u8>, key: &str, value: &str) {
    let _ = writeln!(out, "{key}: {}", tag(value));
}

fn optional_text(out: &mut Vec<u8>, key: &str, value: Option<&str>) {
    if let Some(value) = value.filter(|value| !value.is_empty()) {
        text(out, key, value);
    }
}

fn optional_number(out: &mut Vec<u8>, key: &str, value: Option<impl std::fmt::Display>) {
    if let Some(value) = value {
        let _ = writeln!(out, "{key}: {value}");
    }
}

impl Proposals {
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
        let ambiguous = self
            .ranking
            .runner_up_gap
            .is_some_and(|gap| gap < AMBIGUOUS_GAP);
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
            let (song, track) = (&self.songs[song], &release.tracks[track]);
            text(out, "old_title", &song.title);
            text(out, "old_artist", &song.artist);
            text(out, "old_album", &song.album);
            text(out, "old_albumartist", &song.album_artist);
            optional_number(out, "old_year", song.year);
            optional_number(out, "old_track", song.track);
            optional_number(out, "old_disc", song.disc);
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
            text(out, "new_release", &release.id);
            text(out, "new_releasegroup", &release.group_id);
            text(out, "new_recording", &track.recording_id);
            text(out, "new_releasetrack", &track.release_track_id);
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
    use std::{fs, time::Duration};

    use lofty::{
        config::WriteOptions,
        tag::{Accessor, ItemKey, Tag, TagExt, TagType},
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
        musicbrainz::tests::{BUSY, GROUP_ID, RELEASE, RELEASE_ID, Stub},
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
            let mut wav = b"RIFF".to_vec();
            wav.extend(16_036_u32.to_le_bytes());
            wav.extend(b"WAVEfmt \x10\0\0\0\x01\0\x01\0");
            wav.extend(8_000_u32.to_le_bytes());
            wav.extend(16_000_u32.to_le_bytes());
            wav.extend(b"\x02\0\x10\0data");
            wav.extend(16_000_u32.to_le_bytes());
            wav.resize(16_044, 0);
            fs::write(&path, wav).unwrap();
            let mut tag = Tag::new(TagType::Id3v2);
            tag.set_title(title.into());
            tag.set_artist("The Beatles".into());
            if !album.is_empty() {
                tag.set_album(album.into());
            }
            tag.set_track(track);
            tag.insert_text(ItemKey::AlbumArtist, "The Beatles".into());
            tag.save_to_path(&path, WriteOptions::default()).unwrap();
        }
        let db_path = temp.path().join("library.db");
        let mut library = Library::open(&db_path, &music).unwrap();
        library.update().unwrap();
        let server = create_server(
            library,
            ServerPaths {
                db_path,
                music_dir: music,
                playlist_dir: temp.path().join("playlists"),
                config_path: None,
                musicbrainz,
            },
            None,
            OutputConfig::Null.into(),
            None,
        )
        .unwrap();
        (temp, server)
    }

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
                vec![BUSY; 5],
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
            failed.contains("state: failed\nerror: MusicBrainz is busy, try again later\n"),
            "{failed}"
        );
        for _ in 0..5 {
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
            ("mcat_tag_cancel", "1"),
            ("mcat_tag_search", "records"),
            ("mcat_tag_tracks", "1 0"),
        ] {
            assert_eq!(
                command(&mut remote, &format!("{name} {args}")).await,
                format!("ACK [4@0] {{{name}}} permission denied\n")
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
