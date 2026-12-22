use std::path::{Path, PathBuf};

use lofty::{file::TaggedFileExt, probe::Probe};
use mcat_core::jobs::{TagBatchStatus, TagJob, TagJobStatus};

use super::*;
use crate::metadata::Priority;

fn hits(ids: &[&str]) -> (&'static str, &'static str, String) {
    ok(
        json!({ "releases": ids.iter().map(|id| json!({"id": id, "release-group": {"id": GROUP_ID}, "track-count": 2})).collect::<Vec<_>>() }),
    )
}

fn queue_release(id: &str, count: usize) -> Value {
    let mut value = release(id, count);
    for track in value["media"][0]["tracks"].as_array_mut().unwrap() {
        track["length"] = Value::Null;
        track["recording"]["length"] = Value::Null;
    }
    value
}

fn good_replies() -> [(&'static str, &'static str, String); 2] {
    [hits(&[RELEASE_ID]), ok(queue_release(RELEASE_ID, 2))]
}

/// The cover lookup after a written album: the release and its group have none.
fn no_cover() -> [(&'static str, &'static str, String); 2] {
    std::array::from_fn(|_| ("404 Not Found", "", String::new()))
}

fn album(stub: &Stub) -> (tempfile::TempDir, Arc<Server>) {
    fixture(
        &[
            ("Disc 1/one.mp3", "Come Together", "Abbey Road", 1),
            ("two.mp3", "Something", "Abbey Road", 2),
        ],
        Some(stub.client()),
    )
}

fn album_paths(server: &Server) -> [PathBuf; 2] {
    ["records/Disc 1/one.mp3", "records/two.mp3"].map(|path| server.music_dir.join(path))
}

fn edit_mp3(path: &Path, edit: impl FnOnce(&mut Tag)) {
    let audio = Probe::open(path).unwrap().read().unwrap();
    let mut tag = audio.primary_tag().unwrap().clone();
    edit(&mut tag);
    tag.save_to_path(path, WriteOptions::default()).unwrap();
}

fn enqueue(server: &Server) -> i64 {
    let mut state = server.state.lock().unwrap();
    let albums = state.library.tag_albums().unwrap();
    assert_eq!(albums.len(), 1);
    let id = state
        .library
        .create_tag_batch("Albums", &albums, true)
        .unwrap()
        .0
        .unwrap()
        .0;
    drop(state);
    server.tag_queue.wake();
    id
}

async fn job(server: &Server, batch: i64, expect: TagJobStatus) -> TagJob {
    timeout(Duration::from_secs(30), async {
        loop {
            let jobs = server
                .state
                .lock()
                .unwrap()
                .library
                .tag_jobs(batch, expect, 1, 0)
                .unwrap();
            if let Some(job) = jobs.into_iter().next() {
                return job;
            }
            sleep(Duration::from_millis(2)).await;
        }
    })
    .await
    .unwrap_or_else(|_| {
        let state = server.state.lock().unwrap();
        let outcomes: Vec<_> = [
            TagJobStatus::Queued,
            TagJobStatus::Running,
            TagJobStatus::Written,
            TagJobStatus::Unchanged,
            TagJobStatus::Review,
            TagJobStatus::Failed,
            TagJobStatus::Skipped,
        ]
        .into_iter()
        .flat_map(|status| state.library.tag_jobs(batch, status, 1, 0).unwrap())
        .collect();
        panic!("expected {expect:?}: {outcomes:?}");
    })
}

#[tokio::test]
async fn tag_queue_writes_and_refreshes_album() {
    let stub = Stub::with_bodies(
        good_replies()
            .into_iter()
            .chain(no_cover())
            .chain([hits(&[RELEASE_ID])])
            .collect(),
    );
    let (_temp, server) = album(&stub);
    let before = fs::read(server.music_dir.join("records/Disc 1/one.mp3")).unwrap();
    let _worker = server.start_tag_worker().unwrap();
    let batch = enqueue(&server);
    let written = job(&server, batch, TagJobStatus::Written).await;
    assert_ne!(
        fs::read(server.music_dir.join("records/Disc 1/one.mp3")).unwrap(),
        before
    );
    {
        let state = server.state.lock().unwrap();
        let operation = written.operation_id.unwrap();
        assert_eq!(
            state.library.tag_batch_operations(batch).unwrap(),
            [operation]
        );
        let change = state.library.retag_change(operation).unwrap().unwrap();
        assert!(change.can_undo);
        assert_eq!(change.release_mbid, "");
        let tracks = state.library.tag_album_tracks(&written.album).unwrap();
        assert_eq!(tracks.len(), 2);
        assert_eq!(tracks[0].date.as_deref(), Some("1969"));
        assert_ne!(tracks[0].mtime, i64::MIN);
        assert!(state.last_scan.is_none());
    }

    let paths = album_paths(&server);
    let before = paths.each_ref().map(|path| fs::read(path).unwrap());
    let batch = enqueue(&server);
    let unchanged = job(&server, batch, TagJobStatus::Unchanged).await;
    assert_eq!(unchanged.operation_id, None);
    assert_eq!(paths.each_ref().map(|path| fs::read(path).unwrap()), before);
}

#[tokio::test]
async fn tag_queue_changes_titles_only_in_case_or_punctuation() {
    let mut release = queue_release(RELEASE_ID, 2);
    let tracks = release["media"][0]["tracks"].as_array_mut().unwrap();
    tracks[0]["title"] = json!("Come Together (remix)");
    tracks[1]["title"] = json!("SOMETHING!");
    let stub = Stub::with_bodies(vec![hits(&[RELEASE_ID]), ok(release)]);
    let (_temp, server) = album(&stub);
    let _worker = server.start_tag_worker().unwrap();
    let batch = enqueue(&server);
    job(&server, batch, TagJobStatus::Written).await;
    let [one, two] = album_paths(&server).map(|path| retag::read_values(&path).unwrap());
    assert_eq!(one[&Field::Title], ["Come Together"]);
    assert_eq!(one[&Field::Date], ["1969"]);
    assert_eq!(two[&Field::Title], ["SOMETHING!"]);
    // Another pressing with the same tracks may not have been fetched.
    for field in [Field::ReleaseId, Field::ReleaseTrackId] {
        assert!(one[&field].is_empty(), "{field:?} was written");
    }
    assert!(!one[&Field::ReleaseGroupId].is_empty());
    assert!(one[&Field::RecordingId].is_empty());
    assert!(!two[&Field::RecordingId].is_empty());
}

