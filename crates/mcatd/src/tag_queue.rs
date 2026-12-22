use std::{
    io,
    panic::{self, AssertUnwindSafe},
    sync::{
        Arc, Condvar, Mutex,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    thread,
    time::{Duration, Instant},
};

use mcat_core::{
    Library, Track,
    jobs::{TagAlbum, TagBatchStatus, TagJob, TagJobStatus},
    tagger::{Confidence, Match, Release},
};

use super::{
    Server, art,
    tagger::{AMBIGUOUS_GAP, Options, Proposals, SearchError, ambiguous},
};
use crate::metadata::{Error as MetadataError, Priority};

const SERVICE_WAIT: Duration = Duration::from_secs(5 * 60);
const RECOVERY_WAIT: Duration = Duration::from_secs(30);
const UNREADABLE: &str = "some songs could not be read";
const MAX_PAIR_DISTANCE: f64 = 0.20;

#[derive(Debug, PartialEq, Eq)]
enum Decision {
    Write,
    Unchanged,
    Review(&'static str),
}

fn complete(matched: &Match) -> bool {
    matched.extra_songs.is_empty() && matched.missing_tracks.is_empty()
}

fn close_pressings<'a>(
    mut releases: impl Iterator<Item = (&'a Release, &'a Match)>,
) -> Vec<(&'a Release, &'a Match)> {
    let Some(best) = releases.next() else {
        return Vec::new();
    };
    std::iter::once(best)
        .chain(
            releases
                .take_while(|(_, matched)| matched.distance - best.1.distance < AMBIGUOUS_GAP)
                .filter(|(_, matched)| complete(matched)),
        )
        .collect()
}

fn decide<'a>(
    skipped: bool,
    untitled: bool,
    confidence: Confidence,
    runner_up_gap: Option<f64>,
    mut matches: impl Iterator<Item = &'a Match>,
    has_edits: bool,
) -> Decision {
    if skipped {
        return Decision::Review(UNREADABLE);
    }
    if untitled {
        return Decision::Review("some songs have no title");
    }
    let Some(best) = matches.next() else {
        return Decision::Review("no match");
    };
    if !complete(best) {
        return Decision::Review("track count differs");
    }
    if std::iter::once(best).chain(matches).any(|matched| {
        matched
            .pair_distances
            .iter()
            .any(|&distance| distance >= MAX_PAIR_DISTANCE)
    }) {
        return Decision::Review("some songs do not match");
    }
    if confidence == Confidence::Strong && !has_edits {
        return Decision::Unchanged;
    }
    if ambiguous(runner_up_gap) {
        return Decision::Review("two releases are close");
    }
    match confidence {
        Confidence::Medium => Decision::Review("medium confidence"),
        Confidence::Low => Decision::Review("low confidence"),
        Confidence::Strong => Decision::Write,
    }
}

fn folder_review(library: &Library, album: &TagAlbum) -> mcat_core::Result<Option<Outcome>> {
    let reason = match library.tag_album_has_unindexed_audio(album) {
        Ok(false) => return Ok(None),
        Ok(true) => "the folder has songs that are not in the library",
        Err(mcat_core::Error::Walk(_) | mcat_core::Error::InvalidRoot(_)) => UNREADABLE,
        Err(error) => return Err(error),
    };
    Ok(Some(Outcome::done(TagJobStatus::Review, reason)))
}

#[derive(Default)]
pub(super) struct Queue {
    control: Mutex<Control>,
    changed: Condvar,
}

#[derive(Default)]
struct Control {
    revision: u64,
    shutdown: bool,
    stops_pending: usize,
    searching: bool,
    active: Option<(i64, Arc<AtomicBool>)>,
    service_wait_until: Option<Instant>,
    undo: Option<Undo>,
}

struct Undo {
    batch: i64,
    remaining: usize,
}

impl Queue {
    #[cfg(test)]
    pub(super) fn is_idle(&self) -> bool {
        self.control.lock().unwrap().active.is_none()
    }

