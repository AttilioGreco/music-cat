use std::{fs, path::Path, sync::Barrier, thread};

use super::{TagAlbum, TagBatchStatus::*, TagJobStatus::*};
use crate::{
    Library,
    retag::{Field, Values, read_values},
};
use rusqlite::{Connection, params};

fn open(path: &Path) -> Library {
    Library::open(&path.join("library.db"), path).unwrap()
}

fn album(name: &str) -> TagAlbum {
    TagAlbum {
        directory: format!("records/{name}"),
        artist: "Artist".into(),
        album: name.into(),
    }
}

#[test]
fn tag_queue_migrates_existing_journal() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path();
    {
        let conn = Connection::open(path.join("library.db")).unwrap();
        conn.execute_batch(
            "CREATE TABLE tracks (
                id INTEGER PRIMARY KEY, path TEXT NOT NULL UNIQUE, mtime INTEGER NOT NULL,
                title TEXT, artist TEXT, album TEXT, album_artist TEXT, genre TEXT, date TEXT,
                track_no INTEGER, disc_no INTEGER, duration_ms INTEGER NOT NULL
            );
            CREATE TABLE retag_operations (
                id INTEGER PRIMARY KEY AUTOINCREMENT, created_at INTEGER NOT NULL,
                status TEXT NOT NULL CHECK(status IN ('running', 'done')),
                release_mbid TEXT NOT NULL, label TEXT NOT NULL,
                undo_of INTEGER REFERENCES retag_operations(id)
            );
            CREATE TABLE retag_files (
                operation_id INTEGER NOT NULL REFERENCES retag_operations(id),
                path TEXT NOT NULL, original_tags TEXT, new_tags TEXT NOT NULL, hash_before BLOB,
                hash_after BLOB,
                status TEXT NOT NULL CHECK(status IN ('pending', 'written', 'skipped', 'conflict')),
                reason TEXT, PRIMARY KEY(operation_id, path)
            );
            INSERT INTO retag_operations VALUES (7, 42, 'done', 'release-id', 'Existing', NULL);
            INSERT INTO retag_files VALUES
                (7, 'song.flac', '{}', '{}', zeroblob(32), zeroblob(32), 'written', NULL);",
        )
        .unwrap();
    }
    for _ in 0..2 {
        let db = open(path);
        let change = db.retag_change(7).unwrap().unwrap();
        assert_eq!(change.label, "Existing");
        assert_eq!(change.created_at, 42);
        assert!(change.can_undo);
        let file = db.retag_files(7).unwrap().pop().unwrap();
        assert_eq!(file.path, "song.flac");
        assert_eq!(file.hash_after, Some([0; 32]));
        let batch: Option<i64> = db
            .conn
            .query_row(
                "SELECT batch_id FROM retag_operations WHERE id = 7",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(batch, None);
    }
    let mut db = open(path);
    let batch = db
        .create_tag_batch("New", &[album("First")], false)
        .unwrap()
        .0
        .unwrap()
        .0;
    assert!(db.tag_batch_operations(batch).unwrap().is_empty());
    assert_eq!(db.undo_retag(7).unwrap(), 8);
}

