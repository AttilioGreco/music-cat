use std::{
    io,
    io::Write as _,
    panic::{self, AssertUnwindSafe},
    path::Path,
    sync::Arc,
    thread,
};

use mcat_core::{
    Library,
    jobs::{TagAlbum, TagBatchStatus},
};

use super::{
    Error, Result, Server, number,
    tagger::{Expected, list_change, optional_number, optional_text, text},
};

const NO_BATCH: Error = Error(50, "no such tag batch");
const UNDO_RUNNING: Error = Error(56, "a tag batch undo is already running");
const JOB_PAGE_SIZE: usize = 100;

impl Server {
    // A library scan can hold the database's write lock for long. Waiting for it with
    // the state locked would freeze playback, so queue writes use their own connection.
    async fn write_tag_queue<T: Send + 'static>(
        self: &Arc<Self>,
        write: impl FnOnce(&mut Library) -> mcat_core::Result<T> + Send + 'static,
    ) -> Result<mcat_core::Result<T>> {
        let server = Arc::clone(self);
        tokio::task::spawn_blocking(move || {
            Library::open(&server.db_path, &server.music_dir)
                .and_then(|mut library| write(&mut library))
        })
        .await
        .map_err(|_| Error(52, "tag queue operation failed"))
    }

    pub(super) async fn queue_tags(
        self: &Arc<Self>,
        args: &[String],
        out: &mut Vec<u8>,
    ) -> Result<()> {
        let (force, args) = split_force(args);
        if !args.len().is_multiple_of(3) {
            return Err(Error::arg(
                "expected directory, artist and album for each album",
            ));
        }
        let albums = args
            .as_chunks::<3>()
            .0
            .iter()
            .cloned()
            .map(|[directory, artist, album]| TagAlbum {
                directory,
                artist,
                album,
            })
            .collect();
        self.queue_albums("Selected albums", albums, force, out)
            .await
    }

    pub(super) async fn queue_all_tags(
        self: &Arc<Self>,
        args: &[String],
        out: &mut Vec<u8>,
    ) -> Result<()> {
        let (force, rest) = split_force(args);
        if !rest.is_empty() {
            return Err(Error::arg("expected only --force"));
        }
        let albums = self.state.lock().unwrap().library.tag_albums()?;
        self.queue_albums("All albums", albums, force, out).await
    }

    pub(super) async fn queue_folder_tags(
        self: &Arc<Self>,
        args: &[String],
        out: &mut Vec<u8>,
    ) -> Result<()> {
        let (force, folders) = split_force(args);
        let all = self.state.lock().unwrap().library.tag_albums()?;
        let mut albums = Vec::new();
        for folder in folders {
            let inside: Vec<_> = all
                .iter()
                .filter(|album| Path::new(&album.directory).starts_with(folder))
                .cloned()
                .collect();
            // A mistyped folder must not queue only the others.
            if folder.is_empty() || inside.is_empty() {
                return Err(Error(50, "a folder has no albums in the library"));
            }
            albums.extend(inside);
        }
        self.queue_albums("Selected folders", albums, force, out)
            .await
    }

    async fn queue_albums(
        self: &Arc<Self>,
        label: &'static str,
        albums: Vec<TagAlbum>,
        force: bool,
        out: &mut Vec<u8>,
    ) -> Result<()> {
        if albums.is_empty() {
            return Err(Error(50, "no albums to queue"));
        }
        let (batch, done) = self
            .write_tag_queue(move |library| library.create_tag_batch(label, &albums, force))
            .await??;
        let (batch, queued) = batch.ok_or(Error(
            50,
            if done > 0 {
                "all requested albums are already queued, running or fixed: use --force to queue the fixed ones"
            } else {
                "all requested albums are already queued or running"
            },
        ))?;
        self.tag_jobs_changed();
        let _ = write!(out, "batch: {batch}\nqueued: {queued}\ndone: {done}\n");
        Ok(())
    }

    pub(super) fn list_tag_jobs(&self, args: &[String], out: &mut Vec<u8>) -> Result<()> {
        if args.is_empty() {
            let batches = self.state.lock().unwrap().library.tag_batch_summaries()?;
            let wait = self.tag_queue.service_wait_seconds().filter(|_| {
                batches
                    .iter()
                    .any(|batch| batch.status == TagBatchStatus::Active)
            });
            let _ = writeln!(out, "waiting: {}", u8::from(wait.is_some()));
            optional_number(out, "wait_seconds", wait);
            let undo = self.tag_queue.undo_progress();
            for batch in batches {
                let _ = write!(
                    out,
                    "batch: {}\nstatus: {}\nqueued: {}\nrunning: {}\nwritten: {}\nunchanged: {}\nreview: {}\nfailed: {}\nskipped: {}\n",
                    batch.id,
                    batch.status.as_str(),
                    batch.queued,
                    batch.running,
                    batch.written,
                    batch.unchanged,
                    batch.review,
                    batch.failed,
                    batch.skipped,
                );
                text(out, "label", &batch.label);
                if let Some((_, remaining)) = undo.filter(|&(id, _)| id == batch.id) {
                    let _ = writeln!(out, "undo_remaining: {remaining}");
                }
                if let Some(album) = batch.current_album {
                    text(out, "current_directory", &album.directory);
                    text(out, "current_artist", &album.artist);
                    text(out, "current_album", &album.album);
                }
            }
            return Ok(());
        }

        if let [batch] = args {
            return self.list_batch_changes(number(batch)?, out);
        }
        let [batch, status, ..] = args else {
            return Err(Error::arg("expected batch, status and optional offset"));
        };
        let batch = number(batch)?;
        let status = status
            .parse()
            .map_err(|()| Error::arg("invalid job status"))?;
        let offset = args.get(2).map(|arg| number(arg)).transpose()?.unwrap_or(0);
        let jobs = {
            let state = self.state.lock().unwrap();
            state.library.tag_batch_summary(batch)?.ok_or(NO_BATCH)?;
            state
                .library
                .tag_jobs(batch, status, JOB_PAGE_SIZE, offset)?
        };
        for job in jobs {
            let _ = writeln!(out, "job: {}", job.id);
            text(out, "directory", &job.album.directory);
            text(out, "artist", &job.album.artist);
            text(out, "album", &job.album.album);
            optional_text(out, "reason", job.reason.as_deref());
            optional_number(out, "operation", job.operation_id);
        }
        Ok(())
    }

    // The changes of a batch, for previewing its undo and reading the outcome of one.
    // A batch can hold hundreds of changes: read them on another connection, so playback
    // never waits for the state lock meanwhile.
    fn list_batch_changes(&self, batch: i64, out: &mut Vec<u8>) -> Result<()> {
        let active = self.state.lock().unwrap().tag_change;
        let library = Library::open(&self.db_path, &self.music_dir)?;
        library.tag_batch_summary(batch)?.ok_or(NO_BATCH)?;
        // Before the changes, so a client reading them by section never sees these lines.
        for (key, kept) in [("cover", false), ("cover_kept", true)] {
            for path in library.tag_batch_covers(batch, kept)? {
                text(out, key, &path);
            }
        }
        for id in library.tag_batch_operations(batch)? {
            let change = library.retag_change(id)?.ok_or(NO_BATCH)?;
            list_change(&change, active, out);
        }
        Ok(())
    }

    pub(super) async fn undo_tag_batch(
        self: &Arc<Self>,
        batch: &str,
        out: &mut Vec<u8>,
        trash: impl Fn(&Path) -> io::Result<()> + Send + 'static,
    ) -> Result<()> {
        let source = number(batch)?;
        if !self.tag_queue.begin_undo() {
            return Err(UNDO_RUNNING);
        }
        let created = self
            .write_tag_queue(move |library| library.create_undo_batch(source))
            .await
            .and_then(|created| created.map_err(undo_batch_error));
        let (batch, operations) = created.inspect_err(|_| self.tag_queue.end_undo())?;
        let queued = operations.len();
        self.tag_queue.set_undo(batch, queued);
        let server = Arc::clone(self);
        let spawned = thread::Builder::new()
            .name("tag-undo".into())
            .spawn(move || server.run_undo_batch(source, batch, &operations, &trash));
        if spawned.is_err() {
            self.tag_queue.end_undo();
            return Err(Error(52, "tag batch undo failed to start"));
        }
        self.tag_jobs_changed();
        let _ = write!(out, "batch: {batch}\noperations: {queued}\n");
        Ok(())
    }

    fn run_undo_batch(
        self: &Arc<Self>,
        source: i64,
        batch: i64,
        operations: &[i64],
        trash: &dyn Fn(&Path) -> io::Result<()>,
    ) {
        let result = panic::catch_unwind(AssertUnwindSafe(|| {
            self.undo_operations(batch, operations);
            if !self.tag_queue.shutting_down()
                && let Err(error) = Library::open(&self.db_path, &self.music_dir)
                    .and_then(|library| library.trash_tag_covers(source, trash))
            {
                tracing::warn!(batch, %error, "Cannot trash the covers of a tag batch");
            }
        }));
        if result.is_err() {
            tracing::error!(batch, "Tag batch undo panicked");
        }
        self.tag_queue.end_undo();
        self.tag_jobs_changed();
    }

    // Each operation takes the same admission as `mcat_tag_undo`, one at a time, so playback
    // and scans get their turn in between. A restart drops the operations not yet started;
    // running the command again undoes them, because finished ones have nothing left to undo.
    fn undo_operations(self: &Arc<Self>, batch: i64, operations: &[i64]) {
        let queue = &self.tag_queue;
        for &operation in operations {
            loop {
                let revision = queue.revision();
                if queue.shutting_down() {
                    return;
                }
                match self.admit_tag_change(|library| {
                    library
                        .undo_batch_operation(operation, batch)?
                        .ok_or(Error(50, "nothing to undo"))
                }) {
                    Ok(id) => {
                        self.run_tag_change(id, &Expected::new());
                        break;
                    }
                    Err(Error(50, "nothing to undo")) => break,
                    Err(Error(56, _)) => queue.wait(revision),
                    Err(error) => {
                        tracing::error!(batch, operation, ?error, "Tag batch undo stopped");
                        return;
                    }
                }
            }
            queue.undo_step();
            let _ = self.tag_events.send(());
        }
    }

    pub(super) async fn stop_tag_jobs(self: &Arc<Self>, batch: &str) -> Result<()> {
        let batch = number(batch)?;
        let server = Arc::clone(self);
        tokio::task::spawn_blocking(move || {
            server
                .stop_tag_queue_batch(batch)
                .map_err(|error| queue_error(error, "tag batch is missing or not active"))?;
            let _ = server.tag_events.send(());
            Ok(())
        })
        .await
        .map_err(|_| Error(52, "tag queue operation failed"))?
    }

    pub(super) async fn resume_tag_jobs(self: &Arc<Self>, batch: &str) -> Result<()> {
        let batch = number(batch)?;
        self.write_tag_queue(move |library| library.resume_tag_batch(batch))
            .await?
            .map_err(|error| queue_error(error, "tag batch is missing or not stopped"))?;
        self.tag_jobs_changed();
        Ok(())
    }

    pub(super) async fn retry_tag_job(self: &Arc<Self>, job: &str) -> Result<()> {
        let job = number(job)?;
        self.write_tag_queue(move |library| library.retry_tag_job(job))
            .await?
            .map_err(|error| queue_error(error, "tag job cannot be retried"))?;
        self.tag_jobs_changed();
        Ok(())
    }

    fn tag_jobs_changed(&self) {
        let _ = self.tag_events.send(());
        self.tag_queue.wake();
    }
}

fn split_force(args: &[String]) -> (bool, &[String]) {
    match args.split_first() {
        Some((first, rest)) if first == "--force" => (true, rest),
        _ => (false, args),
    }
}

fn undo_batch_error(error: mcat_core::Error) -> Error {
    match error {
        mcat_core::Error::TagQueue(reason) if reason.ends_with("is active") => {
            Error(50, "tag batch is active: stop it first")
        }
        mcat_core::Error::TagQueue(reason) if reason.ends_with("is finishing a write") => {
            Error(50, "batch is still finishing a write, try again")
        }
        mcat_core::Error::TagQueue(_) => NO_BATCH,
        mcat_core::Error::Retag(reason) if reason == "nothing to undo" => {
            Error(50, "nothing to undo")
        }
        error => error.into(),
    }
}

fn queue_error(error: mcat_core::Error, message: &'static str) -> Error {
    match error {
        mcat_core::Error::TagQueue(_) => Error(50, message),
        error => error.into(),
    }
}