#[tokio::test]
async fn tag_queue_reviews_songs_titled_only_with_symbols() {
    let stub = Stub::with_bodies(good_replies().into());
    let (_temp, server) = fixture(
        &[
            ("one.mp3", "???", "Abbey Road", 1),
            ("two.mp3", "Something", "Abbey Road", 2),
        ],
        Some(stub.client()),
    );
    let before = fs::read(server.music_dir.join("records/one.mp3")).unwrap();
    let _worker = server.start_tag_worker().unwrap();
    let batch = enqueue(&server);
    let review = job(&server, batch, TagJobStatus::Review).await;
    assert_eq!(review.reason.as_deref(), Some("some songs have no title"));
    assert_eq!(
        fs::read(server.music_dir.join("records/one.mp3")).unwrap(),
        before
    );
}

#[tokio::test]
async fn tag_queue_waits_while_the_music_folder_is_missing() {
    let stub = Stub::with_bodies(good_replies().into());
    let (_temp, server) = album(&stub);
    let batch = enqueue(&server);
    let away = server.music_dir.with_extension("away");
    fs::rename(&server.music_dir, &away).unwrap();
    let _worker = server
        .spawn_tag_worker(Duration::from_secs(60), Duration::from_millis(5))
        .unwrap();
    sleep(Duration::from_millis(200)).await;
    let summary = server
        .state
        .lock()
        .unwrap()
        .library
        .tag_batch_summary(batch)
        .unwrap()
        .unwrap();
    assert_eq!((summary.queued, summary.review), (1, 0));
    fs::rename(&away, &server.music_dir).unwrap();
    job(&server, batch, TagJobStatus::Written).await;
}

#[tokio::test]
async fn tag_queue_ambiguous_leaves_files_untouched() {
    let mut other = queue_release(TIED, 2);
    other["release-group"]["id"] = json!(CLOSER);
    let stub = Stub::with_bodies(vec![
        hits(&[RELEASE_ID, TIED]),
        ok(queue_release(RELEASE_ID, 2)),
        ok(other),
    ]);
    let (_temp, server) = album(&stub);
    let paths = album_paths(&server);
    let before = paths.each_ref().map(|path| fs::read(path).unwrap());
    let batch = enqueue(&server);
    let _worker = server.start_tag_worker().unwrap();
    let reviewed = job(&server, batch, TagJobStatus::Review).await;
    assert_eq!(reviewed.reason.as_deref(), Some("two releases are close"));
    assert_eq!(reviewed.operation_id, None);
    assert_eq!(paths.each_ref().map(|path| fs::read(path).unwrap()), before);
}

#[tokio::test]
async fn tag_queue_writes_only_shared_pressing_edits() {
    let mut original = queue_release(RELEASE_ID, 3);
    let tracks = original["media"][0]["tracks"].as_array_mut().unwrap();
    for (number, title) in [(4, "Oh! Darling"), (5, "Octopus's Garden")] {
        let mut track = tracks[2].clone();
        track["title"] = json!(title);
        track["position"] = json!(number);
        tracks.push(track);
    }
    let mut other = original.clone();
    other["id"] = json!(TIED);
    for track in other["media"][0]["tracks"].as_array_mut().unwrap() {
        track["id"] = json!(TIED);
    }
    // One missing pair is inside the distance gap on five tracks.
    let mut incomplete = original.clone();
    incomplete["id"] = json!(NEAREST);
    incomplete["media"][0]["tracks"]
        .as_array_mut()
        .unwrap()
        .pop();
    let responses = [
        hits(&[RELEASE_ID, TIED, NEAREST]),
        ok(original.clone()),
        ok(other),
        ok(incomplete),
    ];
    let stub = Stub::with_bodies(
        responses
            .iter()
            .cloned()
            .chain(no_cover())
            .chain(responses.iter().cloned())
            .collect(),
    );
    let filenames = ["1.mp3", "2.mp3", "3.mp3", "4.mp3", "5.mp3"];
    let tracks = original["media"][0]["tracks"].as_array().unwrap();
    let songs: Vec<_> = filenames
        .iter()
        .zip(tracks)
        .zip(1..)
        .map(|((&filename, track), number)| {
            (
                filename,
                track["title"].as_str().unwrap(),
                "Abbey Road",
                number,
            )
        })
        .collect();
    let (_temp, server) = fixture(&songs, Some(stub.client()));
    let paths = filenames.map(|name| server.music_dir.join("records").join(name));
    edit_mp3(&paths[0], |tag| {
        tag.set_title("Come Together!".into());
        tag.insert_text(ItemKey::MusicBrainzReleaseId, CLOSER.into());
        tag.insert_text(ItemKey::MusicBrainzTrackId, CLOSER.into());
    });
    for path in &paths[1..] {
        edit_mp3(path, |tag| {
            tag.remove_key(ItemKey::MusicBrainzReleaseId);
            tag.remove_key(ItemKey::MusicBrainzTrackId);
        });
    }
    server.state.lock().unwrap().library.update().unwrap();
    let batch = enqueue(&server);
    let _worker = server.start_tag_worker().unwrap();
    let written = job(&server, batch, TagJobStatus::Written).await;
    let change = server
        .state
        .lock()
        .unwrap()
        .library
        .retag_change(written.operation_id.unwrap())
        .unwrap()
        .unwrap();
    assert_eq!(change.release_mbid, "");
    for (index, (path, track)) in paths.iter().zip(tracks).enumerate() {
        let values = retag::read_values(path).unwrap();
        let title = track["title"].as_str().unwrap().replace(['‘', '’'], "'");
        assert_eq!(values[&Field::Title], [title]);
        assert_eq!(
            values[&Field::RecordingId],
            [track["recording"]["id"].as_str().unwrap()]
        );
        assert_eq!(values[&Field::ReleaseGroupId], [GROUP_ID]);
        for field in [Field::ReleaseId, Field::ReleaseTrackId] {
            if index == 0 {
                assert_eq!(values[&field], [CLOSER]);
            } else {
                assert!(values[&field].is_empty(), "{path:?}: {field:?} was written");
            }
        }
    }
    let before = paths.each_ref().map(|path| fs::read(path).unwrap());
    let batch = enqueue(&server);
    let unchanged = job(&server, batch, TagJobStatus::Unchanged).await;
    assert_eq!(unchanged.operation_id, None);
    assert_eq!(paths.each_ref().map(|path| fs::read(path).unwrap()), before);
}