#[test]
fn tag_queue_claims_in_order_across_connections() {
    let dir = tempfile::tempdir().unwrap();
    let mut first = open(dir.path());
    let mut second = open(dir.path());
    let early = first
        .create_tag_batch("Early", &[album("B"), album("A")], false)
        .unwrap()
        .0
        .unwrap()
        .0;
    let late = second
        .create_tag_batch("Late", &[album("C")], false)
        .unwrap()
        .0
        .unwrap()
        .0;

    let barrier = Barrier::new(2);
    let [one, two] = thread::scope(|scope| {
        let one = scope.spawn(|| {
            barrier.wait();
            first.claim_tag_job().unwrap()
        });
        let two = scope.spawn(|| {
            barrier.wait();
            second.claim_tag_job().unwrap()
        });
        [one.join().unwrap(), two.join().unwrap()]
    });
    let job = match (one, two) {
        (Some(job), None) | (None, Some(job)) => job,
        claims => panic!("expected exactly one claim, got {claims:?}"),
    };
    assert_eq!(
        (job.batch_id, job.position, job.album),
        (early, 0, album("B"))
    );
    second.requeue_tag_job(job.id).unwrap();
    let claimed = first.claim_tag_job().unwrap().unwrap();
    assert_eq!(claimed.id, job.id);
    assert_eq!(claimed.position, 0);

    first.stop_tag_batch(early).unwrap();
    assert!(first.stop_tag_batch(early).is_err());
    assert!(second.claim_tag_job().unwrap().is_none());
    second
        .finish_tag_job(job.id, Unchanged, None, None)
        .unwrap();

    let job = second.claim_tag_job().unwrap().unwrap();
    assert_eq!(job.batch_id, late);
    first
        .finish_tag_job(job.id, Skipped, Some("playing"), None)
        .unwrap();
    assert!(second.claim_tag_job().unwrap().is_none());
    drop(first);
    let mut first = open(dir.path());
    assert_eq!(
        first.tag_batch_summary(early).unwrap().unwrap().status,
        Stopped
    );
    first.resume_tag_batch(early).unwrap();
    assert!(first.resume_tag_batch(early).is_err());

    let job = second.claim_tag_job().unwrap().unwrap();
    assert_eq!(
        (job.batch_id, job.position, job.album),
        (early, 1, album("A"))
    );
    let summary = first.tag_batch_summary(early).unwrap().unwrap();
    assert_eq!(
        (summary.queued, summary.running, summary.unchanged),
        (0, 1, 1)
    );
    assert_eq!(summary.current_album, Some(album("A")));
    first.finish_tag_job(job.id, Unchanged, None, None).unwrap();
    assert_eq!(
        second.tag_batch_summary(early).unwrap().unwrap().status,
        Done
    );
    assert!(second.claim_tag_job().unwrap().is_none());
}

#[test]
fn tag_queue_filters_duplicates_and_retries_with_counts() {
    let dir = tempfile::tempdir().unwrap();
    let mut db = open(dir.path());
    assert!(db.create_tag_batch("Empty", &[], false).is_err());
    let a = album("A");
    let b = album("B");
    let batch = db
        .create_tag_batch("Selection", &[a.clone(), a.clone(), b.clone()], false)
        .unwrap()
        .0
        .unwrap()
        .0;
    let selected = db.tag_jobs(batch, Queued, 1, 1).unwrap().pop().unwrap();
    assert_eq!(selected.album, b);
    assert_eq!(selected.position, 1);
    assert!(db.tag_jobs(batch, Queued, 2, 2).unwrap().is_empty());

    assert!(db.finish_tag_job(selected.id, Skipped, None, None).is_err());
    assert!(db.requeue_tag_job(selected.id).is_err());
    assert!(db.retry_tag_job(selected.id).is_err());
    let job = db.claim_tag_job().unwrap().unwrap();
    db.stop_tag_batch(batch).unwrap();
    let mut db = open(dir.path());
    assert_eq!(
        db.create_tag_batch("Duplicates", &[a.clone(), b.clone()], false)
            .unwrap(),
        (None, 0)
    );
    assert!(db.tag_batch_summary(batch + 1).unwrap().is_none());

    assert!(db.finish_tag_job(job.id, Running, None, None).is_err());
    assert!(db.finish_tag_job(job.id, Written, None, None).is_err());
    assert!(db.finish_tag_job(job.id, Review, None, Some(99)).is_err());
    db.finish_tag_job(job.id, Review, Some("two releases are close"), None)
        .unwrap();
    assert!(db.finish_tag_job(job.id, Failed, None, None).is_err());
    db.resume_tag_batch(batch).unwrap();
    let next = db.claim_tag_job().unwrap().unwrap();
    assert_eq!(next.id, selected.id);
    db.finish_tag_job(next.id, Failed, Some("file error"), None)
        .unwrap();
    let summary = db.tag_batch_summary(batch).unwrap().unwrap();
    assert_eq!(summary.label, "Selection");
    assert_eq!(summary.status, Done);
    assert_eq!(
        (
            summary.queued,
            summary.running,
            summary.written,
            summary.unchanged
        ),
        (0, 0, 0, 0)
    );
    assert_eq!((summary.review, summary.failed, summary.skipped), (1, 1, 0));
    assert_eq!(summary.current_album, None);
    assert_eq!(
        db.tag_jobs(batch, Review, 1, 0).unwrap()[0]
            .reason
            .as_deref(),
        Some("two releases are close")
    );
    assert_eq!(
        db.tag_jobs(batch, Failed, 1, 0).unwrap()[0]
            .reason
            .as_deref(),
        Some("file error")
    );
    assert!(db.stop_tag_batch(batch).is_err());
    assert!(db.resume_tag_batch(batch).is_err());

    let later = db
        .create_tag_batch("Later", &[a, album("C")], false)
        .unwrap()
        .0
        .unwrap()
        .0;
    assert!(db.retry_tag_job(job.id).is_err());
    assert_eq!(db.tag_batch_summary(batch).unwrap().unwrap().status, Done);
    db.retry_tag_job(next.id).unwrap();
    assert_eq!(db.tag_batch_summary(batch).unwrap().unwrap().status, Active);
    let retried = db.claim_tag_job().unwrap().unwrap();
    assert_eq!(
        (retried.id, retried.position, retried.reason),
        (next.id, 1, None)
    );
    db.finish_tag_job(retried.id, Skipped, None, None).unwrap();
    assert!(db.retry_tag_job(retried.id).is_err());

    let newer = db.claim_tag_job().unwrap().unwrap();
    assert_eq!(newer.batch_id, later);
    db.finish_tag_job(newer.id, Unchanged, None, None).unwrap();
    db.retry_tag_job(job.id).unwrap();
    assert_eq!(db.claim_tag_job().unwrap().unwrap().id, job.id);
}

