//! Journal, verify and replace library files when editing their tags.

use std::{
    collections::{BTreeMap, BTreeSet},
    fs::{self, File, Metadata as FileMetadata, OpenOptions},
    io::{self, BufReader, Cursor, Read, Seek, SeekFrom, Write},
    path::{Component, Path, PathBuf},
};

use lofty::{
    config::{ParseOptions, ParsingMode, WriteOptions},
    file::{AudioFile, FileType, TaggedFileExt},
    mp4::{AtomIdent, Ilst, Mp4File},
    probe::Probe,
    tag::{ItemKey, ItemValue, Tag, TagExt, TagItem, TagType},
};
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use sha2::{Digest, Sha256};
use symphonia::{
    core::{codecs::CodecParameters, formats::probe::Hint, io::MediaSourceStream},
    default::get_probe,
};

use crate::{
    Error, Library,
    dupes::{file_metadata, hash_file, unchanged},
    library::Result as LibraryResult,
    tagger::{Release, Track},
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Field {
    Title,
    Artist,
    Album,
    AlbumArtist,
    Date,
    Year,
    Track,
    Disc,
    ReleaseId,
    ReleaseGroupId,
    RecordingId,
    ReleaseTrackId,
}

impl Field {
    const NAMES: [(&'static str, Self); 12] = [
        ("title", Self::Title),
        ("artist", Self::Artist),
        ("album", Self::Album),
        ("album_artist", Self::AlbumArtist),
        ("date", Self::Date),
        ("year", Self::Year),
        ("track", Self::Track),
        ("disc", Self::Disc),
        ("release_id", Self::ReleaseId),
        ("release_group_id", Self::ReleaseGroupId),
        ("recording_id", Self::RecordingId),
        ("release_track_id", Self::ReleaseTrackId),
    ];

    const MAPPING: [(Self, ItemKey); 12] = [
        (Self::Title, ItemKey::TrackTitle),
        (Self::Artist, ItemKey::TrackArtist),
        (Self::Album, ItemKey::AlbumTitle),
        (Self::AlbumArtist, ItemKey::AlbumArtist),
        (Self::Date, ItemKey::RecordingDate),
        (Self::Year, ItemKey::Year),
        (Self::Track, ItemKey::TrackNumber),
        (Self::Disc, ItemKey::DiscNumber),
        (Self::ReleaseId, ItemKey::MusicBrainzReleaseId),
        (Self::ReleaseGroupId, ItemKey::MusicBrainzReleaseGroupId),
        (Self::RecordingId, ItemKey::MusicBrainzRecordingId),
        (Self::ReleaseTrackId, ItemKey::MusicBrainzTrackId),
    ];

    fn key(self) -> ItemKey {
        let (field, key) = Self::MAPPING[self as usize];
        debug_assert_eq!(field, self);
        key
    }

    fn total(self) -> Option<ItemKey> {
        match self {
            Self::Track => Some(ItemKey::TrackTotal),
            Self::Disc => Some(ItemKey::DiscTotal),
            _ => None,
        }
    }
}

pub type Values = BTreeMap<Field, Vec<String>>;

#[derive(Debug)]
pub struct Prepared {
    pub original: Values,
    pub hash_before: [u8; 32],
    pub hash_after: [u8; 32],
}

#[derive(Debug, thiserror::Error)]
pub enum Refusal {
    #[error("Unsupported audio format")]
    UnsupportedFormat,
    #[error("Unsupported primary tag")]
    UnsupportedTag,
    #[error("Unsupported MP4 metadata")]
    UnsupportedMp4Metadata,
    #[error("Source must be a regular file with one link")]
    UnsafeSource,
    #[error("read-only file")]
    ReadOnly,
    #[cfg(unix)]
    #[error("cannot keep the file's owner")]
    Owner,
    #[error("Unreadable tags or audio")]
    Unreadable,
    #[error("Tag write failed")]
    Write,
    #[error("Verification failed")]
    Verification,
    #[error("I/O error: {0}")]
    Io(#[from] io::Error),
}

/// Reads all editable values, including repeated values in their stored order.
pub fn read_values(path: &Path) -> Result<Values, Refusal> {
    Ok(read(path)?.values())
}

enum Metadata {
    Raw(RawTag, u64),
    Mp4(Mp4File),
}

impl Metadata {
    fn values(&self) -> Values {
        match self {
            Self::Raw(tag, _) => tag.values(),
            Self::Mp4(file) => mp4_values(file),
        }
    }
}

fn strict() -> ParseOptions {
    ParseOptions::new().parsing_mode(ParsingMode::Strict)
}

fn read(path: &Path) -> Result<Metadata, Refusal> {
    let mut file = BufReader::new(File::open(path)?);
    let len = file.get_ref().metadata()?.len();
    let (version, flags, end) = id3_header(&mut file, len)?;
    file.seek(SeekFrom::Start(end))?;
    let magic = if len - end >= 4 {
        read_array(&mut file)?
    } else {
        [0; 4]
    };
    if &magic == b"fLaC" {
        let blocks = FlacTag::read(&mut file, len)?;
        let audio = file.stream_position()?;
        file.rewind()?;
        return Ok(Metadata::Raw(
            RawTag::Flac(read_bytes(&mut file, end as usize)?, blocks),
            audio,
        ));
    }
    let kind = if (&magic == b"RIFF" && riff_mp3(&mut file, len)?)
        || (end != 0 && !matches!(&magic, b"MAC " | b"MPCK" | b"OggS" | b"RIFF"))
    {
        if end == 0 {
            return Err(Refusal::UnsupportedFormat);
        }
        FileType::Mpeg
    } else {
        file.rewind()?;
        Probe::new(&mut file)
            .options(strict())
            .guess_file_type()?
            .file_type()
            .ok_or(Refusal::Unreadable)?
    };
    match kind {
        FileType::Mpeg => {
            if end == 0 && has_legacy_tag(&mut file, len)? {
                return Err(Refusal::UnsupportedTag);
            }
            if flags != 0 || !matches!(version, [3, 0] | [4, 0]) {
                return Err(Refusal::UnsupportedTag);
            }
            file.seek(SeekFrom::Start(if end == 0 { 0 } else { 10 }))?;
            let frames = Id3Tag::read(&mut file, version[0], end)?;
            Ok(Metadata::Raw(RawTag::Id3(frames), end))
        }
        FileType::Mp4 => {
            check_mp4(path)?;
            Ok(Metadata::Mp4(read_mp4(path)?))
        }
        _ => Err(Refusal::UnsupportedFormat),
    }
}

/// Creates a new, synced copy and removes it if writing or verification fails.
pub fn prepare(source: &Path, temp: &Path, new: &Values) -> Result<Prepared, Refusal> {
    prepare_copy(source, temp, new).map(|(prepared, _)| prepared)
}

/// `file_metadata` accepts only canonical paths, but the music folder may be reached through
/// a link, and on Windows canonical paths have their own prefix.
fn resolve_parent(path: &Path) -> io::Result<PathBuf> {
    let path = std::path::absolute(path)?;
    let (Some(parent), Some(name)) = (path.parent(), path.file_name()) else {
        return Err(io::ErrorKind::InvalidInput.into());
    };
    Ok(parent.canonicalize()?.join(name))
}

fn prepare_copy(
    source: &Path,
    temp: &Path,
    new: &Values,
) -> Result<(Prepared, FileMetadata), Refusal> {
    let source = resolve_parent(source)?;
    let metadata = file_metadata(&source)?.ok_or(Refusal::UnsafeSource)?;
    if metadata.permissions().readonly() {
        return Err(Refusal::ReadOnly);
    }
    match OpenOptions::new().write(true).open(&source) {
        Ok(_) => {}
        Err(error) if error.kind() == io::ErrorKind::PermissionDenied => {
            return Err(Refusal::ReadOnly);
        }
        Err(error) => return Err(error.into()),
    }
    let temp = &resolve_parent(temp)?;
    let mut options = OpenOptions::new();
    options.read(true).write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut copy = options.open(temp)?;
    let result = (|| {
        let hash_before = hash_file(&source)?;
        let old = read(&source)?;
        let before = old.values();
        let original = new
            .keys()
            .map(|field| (*field, before[field].clone()))
            .collect();
        let is_mp4 = matches!(old, Metadata::Mp4(_));
        let actual = match old {
            Metadata::Raw(tag, audio) => {
                let mut input = File::open(&source)?;
                if !new.is_empty() {
                    let edited = tag.edited(new)?;
                    tag.check_restore_size(&original)?;
                    edited.write(&mut copy)?;
                    input.seek(SeekFrom::Start(audio))?;
                }
                io::copy(&mut input, &mut copy)?;
                let Metadata::Raw(after, new_audio) = read(temp)? else {
                    return Err(Refusal::Verification);
                };
                if !tag.preserves(&after, new)?
                    || !same_audio(&source, audio, temp, new_audio)?
                    || !independent_text(&source, File::open(temp)?, &tag, new)
                {
                    return Err(Refusal::Verification);
                }
                if !new.is_empty() {
                    let restored = after.edited(&original).map_err(|_| Refusal::Verification)?;
                    let mut bytes = Vec::new();
                    restored
                        .write(&mut bytes)
                        .map_err(|_| Refusal::Verification)?;
                    if matches!(restored, RawTag::Id3(_)) {
                        // The independent MPEG reader seeks back for footer tags even without audio properties.
                        bytes.extend([0; 131]);
                    }
                    if restored.values() != before
                        || !independent_text(temp, Cursor::new(bytes), &restored, &original)
                    {
                        return Err(Refusal::Verification);
                    }
                }
                after.values()
            }
            Metadata::Mp4(old) => {
                io::copy(&mut File::open(&source)?, &mut copy)?;
                edit_mp4(temp, &mut copy, old, new)?
            }
        };
        if actual.iter().any(|(field, value)| {
            let expected = new.get(field).unwrap_or(&before[field]);
            value != expected && !(is_mp4 && *value == mp4_list(*field, expected))
        }) || hash_file(&source)? != hash_before
        {
            return Err(Refusal::Verification);
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::{MetadataExt, fchown};
            use xattr::FileExt;

            let current = copy.metadata()?;
            if (metadata.uid(), metadata.gid()) != (current.uid(), current.gid()) {
                fchown(&copy, Some(metadata.uid()), Some(metadata.gid()))
                    .map_err(|_| Refusal::Owner)?;
            }
            let input = File::open(&source)?;
            match input.list_xattr() {
                Ok(names) => {
                    for name in names {
                        let result = input.get_xattr(&name).and_then(|value| {
                            let value = value.ok_or(io::ErrorKind::NotFound)?;
                            copy.set_xattr(&name, &value)
                        });
                        let required = if cfg!(target_os = "macos") {
                            name != "com.apple.provenance" && name != "com.apple.quarantine"
                        } else {
                            name.as_encoded_bytes().starts_with(b"user.")
                                || (cfg!(target_os = "linux") && name == "system.posix_acl_access")
                        };
                        if required {
                            result?;
                        }
                    }
                }
                Err(error) if error.kind() == io::ErrorKind::Unsupported => {}
                Err(error) => return Err(error.into()),
            }
            #[cfg(target_os = "linux")]
            {
                let acl = |file: &File| match file.get_xattr("system.posix_acl_access") {
                    Err(error) if error.kind() == io::ErrorKind::Unsupported => Ok(None),
                    result => result,
                };
                if acl(&copy)?.is_some() && acl(&input)?.is_none() {
                    copy.remove_xattr("system.posix_acl_access")?;
                }
            }
        }
        // Changing ownership can clear mode bits, and copying an ACL can change them.
        copy.set_permissions(metadata.permissions())?;
        copy.sync_all()?;
        let copied = copy.metadata()?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            if copied.mode() != metadata.mode() {
                return Err(Refusal::Verification);
            }
        }
        let prepared = Prepared {
            original,
            hash_before,
            hash_after: hash_file(temp)?,
        };
        if !unchanged(temp, &copied) {
            return Err(Refusal::Verification);
        }
        Ok((prepared, copied))
    })();
    drop(copy);
    if result.is_err() {
        fs::remove_file(temp)?;
        sync_retag_parent(temp)?;
    }
    result
}

#[derive(Debug)]
pub struct Staged {
    operation: i64,
    path: String,
    source: PathBuf,
    temp: PathBuf,
    before: FileMetadata,
    copy: FileMetadata,
    hash_after: [u8; 32],
}

#[derive(Debug, PartialEq, Eq)]
pub struct RetagChange {
    pub id: i64,
    pub created_at: i64,
    pub status: String,
    pub release_mbid: String,
    pub label: String,
    pub undo_of: Option<i64>,
    pub pending: usize,
    pub written: usize,
    pub skipped: usize,
    pub conflict: usize,
    pub can_undo: bool,
    pub undoable: usize,
}

#[derive(Debug, PartialEq, Eq)]
pub struct RetagFile {
    pub path: String,
    pub original_tags: Option<Values>,
    pub new_tags: Values,
    pub hash_before: Option<[u8; 32]>,
    pub hash_after: Option<[u8; 32]>,
    pub status: String,
    pub reason: Option<String>,
    pub can_undo: bool,
}

const MISSING_AFTER_INTERRUPTION: &str = "missing after interruption";
pub(crate) const INTERRUPTED: &str = "interrupted";
pub(crate) const RETAG_UNDOABLE: &str =
    "o.status = 'done' AND f.hash_after IS NOT NULL AND f.original_tags IS NOT NULL
     AND (f.status = 'written'
          OR (f.status = 'conflict' AND f.reason = 'missing after interruption'))
     AND NOT EXISTS (
         SELECT 1 FROM retag_operations undo
         JOIN retag_files u ON u.operation_id = undo.id
         WHERE undo.undo_of = o.id AND u.path = f.path AND u.status = 'written'
     )";

impl Library {
    pub fn create_retag(
        &mut self,
        release_mbid: &str,
        label: &str,
        files: &[(String, Values)],
    ) -> LibraryResult<i64> {
        self.create_retag_operation(release_mbid, label, files, None)
    }

    /// Links the operation before any files can be changed so startup can recover the job.
    pub fn create_tag_job_retag(
        &mut self,
        job: i64,
        release_mbid: &str,
        label: &str,
        files: &[(String, Values)],
    ) -> LibraryResult<i64> {
        self.create_retag_operation(release_mbid, label, files, Some(job))
    }

    fn create_retag_operation(
        &mut self,
        release_mbid: &str,
        label: &str,
        files: &[(String, Values)],
        job: Option<i64>,
    ) -> LibraryResult<i64> {
        if files.is_empty() {
            return Err(Error::Retag("no files to retag".into()));
        }
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let batch = if let Some(job) = job {
            let (batch, operation) = crate::jobs::running_job(&tx, job)?;
            if operation.is_some() {
                return Err(Error::TagQueue(format!(
                    "tag job {job} already has an operation"
                )));
            }
            Some(batch)
        } else {
            None
        };
        tx.execute(
            "INSERT INTO retag_operations (created_at, status, release_mbid, label, batch_id)
             VALUES (unixepoch(), 'running', ?1, ?2, ?3)",
            params![release_mbid, label, batch],
        )?;
        let operation = tx.last_insert_rowid();
        if let Some(job) = job {
            tx.execute(
                "UPDATE tag_jobs SET operation_id = ?2 WHERE id = ?1",
                params![job, operation],
            )?;
        }
        for (path, values) in files {
            validate_retag_path(path)?;
            tx.execute(
                "INSERT INTO retag_files (operation_id, path, new_tags, status)
                 VALUES (?1, ?2, ?3, 'pending')",
                params![operation, path, encode_tags(values)?],
            )?;
        }
        tx.commit()?;
        Ok(operation)
    }

    pub fn stage_retag(
        &mut self,
        operation: i64,
        path: &str,
        expected: Option<&FileMetadata>,
    ) -> LibraryResult<Option<Staged>> {
        validate_retag_path(path)?;
        let source = self.root.canonicalize()?.join(path);
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let (new_tags, mut undo_hash, position, undo_source_reason) = tx.query_row(
            "SELECT f.new_tags, f.hash_before,
                    (SELECT count(*) FROM retag_files
                     WHERE operation_id = f.operation_id AND rowid < f.rowid),
                    original.reason
             FROM retag_files f JOIN retag_operations o ON o.id = f.operation_id
             LEFT JOIN retag_files original ON original.operation_id = o.undo_of
                                           AND original.path = f.path
             WHERE o.id = ?1 AND f.path = ?2 AND o.status = 'running'
                 AND f.status = 'pending' AND f.hash_after IS NULL",
            params![operation, path],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, Option<[u8; 32]>>(1)?,
                    row.get::<_, i64>(2)?,
                    row.get::<_, Option<String>>(3)?,
                ))
            },
        )?;
        let new = decode_tags(&new_tags)?;
        let temp = retag_temp(&source, operation, position);
        let refuse = |tx: rusqlite::Transaction<'_>, status, reason: &str| {
            set_retag_result(&tx, operation, path, status, Some(reason))?;
            tx.commit()?;
            Ok(None)
        };

        let metadata = file_metadata(&source);
        if expected.is_some_and(|before| !unchanged(&source, before)) {
            return refuse(tx, "skipped", "changed since the search");
        }
        let conflict = "changed since it was written";
        let before = match metadata {
            Ok(Some(before)) => before,
            Ok(None) if undo_hash.is_some() => return refuse(tx, "conflict", conflict),
            Ok(None) => return refuse(tx, "skipped", &Refusal::UnsafeSource.to_string()),
            Err(error) if undo_hash.is_some() && error.kind() == io::ErrorKind::NotFound => {
                return refuse(tx, "conflict", conflict);
            }
            Err(error) => return refuse(tx, "skipped", &Refusal::Io(error).to_string()),
        };
        if let Some(expected_hash) = undo_hash {
            match hash_file(&source) {
                Ok(actual)
                    if actual == expected_hash
                        || (undo_source_reason.as_deref() != Some(MISSING_AFTER_INTERRUPTION)
                            && undone_to(&tx, path, actual, expected_hash)?) =>
                {
                    undo_hash = Some(actual);
                }
                Ok(_) => return refuse(tx, "conflict", conflict),
                Err(error) if error.kind() == io::ErrorKind::NotFound => {
                    return refuse(tx, "conflict", conflict);
                }
                Err(error) => return refuse(tx, "skipped", &Refusal::Io(error).to_string()),
            }
        }

        let (prepared, copy) = match prepare_copy(&source, &temp, &new) {
            Ok(prepared) => prepared,
            Err(refusal) => return refuse(tx, "skipped", &refusal.to_string()),
        };
        if undo_hash.is_some_and(|hash| hash != prepared.hash_before) {
            remove_retag_temp(&temp)?;
            return refuse(tx, "conflict", conflict);
        }
        // Replacement is allowed only after SQLite has committed the two hashes.
        let save = (|| -> LibraryResult<()> {
            tx.execute(
                "UPDATE retag_files SET original_tags = ?3, hash_before = ?4, hash_after = ?5
                 WHERE operation_id = ?1 AND path = ?2",
                params![
                    operation,
                    path,
                    encode_tags(&prepared.original)?,
                    prepared.hash_before,
                    prepared.hash_after
                ],
            )?;
            tx.commit()?;
            Ok(())
        })();
        if let Err(error) = save {
            if let Err(cleanup) = remove_retag_temp(&temp) {
                tracing::warn!(path = %temp.display(), %cleanup, "Could not remove retag copy");
            }
            return Err(error);
        }
        Ok(Some(Staged {
            operation,
            path: path.to_owned(),
            source,
            temp,
            before,
            copy,
            hash_after: prepared.hash_after,
        }))
    }

    pub fn commit_retag(&mut self, staged: Staged) -> LibraryResult<()> {
        self.resolve_retag(staged, None)
    }

    pub fn skip_retag(&mut self, staged: Staged, reason: &str) -> LibraryResult<()> {
        self.resolve_retag(staged, Some(reason))
    }

    pub fn skip_unstaged_retag(
        &mut self,
        operation: i64,
        path: &str,
        reason: &str,
    ) -> LibraryResult<()> {
        if self.conn.execute(
            "UPDATE retag_files SET status = 'skipped', reason = ?3
             WHERE operation_id = ?1 AND path = ?2 AND status = 'pending' AND hash_after IS NULL
                 AND EXISTS (SELECT 1 FROM retag_operations WHERE id = ?1 AND status = 'running')",
            params![operation, path, reason],
        )? == 0
        {
            return Err(Error::Retag(
                "retag file is not waiting to be staged".into(),
            ));
        }
        Ok(())
    }

    fn resolve_retag(&mut self, staged: Staged, reason: Option<&str>) -> LibraryResult<()> {
        if self.root.canonicalize()?.join(&staged.path) != staged.source {
            return Err(Error::Retag(
                "staged file belongs to another music root".into(),
            ));
        }
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.query_row(
            "SELECT 1 FROM retag_files f JOIN retag_operations o ON o.id = f.operation_id
             WHERE o.id = ?1 AND f.path = ?2 AND f.hash_after = ?3
                 AND o.status = 'running' AND f.status = 'pending'",
            params![staged.operation, staged.path, staged.hash_after],
            |_| Ok(()),
        )?;
        let reason = match reason {
            Some(reason) => Some(reason.to_owned()),
            None if !unchanged(&staged.temp, &staged.copy) => {
                Some("verified copy changed before replacement".into())
            }
            None if !unchanged(&staged.source, &staged.before) => {
                Some("changed before replacement".into())
            }
            None => match fs::rename(&staged.temp, &staged.source) {
                Ok(()) => {
                    sync_retag_parent(&staged.source)?;
                    None
                }
                Err(error) => Some(error.to_string()),
            },
        };
        if reason.is_some() {
            remove_retag_temp(&staged.temp)?;
        }
        let status = if reason.is_some() {
            "skipped"
        } else {
            "written"
        };
        set_retag_result(
            &tx,
            staged.operation,
            &staged.path,
            status,
            reason.as_deref(),
        )?;
        tx.commit()?;
        Ok(())
    }

    pub fn finish_retag(&mut self, operation: i64) -> LibraryResult<()> {
        if self.conn.execute(
            "UPDATE retag_operations SET status = 'done' WHERE id = ?1
                 AND NOT EXISTS (SELECT 1 FROM retag_files
                                 WHERE operation_id = ?1 AND status = 'pending')",
            [operation],
        )? == 0
        {
            return Err(Error::Retag(
                "retag operation is missing or has pending files".into(),
            ));
        }
        Ok(())
    }

    pub fn undo_retag(&mut self, operation: i64) -> LibraryResult<i64> {
        self.undo_retag_in(operation, None)
    }

    pub(crate) fn undo_retag_in(
        &mut self,
        operation: i64,
        batch: Option<i64>,
    ) -> LibraryResult<i64> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let status: String = tx.query_row(
            "SELECT status FROM retag_operations WHERE id = ?1",
            [operation],
            |row| row.get(0),
        )?;
        if status == "running" {
            return Err(Error::Retag("cannot undo a running operation".into()));
        }
        tx.execute(
            "INSERT INTO retag_operations (created_at, status, release_mbid, label, undo_of, batch_id)
             SELECT unixepoch(), 'running', release_mbid, label, id, ?2
             FROM retag_operations WHERE id = ?1",
            params![operation, batch],
        )?;
        let undo = tx.last_insert_rowid();
        let files = {
            let mut query = tx.prepare(&format!(
                "SELECT f.path, f.original_tags, f.hash_after
                 FROM retag_files f JOIN retag_operations o ON o.id = f.operation_id
                 WHERE o.id = ?1 AND {RETAG_UNDOABLE}
                 ORDER BY f.rowid",
            ))?;
            query
                .query_map([operation], |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, [u8; 32]>(2)?,
                    ))
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?
        };
        if files.is_empty() {
            return Err(Error::Retag("nothing to undo".into()));
        }
        for (path, tags, hash) in files {
            decode_tags(&tags)?;
            tx.execute(
                "INSERT INTO retag_files (operation_id, path, new_tags, hash_before, status)
                 VALUES (?1, ?2, ?3, ?4, 'pending')",
                params![undo, path, tags, hash],
            )?;
        }
        tx.commit()?;
        Ok(undo)
    }

    pub fn has_running_retags(&self) -> LibraryResult<bool> {
        Ok(self.conn.query_row(
            "SELECT EXISTS (SELECT 1 FROM retag_operations WHERE status = 'running')",
            [],
            |row| row.get(0),
        )?)
    }

    pub fn recover_retags(&mut self) -> LibraryResult<()> {
        // Starting must not wait for the write lock when there is nothing to recover.
        if !self.has_running_retags()? {
            return Ok(());
        }
        let root = match self.root.canonicalize() {
            Ok(root) if root.is_dir() => root,
            Ok(_) => return Ok(()),
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
                ) =>
            {
                return Ok(());
            }
            Err(error) => return Err(error.into()),
        };
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        {
            let mut query = tx.prepare(
                "SELECT operation_id, path, hash_before, hash_after, position
                 FROM (
                    SELECT f.*, row_number() OVER (PARTITION BY operation_id ORDER BY f.rowid) - 1
                                AS position
                    FROM retag_files f JOIN retag_operations o ON o.id = f.operation_id
                    WHERE o.status = 'running'
                 ) WHERE status = 'pending'",
            )?;
            let mut rows = query.query([])?;
            // Read the positions before changing statuses in the same table.
            let mut pending = Vec::new();
            while let Some(row) = rows.next()? {
                pending.push((
                    row.get::<_, i64>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, Option<[u8; 32]>>(2)?,
                    row.get::<_, Option<[u8; 32]>>(3)?,
                    row.get::<_, i64>(4)?,
                ));
            }
            for (operation, path, before, after, position) in pending {
                validate_retag_path(&path)?;
                let source = root.join(&path);
                let temp = retag_temp(&source, operation, position);
                let resolve = || -> io::Result<_> {
                    let reason = match recovery_hash(&source, after.is_some()) {
                        Ok((true, hash)) => {
                            let result = if after.is_some() && hash == after {
                                sync_retag_parent(&source)?;
                                ("written", None)
                            } else if after.is_none() || (before.is_some() && hash == before) {
                                ("skipped", Some(INTERRUPTED))
                            } else {
                                ("conflict", Some("changed during interruption"))
                            };
                            remove_retag_temp(&temp)?;
                            return Ok(result);
                        }
                        Ok((false, _)) => "changed during interruption",
                        // Windows reports a file standing in for a folder as missing, where
                        // Unix fails with NotADirectory: both are retried later.
                        Err(error)
                            if error.kind() == io::ErrorKind::NotFound
                                && source.ancestors().skip(1).all(|dir| {
                                    dir.metadata().map_or(true, |meta| meta.is_dir())
                                }) =>
                        {
                            MISSING_AFTER_INTERRUPTION
                        }
                        Err(error) => return Err(error),
                    };
                    tracing::warn!(path, temp = %temp.display(), reason, "Retaining temporary copy during retag recovery");
                    Ok(("conflict", Some(reason)))
                };
                match resolve() {
                    Ok((status, reason)) => {
                        set_retag_result(&tx, operation, &path, status, reason)?
                    }
                    Err(error) => tracing::warn!(path, %error, "Could not recover retag file"),
                }
            }
        }
        tx.execute(
            "UPDATE retag_operations AS o SET status = 'done' WHERE status = 'running'
                 AND NOT EXISTS (SELECT 1 FROM retag_files
                                 WHERE operation_id = o.id AND status = 'pending')",
            [],
        )?;
        tx.commit()?;
        Ok(())
    }

    pub fn retag_changes(&self, limit: usize) -> LibraryResult<Vec<RetagChange>> {
        self.query_retag_changes(None, limit)
    }

    pub fn retag_change(&self, id: i64) -> LibraryResult<Option<RetagChange>> {
        Ok(self.query_retag_changes(Some(id), 1)?.pop())
    }

    fn query_retag_changes(
        &self,
        id: Option<i64>,
        limit: usize,
    ) -> LibraryResult<Vec<RetagChange>> {
        let mut query = self.conn.prepare(&format!(
            "SELECT o.id, o.created_at, o.status, o.release_mbid, o.label, o.undo_of,
                    count(*) FILTER (WHERE f.status = 'pending'),
                    count(*) FILTER (WHERE f.status = 'written'),
                    count(*) FILTER (WHERE f.status = 'skipped'),
                    count(*) FILTER (WHERE f.status = 'conflict'),
                    count(*) FILTER (WHERE {RETAG_UNDOABLE})
             FROM retag_operations o LEFT JOIN retag_files f ON f.operation_id = o.id
             WHERE o.id BETWEEN ?2 AND ?3
             GROUP BY o.id ORDER BY o.id DESC LIMIT ?1",
        ))?;
        let rows = query.query_map(
            params![
                i64::try_from(limit).unwrap_or(i64::MAX),
                id.unwrap_or(i64::MIN),
                id.unwrap_or(i64::MAX),
            ],
            |row| {
                let undoable = row.get::<_, i64>(10)? as usize;
                Ok(RetagChange {
                    id: row.get(0)?,
                    created_at: row.get(1)?,
                    status: row.get(2)?,
                    release_mbid: row.get(3)?,
                    label: row.get(4)?,
                    undo_of: row.get(5)?,
                    pending: row.get::<_, i64>(6)? as usize,
                    written: row.get::<_, i64>(7)? as usize,
                    skipped: row.get::<_, i64>(8)? as usize,
                    conflict: row.get::<_, i64>(9)? as usize,
                    can_undo: undoable > 0,
                    undoable,
                })
            },
        )?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    pub fn retag_files(&self, operation: i64) -> LibraryResult<Vec<RetagFile>> {
        let mut query = self.conn.prepare(&format!(
            "SELECT f.path, f.original_tags, f.new_tags, f.hash_before, f.hash_after,
                    f.status, f.reason, coalesce(({RETAG_UNDOABLE}), 0)
             FROM retag_files f JOIN retag_operations o ON o.id = f.operation_id
             WHERE o.id = ?1 ORDER BY f.rowid",
        ))?;
        let mut rows = query.query([operation])?;
        let mut files = Vec::new();
        while let Some(row) = rows.next()? {
            files.push(RetagFile {
                path: row.get(0)?,
                original_tags: row
                    .get::<_, Option<String>>(1)?
                    .as_deref()
                    .map(decode_tags)
                    .transpose()?,
                new_tags: decode_tags(&row.get::<_, String>(2)?)?,
                hash_before: row.get(3)?,
                hash_after: row.get(4)?,
                status: row.get(5)?,
                reason: row.get(6)?,
                can_undo: row.get(7)?,
            });
        }
        Ok(files)
    }
}

