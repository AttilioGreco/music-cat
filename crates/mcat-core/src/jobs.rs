use std::{
    collections::BTreeSet,
    fs,
    io::{self, Read},
    path::{Component, Path},
};

use rusqlite::{
    Connection, OptionalExtension, Row, TransactionBehavior, params,
    types::{FromSql, FromSqlError, FromSqlResult, ValueRef},
};
use sha2::{Digest, Sha256};
use walkdir::WalkDir;

use crate::{
    Error, Library, Result, Track,
    library::is_audio,
    retag::{INTERRUPTED, RETAG_UNDOABLE},
};

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct TagAlbum {
    pub directory: String,
    pub artist: String,
    pub album: String,
}

impl TagAlbum {
    pub fn matches(
        &self,
        path: &str,
        album_artist: Option<&str>,
        artist: Option<&str>,
        title: &str,
    ) -> bool {
        album_key(path, album_artist, artist, title)
            == Some((&self.directory, &self.artist, &self.album))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TagBatchStatus {
    Active,
    Stopped,
    Done,
}

impl TagBatchStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Active => "active",
            Self::Stopped => "stopped",
            Self::Done => "done",
        }
    }
}

impl FromSql for TagBatchStatus {
    fn column_result(value: ValueRef<'_>) -> FromSqlResult<Self> {
        match value.as_str()? {
            "active" => Ok(Self::Active),
            "stopped" => Ok(Self::Stopped),
            "done" => Ok(Self::Done),
            _ => Err(FromSqlError::InvalidType),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TagJobStatus {
    Queued,
    Running,
    Written,
    Unchanged,
    Review,
    Failed,
    Skipped,
}

impl TagJobStatus {
    const ALL: [Self; 7] = [
        Self::Queued,
        Self::Running,
        Self::Written,
        Self::Unchanged,
        Self::Review,
        Self::Failed,
        Self::Skipped,
    ];

    fn as_str(self) -> &'static str {
        match self {
            Self::Queued => "queued",
            Self::Running => "running",
            Self::Written => "written",
            Self::Unchanged => "unchanged",
            Self::Review => "review",
            Self::Failed => "failed",
            Self::Skipped => "skipped",
        }
    }
}

impl std::str::FromStr for TagJobStatus {
    type Err = ();

    fn from_str(status: &str) -> std::result::Result<Self, Self::Err> {
        Self::ALL
            .into_iter()
            .find(|candidate| candidate.as_str() == status)
            .ok_or(())
    }
}

impl FromSql for TagJobStatus {
    fn column_result(value: ValueRef<'_>) -> FromSqlResult<Self> {
        value
            .as_str()?
            .parse()
            .map_err(|()| FromSqlError::InvalidType)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TagJob {
    pub id: i64,
    pub batch_id: i64,
    pub position: i64,
    pub album: TagAlbum,
    pub status: TagJobStatus,
    pub reason: Option<String>,
    pub operation_id: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TagBatchSummary {
    pub id: i64,
    pub created_at: i64,
    pub label: String,
    pub status: TagBatchStatus,
    pub queued: usize,
    pub running: usize,
    pub written: usize,
    pub unchanged: usize,
    pub review: usize,
    pub failed: usize,
    pub skipped: usize,
    pub current_album: Option<TagAlbum>,
}

fn migrated(conn: &Connection) -> rusqlite::Result<bool> {
    conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM pragma_table_info('retag_operations')
                        WHERE name = 'batch_id')",
        [],
        |row| row.get(0),
    )
}

pub(crate) fn migrate(conn: &mut Connection) -> Result<()> {
    // Without it every undoability check scans the whole journal.
    conn.execute_batch(
        "CREATE INDEX IF NOT EXISTS retag_operations_undo ON retag_operations(undo_of)
            WHERE undo_of IS NOT NULL",
    )?;
    if !migrated(conn)? {
        create_tag_queue(conn)?;
    }
    add_cover_columns(conn)?;
    add_cover_published(conn)?;
    // Queueing checks each album's latest job; without it every check scans all jobs.
    conn.execute_batch(
        "CREATE INDEX IF NOT EXISTS tag_jobs_album ON tag_jobs(directory, artist, album, id)",
    )?;
    Ok(())
}

// Added after the queue itself, so databases already past that step need it too.
fn add_cover_columns(conn: &mut Connection) -> Result<()> {
    let present = |conn: &Connection| {
        conn.query_row(
            "SELECT EXISTS (SELECT 1 FROM pragma_table_info('tag_jobs') WHERE name = 'cover_path')",
            [],
            |row| row.get(0),
        )
    };
    if present(conn)? {
        return Ok(());
    }
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    if !present(&tx)? {
        tx.execute_batch(
            "ALTER TABLE tag_jobs ADD COLUMN cover_path TEXT;
             ALTER TABLE tag_jobs ADD COLUMN cover_hash BLOB;",
        )?;
    }
    tx.commit()?;
    Ok(())
}

fn add_cover_published(conn: &mut Connection) -> Result<()> {
    let present = |conn: &Connection| {
        conn.query_row(
            "SELECT EXISTS (SELECT 1 FROM pragma_table_info('tag_jobs') WHERE name = 'cover_published')",
            [],
            |row| row.get(0),
        )
    };
    if present(conn)? {
        return Ok(());
    }
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    if !present(&tx)? {
        // Records made before this column existed were written after publishing.
        tx.execute_batch(
            "ALTER TABLE tag_jobs ADD COLUMN cover_published INTEGER NOT NULL DEFAULT 0;
             UPDATE tag_jobs SET cover_published = 1 WHERE cover_hash IS NOT NULL;",
        )?;
    }
    tx.commit()?;
    Ok(())
}

fn create_tag_queue(conn: &mut Connection) -> Result<()> {
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    if !migrated(&tx)? {
        tx.execute_batch(
            "CREATE TABLE tag_batches (
                id INTEGER PRIMARY KEY,
                created_at INTEGER NOT NULL,
                label TEXT NOT NULL,
                status TEXT NOT NULL CHECK(status IN ('active', 'stopped', 'done'))
            );
            ALTER TABLE retag_operations ADD COLUMN batch_id INTEGER REFERENCES tag_batches(id);
            CREATE INDEX retag_operations_batch ON retag_operations(batch_id)
                WHERE batch_id IS NOT NULL;
            CREATE TABLE tag_jobs (
                id INTEGER PRIMARY KEY,
                batch_id INTEGER NOT NULL REFERENCES tag_batches(id),
                position INTEGER NOT NULL,
                directory TEXT NOT NULL,
                artist TEXT NOT NULL,
                album TEXT NOT NULL,
                status TEXT NOT NULL CHECK(status IN (
                    'queued', 'running', 'written', 'unchanged', 'review', 'failed', 'skipped'
                )),
                reason TEXT,
                operation_id INTEGER REFERENCES retag_operations(id),
                UNIQUE(batch_id, position)
            );
            CREATE UNIQUE INDEX tag_jobs_pending_album ON tag_jobs(directory, artist, album)
                WHERE status IN ('queued', 'running');
            CREATE UNIQUE INDEX tag_jobs_running ON tag_jobs(status) WHERE status = 'running';
            CREATE INDEX tag_jobs_status_order ON tag_jobs(status, batch_id, position);",
        )?;
    }
    tx.commit()?;
    Ok(())
}

impl Library {
    /// Returns the batch ID with the number of jobs inserted, or None if all were duplicates,
    /// plus the number of albums skipped because they were already fixed (unless `force`).
    pub fn create_tag_batch(
        &mut self,
        label: &str,
        albums: &[TagAlbum],
        force: bool,
    ) -> Result<(Option<(i64, usize)>, usize)> {
        if albums.is_empty() {
            return Err(Error::TagQueue("no albums to queue".into()));
        }
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute(
            "INSERT INTO tag_batches (created_at, label, status) VALUES (unixepoch(), ?1, 'active')",
            [label],
        )?;
        let batch = tx.last_insert_rowid();
        let mut position = 0i64;
        let mut done = 0;
        {
            let mut insert = tx.prepare(
                "INSERT INTO tag_jobs (batch_id, position, directory, artist, album, status)
                 VALUES (?1, ?2, ?3, ?4, ?5, 'queued')
                 ON CONFLICT(directory, artist, album) WHERE status IN ('queued', 'running')
                 DO NOTHING",
            )?;
            // ponytail: an album edited by hand after it was fixed stays fixed until --force.
            let mut fixed = tx.prepare(
                "SELECT EXISTS (
                    SELECT 1 FROM (
                        SELECT status, reason, operation_id FROM tag_jobs
                        WHERE directory = ?1 AND artist = ?2 AND album = ?3
                            AND status IN ('written', 'unchanged', 'review', 'failed', 'skipped')
                        ORDER BY id DESC LIMIT 1
                    ) last
                    WHERE last.status = 'unchanged'
                        OR (last.status = 'written' AND last.reason IS NULL AND NOT EXISTS (
                            SELECT 1 FROM retag_operations WHERE undo_of = last.operation_id))
                )",
            )?;
            for album in albums {
                let key = params![album.directory, album.artist, album.album];
                if !force && fixed.query_row(key, |row| row.get(0))? {
                    done += 1;
                    continue;
                }
                position += insert.execute(params![
                    batch,
                    position,
                    album.directory,
                    album.artist,
                    album.album
                ])? as i64;
            }
        }
        if position == 0 {
            tx.rollback()?;
            return Ok((None, done));
        }
        tx.commit()?;
        Ok((Some((batch, position as usize)), done))
    }

    /// Lists the distinct album keys for which the Albums page offers Fix tags.
    pub fn tag_albums(&self) -> Result<Vec<TagAlbum>> {
        let mut query = self.conn.prepare(
            "SELECT path, album_artist, artist, album FROM tracks WHERE album IS NOT NULL",
        )?;
        let mut rows = query.query([])?;
        let mut albums = BTreeSet::new();
        while let Some(row) = rows.next()? {
            let path: String = row.get(0)?;
            let title: String = row.get(3)?;
            let album_artist: Option<String> = row.get(1)?;
            let artist: Option<String> = row.get(2)?;
            if let Some((directory, artist, album)) =
                album_key(&path, album_artist.as_deref(), artist.as_deref(), &title)
            {
                albums.insert(TagAlbum {
                    directory: directory.into(),
                    artist: artist.into(),
                    album: album.into(),
                });
            }
        }
        Ok(albums.into_iter().collect())
    }

    pub fn tag_album_tracks(&self, album: &TagAlbum) -> Result<Vec<Track>> {
        let mut tracks = self.tracks_under(&album.directory)?;
        tracks.retain(|track| {
            album.matches(
                &track.path,
                track.album_artist.as_deref(),
                track.artist.as_deref(),
                track.album.as_deref().unwrap_or_default(),
            )
        });
        Ok(tracks)
    }

    /// The tracks under `directory`, if they all belong to one album key.
    pub fn single_album_tracks(&self, directory: &str) -> Result<Option<Vec<Track>>> {
        let tracks = self.tracks_under(directory)?;
        let mut keys = BTreeSet::new();
        for track in &tracks {
            keys.insert(track.album.as_deref().and_then(|title| {
                album_key(
                    &track.path,
                    track.album_artist.as_deref(),
                    track.artist.as_deref(),
                    title,
                )
            }));
        }
        Ok((keys.len() == 1 && !keys.contains(&None)).then_some(tracks))
    }

    pub fn tag_album_has_unindexed_audio(&self, album: &TagAlbum) -> Result<bool> {
        let mut indexed = self
            .conn
            .prepare_cached("SELECT EXISTS (SELECT 1 FROM tracks WHERE path = ?1)")?;
        // Every track in the key lives here or in one of these disc directories.
        let entries = WalkDir::new(self.root.join(&album.directory))
            .follow_links(true)
            .max_depth(2)
            .into_iter()
            .filter_entry(|entry| {
                entry.depth() != 1
                    || !entry.file_type().is_dir()
                    || entry.file_name().to_str().is_some_and(is_disc_folder)
            });
        for entry in entries {
            let entry = entry?;
            if entry.depth() == 0 && !entry.file_type().is_dir() {
                return Err(Error::InvalidRoot(entry.into_path()));
            }
            if !entry.file_type().is_file() || !is_audio(entry.path()) {
                continue;
            }
            let path = entry
                .path()
                .strip_prefix(&self.root)
                .expect("walk root prefix");
            let Some(path) = path.to_str() else {
                return Ok(true);
            };
            let path = path.replace(std::path::MAIN_SEPARATOR, "/");
            if !indexed.query_row([path], |row| row.get::<_, bool>(0))? {
                return Ok(true);
            }
        }
        Ok(false)
    }

    pub fn claim_tag_job(&mut self) -> Result<Option<TagJob>> {
        // An idle queue must not wait for the write lock a library scan can hold for long.
        if !self.conn.query_row(
            "SELECT EXISTS (SELECT 1 FROM tag_jobs j JOIN tag_batches b ON b.id = j.batch_id
                            WHERE j.status = 'queued' AND b.status = 'active')",
            [],
            |row| row.get(0),
        )? {
            return Ok(None);
        }
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let job = tx.query_row(
            "UPDATE tag_jobs SET status = 'running'
             WHERE id = (
                 SELECT j.id FROM tag_jobs j JOIN tag_batches b ON b.id = j.batch_id
                 WHERE j.status = 'queued' AND b.status = 'active'
                 ORDER BY j.batch_id, j.position LIMIT 1
             ) AND NOT EXISTS (SELECT 1 FROM tag_jobs WHERE status = 'running')
             RETURNING id, batch_id, position, directory, artist, album, status, reason, operation_id",
            [],
            read_job,
        ).optional()?;
        tx.commit()?;
        Ok(job)
    }