    pub(super) fn service_wait_seconds(&self) -> Option<u64> {
        let remaining = self
            .control
            .lock()
            .unwrap()
            .service_wait_until?
            .checked_duration_since(Instant::now())?;
        Some(remaining.as_secs() + u64::from(remaining.subsec_nanos() > 0))
    }

    pub(super) fn wake(&self) {
        self.signal(&mut self.control.lock().unwrap());
    }

    fn signal(&self, control: &mut Control) {
        control.revision = control.revision.wrapping_add(1);
        // The worker and a batch undo wait on the same condition.
        self.changed.notify_all();
    }

    pub(super) fn revision(&self) -> u64 {
        self.control.lock().unwrap().revision
    }

    pub(super) fn wait(&self, revision: u64) {
        drop(
            self.changed
                .wait_while(self.control.lock().unwrap(), |control| {
                    !control.shutdown && control.revision == revision
                })
                .unwrap(),
        );
    }

    fn delay(&self, duration: Duration) {
        drop(
            self.changed
                .wait_timeout_while(self.control.lock().unwrap(), duration, |control| {
                    !control.shutdown
                })
                .unwrap(),
        );
    }

    // The pause protects the service, so stopping or adding batches does not end it.
    fn wait_for_service(&self) -> bool {
        let deadline = self.control.lock().unwrap().service_wait_until;
        let Some(deadline) = deadline else {
            return false;
        };
        self.delay(deadline.saturating_duration_since(Instant::now()));
        self.control.lock().unwrap().service_wait_until = None;
        true
    }

    fn accepts_claims(&self) -> bool {
        let control = self.control.lock().unwrap();
        !control.shutdown
            && !control.searching
            && control.stops_pending == 0
            && control.undo.is_none()
    }

    // No new job is claimed until the undo ends.
    pub(super) fn begin_undo(&self) -> bool {
        let mut control = self.control.lock().unwrap();
        if control.undo.is_some() {
            return false;
        }
        control.undo = Some(Undo {
            batch: 0,
            remaining: 0,
        });
        self.signal(&mut control);
        true
    }

    // The undo writes into albums the worker may be fixing, so a running job is cancelled
    // (requeued unless it already holds a write). Only once the undo is accepted: a refused
    // request must not cost the job its search.
    pub(super) fn set_undo(&self, batch: i64, remaining: usize) {
        let mut control = self.control.lock().unwrap();
        control.undo = Some(Undo { batch, remaining });
        if let Some((_, cancel)) = &control.active {
            cancel.store(true, Ordering::Relaxed);
        }
        self.signal(&mut control);
    }

    pub(super) fn undo_step(&self) {
        if let Some(undo) = &mut self.control.lock().unwrap().undo {
            undo.remaining = undo.remaining.saturating_sub(1);
        }
    }

    pub(super) fn end_undo(&self) {
        let mut control = self.control.lock().unwrap();
        control.undo = None;
        self.signal(&mut control);
    }

    /// The batch being undone and how many of its operations are left.
    pub(super) fn undo_progress(&self) -> Option<(i64, usize)> {
        let control = self.control.lock().unwrap();
        control
            .undo
            .as_ref()
            .map(|undo| (undo.batch, undo.remaining))
    }

    pub(super) fn shutting_down(&self) -> bool {
        self.control.lock().unwrap().shutdown
    }
}

pub(super) struct Worker(Arc<Server>);

impl Drop for Worker {
    fn drop(&mut self) {
        let queue = &self.0.tag_queue;
        let mut control = queue.control.lock().unwrap();
        control.shutdown = true;
        if let Some((_, cancel)) = &control.active {
            cancel.store(true, Ordering::Relaxed);
        }
        queue.signal(&mut control);
    }
}

fn cancelled(cancel: &AtomicBool) -> bool {
    cancel.load(Ordering::Relaxed)
}

pub(super) fn recover(library: &mut Library) -> mcat_core::Result<usize> {
    let result = panic::catch_unwind(AssertUnwindSafe(|| library.recover_tag_jobs()))
        .unwrap_or_else(|_| Err(io::Error::other("tag queue recovery panicked").into()));
    if let Err(error) = &result {
        tracing::warn!(%error, "Cannot recover tag queue");
    }
    result
}