#[test]
fn tag_queue_recovers_at_journal_boundaries() {
    for boundary in ["claim", "create", "partial", "write", "complete"] {
        let dir = tempfile::tempdir().unwrap();
        let music = dir.path();
        let key = album("Record");
        fs::create_dir_all(music.join(&key.directory)).unwrap();
        let path = format!("{}/song.flac", key.directory);
        fs::write(
            music.join(&path),
            include_bytes!("../../tests/data/fixture.flac"),
        )
        .unwrap();
        let mut db = open(music);
        let batch = db
            .create_tag_batch(boundary, &[key], false)
            .unwrap()
            .0
            .unwrap()
            .0;
        let job = db.claim_tag_job().unwrap().unwrap();
        let updates: Values = [(Field::Title, vec!["New title".to_owned()])].into();
        let mut edits = vec![(path.clone(), updates.clone())];
        if boundary == "partial" {
            let second = format!("{}/second.flac", job.album.directory);
            fs::copy(music.join(&path), music.join(&second)).unwrap();
            edits.push((second, updates.clone()));
        }
        let op = if boundary == "claim" {
            None
        } else {
            let op = db
                .create_tag_job_retag(job.id, "release", "Record", &edits)
                .unwrap();
            assert!(
                db.create_tag_job_retag(job.id, "release", "Record", &edits)
                    .is_err()
            );
            assert!(db.requeue_tag_job(job.id).is_err());
            assert!(db.finish_tag_job(job.id, Failed, None, Some(op)).is_err());
            if matches!(boundary, "partial" | "write" | "complete") {
                let staged = db.stage_retag(op, &path, None).unwrap().unwrap();
                db.commit_retag(staged).unwrap();
            }
            if boundary == "complete" {
                db.finish_retag(op).unwrap();
            }
            Some(op)
        };
        drop(db);

        let mut db = open(music);
        assert!(db.claim_tag_job().unwrap().is_none());
        db.recover_tag_jobs().unwrap();
        db.recover_tag_jobs().unwrap();
        let summary = db.tag_batch_summary(batch).unwrap().unwrap();
        assert_eq!(summary.running, 0);
        if matches!(boundary, "partial" | "write" | "complete") {
            assert_eq!(summary.status, Done);
            assert_eq!(summary.written, 1);
            let written = db.tag_jobs(batch, Written, 1, 0).unwrap().pop().unwrap();
            assert_eq!(written.operation_id, op);
            assert_eq!(written.reason.is_some(), boundary == "partial");
            assert_eq!(
                read_values(&music.join(&path)).unwrap()[&Field::Title],
                updates[&Field::Title]
            );
            assert!(db.claim_tag_job().unwrap().is_none());
            assert!(db.retag_change(op.unwrap()).unwrap().unwrap().can_undo);
            assert_eq!(db.tag_batch_operations(batch).unwrap(), vec![op.unwrap()]);
        } else {
            assert_eq!(summary.status, Active);
            let recovered = db.claim_tag_job().unwrap().unwrap();
            assert_eq!(
                (recovered.id, recovered.position, recovered.operation_id),
                (job.id, 0, None)
            );
            let next = db
                .create_tag_job_retag(job.id, "release", "Record", &edits)
                .unwrap();
            let staged = db.stage_retag(next, &path, None).unwrap().unwrap();
            db.commit_retag(staged).unwrap();
            db.finish_retag(next).unwrap();
            assert!(db.finish_tag_job(job.id, Unchanged, None, None).is_err());
            db.finish_tag_job(job.id, Written, None, Some(next))
                .unwrap();
            assert_eq!(
                db.tag_batch_operations(batch).unwrap(),
                [Some(next), op].into_iter().flatten().collect::<Vec<_>>()
            );
        }
    }
}