    /// Keeps the operation linked at creation. A supplied operation ID must match that link.
    pub fn finish_tag_job(
        &mut self,
        job: i64,
        status: TagJobStatus,
        reason: Option<&str>,
        operation_id: Option<i64>,
    ) -> Result<()> {
        if matches!(status, TagJobStatus::Queued | TagJobStatus::Running) {
            return Err(Error::TagQueue("expected a terminal tag job status".into()));
        }
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let (batch, operation) = running_job(&tx, job)?;
        if operation_id.is_some() && operation_id != operation {
            return Err(Error::TagQueue(
                "operation does not belong to tag job".into(),
            ));
        }
        let journal = job_journal(&tx, operation)?;
        if (status == TagJobStatus::Written) != (journal.written > 0)
            || (journal.conflicts > 0
                && !matches!(status, TagJobStatus::Written | TagJobStatus::Failed))
        {
            return Err(Error::TagQueue(
                "tag job status does not match the journal".into(),
            ));
        }
        tx.execute(
            "UPDATE tag_jobs SET status = ?2, reason = ?3 WHERE id = ?1",
            params![job, status.as_str(), reason],
        )?;
        if status == TagJobStatus::Written {
            rekey_written_job(&tx, job)?;
        }
        complete_batch(&tx, batch)?;
        tx.commit()?;
        Ok(())
    }

