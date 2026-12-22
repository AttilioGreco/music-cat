use mcat_core::{Library, Track};
use std::{
    collections::HashMap,
    ffi::{OsStr, OsString},
    fs::{self, File},
    io::{self, Read, Seek, SeekFrom, Write as _},
    path::{Path, PathBuf},
    sync::{LazyLock, Mutex},
    time::{Duration, Instant, SystemTime},
};

use lofty::{
    config::{ParseOptions, ParsingMode},
    file::TaggedFileExt,
    picture::PictureType,
    probe::Probe,
};

use super::{Error, Result, Server, number};

pub(super) const DEFAULT_LIMIT: usize = 8192;
const FILENAMES: &[&str] = &[
    "cover.jpg",
    "cover.jpeg",
    "cover.png",
    "cover.webp",
    "folder.jpg",
    "folder.jpeg",
    "folder.png",
    "front.jpg",
    "front.jpeg",
    "front.png",
];
const SUBFOLDERS: &[&str] = &[
    "cover", "covers", "scan", "scans", "artwork", "art", "booklet",
];
const EXCLUDED_WORDS: &[&str] = &[
    "back",
    "rear",
    "tray",
    "inlay",
    "inside",
    "booklet",
    "cd",
    "disc",
    "disk",
    "label",
    "matrix",
    "thumb",
    "thumbnail",
    "small",
    "spine",
    "obi",
    "credits",
    "albumartsmall",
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
        let embedded = command == "readpicture";
        let (path, allow_fallback) = {
            let state = self.state.lock().unwrap();
            let track = state
                .library
                .track_by_path(&args[0])?
                .ok_or(Error::MISSING_SONG)?;
            let allow_fallback = !embedded && single_album_folder(&state.library, &track)?;
            (self.music_dir.join(track.path), allow_fallback)
        };
        let root = self.music_dir.clone();
        let shown = path.clone();
        let read = tokio::task::spawn_blocking(move || {
            if embedded {
                read_picture(&path, offset, limit)
            } else {
                read_cover(&root, &path, allow_fallback, offset, limit).map(Some)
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

fn album_artist(track: &Track) -> Option<&str> {
    track.album_artist.as_deref().or(track.artist.as_deref())
}

fn single_album_folder(library: &Library, track: &Track) -> Result<bool> {
    let Some((dir, _)) = track.path.rsplit_once('/') else {
        return Ok(false);
    };
    let (_, tracks) = library.list_dir(dir)?;
    Ok(tracks.iter().all(|other| {
        other.id == track.id
            || (track.album.as_ref().is_some_and(|album| !album.is_empty())
                && other.album == track.album
                && album_artist(other) == album_artist(track))
    }))
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum CoverRank {
    Exact(usize),
    Named,
    Single,
}

fn cover_rank(name: &OsStr, allow_fallback: bool) -> Option<CoverRank> {
    if let Some(rank) = FILENAMES
        .iter()
        .position(|candidate| name.eq_ignore_ascii_case(candidate))
    {
        return Some(CoverRank::Exact(rank));
    }
    let path = Path::new(name);
    if !allow_fallback
        || name.as_encoded_bytes().starts_with(b".")
        || !["jpg", "jpeg", "png", "webp"].iter().any(|ext| {
            path.extension()
                .is_some_and(|e| e.eq_ignore_ascii_case(ext))
        })
    {
        return None;
    }
    let stem = path.file_stem()?.to_string_lossy().to_ascii_lowercase();
    let words = stem
        .split(|c: char| !c.is_alphanumeric())
        .filter(|word| !word.is_empty());
    let is_front = |word| matches!(word, "front" | "cover");
    // A final front/cover marker can follow an album title containing an excluded word,
    // but "back cover" is not the front.
    let mut last_words = words.clone().rev();
    let last = last_words.next();
    let previous = last_words.next();
    if last.is_some_and(is_front)
        && !(last == Some("cover") && previous.is_some_and(|word| EXCLUDED_WORDS.contains(&word)))
    {
        return Some(CoverRank::Named);
    }
    let mut named = false;
    for word in words {
        let marker = word.trim_end_matches(|c: char| c.is_ascii_digit());
        if EXCLUDED_WORDS.contains(&word) || matches!(marker, "cd" | "disc" | "disk") {
            return None;
        }
        named |= is_front(word);
    }
    Some(if named {
        CoverRank::Named
    } else {
        CoverRank::Single
    })
}

fn scan_covers(
    dir: &Path,
    allow_fallback: bool,
    mut subfolders: Option<&mut Vec<PathBuf>>,
) -> io::Result<Option<(CoverRank, OsString)>> {
    let mut best = None;
    let mut single_count = 0;
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let name = entry.file_name();
        if let Some(subfolders) = &mut subfolders
            && SUBFOLDERS.iter().any(|dir| name.eq_ignore_ascii_case(dir))
            && entry.file_type().is_ok_and(|kind| kind.is_dir())
        {
            subfolders.push(entry.path());
        }
        if let Some(rank) = cover_rank(&name, allow_fallback)
            && if matches!(rank, CoverRank::Exact(_)) {
                fs::metadata(entry.path()).is_ok_and(|metadata| metadata.is_file())
            } else {
                entry.file_type().is_ok_and(|kind| kind.is_file())
            }
        {
            single_count += usize::from(rank == CoverRank::Single);
            let candidate = (rank, name);
            if best.as_ref().is_none_or(|best| candidate < *best) {
                best = Some(candidate);
            }
        }
    }
    Ok(best.filter(|(rank, _)| *rank != CoverRank::Single || single_count == 1))
}

fn read_cover(
    root: &Path,
    path: &Path,
    allow_fallback: bool,
    offset: u64,
    limit: usize,
) -> Result<Chunk> {
    let root = root.canonicalize().map_err(io_error)?;
    let dir = path
        .parent()
        .ok_or(NO_ART)?
        .canonicalize()
        .map_err(io_error)?;
    let allow_fallback = allow_fallback && dir != root && dir.starts_with(&root);
    let mut subfolders = Vec::new();
    let local = scan_covers(
        &dir,
        allow_fallback,
        allow_fallback.then_some(&mut subfolders),
    )
    .map_err(io_error)?;
    let (exact, cover) = if let Some((rank, name)) = local {
        (matches!(rank, CoverRank::Exact(_)), dir.join(name))
    } else {
        let (_, name, folder) = subfolders
            .into_iter()
            .filter_map(|folder| {
                let (rank, name) = scan_covers(&folder, true, None).ok()??;
                Some((rank, name, folder))
            })
            .min()
            .ok_or(NO_ART)?;
        (false, folder.join(name))
    };
    if !exact && has_embedded_picture(path) {
        return Err(NO_ART);
    }
    let mut file = File::open(cover).map_err(io_error)?;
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

/// Whether an album folder already shows a cover, from a song or from the files read_cover finds.
pub(crate) fn has_cover(dir: &Path, songs: &[PathBuf]) -> io::Result<bool> {
    if songs.iter().any(|song| has_embedded_picture(song)) {
        return Ok(true);
    }
    let mut subfolders = Vec::new();
    if scan_covers(dir, true, Some(&mut subfolders))?.is_some() {
        return Ok(true);
    }
    Ok(subfolders
        .iter()
        .any(|folder| scan_covers(folder, true, None).is_ok_and(|cover| cover.is_some())))
}

/// Stages a downloaded JPEG or PNG in the album and returns its intended destination.
pub(crate) fn stage_cover(
    dir: &Path,
    image: &[u8],
) -> io::Result<(tempfile::NamedTempFile, PathBuf)> {
    let name = if image.starts_with(&[0xff, 0xd8, 0xff]) {
        "cover.jpg"
    } else if image.starts_with(b"\x89PNG\r\n\x1a\n") {
        "cover.png"
    } else {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "cover is not a JPEG or PNG image",
        ));
    };
    // NamedTempFile creates a random path with create_new and cleans up on drop.
    let mut temp = tempfile::Builder::new()
        .prefix(".cover-")
        .suffix(".tmp")
        .tempfile_in(dir)?;
    temp.write_all(image)?;
    // tempfile creates 0600, but the cover must be readable like any other file in the album.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        temp.as_file()
            .set_permissions(fs::Permissions::from_mode(0o644))?;
    }
    temp.as_file().sync_all()?;
    Ok((temp, dir.join(name)))
}

/// Publishes the staged cover only when the destination is free and the filesystem supports links.
pub(crate) fn save_cover(temp: tempfile::NamedTempFile, target: &Path) -> io::Result<bool> {
    let (file, path) = temp.into_parts();
    drop(file);
    match fs::hard_link(&path, target) {
        Ok(()) => Ok(true),
        Err(error)
            if matches!(
                error.kind(),
                io::ErrorKind::AlreadyExists | io::ErrorKind::Unsupported
            ) =>
        {
            Ok(false)
        }
        Err(error) => Err(error),
    }
}

struct EmbeddedProbe {
    modified: SystemTime,
    size: u64,
    checked: Instant,
    present: bool,
}

fn has_embedded_picture(path: &Path) -> bool {
    // MPD asks for each chunk separately. Avoid reparsing the song for each offset.
    static PROBES: LazyLock<Mutex<HashMap<PathBuf, EmbeddedProbe>>> = LazyLock::new(Mutex::default);
    let stamp = fs::metadata(path)
        .and_then(|metadata| Ok((metadata.modified()?, metadata.len())))
        .ok();
    if let Some((modified, size)) = stamp
        && let Some(probe) = PROBES.lock().unwrap().get(path)
        && (probe.modified, probe.size) == (modified, size)
        && probe.checked.elapsed() < Duration::from_secs(10)
    {
        return probe.present;
    }
    let picture = read_picture(path, 0, 0);
    let present = matches!(&picture, Ok(Some(chunk)) if chunk.size > 0);
    if let Some((modified, size)) = stamp
        && matches!(picture, Ok(_) | Err(Error(50, _)))
    {
        let mut probes = PROBES.lock().unwrap();
        if probes.len() >= 128 {
            probes.clear();
        }
        probes.insert(
            path.to_owned(),
            EmbeddedProbe {
                modified,
                size,
                checked: Instant::now(),
                present,
            },
        );
    }
    present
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

#[cfg(test)]
mod tests {
    use super::*;
    use lofty::{
        config::WriteOptions,
        picture::{MimeType, Picture},
        tag::{Accessor, Tag, TagExt, TagType},
    };

    const JPEG: &[u8] = b"\xff\xd8\xff\xe0 jpeg";

    #[test]
    fn save_cover_leaves_existing_temp_and_destination_files_untouched() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let old_temp = dir.path().join(".cover.jpg.tmp");
        fs::write(&old_temp, b"existing temp")?;
        let (temp, target) = stage_cover(dir.path(), JPEG)?;
        let staged = temp.path().to_owned();
        fs::write(&target, b"existing cover")?;
        assert!(!save_cover(temp, &target)?);
        assert_eq!(fs::read(old_temp)?, b"existing temp");
        assert_eq!(fs::read(target)?, b"existing cover");
        assert!(!staged.exists());
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn save_cover_leaves_temp_and_dangling_destination_symlinks_untouched() -> anyhow::Result<()> {
        use std::os::unix::fs::symlink;

        let dir = tempfile::tempdir()?;
        let song = dir.path().join("song.mp3");
        let old_temp = dir.path().join(".cover.jpg.tmp");
        fs::write(&song, b"music")?;
        symlink(&song, &old_temp)?;
        let (temp, target) = stage_cover(dir.path(), JPEG)?;
        let staged = temp.path().to_owned();
        let missing = dir.path().join("missing.jpg");
        symlink(&missing, &target)?;
        assert!(!save_cover(temp, &target)?);
        assert_eq!(fs::read_link(old_temp)?, song);
        assert_eq!(fs::read(song)?, b"music");
        assert_eq!(fs::read_link(target)?, missing);
        assert!(!missing.exists());
        assert!(!staged.exists());
        Ok(())
    }

    fn write_song(path: &Path, album: &str, artist: &str, embedded: bool) -> anyhow::Result<()> {
        fs::write(
            path,
            b"RIFF\x26\0\0\0WAVEfmt \x10\0\0\0\x01\0\x01\0\x40\x1f\0\0\x80\x3e\0\0\x02\0\x10\0data\x02\0\0\0\0\0",
        )?;
        let mut tag = Tag::new(TagType::Id3v2);
        tag.set_album(album.into());
        tag.set_artist(artist.into());
        if embedded {
            tag.push_picture(
                Picture::unchecked(b"embedded cover".to_vec())
                    .pic_type(PictureType::CoverFront)
                    .mime_type(MimeType::Jpeg)
                    .build(),
            );
        }
        tag.save_to_path(path, WriteOptions::default())?;
        Ok(())
    }

    #[test]
    fn local_cover_lookup() -> anyhow::Result<()> {
        let jannacci = "Enzo Jannacci - 30 Anni senza andare fuori tempo";
        let front = format!("{jannacci} - Front.jpg");
        let back = format!("{jannacci} - Back.jpg");
        let matches: &[&[&str]] = &[
            &["Dire Straits - Brothers In Arms.jpg"],
            &["00 - Going Out In Style (Front).jpg", "Other.jpg"],
            &[&front, &back, "Credits.jpg"],
            &[
                "SCANS/Stand Up (MFSL)-front.jpg",
                "SCANS/Stand Up (MFSL)-rear.jpg",
                "SCANS/Stand Up (MFSL)-tray.jpg",
            ],
            &["front+.jpg", "Other.jpg"],
            &["BOSTON 3.jpg"],
            &["Back in Black - Front.jpg", "Back in Black - Back.jpg"],
            &["Boston - CD - front.jpg", "Boston - CD - rear.jpg"],
            &["Discovery.JPG", "Booklet - front & back.jpg"],
            &["Background.jpg"],
            &[
                "AlbumArt_{GUID}_Large.JPEG",
                "AlbumArt_{GUID}_Small.jpg",
                "AlbumArtSmall.jpg",
            ],
            &[
                "My cover versions.webp",
                "A back cover sheet.jpg",
                "Unmarked.jpg",
            ],
            &["cover/Front.PNG", "One.jpg", "Two.jpg"],
            &["scans/cover.jpg", "art/cover.png"],
            &["Single.jpg", "scans/cover.jpg"],
        ];
        let misses: &[&[&str]] = &[
            &["../cover.jpg", "scans/nested/cover.jpg", "other/cover.jpg"],
            &["One.jpg", "Two.jpg"],
            &[".front.jpg", ".hidden.png", "front.gif", "front.jpg/child"],
        ];
        let exclusions = [
            "back",
            "rear",
            "tray",
            "inlay",
            "inside",
            "booklet",
            "cd",
            "disc",
            "disk",
            "label",
            "matrix",
            "thumb",
            "thumbnail",
            "small",
            "spine",
            "obi",
            "credits",
            "cd1",
            "DISC02",
            "disk3",
            "AlbumArtSmall",
            "AlbumArt_{GUID}_Small",
            "Album - back cover",
            "CD cover",
        ];
        let exact = [
            "COVER.JPG",
            "cover.jpeg",
            "cover.png",
            "cover.webp",
            "folder.jpg",
            "folder.jpeg",
            "folder.png",
            "front.jpg",
            "front.jpeg",
            "front.png",
        ];
        let check = |files: &[&str], expected: Option<&str>| -> anyhow::Result<()> {
            let temp = tempfile::tempdir()?;
            let album = temp.path().join("album");
            fs::create_dir(&album)?;
            let song = album.join("song.wav");
            write_song(&song, "Album", "Artist", false)?;
            for name in files {
                let path = album.join(name);
                fs::create_dir_all(path.parent().unwrap())?;
                fs::write(path, name)?;
            }
            match expected {
                Some(name) => {
                    let mut received = Vec::new();
                    while received.len() < name.len() {
                        let chunk =
                            read_cover(temp.path(), &song, true, received.len() as u64, 3).unwrap();
                        assert_eq!(chunk.size, name.len() as u64, "{files:?}");
                        assert!(!chunk.bytes.is_empty(), "{files:?}");
                        received.extend(chunk.bytes);
                    }
                    assert_eq!(received, name.as_bytes(), "{files:?}");
                }
                None => assert!(
                    matches!(
                        read_cover(temp.path(), &song, true, 0, 64),
                        Err(Error(50, "No file exists"))
                    ),
                    "{files:?}"
                ),
            }
            Ok(())
        };
        for files in matches {
            check(files, files.first().copied())?;
        }
        for files in misses {
            check(files, None)?;
        }
        for stem in exclusions {
            check(&[&format!("{stem}.jpg")], None)?;
        }
        for (index, &name) in exact.iter().enumerate() {
            let mut files = vec!["A - front.webp", "scans/cover.jpg"];
            files.extend(exact[index..].iter().rev().copied());
            check(&files, Some(name))?;
        }
        check(&["Z - Front.jpg", "A - Front.jpg"], Some("A - Front.jpg"))?;
        check(&["A - Front.jpg", "Z - Front.jpg"], Some("A - Front.jpg"))?;
        Ok(())
    }

    #[test]
    fn local_cover_album_and_embedded_priority() -> anyhow::Result<()> {
        let temp = tempfile::tempdir()?;
        let root = temp.path().join("music");
        let album = root.join("album");
        fs::create_dir_all(album.join("scans"))?;
        let song = album.join("song.wav");
        let second = album.join("second.wav");
        let root_song = root.join("song.wav");
        write_song(&song, "Album", "Artist", true)?;
        write_song(&second, "Album", "Artist", false)?;
        write_song(&root_song, "Album", "Artist", false)?;
        let mut library = Library::open(&temp.path().join("library.db"), &root)?;
        library.update()?;
        let track = library.track_by_path("album/song.wav")?.unwrap();
        assert!(single_album_folder(&library, &track).unwrap());
        assert!(
            !single_album_folder(&library, &library.track_by_path("song.wav")?.unwrap()).unwrap()
        );

        assert_eq!(
            read_picture(&song, 0, 64).unwrap().unwrap().bytes,
            b"embedded cover"
        );
        for name in ["Album.jpg", "Album - front.jpg", "scans/cover.jpg"] {
            let cover = album.join(name);
            fs::write(&cover, b"local art")?;
            for offset in [0, 3] {
                assert!(matches!(
                    read_cover(&root, &song, true, offset, 3),
                    Err(Error(50, _))
                ));
            }
            fs::remove_file(cover)?;
        }
        fs::write(album.join("cover.jpeg"), b"exact")?;
        assert_eq!(
            read_cover(&root, &song, true, 0, 64).unwrap().bytes,
            b"exact"
        );
        fs::remove_file(album.join("cover.jpeg"))?;

        write_song(&second, "Album", "Different artist", false)?;
        library.rescan()?;
        let allow_fallback = single_album_folder(&library, &track).unwrap();
        assert!(!allow_fallback);
        fs::write(album.join("Album.jpg"), b"mixed")?;
        assert!(matches!(
            read_cover(&root, &second, allow_fallback, 0, 64),
            Err(Error(50, _))
        ));
        fs::write(album.join("cover.jpg"), b"exact")?;
        assert_eq!(
            read_cover(&root, &second, allow_fallback, 0, 64)
                .unwrap()
                .bytes,
            b"exact"
        );
        fs::write(root.join("Album - front.jpg"), b"root")?;
        assert!(matches!(
            read_cover(&root, &root_song, true, 0, 64),
            Err(Error(50, _))
        ));
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn local_cover_follows_symlinks_only_for_exact_names() -> anyhow::Result<()> {
        use std::os::unix::fs::symlink;

        let temp = tempfile::tempdir()?;
        let root = temp.path().join("music");
        let album = root.join("album");
        let outside = temp.path().join("outside");
        fs::create_dir_all(&album)?;
        fs::create_dir(&outside)?;
        fs::write(outside.join("cover.jpg"), b"outside")?;
        symlink(&outside, album.join("scans"))?;
        symlink(outside.join("cover.jpg"), album.join("Album - front.jpg"))?;
        assert!(matches!(
            read_cover(&root, &album.join("song.wav"), true, 0, 64),
            Err(Error(50, _))
        ));
        assert_eq!(
            read_cover(&root, &album.join("scans/song.wav"), true, 0, 64)
                .unwrap()
                .bytes,
            b"outside"
        );
        symlink(outside.join("cover.jpg"), album.join("cover.jpg"))?;
        assert_eq!(
            read_cover(&root, &album.join("song.wav"), true, 0, 64)
                .unwrap()
                .bytes,
            b"outside"
        );
        fs::remove_file(album.join("cover.jpg"))?;

        let song = album.join("song.wav");
        write_song(&song, "Album", "Artist", false)?;
        fs::create_dir(album.join("artwork"))?;
        fs::write(album.join("artwork/Front.webp"), b"inside")?;
        assert_eq!(
            read_cover(&root, &song, true, 0, 64).unwrap().bytes,
            b"inside"
        );
        Ok(())
    }
}