#[test]
fn tag_queue_uses_fix_tags_album_keys() {
    let dir = tempfile::tempdir().unwrap();
    let db = open(dir.path());
    for (path, artist, album_artist, title) in [
        (
            "records/Record/CD 1/one.flac",
            "Singer 1",
            Some(" Artist "),
            "Record",
        ),
        (
            "records/Record/DiSc2/two.flac",
            "Singer 2",
            Some("Artist"),
            "Record",
        ),
        (
            "records/Record/three.flac",
            " Artist ",
            Some(" "),
            " Record ",
        ),
        ("records/Record/four.flac", "Other Artist", None, "Record"),
        ("records/Record/five.flac", "Artist", None, "Other Record"),
        ("copy/one.flac", "Artist", None, "Record"),
        ("records/Record/untitled.flac", "Artist", None, " "),
        ("root.flac", "Artist", None, "Record"),
    ] {
        db.conn
            .execute(
                "INSERT INTO tracks (path, mtime, artist, album_artist, album, duration_ms)
             VALUES (?1, 0, ?2, ?3, ?4, 0)",
                params![path, artist, album_artist, title],
            )
            .unwrap();
    }
    assert_eq!(
        db.tag_albums().unwrap(),
        vec![
            TagAlbum {
                directory: "copy".into(),
                ..album("Record")
            },
            TagAlbum {
                album: "Other Record".into(),
                ..album("Record")
            },
            album("Record"),
            TagAlbum {
                artist: "Other Artist".into(),
                ..album("Record")
            },
        ]
    );
    assert_eq!(db.single_album_tracks("copy").unwrap().unwrap().len(), 1);
    assert!(db.single_album_tracks("records/Record").unwrap().is_none());
    assert!(db.single_album_tracks("missing").unwrap().is_none());
}

fn album_with_songs(music: &Path, names: &[&str]) -> (TagAlbum, Vec<(String, Values)>) {
    let key = album("Record");
    fs::create_dir_all(music.join(&key.directory)).unwrap();
    let updates: Values = [(Field::Title, vec!["New title".to_owned()])].into();
    let edits = names
        .iter()
        .map(|name| {
            let path = format!("{}/{name}", key.directory);
            fs::write(
                music.join(&path),
                include_bytes!("../../tests/data/fixture.flac"),
            )
            .unwrap();
            (path, updates.clone())
        })
        .collect();
    (key, edits)
}