enum Outcome {
    Done(TagJobStatus, Option<String>),
    Requeue,
    ServiceWait(MetadataError),
}

impl Outcome {
    fn done(status: TagJobStatus, reason: impl Into<String>) -> Self {
        Self::Done(status, Some(reason.into()))
    }
}

impl Server {
    pub(super) fn start_tag_worker(self: &Arc<Self>) -> io::Result<Worker> {
        self.spawn_tag_worker(SERVICE_WAIT, RECOVERY_WAIT)
    }

    pub(super) fn spawn_tag_worker(
        self: &Arc<Self>,
        service_wait: Duration,
        recovery_wait: Duration,
    ) -> io::Result<Worker> {
        let server = Arc::clone(self);
        thread::Builder::new()
            .name("tag-queue".into())
            .spawn(move || server.run_tag_queue(service_wait, recovery_wait))?;
        Ok(Worker(Arc::clone(self)))
    }

    // Block claims while the stop is persisted. Cancelling first also wakes a
    // search immediately if SQLite is waiting for a scan or an existing write.
    pub(crate) fn stop_tag_queue_batch(&self, batch: i64) -> mcat_core::Result<()> {
        let queue = &self.tag_queue;
        {
            let mut control = queue.control.lock().unwrap();
            control.stops_pending += 1;
            if let Some((id, cancel)) = &control.active
                && *id == batch
            {
                cancel.store(true, Ordering::Relaxed);
            }
            queue.signal(&mut control);
        }
        let result = Library::open(&self.db_path, &self.music_dir)
            .and_then(|mut library| library.stop_tag_batch(batch));
        let mut control = queue.control.lock().unwrap();
        control.stops_pending -= 1;
        queue.signal(&mut control);
        result
    }