/// Undoing restores tags, not bytes, so after later changes are undone the file has the
/// tags of an earlier state under another hash. The journal links the two.
fn undone_to(
    conn: &Connection,
    path: &str,
    mut actual: [u8; 32],
    wanted: [u8; 32],
) -> rusqlite::Result<bool> {
    let mut query = conn.prepare(
        "SELECT undone.hash_before, o.undo_of
         FROM retag_files u JOIN retag_operations o ON o.id = u.operation_id
         JOIN retag_files undone ON undone.operation_id = o.undo_of AND undone.path = u.path
         WHERE u.path = ?1 AND u.hash_after = ?2 AND u.status = 'written' AND o.id < ?3
         ORDER BY o.id DESC LIMIT 1",
    )?;
    // Each step moves to an older operation, so this ends.
    let mut before = i64::MAX;
    while actual != wanted {
        let step = query
            .query_row(params![path, actual, before], |row| {
                Ok((row.get(0)?, row.get(1)?))
            })
            .optional()?;
        let Some(step) = step else {
            return Ok(false);
        };
        (actual, before) = step;
    }
    Ok(true)
}

fn encode_tags(values: &Values) -> LibraryResult<String> {
    let named: BTreeMap<_, _> = values
        .iter()
        .map(|(field, texts)| (Field::NAMES[*field as usize].0, texts))
        .collect();
    Ok(serde_json::to_string(&named)?)
}

fn decode_tags(json: &str) -> LibraryResult<Values> {
    let named = serde_json::from_str::<BTreeMap<String, Vec<String>>>(json)?;
    named
        .into_iter()
        .map(|(name, texts)| {
            Field::NAMES
                .iter()
                .find(|(key, _)| *key == name)
                .map(|(_, field)| (*field, texts))
                .ok_or_else(|| Error::Retag(format!("unknown retag field: {name}")))
        })
        .collect()
}

fn validate_retag_path(path: &str) -> LibraryResult<()> {
    let parts: Option<Vec<_>> = Path::new(path)
        .components()
        .map(|part| match part {
            Component::Normal(name) => name.to_str(),
            _ => None,
        })
        .collect();
    if path.is_empty()
        || path.contains('\0')
        || !parts.is_some_and(|parts| {
            parts.join("/") == path
                && !parts
                    .last()
                    .is_some_and(|name| name.starts_with(".mcat-tag-") && name.ends_with(".tmp"))
        })
    {
        return Err(Error::Retag(format!("invalid retag path: {path}")));
    }
    Ok(())
}

fn retag_temp(source: &Path, operation: i64, position: i64) -> PathBuf {
    source.with_file_name(format!(".mcat-tag-{operation}-{position}.tmp"))
}

fn remove_retag_temp(temp: &Path) -> io::Result<()> {
    match temp.symlink_metadata() {
        Ok(metadata) if metadata.is_file() && temp.canonicalize()? == temp => {
            fs::remove_file(temp)?;
            sync_retag_parent(temp)
        }
        Ok(_) => Ok(()),
        Err(error)
            if matches!(
                error.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
            ) =>
        {
            Ok(())
        }
        Err(error) => Err(error),
    }
}

fn recovery_hash(source: &Path, needed: bool) -> io::Result<(bool, Option<[u8; 32]>)> {
    if !source.symlink_metadata()?.is_file() || source.canonicalize()? != source {
        return Ok((false, None));
    }
    Ok((true, needed.then(|| hash_file(source)).transpose()?))
}

fn sync_retag_parent(source: &Path) -> io::Result<()> {
    #[cfg(unix)]
    File::open(source.parent().expect("absolute file path"))?.sync_all()?;
    #[cfg(not(unix))]
    let _ = source;
    Ok(())
}

fn set_retag_result(
    conn: &Connection,
    operation: i64,
    path: &str,
    status: &str,
    reason: Option<&str>,
) -> LibraryResult<()> {
    conn.execute(
        "UPDATE retag_files SET status = ?3, reason = ?4 WHERE operation_id = ?1 AND path = ?2",
        params![operation, path, status, reason],
    )?;
    if status == "written" {
        conn.execute(
            "UPDATE tracks SET mtime = ?2 WHERE path = ?1",
            params![path, i64::MIN],
        )?;
    }
    Ok(())
}

fn blank_values() -> Values {
    Field::MAPPING
        .into_iter()
        .map(|(field, _)| (field, Vec::new()))
        .collect()
}

fn number_pair(value: &str) -> Option<(&str, &str)> {
    let (number, total) = value.split_once(['/', '\0'])?;
    number.trim().parse::<u32>().ok()?;
    total.trim().parse::<u32>().ok()?;
    Some((number, total))
}

fn field_for(key: Option<ItemKey>) -> Option<Field> {
    Field::MAPPING
        .into_iter()
        .find_map(|(field, item)| (key == Some(item)).then_some(field))
}

fn paired_field(item: Option<ItemKey>) -> Option<Field> {
    field_for(item).filter(|field| field.total().is_some())
}

fn changed(key: Option<ItemKey>, new: &Values) -> bool {
    field_for(key).is_some_and(|field| new.contains_key(&field))
}

/// Plans edits from MusicBrainz without clearing fields that have no new value.
pub fn changes(old: &Values, release: &Release, track: &Track) -> Values {
    let mut new = Values::new();
    for (field, value) in [
        (Field::Title, &track.title),
        (Field::Artist, &track.artist),
        (Field::Album, &release.title),
        (Field::AlbumArtist, &release.artist),
        (Field::ReleaseId, &release.id),
        (Field::ReleaseGroupId, &release.group_id),
        (Field::RecordingId, &track.recording_id),
        (Field::ReleaseTrackId, &track.release_track_id),
    ] {
        if !value.trim().is_empty()
            && old
                .get(&field)
                .is_none_or(|v| v.as_slice() != [value.as_str()])
        {
            new.insert(field, vec![value.clone()]);
        }
    }
    for (field, number) in [(Field::Track, track.number), (Field::Disc, track.disc)] {
        let same = matches!(old.get(&field).map(Vec::as_slice), Some([value])
            if value.split('/').next().and_then(|v| v.trim().parse().ok()) == Some(number));
        if number != 0 && !same {
            new.insert(field, vec![number.to_string()]);
        }
    }
    if let Some(year) = release.original_year.or(release.year) {
        let dates = old.get(&Field::Date).map_or(&[][..], Vec::as_slice);
        let years = old.get(&Field::Year).map_or(&[][..], Vec::as_slice);
        let existing = if dates.is_empty() { years } else { dates };
        let same = matches!(existing, [date]
            if date.trim().split('-').next().and_then(|v| v.parse().ok()) == Some(year));
        if !same {
            new.insert(Field::Date, vec![year.to_string()]);
            if !years.is_empty() && years != [year.to_string()] {
                new.insert(Field::Year, vec![year.to_string()]);
            }
        }
    }
    new
}

#[derive(PartialEq, Eq)]
enum RawTag {
    Id3(Id3Tag),
    Flac(Vec<u8>, FlacTag),
}

impl RawTag {
    fn values(&self) -> Values {
        match self {
            Self::Id3(tag) => tag.values(),
            Self::Flac(_, tag) => tag.values(),
        }
    }

    fn edited(&self, new: &Values) -> Result<Self, Refusal> {
        Ok(match self {
            Self::Id3(tag) => Self::Id3(tag.edited(new)?),
            Self::Flac(prefix, tag) => {
                if tag.0.iter().any(|block| {
                    let FlacBlock::Comments(tag) = block else {
                        return false;
                    };
                    tag.items
                        .iter()
                        .filter_map(|item| vorbis_field(item))
                        .any(|(field, value)| new.contains_key(&field) && value.contains('\0'))
                }) {
                    return Err(Refusal::UnsupportedTag);
                }
                if new.values().flatten().any(|value| value.contains('\0')) {
                    return Err(Refusal::UnsupportedTag);
                }
                if !prefix.is_empty() && !new.is_empty() {
                    if !matches!(prefix[3..6], [3 | 4, 0, 0]) {
                        return Err(Refusal::UnsupportedTag);
                    }
                    let mut frames = Cursor::new(&prefix[10..]);
                    Id3Tag::read(&mut frames, prefix[3], (prefix.len() - 10) as u64)?
                        .check_offsets()?;
                }
                Self::Flac(prefix.clone(), tag.edited(new))
            }
        })
    }

    fn check_restore_size(&self, original: &Values) -> Result<(), Refusal> {
        // Only tags near a format limit need sizing. Text conversion and splitting totals
        // can grow metadata, even when the original values fit on disk.
        match self {
            Self::Id3(tag) if tag.frames.iter().map(Vec::len).sum::<usize>() >= 1 << 26 => {
                let restored = tag.edited(original)?;
                encode_syncsafe(restored.frames.iter().map(Vec::len).sum())?;
            }
            Self::Flac(_, tag)
                if tag.0.iter().any(
                    |block| matches!(block, FlacBlock::Comments(tag) if tag.size() >= 1 << 22),
                ) =>
            {
                for block in tag.edited(original).0 {
                    if matches!(block, FlacBlock::Comments(tag) if tag.size() >= 1 << 24) {
                        return Err(Refusal::Write);
                    }
                }
            }
            _ => {}
        }
        Ok(())
    }