#[tokio::test]
async fn tag_queue_ignores_existing_musicbrainz_ids_as_evidence() {
    let mut tagged = queue_release(TIED, 2);
    tagged["release-group"]["id"] = json!(CLOSER);
    for (track, id) in tagged["media"][0]["tracks"]
        .as_array_mut()
        .unwrap()
        .iter_mut()
        .zip([NEAREST, CLOSER])
    {
        track["id"] = json!(id);
        track["recording"]["id"] = json!(id);
    }
    let stub = Stub::with_bodies(vec![
        ok(tagged),
        hits(&[RELEASE_ID, TIED]),
        ok(queue_release(RELEASE_ID, 2)),
    ]);
    let (_temp, server) = album(&stub);
    let paths = album_paths(&server);
    for (path, id) in paths.iter().zip([NEAREST, CLOSER]) {
        edit_mp3(path, |tag| {
            tag.insert_text(ItemKey::MusicBrainzReleaseId, TIED.into());
            tag.insert_text(ItemKey::MusicBrainzRecordingId, id.into());
            tag.insert_text(ItemKey::MusicBrainzTrackId, id.into());
        });
    }
    server.state.lock().unwrap().library.update().unwrap();
    let before = paths.each_ref().map(|path| fs::read(path).unwrap());
    let batch = enqueue(&server);
    let _worker = server.start_tag_worker().unwrap();
    assert!(stub.request().0.contains(TIED));
    let reviewed = job(&server, batch, TagJobStatus::Review).await;
    assert_eq!(reviewed.reason.as_deref(), Some("two releases are close"));
    assert_eq!(reviewed.operation_id, None);
    assert_eq!(paths.each_ref().map(|path| fs::read(path).unwrap()), before);
}

#[tokio::test]
async fn tag_queue_reviews_one_unrelated_song_in_a_strong_album_match() {
    let mut release = queue_release(RELEASE_ID, 1);
    let template = release["media"][0]["tracks"][0].clone();
    let names: Vec<_> = (1..=30)
        .map(|n| (format!("{n:02}.mp3"), format!("Movement {n:02}"), n))
        .collect();
    release["media"][0]["tracks"] = json!(
        names
            .iter()
            .map(|(_, title, n)| {
                let mut track = template.clone();
                track["title"] = json!(title);
                track["position"] = json!(n);
                track["number"] = json!(n.to_string());
                track
            })
            .collect::<Vec<_>>()
    );
    let songs: Vec<_> = names
        .iter()
        .map(|(name, title, n)| {
            let title = if *n == 30 { "ZZZZZZZZZZZZ" } else { title };
            (name.as_str(), title, "Abbey Road", *n)
        })
        .collect();
    let stub = Stub::with_bodies(vec![hits(&[RELEASE_ID]), ok(release)]);
    let (_temp, server) = fixture(&songs, Some(stub.client()));
    let paths: Vec<_> = names
        .iter()
        .map(|(name, _, _)| server.music_dir.join("records").join(name))
        .collect();
    let before: Vec<_> = paths.iter().map(|path| fs::read(path).unwrap()).collect();
    let batch = enqueue(&server);
    let _worker = server.start_tag_worker().unwrap();
    let reviewed = job(&server, batch, TagJobStatus::Review).await;
    assert_eq!(reviewed.reason.as_deref(), Some("some songs do not match"));
    assert_eq!(reviewed.operation_id, None);
    assert!(
        paths
            .iter()
            .zip(before)
            .all(|(path, original)| fs::read(path).unwrap() == original)
    );
}

#[tokio::test]
async fn tag_queue_reviews_stale_album_tags_at_the_indexed_mtime() {
    for changed in [ItemKey::AlbumArtist, ItemKey::AlbumTitle] {
        let stub = Stub::with_bodies(vec![]);
        let (_temp, server) = album(&stub);
        let paths = album_paths(&server);
        let modified = fs::metadata(&paths[0]).unwrap().modified().unwrap();
        edit_mp3(&paths[0], |tag| {
            tag.insert_text(changed, "Different album key".into());
        });
        fs::File::options()
            .write(true)
            .open(&paths[0])
            .unwrap()
            .set_modified(modified)
            .unwrap();
        let before = paths.each_ref().map(|path| fs::read(path).unwrap());
        let batch = enqueue(&server);
        let _worker = server.start_tag_worker().unwrap();
        let reviewed = job(&server, batch, TagJobStatus::Review).await;
        assert_eq!(
            reviewed.reason.as_deref(),
            Some("some songs could not be read")
        );
        assert_eq!(reviewed.operation_id, None);
        assert_eq!(paths.each_ref().map(|path| fs::read(path).unwrap()), before);
    }
}

#[tokio::test]
async fn tag_queue_accepts_empty_album_artist_and_indexed_neighbors() {
    for album_artist in [None, Some("  ")] {
        let stub = Stub::with_bodies(good_replies().into());
        let (_temp, server) = album(&stub);
        let paths = album_paths(&server);
        for path in &paths {
            edit_mp3(path, |tag| {
                tag.remove_key(ItemKey::AlbumArtist);
                if let Some(value) = album_artist {
                    tag.insert_text(ItemKey::AlbumArtist, value.into());
                }
            });
        }
        let batch = enqueue(&server);
        let neighbor = server.music_dir.join("records/another.mp3");
        fs::copy(&paths[1], &neighbor).unwrap();
        edit_mp3(&neighbor, |tag| tag.set_album("Different album".into()));
        let before = fs::read(&neighbor).unwrap();
        server.state.lock().unwrap().library.update().unwrap();
        let _worker = server.start_tag_worker().unwrap();
        job(&server, batch, TagJobStatus::Written).await;
        for path in paths {
            assert_eq!(
                retag::read_values(&path).unwrap()[&Field::AlbumArtist],
                ["The Beatles"]
            );
        }
        assert_eq!(fs::read(neighbor).unwrap(), before);
    }
}

#[tokio::test]
async fn tag_queue_reviews_unindexed_audio_before_search() {
    for filename in ["records/extra.OPUS", "records/CD 2/extra.MP3"] {
        let stub = Stub::with_bodies(vec![]);
        let (_temp, server) = album(&stub);
        let extra = server.music_dir.join(filename);
        fs::create_dir_all(extra.parent().unwrap()).unwrap();
        fs::write(&extra, b"unreadable audio").unwrap();
        let paths = album_paths(&server);
        let before = paths.each_ref().map(|path| fs::read(path).unwrap());
        let batch = enqueue(&server);
        let _worker = server.start_tag_worker().unwrap();
        let reviewed = job(&server, batch, TagJobStatus::Review).await;
        assert_eq!(
            reviewed.reason.as_deref(),
            Some("the folder has songs that are not in the library")
        );
        assert_eq!(reviewed.operation_id, None);
        assert_eq!(paths.each_ref().map(|path| fs::read(path).unwrap()), before);
        assert_eq!(fs::read(extra).unwrap(), b"unreadable audio");
    }
}

async fn tagged_album(stub: &Stub) -> (tempfile::TempDir, Arc<Server>) {
    let setup = Stub::with_bodies(good_replies().into());
    let (temp, server) = album(&setup);
    let batch = enqueue(&server);
    let worker = server.start_tag_worker().unwrap();
    job(&server, batch, TagJobStatus::Written).await;
    drop(worker);
    let db = server.db_path.clone();
    let music = server.music_dir.clone();
    let server = fixture_server(
        Library::open(&db, &music).unwrap(),
        db,
        music,
        Some(stub.client()),
    );
    (temp, server)
}