#[test]
fn tag_queue_recovers_an_all_skipped_operation_as_failed() {
    let dir = tempfile::tempdir().unwrap();
    let (key, edits) = album_with_songs(dir.path(), &["song.flac"]);
    let mut db = open(dir.path());
    let (batch, queued) = db
        .create_tag_batch("Skipped", &[key], false)
        .unwrap()
        .0
        .unwrap();
    assert_eq!(queued, 1);
    let job = db.claim_tag_job().unwrap().unwrap();
    let op = db
        .create_tag_job_retag(job.id, "release", "Record", &edits)
        .unwrap();
    db.skip_unstaged_retag(op, &edits[0].0, "in use").unwrap();
    db.finish_retag(op).unwrap();
    drop(db);

    let mut db = open(dir.path());
    db.recover_tag_jobs().unwrap();
    assert!(db.claim_tag_job().unwrap().is_none());
    let failed = db.tag_jobs(batch, Failed, 1, 0).unwrap().pop().unwrap();
    assert_eq!(failed.reason.as_deref(), Some("some files were in use"));
    assert_eq!(failed.operation_id, Some(op));
}

#[test]
fn tag_queue_classifies_a_failed_write_from_its_journal() {
    let dir = tempfile::tempdir().unwrap();
    let (key, edits) = album_with_songs(dir.path(), &["one.flac", "two.flac"]);
    let mut db = open(dir.path());
    db.create_tag_batch("Partial", &[key], false)
        .unwrap()
        .0
        .unwrap();
    let job = db.claim_tag_job().unwrap().unwrap();
    let op = db
        .create_tag_job_retag(job.id, "release", "Record", &edits)
        .unwrap();
    let staged = db.stage_retag(op, &edits[0].0, None).unwrap().unwrap();
    db.commit_retag(staged).unwrap();

    let (status, reason) = db.recover_tag_job_outcome(op, "database error").unwrap();
    assert_eq!(status, Written);
    assert!(reason.unwrap().contains("only some files"));
    db.finish_tag_job(job.id, status, None, Some(op)).unwrap();
}

#[test]
fn tag_queue_does_not_recover_past_an_unresolved_interactive_change() {
    let dir = tempfile::tempdir().unwrap();
    let music = dir.path().join("music");
    let (key, edits) = album_with_songs(&music, &["song.flac"]);
    let database = dir.path().join("library.db");
    let mut db = Library::open(&database, &music).unwrap();
    db.create_tag_batch("Queued", &[key], false)
        .unwrap()
        .0
        .unwrap();
    db.create_retag("release", "Interactive", &edits).unwrap();

    let away = dir.path().join("away");
    fs::rename(&music, &away).unwrap();
    assert!(db.recover_tag_jobs().is_err());
    fs::rename(&away, &music).unwrap();
    db.recover_tag_jobs().unwrap();
    assert!(db.claim_tag_job().unwrap().is_some());
}

fn write_job(db: &mut Library, key: TagAlbum, edits: &[(String, Values)]) -> (i64, i64) {
    let (batch, _) = db
        .create_tag_batch("Fix", &[key], false)
        .unwrap()
        .0
        .unwrap();
    let job = db.claim_tag_job().unwrap().unwrap();
    let op = db
        .create_tag_job_retag(job.id, "release", "Record", edits)
        .unwrap();
    for (path, _) in edits {
        let staged = db.stage_retag(op, path, None).unwrap().unwrap();
        db.commit_retag(staged).unwrap();
    }
    db.finish_retag(op).unwrap();
    db.finish_tag_job(job.id, Written, None, Some(op)).unwrap();
    (batch, op)
}