    fn preserves(&self, after: &Self, new: &Values) -> Result<bool, Refusal> {
        // Clearing the edited fields leaves the original frames, blocks, comments and totals.
        let cleared = new.keys().map(|&field| (field, Vec::new())).collect();
        let projection = |tag: &Self| {
            let mut retained = tag.edited(&cleared)?;
            if let Self::Flac(_, tag) = &mut retained {
                tag.0.retain(
                    |block| !matches!(block, FlacBlock::Comments(tag) if *tag == Vorbis::default()),
                );
            }
            Ok::<_, Refusal>(retained)
        };
        Ok(projection(self)? == projection(after)?)
    }

    fn write(&self, file: &mut impl Write) -> Result<(), Refusal> {
        match self {
            Self::Id3(tag) => tag.write(file),
            Self::Flac(prefix, tag) => {
                file.write_all(prefix)?;
                tag.write(file)
            }
        }
    }
}

fn same_audio(source: &Path, start: u64, temp: &Path, new_start: u64) -> Result<bool, Refusal> {
    let mut a = File::open(source)?;
    let mut b = File::open(temp)?;
    let Some(mut remaining) = a.metadata()?.len().checked_sub(start) else {
        return Ok(false);
    };
    if b.metadata()?.len().checked_sub(new_start) != Some(remaining) {
        return Ok(false);
    }
    a.seek(SeekFrom::Start(start))?;
    b.seek(SeekFrom::Start(new_start))?;
    let (mut left, mut right) = ([0; 32768], [0; 32768]);
    while remaining > 0 {
        let count = remaining.min(left.len() as u64) as usize;
        a.read_exact(&mut left[..count])?;
        b.read_exact(&mut right[..count])?;
        if left[..count] != right[..count] {
            return Ok(false);
        }
        remaining -= count as u64;
    }
    Ok(true)
}

fn independent_text(
    source: &Path,
    mut output: impl Read + Seek,
    tag: &RawTag,
    new: &Values,
) -> bool {
    if matches!(tag, RawTag::Id3(_)) {
        use lofty::{id3::v2::Frame, mpeg::MpegFile};

        let parse = |path: &Path| {
            MpegFile::read_from(&mut File::open(path).ok()?, strict().read_properties(false)).ok()
        };
        if parse(source).is_none() {
            return true;
        }
        let Ok(after) = MpegFile::read_from(&mut output, strict().read_properties(false)) else {
            return false;
        };
        // The generic tag conversion maps TXXX descriptions through the standard frame IDs.
        return [
            (Field::Title, "TIT2"),
            (Field::Artist, "TPE1"),
            (Field::Album, "TALB"),
        ]
        .into_iter()
        .all(|(field, id)| {
            new.get(&field).is_none_or(|expected| {
                after
                    .id3v2()
                    .into_iter()
                    .flatten()
                    .filter_map(|frame| match frame {
                        Frame::Text(frame) if frame.id().as_str() == id => Some(&frame.value),
                        _ => None,
                    })
                    .flat_map(|text| text.split('\0'))
                    .filter(|text| !text.is_empty())
                    .eq(expected
                        .iter()
                        .filter(|text| !text.is_empty())
                        .map(String::as_str))
            })
        });
    }
    let options = strict().read_properties(false);
    if File::open(source)
        .ok()
        .and_then(|file| {
            Probe::with_file_type(file, FileType::Flac)
                .options(options)
                .read()
                .ok()
        })
        .is_none()
    {
        return true;
    }
    let Ok(after) = Probe::with_file_type(output, FileType::Flac)
        .options(options)
        .read()
    else {
        return false;
    };
    [Field::Title, Field::Artist, Field::Album]
        .into_iter()
        .all(|field| {
            new.get(&field).is_none_or(|expected| {
                let actual = after
                    .primary_tag()
                    .into_iter()
                    .flat_map(|tag| tag.get_strings(field.key()))
                    .filter(|text| !text.is_empty());
                actual.eq(expected
                    .iter()
                    .filter(|text| !text.is_empty())
                    .map(String::as_str))
            })
        })
}

fn read_bytes(reader: &mut impl Read, len: usize) -> Result<Vec<u8>, Refusal> {
    let mut bytes = Vec::new();
    if reader.take(len as u64).read_to_end(&mut bytes)? != len {
        return Err(Refusal::Unreadable);
    }
    Ok(bytes)
}

fn id3_header(file: &mut BufReader<File>, len: u64) -> Result<([u8; 2], u8, u64), Refusal> {
    if len < 3 || &read_array::<3>(file)? != b"ID3" {
        return Ok(([4, 0], 0, 0));
    }
    let [major, revision, flags] = read_array(file)?;
    let end = 10
        + syncsafe(read_array(file)?)?
        + if major == 4 && flags & 0x10 != 0 {
            10
        } else {
            0
        };
    if end > len {
        return Err(Refusal::Unreadable);
    }
    Ok(([major, revision], flags, end))
}

fn has_legacy_tag(file: &mut BufReader<File>, len: u64) -> Result<bool, Refusal> {
    file.rewind()?;
    if len >= 8 && &read_array::<8>(file)? == b"APETAGEX" {
        return Ok(true);
    }
    if len >= 128 {
        file.seek(SeekFrom::End(-128))?;
        if &read_array::<3>(file)? == b"TAG" {
            return Ok(true);
        }
    }
    if len >= 32 {
        file.seek(SeekFrom::End(-32))?;
        return Ok(&read_array::<8>(file)? == b"APETAGEX");
    }
    Ok(false)
}

fn riff_mp3(file: &mut BufReader<File>, len: u64) -> Result<bool, Refusal> {
    if file.stream_position()? + 8 > len {
        return Ok(false);
    }
    file.seek(SeekFrom::Current(4))?;
    if &read_array::<4>(file)? != b"WAVE" {
        return Ok(false);
    }
    while file.stream_position()? + 8 <= len {
        let id = read_array::<4>(file)?;
        let size = u64::from(u32::from_le_bytes(read_array(file)?));
        if &id == b"fmt " && size >= 2 && file.stream_position()? + 2 <= len {
            return Ok(u16::from_le_bytes(read_array(file)?) == 0x55);
        }
        file.seek(SeekFrom::Current((size + size % 2) as i64))?;
    }
    Ok(false)
}

#[derive(PartialEq, Eq)]
struct Id3Tag {
    version: u8,
    frames: Vec<Vec<u8>>,
}

const MB_OWNER: &[u8] = b"http://musicbrainz.org\0";

impl Id3Tag {
    fn read(file: &mut (impl Read + Seek), version: u8, end: u64) -> Result<Self, Refusal> {
        let size = end - file.stream_position()?;
        let bytes = read_bytes(file, size as usize)?;
        let mut rest = bytes.as_slice();
        let mut frames = Vec::new();
        while !rest.is_empty() && rest[0] != 0 {
            let (header, _) = rest.split_at_checked(10).ok_or(Refusal::Unreadable)?;
            if !header[..4]
                .iter()
                .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit())
            {
                return Err(Refusal::Unreadable);
            }
            let size = header[4..8].try_into().unwrap();
            let size = if version == 4 {
                syncsafe(size)?
            } else {
                u64::from(u32::from_be_bytes(size))
            };
            let size = usize::try_from(size).map_err(|_| Refusal::Unreadable)?;
            let (frame, remaining) = rest
                .split_at_checked(size.checked_add(10).ok_or(Refusal::Unreadable)?)
                .ok_or(Refusal::Unreadable)?;
            frames.push(frame.to_vec());
            rest = remaining;
        }
        if rest.iter().any(|&byte| byte != 0) {
            return Err(Refusal::Unreadable);
        }
        Ok(Self { version, frames })
    }

    fn check_offsets(&self) -> Result<(), Refusal> {
        self.check_nested_offsets(16)
    }

    fn check_nested_offsets(&self, remaining: u8) -> Result<(), Refusal> {
        for frame in &self.frames {
            let body = &frame[10..];
            let subframes = match &frame[..4] {
                b"ASPI" => return Err(Refusal::UnsupportedTag),
                b"CHAP" => {
                    let end = body
                        .iter()
                        .position(|&byte| byte == 0)
                        .filter(|&end| end != 0)
                        .ok_or(Refusal::UnsupportedTag)?;
                    if frame[9] != 0 || body.get(end + 9..end + 17) != Some(&[255; 8]) {
                        return Err(Refusal::UnsupportedTag);
                    }
                    &body[end + 17..]
                }
                b"CTOC" => {
                    if frame[9] != 0 {
                        return Err(Refusal::UnsupportedTag);
                    }
                    let mut parts = body.splitn(2, |&byte| byte == 0);
                    parts
                        .next()
                        .filter(|id| !id.is_empty())
                        .ok_or(Refusal::UnsupportedTag)?;
                    let Some(([_flags, count], mut rest)) =
                        parts.next().and_then(|body| body.split_first_chunk::<2>())
                    else {
                        return Err(Refusal::UnsupportedTag);
                    };
                    for _ in 0..*count {
                        let end = rest
                            .iter()
                            .position(|&byte| byte == 0)
                            .filter(|&end| end != 0)
                            .ok_or(Refusal::UnsupportedTag)?;
                        rest = &rest[end + 1..];
                    }
                    rest
                }
                _ => continue,
            };
            let remaining = remaining.checked_sub(1).ok_or(Refusal::UnsupportedTag)?;
            Self::read(
                &mut Cursor::new(subframes),
                self.version,
                subframes.len() as u64,
            )
            .map_err(|_| Refusal::UnsupportedTag)?
            .check_nested_offsets(remaining)?;
        }
        Ok(())
    }

    fn values(&self) -> Values {
        let mut values = blank_values();
        for frame in &self.frames {
            let Some((field, _, Some(text))) = id3_value(frame, self.version) else {
                continue;
            };
            if field == Field::Date && self.version == 3 {
                continue;
            }
            let target = values.get_mut(&field).unwrap();
            if field == Field::RecordingId {
                target.push(text);
            } else if field.total().is_some()
                && let Some((number, _)) = number_pair(&text)
            {
                if number != "0" {
                    target.push(number.to_owned());
                }
            } else {
                target.extend(text.split('\0').map(str::to_owned));
            }
        }
        if self.version == 3
            && let Ok(Some(date)) = self.legacy_date()
        {
            values.insert(Field::Date, vec![date]);
        }
        values
    }

    fn legacy_date(&self) -> Result<Option<String>, Refusal> {
        let (mut year, mut date, mut time, mut modern) = (None, None, None, None);
        for frame in &self.frames {
            let Some((field, id, Some(text))) = id3_value(frame, self.version) else {
                continue;
            };
            // iTunes leaves empty TDAT and TIME frames.
            if field != Field::Date || text.is_empty() {
                continue;
            }
            let target = match id {
                b"TYER" => &mut year,
                b"TDAT" => &mut date,
                b"TIME" => &mut time,
                b"TDRC" => &mut modern,
                _ => return Err(Refusal::UnsupportedTag),
            };
            if !digits(&text, 4) || target.replace(text).is_some() {
                return Err(Refusal::UnsupportedTag);
            }
        }
        // Some taggers repeat the year in a 2.4 frame. Only an exact repeat can be dropped.
        if modern.is_some() && modern != year {
            return Err(Refusal::UnsupportedTag);
        }
        let Some(mut value) = year else {
            return if date.is_none() && time.is_none() {
                Ok(None)
            } else {
                Err(Refusal::UnsupportedTag)
            };
        };
        if let Some(date) = date {
            value.push_str(&format!("-{}-{}", &date[2..], &date[..2]));
        }
        if let Some(time) = time {
            value.push_str(&format!("T{}:{}", &time[..2], &time[2..]));
        }
        Ok(Some(value))
    }

    fn edited(&self, new: &Values) -> Result<Self, Refusal> {
        if !new.is_empty() {
            self.check_offsets()?;
        }
        if new.contains_key(&Field::Year) {
            return Err(Refusal::Write);
        }
        let mut result = Self {
            version: self.version,
            frames: Vec::new(),
        };
        let mut totals: BTreeMap<Field, Vec<(char, String)>> = BTreeMap::new();
        let mut seen = BTreeSet::new();
        for frame in &self.frames {
            if frame[9] != 0
                && ((&frame[..4] == b"UFID" && new.contains_key(&Field::RecordingId))
                    || (&frame[..4] == b"TXXX"
                        && id3_txxx(frame, self.version).is_none()
                        && new.keys().any(|field| {
                            matches!(
                                field,
                                Field::ReleaseId | Field::ReleaseGroupId | Field::ReleaseTrackId
                            )
                        })))
            {
                return Err(Refusal::UnsupportedTag);
            }
            if let Some((field, id, text)) = id3_value(frame, self.version)
                && new.contains_key(&field)
            {
                let grouping = if self.version == 4 { 0x40 } else { 0x20 };
                // The journal cannot recreate a frame's group membership.
                if id == b"TXXX" && frame[9] & grouping != 0 {
                    return Err(Refusal::UnsupportedTag);
                }
                let text = text.ok_or(Refusal::UnsupportedTag)?;
                if (self.version == 3 || field == Field::RecordingId) && !seen.insert((field, id)) {
                    return Err(Refusal::UnsupportedTag);
                }
                if field.total().is_some()
                    && let Some((_, total)) = number_pair(&text)
                {
                    let separator = if self.version == 3 && text.contains('\0') {
                        '\0'
                    } else {
                        '/'
                    };
                    totals
                        .entry(field)
                        .or_default()
                        .push((separator, total.to_owned()));
                }
            } else {
                result.frames.push(frame.clone());
            }
        }
        if self.version == 3 && new.contains_key(&Field::Date) {
            self.legacy_date()?;
        }
        for (&field, strings) in new {
            if strings.iter().any(|text| text.contains('\0')) {
                return Err(Refusal::UnsupportedTag);
            }
            let name = field.key().map_key(TagType::Id3v2);
            match field {
                Field::RecordingId => {
                    if strings.len() > 1 {
                        return Err(Refusal::Verification);
                    }
                    if let Some(text) = strings.first() {
                        result.push(b"UFID", &[MB_OWNER, text.as_bytes()].concat())?;
                    }
                }
                Field::Track | Field::Disc => {
                    let id = name.ok_or(Refusal::Write)?.as_bytes();
                    if strings.iter().any(|text| number_pair(text).is_some()) {
                        return Err(Refusal::Write);
                    }
                    let totals = totals.remove(&field).unwrap_or_default();
                    if self.version == 3 && totals.is_empty() && strings.len() > 1 {
                        result.text(id, &strings.join("\0"))?;
                        continue;
                    }
                    let mut totals = totals.into_iter();
                    for text in strings {
                        if text != "0"
                            && text.trim().parse::<u32>().is_ok()
                            && let Some((separator, total)) = totals.next()
                        {
                            result.text(id, &format!("{text}{separator}{total}"))?;
                        } else {
                            result.text(id, text)?;
                        }
                    }
                    for (separator, total) in totals {
                        result.text(id, &format!("0{separator}{total}"))?;
                    }
                }
                Field::Date if self.version == 3 => result.write_legacy_date(strings)?,
                _ => {
                    if strings.is_empty() {
                        continue;
                    }
                    let name = name.ok_or(Refusal::Write)?;
                    let value = strings.join("\0");
                    if name.len() == 4 && name.starts_with('T') {
                        result.text(name.as_bytes(), &value)?;
                    } else {
                        result.text(b"TXXX", &format!("{name}\0{value}"))?;
                    }
                }
            }
        }
        Ok(result)
    }

    fn write_legacy_date(&mut self, strings: &[String]) -> Result<(), Refusal> {
        let date = match strings {
            [] => return Ok(()),
            [date] => date,
            _ => return Err(Refusal::Write),
        };
        let (date, time) = date
            .split_once('T')
            .map_or((date.as_str(), None), |(date, time)| (date, Some(time)));
        match date.split('-').collect::<Vec<_>>().as_slice() {
            [year] if digits(year, 4) => self.text(b"TYER", year)?,
            [year, month, day] if digits(year, 4) && digits(month, 2) && digits(day, 2) => {
                self.text(b"TYER", year)?;
                self.text(b"TDAT", &format!("{day}{month}"))?;
            }
            _ => return Err(Refusal::Write),
        }
        if let Some((hour, minute)) = time.and_then(|time| time.split_once(':'))
            && digits(hour, 2)
            && digits(minute, 2)
        {
            self.text(b"TIME", &format!("{hour}{minute}"))?;
        } else if time.is_some() {
            return Err(Refusal::Write);
        }
        Ok(())
    }

    fn text(&mut self, id: &[u8], text: &str) -> Result<(), Refusal> {
        let mut body = Vec::new();
        if self.version == 4 {
            body.push(3);
            body.extend(text.bytes().chain([0]));
        } else if text.chars().all(|c| u32::from(c) <= 255) {
            body.push(0);
            body.extend(text.chars().map(|c| c as u8).chain([0]));
        } else {
            body.extend([1, 0xff, 0xfe]);
            for word in text.encode_utf16().chain([0]) {
                body.extend(word.to_le_bytes());
            }
        }
        self.push(id, &body)
    }

    fn push(&mut self, id: &[u8], body: &[u8]) -> Result<(), Refusal> {
        let size = if self.version == 4 {
            encode_syncsafe(body.len())?
        } else {
            u32::try_from(body.len())
                .map_err(|_| Refusal::Write)?
                .to_be_bytes()
        };
        self.frames.push([id, &size, &[0; 2], body].concat());
        Ok(())
    }

    fn write(&self, file: &mut impl Write) -> Result<(), Refusal> {
        let size = self.frames.iter().map(Vec::len).sum::<usize>();
        let padding = &[0; 64][..64.min(((1 << 28) - 1_usize).saturating_sub(size))];
        file.write_all(b"ID3")?;
        file.write_all(&[self.version, 0, 0])?;
        file.write_all(&encode_syncsafe(size + padding.len())?)?;
        for frame in &self.frames {
            file.write_all(frame)?;
        }
        file.write_all(padding)?;
        Ok(())
    }
}

fn digits(text: &str, width: usize) -> bool {
    text.len() == width && text.bytes().all(|b| b.is_ascii_digit())
}

fn encode_syncsafe(size: usize) -> Result<[u8; 4], Refusal> {
    if size >= 1 << 28 {
        return Err(Refusal::Write);
    }
    Ok([21, 14, 7, 0].map(|shift| ((size >> shift) & 127) as u8))
}

fn id3_txxx(frame: &[u8], version: u8) -> Option<(String, Option<String>)> {
    let flags = frame[9];
    let grouping = if version == 4 { 0x40 } else { 0x20 };
    let length = if version == 4 { 0x01 } else { 0 };
    if flags & !(grouping | length) != 0 {
        return None;
    }
    let mut body = frame.get(10 + usize::from(flags & grouping != 0)..)?;
    if flags & length != 0 {
        let (size, text) = body.split_first_chunk::<4>()?;
        if syncsafe(*size).ok()? != text.len() as u64 {
            return None;
        }
        body = text;
    }
    let (&encoding, data) = body.split_first()?;
    let end = if matches!(encoding, 1 | 2) {
        data.as_chunks::<2>()
            .0
            .iter()
            .position(|word| *word == [0, 0])
            .map(|end| end * 2)
    } else {
        data.iter().position(|&byte| byte == 0)
    };
    let name = id3_text_data(encoding, &data[..end.unwrap_or(data.len())])?;
    let value = end.and_then(|end| {
        let width = if matches!(encoding, 1 | 2) { 2 } else { 1 };
        let value = &data[end + width..];
        let mut text = if encoding == 1 && !matches!(value, [0xff, 0xfe, ..] | [0xfe, 0xff, ..]) {
            // A value without a BOM can share the description's byte order.
            id3_text(body)?.split_once('\0')?.1.to_owned()
        } else {
            id3_text_data(encoding, value)?
        };
        if text.ends_with('\0') {
            text.pop();
        }
        Some(text)
    });
    Some((name, value))
}