#[tokio::test]
async fn tag_queue_rechecks_unchanged_album_at_admission() {
    for change in ["indexed track", "unindexed track", "modified time"] {
        let (stub, finish_search) = Stub::with_first_response_held(vec![
            hits(&[RELEASE_ID]),
            ok(queue_release(RELEASE_ID, 2)),
        ]);
        let (_temp, server) = tagged_album(&stub).await;
        let paths = album_paths(&server);
        let before = paths.each_ref().map(|path| fs::read(path).unwrap());
        let batch = enqueue(&server);
        let _worker = server.start_tag_worker().unwrap();
        assert!(stub.request().0.contains("/ws/2/release"));
        let extra = server.music_dir.join("records/Disc 2/extra.mp3");
        if change == "modified time" {
            fs::File::options()
                .write(true)
                .open(&paths[0])
                .unwrap()
                .set_modified(UNIX_EPOCH + Duration::from_secs(1))
                .unwrap();
        } else {
            fs::create_dir_all(extra.parent().unwrap()).unwrap();
            fs::copy(&paths[1], &extra).unwrap();
            if change == "indexed track" {
                server.state.lock().unwrap().library.update().unwrap();
            }
        }
        finish_search.send(()).unwrap();
        let reviewed = job(&server, batch, TagJobStatus::Review).await;
        let reason = if change == "unindexed track" {
            "the folder has songs that are not in the library"
        } else {
            "some songs could not be read"
        };
        assert_eq!(reviewed.reason.as_deref(), Some(reason), "{change}");
        assert_eq!(reviewed.operation_id, None, "{change}");
        assert_eq!(
            paths.each_ref().map(|path| fs::read(path).unwrap()),
            before,
            "{change}"
        );
        if extra.exists() {
            assert_eq!(fs::read(extra).unwrap(), before[1], "{change}");
        }
    }
}

#[tokio::test]
async fn tag_queue_busy_service_requeues_and_resumes() {
    let responses = std::iter::repeat_n((BUSY.0, BUSY.1, String::new()), 12)
        .chain(good_replies())
        .collect();
    let stub = Stub::with_bodies(responses);
    let (_temp, server) = album(&stub);
    let batch = enqueue(&server);
    let _worker = server
        .spawn_tag_worker(Duration::from_millis(200), Duration::from_millis(5))
        .unwrap();
    job(&server, batch, TagJobStatus::Running).await;
    job(&server, batch, TagJobStatus::Queued).await;
    job(&server, batch, TagJobStatus::Written).await;
}

#[tokio::test]
async fn tag_queue_stops_during_search_and_resumes() {
    let stub = Stub::with_first_response_held(
        std::iter::once(hits(&[RELEASE_ID]))
            .chain(good_replies())
            .collect(),
    );
    let (stub, release_response) = stub;
    let (_temp, server) = album(&stub);
    let batch = enqueue(&server);
    let _worker = server.start_tag_worker().unwrap();
    assert!(stub.request().0.contains("/ws/2/release"));
    server.stop_tag_queue_batch(batch).unwrap();
    let queued = job(&server, batch, TagJobStatus::Queued).await;
    assert!(queued.operation_id.is_none());
    {
        let mut state = server.state.lock().unwrap();
        let summary = state.library.tag_batch_summary(batch).unwrap().unwrap();
        assert_eq!(summary.status, TagBatchStatus::Stopped);
        state.library.resume_tag_batch(batch).unwrap();
    }
    server.tag_queue.wake();
    release_response.send(()).unwrap();
    job(&server, batch, TagJobStatus::Written).await;
}

#[tokio::test]
async fn tag_queue_claims_nothing_while_a_batch_undo_runs() {
    let stub = Stub::with_bodies(good_replies().into());
    let (_temp, server) = album(&stub);
    assert!(server.tag_queue.begin_undo());
    assert!(!server.tag_queue.begin_undo());
    let batch = enqueue(&server);
    let _worker = server
        .spawn_tag_worker(Duration::from_secs(60), Duration::from_millis(5))
        .unwrap();
    sleep(Duration::from_millis(200)).await;
    let summary = server
        .state
        .lock()
        .unwrap()
        .library
        .tag_batch_summary(batch)
        .unwrap()
        .unwrap();
    assert_eq!((summary.queued, summary.running), (1, 0));
    server.tag_queue.end_undo();
    job(&server, batch, TagJobStatus::Written).await;
}

#[tokio::test]
async fn tag_queue_refused_batch_undo_leaves_the_running_job_alone() {
    let (stub, release_response) = Stub::with_first_response_held(good_replies().into());
    let (_temp, server) = album(&stub);
    let batch = enqueue(&server);
    let _worker = server.start_tag_worker().unwrap();
    stub.request();
    for refused in ["99", &batch.to_string()] {
        assert!(
            server
                .undo_tag_batch(refused, &mut Vec::new(), |_| Ok(()))
                .await
                .is_err()
        );
    }
    release_response.send(()).unwrap();
    job(&server, batch, TagJobStatus::Written).await;
}

#[tokio::test]
async fn tag_queue_shutdown_requeues_a_search_without_waiting_for_transport() {
    let (stub, release_response) = Stub::with_first_response_held(vec![hits(&[RELEASE_ID])]);
    let (_temp, server) = album(&stub);
    let batch = enqueue(&server);
    let worker = server.start_tag_worker().unwrap();
    stub.request();
    drop(worker);
    job(&server, batch, TagJobStatus::Queued).await;
    release_response.send(()).unwrap();
}

#[tokio::test]
async fn tag_queue_recovers_running_job_at_restart() {
    let stub = Stub::with_bodies(good_replies().into());
    let (_temp, server) = album(&stub);
    let batch = enqueue(&server);
    let db = server.db_path.clone();
    let music = server.music_dir.clone();
    assert!(
        server
            .state
            .lock()
            .unwrap()
            .library
            .claim_tag_job()
            .unwrap()
            .is_some()
    );
    drop(server);
    let server = fixture_server(
        Library::open(&db, &music).unwrap(),
        db,
        music,
        Some(stub.client()),
    );
    job(&server, batch, TagJobStatus::Queued).await;
    let _worker = server.start_tag_worker().unwrap();
    job(&server, batch, TagJobStatus::Written).await;
}

