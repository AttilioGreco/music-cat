use std::{
    fs::{self, File},
    io::{self, Read, Seek, SeekFrom, Write as _},
    path::Path,
    time::Duration,
};

use lofty::{
    config::{ParseOptions, ParsingMode},
    file::TaggedFileExt,
    picture::PictureType,
    probe::Probe,
};

use super::{Error, Result, Server, number};

pub(super) const DEFAULT_LIMIT: usize = 8192;
const FILENAMES: [&str; 6] = [
    "cover.jpg",
    "cover.png",
    "cover.webp",
    "folder.jpg",
    "folder.png",
    "front.jpg",
];
const READ_TIMEOUT: Duration = Duration::from_secs(10);
const NO_ART: Error = Error(50, "No file exists");

pub(super) fn set_limit(limit: &mut usize, arg: &str) -> Result<()> {
    let value = number(arg)?;
    if value < 64 {
        return Err(Error::arg("binarylimit must be at least 64"));
    }
    *limit = value;
    Ok(())
}

impl Server {
    pub(super) async fn artwork(
        &self,
        command: &str,
        args: &[String],
        limit: usize,
        out: &mut Vec<u8>,
    ) -> Result<()> {
        let offset = number::<u64>(&args[1])?;
        let path = {
            let state = self.state.lock().unwrap();
            let track = state
                .library
                .track_by_path(&args[0])?
                .ok_or(Error::MISSING_SONG)?;
            self.music_dir.join(track.path)
        };
        let embedded = command == "readpicture";
        let shown = path.clone();
        let read = tokio::task::spawn_blocking(move || {
            if embedded {
                read_picture(&path, offset, limit)
            } else {
                read_cover(&path, offset, limit).map(Some)
            }
        });
        // A stuck read (e.g. a stalled network mount) must not freeze the whole connection;
        // the blocking thread cannot be cancelled, only abandoned.
        let chunk = tokio::time::timeout(READ_TIMEOUT, read)
            .await
            .map_err(|_| {
                tracing::warn!(path = %shown.display(), "cover art read timed out");
                Error(52, "cover art read timed out")
            })?
            .map_err(|error| {
                tracing::warn!(%error, path = %shown.display(), "cover art read panicked");
                Error(52, "cover art read failed")
            })??;
        if let Some(chunk) = chunk {
            let _ = writeln!(out, "size: {}", chunk.size);
            if let Some(mime) = chunk.mime {
                let _ = writeln!(out, "type: {mime}");
            }
            let _ = writeln!(out, "binary: {}", chunk.bytes.len());
            out.extend(chunk.bytes);
            out.push(b'\n');
        }
        Ok(())
    }
}

struct Chunk {
    size: u64,
    mime: Option<String>,
    bytes: Vec<u8>,
}

fn read_cover(path: &Path, offset: u64, limit: usize) -> Result<Chunk> {
    let dir = path.parent().ok_or(NO_ART)?;
    let mut best = None;
    for entry in fs::read_dir(dir).map_err(io_error)? {
        let entry = entry.map_err(io_error)?;
        let name = entry.file_name();
        let Some(rank) = FILENAMES
            .iter()
            .position(|candidate| name.eq_ignore_ascii_case(candidate))
        else {
            continue;
        };
        if !fs::metadata(entry.path()).is_ok_and(|metadata| metadata.is_file()) {
            continue;
        }
        if best
            .as_ref()
            .is_none_or(|(best_rank, best_name)| (rank, &name) < (*best_rank, best_name))
        {
            best = Some((rank, name));
        }
    }
    let (_, name) = best.ok_or(NO_ART)?;
    let mut file = File::open(dir.join(name)).map_err(io_error)?;
    let size = file.metadata().map_err(io_error)?.len();
    let len = chunk_len(size, offset, limit)?;
    file.seek(SeekFrom::Start(offset)).map_err(io_error)?;
    let mut bytes = Vec::new();
    file.take(len as u64)
        .read_to_end(&mut bytes)
        .map_err(io_error)?;
    Ok(Chunk {
        size,
        mime: None,
        bytes,
    })
}

fn read_picture(path: &Path, offset: u64, limit: usize) -> Result<Option<Chunk>> {
    let file = File::open(path).map_err(io_error)?;
    let audio = Probe::new(io::BufReader::new(file))
        .guess_file_type()
        .map_err(io_error)?
        .options(
            ParseOptions::new()
                .read_properties(false)
                .parsing_mode(ParsingMode::Relaxed),
        )
        .read()
        .map_err(|error| {
            // A file lofty cannot parse has no usable artwork; that is not a server failure.
            tracing::debug!(%error, path = %path.display(), "cannot read embedded artwork");
            NO_ART
        })?;
    let mut pictures = audio.tags().iter().flat_map(|tag| tag.pictures());
    let Some(first) = pictures.next() else {
        return Ok(None);
    };
    let picture = if first.pic_type() == PictureType::CoverFront {
        first
    } else {
        pictures
            .find(|picture| picture.pic_type() == PictureType::CoverFront)
            .unwrap_or(first)
    };
    let size = picture.data().len() as u64;
    let len = chunk_len(size, offset, limit)?;
    let mime = picture
        .mime_type()
        .map(|mime| mime.as_str())
        .filter(|mime| !mime.contains(['\n', '\r']))
        .map(str::to_owned);
    let offset = offset as usize;
    Ok(Some(Chunk {
        size,
        mime,
        bytes: picture.data()[offset..offset + len].to_vec(),
    }))
}

fn chunk_len(size: u64, offset: u64, limit: usize) -> Result<usize> {
    let remaining = size
        .checked_sub(offset)
        .ok_or(Error::arg("bad file offset"))?;
    Ok(remaining.min(limit as u64) as usize)
}

fn io_error(error: io::Error) -> Error {
    if error.kind() == io::ErrorKind::NotFound {
        return NO_ART;
    }
    tracing::error!(%error, "cover art read failed");
    Error(52, "cover art read failed")
}