    fn run_tag_queue(self: &Arc<Self>, service_wait: Duration, recovery_wait: Duration) {
        let queue = &self.tag_queue;
        let mut library = loop {
            if queue.shutting_down() {
                return;
            }
            match Library::open(&self.db_path, &self.music_dir) {
                Ok(library) => break library,
                Err(error) => {
                    tracing::warn!(%error, "Cannot open tag queue");
                    queue.delay(recovery_wait);
                }
            }
        };
        while !queue.shutting_down() {
            let revision = queue.revision();
            if self.state.lock().unwrap().tag_recovery_pending {
                match self.with_tag_mutation(|state| state.scanning = true) {
                    Ok(()) => {
                        let result = recover(&mut library);
                        self.release_queue_write(
                            result.as_ref().is_ok_and(|count| *count > 0),
                            result.is_err(),
                        );
                        let _ = self.tag_events.send(());
                        if result.is_err() {
                            queue.delay(recovery_wait);
                        }
                    }
                    Err(_) => queue.wait(revision),
                }
                continue;
            }

            if queue.wait_for_service() {
                let _ = self.tag_events.send(());
                continue;
            }

            if !self.music_dir.is_dir() {
                tracing::warn!(path = %self.music_dir.display(), "Tag queue waiting for the music folder");
                queue.delay(recovery_wait);
                continue;
            }
            if !queue.accepts_claims() || self.with_queue_admission(|_| ()).is_none() {
                queue.wait(revision);
                continue;
            }
            // Claiming can wait for SQLite's write lock, so it holds none of the locks
            // playback needs. Writing the tags checks admission again.
            let cancel = Arc::new(AtomicBool::new(false));
            let job = match library.claim_tag_job() {
                Ok(Some(job)) => job,
                Ok(None) => {
                    queue.wait(revision);
                    continue;
                }
                Err(error) => {
                    tracing::warn!(%error, "Cannot claim tag job");
                    queue.delay(recovery_wait);
                    continue;
                }
            };
            let stop_pending = {
                let mut control = queue.control.lock().unwrap();
                control.active = Some((job.batch_id, Arc::clone(&cancel)));
                control.stops_pending > 0 || control.shutdown || control.undo.is_some()
            };
            // A stop that finished before the job was published could not cancel it.
            let stopped = stop_pending
                || !matches!(
                    library.tag_batch_summary(job.batch_id),
                    Ok(Some(batch)) if batch.status == TagBatchStatus::Active
                );
            if stopped {
                cancel.store(true, Ordering::Relaxed);
            }
            let _ = self.tag_events.send(());
            tracing::info!(job = job.id, batch = job.batch_id, album = %job.album.album, directory = %job.album.directory, "Tag job started");
            let mut operation = None;
            let mut cover = None;
            let result = panic::catch_unwind(AssertUnwindSafe(|| {
                self.run_tag_job(&mut library, &job, &cancel, &mut operation, &mut cover)
            }));
            let (mut outcome, mut repair) = match result {
                Ok(Ok(outcome)) => (outcome, false),
                Ok(Err(error)) => (Outcome::done(TagJobStatus::Failed, error.to_string()), true),
                Err(_) => (
                    Outcome::done(TagJobStatus::Failed, "tag job panicked"),
                    true,
                ),
            };
            let mut updated = false;
            loop {
                let result = if let Some(id) = operation {
                    (|| {
                        if repair && let Outcome::Done(_, Some(failure)) = &outcome {
                            let (status, reason) = library.recover_tag_job_outcome(id, failure)?;
                            outcome = Outcome::Done(status, reason);
                            repair = false;
                        }
                        updated |= library.refresh_retagged_tracks(Some(id))? > 0;
                        self.finish_queue_job(&mut library, &job, &cancel, &outcome, operation)
                    })()
                } else {
                    self.finish_queue_job(&mut library, &job, &cancel, &outcome, None)
                };
                match result {
                    Ok(()) => break,
                    Err(error) => {
                        tracing::warn!(job = job.id, %error, "Cannot settle tag job");
                        if queue.shutting_down() {
                            return;
                        }
                        queue.delay(recovery_wait);
                    }
                }
            }
            if operation.is_some() {
                self.release_queue_write(updated, false);
            }
            // After the release, so a slow download blocks neither scans nor tag changes.
            if let (Outcome::Done(TagJobStatus::Written | TagJobStatus::Unchanged, _), Some(ids)) =
                (&outcome, cover)
                && !cancelled(&cancel)
            {
                self.download_cover(&library, job.id, &job.album.directory, &ids, &cancel);
            }
            {
                let mut control = queue.control.lock().unwrap();
                control.active = None;
                if let Outcome::ServiceWait(error) = outcome {
                    tracing::warn!(job = job.id, %error, wait = ?service_wait, "Tag queue waiting for metadata service");
                    control.service_wait_until = Some(Instant::now() + service_wait);
                }
            }
            let _ = self.tag_events.send(());
        }
    }

    fn with_queue_admission<T>(&self, admit: impl FnOnce(&mut super::State) -> T) -> Option<T> {
        let search = self.tag_search.lock().unwrap();
        if Self::tag_search_running(search.as_ref()) {
            return None;
        }
        self.with_tag_mutation(admit).ok()
    }

