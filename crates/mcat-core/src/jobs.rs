use std::collections::BTreeSet;

use rusqlite::{
    Connection, OptionalExtension, Row, TransactionBehavior, params,
    types::{FromSql, FromSqlError, FromSqlResult, ValueRef},
};

use crate::{Error, Library, Result};

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct TagAlbum {
    pub directory: String,
    pub artist: String,
    pub album: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TagBatchStatus {
    Active,
    Stopped,
    Done,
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

impl FromSql for TagJobStatus {
    fn column_result(value: ValueRef<'_>) -> FromSqlResult<Self> {
        let status = value.as_str()?;
        Self::ALL
            .into_iter()
            .find(|candidate| candidate.as_str() == status)
            .ok_or(FromSqlError::InvalidType)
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

pub(crate) fn migrate(conn: &mut Connection) -> Result<()> {
    fn migrated(conn: &Connection) -> rusqlite::Result<bool> {
        conn.query_row(
            "SELECT EXISTS (SELECT 1 FROM pragma_table_info('retag_operations')
                            WHERE name = 'batch_id')",
            [],
            |row| row.get(0),
        )
    }

    if migrated(conn)? {
        return Ok(());
    }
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
    /// Returns None when every requested album already has a queued or running job.
    pub fn create_tag_batch(&mut self, label: &str, albums: &[TagAlbum]) -> Result<Option<i64>> {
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
        {
            let mut insert = tx.prepare(
                "INSERT INTO tag_jobs (batch_id, position, directory, artist, album, status)
                 VALUES (?1, ?2, ?3, ?4, ?5, 'queued')
                 ON CONFLICT(directory, artist, album) WHERE status IN ('queued', 'running')
                 DO NOTHING",
            )?;
            for album in albums {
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
            return Ok(None);
        }
        tx.commit()?;
        Ok(Some(batch))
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
            let directory = album_directory(&path);
            let title: String = row.get(3)?;
            let album = title.trim();
            if directory.is_empty() || album.is_empty() {
                continue;
            }
            let album_artist: Option<String> = row.get(1)?;
            let artist: Option<String> = row.get(2)?;
            let artist = album_artist
                .as_deref()
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .unwrap_or_else(|| artist.as_deref().unwrap_or_default().trim());
            albums.insert(TagAlbum {
                directory: directory.into(),
                artist: artist.into(),
                album: album.into(),
            });
        }
        Ok(albums.into_iter().collect())
    }

    pub fn claim_tag_job(&mut self) -> Result<Option<TagJob>> {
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
        if (status == TagJobStatus::Written && journal.written == 0)
            || (!matches!(status, TagJobStatus::Written | TagJobStatus::Failed)
                && journal.has_changes())
        {
            return Err(Error::TagQueue(
                "tag job status does not match the journal".into(),
            ));
        }
        tx.execute(
            "UPDATE tag_jobs SET status = ?2, reason = ?3 WHERE id = ?1",
            params![job, status.as_str(), reason],
        )?;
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
             WHERE id = ?1 AND status IN ('failed', 'review')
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

    /// Call once at startup, before starting the queue worker.
    pub fn recover_tag_jobs(&mut self) -> Result<()> {
        self.recover_retags()?;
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
            let journal = job_journal(&tx, operation)?;
            let (status, reason, operation) = if journal.written > 0 {
                let reason = (journal.skipped > 0 || journal.conflicts > 0)
                    .then_some("tag operation wrote only some files before interruption");
                (TagJobStatus::Written, reason, operation)
            } else if journal.conflicts > 0 {
                (
                    TagJobStatus::Failed,
                    Some("tag operation has recovery conflicts"),
                    operation,
                )
            } else {
                (TagJobStatus::Queued, None, None)
            };
            tx.execute(
                "UPDATE tag_jobs SET status = ?2, reason = ?3, operation_id = ?4 WHERE id = ?1",
                params![job, status.as_str(), reason, operation],
            )?;
            complete_batch(&tx, batch)?;
        }
        tx.commit()?;
        Ok(())
    }

    pub fn tag_batch_summary(&self, batch: i64) -> Result<Option<TagBatchSummary>> {
        Ok(self
            .conn
            .query_row(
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
             WHERE b.id = ?1 GROUP BY b.id",
                [batch],
                |row| {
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
                },
            )
            .optional()?)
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

    /// Includes earlier attempts and orders operations newest first for undo.
    pub fn tag_batch_operations(&self, batch: i64) -> Result<Vec<i64>> {
        let mut query = self
            .conn
            .prepare("SELECT id FROM retag_operations WHERE batch_id = ?1 ORDER BY id DESC")?;
        let rows = query.query_map([batch], |row| row.get(0))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }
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
}

impl JobJournal {
    fn has_changes(&self) -> bool {
        self.written > 0 || self.conflicts > 0
    }
}

fn job_journal(conn: &Connection, operation: Option<i64>) -> Result<JobJournal> {
    let Some(operation) = operation else {
        return Ok(JobJournal::default());
    };
    conn.query_row(
        "SELECT count(*) FILTER (WHERE f.status = 'written'),
                count(*) FILTER (WHERE f.status = 'skipped'),
                count(*) FILTER (WHERE f.status = 'conflict')
         FROM retag_operations o LEFT JOIN retag_files f ON f.operation_id = o.id
         WHERE o.id = ?1 AND o.status = 'done' GROUP BY o.id",
        [operation],
        |row| {
            Ok(JobJournal {
                written: row.get(0)?,
                skipped: row.get(1)?,
                conflicts: row.get(2)?,
            })
        },
    )
    .optional()?
    .ok_or_else(|| Error::TagQueue(format!("tag operation {operation} is still unresolved")))
}

// Match the Albums page's grouping of per-disc folders.
fn album_directory(path: &str) -> &str {
    let directory = path.rsplit_once('/').map_or("", |(directory, _)| directory);
    let Some((parent, last)) = directory.rsplit_once('/') else {
        return directory;
    };
    let lower = last.to_ascii_lowercase();
    let is_disc = ["cd", "disc", "disk"].iter().any(|prefix| {
        lower.strip_prefix(prefix).is_some_and(|rest| {
            let rest = rest.trim();
            !rest.is_empty() && rest.bytes().all(|byte| byte.is_ascii_digit())
        })
    });
    if is_disc { parent } else { directory }
}

#[cfg(test)]
mod tests;