#[test]
fn tag_queue_undoes_a_batch_in_a_new_batch_and_skips_what_is_done() {
    let dir = tempfile::tempdir().unwrap();
    let (key, edits) = album_with_songs(dir.path(), &["song.flac"]);
    let path = dir.path().join(&edits[0].0);
    let original = read_values(&path).unwrap();
    let mut db = open(dir.path());
    let (batch, op) = write_job(&mut db, key, &edits);
    let (active, _) = db
        .create_tag_batch("Waiting", &[album("Other")], false)
        .unwrap()
        .0
        .unwrap();
    for refused in [active, batch + 100] {
        assert!(matches!(
            db.create_undo_batch(refused),
            Err(crate::Error::TagQueue(_))
        ));
    }

    let (undo, operations) = db.create_undo_batch(batch).unwrap();
    assert_eq!(operations, [op]);
    let summary = db.tag_batch_summary(undo).unwrap().unwrap();
    assert_eq!(summary.label, format!("Undo of batch {batch}"));
    assert_eq!(summary.status, Done);
    assert_eq!(summary.queued + summary.running + summary.written, 0);
    let undone = db.undo_batch_operation(op, undo).unwrap().unwrap();
    assert_eq!(db.tag_batch_operations(undo).unwrap(), [undone]);
    assert_eq!(db.retag_change(undone).unwrap().unwrap().undo_of, Some(op));
    let staged = db.stage_retag(undone, &edits[0].0, None).unwrap().unwrap();
    db.commit_retag(staged).unwrap();
    db.finish_retag(undone).unwrap();
    assert_eq!(
        read_values(&path).unwrap()[&Field::Title],
        original[&Field::Title]
    );

    assert!(matches!(
        db.create_undo_batch(batch),
        Err(crate::Error::Retag(reason)) if reason == "nothing to undo"
    ));
    assert_eq!(db.undo_batch_operation(op, undo).unwrap(), None);
    assert_eq!(db.create_undo_batch(undo).unwrap().1, [undone]);
}

#[test]
fn tag_queue_skips_albums_already_fixed_unless_forced() {
    let dir = tempfile::tempdir().unwrap();
    let (key, edits) = album_with_songs(dir.path(), &["song.flac"]);
    let mut db = open(dir.path());
    let (_, op) = write_job(&mut db, key.clone(), &edits);

    let unchanged = album("Unchanged");
    let review = album("Review");
    let failed = album("Failed");
    db.create_tag_batch(
        "Outcomes",
        &[unchanged.clone(), review.clone(), failed.clone()],
        false,
    )
    .unwrap();
    for status in [Unchanged, Review, Failed] {
        let job = db.claim_tag_job().unwrap().unwrap();
        db.finish_tag_job(job.id, status, Some("reason"), None)
            .unwrap();
    }

    let all = [
        key.clone(),
        unchanged.clone(),
        review.clone(),
        failed.clone(),
    ];
    let (queued, done) = db.create_tag_batch("Again", &all, false).unwrap();
    assert_eq!((queued.unwrap().1, done), (2, 2));
    assert_eq!(
        db.create_tag_batch("Same", &[key.clone(), unchanged.clone()], false)
            .unwrap(),
        (None, 2)
    );

    db.undo_retag(op).unwrap();
    let (queued, done) = db
        .create_tag_batch("Undone", &[key, unchanged], false)
        .unwrap();
    assert_eq!((queued.unwrap().1, done), (1, 1));

    // Only the unchanged album is neither pending nor forced yet.
    let (queued, done) = db.create_tag_batch("Forced", &all, true).unwrap();
    assert_eq!((queued.unwrap().1, done), (1, 0));
}