    pub fn requeue_tag_job(&mut self, job: i64) -> Result<()> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let (_, operation) = running_job(&tx, job)?;
        if job_journal(&tx, operation)?.has_changes() {
            return Err(Error::TagQueue(
                "tag job already has journaled changes".into(),
            ));
        }
        tx.execute(
            "UPDATE tag_jobs SET status = 'queued', reason = NULL, operation_id = NULL WHERE id = ?1",
            [job],
        )?;
        tx.commit()?;
        Ok(())
    }

    pub fn stop_tag_batch(&mut self, batch: i64) -> Result<()> {
        self.set_tag_batch_status(batch, "active", "stopped")
    }

    pub fn resume_tag_batch(&mut self, batch: i64) -> Result<()> {
        self.set_tag_batch_status(batch, "stopped", "active")
    }

    fn set_tag_batch_status(&mut self, batch: i64, from: &str, to: &str) -> Result<()> {
        if self.conn.execute(
            "UPDATE tag_batches SET status = ?3 WHERE id = ?1 AND status = ?2",
            params![batch, from, to],
        )? == 0
        {
            return Err(Error::TagQueue(format!(
                "tag batch {batch} is missing or not {from}"
            )));
        }
        Ok(())
    }

    pub fn retry_tag_job(&mut self, job: i64) -> Result<()> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let batch: Option<i64> = tx.query_row(
            "UPDATE OR IGNORE tag_jobs SET status = 'queued', reason = NULL, operation_id = NULL
             WHERE id = ?1 AND (status IN ('failed', 'review')
                 OR (status = 'written' AND reason IS NOT NULL))
             RETURNING batch_id",
            [job],
            |row| row.get(0),
        ).optional()?;
        let Some(batch) = batch else {
            return Err(Error::TagQueue(format!("tag job {job} cannot be retried")));
        };
        tx.execute(
            "UPDATE tag_batches SET status = 'active' WHERE id = ?1 AND status = 'done'",
            [batch],
        )?;
        tx.commit()?;
        Ok(())
    }

    fn recover_queue_journals(&mut self) -> Result<()> {
        self.recover_retags()?;
        if self.has_running_retags()? {
            return Err(Error::TagQueue("retag recovery is incomplete".into()));
        }
        Ok(())
    }

    /// Repairs a failed live write before classifying it from its journal.
    pub fn recover_tag_job_outcome(
        &mut self,
        operation: i64,
        failure: &str,
    ) -> Result<(TagJobStatus, Option<String>)> {
        self.recover_queue_journals()?;
        Ok(job_journal(&self.conn, Some(operation))?
            .recovered_outcome()
            .unwrap_or_else(|| (TagJobStatus::Failed, Some(failure.into()))))
    }

    /// Recover before allowing the queue worker to claim another job. The running job is
    /// only settled after the tracks are refreshed and rekeyed, so a failure retries it.
    pub fn recover_tag_jobs(&mut self) -> Result<usize> {
        self.recover_queue_journals()?;
        let updated = self.refresh_retagged_tracks(None)?;
        if !self.conn.query_row(
            "SELECT EXISTS (SELECT 1 FROM tag_jobs WHERE status = 'running')",
            [],
            |row| row.get(0),
        )? {
            return Ok(updated);
        }
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let running = tx
            .query_row(
                "SELECT id, batch_id, operation_id FROM tag_jobs WHERE status = 'running'",
                [],
                |row| Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?, row.get(2)?)),
            )
            .optional()?;
        if let Some((job, batch, operation)) = running {
            // Settling now would key the job by tags that still await a refresh,
            // as when the music drive is offline. Stay running and retry next start.
            if tx.query_row(
                "SELECT EXISTS (SELECT 1 FROM retag_files f JOIN tracks t ON t.path = f.path
                 WHERE f.operation_id = ?1 AND f.status = 'written' AND t.mtime = ?2)",
                params![operation, i64::MIN],
                |row| row.get(0),
            )? {
                return Ok(updated);
            }
            let (status, reason, operation) = job_journal(&tx, operation)?
                .recovered_outcome()
                .map_or((TagJobStatus::Queued, None, None), |(status, reason)| {
                    (status, reason, operation)
                });
            tx.execute(
                "UPDATE tag_jobs SET status = ?2, reason = ?3, operation_id = ?4 WHERE id = ?1",
                params![job, status.as_str(), reason, operation],
            )?;
            if status == TagJobStatus::Written {
                rekey_written_job(&tx, job)?;
            }
            complete_batch(&tx, batch)?;
        }
        tx.commit()?;
        Ok(updated)
    }

    fn tag_batch_query(&self, condition: &str) -> Result<rusqlite::Statement<'_>> {
        Ok(self.conn.prepare(&format!(
            "SELECT b.id, b.created_at, b.label, b.status,
                    count(*) FILTER (WHERE j.status = 'queued'),
                    count(*) FILTER (WHERE j.status = 'running'),
                    count(*) FILTER (WHERE j.status = 'written'),
                    count(*) FILTER (WHERE j.status = 'unchanged'),
                    count(*) FILTER (WHERE j.status = 'review'),
                    count(*) FILTER (WHERE j.status = 'failed'),
                    count(*) FILTER (WHERE j.status = 'skipped'),
                    max(j.directory) FILTER (WHERE j.status = 'running'),
                    max(j.artist) FILTER (WHERE j.status = 'running'),
                    max(j.album) FILTER (WHERE j.status = 'running')
             FROM tag_batches b LEFT JOIN tag_jobs j ON j.batch_id = b.id
             {condition} GROUP BY b.id ORDER BY b.id DESC"
        ))?)
    }

    pub fn tag_batch_summary(&self, batch: i64) -> Result<Option<TagBatchSummary>> {
        Ok(self
            .tag_batch_query("WHERE b.id = ?1")?
            .query_row([batch], read_batch_summary)
            .optional()?)
    }

    pub fn tag_batch_summaries(&self) -> Result<Vec<TagBatchSummary>> {
        let mut query = self.tag_batch_query("")?;
        let rows = query.query_map([], read_batch_summary)?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    pub fn tag_jobs(
        &self,
        batch: i64,
        status: TagJobStatus,
        limit: usize,
        offset: usize,
    ) -> Result<Vec<TagJob>> {
        let mut query = self.conn.prepare(
            "SELECT id, batch_id, position, directory, artist, album, status, reason, operation_id
             FROM tag_jobs WHERE batch_id = ?1 AND status = ?2 ORDER BY position LIMIT ?3 OFFSET ?4",
        )?;
        let rows = query.query_map(
            params![
                batch,
                status.as_str(),
                i64::try_from(limit).unwrap_or(i64::MAX),
                i64::try_from(offset).unwrap_or(i64::MAX)
            ],
            read_job,
        )?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Records an empty finished batch for undoing `batch` and returns it with the
    /// operations to undo, newest first. Undoing in the new batch lets the undo be undone.
    pub fn create_undo_batch(&mut self, batch: i64) -> Result<(i64, Vec<i64>)> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let status: Option<TagBatchStatus> = tx
            .query_row(
                "SELECT status FROM tag_batches WHERE id = ?1",
                [batch],
                |row| row.get(0),
            )
            .optional()?;
        match status {
            None => return Err(Error::TagQueue(format!("tag batch {batch} is missing"))),
            // The worker may be writing into it: it has to be stopped first.
            Some(TagBatchStatus::Active) => {
                return Err(Error::TagQueue(format!("tag batch {batch} is active")));
            }
            Some(_) => {}
        }
        // A stopped batch may still be finishing its last admitted write.
        if tx.query_row(
            "SELECT EXISTS (SELECT 1 FROM tag_jobs WHERE batch_id = ?1 AND status = 'running')",
            [batch],
            |row| row.get(0),
        )? {
            return Err(Error::TagQueue(format!(
                "tag batch {batch} is finishing a write"
            )));
        }
        let covers: bool = tx.query_row(
            "SELECT EXISTS (SELECT 1 FROM tag_jobs WHERE batch_id = ?1 AND cover_published = 1
             AND cover_hash IS NOT NULL)",
            [batch],
            |row| row.get(0),
        )?;
        let operations = {
            let mut query = tx.prepare(&format!(
                "SELECT o.id FROM retag_operations o
                 WHERE o.batch_id = ?1 AND EXISTS (
                     SELECT 1 FROM retag_files f WHERE f.operation_id = o.id AND {RETAG_UNDOABLE})
                 ORDER BY o.id DESC"
            ))?;
            query
                .query_map([batch], |row| row.get(0))?
                .collect::<rusqlite::Result<Vec<i64>>>()?
        };
        if operations.is_empty() && !covers {
            return Err(Error::Retag("nothing to undo".into()));
        }
        tx.execute(
            "INSERT INTO tag_batches (created_at, label, status)
             VALUES (unixepoch(), ?1, 'done')",
            [format!("Undo of batch {batch}")],
        )?;
        let undo = tx.last_insert_rowid();
        tx.commit()?;
        Ok((undo, operations))
    }

    /// Commits a pending cover record before publication. Undo never trashes a pending
    /// cover, because after a crash the file at that path may belong to another tagger.
    pub fn record_tag_cover(&self, job: i64, path: &str, image: &[u8]) -> Result<()> {
        let updated = self.conn.execute(
            "UPDATE tag_jobs SET cover_path = ?2, cover_hash = ?3, cover_published = 0 WHERE id = ?1",
            params![job, path, Sha256::digest(image).as_slice()],
        )?;
        if updated == 0 {
            return Err(Error::TagQueue(format!("tag job {job} is missing")));
        }
        Ok(())
    }

    /// Marks the cover as ours once the worker has published it.
    pub fn publish_tag_cover(&self, job: i64) -> Result<()> {
        self.conn.execute(
            "UPDATE tag_jobs SET cover_published = 1 WHERE id = ?1 AND cover_hash IS NOT NULL",
            [job],
        )?;
        Ok(())
    }

    pub fn clear_tag_cover(&self, job: i64) -> Result<()> {
        self.conn.execute(
            "UPDATE tag_jobs SET cover_path = NULL, cover_hash = NULL, cover_published = 0 WHERE id = ?1",
            [job],
        )?;
        Ok(())
    }

    /// The covers of a batch that undo will trash, or with `kept` those undo left in place.
    pub fn tag_batch_covers(&self, batch: i64, kept: bool) -> Result<Vec<String>> {
        let mut query = self.conn.prepare(
            "SELECT cover_path FROM tag_jobs WHERE batch_id = ?1 AND cover_path IS NOT NULL
             AND (cover_hash IS NULL) = ?2 AND (?2 OR cover_published = 1) ORDER BY position",
        )?;
        let rows = query.query_map(params![batch, kept], |row| row.get(0))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Trashes unchanged covers of `batch`, reports unsafe or changed covers as kept,
    /// and clears records for missing covers.
    // ponytail: undoing the undo does not bring a trashed cover back.
    pub fn trash_tag_covers(
        &self,
        batch: i64,
        trash: &dyn Fn(&Path) -> io::Result<()>,
    ) -> Result<()> {
        let mut query = self.conn.prepare(
            "SELECT id, cover_path, cover_hash, cover_published FROM tag_jobs
             WHERE batch_id = ?1 AND cover_hash IS NOT NULL",
        )?;
        let covers = query
            .query_map([batch], |row| {
                Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
            })?
            .collect::<rusqlite::Result<Vec<(i64, String, Vec<u8>, bool)>>>()?;
        for (job, path, hash, published) in covers {
            if !published {
                self.clear_tag_cover(job)?;
                continue;
            }
            let relative = Path::new(&path);
            let file = self.root.join(relative);
            let clear = match cover_metadata(&self.root, relative) {
                Err(error) if error.kind() == io::ErrorKind::NotFound => true,
                Ok(Some(before)) => {
                    cover_unchanged(&self.root, relative, &file, &before, &hash)
                        // ponytail: the path is resolved again between the check and `gio trash`;
                        // trashing through an open handle would close that race.
                        && trash(&file).is_ok()
                }
                _ => false,
            };
            if clear {
                self.clear_tag_cover(job)?;
            } else {
                self.conn
                    .execute("UPDATE tag_jobs SET cover_hash = NULL WHERE id = ?1", [job])?;
            }
        }
        Ok(())
    }

    /// Returns None if the operation has nothing left to undo, as after a repeated undo.
    pub fn undo_batch_operation(&mut self, operation: i64, batch: i64) -> Result<Option<i64>> {
        match self.undo_retag_in(operation, Some(batch)) {
            Err(Error::Retag(reason)) if reason == "nothing to undo" => Ok(None),
            result => result.map(Some),
        }
    }

    /// Includes earlier attempts and orders operations newest first for undo.
    pub fn tag_batch_operations(&self, batch: i64) -> Result<Vec<i64>> {
        let mut query = self
            .conn
            .prepare("SELECT id FROM retag_operations WHERE batch_id = ?1 ORDER BY id DESC")?;
        let rows = query.query_map([batch], |row| row.get(0))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }
}