#[tokio::test]
async fn tag_queue_recovers_and_indexes_a_written_file_at_restart() {
    let stub = Stub::with_bodies(vec![]);
    let (_temp, server) = album(&stub);
    let batch = enqueue(&server);
    let db = server.db_path.clone();
    let music = server.music_dir.clone();
    let path = "records/Disc 1/one.mp3";
    let operation = {
        let mut state = server.state.lock().unwrap();
        let library = &mut state.library;
        let running = library.claim_tag_job().unwrap().unwrap();
        let operation = library
            .create_tag_job_retag(
                running.id,
                RELEASE_ID,
                "Interrupted write",
                &[(
                    path.into(),
                    [(Field::Title, vec!["Recovered title".into()])].into(),
                )],
            )
            .unwrap();
        let staged = library.stage_retag(operation, path, None).unwrap().unwrap();
        library.commit_retag(staged).unwrap();
        operation
    };
    drop(server);
    let server = fixture_server(
        Library::open(&db, &music).unwrap(),
        db,
        music,
        Some(stub.client()),
    );
    let written = job(&server, batch, TagJobStatus::Written).await;
    assert_eq!(written.operation_id, Some(operation));
    let state = server.state.lock().unwrap();
    let track = state.library.track_by_path(path).unwrap().unwrap();
    assert_eq!(track.title.as_deref(), Some("Recovered title"));
    assert_ne!(track.mtime, i64::MIN);
}

#[tokio::test]
async fn tag_queue_continues_after_a_job_panics() {
    use crate::metadata::{Backend, ReleaseHit};

    struct PanicOnce {
        client: musicbrainz::Client,
        panicked: AtomicBool,
    }

    impl Backend for PanicOnce {
        fn search(
            &self,
            artist: &str,
            album: &str,
            various_artists: bool,
            priority: Priority,
            cancel: &AtomicBool,
        ) -> std::result::Result<Vec<ReleaseHit>, MetadataError> {
            assert!(
                self.panicked.swap(true, Ordering::Relaxed),
                "test search panic"
            );
            self.client
                .search(artist, album, various_artists, priority, cancel)
        }

        fn release(
            &self,
            id: &str,
            priority: Priority,
            cancel: &AtomicBool,
        ) -> std::result::Result<Release, MetadataError> {
            self.client.release(id, priority, cancel)
        }

        fn editions(
            &self,
            id: &str,
            priority: Priority,
            cancel: &AtomicBool,
        ) -> std::result::Result<Vec<ReleaseHit>, MetadataError> {
            self.client.editions(id, priority, cancel)
        }

        fn front_cover(
            &self,
            release_id: &str,
            group_id: &str,
            priority: Priority,
            cancel: &AtomicBool,
        ) -> std::result::Result<Option<Vec<u8>>, MetadataError> {
            self.client
                .front_cover(release_id, group_id, priority, cancel)
        }
    }

    let stub = Stub::with_bodies(good_replies().into());
    let (_temp, original) = album(&stub);
    let server = create_server(
        Library::open(&original.db_path, &original.music_dir).unwrap(),
        ServerPaths {
            db_path: original.db_path.clone(),
            music_dir: original.music_dir.clone(),
            playlist_dir: original.db_path.with_file_name("playlists"),
            config_path: None,
            metadata: Box::new(PanicOnce {
                client: stub.client(),
                panicked: AtomicBool::new(false),
            }),
        },
        None,
        OutputConfig::Null.into(),
        None,
    )
    .unwrap();
    let batch = enqueue(&server);
    let _worker = server.start_tag_worker().unwrap();
    let failed = job(&server, batch, TagJobStatus::Failed).await;
    assert_eq!(failed.reason.as_deref(), Some("tag job panicked"));
    server
        .state
        .lock()
        .unwrap()
        .library
        .retry_tag_job(failed.id)
        .unwrap();
    server.tag_queue.wake();
    job(&server, batch, TagJobStatus::Written).await;
}

#[tokio::test]
async fn tag_queue_preserves_interactive_search_and_waits_for_scan() {
    let (stub, release_response) = Stub::with_first_response_held(
        std::iter::once(ok(queue_release(RELEASE_ID, 2)))
            .chain([hits(&[RELEASE_ID])])
            .collect(),
    );
    let (_temp, server) = album(&stub);
    let mut client = connect(&server);
    greet(&mut client).await;
    let search = start(
        &mut client,
        &format!("mcat_tag_search records release {RELEASE_ID}"),
    )
    .await;
    stub.request();
    let batch = enqueue(&server);
    let _worker = server.start_tag_worker().unwrap();
    job(&server, batch, TagJobStatus::Queued).await;
    let status = command(&mut client, &format!("mcat_tag {search}")).await;
    assert!(status.contains("state: searching\n"), "{status}");
    server.state.lock().unwrap().scanning = true;
    release_response.send(()).unwrap();
    let done = finished(&mut client, search).await;
    assert!(done.contains("state: done\n"), "{done}");
    job(&server, batch, TagJobStatus::Queued).await;
    server.state.lock().unwrap().scanning = false;
    server.tag_queue.wake();
    job(&server, batch, TagJobStatus::Written).await;
    assert_eq!(
        command(&mut client, &format!("mcat_tag {search}")).await,
        done
    );
}

