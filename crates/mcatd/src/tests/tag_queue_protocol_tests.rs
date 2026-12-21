use mcat_core::jobs::{TagAlbum, TagJobStatus};

use super::*;

#[tokio::test]
async fn tag_queue_protocol_batches_and_transitions() {
    let stub = Stub::with_bodies(vec![]);
    let (_temp, server) = fixture(
        &[
            ("one.wav", "Come Together", "Abbey Road", 1),
            ("two.wav", "Something", "Abbey Road", 2),
            ("other.wav", "Other", "Another Album", 1),
        ],
        Some(stub.client()),
    );
    let mut client = connect(&server);
    let mut observer = connect(&server);
    greet(&mut client).await;
    greet(&mut observer).await;
    let queue = r#"mcat_tag_queue records "The Beatles" "Abbey Road""#;
    assert_eq!(
        command(
            &mut client,
            &format!(r#"{queue} records "The Beatles" "Abbey Road""#)
        )
        .await,
        "batch: 1\nqueued: 1\ndone: 0\nOK\n"
    );
    assert_eq!(
        command(&mut observer, "idle mcat_tag").await,
        "changed: mcat_tag\nOK\n"
    );
    assert_eq!(
        command(&mut client, queue).await,
        "ACK [50@0] {mcat_tag_queue} all requested albums are already queued or running\n"
    );
    assert_eq!(
        command(&mut client, "mcat_tag_queue_all").await,
        "batch: 2\nqueued: 1\ndone: 0\nOK\n"
    );
    assert_eq!(
        command(&mut observer, "idle mcat_tag").await,
        "changed: mcat_tag\nOK\n"
    );
    let batches = command(&mut client, "mcat_tag_jobs").await;
    assert_eq!(
        batches,
        concat!(
            "waiting: 0\n",
            "batch: 2\nstatus: active\nqueued: 1\nrunning: 0\nwritten: 0\nunchanged: 0\nreview: 0\nfailed: 0\nskipped: 0\nlabel: All albums\n",
            "batch: 1\nstatus: active\nqueued: 1\nrunning: 0\nwritten: 0\nunchanged: 0\nreview: 0\nfailed: 0\nskipped: 0\nlabel: Selected albums\nOK\n"
        )
    );
    assert_eq!(
        command(&mut client, "mcat_tag_jobs 2 queued").await,
        "job: 2\ndirectory: records\nartist: The Beatles\nalbum: Another Album\nOK\n"
    );
    for (action, status) in [("stop", "stopped"), ("resume", "active")] {
        let line = format!("mcat_tag_jobs_{action} 1");
        assert_eq!(command(&mut client, &line).await, "OK\n");
        assert_eq!(
            command(&mut observer, "idle mcat_tag").await,
            "changed: mcat_tag\nOK\n"
        );
        assert!(
            command(&mut client, "mcat_tag_jobs")
                .await
                .contains(&format!("batch: 1\nstatus: {status}\n"))
        );
        assert!(command(&mut client, &line).await.starts_with("ACK [50@0]"));
    }

    let job = {
        let mut state = server.state.lock().unwrap();
        let job = state.library.claim_tag_job().unwrap().unwrap().id;
        state
            .library
            .finish_tag_job(job, TagJobStatus::Failed, Some("read failed"), None)
            .unwrap();
        job
    };
    assert!(
        command(&mut client, "mcat_tag_jobs")
            .await
            .contains("batch: 1\nstatus: done")
    );
    assert_eq!(
        command(&mut client, "mcat_tag_jobs 1 failed").await,
        "job: 1\ndirectory: records\nartist: The Beatles\nalbum: Abbey Road\nreason: read failed\nOK\n"
    );
    let retry = format!("mcat_tag_jobs_retry {job}");
    assert_eq!(command(&mut client, &retry).await, "OK\n");
    assert_eq!(
        command(&mut observer, "idle mcat_tag").await,
        "changed: mcat_tag\nOK\n"
    );
    assert!(
        command(&mut client, "mcat_tag_jobs")
            .await
            .contains("batch: 1\nstatus: active\nqueued: 1\n")
    );
    assert_eq!(command(&mut client, "mcat_tag_jobs 1 failed").await, "OK\n");
    assert_eq!(
        command(&mut client, "mcat_tag_jobs 1 queued").await,
        "job: 1\ndirectory: records\nartist: The Beatles\nalbum: Abbey Road\nOK\n"
    );
    assert!(command(&mut client, &retry).await.starts_with("ACK [50@0]"));
}

#[tokio::test]
async fn tag_queue_protocol_permissions_and_arguments() {
    let stub = Stub::with_bodies(vec![]);
    let (_temp, server) = fixture(&[], Some(stub.client()));
    let mut local = connect(&server);
    let mut remote = connect_as(&server, false);
    greet(&mut local).await;
    greet(&mut remote).await;
    let local_commands = command(&mut local, "commands").await;
    let remote_commands = command(&mut remote, "commands").await;
    for (name, args) in [
        ("mcat_tag_queue", "records artist album"),
        ("mcat_tag_queue_all", ""),
        ("mcat_tag_jobs", ""),
        ("mcat_tag_jobs_stop", "1"),
        ("mcat_tag_jobs_resume", "1"),
        ("mcat_tag_jobs_retry", "1"),
        ("mcat_tag_undo_batch", "1"),
    ] {
        assert!(local_commands.contains(&format!("command: {name}\n")));
        assert!(!remote_commands.contains(&format!("command: {name}\n")));
        assert_eq!(
            command(&mut remote, &format!("{name} {args}")).await,
            format!("ACK [4@0] {{{name}}} permission denied\n")
        );
    }
    assert_eq!(
        command(&mut local, "mcat_tag_queue_all").await,
        "ACK [50@0] {mcat_tag_queue_all} no albums to queue\n"
    );
    assert_eq!(
        command(&mut local, "mcat_tag_jobs 1 queued").await,
        "ACK [50@0] {mcat_tag_jobs} no such tag batch\n"
    );
    for unknown in ["mcat_tag_jobs 1", "mcat_tag_undo_batch 1"] {
        assert!(
            command(&mut local, unknown)
                .await
                .ends_with("no such tag batch\n"),
            "{unknown}"
        );
    }
    for invalid in [
        "mcat_tag_queue records artist album other",
        "mcat_tag_jobs 1 unknown",
        "mcat_tag_undo_batch",
        "mcat_tag_undo_batch invalid",
        "mcat_tag_jobs 1 queued -1",
        "mcat_tag_jobs invalid queued",
    ] {
        assert!(
            command(&mut local, invalid).await.starts_with("ACK [2@0]"),
            "{invalid}"
        );
    }
}

#[tokio::test]
async fn tag_queue_protocol_pages_jobs() {
    let stub = Stub::with_bodies(vec![]);
    let (_temp, server) = fixture(&[], Some(stub.client()));
    let mut client = connect(&server);
    greet(&mut client).await;
    let albums = (0..101)
        .map(|i| format!("records Artist Album{i}"))
        .collect::<Vec<_>>()
        .join(" ");
    assert_eq!(
        command(&mut client, &format!("mcat_tag_queue {albums}")).await,
        "batch: 1\nqueued: 101\ndone: 0\nOK\n"
    );
    let first = command(&mut client, "mcat_tag_jobs 1 queued").await;
    assert_eq!(
        first
            .lines()
            .filter(|line| line.starts_with("job: "))
            .count(),
        100
    );
    assert!(first.starts_with("job: 1\n"));
    assert!(first.ends_with("album: Album99\nOK\n"));
    assert_eq!(
        command(&mut client, "mcat_tag_jobs 1 queued 100").await,
        "job: 101\ndirectory: records\nartist: Artist\nalbum: Album100\nOK\n"
    );
    assert_eq!(
        command(&mut client, "mcat_tag_jobs 1 queued 101").await,
        "OK\n"
    );
}

#[tokio::test]
async fn tag_queue_protocol_escapes_job_and_current_album_text() {
    let stub = Stub::with_bodies(vec![]);
    let (_temp, server) = fixture(&[], Some(stub.client()));
    let job = {
        let mut state = server.state.lock().unwrap();
        let album = TagAlbum {
            directory: "records\r\njob: 999".into(),
            artist: "artist\t\x1b\0".into(),
            album: "album\nOK".into(),
        };
        state
            .library
            .create_tag_batch("Albums", &[album], false)
            .unwrap();
        state.library.claim_tag_job().unwrap().unwrap().id
    };
    let mut client = connect(&server);
    greet(&mut client).await;
    assert_eq!(
        command(&mut client, "mcat_tag_jobs").await,
        concat!(
            "waiting: 0\nbatch: 1\nstatus: active\nqueued: 0\nrunning: 1\nwritten: 0\nunchanged: 0\nreview: 0\nfailed: 0\nskipped: 0\nlabel: Albums\n",
            "current_directory: records  job: 999\ncurrent_artist: artist   \ncurrent_album: album OK\nOK\n"
        )
    );
    server
        .state
        .lock()
        .unwrap()
        .library
        .finish_tag_job(
            job,
            TagJobStatus::Failed,
            Some("error\r\nACK [50@0]\x7f"),
            None,
        )
        .unwrap();
    assert_eq!(
        command(&mut client, "mcat_tag_jobs 1 failed").await,
        "job: 1\ndirectory: records  job: 999\nartist: artist   \nalbum: album OK\nreason: error  ACK [50@0] \nOK\n"
    );
    assert_eq!(command(&mut client, "ping").await, "OK\n");
}

#[tokio::test]
async fn tag_queue_protocol_reports_service_wait_through_idle() {
    let (stub, release_response) =
        Stub::with_first_response_held(vec![(BUSY.0, BUSY.1, String::new()); 12]);
    let (_temp, server) = fixture(
        &[("song.mp3", "Come Together", "Abbey Road", 1)],
        Some(stub.client()),
    );
    let mut client = connect(&server);
    let mut observer = connect(&server);
    greet(&mut client).await;
    greet(&mut observer).await;
    assert_eq!(
        command(&mut client, "mcat_tag_queue_all").await,
        "batch: 1\nqueued: 1\ndone: 0\nOK\n"
    );
    assert_eq!(
        command(&mut observer, "idle mcat_tag").await,
        "changed: mcat_tag\nOK\n"
    );
    let _worker = server.start_tag_worker().unwrap();
    assert_eq!(
        command(&mut observer, "idle mcat_tag").await,
        "changed: mcat_tag\nOK\n"
    );
    assert!(
        command(&mut observer, "mcat_tag_jobs")
            .await
            .contains("current_album: Abbey Road\n")
    );
    assert!(stub.request().0.contains("/ws/2/release"));
    release_response.send(()).unwrap();
    assert_eq!(
        command(&mut observer, "idle mcat_tag").await,
        "changed: mcat_tag\nOK\n"
    );
    let waiting = command(&mut observer, "mcat_tag_jobs").await;
    assert!(
        waiting.starts_with("waiting: 1\nwait_seconds: "),
        "{waiting}"
    );
    let seconds: u64 = waiting
        .lines()
        .nth(1)
        .unwrap()
        .strip_prefix("wait_seconds: ")
        .unwrap()
        .parse()
        .unwrap();
    assert!((1..=300).contains(&seconds));
    assert!(waiting.contains("queued: 1\nrunning: 0\n"), "{waiting}");
    assert_eq!(command(&mut client, "mcat_tag_jobs_stop 1").await, "OK\n");
    timeout(Duration::from_secs(2), async {
        loop {
            let result = command(&mut observer, "mcat_tag_jobs").await;
            if result.starts_with("waiting: 0\nbatch: 1\nstatus: stopped\n") {
                break;
            }
            assert_eq!(
                command(&mut observer, "idle mcat_tag").await,
                "changed: mcat_tag\nOK\n"
            );
        }
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn tag_queue_protocol_does_not_block_playback_while_the_database_is_busy() {
    let stub = Stub::with_bodies(vec![]);
    let (_temp, server) = fixture(
        &[("song.wav", "Come Together", "Abbey Road", 1)],
        Some(stub.client()),
    );
    let mut client = connect(&server);
    let mut player = connect(&server);
    greet(&mut client).await;
    greet(&mut player).await;
    let writer = rusqlite::Connection::open(&server.db_path).unwrap();
    writer.execute_batch("BEGIN IMMEDIATE").unwrap();
    // An idle worker must not need the write lock either.
    let _worker = server.start_tag_worker().unwrap();

    let queued = tokio::spawn(async move { command(&mut client, "mcat_tag_queue_all").await });
    for _ in 0..20 {
        let status = timeout(Duration::from_secs(1), command(&mut player, "status"))
            .await
            .expect("status waited for the database");
        assert!(status.ends_with("OK\n"));
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(!queued.is_finished());
    writer.execute_batch("COMMIT").unwrap();
    assert_eq!(queued.await.unwrap(), "batch: 1\nqueued: 1\ndone: 0\nOK\n");
}

#[tokio::test]
async fn tag_queue_protocol_claims_without_blocking_playback() {
    let stub = Stub::with_bodies(vec![]);
    let (_temp, server) = fixture(
        &[("song.wav", "Come Together", "Abbey Road", 1)],
        Some(stub.client()),
    );
    let mut client = connect(&server);
    greet(&mut client).await;
    assert_eq!(
        command(&mut client, "mcat_tag_queue_all").await,
        "batch: 1\nqueued: 1\ndone: 0\nOK\n"
    );
    let writer = rusqlite::Connection::open(&server.db_path).unwrap();
    writer.execute_batch("BEGIN IMMEDIATE").unwrap();
    let _worker = server.start_tag_worker().unwrap();
    // "list album" needs the state lock, which the claim must not hold while SQLite waits.
    for line in ["status", "list album"].repeat(10) {
        let reply = timeout(Duration::from_secs(1), command(&mut client, line))
            .await
            .unwrap_or_else(|_| panic!("{line} waited for the queue to claim a job"));
        assert!(reply.ends_with("OK\n"));
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(
        command(&mut client, "mcat_tag_jobs")
            .await
            .contains("queued: 1\nrunning: 0\n")
    );
    writer.execute_batch("COMMIT").unwrap();
}

#[tokio::test]
async fn tag_queue_protocol_stopping_a_batch_keeps_the_service_pause() {
    let stub = Stub::with_bodies(vec![(BUSY.0, BUSY.1, String::new()); 12]);
    let (_temp, server) = fixture(
        &[
            ("one.mp3", "Come Together", "Abbey Road", 1),
            ("two.mp3", "Other", "Another Album", 1),
        ],
        Some(stub.client()),
    );
    let mut client = connect(&server);
    greet(&mut client).await;
    let first = r#"mcat_tag_queue records "The Beatles" "Abbey Road""#;
    assert!(command(&mut client, first).await.starts_with("batch: 1\n"));
    assert!(
        command(&mut client, "mcat_tag_queue_all")
            .await
            .starts_with("batch: 2\nqueued: 1\n")
    );
    let _worker = server.start_tag_worker().unwrap();
    timeout(Duration::from_secs(3), async {
        while !command(&mut client, "mcat_tag_jobs")
            .await
            .starts_with("waiting: 1\n")
        {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();

    assert_eq!(command(&mut client, "mcat_tag_jobs_stop 1").await, "OK\n");
    tokio::time::sleep(Duration::from_millis(100)).await;
    let waiting = command(&mut client, "mcat_tag_jobs").await;
    assert!(waiting.starts_with("waiting: 1\n"), "{waiting}");
    assert!(!waiting.contains("running: 1\n"), "{waiting}");
    for _ in 0..12 {
        assert!(stub.request().0.contains("/ws/2/release"));
    }

    assert_eq!(command(&mut client, "mcat_tag_jobs_stop 2").await, "OK\n");
    let stopped = command(&mut client, "mcat_tag_jobs").await;
    assert!(stopped.starts_with("waiting: 0\nbatch: 2\n"), "{stopped}");
}

#[tokio::test]
async fn tag_queue_protocol_queues_whole_folders() {
    let stub = Stub::with_bodies(vec![]);
    let (_temp, server) = fixture(
        &[
            ("rock/one/CD 1/a.wav", "A", "One", 1),
            ("rock/two/b.wav", "B", "Two", 1),
            ("rockabilly/c.wav", "C", "Three", 1),
        ],
        Some(stub.client()),
    );
    let mut client = connect(&server);
    greet(&mut client).await;
    for bad in ["records/rock records/typo", "records/roc", r#""""#] {
        assert_eq!(
            command(&mut client, &format!("mcat_tag_queue_folders {bad}")).await,
            "ACK [50@0] {mcat_tag_queue_folders} a folder has no albums in the library\n"
        );
    }
    assert_eq!(
        command(&mut client, "mcat_tag_jobs").await,
        "waiting: 0\nOK\n"
    );
    assert_eq!(
        command(
            &mut client,
            "mcat_tag_queue_folders records/rock/ records/rock/two"
        )
        .await,
        "batch: 1\nqueued: 2\ndone: 0\nOK\n"
    );
    assert_eq!(
        command(&mut client, "mcat_tag_jobs 1 queued").await,
        concat!(
            "job: 1\ndirectory: records/rock/one\nartist: The Beatles\nalbum: One\n",
            "job: 2\ndirectory: records/rock/two\nartist: The Beatles\nalbum: Two\nOK\n"
        )
    );
}

#[tokio::test]
async fn tag_queue_protocol_refuses_to_undo_an_active_batch() {
    let (_temp, server) = fixture(&[("one.wav", "Come Together", "Abbey Road", 1)], None);
    let mut client = connect(&server);
    greet(&mut client).await;
    command(&mut client, "mcat_tag_queue_all").await;
    assert_eq!(
        command(&mut client, "mcat_tag_undo_batch 1").await,
        "ACK [50@0] {mcat_tag_undo_batch} tag batch is active: stop it first\n"
    );
    assert_eq!(command(&mut client, "mcat_tag_jobs_stop 1").await, "OK\n");
    assert_eq!(
        command(&mut client, "mcat_tag_undo_batch 1").await,
        "ACK [50@0] {mcat_tag_undo_batch} nothing to undo\n"
    );
    assert_eq!(server.tag_queue.undo_progress(), None);
    assert_eq!(command(&mut client, "mcat_tag_jobs 1").await, "OK\n");
}

#[tokio::test]
async fn tag_queue_protocol_skips_fixed_albums_unless_forced() {
    let stub = Stub::with_bodies(vec![]);
    let (_temp, server) = fixture(
        &[("one.wav", "Come Together", "Abbey Road", 1)],
        Some(stub.client()),
    );
    let mut client = connect(&server);
    greet(&mut client).await;
    assert_eq!(
        command(&mut client, "mcat_tag_queue_all").await,
        "batch: 1\nqueued: 1\ndone: 0\nOK\n"
    );
    let job = {
        let mut state = server.state.lock().unwrap();
        let job = state.library.claim_tag_job().unwrap().unwrap().id;
        state
            .library
            .finish_tag_job(job, TagJobStatus::Unchanged, None, None)
            .unwrap();
        job
    };
    assert_eq!(job, 1);
    assert_eq!(
        command(&mut client, "mcat_tag_queue_all").await,
        "ACK [50@0] {mcat_tag_queue_all} all requested albums are already queued, running or fixed: use --force to queue the fixed ones\n"
    );
    assert_eq!(
        command(&mut client, "mcat_tag_queue_all --force").await,
        "batch: 2\nqueued: 1\ndone: 0\nOK\n"
    );
    assert!(
        command(&mut client, "mcat_tag_queue_all --nope")
            .await
            .starts_with("ACK")
    );
}