fn id3_value(frame: &[u8], version: u8) -> Option<(Field, &[u8; 4], Option<String>)> {
    let id: &[u8; 4] = frame[..4].try_into().ok()?;
    let body = &frame[10..];
    if id == b"UFID" {
        if frame[9] != 0 || body.split(|&byte| byte == 0).next()? != &MB_OWNER[..MB_OWNER.len() - 1]
        {
            return None;
        }
        let text = body
            .strip_prefix(MB_OWNER)
            .and_then(|text| std::str::from_utf8(text).ok())
            .filter(|text| !text.contains('\0'))
            .map(str::to_owned);
        return Some((Field::RecordingId, id, text));
    }
    let key = match id {
        b"TXXX" => {
            let (name, value) = id3_txxx(frame, version)?;
            let field = field_for(ItemKey::from_key(TagType::Id3v2, &name))?;
            let mapped = field.key().map_key(TagType::Id3v2)?;
            if field == Field::RecordingId || (mapped.len() == 4 && mapped.starts_with('T')) {
                return None;
            }
            return Some((field, id, value));
        }
        b"TYER" | b"TDAT" | b"TIME" if version == 3 => ItemKey::RecordingDate,
        b"TRCK" => ItemKey::TrackNumber,
        b"TPOS" => ItemKey::DiscNumber,
        [b'T', ..] => ItemKey::from_key(TagType::Id3v2, std::str::from_utf8(id).ok()?)?,
        _ => return None,
    };
    let text = (frame[9] == 0)
        .then(|| id3_text(body))
        .flatten()
        .map(|mut text| {
            if text.ends_with('\0') {
                text.pop();
            }
            text
        });
    Some((field_for(Some(key))?, id, text))
}

fn id3_text(body: &[u8]) -> Option<String> {
    let (&encoding, data) = body.split_first()?;
    id3_text_data(encoding, data)
}

fn id3_text_data(encoding: u8, data: &[u8]) -> Option<String> {
    Some(match encoding {
        0 => data.iter().copied().map(char::from).collect(),
        3 => std::str::from_utf8(data).ok()?.to_owned(),
        1 | 2 => {
            let (data, little) = match (encoding, data) {
                (1, [0xff, 0xfe, rest @ ..]) => (rest, true),
                (1, [0xfe, 0xff, rest @ ..]) => (rest, false),
                (2, rest) => (rest, false),
                _ => return None,
            };
            let (words, []) = data.as_chunks::<2>() else {
                return None;
            };
            char::decode_utf16(words.iter().map(|&word| {
                if little {
                    u16::from_le_bytes(word)
                } else {
                    u16::from_be_bytes(word)
                }
            }))
            .collect::<Result<String, _>>()
            .ok()?
        }
        _ => return None,
    })
}

#[derive(Clone, PartialEq, Eq)]
struct FlacTag(Vec<FlacBlock>);

#[derive(Clone, PartialEq, Eq)]
enum FlacBlock {
    Comments(Vorbis),
    Other(u8, Vec<u8>),
}

#[derive(Clone, Default, PartialEq, Eq)]
struct Vorbis {
    vendor: Vec<u8>,
    items: Vec<Vec<u8>>,
}

impl FlacTag {
    fn read(file: &mut BufReader<File>, len: u64) -> Result<Self, Refusal> {
        let mut blocks = Vec::new();
        loop {
            let [flags, a, b, c] = read_array(file)?;
            let size = u32::from_be_bytes([0, a, b, c]);
            let kind = flags & 127;
            if file.stream_position()? + u64::from(size) > len
                || (blocks.is_empty() && (kind != 0 || size != 34))
            {
                return Err(Refusal::Unreadable);
            }
            let body = read_bytes(file, size as usize)?;
            blocks.push(if kind == 4 {
                if blocks.iter().any(|b| matches!(b, FlacBlock::Comments(_))) {
                    return Err(Refusal::UnsupportedTag);
                }
                FlacBlock::Comments(Vorbis::read(&body)?)
            } else {
                FlacBlock::Other(kind, body)
            });
            if flags & 128 != 0 {
                return Ok(Self(blocks));
            }
        }
    }

    fn values(&self) -> Values {
        let mut values = blank_values();
        for (field, text) in self
            .0
            .iter()
            .flat_map(|block| match block {
                FlacBlock::Comments(tag) => tag.items.as_slice(),
                FlacBlock::Other(..) => &[],
            })
            .filter_map(|item| vorbis_field(item))
        {
            let number = field.total().and_then(|_| number_pair(text));
            values
                .get_mut(&field)
                .unwrap()
                .push(number.map_or(text, |(number, _)| number).into());
        }
        values
    }

    fn edited(&self, new: &Values) -> Self {
        let mut result = self.clone();
        let comments = result.0.iter_mut().find_map(|block| match block {
            FlacBlock::Comments(tag) => Some(tag),
            _ => None,
        });
        let mut created = Vorbis::default();
        let tag = comments.unwrap_or(&mut created);
        tag.items.retain_mut(|item| {
            let Some((field, value)) =
                vorbis_field(item).filter(|(field, _)| new.contains_key(field))
            else {
                return true;
            };
            // Vorbis can retain the total in its own comment even when the number is cleared.
            if let Some((key, (_, total))) = field.total().zip(number_pair(value)) {
                *item = format!("{}={total}", key.map_key(TagType::VorbisComments).unwrap())
                    .into_bytes();
                return true;
            }
            false
        });
        for (&field, strings) in new {
            let key = field.key().map_key(TagType::VorbisComments).unwrap();
            tag.items.extend(
                strings
                    .iter()
                    .map(|text| format!("{key}={text}").into_bytes()),
            );
        }
        if created != Vorbis::default() {
            result
                .0
                .insert(1.max(result.0.len() - 1), FlacBlock::Comments(created));
        }
        result
    }

    fn write(&self, file: &mut impl Write) -> Result<(), Refusal> {
        file.write_all(b"fLaC")?;
        for (index, block) in self.0.iter().enumerate() {
            let encoded;
            let (kind, body) = match block {
                FlacBlock::Comments(tag) => {
                    encoded = tag.encode()?;
                    (4, &encoded)
                }
                FlacBlock::Other(kind, body) => (*kind, body),
            };
            let [0, a, b, c] = (body.len() as u32).to_be_bytes() else {
                return Err(Refusal::Write);
            };
            let last = u8::from(index + 1 == self.0.len()) << 7;
            file.write_all(&[kind | last, a, b, c])?;
            file.write_all(body)?;
        }
        Ok(())
    }
}

impl Vorbis {
    fn read(mut body: &[u8]) -> Result<Self, Refusal> {
        fn string(body: &mut &[u8]) -> Result<Vec<u8>, Refusal> {
            let len = u32::from_le_bytes(read_array(body)?) as usize;
            if len > body.len() {
                return Err(Refusal::Unreadable);
            }
            read_bytes(body, len)
        }
        let vendor = string(&mut body)?;
        let count = u32::from_le_bytes(read_array(&mut body)?);
        let mut items = Vec::new();
        for _ in 0..count {
            items.push(string(&mut body)?);
        }
        if !body.is_empty() {
            return Err(Refusal::Unreadable);
        }
        Ok(Self { vendor, items })
    }

    fn size(&self) -> usize {
        8 + self.vendor.len() + self.items.iter().map(|item| 4 + item.len()).sum::<usize>()
    }

    fn encode(&self) -> Result<Vec<u8>, Refusal> {
        let size = self.size();
        if size >= 1 << 24 {
            return Err(Refusal::Write);
        }
        let mut body = Vec::with_capacity(size);
        body.extend((self.vendor.len() as u32).to_le_bytes());
        body.extend(&self.vendor);
        body.extend((self.items.len() as u32).to_le_bytes());
        for item in &self.items {
            body.extend((item.len() as u32).to_le_bytes());
            body.extend(item);
        }
        Ok(body)
    }
}

fn vorbis_field(item: &[u8]) -> Option<(Field, &str)> {
    let (key, value) = std::str::from_utf8(item).ok()?.split_once('=')?;
    let field = field_for(ItemKey::from_key(
        TagType::VorbisComments,
        &key.to_ascii_uppercase(),
    ))?;
    Some((field, value))
}

fn mp4_list(field: Field, texts: &[String]) -> Vec<String> {
    texts
        .iter()
        .filter(|text| !text.is_empty())
        .map(|text| {
            if field.total().is_some()
                && let Ok(n) = text.parse::<u16>()
            {
                n.to_string()
            } else {
                text.clone()
            }
        })
        .collect()
}

fn mp4_values(file: &Mp4File) -> Values {
    let tag = file.ilst().cloned().map(Tag::from);

    Field::MAPPING
        .into_iter()
        .map(|(field, key)| {
            let list = tag
                .iter()
                .flat_map(|tag| tag.get_strings(key))
                .map(str::to_owned)
                .collect::<Vec<_>>();
            (field, mp4_list(field, &list))
        })
        .collect()
}

fn read_mp4(path: &Path) -> Result<Mp4File, Refusal> {
    Mp4File::read_from(&mut BufReader::new(File::open(path)?), strict())
        .map_err(|_| Refusal::Unreadable)
}

fn edit_mp4(
    path: &Path,
    copy: &mut File,
    mut old: Mp4File,
    new: &Values,
) -> Result<Values, Refusal> {
    let layout = mp4_snapshot(path, new)?;
    let audio = mp4_packets(path)?;
    if !new.is_empty() {
        let mut patch = Tag::new(TagType::Mp4Ilst);
        let mut tag = old.remove_ilst().unwrap_or_default();
        let original = Tag::from(tag.clone());
        for (&field, strings) in new {
            for text in mp4_list(field, strings) {
                if !patch.push(TagItem::new(field.key(), ItemValue::Text(text))) {
                    return Err(Refusal::Write);
                }
            }
            if let Some(total) = field.total() {
                for text in original.get_strings(total) {
                    patch.push(TagItem::new(total, ItemValue::Text(text.to_owned())));
                }
            }
        }
        tag.retain(|atom| !changed(atom_key(atom.ident()), new));
        for atom in Ilst::from(patch) {
            tag.insert(atom);
        }
        copy.rewind()?;
        tag.save_to(copy, WriteOptions::new().preferred_padding(0))
            .map_err(|_| Refusal::Write)?;
    }
    let Metadata::Mp4(after) = read(path)? else {
        return Err(Refusal::Verification);
    };
    if mp4_snapshot(path, new)? != layout || mp4_packets(path)? != audio {
        return Err(Refusal::Verification);
    }
    Ok(mp4_values(&after))
}

fn mp4_snapshot(path: &Path, new: &Values) -> Result<Layout, Refusal> {
    let mut file = BufReader::new(File::open(path)?);
    let len = file.get_ref().metadata()?.len();
    let roots = boxes(&mut file, 0, len, false)?;
    let media: Vec<_> = roots.iter().filter(|atom| &atom.code == b"mdat").collect();
    let mut layout = Layout::new();
    mp4_layout(&mut file, &roots, &media, "", new, &mut layout)?;
    Ok(layout)
}

fn atom_key(ident: &AtomIdent<'_>) -> Option<ItemKey> {
    if let AtomIdent::Fourcc(code) = ident {
        match code {
            b"disk" => return Some(ItemKey::DiscNumber),
            b"trkn" => return Some(ItemKey::TrackNumber),
            _ => {}
        }
    }
    let name: String = match ident {
        AtomIdent::Fourcc(code) => code.iter().copied().map(char::from).collect(),
        AtomIdent::Freeform { mean, name } => format!("----:{mean}:{name}"),
    };
    ItemKey::from_key(TagType::Mp4Ilst, &name)
}

fn mp4_packets(path: &Path) -> Result<(String, u64, [u8; 32]), Refusal> {
    let source = MediaSourceStream::new(Box::new(File::open(path)?), Default::default());
    let mut reader = get_probe()
        .probe(&Hint::new(), source, Default::default(), Default::default())
        .map_err(|_| Refusal::Unreadable)?;
    if !reader
        .tracks()
        .iter()
        .any(|track| matches!(track.codec_params, Some(CodecParameters::Audio(_))))
    {
        return Err(Refusal::Unreadable);
    }
    // Symphonia's track and codec parameter structs do not implement PartialEq.
    let tracks = format!("{:?}", reader.tracks());
    let mut count = 0;
    let mut hash = Sha256::new();
    while let Some(packet) = reader.next_packet().map_err(|_| Refusal::Unreadable)? {
        count += 1;
        hash.update(packet.track_id.to_le_bytes());
        for bytes in [
            packet.pts.get().to_le_bytes(),
            packet.dts.get().to_le_bytes(),
            packet.dur.get().to_le_bytes(),
            packet.trim_start.get().to_le_bytes(),
            packet.trim_end.get().to_le_bytes(),
        ] {
            hash.update(bytes);
        }
        hash.update((packet.data.len() as u64).to_le_bytes());
        hash.update(&packet.data);
    }
    if count == 0 {
        return Err(Refusal::Unreadable);
    }
    Ok((tracks, count, hash.finalize().into()))
}

type Layout = BTreeMap<String, Vec<[u8; 32]>>;

fn record(layout: &mut Layout, key: String, hash: [u8; 32]) {
    layout.entry(key).or_default().push(hash);
}

fn record_structure(layout: &mut Layout, kind: &[u8], payload: &[u8]) {
    let mut hash = Sha256::new();
    hash.update((kind.len() as u64).to_le_bytes());
    hash.update(kind);
    hash.update(payload);
    record(layout, "structure".into(), hash.finalize().into());
}

fn range_hash(
    file: &mut BufReader<File>,
    start: u64,
    end: u64,
    check_metadata_boxes: bool,
) -> Result<[u8; 32], Refusal> {
    file.seek(SeekFrom::Start(start))?;
    let mut hash = Sha256::new();
    let mut buffer = [0; 32 * 1024];
    let mut remaining = end - start;
    let mut overlap = 0;
    while remaining > 0 {
        let count = remaining.min((buffer.len() - overlap) as u64) as usize;
        let len = overlap + count;
        file.read_exact(&mut buffer[overlap..len])?;
        hash.update(&buffer[overlap..len]);
        if check_metadata_boxes {
            // Opaque boxes can contain offset-bearing metadata after a format-specific prefix.
            for (index, header) in buffer[..len].windows(8).enumerate() {
                if matches!(&header[4..], b"meco" | b"meta") {
                    let size = u32::from_be_bytes(header[..4].try_into().unwrap());
                    let available = remaining + overlap as u64 - index as u64;
                    let valid = match size {
                        0 => true,
                        1 => buffer[index + 8..len]
                            .first_chunk::<8>()
                            .is_some_and(|size| {
                                (16..=available).contains(&u64::from_be_bytes(*size))
                            }),
                        _ => (8..=available).contains(&u64::from(size)),
                    };
                    if valid {
                        return Err(Refusal::UnsupportedMp4Metadata);
                    }
                }
            }
            overlap = len.min(15);
            buffer.copy_within(len - overlap..len, 0);
        }
        remaining -= count as u64;
    }
    Ok(hash.finalize().into())
}

fn read_array<const N: usize>(file: &mut impl Read) -> Result<[u8; N], Refusal> {
    let mut bytes = [0; N];
    file.read_exact(&mut bytes).map_err(|error| {
        if error.kind() == io::ErrorKind::UnexpectedEof {
            Refusal::Unreadable
        } else {
            error.into()
        }
    })?;
    Ok(bytes)
}

fn syncsafe(bytes: [u8; 4]) -> Result<u64, Refusal> {
    if bytes.iter().any(|byte| byte & 128 != 0) {
        return Err(Refusal::Unreadable);
    }
    Ok(bytes
        .into_iter()
        .fold(0, |value, byte| (value << 7) | u64::from(byte)))
}

struct Mp4Box {
    code: [u8; 4],
    body: u64,
    end: u64,
}

fn boxes(
    file: &mut BufReader<File>,
    mut start: u64,
    end: u64,
    allow_meta: bool,
) -> Result<Vec<Mp4Box>, Refusal> {
    let mut atoms = Vec::new();
    while start < end {
        if end - start < 8 {
            return Err(Refusal::Unreadable);
        }
        file.seek(SeekFrom::Start(start))?;
        let size = u32::from_be_bytes(read_array(file)?);
        let code = read_array(file)?;
        if matches!(&code, b"saio" | b"moof" | b"mfra" | b"sidx" | b"meco")
            || (&code == b"meta" && !allow_meta)
        {
            return Err(Refusal::UnsupportedMp4Metadata);
        }
        let (size, header) = match size {
            0 => (end - start, 8),
            1 => (u64::from_be_bytes(read_array(file)?), 16),
            _ => (u64::from(size), 8),
        };
        if size < header || size > end - start {
            return Err(Refusal::Unreadable);
        }
        atoms.push(Mp4Box {
            code,
            body: start + header,
            end: start + size,
        });
        start += size;
    }
    Ok(atoms)
}

fn meta_children(file: &mut BufReader<File>, atom: &Mp4Box) -> Result<Vec<Mp4Box>, Refusal> {
    file.seek(SeekFrom::Start(atom.body))?;
    if atom.end - atom.body < 4 || read_array::<4>(file)? != [0; 4] {
        return Err(Refusal::UnsupportedMp4Metadata);
    }
    let children = boxes(file, atom.body + 4, atom.end, false)?;
    if children.iter().any(|child| &child.code == b"iloc") {
        return Err(Refusal::UnsupportedMp4Metadata);
    }
    Ok(children)
}

fn check_mp4(path: &Path) -> Result<(), Refusal> {
    let mut file = BufReader::new(File::open(path)?);
    let len = file.get_ref().metadata()?.len();
    let roots = boxes(&mut file, 0, len, false)?;
    let mut movies = roots.iter().filter(|atom| &atom.code == b"moov");
    let moov = movies.next().ok_or(Refusal::Unreadable)?;
    if movies.next().is_some() {
        return Err(Refusal::UnsupportedMp4Metadata);
    }
    let mut metas = Vec::new();
    for atom in boxes(&mut file, moov.body, moov.end, true)? {
        match &atom.code {
            b"meta" => metas.push(atom),
            b"udta" => metas.extend(
                boxes(&mut file, atom.body, atom.end, true)?
                    .into_iter()
                    .filter(|atom| &atom.code == b"meta"),
            ),
            _ => {}
        }
    }
    match metas.as_slice() {
        [] => {}
        [meta] => {
            let children = meta_children(&mut file, meta)?;
            let mut handlers = children.iter().filter(|atom| &atom.code == b"hdlr");
            let handler = handlers.next().ok_or(Refusal::UnsupportedMp4Metadata)?;
            if handlers.next().is_some()
                || children.iter().filter(|atom| &atom.code == b"ilst").count() > 1
                || handler.end - handler.body < 12
            {
                return Err(Refusal::UnsupportedMp4Metadata);
            }
            file.seek(SeekFrom::Start(handler.body + 8))?;
            if &read_array::<4>(&mut file)? != b"mdir" {
                return Err(Refusal::UnsupportedMp4Metadata);
            }
        }
        _ => return Err(Refusal::UnsupportedMp4Metadata),
    }
    Ok(())
}

