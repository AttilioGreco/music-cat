use std::{io::Write as _, path::Path, sync::Arc};

use mcat_core::{
    Library,
    jobs::{TagAlbum, TagBatchStatus},
};

use super::{
    Error, Result, Server, number,
    tagger::{optional_number, optional_text, text},
};

const NO_BATCH: Error = Error(50, "no such tag batch");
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
        self.queue_albums("Selected albums", albums, out).await
    }

    pub(super) async fn queue_all_tags(self: &Arc<Self>, out: &mut Vec<u8>) -> Result<()> {
        let albums = self.state.lock().unwrap().library.tag_albums()?;
        self.queue_albums("All albums", albums, out).await
    }

    pub(super) async fn queue_folder_tags(
        self: &Arc<Self>,
        folders: &[String],
        out: &mut Vec<u8>,
    ) -> Result<()> {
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
        self.queue_albums("Selected folders", albums, out).await
    }

    async fn queue_albums(
        self: &Arc<Self>,
        label: &'static str,
        albums: Vec<TagAlbum>,
        out: &mut Vec<u8>,
    ) -> Result<()> {
        if albums.is_empty() {
            return Err(Error(50, "no albums to queue"));
        }
        let batch = self
            .write_tag_queue(move |library| library.create_tag_batch(label, &albums))
            .await??;
        let (batch, queued) = batch.ok_or(Error(
            50,
            "all requested albums are already queued or running",
        ))?;
        self.tag_jobs_changed();
        let _ = write!(out, "batch: {batch}\nqueued: {queued}\n");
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
                if let Some(album) = batch.current_album {
                    text(out, "current_directory", &album.directory);
                    text(out, "current_artist", &album.artist);
                    text(out, "current_album", &album.album);
                }
            }
            return Ok(());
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

fn queue_error(error: mcat_core::Error, message: &'static str) -> Error {
    match error {
        mcat_core::Error::TagQueue(_) => Error(50, message),
        error => error.into(),
    }
}