    fn run_tag_job(
        self: &Arc<Self>,
        library: &mut Library,
        job: &TagJob,
        cancel: &Arc<AtomicBool>,
        operation: &mut Option<i64>,
        cover: &mut Option<(String, String)>,
    ) -> mcat_core::Result<Outcome> {
        let tracks = library.tag_album_tracks(&job.album)?;
        if tracks.is_empty() {
            return Ok(Outcome::done(
                TagJobStatus::Skipped,
                "album is no longer in the library",
            ));
        }
        if tracks.len() > super::tagger::MAX_SONGS {
            return Ok(Outcome::done(TagJobStatus::Review, "too many songs"));
        }
        // An unmounted music folder must not send every queued album to review.
        if !self.music_dir.is_dir() {
            return Ok(Outcome::Requeue);
        }
        if let Some(outcome) = folder_review(library, &job.album)? {
            return Ok(outcome);
        }
        let Some(result) = self.search_tag_job(tracks, &job.album, cancel)? else {
            return Ok(Outcome::Requeue);
        };
        let proposals = match result {
            Ok(proposals) => proposals,
            Err(SearchError::Unreadable) => {
                return Ok(Outcome::done(TagJobStatus::Review, UNREADABLE));
            }
            Err(SearchError::NoTerms) => {
                return Ok(Outcome::done(TagJobStatus::Review, "no match"));
            }
            Err(SearchError::Metadata(MetadataError::Cancelled)) => return Ok(Outcome::Requeue),
            Err(SearchError::Metadata(
                error @ (MetadataError::Busy | MetadataError::Network(_)),
            )) => {
                return Ok(Outcome::ServiceWait(error));
            }
            Err(SearchError::Metadata(
                error @ (MetadataError::NotFound | MetadataError::BadResponse(_)),
            )) => {
                return Ok(Outcome::done(TagJobStatus::Failed, error.to_string()));
            }
        };
        let candidates = close_pressings(proposals.best_group());
        let (edits, expected) = proposals.unattended_edits(&candidates);
        match decide(
            !proposals.files_unchanged(&self.music_dir),
            proposals.has_untitled_song(),
            proposals.ranking.confidence,
            proposals.ranking.runner_up_gap,
            candidates.iter().map(|&(_, matched)| matched),
            !edits.is_empty(),
        ) {
            Decision::Write | Decision::Unchanged => {}
            Decision::Review(reason) => return Ok(Outcome::done(TagJobStatus::Review, reason)),
        }
        let (release, _) = candidates[0];
        // Release-specific IDs are never written: see `unattended_edits`.
        let release_id = "";
        let label = format!("{} - {}", release.artist, release.title);
        let queue = &self.tag_queue;
        let id = loop {
            let revision = queue.revision();
            if cancelled(cancel) {
                return Ok(Outcome::Requeue);
            }
            if let Some(outcome) = folder_review(library, &job.album)? {
                return Ok(outcome);
            }
            if !proposals.files_unchanged(&self.music_dir) {
                return Ok(Outcome::done(TagJobStatus::Review, UNREADABLE));
            }
            // The operation is created under the state lock, like interactive changes, so no
            // scan can start in between. Without a scan the database has only brief writers.
            let admitted = {
                let _control = queue.control.lock().unwrap();
                if cancelled(cancel) {
                    return Ok(Outcome::Requeue);
                }
                self.with_queue_admission(|state| {
                    panic::catch_unwind(AssertUnwindSafe(|| {
                        let tracks = state.library.tag_album_tracks(&job.album)?;
                        if tracks.is_empty() {
                            return Ok(Err(Outcome::done(
                                TagJobStatus::Skipped,
                                "album is no longer in the library",
                            )));
                        }
                        if tracks.iter().map(|track| &track.path).ne(proposals.paths()) {
                            return Ok(Err(Outcome::done(TagJobStatus::Review, UNREADABLE)));
                        }
                        if edits.is_empty() {
                            return Ok(Err(Outcome::Done(TagJobStatus::Unchanged, None)));
                        }
                        let id = state
                            .library
                            .create_tag_job_retag(job.id, release_id, &label, &edits)?;
                        *operation = Some(id);
                        self.reserve_tag_change(state, id);
                        Ok::<_, mcat_core::Error>(Ok(id))
                    }))
                })
            };
            match admitted {
                Some(result) => match result.unwrap_or_else(|error| panic::resume_unwind(error))? {
                    Ok(id) => break id,
                    Err(outcome) => {
                        if matches!(outcome, Outcome::Done(TagJobStatus::Unchanged, _)) {
                            *cover = Some((release.id.clone(), release.group_id.clone()));
                        }
                        return Ok(outcome);
                    }
                },
                None => queue.wait(revision),
            }
        };
        self.write_tag_change(id, &expected)?;
        let files = library.retag_files(id)?;
        let written = files.iter().filter(|file| file.status == "written").count();
        let in_use = files
            .iter()
            .any(|file| file.reason.as_deref() == Some("in use"));
        let reason = if in_use {
            Some("some files were in use".into())
        } else if written != files.len() {
            Some(
                files
                    .iter()
                    .find_map(|file| file.reason.clone())
                    .unwrap_or_else(|| "some files could not be written".into()),
            )
        } else {
            None
        };
        let status = if written == 0 {
            TagJobStatus::Failed
        } else {
            TagJobStatus::Written
        };
        if status == TagJobStatus::Written {
            *cover = Some((release.id.clone(), release.group_id.clone()));
        }
        Ok(Outcome::Done(status, reason))
    }