fn mp4_layout(
    file: &mut BufReader<File>,
    atoms: &[Mp4Box],
    media: &[&Mp4Box],
    path: &str,
    new: &Values,
    layout: &mut Layout,
) -> Result<(), Refusal> {
    for atom in atoms {
        let name: String = atom.code.iter().copied().map(char::from).collect();
        let key = format!("{path}/{name}");
        match key.as_str() {
            "/moov"
            | "/moov/udta"
            | "/moov/trak"
            | "/moov/trak/mdia"
            | "/moov/trak/mdia/minf"
            | "/moov/trak/mdia/minf/stbl" => {
                if key != "/moov/udta" {
                    record_structure(layout, key.as_bytes(), &[]);
                }
                let children = boxes(
                    file,
                    atom.body,
                    atom.end,
                    matches!(key.as_str(), "/moov" | "/moov/udta"),
                )?;
                mp4_layout(file, &children, media, &key, new, layout)?;
            }
            "/moov/meta" | "/moov/udta/meta" => {
                let children = meta_children(file, atom)?;
                mp4_layout(file, &children, media, &key, new, layout)?;
            }
            "/moov/trak/mdia/minf/stbl/stco" | "/moov/trak/mdia/minf/stbl/co64" => {
                let offsets = chunk_offsets(file, atom, media)?;
                record_structure(layout, key.as_bytes(), &offsets);
            }
            "/moov/meta/ilst" | "/moov/udta/meta/ilst" => {
                let mut edited = BTreeSet::new();
                for child in boxes(file, atom.body, atom.end, false)? {
                    let ident = mp4_ident(file, &child)?;
                    let item = atom_key(&ident);
                    let identity = format!("{key}/{ident:?}");
                    if empty_mp4_item(file, &child)? {
                        if &child.code == b"----" && !new.is_empty() {
                            return Err(Refusal::UnsupportedMp4Metadata);
                        }
                        continue;
                    }
                    if changed(item, new) {
                        if !edited.insert(identity.clone()) {
                            return Err(Refusal::Unreadable);
                        }
                        let total = check_mp4_item(file, &child, paired_field(item).is_some())?;
                        if total != [0; 2] {
                            record(layout, identity, Sha256::digest(total).into());
                        }
                    } else {
                        record(layout, identity, mp4_item_hash(file, &child)?);
                    }
                }
            }
            "/moov/udta/meta/hdlr" if atom.end - atom.body == 25 => {
                file.seek(SeekFrom::Start(atom.body))?;
                let data = read_array::<25>(file)?;
                // Lofty creates this handler when adding the first tag.
                if &data != b"\0\0\0\0\0\0\0\0mdirappl\0\0\0\0\0\0\0\0\0" {
                    record_structure(layout, key.as_bytes(), &Sha256::digest(data));
                }
            }
            _ if matches!(&atom.code, b"free" | b"skip")
                && mp4_padding(
                    file,
                    atom.body,
                    atom.end,
                    key.starts_with("/moov/udta/meta/") && &atom.code == b"free",
                )? => {}
            _ => {
                let opaque = !matches!(
                    &atom.code,
                    b"mdat"
                        | b"hdlr"
                        | b"mvhd"
                        | b"tkhd"
                        | b"mdhd"
                        | b"smhd"
                        | b"vmhd"
                        | b"elst"
                        | b"dref"
                        | b"stsd"
                        | b"stts"
                        | b"stss"
                        | b"stsc"
                        | b"stsz"
                        | b"stz2"
                        | b"ctts"
                        | b"stco"
                        | b"co64"
                        | b"sgpd"
                        | b"sbgp"
                        | b"chpl"
                        | b"data"
                        | b"mean"
                        | b"name"
                );
                let payload = range_hash(file, atom.body, atom.end, opaque)?;
                record_structure(layout, key.as_bytes(), &payload);
            }
        }
    }
    Ok(())
}

fn mp4_padding(
    file: &mut BufReader<File>,
    start: u64,
    end: u64,
    allow_lofty_padding: bool,
) -> Result<bool, Refusal> {
    use io::BufRead;

    let size = end - start;
    if size == 0 {
        return Ok(true);
    }
    file.seek(SeekFrom::Start(start))?;
    let [fill] = read_array(file)?;
    // Lofty fills the space left by a shrinking ilst with 0x01.
    if fill != 0 && !(allow_lofty_padding && fill == 1) {
        return Ok(false);
    }
    let mut reader = file.take(size - 1);
    loop {
        let bytes = reader.fill_buf()?;
        if bytes.is_empty() {
            return Ok(reader.limit() == 0);
        }
        if bytes.iter().any(|&byte| byte != fill) {
            return Ok(false);
        }
        let count = bytes.len();
        reader.consume(count);
    }
}

fn mp4_item_hash(file: &mut BufReader<File>, atom: &Mp4Box) -> Result<[u8; 32], Refusal> {
    let mut hash = Sha256::new();
    let children = match boxes(file, atom.body, atom.end, false) {
        Ok(children) => children,
        Err(Refusal::Unreadable) => {
            hash.update([0]);
            hash.update(range_hash(file, atom.body, atom.end, true)?);
            return Ok(hash.finalize().into());
        }
        Err(error) => return Err(error),
    };
    hash.update([1]);
    let mut start = atom.body;
    for child in children {
        file.seek(SeekFrom::Start(child.body))?;
        let digest = if &child.code == b"data"
            && child.end - child.body > 8
            && u32::from_be_bytes(read_array(file)?) == 21
            && mp4_padding(file, child.body + 8, child.end, false)?
        {
            // Lofty rewrites signed integers with its own width.
            file.seek(SeekFrom::Start(start))?;
            let size = u32::from_be_bytes(read_array(file)?);
            let mut data = Sha256::new();
            data.update(
                match size {
                    0 | 1 => size,
                    _ => 17,
                }
                .to_be_bytes(),
            );
            data.update(b"data");
            if size == 1 {
                data.update(25u64.to_be_bytes());
            }
            file.seek(SeekFrom::Start(child.body))?;
            data.update(read_array::<8>(file)?);
            data.update([0]);
            data.finalize().into()
        } else {
            range_hash(
                file,
                start,
                child.end,
                !matches!(&child.code, b"data" | b"mean" | b"name"),
            )?
        };
        hash.update(digest);
        start = child.end;
    }
    Ok(hash.finalize().into())
}

fn empty_mp4_item(file: &mut BufReader<File>, atom: &Mp4Box) -> Result<bool, Refusal> {
    let children = match boxes(file, atom.body, atom.end, false) {
        Ok(children) => children,
        Err(Refusal::Unreadable) => return Ok(false),
        Err(error) => return Err(error),
    };
    for child in children {
        match &child.code {
            b"mean" | b"name" if &atom.code == b"----" => {}
            b"data" if child.end - child.body == 8 => {
                file.seek(SeekFrom::Start(child.body))?;
                if !matches!(u32::from_be_bytes(read_array(file)?), 1 | 2)
                    || read_array::<4>(file)? != [0; 4]
                {
                    return Ok(false);
                }
            }
            _ => return Ok(false),
        }
    }
    Ok(true)
}

fn check_mp4_item(
    file: &mut BufReader<File>,
    atom: &Mp4Box,
    pair: bool,
) -> Result<[u8; 2], Refusal> {
    let mut data = 0;
    let mut total = [0; 2];
    let mut identifier = BTreeSet::new();
    for child in boxes(file, atom.body, atom.end, false)? {
        let size = child.end - child.body;
        file.seek(SeekFrom::Start(child.body))?;
        match &child.code {
            b"mean" | b"name" if &atom.code == b"----" && size >= 4 => {
                if !identifier.insert(child.code) || read_array::<4>(file)? != [0; 4] {
                    return Err(Refusal::UnsupportedTag);
                }
            }
            b"data" if size >= 8 => {
                data += 1;
                let kind = u32::from_be_bytes(read_array(file)?);
                if read_array::<4>(file)? != [0; 4] {
                    return Err(Refusal::UnsupportedTag);
                }
                if pair {
                    if kind != 0 || !matches!(size, 14 | 16) || read_array::<2>(file)? != [0; 2] {
                        return Err(Refusal::UnsupportedTag);
                    }
                    file.seek(SeekFrom::Current(2))?;
                    total = read_array(file)?;
                    if size == 16 {
                        file.seek(SeekFrom::Start(child.end - 2))?;
                        if read_array::<2>(file)? != [0; 2] {
                            return Err(Refusal::UnsupportedTag);
                        }
                    }
                } else if !matches!(kind, 1 | 2) || (&atom.code == b"----" && size == 8) {
                    return Err(Refusal::UnsupportedTag);
                }
            }
            _ => return Err(Refusal::UnsupportedTag),
        }
    }
    if data == 0 || (pair && data != 1) || (&atom.code == b"----" && identifier.len() != 2) {
        return Err(Refusal::UnsupportedTag);
    }
    Ok(total)
}

fn mp4_ident(file: &mut BufReader<File>, atom: &Mp4Box) -> Result<AtomIdent<'static>, Refusal> {
    if &atom.code != b"----" {
        return Ok(AtomIdent::Fourcc(atom.code));
    }
    let children = boxes(file, atom.body, atom.end, false)?;
    let text = |file: &mut BufReader<File>, code: &[u8; 4]| {
        let child = children
            .iter()
            .find(|a| &a.code == code)
            .ok_or(Refusal::Unreadable)?;
        let len = child.end - child.body;
        if !(4..=65536).contains(&len) {
            return Err(Refusal::Unreadable);
        }
        file.seek(SeekFrom::Start(child.body + 4))?;
        let mut bytes = vec![0; len as usize - 4];
        file.read_exact(&mut bytes)?;
        String::from_utf8(bytes).map_err(|_| Refusal::Unreadable)
    };
    Ok(AtomIdent::Freeform {
        mean: text(file, b"mean")?.into(),
        name: text(file, b"name")?.into(),
    })
}

fn chunk_offsets(
    file: &mut BufReader<File>,
    atom: &Mp4Box,
    media: &[&Mp4Box],
) -> Result<[u8; 32], Refusal> {
    let width = if &atom.code == b"stco" { 4 } else { 8 };
    if atom.end - atom.body < 8 {
        return Err(Refusal::Unreadable);
    }
    file.seek(SeekFrom::Start(atom.body))?;
    let flags = read_array::<4>(file)?;
    let count = u32::from_be_bytes(read_array(file)?);
    if atom.end - atom.body != 8 + u64::from(count) * width {
        return Err(Refusal::Unreadable);
    }
    let mut hash = Sha256::new();
    hash.update(flags);
    hash.update(count.to_le_bytes());
    for _ in 0..count {
        let offset = if width == 4 {
            u64::from(u32::from_be_bytes(read_array(file)?))
        } else {
            u64::from_be_bytes(read_array(file)?)
        };
        let (index, mdat) = media
            .iter()
            .enumerate()
            .find(|(_, mdat)| (mdat.body..mdat.end).contains(&offset))
            .ok_or(Refusal::Unreadable)?;
        hash.update((index as u64).to_le_bytes());
        hash.update((offset - mdat.body).to_le_bytes());
    }
    Ok(hash.finalize().into())
}

#[cfg(test)]
mod tests {
    use super::*;

    const FIXTURES: [(FileType, &[u8]); 5] = [
        (FileType::Flac, include_bytes!("../tests/data/fixture.flac")),
        (FileType::Mpeg, include_bytes!("../tests/data/id3v23.mp3")),
        (FileType::Mpeg, include_bytes!("../tests/data/id3v24.mp3")),
        (FileType::Mp4, include_bytes!("../tests/data/aac.m4a")),
        (FileType::Mp4, include_bytes!("../tests/data/alac.m4a")),
    ];

    fn list(values: &[&str]) -> Vec<String> {
        values.iter().map(|value| (*value).to_owned()).collect()
    }

    fn replacement() -> Values {
        use Field::*;
        [
            (Title, "New title"),
            (Artist, "New artist"),
            (Album, "New album"),
            (AlbumArtist, "New album artist"),
            (Date, "2001"),
            (Track, "4"),
            (Disc, "2"),
            (ReleaseId, "99a4e952-aeaf-4a05-a3cb-ba3a14f96c70"),
            (ReleaseGroupId, "2d912d07-897f-44de-9f4f-4e8d4ed27a8b"),
            (RecordingId, "fb22d440-7842-4d61-9a05-de806845810b"),
            (ReleaseTrackId, "212cbca1-9208-4205-a5cf-24b78e99cb84"),
        ]
        .map(|(field, text)| (field, list(&[text])))
        .into()
    }

    fn round_trip(dir: &tempfile::TempDir, new: &Values) -> Vec<u8> {
        let source = dir.path().join("source");
        let temp = dir.path().join("new.tmp");
        let undo = dir.path().join("undo.tmp");
        let bytes = fs::read(&source).unwrap();
        let before = read_values(&source).unwrap();
        let prepared = prepare(&source, &temp, new).unwrap();
        let edited = fs::read(&temp).unwrap();
        assert_eq!(prepared.hash_before, hash_file(&source).unwrap());
        assert_eq!(prepared.hash_after, hash_file(&temp).unwrap());
        for &field in new.keys() {
            assert_eq!(prepared.original[&field], before[&field]);
        }
        prepare(&temp, &undo, &prepared.original).unwrap();
        assert_eq!(read_values(&undo).unwrap(), before);
        assert_eq!(fs::read(&temp).unwrap(), edited);
        assert_eq!(fs::read(&source).unwrap(), bytes);
        edited
    }

    fn open_journal(dir: &tempfile::TempDir) -> (Library, PathBuf) {
        let root = dir.path().join("music");
        fs::create_dir_all(&root).unwrap();
        let db = Library::open(&dir.path().join("library.db"), &root).unwrap();
        (db, root)
    }

    fn create_titles(db: &mut Library, paths: &[&str]) -> i64 {
        let files = paths
            .iter()
            .map(|&path| {
                (
                    path.to_owned(),
                    [(Field::Title, list(&["New title"]))].into(),
                )
            })
            .collect::<Vec<_>>();
        db.create_retag("release-id", "Artist - Album", &files)
            .unwrap()
    }

    fn write_retag(db: &mut Library, operation: i64, path: &str) {
        let staged = db.stage_retag(operation, path, None).unwrap().unwrap();
        db.commit_retag(staged).unwrap();
    }