// Check each directory before descending so even a dangling symlink is treated as kept.
fn cover_metadata(root: &Path, relative: &Path) -> io::Result<Option<fs::Metadata>> {
    let mut path = root.to_owned();
    let mut components = relative.components().peekable();
    while let Some(Component::Normal(name)) = components.next() {
        path.push(name);
        let metadata = path.symlink_metadata()?;
        if components.peek().is_none() {
            return Ok(metadata.is_file().then_some(metadata));
        }
        if !metadata.is_dir() {
            break;
        }
    }
    Ok(None)
}

fn cover_unchanged(
    root: &Path,
    relative: &Path,
    path: &Path,
    before: &fs::Metadata,
    hash: &[u8],
) -> bool {
    (|| -> io::Result<bool> {
        let mut file = fs::File::open(path)?;
        let opened = file.metadata()?;
        if !same_cover_metadata(before, &opened) {
            return Ok(false);
        }
        let mut bytes = Vec::new();
        file.read_to_end(&mut bytes)?;
        if Sha256::digest(bytes)[..] != *hash {
            return Ok(false);
        }
        Ok(cover_metadata(root, relative)?
            .is_some_and(|after| same_cover_metadata(&opened, &after)))
    })()
    .unwrap_or(false)
}

fn same_cover_metadata(before: &fs::Metadata, after: &fs::Metadata) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if (
            before.dev(),
            before.ino(),
            before.ctime(),
            before.ctime_nsec(),
        ) != (after.dev(), after.ino(), after.ctime(), after.ctime_nsec())
        {
            return false;
        }
    }
    before.len() == after.len()
        && matches!((before.modified(), after.modified()), (Ok(a), Ok(b)) if a == b)
}