#[test]
fn tag_queue_follows_a_renamed_album_when_skipping_fixed_ones() {
    let dir = tempfile::tempdir().unwrap();
    let (key, mut edits) = album_with_songs(dir.path(), &["song.flac"]);
    edits[0].1.insert(Field::Album, vec!["Renamed".to_owned()]);
    let mut db = open(dir.path());
    db.create_tag_batch("Fix", std::slice::from_ref(&key), false)
        .unwrap();
    let job = db.claim_tag_job().unwrap().unwrap();
    let op = db
        .create_tag_job_retag(job.id, "release", "Record", &edits)
        .unwrap();
    let staged = db.stage_retag(op, &edits[0].0, None).unwrap().unwrap();
    db.commit_retag(staged).unwrap();
    db.finish_retag(op).unwrap();
    db.refresh_retagged_tracks(Some(op)).unwrap();
    db.finish_tag_job(job.id, Written, None, Some(op)).unwrap();

    let renamed = db.tag_albums().unwrap();
    assert_eq!(renamed.len(), 1);
    assert_eq!(renamed[0].album, "Renamed");
    assert_eq!(
        db.create_tag_batch("Again", &renamed, false).unwrap(),
        (None, 1)
    );
}

fn job_cover_columns(db: &Library) -> i64 {
    db.conn
        .query_row(
            "SELECT count(*) FROM pragma_table_info('tag_jobs') WHERE name LIKE 'cover_%'",
            [],
            |row| row.get(0),
        )
        .unwrap()
}

#[test]
fn tag_queue_adds_cover_columns_to_an_existing_queue() {
    let dir = tempfile::tempdir().unwrap();
    let db = open(dir.path());
    assert_eq!(job_cover_columns(&db), 3);
    db.conn
        .execute_batch("ALTER TABLE tag_jobs DROP COLUMN cover_path; ALTER TABLE tag_jobs DROP COLUMN cover_hash; ALTER TABLE tag_jobs DROP COLUMN cover_published;")
        .unwrap();
    drop(db);
    assert_eq!(job_cover_columns(&open(dir.path())), 3);
}

#[test]
fn tag_queue_undo_trashes_unchanged_covers_of_a_batch_without_operations() {
    let dir = tempfile::tempdir().unwrap();
    let mut db = open(dir.path());
    fs::create_dir_all(dir.path().join("records/A")).unwrap();
    fs::create_dir_all(dir.path().join("records/B")).unwrap();
    let albums = [album("A"), album("B")];
    let (batch, _) = db
        .create_tag_batch("Fix", &albums, false)
        .unwrap()
        .0
        .unwrap();
    for name in ["A", "B"] {
        let job = db.claim_tag_job().unwrap().unwrap();
        let path = format!("records/{name}/cover.jpg");
        fs::write(dir.path().join(&path), b"image").unwrap();
        db.record_tag_cover(job.id, &path, b"image").unwrap();
        db.publish_tag_cover(job.id).unwrap();
        db.finish_tag_job(job.id, Unchanged, None, None).unwrap();
    }
    fs::write(dir.path().join("records/B/cover.jpg"), b"edited").unwrap();
    assert_eq!(
        db.tag_batch_covers(batch, false).unwrap(),
        ["records/A/cover.jpg", "records/B/cover.jpg"]
    );

    let (_, operations) = db.create_undo_batch(batch).unwrap();
    assert!(operations.is_empty());
    let trashed = std::cell::RefCell::new(Vec::new());
    let trash = |path: &Path| {
        trashed.borrow_mut().push(path.to_owned());
        Ok(())
    };
    db.trash_tag_covers(batch, &trash).unwrap();
    assert_eq!(*trashed.borrow(), [dir.path().join("records/A/cover.jpg")]);
    assert!(db.tag_batch_covers(batch, false).unwrap().is_empty());
    assert_eq!(
        db.tag_batch_covers(batch, true).unwrap(),
        ["records/B/cover.jpg"]
    );
    assert!(matches!(
        db.create_undo_batch(batch),
        Err(crate::Error::Retag(reason)) if reason == "nothing to undo"
    ));
}

#[test]
fn tag_queue_refuses_to_undo_a_stopped_batch_that_is_still_writing() {
    let dir = tempfile::tempdir().unwrap();
    let mut db = open(dir.path());
    let (batch, _) = db
        .create_tag_batch("Fix", &[album("Record")], false)
        .unwrap()
        .0
        .unwrap();
    db.claim_tag_job().unwrap().unwrap();
    db.stop_tag_batch(batch).unwrap();
    assert!(matches!(
        db.create_undo_batch(batch),
        Err(crate::Error::TagQueue(reason)) if reason.ends_with("is finishing a write")
    ));
}