    /// A missing cover never changes the job's outcome, so failures are only logged.
    fn download_cover(
        &self,
        library: &Library,
        job: i64,
        directory: &str,
        (release, group): &(String, String),
        cancel: &AtomicBool,
    ) {
        if let Err(error) = self.try_download_cover(library, job, directory, release, group, cancel)
        {
            tracing::warn!(%error, directory, "Cannot download cover");
        }
    }

    // The write may have rekeyed the job, so the album is found again by its folder.
    fn try_download_cover(
        &self,
        library: &Library,
        job: i64,
        directory: &str,
        release: &str,
        group: &str,
        cancel: &AtomicBool,
    ) -> anyhow::Result<()> {
        // ponytail: albums at the library root share their folder with everything else.
        if directory.is_empty() {
            return Ok(());
        }
        let Some(tracks) = library.single_album_tracks(directory)? else {
            return Ok(());
        };
        let songs: Vec<_> = tracks
            .iter()
            .map(|track| self.music_dir.join(&track.path))
            .collect();
        let album_path = self.music_dir.join(directory);
        if art::has_cover(&album_path, &songs)? {
            return Ok(());
        }
        let Some(image) =
            self.metadata
                .front_cover(release, group, Priority::Background, cancel)?
        else {
            return Ok(());
        };
        let (temp, target) = art::stage_cover(&album_path, &image)?;
        let relative = target
            .strip_prefix(&self.music_dir)?
            .to_str()
            .ok_or_else(|| anyhow::anyhow!("cover path is not UTF-8"))?
            .replace(std::path::MAIN_SEPARATOR, "/");
        // Keep the record and publication together with respect to batch undo.
        let control = self.tag_queue.control.lock().unwrap();
        if control.undo.is_some() || cancelled(cancel) {
            return Ok(());
        }
        library.record_tag_cover(job, &relative, &image)?;
        let published = art::save_cover(temp, &target);
        if matches!(published, Ok(true)) {
            library.publish_tag_cover(job)?;
        } else {
            library.clear_tag_cover(job)?;
        }
        published?;
        Ok(())
    }

    fn search_tag_job(
        self: &Arc<Self>,
        tracks: Vec<Track>,
        album: &TagAlbum,
        cancel: &Arc<AtomicBool>,
    ) -> io::Result<Option<std::result::Result<Proposals, SearchError>>> {
        let queue = &self.tag_queue;
        let (send, receive) = mpsc::channel();
        loop {
            let revision = queue.revision();
            let mut control = queue.control.lock().unwrap();
            if cancelled(cancel) {
                return Ok(None);
            }
            let search = self.tag_search.lock().unwrap();
            if Self::tag_search_running(search.as_ref()) {
                drop(search);
                drop(control);
                queue.wait(revision);
                continue;
            }
            let server = Arc::clone(self);
            let cancel = Arc::clone(cancel);
            let options = Options::unattended(album.clone());
            // The blocking transport can still be receiving a response when Stop
            // requeues the job. Keep that search out of the next claim.
            thread::Builder::new()
                .name("tag-queue-search".into())
                .spawn(move || {
                    let result = panic::catch_unwind(AssertUnwindSafe(|| {
                        server.find_tag_proposals(tracks, options, &cancel, |_| {})
                    }));
                    let _ = send.send(result);
                    let mut control = server.tag_queue.control.lock().unwrap();
                    control.searching = false;
                    server.tag_queue.signal(&mut control);
                })?;
            control.searching = true;
            break;
        }
        loop {
            let revision = queue.revision();
            if let Ok(result) = receive.try_recv() {
                return Ok(Some(
                    result.unwrap_or_else(|error| panic::resume_unwind(error)),
                ));
            }
            if cancelled(cancel) {
                return Ok(None);
            }
            queue.wait(revision);
        }
    }