fn read_batch_summary(row: &Row<'_>) -> rusqlite::Result<TagBatchSummary> {
    let current_album = match row.get(11)? {
        Some(directory) => Some(TagAlbum {
            directory,
            artist: row.get(12)?,
            album: row.get(13)?,
        }),
        None => None,
    };
    Ok(TagBatchSummary {
        id: row.get(0)?,
        created_at: row.get(1)?,
        label: row.get(2)?,
        status: row.get(3)?,
        queued: row.get::<_, i64>(4)? as usize,
        running: row.get::<_, i64>(5)? as usize,
        written: row.get::<_, i64>(6)? as usize,
        unchanged: row.get::<_, i64>(7)? as usize,
        review: row.get::<_, i64>(8)? as usize,
        failed: row.get::<_, i64>(9)? as usize,
        skipped: row.get::<_, i64>(10)? as usize,
        current_album,
    })
}

fn read_job(row: &Row<'_>) -> rusqlite::Result<TagJob> {
    Ok(TagJob {
        id: row.get(0)?,
        batch_id: row.get(1)?,
        position: row.get(2)?,
        album: TagAlbum {
            directory: row.get(3)?,
            artist: row.get(4)?,
            album: row.get(5)?,
        },
        status: row.get(6)?,
        reason: row.get(7)?,
        operation_id: row.get(8)?,
    })
}