    #[test]
    fn retag_journal_undoes_stacked_changes_in_reverse() {
        for (kind, bytes) in FIXTURES {
            let name = "song";
            let dir = tempfile::tempdir().unwrap();
            let (mut db, root) = open_journal(&dir);
            let song = root.join(name);
            fs::write(&song, bytes).unwrap();
            let original = read_values(&song).unwrap();
            let apply = |db: &mut Library, values: Values| {
                let files = [(name.to_owned(), values)];
                let id = db.create_retag("release-id", "Album", &files).unwrap();
                write_retag(db, id, name);
                db.finish_retag(id).unwrap();
                id
            };
            let first = apply(&mut db, replacement());
            let second = apply(&mut db, [(Field::Title, list(&["Second title"]))].into());
            let third = apply(&mut db, [(Field::Album, list(&["Third album"]))].into());
            for id in [third, second, first] {
                let undo = db.undo_retag(id).unwrap();
                write_retag(&mut db, undo, name);
                db.finish_retag(undo).unwrap();
            }
            assert_eq!(read_values(&song).unwrap(), original, "{kind:?}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn retag_journal_works_through_a_linked_music_folder() {
        let dir = tempfile::tempdir().unwrap();
        let (_, root) = open_journal(&dir);
        fs::write(root.join("song.flac"), FIXTURES[0].1).unwrap();
        let link = dir.path().join("linked");
        std::os::unix::fs::symlink(&root, &link).unwrap();
        let mut db = Library::open(&dir.path().join("library.db"), &link).unwrap();

        let write = create_titles(&mut db, &["song.flac"]);
        write_retag(&mut db, write, "song.flac");
        db.finish_retag(write).unwrap();
        let undo = db.undo_retag(write).unwrap();
        let staged = db.stage_retag(undo, "song.flac", None).unwrap().unwrap();
        fs::rename(&staged.temp, &staged.source).unwrap();
        db.recover_retags().unwrap();
        assert_eq!(db.retag_files(undo).unwrap()[0].status, "written");
    }

    #[test]
    fn retag_journal_recovers_at_each_write_and_undo_boundary() {
        for undoing in [false, true] {
            for phase in ["created", "staged", "renamed"] {
                let dir = tempfile::tempdir().unwrap();
                let (mut db, root) = open_journal(&dir);
                let path = "song.flac";
                let song = root.join(path);
                fs::write(&song, FIXTURES[0].1).unwrap();
                db.update().unwrap();
                let original = read_values(&song).unwrap()[&Field::Title].clone();
                let write = create_titles(&mut db, &[path]);
                let op = if undoing {
                    write_retag(&mut db, write, path);
                    db.finish_retag(write).unwrap();
                    db.update().unwrap();
                    db.undo_retag(write).unwrap()
                } else {
                    write
                };
                assert!(db.undo_retag(op).is_err());
                assert!(db.finish_retag(op).is_err());
                let temp = retag_temp(&song, op, 0);
                let neighbor = root.join(format!(".mcat-tag-{op}-00.tmp"));
                fs::write(&neighbor, b"unrelated").unwrap();
                let before = hash_file(&song).unwrap();
                if phase != "created" {
                    let staged = db.stage_retag(op, path, None).unwrap().unwrap();
                    assert_eq!(staged.temp, resolve_parent(&temp).unwrap());
                    let row = db.retag_files(op).unwrap().pop().unwrap();
                    assert_eq!(row.hash_before, Some(before));
                    assert_eq!(row.hash_after, Some(hash_file(&temp).unwrap()));
                    assert!(row.original_tags.is_some());
                    assert_eq!(db.update().unwrap().added, 0);
                    if phase == "renamed" {
                        fs::rename(&temp, &song).unwrap();
                    }
                } else {
                    // A crash during preparation can leave a copy before either hash is saved.
                    fs::write(&temp, FIXTURES[0].1).unwrap();
                    assert_eq!(db.update().unwrap().added, 0);
                }
                let actual = hash_file(&song).unwrap();
                drop(db);
                let (mut db, _) = open_journal(&dir);
                db.recover_retags().unwrap();
                db.recover_retags().unwrap();
                let row = db.retag_files(op).unwrap().pop().unwrap();
                let change = &db.retag_changes(1).unwrap()[0];
                assert_eq!(change.id, op);
                assert_eq!(change.undo_of, undoing.then_some(write));
                assert_eq!(change.status, "done");
                assert_eq!((change.pending, change.conflict), (0, 0));
                if phase == "renamed" {
                    assert_eq!(row.status, "written");
                    assert_eq!(row.hash_after, Some(actual));
                    assert_ne!(before, actual);
                    assert_eq!(
                        (change.written, change.skipped, change.can_undo),
                        (1, 0, true)
                    );
                    assert_eq!(db.track_by_path(path).unwrap().unwrap().mtime, i64::MIN);
                    assert_eq!(db.update().unwrap().updated, 1);
                    let expected = if undoing {
                        original
                    } else {
                        list(&["New title"])
                    };
                    assert_eq!(read_values(&song).unwrap()[&Field::Title], expected);
                } else {
                    assert_eq!(row.status, "skipped");
                    assert_eq!(row.reason.as_deref(), Some("interrupted"));
                    assert_eq!(before, actual);
                    assert_eq!(
                        (change.written, change.skipped, change.can_undo),
                        (0, 1, false)
                    );
                }
                assert_eq!(hash_file(&song).unwrap(), actual);
                assert!(!temp.exists());
                assert_eq!(fs::read(&neighbor).unwrap(), b"unrelated");
            }
        }
    }

    #[test]
    fn retag_journal_updates_tracks_within_the_same_second() {
        let dir = tempfile::tempdir().unwrap();
        let (mut db, root) = open_journal(&dir);
        let path = "song.flac";
        let song = root.join(path);
        fs::write(&song, FIXTURES[0].1).unwrap();
        let time = std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_000_000);
        let set_time = || {
            File::options()
                .write(true)
                .open(&song)
                .unwrap()
                .set_times(fs::FileTimes::new().set_modified(time))
                .unwrap();
        };
        set_time();
        db.update().unwrap();
        let original = db.track_by_path(path).unwrap().unwrap();
        let write = create_titles(&mut db, &[path]);
        write_retag(&mut db, write, path);
        db.finish_retag(write).unwrap();
        set_time();
        assert_eq!(db.update().unwrap().updated, 1);
        let edited = db.track_by_path(path).unwrap().unwrap();
        assert_eq!(edited.mtime, original.mtime);
        assert_eq!(edited.title.as_deref(), Some("New title"));

        let undo = db.undo_retag(write).unwrap();
        write_retag(&mut db, undo, path);
        db.finish_retag(undo).unwrap();
        set_time();
        assert_eq!(db.update().unwrap().updated, 1);
        assert_eq!(db.track_by_path(path).unwrap().unwrap(), original);
        assert_eq!(db.retag_files(write).unwrap()[0].status, "written");
        assert_eq!(db.retag_files(undo).unwrap()[0].status, "written");
    }

    #[test]
    fn retag_journal_skips_refusals_and_retries_partial_undo() {
        let dir = tempfile::tempdir().unwrap();
        let (mut db, root) = open_journal(&dir);
        let (first, unsupported, last) = ("a.flac", "b.wav", "c.flac");
        let wav = include_bytes!("../tests/data/unsupported.wav");
        fs::write(root.join(first), FIXTURES[0].1).unwrap();
        fs::write(root.join(unsupported), wav).unwrap();
        fs::write(root.join(last), FIXTURES[0].1).unwrap();
        let write = create_titles(&mut db, &[first, unsupported, last]);
        write_retag(&mut db, write, first);
        assert_eq!(db.retag_change(write).unwrap().unwrap().undoable, 0);
        assert!(
            db.retag_files(write)
                .unwrap()
                .iter()
                .all(|row| !row.can_undo)
        );
        assert!(db.stage_retag(write, unsupported, None).unwrap().is_none());
        write_retag(&mut db, write, last);
        db.finish_retag(write).unwrap();
        assert_eq!(fs::read(root.join(unsupported)).unwrap(), wav);
        let rows = db.retag_files(write).unwrap();
        assert_eq!(rows[1].reason.as_deref(), Some("Unsupported audio format"));
        assert_eq!(
            rows.iter().map(|row| row.can_undo).collect::<Vec<_>>(),
            [true, false, true]
        );
        assert_eq!(db.retag_change(write).unwrap().unwrap().undoable, 2);

        let edited = fs::read(root.join(last)).unwrap();
        fs::write(root.join(last), FIXTURES[0].1).unwrap();
        let undo = db.undo_retag(write).unwrap();
        write_retag(&mut db, undo, first);
        assert!(db.stage_retag(undo, last, None).unwrap().is_none());
        db.finish_retag(undo).unwrap();
        let rows = db.retag_files(undo).unwrap();
        assert_eq!(rows[1].status, "conflict");
        assert_eq!(
            rows[1].reason.as_deref(),
            Some("changed since it was written")
        );
        assert_eq!(fs::read(root.join(last)).unwrap(), FIXTURES[0].1);
        let rows = db.retag_files(write).unwrap();
        assert_eq!(
            rows.iter().map(|row| row.can_undo).collect::<Vec<_>>(),
            [false, false, true]
        );
        let change = db.retag_change(write).unwrap().unwrap();
        assert_eq!((change.undoable, change.can_undo), (1, true));

        fs::write(root.join(last), edited).unwrap();
        let retry = db.undo_retag(write).unwrap();
        let rows = db.retag_files(retry).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].path, last);
        let staged = db.stage_retag(retry, last, None).unwrap().unwrap();
        let temp = staged.temp.clone();
        db.skip_retag(staged, "playing").unwrap();
        assert!(!temp.exists());
        db.finish_retag(retry).unwrap();
        let retry = db.undo_retag(write).unwrap();
        write_retag(&mut db, retry, last);
        db.finish_retag(retry).unwrap();
        assert_eq!(
            db.undo_retag(write).unwrap_err().to_string(),
            "nothing to undo"
        );
        let changes = db.retag_changes(10).unwrap();
        assert_eq!(changes[0].id, retry);
        assert!(!changes.last().unwrap().can_undo);
        assert_eq!(changes.last().unwrap().undoable, 0);
        let redo = db.undo_retag(undo).unwrap();
        write_retag(&mut db, redo, first);
        db.finish_retag(redo).unwrap();
        assert_eq!(
            read_values(&root.join(first)).unwrap()[&Field::Title],
            list(&["New title"])
        );
    }

    #[test]
    fn retag_journal_undoes_missing_interrupted_file() {
        let dir = tempfile::tempdir().unwrap();
        let (mut db, root) = open_journal(&dir);
        let path = "song.flac";
        let song = root.join(path);
        fs::write(&song, FIXTURES[0].1).unwrap();
        let original = read_values(&song).unwrap();
        let write = create_titles(&mut db, &[path]);
        let staged = db.stage_retag(write, path, None).unwrap().unwrap();
        let edited = fs::read(&staged.temp).unwrap();
        fs::remove_file(&song).unwrap();
        db.recover_retags().unwrap();
        assert_eq!(fs::read(&staged.temp).unwrap(), edited);
        let row = db.retag_files(write).unwrap().pop().unwrap();
        assert_eq!(row.status, "conflict");
        assert_eq!(row.reason.as_deref(), Some("missing after interruption"));
        assert!(row.can_undo);
        let change = db.retag_change(write).unwrap().unwrap();
        assert_eq!(
            (change.status.as_str(), change.undoable, change.can_undo),
            ("done", 1, true)
        );

        fs::write(&song, FIXTURES[0].1).unwrap();
        let undo = db.undo_retag(write).unwrap();
        assert!(db.stage_retag(undo, path, None).unwrap().is_none());
        db.finish_retag(undo).unwrap();
        assert_eq!(
            db.retag_files(undo).unwrap()[0].reason.as_deref(),
            Some("changed since it was written")
        );
        assert_eq!(fs::read(&song).unwrap(), FIXTURES[0].1);

        fs::rename(staged.temp, &song).unwrap();
        let undo = db.undo_retag(write).unwrap();
        write_retag(&mut db, undo, path);
        db.finish_retag(undo).unwrap();
        assert_eq!(read_values(&song).unwrap(), original);
        assert!(!db.retag_files(write).unwrap()[0].can_undo);
        assert!(db.undo_retag(write).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn retag_journal_keeps_copy_when_source_is_dangling_symlink() {
        for staged in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let (mut db, root) = open_journal(&dir);
            let path = "song.flac";
            let song = root.join(path);
            fs::write(&song, FIXTURES[0].1).unwrap();
            let write = create_titles(&mut db, &[path]);
            let temp = retag_temp(&song, write, 0);
            if staged {
                db.stage_retag(write, path, None).unwrap().unwrap();
            } else {
                fs::write(&temp, FIXTURES[0].1).unwrap();
            }
            let copy = fs::read(&temp).unwrap();
            fs::remove_file(&song).unwrap();
            std::os::unix::fs::symlink("missing.flac", &song).unwrap();

            db.recover_retags().unwrap();

            let row = db.retag_files(write).unwrap().pop().unwrap();
            assert_eq!(row.status, "conflict", "staged={staged}");
            assert_eq!(row.reason.as_deref(), Some("changed during interruption"));
            assert_eq!(fs::read(&temp).unwrap(), copy);
        }
    }

    #[test]
    fn retag_journal_keeps_copy_when_source_missing_before_hashes() {
        let dir = tempfile::tempdir().unwrap();
        let (mut db, root) = open_journal(&dir);
        let path = "song.flac";
        let song = root.join(path);
        let write = create_titles(&mut db, &[path]);
        let temp = retag_temp(&song, write, 0);
        fs::write(&temp, FIXTURES[0].1).unwrap();
        db.recover_retags().unwrap();
        assert_eq!(fs::read(&temp).unwrap(), FIXTURES[0].1);
        let row = db.retag_files(write).unwrap().pop().unwrap();
        assert_eq!(row.status, "conflict");
        assert_eq!(row.reason.as_deref(), Some(MISSING_AFTER_INTERRUPTION));
        assert!(!row.can_undo);
    }

    #[test]
    fn retag_journal_detects_external_changes_and_stage_database_errors() {
        let dir = tempfile::tempdir().unwrap();
        let (mut db, root) = open_journal(&dir);
        let path = "song.flac";
        let song = root.join(path);
        fs::write(&song, FIXTURES[0].1).unwrap();
        let write = create_titles(&mut db, &[path]);
        let staged = db.stage_retag(write, path, None).unwrap().unwrap();
        let temp = staged.temp.clone();
        fs::write(&song, b"external edit").unwrap();
        db.commit_retag(staged).unwrap();
        db.finish_retag(write).unwrap();
        assert!(!temp.exists());
        assert_eq!(fs::read(&song).unwrap(), b"external edit");
        let row = db.retag_files(write).unwrap().pop().unwrap();
        assert_eq!(row.status, "skipped");

        let before = file_metadata(&resolve_parent(&song).unwrap())
            .unwrap()
            .unwrap();
        fs::write(&song, FIXTURES[0].1).unwrap();
        let write = create_titles(&mut db, &[path]);
        assert!(
            db.stage_retag(write, path, Some(&before))
                .unwrap()
                .is_none()
        );
        assert_eq!(
            db.retag_files(write).unwrap()[0].reason.as_deref(),
            Some("changed since the search"),
        );

        let write = create_titles(&mut db, &[path]);
        db.conn
            .execute_batch(
                "CREATE TRIGGER reject_hash BEFORE UPDATE OF hash_after ON retag_files
             BEGIN SELECT RAISE(ABORT, 'journal unavailable'); END",
            )
            .unwrap();
        assert!(db.stage_retag(write, path, None).is_err());
        assert!(!retag_temp(&song, write, 0).exists());
        assert_eq!(fs::read(&song).unwrap(), FIXTURES[0].1);
        let row = db.retag_files(write).unwrap().pop().unwrap();
        assert_eq!(row.status, "pending");
        assert_eq!(row.hash_after, None);
    }

    #[test]
    fn retag_journal_recovery_retries_unavailable_root_and_io_errors() {
        let dir = tempfile::tempdir().unwrap();
        let (mut db, root) = open_journal(&dir);
        let folder = root.join("album");
        fs::create_dir(&folder).unwrap();
        let paths = ["album/song.flac", "changed.flac", "missing.flac"];
        for path in paths {
            fs::write(root.join(path), FIXTURES[0].1).unwrap();
        }
        let write = create_titles(&mut db, &paths);
        for path in paths {
            db.stage_retag(write, path, None).unwrap().unwrap();
        }
        fs::write(root.join(paths[1]), b"external edit").unwrap();
        fs::remove_file(root.join(paths[2])).unwrap();
        drop(db);
        let db_path = dir.path().join("library.db");
        let moved = dir.path().join("moved");
        fs::rename(&root, &moved).unwrap();
        let mut db = Library::open(&db_path, &root).unwrap();
        db.recover_retags().unwrap();
        fs::write(&root, b"not a directory").unwrap();
        db.recover_retags().unwrap();
        assert_eq!(db.retag_changes(1).unwrap()[0].pending, 3);
        fs::remove_file(&root).unwrap();
        fs::rename(&moved, &root).unwrap();

        // A non-directory ancestor makes opening the file fail with an I/O error.
        fs::rename(&folder, &moved).unwrap();
        fs::write(&folder, b"not a directory").unwrap();
        db.recover_retags().unwrap();
        let rows = db.retag_files(write).unwrap();
        assert_eq!(rows[0].status, "pending");
        assert_eq!(rows[1].status, "conflict");
        assert_eq!(rows[2].status, "conflict");
        assert_eq!(db.retag_changes(1).unwrap()[0].status, "running");
        assert_eq!(fs::read(root.join(paths[1])).unwrap(), b"external edit");
        assert!(!root.join(paths[2]).exists());

        fs::remove_file(&folder).unwrap();
        fs::rename(&moved, &folder).unwrap();
        db.recover_retags().unwrap();
        assert_eq!(db.retag_changes(1).unwrap()[0].status, "done");
        assert_eq!(db.retag_files(write).unwrap()[0].status, "skipped");
        assert!(!retag_temp(&root.join(paths[0]), write, 0).exists());
    }

    #[test]
    fn retag_journal_recovers_a_failed_database_update_after_rename() {
        let dir = tempfile::tempdir().unwrap();
        let (mut db, root) = open_journal(&dir);
        let path = "song.flac";
        let song = root.join(path);
        fs::write(&song, FIXTURES[0].1).unwrap();
        db.update().unwrap();
        let write = create_titles(&mut db, &[path]);
        let staged = db.stage_retag(write, path, None).unwrap().unwrap();
        db.conn
            .execute_batch(
                "CREATE TEMP TRIGGER reject_mtime BEFORE UPDATE OF mtime ON tracks
                 BEGIN SELECT RAISE(ABORT, 'journal unavailable'); END",
            )
            .unwrap();
        assert!(db.commit_retag(staged).is_err());
        assert_eq!(db.retag_files(write).unwrap()[0].status, "pending");
        assert_eq!(
            read_values(&song).unwrap()[&Field::Title],
            list(&["New title"]),
        );
        drop(db);

        let (mut db, _) = open_journal(&dir);
        db.recover_retags().unwrap();
        assert_eq!(db.retag_files(write).unwrap()[0].status, "written");
        assert_eq!(db.track_by_path(path).unwrap().unwrap().mtime, i64::MIN);
    }

    #[cfg(unix)]
    #[test]
    fn retag_journal_recovery_leaves_nonregular_temps_and_symlinked_directories() {
        let dir = tempfile::tempdir().unwrap();
        let (mut db, root) = open_journal(&dir);
        let paths = ["a.flac", "b.flac", "alias/c.flac"];
        let operation = create_titles(&mut db, &paths);
        let external = dir.path().join("external");
        fs::create_dir(&external).unwrap();
        fs::write(external.join("data"), b"keep").unwrap();
        let link = retag_temp(&root.join(paths[0]), operation, 0);
        std::os::unix::fs::symlink(external.join("data"), &link).unwrap();
        let directory = retag_temp(&root.join(paths[1]), operation, 1);
        fs::create_dir(&directory).unwrap();
        std::os::unix::fs::symlink(&external, root.join("alias")).unwrap();
        let external_temp = retag_temp(&external.join("c.flac"), operation, 2);
        fs::write(&external_temp, b"also keep").unwrap();

        db.recover_retags().unwrap();
        assert_eq!(db.retag_changes(1).unwrap()[0].conflict, 3);
        assert!(link.symlink_metadata().unwrap().is_symlink());
        assert!(directory.is_dir());
        assert_eq!(fs::read(external.join("data")).unwrap(), b"keep");
        assert_eq!(fs::read(external_temp).unwrap(), b"also keep");
    }

    #[test]
    fn retag_journal_rejects_invalid_paths_and_tags() {
        let dir = tempfile::tempdir().unwrap();
        let (mut db, _) = open_journal(&dir);
        assert!(db.create_retag("", "", &[]).is_err());
        for path in [
            "",
            "/music",
            "../song.flac",
            "./song.flac",
            "a/./b",
            "a//b",
            "a/",
        ] {
            let files = [
                ("valid.flac".to_owned(), Values::new()),
                (path.to_owned(), Values::new()),
            ];
            assert!(db.create_retag("", "", &files).is_err(), "{path:?}");
            assert!(db.retag_changes(10).unwrap().is_empty());
        }
        let path = "song.flac";
        let values = [
            (Field::Title, list(&["a", "b"])),
            (Field::AlbumArtist, vec![]),
        ]
        .into();
        let operation = db
            .create_retag("", "", &[(path.to_owned(), values)])
            .unwrap();
        let json: String = db
            .conn
            .query_row(
                "SELECT new_tags FROM retag_files WHERE operation_id = ?1",
                [operation],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(json, r#"{"album_artist":[],"title":["a","b"]}"#);
        for json in ["{", r#"{"unknown":[]}"#, r#"{"title":"not a list"}"#] {
            db.conn
                .execute(
                    "UPDATE retag_files SET new_tags = ?1 WHERE operation_id = ?2",
                    params![json, operation],
                )
                .unwrap();
            assert!(db.retag_files(operation).is_err());
            assert!(db.stage_retag(operation, path, None).is_err());
        }
        db.conn.execute(
            "UPDATE retag_files SET new_tags = '{}', original_tags = 'invalid' WHERE operation_id = ?1",
            [operation],
        ).unwrap();
        assert!(db.retag_files(operation).is_err());
    }

    #[test]
    fn retag_mp4_signed_zero_width() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("source");
        let temp = dir.path().join("new.tmp");
        let fixture = FIXTURES[3].1;
        let offset = |code: &[u8]| fixture.windows(4).position(|bytes| bytes == code).unwrap() - 4;
        let encoder = offset(b"\xa9too");
        let free = offset(b"free");
        let make_fixture = |value: &[u8]| {
            let mut bytes = fixture.to_vec();
            let atom_size = 24 + value.len() as u32;
            let old_size = u32::from_be_bytes(bytes[encoder..encoder + 4].try_into().unwrap());
            let removed = old_size - atom_size;
            for code in [b"moov", b"udta", b"meta", b"ilst", b"free"] {
                let start = offset(code);
                let size = u32::from_be_bytes(bytes[start..start + 4].try_into().unwrap());
                let size = if code == b"free" {
                    size + removed
                } else {
                    size - removed
                };
                bytes[start..start + 4].copy_from_slice(&size.to_be_bytes());
            }
            // Transfer the encoder atom's unused space to the adjacent free box.
            bytes.splice(free + 8..free + 8, vec![0; removed as usize]);
            let atom = [
                &atom_size.to_be_bytes(),
                &b"tmpo"[..],
                &(atom_size - 8).to_be_bytes(),
                &b"data"[..],
                &21u32.to_be_bytes(),
                &[0; 4],
                value,
            ]
            .concat();
            bytes.splice(encoder..encoder + old_size as usize, atom);
            bytes
        };
        let tempo_width = |bytes: &[u8]| {
            let start = bytes.windows(4).position(|part| part == b"tmpo").unwrap() - 4;
            u32::from_be_bytes(bytes[start..start + 4].try_into().unwrap()) - 24
        };
        let original = make_fixture(&[0, 0]);
        fs::write(&source, &original).unwrap();
        fs::write(&temp, make_fixture(&[0, 1])).unwrap();
        let new = [(Field::Title, list(&["Title"]))].into();
        let zero = mp4_snapshot(&source, &new).unwrap();
        assert!(zero != mp4_snapshot(&temp, &new).unwrap());
        fs::write(&source, make_fixture(&[1])).unwrap();
        assert!(mp4_snapshot(&source, &new).unwrap() != mp4_snapshot(&temp, &new).unwrap());
        fs::remove_file(&temp).unwrap();

        fs::write(&source, &original).unwrap();
        prepare(&source, &temp, &new).unwrap();
        assert_eq!(tempo_width(&original), 2);
        assert_eq!(tempo_width(&fs::read(&temp).unwrap()), 4);
    }

    #[test]
    fn retag_round_trip() {
        for (kind, fixture) in FIXTURES {
            let dir = tempfile::tempdir().unwrap();
            let source = dir.path().join("source");
            fs::write(&source, fixture).unwrap();
            let mut new = replacement();
            new.insert(Field::Artist, list(&["New artist", "Bob"]));
            if kind == FileType::Flac {
                new.insert(Field::Year, list(&["2001"]));
            }
            let edited = round_trip(&dir, &new);
            if kind == FileType::Mpeg {
                assert_eq!(edited[3], fixture[3]);
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn retag_preserves_totals_and_other_tags() {
        use lofty::ape::{ApeItem, ApeTag};
        use std::os::unix::fs::PermissionsExt;

        for (kind, fixture) in FIXTURES {
            let dir = tempfile::tempdir().unwrap();
            let source = dir.path().join("source");
            fs::write(&source, fixture).unwrap();
            if kind == FileType::Mpeg {
                let mut ape = ApeTag::new();
                let item = ApeItem::new("Custom Note".into(), ItemValue::Text("keep APE".into()));
                ape.insert(item.unwrap());
                ape.save_to_path(&source, WriteOptions::default()).unwrap();
            }
            fs::set_permissions(&source, fs::Permissions::from_mode(0o640)).unwrap();
            let new = [(Field::Track, vec![]), (Field::Disc, vec![])].into();
            let edited = round_trip(&dir, &new);
            if kind == FileType::Mpeg {
                assert!(edited.windows(8).any(|bytes| bytes == b"keep APE"));
            }
            let mode = fs::metadata(dir.path().join("new.tmp"))
                .unwrap()
                .permissions()
                .mode();
            assert_eq!(mode & 0o777, 0o640);
        }
    }

    #[test]
    fn retag_raw_edge_cases() {
        for fixture in &FIXTURES[..3] {
            for number in ["03", "3/08"] {
                let dir = tempfile::tempdir().unwrap();
                let source = dir.path().join("source");
                fs::write(&source, fixture.1).unwrap();
                let Metadata::Raw(tag, start) = read(&source).unwrap() else {
                    unreachable!()
                };
                let audio = &fixture.1[start as usize..];
                let old_number = number.split('/').next().unwrap();
                let mut new = replacement();
                new.insert(Field::Track, list(&["7"]));
                new.insert(Field::Artist, list(&["Björk", "東京"]));
                let mut file = File::create(&source).unwrap();
                match tag {
                    RawTag::Id3(mut tag) => {
                        tag.frames
                            .retain(|frame| !matches!(&frame[..4], b"TRCK" | b"APIC"));
                        tag.text(b"TRCK", number).unwrap();
                        let first_odd = tag.frames.len();
                        tag.push(b"COMM", b"\0engdescription\0comment").unwrap();
                        tag.push(b"USLT", b"\0engdescription\0lyrics").unwrap();
                        tag.push(b"TENC", b"\0encoder").unwrap();
                        tag.frames.last_mut().unwrap()[8] = 0x40;
                        tag.push(b"APIC", b"\0\0\x03\0picture").unwrap();
                        tag.push(b"COMM", b"\xff").unwrap();
                        if tag.version == 3 {
                            tag.text(b"TIME", "1706").unwrap();
                        }
                        tag.write(&mut file).unwrap();
                        let mut damaged = audio[..audio.len() - 150].to_vec();
                        damaged.splice(208..208, *b"stray");
                        damaged.extend(b"trailing junk");
                        file.write_all(&damaged).unwrap();
                        let before = read_values(&source).unwrap();
                        assert_eq!(before[&Field::Track], list(&[old_number]));
                        if tag.version == 3 {
                            assert_eq!(before[&Field::Date], list(&["1991-09-24T17:06"]));
                        }
                        let edited = round_trip(&dir, &new);
                        assert_eq!(edited[3], tag.version);
                        assert!(edited.ends_with(&damaged));
                        if tag.version == 3 {
                            let restored = fs::read(dir.path().join("undo.tmp")).unwrap();
                            for frame in tag
                                .frames
                                .iter()
                                .filter(|frame| matches!(&frame[..4], b"TYER" | b"TDAT" | b"TIME"))
                            {
                                assert!(restored.windows(frame.len()).any(|bytes| bytes == frame));
                            }
                        }
                        for frame in &tag.frames[first_odd..first_odd + 5] {
                            assert!(edited.windows(frame.len()).any(|bytes| bytes == frame));
                        }
                        if number == "3/08" {
                            assert!(edited.windows(4).any(|bytes| bytes == b"7/08"));
                        }
                    }
                    RawTag::Flac(_, mut tag) => {
                        let FlacBlock::Comments(comments) = &mut tag.0[1] else {
                            unreachable!()
                        };
                        comments
                            .items
                            .retain(|item| !item.starts_with(b"TRACKNUMBER="));
                        let untouched = ["bAnD=", "ALBUMARTIST=", "lower=first", "LOWER=second"];
                        comments
                            .items
                            .extend(untouched.map(|text| text.as_bytes().to_vec()));
                        comments
                            .items
                            .push(format!("trackNUMBER={number}").into_bytes());
                        let prefix = &FIXTURES[1].1[..269];
                        file.write_all(prefix).unwrap();
                        tag.write(&mut file).unwrap();
                        file.write_all(&audio[..27]).unwrap();
                        assert_eq!(
                            read_values(&source).unwrap()[&Field::Track],
                            list(&[old_number])
                        );
                        new.remove(&Field::AlbumArtist);
                        let edited = round_trip(&dir, &new);
                        assert!(edited.starts_with(prefix));
                        assert!(edited.ends_with(&audio[..27]));
                        let Metadata::Raw(RawTag::Flac(_, actual), _) =
                            read(&dir.path().join("new.tmp")).unwrap()
                        else {
                            unreachable!()
                        };
                        let FlacBlock::Comments(actual) = &actual.0[1] else {
                            unreachable!()
                        };
                        assert!(actual.items.windows(4).any(|items| {
                            items
                                .iter()
                                .map(Vec::as_slice)
                                .eq(untouched.map(str::as_bytes))
                        }));
                        let FlacBlock::Comments(original) = &tag.0[1] else {
                            unreachable!()
                        };
                        assert_eq!(actual.vendor, original.vendor);
                        if number == "3/08" {
                            assert!(actual.items.iter().any(|item| item == b"TRACKTOTAL=08"));
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn retag_odd_legacy_dates() {
        let mut tag = Id3Tag {
            version: 3,
            frames: Vec::new(),
        };
        for (id, text) in [(b"TYER", "1992"), (b"TDRC", "1992"), (b"TIME", "")] {
            tag.text(id, text).unwrap();
        }
        assert_eq!(tag.values()[&Field::Date], ["1992"]);
        let new = Values::from([(Field::Date, list(&["1971"]))]);
        let edited = tag.edited(&new).unwrap();
        assert_eq!(edited.values()[&Field::Date], ["1971"]);
        let old = Values::from([(Field::Date, list(&["1992"]))]);
        assert_eq!(edited.edited(&old).unwrap().values(), tag.values());

        tag.text(b"TDRC", "1999").unwrap();
        assert!(tag.edited(&new).is_err());
    }

    #[test]
    fn retag_riff_mp3() {
        let dir = tempfile::tempdir().unwrap();
        let audio = &FIXTURES[1].1[269..FIXTURES[1].1.len() - 128];
        let mut wave = b"RIFF".to_vec();
        wave.extend((36 + audio.len() as u32).to_le_bytes());
        wave.extend(b"WAVEfmt \x10\0\0\0\x55\0\x01\0\x44\xac\0\0\x40\x1f\0\0\x01\0\0\0data");
        wave.extend((audio.len() as u32).to_le_bytes());
        wave.extend(audio);
        let source = dir.path().join("source");
        fs::write(&source, &wave).unwrap();
        assert!(matches!(
            read_values(&source),
            Err(Refusal::UnsupportedFormat)
        ));
        let temp = dir.path().join("new.tmp");
        assert!(matches!(
            prepare(&source, &temp, &replacement()),
            Err(Refusal::UnsupportedFormat)
        ));
        assert!(!temp.exists());
        assert_eq!(fs::read(&source).unwrap(), wave);
        fs::write(&source, [&FIXTURES[1].1[..269], &wave].concat()).unwrap();
        assert!(round_trip(&dir, &replacement()).ends_with(&wave));
    }

    #[test]
    fn retag_id3_chapter_offsets_and_aspi() {
        let new = Values::from([(Field::Title, list(&["New title"]))]);
        let chapter = [b"chapter\0".as_slice(), &[0; 8], &[255; 8]].concat();
        for version in [3, 4] {
            let mut tag = Id3Tag {
                version,
                frames: Vec::new(),
            };
            tag.push(b"CHAP", &chapter).unwrap();
            assert_eq!(tag.edited(&new).unwrap().frames[0], tag.frames[0]);
            for index in [26, 30, 9] {
                let old = tag.frames[0][index];
                tag.frames[0][index] = 1;
                assert!(
                    matches!(tag.edited(&new), Err(Refusal::UnsupportedTag)),
                    "{version}: {index}"
                );
                tag.frames[0][index] = old;
            }
            tag.frames.clear();
            tag.push(b"CHAP", &chapter[..23]).unwrap();
            assert!(matches!(tag.edited(&new), Err(Refusal::UnsupportedTag)));
            tag.frames.clear();
            tag.push(b"ASPI", &[0; 12]).unwrap();
            assert!(matches!(tag.edited(&new), Err(Refusal::UnsupportedTag)));
        }
    }

    #[test]
    fn retag_id3_ctoc_offsets() {
        let new = Values::from([(Field::Title, list(&["New title"]))]);
        let contents = b"toc\0\x03\x01chapter\0";
        for version in [3, 4] {
            let mut child = Id3Tag {
                version,
                frames: Vec::new(),
            };
            let mut tag = Id3Tag {
                version,
                frames: Vec::new(),
            };
            child.text(b"TIT2", "Contents").unwrap();
            tag.push(b"CTOC", &[contents.as_slice(), &child.frames[0]].concat())
                .unwrap();
            assert_eq!(tag.edited(&new).unwrap().frames[0], tag.frames[0]);
            for (id, body) in [
                (b"CHAP", [b"chapter\0".as_slice(), &[0; 16]].concat()),
                (b"ASPI", vec![0; 12]),
            ] {
                child.frames.clear();
                child.push(id, &body).unwrap();
                tag.frames.clear();
                tag.push(b"CTOC", &[contents.as_slice(), &child.frames[0]].concat())
                    .unwrap();
                assert!(
                    matches!(tag.edited(&new), Err(Refusal::UnsupportedTag)),
                    "{version}: {id:?}"
                );
            }
            let mut nested = Vec::new();
            for _ in 0..64 {
                child.frames.clear();
                child
                    .push(b"CTOC", &[contents.as_slice(), &nested].concat())
                    .unwrap();
                nested = child.frames.pop().unwrap();
            }
            tag.frames = vec![nested];
            assert!(matches!(tag.edited(&new), Err(Refusal::UnsupportedTag)));
        }
    }

    #[test]
    fn retag_id3_custom_title_description() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("source");
        let mut tag = Id3Tag {
            version: 4,
            frames: Vec::new(),
        };
        tag.text(b"TXXX", "TIT2\0keep this").unwrap();
        let mut file = File::create(&source).unwrap();
        tag.write(&mut file).unwrap();
        file.write_all(&FIXTURES[1].1[269..]).unwrap();
        assert!(read_values(&source).unwrap()[&Field::Title].is_empty());
        let edited = round_trip(&dir, &Values::from([(Field::Title, list(&["New title"]))]));
        assert!(
            edited
                .windows(tag.frames[0].len())
                .any(|bytes| bytes == tag.frames[0])
        );
    }

    #[test]
    fn retag_id3_unreadable_edited_frames() {
        let mut malformed_utf16 = vec![1, 0xff, 0xfe];
        malformed_utf16.extend(
            "MusicBrainz Album Id\0"
                .encode_utf16()
                .flat_map(u16::to_le_bytes),
        );
        malformed_utf16.push(0xff);
        for (version, id, body, flags, field, refuse) in [
            (4, b"TIT2", b"\x03\xff".as_slice(), 0, Field::Title, true),
            (4, b"TIT2", b"\x03title", 1, Field::Title, true),
            (3, b"TYER", b"\xff", 0, Field::Date, true),
            (3, b"TDAT", b"\xff", 0, Field::Date, true),
            (3, b"TIME", b"\0year", 1, Field::Date, true),
            (
                4,
                b"TXXX",
                b"\x03MusicBrainz Album Id\0\xff",
                0,
                Field::ReleaseId,
                true,
            ),
            (4, b"TXXX", &malformed_utf16, 0, Field::ReleaseId, true),
            (
                4,
                b"TXXX",
                b"\x03MusicBrainz Album Id",
                0,
                Field::ReleaseId,
                true,
            ),
            (4, b"TXXX", b"\x03Custom\0\xff", 1, Field::ReleaseId, true),
            (4, b"TXXX", b"\x03Custom\0\xff", 0, Field::ReleaseId, false),
            (
                4,
                b"TXXX",
                b"\x03MusicBrainz Release Group Id\0\xff",
                0,
                Field::ReleaseId,
                false,
            ),
            (
                4,
                b"UFID",
                b"http://musicbrainz.org\0\xff",
                0,
                Field::RecordingId,
                true,
            ),
            (4, b"UFID", b"other\0\xff", 1, Field::RecordingId, true),
            (4, b"UFID", b"other\0\xff", 0, Field::RecordingId, false),
        ] {
            let mut tag = Id3Tag {
                version,
                frames: Vec::new(),
            };
            tag.push(id, body).unwrap();
            tag.frames[0][9] = flags;
            let new = Values::from([(field, list(&["2001"]))]);
            let result = tag.edited(&new);
            if refuse {
                assert!(
                    matches!(result, Err(Refusal::UnsupportedTag)),
                    "{id:?} {body:?}"
                );
            } else {
                assert_eq!(result.unwrap().frames[0], tag.frames[0]);
            }
            let unrelated = if field == Field::Title {
                Field::Album
            } else {
                Field::Title
            };
            let edited = tag
                .edited(&Values::from([(unrelated, list(&["Other"]))]))
                .unwrap();
            assert_eq!(edited.frames[0], tag.frames[0]);
        }
    }

    #[test]
    fn retag_id3_utf16_txxx_decodes_each_bom_after_length_prefix() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("source");
        let uuid = "99a4e952-aeaf-4a05-a3cb-ba3a14f96c70";
        let mut body = vec![1, 0xff, 0xfe];
        body.extend(
            "MusicBrainz Album Id"
                .encode_utf16()
                .flat_map(u16::to_le_bytes),
        );
        body.extend([0, 0, 0xfe, 0xff]);
        body.extend(uuid.encode_utf16().flat_map(u16::to_be_bytes));
        let mut frame = encode_syncsafe(body.len()).unwrap().to_vec();
        frame.extend(body);
        let mut tag = Id3Tag {
            version: 4,
            frames: Vec::new(),
        };
        tag.push(b"TXXX", &frame).unwrap();
        tag.frames[0][9] = 1;
        let mut file = File::create(&source).unwrap();
        tag.write(&mut file).unwrap();
        file.write_all(&FIXTURES[1].1[269..]).unwrap();
        drop(file);

        assert_eq!(read_values(&source).unwrap()[&Field::ReleaseId], [uuid]);
        round_trip(
            &dir,
            &Values::from([(
                Field::ReleaseId,
                list(&["2d912d07-897f-44de-9f4f-4e8d4ed27a8b"]),
            )]),
        );
    }

    #[test]
    fn retag_flac_refuses_nul_in_edited_values() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("source");
        let temp = dir.path().join("new.tmp");
        let clean = FIXTURES[0].1;
        fs::write(&source, clean).unwrap();
        let Metadata::Raw(RawTag::Flac(prefix, tag), audio) = read(&source).unwrap() else {
            panic!("expected FLAC");
        };
        let title = |value| Values::from([(Field::Title, list(&[value]))]);
        let mut file = File::create(&source).unwrap();
        file.write_all(&prefix).unwrap();
        tag.edited(&title("Old\0")).write(&mut file).unwrap();
        file.write_all(&clean[audio as usize..]).unwrap();
        drop(file);
        assert!(matches!(
            prepare(&source, &temp, &title("New")),
            Err(Refusal::UnsupportedTag)
        ));
        assert!(!temp.exists());

        fs::write(&source, clean).unwrap();
        assert!(matches!(
            prepare(&source, &temp, &title("New\0")),
            Err(Refusal::UnsupportedTag)
        ));
        assert!(!temp.exists());
    }

    #[test]
    fn retag_id3_txxx_with_body_prefixes() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("source");
        let new = Values::from([(Field::ReleaseId, list(&["new release"]))]);
        for (flags, group, length) in [(0x01, false, true), (0x40, true, false), (0x41, true, true)]
        {
            let mut tag = Id3Tag {
                version: 4,
                frames: Vec::new(),
            };
            let body = b"\x03MusicBrainz Release Group Id\0keep this";
            let mut prefixed = Vec::new();
            if group {
                prefixed.push(0x80);
            }
            if length {
                prefixed.extend(encode_syncsafe(body.len()).unwrap());
            }
            prefixed.extend(body);
            tag.push(b"TXXX", &prefixed).unwrap();
            tag.frames[0][9] = flags;
            let mut file = File::create(&source).unwrap();
            tag.write(&mut file).unwrap();
            file.write_all(&FIXTURES[1].1[269..]).unwrap();
            drop(file);
            let edited = round_trip(&dir, &new);
            assert!(
                edited
                    .windows(tag.frames[0].len())
                    .any(|bytes| bytes == tag.frames[0])
            );
            fs::remove_file(dir.path().join("new.tmp")).unwrap();
            fs::remove_file(dir.path().join("undo.tmp")).unwrap();
            let edit_group = Values::from([(Field::ReleaseGroupId, list(&["edited group"]))]);
            assert_eq!(tag.edited(&edit_group).is_err(), group);
            let edit_title = Values::from([(Field::Title, list(&["title"]))]);
            for body_flag in [0x02, 0x04, 0x08] {
                tag.frames[0][9] = flags | body_flag;
                assert!(matches!(tag.edited(&new), Err(Refusal::UnsupportedTag)));
                assert_eq!(tag.edited(&edit_title).unwrap().frames[0], tag.frames[0]);
            }
        }
    }

    #[test]
    fn retag_id3_refuses_unrestorable_track() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("source");
        let temp = dir.path().join("new.tmp");
        let mut tag = Id3Tag {
            version: 3,
            frames: Vec::new(),
        };
        tag.text(b"TRCK", "1/12\x002/12").unwrap();
        let mut file = File::create(&source).unwrap();
        tag.write(&mut file).unwrap();
        file.write_all(&FIXTURES[1].1[269..]).unwrap();
        drop(file);
        let bytes = fs::read(&source).unwrap();
        assert_eq!(
            read_values(&source).unwrap()[&Field::Track],
            list(&["1/12", "2/12"])
        );
        let new = Values::from([(Field::Track, list(&["3"]))]);
        assert!(matches!(
            prepare(&source, &temp, &new),
            Err(Refusal::Verification | Refusal::UnsupportedTag)
        ));
        assert!(!temp.exists());
        assert_eq!(fs::read(&source).unwrap(), bytes);
    }

    #[test]
    fn retag_id3_v23_repeated_frames() {
        let mut tag = Id3Tag {
            version: 3,
            frames: Vec::new(),
        };
        let new = Values::from([(Field::Artist, list(&["New artist"]))]);
        tag.text(b"TPE1", "First\0Second").unwrap();
        let edited = tag.edited(&new).unwrap();
        let restored = edited
            .edited(&Values::from([(
                Field::Artist,
                tag.values()[&Field::Artist].clone(),
            )]))
            .unwrap();
        assert_eq!(restored.frames, tag.frames);
        tag.text(b"TPE1", "Third").unwrap();
        assert!(matches!(tag.edited(&new), Err(Refusal::UnsupportedTag)));
        let edited = tag
            .edited(&Values::from([(Field::Title, list(&["Title"]))]))
            .unwrap();
        assert_eq!(edited.frames[..2], tag.frames);

        for track in ["3\x0008", "side A\0side B"] {
            let mut tag = Id3Tag {
                version: 3,
                frames: Vec::new(),
            };
            tag.text(b"TRCK", track).unwrap();
            let edited = tag
                .edited(&Values::from([(Field::Track, list(&["7"]))]))
                .unwrap();
            let restored = edited
                .edited(&Values::from([(
                    Field::Track,
                    tag.values()[&Field::Track].clone(),
                )]))
                .unwrap();
            assert_eq!(restored.frames, tag.frames);
        }
    }

    #[test]
    fn retag_mp4_offset_boxes() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("source");
        let atom = |code: &[u8; 4], body: &[u8]| {
            [&((8 + body.len()) as u32).to_be_bytes()[..], code, body].concat()
        };
        let iloc = atom(b"iloc", &[0; 8]);
        let handler = atom(b"hdlr", b"\0\0\0\0\0\0\0\0mdir");
        let meta = atom(b"meta", [&[0; 4][..], &handler, &iloc].concat().as_slice());
        let empty_meta = atom(b"meta", &[0; 4]);
        let meco = atom(b"meco", &[]);
        let mut opaque = vec![0; 32 * 1024 - 9];
        opaque.extend_from_slice(b"\0\0\0\x01meco");
        opaque.extend_from_slice(&16_u64.to_be_bytes());
        let movie = atom(b"moov", &[]);
        let saio = atom(b"saio", &[0; 8]);
        let stbl = atom(b"stbl", &saio);
        let minf = atom(b"minf", &stbl);
        let mdia = atom(b"mdia", &minf);
        let mut accepted = Vec::new();
        for (name, bytes) in [
            ("/meta/iloc", [&movie[..], &meta].concat()),
            ("/moov/meta/iloc", atom(b"moov", &meta)),
            ("/moov/udta/meta/iloc", atom(b"moov", &atom(b"udta", &meta))),
            ("/moov/trak/meta/iloc", atom(b"moov", &atom(b"trak", &meta))),
            ("/meta", [&movie[..], &empty_meta].concat()),
            (
                "/moov/trak/meta",
                atom(b"moov", &atom(b"trak", &empty_meta)),
            ),
            (
                "/moov/trak/udta/meta",
                atom(b"moov", &atom(b"trak", &atom(b"udta", &empty_meta))),
            ),
            ("/meco", [&movie[..], &meco].concat()),
            ("/moov/uuid/meco", atom(b"moov", &atom(b"uuid", &opaque))),
            (
                "/moov/trak/edts/meco",
                atom(b"moov", &atom(b"trak", &atom(b"edts", &meco))),
            ),
            (
                "/moov/trak/mdia/minf/stbl/saio",
                atom(b"moov", &atom(b"trak", &mdia)),
            ),
            ("/moof", [&movie[..], &atom(b"moof", &[])].concat()),
            ("/mfra", [&movie[..], &atom(b"mfra", &[])].concat()),
            ("/sidx", [&movie[..], &atom(b"sidx", &[])].concat()),
        ] {
            fs::write(&source, bytes).unwrap();
            if !matches!(
                check_mp4(&source).and_then(|()| mp4_snapshot(&source, &Values::new())),
                Err(Refusal::UnsupportedMp4Metadata)
            ) {
                accepted.push(name);
            }
        }
        assert!(accepted.is_empty(), "{accepted:?}");
    }

    #[test]
    fn retag_mp4_accepts_metadata_handler_name() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("source");
        let mut bytes = FIXTURES[3].1.to_vec();
        let name = bytes
            .windows(b"SoundHandler".len())
            .position(|name| name == b"SoundHandler")
            .unwrap();
        bytes.splice(name..name + 12, *b"metadata handler");
        for code in [b"moov", b"trak", b"mdia", b"hdlr"] {
            let start = bytes.windows(4).position(|name| name == code).unwrap() - 4;
            let size = u32::from_be_bytes(bytes[start..start + 4].try_into().unwrap());
            bytes[start..start + 4].copy_from_slice(&(size + 4).to_be_bytes());
        }
        let offset = bytes.windows(4).position(|code| code == b"stco").unwrap() + 12;
        let chunk = u32::from_be_bytes(bytes[offset..offset + 4].try_into().unwrap());
        bytes[offset..offset + 4].copy_from_slice(&(chunk + 4).to_be_bytes());
        fs::write(&source, bytes).unwrap();
        round_trip(&dir, &Values::from([(Field::Title, list(&["New title"]))]));
    }

    #[test]
    fn retag_mp4_refuses_freeform_with_empty_text_child() {
        use lofty::mp4::{Atom, AtomData};

        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("source");
        let temp = dir.path().join("new.tmp");
        fs::write(&source, FIXTURES[3].1).unwrap();
        let mut tag = read_mp4(&source).unwrap().remove_ilst().unwrap();
        let mut atom = Atom::new(
            AtomIdent::Freeform {
                mean: "com.apple.iTunes".into(),
                name: "MusicBrainz Album Id".into(),
            },
            AtomData::UTF8("99a4e952-aeaf-4a05-a3cb-ba3a14f96c70".into()),
        );
        atom.push_data(AtomData::UTF8(String::new()));
        tag.insert(atom);
        tag.save_to_path(&source, WriteOptions::default()).unwrap();

        let new = Values::from([(
            Field::ReleaseId,
            list(&["2d912d07-897f-44de-9f4f-4e8d4ed27a8b"]),
        )]);
        assert!(matches!(
            prepare(&source, &temp, &new),
            Err(Refusal::UnsupportedTag)
        ));
        assert!(!temp.exists());
    }

    #[test]
    fn retag_mp4_empty_atoms() {
        use lofty::mp4::{Atom, AtomData};

        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("source");
        fs::write(&source, FIXTURES[3].1).unwrap();
        let mut tag = read_mp4(&source).unwrap().remove_ilst().unwrap();
        for code in [*b"sonm", *b"\xa9nam"] {
            tag.insert(Atom::new(
                AtomIdent::Fourcc(code),
                AtomData::UTF8(String::new()),
            ));
        }
        for (name, value) in [
            ("custom_empty", ""),
            ("custom_note", "keep this"),
            ("MusicBrainz Album Id", ""),
        ] {
            tag.insert(Atom::new(
                AtomIdent::Freeform {
                    mean: "com.apple.iTunes".into(),
                    name: name.into(),
                },
                AtomData::UTF8(value.into()),
            ));
        }
        tag.save_to_path(&source, WriteOptions::default()).unwrap();
        let bytes = fs::read(&source).unwrap();
        assert!(bytes.windows(12).any(|bytes| bytes == b"custom_empty"));
        assert!(bytes.windows(4).any(|bytes| bytes == b"sonm"));
        let mut new = replacement();
        new.insert(Field::Track, list(&["03"]));
        new.insert(Field::AlbumArtist, list(&[""]));
        let temp = dir.path().join("new.tmp");
        assert!(matches!(
            prepare(&source, &temp, &new),
            Err(Refusal::UnsupportedMp4Metadata)
        ));
        assert!(!temp.exists());
        assert_eq!(fs::read(&source).unwrap(), bytes);
        tag.retain(|atom| !matches!(atom.ident(), AtomIdent::Freeform { name, .. } if name == "custom_empty"));
        tag.save_to_path(&source, WriteOptions::default()).unwrap();
        let bytes = fs::read(&source).unwrap();
        assert!(matches!(
            prepare(&source, &temp, &new),
            Err(Refusal::UnsupportedMp4Metadata)
        ));
        assert!(!temp.exists());
        assert_eq!(fs::read(&source).unwrap(), bytes);
        tag.retain(|atom| !matches!(atom.ident(), AtomIdent::Freeform { name, .. } if name == "MusicBrainz Album Id"));
        tag.save_to_path(&source, WriteOptions::default()).unwrap();
        let edited = round_trip(&dir, &new);
        assert!(edited.windows(9).any(|bytes| bytes == b"keep this"));
    }

    #[test]
    fn retag_refuses_readonly_before_opening_temp() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("source");
        let temp = dir.path().join("new.tmp");
        fs::write(&source, FIXTURES[0].1).unwrap();
        fs::write(&temp, b"existing").unwrap();
        let mut permissions = source.metadata().unwrap().permissions();
        permissions.set_readonly(true);
        fs::set_permissions(&source, permissions).unwrap();
        let result = prepare(&source, &temp, &replacement());
        // Windows cannot delete a read-only file, so the test directory needs it cleared;
        // there the call only drops the attribute.
        #[cfg(windows)]
        #[allow(clippy::permissions_set_readonly_false)]
        {
            let mut permissions = source.metadata().unwrap().permissions();
            permissions.set_readonly(false);
            fs::set_permissions(&source, permissions).unwrap();
        }
        assert_eq!(result.unwrap_err().to_string(), "read-only file");
        assert_eq!(fs::read(&temp).unwrap(), b"existing");
        assert_eq!(fs::read(&source).unwrap(), FIXTURES[0].1);
    }

    #[cfg(target_os = "linux")]
    fn set_test_acl(path: &Path, attr: &str, owner_permissions: u16) -> bool {
        use std::os::unix::fs::MetadataExt;

        let uid = path.metadata().unwrap().uid();
        let mut acl = 2_u32.to_le_bytes().to_vec();
        for (tag, permissions, id) in [
            (1_u16, owner_permissions, u32::MAX),
            (2, 6, uid),
            (4, 4, u32::MAX),
            (16, 6, u32::MAX),
            (32, 4, u32::MAX),
        ] {
            acl.extend(tag.to_le_bytes());
            acl.extend(permissions.to_le_bytes());
            acl.extend(id.to_le_bytes());
        }
        match xattr::set(path, attr, &acl) {
            Ok(()) => true,
            Err(error) if error.kind() == io::ErrorKind::Unsupported => false,
            Err(error) => panic!("{error}"),
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn retag_removes_inherited_acl() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("source");
        let temp = dir.path().join("new.tmp");
        let probe = dir.path().join("probe");
        let access = "system.posix_acl_access";
        fs::write(&source, FIXTURES[0].1).unwrap();
        if !set_test_acl(dir.path(), "system.posix_acl_default", 7) {
            return;
        }
        fs::write(&probe, []).unwrap();
        assert!(xattr::get(&probe, access).unwrap().is_some());
        assert!(xattr::get(&source, access).unwrap().is_none());
        prepare(&source, &temp, &replacement()).unwrap();
        assert!(xattr::get(&temp, access).unwrap().is_none());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn retag_refuses_effectively_readonly_before_opening_temp() {
        use std::os::unix::fs::MetadataExt;

        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("source");
        let temp = dir.path().join("new.tmp");
        fs::write(&source, FIXTURES[0].1).unwrap();
        if !set_test_acl(&source, "system.posix_acl_access", 4) {
            return;
        }
        assert_ne!(source.metadata().unwrap().mode() & 0o222, 0);
        match OpenOptions::new().write(true).open(&source) {
            Ok(_) => return,
            Err(error) => assert_eq!(error.kind(), io::ErrorKind::PermissionDenied),
        }
        fs::write(&temp, b"existing").unwrap();
        assert!(matches!(
            prepare(&source, &temp, &replacement()),
            Err(Refusal::ReadOnly)
        ));
        assert_eq!(fs::read(&temp).unwrap(), b"existing");
        assert_eq!(fs::read(&source).unwrap(), FIXTURES[0].1);
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn retag_preserves_unix_file_metadata() {
        use std::os::unix::fs::{MetadataExt, PermissionsExt, fchown};
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("source");
        let temp = dir.path().join("new.tmp");
        fs::write(&source, FIXTURES[0].1).unwrap();
        let file = File::open(&source).unwrap();
        let ownership = if file.metadata().unwrap().uid() == 0 {
            fchown(&file, Some(65534), Some(65534))
        } else if let Ok(groups) = std::process::Command::new("id").arg("-G").output()
            && let Some(group) = String::from_utf8_lossy(&groups.stdout)
                .split_whitespace()
                .filter_map(|group| group.parse().ok())
                .find(|&group| group != file.metadata().unwrap().gid())
        {
            fchown(&file, None, Some(group))
        } else {
            Ok(())
        };
        if let Err(error) = ownership {
            assert!(
                matches!(
                    error.kind(),
                    io::ErrorKind::InvalidInput | io::ErrorKind::PermissionDenied
                ),
                "{error}"
            );
        }
        fs::set_permissions(&source, fs::Permissions::from_mode(0o6750)).unwrap();
        let attr = if cfg!(target_os = "macos") {
            "org.mcat.test"
        } else {
            "user.mcat.test"
        };
        match xattr::set(&source, attr, b"keep this") {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::Unsupported => return,
            Err(error) => panic!("{error}"),
        }
        prepare(&source, &temp, &replacement()).unwrap();
        let before = source.metadata().unwrap();
        let after = temp.metadata().unwrap();
        assert_eq!(
            (after.uid(), after.gid(), after.mode()),
            (before.uid(), before.gid(), before.mode())
        );
        assert_eq!(
            xattr::get(&temp, attr).unwrap().as_deref(),
            Some(b"keep this".as_slice())
        );
    }

    #[test]
    fn retag_untagged_audio() {
        for (kind, fixture) in FIXTURES {
            let dir = tempfile::tempdir().unwrap();
            let source = dir.path().join(match kind {
                FileType::Flac => "source.flac",
                FileType::Mpeg => "source.mp3",
                _ => "source.m4a",
            });
            fs::write(&source, fixture).unwrap();
            kind.primary_tag_type()
                .remove_from_path(&source, WriteOptions::default())
                .unwrap();
            if kind == FileType::Mpeg {
                TagType::Id3v1
                    .remove_from_path(&source, WriteOptions::default())
                    .unwrap();
            }
            assert!(read_values(&source).unwrap().values().all(Vec::is_empty));
            fs::rename(source, dir.path().join("source")).unwrap();
            round_trip(&dir, &replacement());
        }
    }

    #[test]
    fn retag_refusals() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("source.mp3");
        let temp = dir.path().join("new.tmp");
        let new = replacement();
        let mdta = &include_bytes!("../tests/data/mdta.m4a")[..];
        let mut direct_meta = mdta.to_vec();
        fs::write(&source, mdta).unwrap();
        let mut reader = BufReader::new(File::open(&source).unwrap());
        let roots = boxes(&mut reader, 0, mdta.len() as u64, false).unwrap();
        let movie = roots.iter().find(|atom| &atom.code == b"moov").unwrap();
        let children = boxes(&mut reader, movie.body, movie.end, true).unwrap();
        let udta = children.iter().find(|atom| &atom.code == b"udta").unwrap();
        let movie_size = (movie.end - movie.body) as u32;
        // Remove the udta header so the same mdta handler is now at moov/meta.
        direct_meta[movie.body as usize - 8..movie.body as usize - 4]
            .copy_from_slice(&movie_size.to_be_bytes());
        direct_meta.drain(udta.body as usize - 8..udta.body as usize);
        drop(reader);
        let refuse = |fixture: &[u8], new: &Values, expected: Refusal| {
            fs::write(&source, fixture).unwrap();
            let error = prepare(&source, &temp, new).unwrap_err();
            assert_eq!(
                std::mem::discriminant(&error),
                std::mem::discriminant(&expected),
                "{error:?}"
            );
            assert_eq!(fs::read(&source).unwrap(), fixture);
            assert!(!temp.exists());
        };
        for (fixture, expected) in [
            (mdta, Refusal::UnsupportedMp4Metadata),
            (&direct_meta, Refusal::UnsupportedMp4Metadata),
            (
                &include_bytes!("../tests/data/unsupported.wav")[..],
                Refusal::UnsupportedFormat,
            ),
            (
                &FIXTURES[3].1[..FIXTURES[3].1.len() / 2],
                Refusal::Unreadable,
            ),
            (&FIXTURES[2].1[..30], Refusal::Unreadable),
            (&FIXTURES[0].1[..30], Refusal::Unreadable),
            (&b"garbage"[..], Refusal::Unreadable),
        ] {
            refuse(fixture, &new, expected);
        }
        let fixture = FIXTURES[1].1;
        for (index, byte) in [(3, 2), (5, 0x40), (5, 0x80)] {
            let mut flagged = fixture.to_vec();
            flagged[index] = byte;
            refuse(&flagged, &new, Refusal::UnsupportedTag);
        }
        refuse(
            fixture,
            &[(Field::Year, list(&["2000"]))].into(),
            Refusal::Write,
        );
        refuse(
            fixture,
            &[(Field::RecordingId, list(&["first", "second"]))].into(),
            Refusal::Verification,
        );

        fs::write(&temp, b"existing").unwrap();
        assert!(
            matches!(prepare(&source, &temp, &new), Err(Refusal::Io(error)) if error.kind() == io::ErrorKind::AlreadyExists)
        );
        assert_eq!(fs::read(&temp).unwrap(), b"existing");
        assert_eq!(fs::read(&source).unwrap(), fixture);

        TagType::Id3v2
            .remove_from_path(&source, WriteOptions::default())
            .unwrap();
        let bytes = fs::read(&source).unwrap();
        let another = dir.path().join("other.tmp");
        assert!(matches!(
            prepare(&source, &another, &new),
            Err(Refusal::UnsupportedTag)
        ));
        assert!(!another.exists());
        assert_eq!(fs::read(&source).unwrap(), bytes);
    }

    #[test]
    fn retag_changes() {
        let release = Release {
            id: "release-id".into(),
            group_id: "group-id".into(),
            title: "Album".into(),
            artist: "Album artist".into(),
            year: Some(2001),
            date: Some("2001-08-03".into()),
            original_year: Some(1991),
            country: None,
            format: None,
            various_artists: false,
            tracks: Vec::new(),
        };
        let track = Track {
            recording_id: "recording-id".into(),
            release_track_id: "release-track-id".into(),
            title: "Title".into(),
            artist: "Artist".into(),
            duration: None,
            index: 0,
            disc: 1,
            number: 3,
        };
        let mut old = changes(&Values::new(), &release, &track);
        assert_eq!(old.len(), Field::MAPPING.len() - 1);
        assert_eq!(old[&Field::Date], list(&["1991"]));
        old.insert(Field::Date, list(&["1991-09-24"]));
        old.insert(Field::Track, list(&["03/12"]));
        old.insert(Field::Disc, list(&["01/2"]));
        assert!(changes(&old, &release, &track).is_empty());
        old.insert(Field::Artist, list(&["Artist", "Other"]));
        old.insert(Field::Date, list(&["1991-09-24", "1991"]));
        old.insert(Field::Track, list(&["3", "3"]));
        assert_eq!(
            changes(&old, &release, &track),
            [
                (Field::Artist, list(&["Artist"])),
                (Field::Date, list(&["1991"])),
                (Field::Track, list(&["3"])),
            ]
            .into()
        );

        let mut newer = release.clone();
        newer.original_year = None;
        old.insert(Field::Year, list(&["1991"]));
        let changed = changes(&old, &newer, &track);
        assert_eq!(changed[&Field::Date], list(&["2001"]));
        assert_eq!(changed[&Field::Year], list(&["2001"]));
        old.remove(&Field::Year);
        assert!(!changes(&old, &newer, &track).contains_key(&Field::Year));

        let mut empty = track.clone();
        empty.artist = " ".into();
        empty.recording_id.clear();
        empty.number = 0;
        newer.year = None;
        assert!(changes(&old, &newer, &empty).is_empty());
    }
}