#[test]
fn tag_queue_retries_a_partial_write_but_not_a_complete_one() {
    let dir = tempfile::tempdir().unwrap();
    let (key, edits) = album_with_songs(dir.path(), &["one.flac"]);
    let mut db = open(dir.path());
    db.create_tag_batch("Fix", std::slice::from_ref(&key), false)
        .unwrap();
    let job = db.claim_tag_job().unwrap().unwrap();
    let op = db
        .create_tag_job_retag(job.id, "release", "Record", &edits)
        .unwrap();
    let staged = db.stage_retag(op, &edits[0].0, None).unwrap().unwrap();
    db.commit_retag(staged).unwrap();
    db.finish_retag(op).unwrap();
    db.finish_tag_job(job.id, Written, Some("some files were in use"), Some(op))
        .unwrap();

    db.retry_tag_job(job.id).unwrap();
    let job = db.claim_tag_job().unwrap().unwrap();
    db.finish_tag_job(job.id, Failed, Some("again"), None)
        .unwrap();

    let (key, edits) = album_with_songs(dir.path(), &["two.flac"]);
    let (batch, _) = write_job(&mut db, key, &edits);
    let job = db.tag_jobs(batch, Written, 1, 0).unwrap().pop().unwrap();
    assert!(db.retry_tag_job(job.id).is_err());
}

#[test]
fn tag_queue_undo_never_trashes_a_pending_cover() {
    let dir = tempfile::tempdir().unwrap();
    let mut db = open(dir.path());
    fs::create_dir_all(dir.path().join("records/A")).unwrap();
    let (batch, _) = db
        .create_tag_batch("Fix", &[album("A")], false)
        .unwrap()
        .0
        .unwrap();
    let job = db.claim_tag_job().unwrap().unwrap();
    fs::write(dir.path().join("records/A/cover.jpg"), b"image").unwrap();
    db.record_tag_cover(job.id, "records/A/cover.jpg", b"image")
        .unwrap();
    db.finish_tag_job(job.id, Unchanged, None, None).unwrap();
    assert!(db.tag_batch_covers(batch, false).unwrap().is_empty());
    assert!(matches!(
        db.create_undo_batch(batch),
        Err(crate::Error::Retag(reason)) if reason == "nothing to undo"
    ));
    let trash = |_: &Path| -> std::io::Result<()> { panic!("pending cover trashed") };
    db.trash_tag_covers(batch, &trash).unwrap();
    assert!(dir.path().join("records/A/cover.jpg").exists());
    assert!(db.tag_batch_covers(batch, true).unwrap().is_empty());
}

#[test]
fn tag_queue_keeps_a_job_running_while_its_files_cannot_be_refreshed() {
    let dir = tempfile::tempdir().unwrap();
    let music = dir.path().join("music");
    let (key, edits) = album_with_songs(&music, &["song.flac"]);
    let mut db = Library::open(&dir.path().join("library.db"), &music).unwrap();
    db.update().unwrap();
    let (batch, _) = db
        .create_tag_batch("Fix", &[key], false)
        .unwrap()
        .0
        .unwrap();
    let job = db.claim_tag_job().unwrap().unwrap();
    let op = db
        .create_tag_job_retag(job.id, "release", "Record", &edits)
        .unwrap();
    let staged = db.stage_retag(op, &edits[0].0, None).unwrap().unwrap();
    db.commit_retag(staged).unwrap();
    db.finish_retag(op).unwrap();

    let away = dir.path().join("away");
    fs::rename(&music, &away).unwrap();
    db.recover_tag_jobs().unwrap();
    assert_eq!(db.tag_jobs(batch, Running, 1, 0).unwrap().len(), 1);
    fs::rename(&away, &music).unwrap();
    db.recover_tag_jobs().unwrap();
    assert_eq!(db.tag_jobs(batch, Written, 1, 0).unwrap().len(), 1);
}