pub(crate) fn running_job(conn: &Connection, job: i64) -> Result<(i64, Option<i64>)> {
    conn.query_row(
        "SELECT batch_id, operation_id FROM tag_jobs WHERE id = ?1 AND status = 'running'",
        [job],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )
    .optional()?
    .ok_or_else(|| Error::TagQueue(format!("tag job {job} is missing or not running")))
}

fn complete_batch(conn: &Connection, batch: i64) -> rusqlite::Result<()> {
    conn.execute(
        "UPDATE tag_batches SET status = 'done' WHERE id = ?1
         AND NOT EXISTS (SELECT 1 FROM tag_jobs WHERE batch_id = ?1 AND status IN ('queued', 'running'))",
        [batch],
    )?;
    Ok(())
}

#[derive(Default)]
struct JobJournal {
    written: i64,
    skipped: i64,
    conflicts: i64,
    skip_reason: Option<String>,
}

impl JobJournal {
    fn has_changes(&self) -> bool {
        self.written > 0 || self.conflicts > 0
    }

    fn recovered_outcome(self) -> Option<(TagJobStatus, Option<String>)> {
        if self.written > 0 {
            let reason = (self.skipped > 0 || self.conflicts > 0)
                .then(|| "tag operation wrote only some files before interruption".into());
            Some((TagJobStatus::Written, reason))
        } else if self.conflicts > 0 {
            Some((
                TagJobStatus::Failed,
                Some("tag operation has recovery conflicts".into()),
            ))
        } else {
            self.skip_reason.map(|reason| {
                let reason = if reason == "in use" {
                    "some files were in use".into()
                } else {
                    reason
                };
                (TagJobStatus::Failed, Some(reason))
            })
        }
    }
}