#[tokio::test]
async fn tag_queue_skips_in_use_files() {
    for partial in [true, false] {
        let replies = if partial {
            good_replies().to_vec()
        } else {
            vec![hits(&[RELEASE_ID]), ok(queue_release(RELEASE_ID, 1))]
        };
        let stub = Stub::with_bodies(replies);
        let (_temp, server) = if partial {
            album(&stub)
        } else {
            fixture(
                &[("one.mp3", "Come Together", "Abbey Road", 1)],
                Some(stub.client()),
            )
        };
        let file = if partial {
            "records/Disc 1/one.mp3"
        } else {
            "records/one.mp3"
        };
        let path = server.music_dir.join(file);
        let before = fs::read(&path).unwrap();
        let mut client = connect(&server);
        greet(&mut client).await;
        for line in [format!(r#"add "{file}""#), "play".into(), "pause 1".into()] {
            assert_eq!(command(&mut client, &line).await, "OK\n");
        }
        let batch = enqueue(&server);
        let _worker = server.start_tag_worker().unwrap();
        let expect = if partial {
            TagJobStatus::Written
        } else {
            TagJobStatus::Failed
        };
        let settled = job(&server, batch, expect).await;
        assert_eq!(settled.reason.as_deref(), Some("some files were in use"));
        assert_eq!(fs::read(path).unwrap(), before);
    }
}

#[tokio::test]
async fn tag_queue_reviews_if_a_song_is_unreadable() {
    let stub = Stub::with_bodies(vec![]);
    let (_temp, server) = album(&stub);
    let other = server.music_dir.join("records/two.mp3");
    let before = fs::read(&other).unwrap();
    fs::remove_file(server.music_dir.join("records/Disc 1/one.mp3")).unwrap();
    let batch = enqueue(&server);
    let _worker = server.start_tag_worker().unwrap();
    let reviewed = job(&server, batch, TagJobStatus::Review).await;
    assert_eq!(
        reviewed.reason.as_deref(),
        Some("some songs could not be read")
    );
    assert_eq!(reviewed.operation_id, None);
    assert_eq!(fs::read(other).unwrap(), before);
}

fn two_albums() -> (tempfile::TempDir, Arc<Server>) {
    fixture(
        &[
            ("a.mp3", "Song A", "First", 1),
            ("b.mp3", "Song B", "Second", 1),
        ],
        None,
    )
}

// Writes the tags of every album through the journal, as the worker would.
fn written_batch(server: &Server) -> (i64, Vec<i64>) {
    let mut state = server.state.lock().unwrap();
    let library = &mut state.library;
    let albums = library.tag_albums().unwrap();
    let (batch, _) = library
        .create_tag_batch("Albums", &albums, true)
        .unwrap()
        .0
        .unwrap();
    let mut operations = Vec::new();
    for _ in &albums {
        let job = library.claim_tag_job().unwrap().unwrap();
        let edits: Vec<_> = library
            .tag_album_tracks(&job.album)
            .unwrap()
            .into_iter()
            .map(|track| (track.path, [(Field::Title, vec!["Fixed".into()])].into()))
            .collect();
        let operation = library
            .create_tag_job_retag(job.id, "", "Fix", &edits)
            .unwrap();
        for (path, _) in &edits {
            let staged = library.stage_retag(operation, path, None).unwrap().unwrap();
            library.commit_retag(staged).unwrap();
        }
        library.finish_retag(operation).unwrap();
        library
            .finish_tag_job(job.id, TagJobStatus::Written, None, Some(operation))
            .unwrap();
        operations.push(operation);
    }
    (batch, operations)
}

// Undo puts the tags back, not the bytes: the container can end up with other padding.
fn read_all(server: &Server) -> Vec<retag::Values> {
    ["a.mp3", "b.mp3"]
        .map(|name| retag::read_values(&server.music_dir.join("records").join(name)).unwrap())
        .into()
}

async fn undo_finished(client: &mut Client) -> String {
    timeout(Duration::from_secs(30), async {
        loop {
            let jobs = command(client, "mcat_tag_jobs").await;
            if !jobs.contains("undo_remaining") {
                return jobs;
            }
            sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap()
}

fn title(server: &Server, name: &str) -> Option<String> {
    let path = server.music_dir.join("records").join(name);
    retag::read_values(&path).unwrap()[&Field::Title]
        .first()
        .cloned()
}

#[tokio::test]
async fn tag_queue_undo_batch_restores_files_and_can_be_undone() {
    let (_temp, server) = two_albums();
    let _worker = server.start_tag_worker().unwrap();
    let original = read_all(&server);
    let (batch, operations) = written_batch(&server);
    let written = read_all(&server);
    assert_ne!(written, original);
    let mut client = connect(&server);
    greet(&mut client).await;

    assert_eq!(
        command(&mut client, &format!("mcat_tag_undo_batch {batch}")).await,
        "batch: 2\noperations: 2\nOK\n"
    );
    let jobs = undo_finished(&mut client).await;
    assert!(
        jobs.contains("batch: 2\nstatus: done\nqueued: 0\nrunning: 0\nwritten: 0"),
        "{jobs}"
    );
    assert_eq!(read_all(&server), original);
    let listing = command(&mut client, "mcat_tag_jobs 2").await;
    let undo_of: Vec<_> = listing
        .lines()
        .filter(|line| line.starts_with("undo_of: "))
        .collect();
    assert_eq!(
        undo_of,
        [
            format!("undo_of: {}", operations[0]),
            format!("undo_of: {}", operations[1])
        ]
    );
    assert_eq!(listing.matches("written: 1\n").count(), 2, "{listing}");
    assert_eq!(title(&server, "a.mp3").as_deref(), Some("Song A"));

    assert_eq!(
        command(&mut client, &format!("mcat_tag_undo_batch {batch}")).await,
        "ACK [50@0] {mcat_tag_undo_batch} nothing to undo\n"
    );
    assert_eq!(
        command(&mut client, "mcat_tag_undo_batch 2").await,
        "batch: 3\noperations: 2\nOK\n"
    );
    undo_finished(&mut client).await;
    assert_eq!(read_all(&server), written);
    assert_eq!(
        command(&mut client, "mcat_tag_undo_batch 2").await,
        "ACK [50@0] {mcat_tag_undo_batch} nothing to undo\n"
    );
}

#[tokio::test]
async fn tag_queue_undo_batch_keeps_and_reports_files_changed_later() {
    let (_temp, server) = two_albums();
    let (batch, _) = written_batch(&server);
    let later = server.music_dir.join("records/b.mp3");
    edit_mp3(&later, |tag| tag.set_title("Edited later".into()));
    let kept = fs::read(&later).unwrap();
    let mut client = connect(&server);
    greet(&mut client).await;

    command(&mut client, &format!("mcat_tag_undo_batch {batch}")).await;
    undo_finished(&mut client).await;
    assert_eq!(fs::read(&later).unwrap(), kept);
    assert_eq!(title(&server, "a.mp3").as_deref(), Some("Song A"));
    let listing = command(&mut client, "mcat_tag_jobs 2").await;
    assert_eq!(
        listing
            .matches("written: 1\nskipped: 0\nconflict: 0\n")
            .count(),
        1,
        "{listing}"
    );
    assert_eq!(
        listing
            .matches("written: 0\nskipped: 0\nconflict: 1\n")
            .count(),
        1,
        "{listing}"
    );
    let skipped = listing
        .lines()
        .rev()
        .find_map(|line| line.strip_prefix("change: "))
        .unwrap();
    let detail = command(&mut client, &format!("mcat_tag_changes {skipped}")).await;
    assert!(detail.contains("file: records/"), "{detail}");
    assert!(detail.contains("status: conflict\nreason:"), "{detail}");
}

#[tokio::test]
async fn tag_queue_undo_batch_waits_for_admission() {
    let (_temp, server) = two_albums();
    let _worker = server.start_tag_worker().unwrap();
    let original = read_all(&server);
    let (batch, _) = written_batch(&server);
    let mut client = connect(&server);
    greet(&mut client).await;

    server.state.lock().unwrap().scanning = true;
    assert_eq!(
        command(&mut client, &format!("mcat_tag_undo_batch {batch}")).await,
        "batch: 2\noperations: 2\nOK\n"
    );
    assert_eq!(
        command(&mut client, "mcat_tag_undo_batch 1").await,
        "ACK [56@0] {mcat_tag_undo_batch} a tag batch undo is already running\n"
    );
    // The worker must leave the albums alone until the undo is over.
    {
        let mut state = server.state.lock().unwrap();
        let albums = state.library.tag_albums().unwrap();
        state
            .library
            .create_tag_batch("Later", &albums, true)
            .unwrap();
    }
    server.tag_queue.wake();
    sleep(Duration::from_millis(100)).await;
    let jobs = command(&mut client, "mcat_tag_jobs").await;
    assert!(
        jobs.contains("label: Undo of batch 1\nundo_remaining: 2\n"),
        "{jobs}"
    );
    assert!(
        jobs.contains("batch: 3\nstatus: active\nqueued: 2\nrunning: 0\n"),
        "{jobs}"
    );
    assert_ne!(read_all(&server), original);

    server.state.lock().unwrap().scanning = false;
    server.tag_queue.wake();
    undo_finished(&mut client).await;
    assert_eq!(read_all(&server), original);
}

#[tokio::test]
async fn tag_queue_undo_batch_resumes_by_running_again_after_a_restart() {
    let (_temp, server) = two_albums();
    let original = read_all(&server);
    let (batch, _) = written_batch(&server);
    let worker = server.start_tag_worker().unwrap();
    let mut client = connect(&server);
    greet(&mut client).await;

    let held = hold_transitions(&server).await;
    command(&mut client, &format!("mcat_tag_undo_batch {batch}")).await;
    timeout(Duration::from_secs(30), async {
        while !command(&mut client, "mcat_tag_jobs 2")
            .await
            .contains("state: running")
        {
            sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
    drop(worker);
    held.send(()).unwrap();
    timeout(Duration::from_secs(30), async {
        while server.tag_queue.undo_progress().is_some() {
            sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
    let (db, music) = (server.db_path.clone(), server.music_dir.clone());
    drop(client);
    drop(server);

    // The first operation finished and the second never started.
    let server = fixture_server(Library::open(&db, &music).unwrap(), db, music, None);
    let partial = read_all(&server);
    assert_ne!(partial, original);
    assert_ne!(partial[0], original[0]);
    assert_eq!(partial[1], original[1]);
    assert!(
        !server
            .state
            .lock()
            .unwrap()
            .library
            .has_running_retags()
            .unwrap()
    );
    let mut client = connect(&server);
    greet(&mut client).await;
    assert_eq!(
        command(&mut client, &format!("mcat_tag_undo_batch {batch}")).await,
        "batch: 3\noperations: 1\nOK\n"
    );
    undo_finished(&mut client).await;
    assert_eq!(read_all(&server), original);
}

/// Serves the stub's metadata but a fixed cover, because the stub only speaks UTF-8.
struct Covers {
    client: musicbrainz::Client,
    cover: Option<Vec<u8>>,
    fail: bool,
}

impl crate::metadata::Backend for Covers {
    fn search(
        &self,
        artist: &str,
        album: &str,
        various_artists: bool,
        priority: Priority,
        cancel: &AtomicBool,
    ) -> std::result::Result<Vec<crate::metadata::ReleaseHit>, MetadataError> {
        self.client
            .search(artist, album, various_artists, priority, cancel)
    }

    fn release(
        &self,
        id: &str,
        priority: Priority,
        cancel: &AtomicBool,
    ) -> std::result::Result<Release, MetadataError> {
        self.client.release(id, priority, cancel)
    }

    fn editions(
        &self,
        id: &str,
        priority: Priority,
        cancel: &AtomicBool,
    ) -> std::result::Result<Vec<crate::metadata::ReleaseHit>, MetadataError> {
        self.client.editions(id, priority, cancel)
    }

    fn front_cover(
        &self,
        _release_id: &str,
        _group_id: &str,
        _priority: Priority,
        _cancel: &AtomicBool,
    ) -> std::result::Result<Option<Vec<u8>>, MetadataError> {
        if self.fail {
            return Err(MetadataError::Network("connection failed"));
        }
        Ok(self.cover.clone())
    }
}

fn with_covers(server: &Server, stub: &Stub, cover: Option<&[u8]>, fail: bool) -> Arc<Server> {
    create_server(
        Library::open(&server.db_path, &server.music_dir).unwrap(),
        ServerPaths {
            db_path: server.db_path.clone(),
            music_dir: server.music_dir.clone(),
            playlist_dir: server.db_path.with_file_name("playlists"),
            config_path: None,
            metadata: Box::new(Covers {
                client: stub.client(),
                cover: cover.map(<[u8]>::to_vec),
                fail,
            }),
        },
        None,
        OutputConfig::Null.into(),
        None,
    )
    .unwrap()
}

/// The cover is fetched after the job is settled, so wait for the worker to let go of it.
async fn worker_idle(server: &Server) {
    while !server.tag_queue.is_idle() {
        sleep(Duration::from_millis(2)).await;
    }
}

const JPEG: &[u8] = b"\xff\xd8\xff\xe0 jpeg";

#[tokio::test]
async fn tag_queue_downloads_a_missing_cover_for_written_and_unchanged_albums() {
    for unchanged in [false, true] {
        let stub = Stub::with_bodies(good_replies().into());
        let (_temp, server) = if unchanged {
            tagged_album(&stub).await
        } else {
            album(&stub)
        };
        let server = with_covers(&server, &stub, Some(JPEG), false);
        let batch = enqueue(&server);
        let _worker = server.start_tag_worker().unwrap();
        let expect = if unchanged {
            TagJobStatus::Unchanged
        } else {
            TagJobStatus::Written
        };
        job(&server, batch, expect).await;
        worker_idle(&server).await;
        let folder = server.music_dir.join("records");
        assert_eq!(fs::read(folder.join("cover.jpg")).unwrap(), JPEG);
        assert!(!folder.join(".cover.jpg.tmp").exists());
    }
}

#[tokio::test]
async fn tag_queue_records_cover_before_publishing() {
    let stub = Stub::with_bodies(good_replies().into());
    let (_temp, server) = album(&stub);
    let server = with_covers(&server, &stub, Some(JPEG), false);
    let db = rusqlite::Connection::open(&server.db_path).unwrap();
    db.execute_batch(
        "CREATE TRIGGER reject_cover_record BEFORE UPDATE OF cover_path ON tag_jobs
         WHEN NEW.cover_path IS NOT NULL
         BEGIN SELECT RAISE(ABORT, 'cover record rejected'); END;",
    )
    .unwrap();
    let batch = enqueue(&server);
    let _worker = server.start_tag_worker().unwrap();
    job(&server, batch, TagJobStatus::Written).await;
    worker_idle(&server).await;
    let folder = server.music_dir.join("records");
    assert!(!folder.join("cover.jpg").exists());
    assert!(fs::read_dir(folder).unwrap().all(|entry| {
        !entry
            .unwrap()
            .file_name()
            .to_string_lossy()
            .ends_with(".tmp")
    }));
}

#[tokio::test]
async fn tag_queue_clears_cover_record_when_publication_is_blocked() {
    let stub = Stub::with_bodies(good_replies().into());
    let (_temp, server) = album(&stub);
    let cover = server.music_dir.join("records/cover.jpg");
    // A directory is not a cover for has_cover, yet hard_link cannot replace it.
    fs::create_dir(&cover).unwrap();
    let server = with_covers(&server, &stub, Some(JPEG), false);
    let batch = enqueue(&server);
    let _worker = server.start_tag_worker().unwrap();
    job(&server, batch, TagJobStatus::Written).await;
    worker_idle(&server).await;
    assert!(cover.is_dir());
    let library = Library::open(&server.db_path, &server.music_dir).unwrap();
    assert!(library.tag_batch_covers(batch, false).unwrap().is_empty());
    assert!(library.tag_batch_covers(batch, true).unwrap().is_empty());
}

#[tokio::test]
async fn tag_queue_keeps_existing_covers_and_ignores_bad_or_failed_downloads() {
    // (existing file, downloaded bytes, download fails, expected files)
    let png: &[u8] = b"\x89PNG\r\n\x1a\n png";
    for (existing, cover, fail, expected) in [
        (Some("cover.jpg"), Some(JPEG), false, vec!["cover.jpg"]),
        (Some("folder.jpg"), Some(JPEG), false, vec!["folder.jpg"]),
        (None, Some(b"<html>".as_slice()), false, vec![]),
        (None, None, true, vec![]),
        (None, None, false, vec![]),
        (None, Some(png), false, vec!["cover.png"]),
    ] {
        let stub = Stub::with_bodies(good_replies().into());
        let (_temp, server) = album(&stub);
        let folder = server.music_dir.join("records");
        if let Some(name) = existing {
            fs::write(folder.join(name), b"mine").unwrap();
        }
        let server = with_covers(&server, &stub, cover, fail);
        let batch = enqueue(&server);
        let _worker = server.start_tag_worker().unwrap();
        job(&server, batch, TagJobStatus::Written).await;
        worker_idle(&server).await;
        let mut files: Vec<_> = fs::read_dir(&folder)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .filter(|name| {
                name.ends_with(".jpg") || name.ends_with(".png") || name.ends_with(".tmp")
            })
            .collect();
        files.sort();
        assert_eq!(files, expected, "{existing:?} {fail}");
        if existing.is_some() {
            assert_eq!(fs::read(folder.join(existing.unwrap())).unwrap(), b"mine");
        }
    }
}

/// Undoes `batch` with a trash that only deletes, and returns what it was asked to trash.
async fn undo_trashing(server: &Arc<Server>, batch: i64) -> Vec<PathBuf> {
    let trashed = Arc::new(std::sync::Mutex::new(Vec::new()));
    let record = Arc::clone(&trashed);
    server
        .undo_tag_batch(&batch.to_string(), &mut Vec::new(), move |path| {
            record.lock().unwrap().push(path.to_owned());
            fs::remove_file(path)
        })
        .await
        .unwrap();
    timeout(Duration::from_secs(30), async {
        while server.tag_queue.undo_progress().is_some() {
            sleep(Duration::from_millis(2)).await;
        }
    })
    .await
    .unwrap();
    trashed.lock().unwrap().clone()
}

async fn cover_batch(
    unchanged: bool,
) -> (
    tempfile::TempDir,
    Arc<Server>,
    i64,
    crate::mpd::tag_queue::Worker,
) {
    let stub = Stub::with_bodies(good_replies().into());
    let (temp, server) = if unchanged {
        tagged_album(&stub).await
    } else {
        album(&stub)
    };
    let server = with_covers(&server, &stub, Some(JPEG), false);
    let batch = enqueue(&server);
    let worker = server.start_tag_worker().unwrap();
    let expect = if unchanged {
        TagJobStatus::Unchanged
    } else {
        TagJobStatus::Written
    };
    job(&server, batch, expect).await;
    worker_idle(&server).await;
    (temp, server, batch, worker)
}

#[tokio::test]
async fn tag_queue_undo_batch_trashes_the_covers_it_downloaded() {
    // Unchanged albums leave nothing in the journal, so only their covers are undone.
    for unchanged in [false, true] {
        let (_temp, server, batch, _worker) = cover_batch(unchanged).await;
        let cover = server.music_dir.join("records/cover.jpg");
        assert_eq!(
            Library::open(&server.db_path, &server.music_dir)
                .unwrap()
                .tag_batch_covers(batch, false)
                .unwrap(),
            ["records/cover.jpg"]
        );
        assert_eq!(
            undo_trashing(&server, batch).await,
            std::slice::from_ref(&cover)
        );
        assert!(!cover.exists());
        assert!(
            server
                .undo_tag_batch(&batch.to_string(), &mut Vec::new(), |_| panic!(
                    "trashed twice"
                ))
                .await
                .is_err()
        );
    }
}

#[tokio::test]
async fn tag_queue_undo_batch_keeps_a_cover_changed_after_the_download() {
    let (_temp, server, batch, _worker) = cover_batch(true).await;
    let cover = server.music_dir.join("records/cover.jpg");
    fs::write(&cover, b"mine").unwrap();
    assert!(undo_trashing(&server, batch).await.is_empty());
    assert_eq!(fs::read(&cover).unwrap(), b"mine");
    let mut out = Vec::new();
    server
        .list_tag_jobs(&[batch.to_string()], &mut out)
        .unwrap();
    assert!(
        String::from_utf8(out)
            .unwrap()
            .contains("cover_kept: records/cover.jpg\n")
    );
}

#[cfg(unix)]
#[tokio::test]
async fn tag_queue_undo_batch_keeps_a_cover_behind_a_symlinked_album_directory() {
    let (_temp, server, batch, _worker) = cover_batch(true).await;
    let folder = server.music_dir.join("records");
    let moved = server.music_dir.join("moved");
    fs::rename(&folder, &moved).unwrap();
    std::os::unix::fs::symlink(&moved, &folder).unwrap();
    assert!(undo_trashing(&server, batch).await.is_empty());
    assert!(moved.join("cover.jpg").exists());
}

#[tokio::test]
async fn tag_queue_undo_batch_ignores_a_cover_that_is_already_gone() {
    let (_temp, server, batch, _worker) = cover_batch(true).await;
    fs::remove_file(server.music_dir.join("records/cover.jpg")).unwrap();
    assert!(undo_trashing(&server, batch).await.is_empty());
    let library = Library::open(&server.db_path, &server.music_dir).unwrap();
    assert!(library.tag_batch_covers(batch, false).unwrap().is_empty());
    assert!(library.tag_batch_covers(batch, true).unwrap().is_empty());
}