    fn finish_queue_job(
        &self,
        library: &mut Library,
        job: &TagJob,
        cancel: &AtomicBool,
        outcome: &Outcome,
        operation: Option<i64>,
    ) -> mcat_core::Result<()> {
        let stopped = {
            let _control = self.tag_queue.control.lock().unwrap();
            cancelled(cancel)
        };
        let (status, reason) = match outcome {
            _ if operation.is_none() && stopped => (TagJobStatus::Queued, None),
            Outcome::Requeue | Outcome::ServiceWait(_) => (TagJobStatus::Queued, None),
            Outcome::Done(status, reason) => (*status, reason.as_deref()),
        };
        if status == TagJobStatus::Queued {
            library.requeue_tag_job(job.id)?;
        } else {
            library.finish_tag_job(job.id, status, reason, operation)?;
        }
        if status == TagJobStatus::Failed {
            tracing::warn!(job = job.id, reason, "Tag job failed");
        }
        tracing::info!(
            job = job.id,
            batch = job.batch_id,
            ?status,
            reason,
            "Tag job outcome"
        );
        Ok(())
    }

    fn release_queue_write(&self, updated: bool, recovery_pending: bool) {
        let pending = {
            let mut state = self.state.lock().unwrap();
            state.tag_recovery_pending = recovery_pending;
            state.tag_change = None;
            let pending = state.pending_scan.take();
            state.scanning = pending.is_some();
            let _ = self.events.send("update");
            if updated {
                let _ = self.events.send("database");
            }
            pending
        };
        self.tag_queue.wake();
        if let Some(force) = pending {
            self.scan(force, None);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use Confidence::{Low, Medium, Strong};
    use Decision::{Review, Unchanged, Write};

    #[test]
    fn tag_queue_decision_table() {
        let complete = Some((2, 2));
        for (skipped, confidence, gap, counts, edits, expected) in [
            (false, Strong, None, complete, true, Write),
            (false, Strong, Some(0.05), complete, true, Write),
            (false, Strong, None, complete, false, Unchanged),
            (
                false,
                Strong,
                Some(0.049),
                complete,
                true,
                Review("two releases are close"),
            ),
            (false, Strong, Some(0.049), complete, false, Unchanged),
            (false, Low, None, None, false, Review("no match")),
            (
                false,
                Strong,
                None,
                Some((2, 3)),
                true,
                Review("track count differs"),
            ),
            (
                false,
                Strong,
                None,
                Some((1, 2)),
                true,
                Review("track count differs"),
            ),
            (
                false,
                Medium,
                None,
                complete,
                true,
                Review("medium confidence"),
            ),
            (false, Low, None, complete, true, Review("low confidence")),
            (true, Strong, None, complete, true, Review(UNREADABLE)),
            (true, Low, None, None, false, Review(UNREADABLE)),
        ] {
            let matched = counts.map(|(pairs, tracks)| Match {
                distance: 0.0,
                pairs: (0..pairs).map(|i| (i, i)).collect(),
                pair_distances: vec![0.0; pairs],
                extra_songs: (pairs..2).collect(),
                missing_tracks: (pairs..tracks).collect(),
            });
            assert_eq!(
                decide(skipped, false, confidence, gap, matched.iter(), edits),
                expected
            );
        }
    }

    #[test]
    fn tag_queue_rejects_pair_at_threshold_in_close_pressing() {
        let best = Match {
            distance: 0.0,
            pairs: vec![(0, 0)],
            pair_distances: vec![0.0],
            extra_songs: vec![],
            missing_tracks: vec![],
        };
        let other = Match {
            distance: 0.03,
            pair_distances: vec![MAX_PAIR_DISTANCE],
            ..best.clone()
        };
        assert_eq!(
            decide(
                false,
                false,
                Strong,
                None,
                [&best, &other].into_iter(),
                false
            ),
            Review("some songs do not match")
        );
    }
}