fn job_journal(conn: &Connection, operation: Option<i64>) -> Result<JobJournal> {
    let Some(operation) = operation else {
        return Ok(JobJournal::default());
    };
    conn.query_row(
        "SELECT count(*) FILTER (WHERE f.status = 'written'),
                count(*) FILTER (WHERE f.status = 'skipped'),
                count(*) FILTER (WHERE f.status = 'conflict'),
                min(coalesce(f.reason, 'some files could not be written'))
                    FILTER (WHERE f.status = 'skipped' AND f.reason IS NOT ?2)
         FROM retag_operations o LEFT JOIN retag_files f ON f.operation_id = o.id
         WHERE o.id = ?1 AND o.status = 'done' GROUP BY o.id",
        params![operation, INTERRUPTED],
        |row| {
            Ok(JobJournal {
                written: row.get(0)?,
                skipped: row.get(1)?,
                conflicts: row.get(2)?,
                skip_reason: row.get(3)?,
            })
        },
    )
    .optional()?
    .ok_or_else(|| Error::TagQueue(format!("tag operation {operation} is still unresolved")))
}

/// The worker often corrects the album title or artist, and `tag_albums` keys
/// albums by their current tags, so the job must follow the rename to be found again.
fn rekey_written_job(conn: &Connection, job: i64) -> Result<()> {
    let mut query = conn.prepare(
        "SELECT t.path, t.album_artist, t.artist, t.album
         FROM tag_jobs j
         JOIN retag_files f ON f.operation_id = j.operation_id AND f.status = 'written'
         JOIN tracks t ON t.path = f.path
         WHERE j.id = ?1 AND t.album IS NOT NULL",
    )?;
    let mut rows = query.query([job])?;
    let mut keys = BTreeSet::new();
    while let Some(row) = rows.next()? {
        let path: String = row.get(0)?;
        let album_artist: Option<String> = row.get(1)?;
        let artist: Option<String> = row.get(2)?;
        let title: String = row.get(3)?;
        keys.insert(
            album_key(&path, album_artist.as_deref(), artist.as_deref(), &title).map(
                |(directory, artist, album)| {
                    (directory.to_owned(), artist.to_owned(), album.to_owned())
                },
            ),
        );
    }
    // ponytail: files that disagree keep the queued key instead of guessing one.
    if let (1, Some(Some((directory, artist, album)))) = (keys.len(), keys.pop_first()) {
        conn.execute(
            "UPDATE tag_jobs SET directory = ?2, artist = ?3, album = ?4 WHERE id = ?1",
            params![job, directory, artist, album],
        )?;
    }
    Ok(())
}

fn album_key<'a>(
    path: &'a str,
    album_artist: Option<&'a str>,
    artist: Option<&'a str>,
    title: &'a str,
) -> Option<(&'a str, &'a str, &'a str)> {
    let directory = album_directory(path);
    let title = title.trim();
    let artist = album_artist
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| artist.unwrap_or_default().trim());
    (!directory.is_empty() && !title.is_empty()).then_some((directory, artist, title))
}

// Match the Albums page's grouping of per-disc folders.
fn album_directory(path: &str) -> &str {
    let directory = path.rsplit_once('/').map_or("", |(directory, _)| directory);
    let Some((parent, last)) = directory.rsplit_once('/') else {
        return directory;
    };
    if is_disc_folder(last) {
        parent
    } else {
        directory
    }
}

fn is_disc_folder(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    ["cd", "disc", "disk"].iter().any(|prefix| {
        lower.strip_prefix(prefix).is_some_and(|rest| {
            let rest = rest.trim();
            !rest.is_empty() && rest.bytes().all(|byte| byte.is_ascii_digit())
        })
    })
}

#[cfg(test)]
mod tests;
