use std::{
    fmt::Write as _,
    fs::{self, File, Metadata},
    io::{self, Read, Write as _},
    path::{Path, PathBuf},
    sync::Mutex,
    time::UNIX_EPOCH,
};

use mcat_core::{Library, Track};
use tempfile::Builder;
use tokio::sync::broadcast;

use super::{Error, Result, Server, number, song, tracks_under, utc_timestamp};
use crate::player::parse_range;

const MISSING: Error = Error(50, "No such playlist");
const EXISTS: Error = Error(56, "Playlist already exists");

pub(super) struct Store {
    dir: PathBuf,
    pub(super) access: Mutex<()>,
}

impl Store {
    pub(super) fn new(dir: PathBuf) -> io::Result<Self> {
        fs::create_dir_all(&dir)?;
        Ok(Self {
            dir,
            access: Mutex::new(()),
        })
    }

    fn path(&self, name: &str) -> Result<PathBuf> {
        if !valid_name(name) {
            return Err(Error::arg("invalid playlist name"));
        }
        Ok(self.dir.join(format!("{name}.m3u")))
    }

    fn list(&self) -> Result<String> {
        let mut playlists = Vec::new();
        for entry in fs::read_dir(&self.dir).map_err(io_error)? {
            let entry = entry.map_err(io_error)?;
            let filename = entry.file_name();
            let Some(name) = filename.to_str().and_then(|s| s.strip_suffix(".m3u")) else {
                continue;
            };
            if !valid_name(name) || !entry.file_type().map_err(io_error)?.is_file() {
                continue;
            }
            let modified = entry
                .metadata()
                .and_then(|m| m.modified())
                .map_err(io_error)?;
            let secs = match modified.duration_since(UNIX_EPOCH) {
                Ok(duration) => duration.as_secs() as i64,
                Err(error) => {
                    let duration = error.duration();
                    -(duration.as_secs() as i64) - i64::from(duration.subsec_nanos() != 0)
                }
            };
            playlists.push((name.to_owned(), secs));
        }
        playlists.sort_unstable();
        let mut out = String::new();
        for (name, modified) in playlists {
            let _ = writeln!(
                out,
                "playlist: {name}\nLast-Modified: {}",
                utc_timestamp(modified)
            );
        }
        Ok(out)
    }

    fn write(&self, path: &Path, entries: &[String], create: bool) -> Result<()> {
        self.write_atomic(path, create, None, |file| {
            for entry in entries {
                writeln!(file, "{entry}")?;
            }
            Ok(())
        })
    }

    fn write_atomic(
        &self,
        path: &Path,
        create: bool,
        expected: Option<&Metadata>,
        write: impl FnOnce(&mut File) -> io::Result<()>,
    ) -> Result<()> {
        let permissions = if create {
            None
        } else {
            match fs::symlink_metadata(path) {
                Ok(metadata) if metadata.is_file() => Some(metadata.permissions()),
                Ok(_) => None,
                Err(error) if error.kind() == io::ErrorKind::NotFound => None,
                Err(error) => return Err(io_error(error)),
            }
        };
        let mut builder = Builder::new();
        builder.prefix(".playlist-");
        #[cfg(unix)]
        if permissions.is_none() {
            use std::os::unix::fs::PermissionsExt;
            builder.permissions(fs::Permissions::from_mode(0o666));
        }
        let mut temp = builder.tempfile_in(&self.dir).map_err(io_error)?;
        write(temp.as_file_mut()).map_err(io_error)?;
        if let Some(permissions) = permissions {
            temp.as_file()
                .set_permissions(permissions)
                .map_err(io_error)?;
        }
        let result = if create {
            temp.persist_noclobber(path)
        } else {
            if let Some(before) = expected {
                let after = fs::symlink_metadata(path).map_err(io_error)?;
                if !after.is_file()
                    || before.len() != after.len()
                    || before.modified().map_err(io_error)? != after.modified().map_err(io_error)?
                {
                    return Err(Error(52, "playlist changed during rewrite"));
                }
            }
            temp.persist(path)
        };
        result.map_err(|error| io_error(error.error))?;
        Ok(())
    }

    pub(super) fn replace_path(
        &self,
        music_dir: &Path,
        copy: &str,
        kept: &str,
        events: &broadcast::Sender<&'static str>,
    ) -> Result<()> {
        let mut changed = false;
        let result = (|| {
            for entry in fs::read_dir(&self.dir).map_err(io_error)? {
                let entry = entry.map_err(io_error)?;
                let filename = entry.file_name();
                if !filename
                    .to_str()
                    .and_then(|name| name.strip_suffix(".m3u"))
                    .is_some_and(valid_name)
                    || !entry.file_type().map_err(io_error)?.is_file()
                {
                    continue;
                }
                let path = entry.path();
                let Some((contents, before)) = read_contents(&path)? else {
                    continue;
                };
                let mut replaced = String::new();
                for line in contents.split_inclusive('\n') {
                    let value = line.lines().next().unwrap_or_default();
                    if playlist_entry(value, music_dir).as_deref() == Some(copy) {
                        if kept.contains(['\n', '\r']) {
                            return Err(Error::arg("invalid playlist entry"));
                        }
                        if Path::new(value).is_absolute() || kept.starts_with('#') {
                            let absolute = music_dir.join(kept);
                            let absolute = absolute
                                .to_str()
                                .ok_or(Error::arg("invalid playlist entry"))?;
                            replaced.push_str(absolute);
                        } else {
                            replaced.push_str(kept);
                        }
                        replaced.push_str(&line[value.len()..]);
                    } else {
                        replaced.push_str(line);
                    }
                }
                if replaced != contents {
                    self.write_atomic(&path, false, Some(&before), |file| {
                        file.write_all(replaced.as_bytes())
                    })?;
                    changed = true;
                }
            }
            Ok(())
        })();
        if changed {
            let _ = events.send("stored_playlist");
        }
        result
    }
}

impl Server {
    pub(super) fn playlist(&self, command: &str, args: &[String]) -> Result<String> {
        let store = &self.playlists;
        let _access = store.access.lock().unwrap();
        if command == "listplaylists" {
            return store.list();
        }

        let path = store.path(&args[0])?;
        match command {
            "listplaylist" | "listplaylistinfo" | "load" => {
                let entries = read(&path, &self.music_dir)?.ok_or(MISSING)?;
                let entries = if let Some(arg) = args.get(1) {
                    let range = parse_range(arg, usize::MAX)?;
                    &entries[range.start.min(entries.len())..range.end.min(entries.len())]
                } else {
                    entries.as_slice()
                };
                if command == "listplaylist" {
                    let mut out = String::new();
                    for entry in entries {
                        let _ = writeln!(out, "file: {entry}");
                    }
                    return Ok(out);
                }
                if command == "listplaylistinfo" {
                    let state = self.state.lock().unwrap();
                    let mut out = String::new();
                    for track in resolve(&state.library, entries)? {
                        song(&mut out, &track);
                    }
                    return Ok(out);
                }

                let _transition = self.transitions.lock().unwrap();
                let mut state = self.state.lock().unwrap();
                let tracks = resolve(&state.library, entries)?;
                let _callback = self.sync_output(&mut state);
                let pos = args
                    .get(2)
                    .map(|arg| state.player.insertion_position(arg))
                    .transpose()?;
                let empty = tracks.is_empty();
                state.player.add(tracks, pos, &self.events)?;
                if empty {
                    let _ = self.events.send("playlist");
                }
                return Ok(String::new());
            }
            "save" => {
                let mode = args.get(1).map_or("create", String::as_str);
                let mut entries = match mode {
                    "create" => Vec::new(),
                    "append" => read(&path, &self.music_dir)?.ok_or(MISSING)?,
                    "replace" => {
                        require_file(&path)?;
                        Vec::new()
                    }
                    _ => return Err(Error::arg("invalid save mode")),
                };
                entries.extend(
                    self.state
                        .lock()
                        .unwrap()
                        .player
                        .queue_paths()
                        .map(str::to_owned),
                );
                store.write(&path, &entries, mode == "create")?;
            }
            "rm" => {
                require_file(&path)?;
                fs::remove_file(&path).map_err(io_error)?;
            }
            "rename" => {
                let target = store.path(&args[1])?;
                require_file(&path)?;
                rename(&path, &target)?;
            }
            "playlistadd" => {
                let uri = &args[1];
                let tracks = {
                    let state = self.state.lock().unwrap();
                    match state.library.track_by_path(uri)? {
                        Some(track) => vec![track],
                        None => tracks_under(&state.library, uri)?,
                    }
                };
                let existing = read(&path, &self.music_dir)?;
                let create = existing.is_none();
                let mut entries = existing.unwrap_or_default();
                let pos = args
                    .get(2)
                    .map(|arg| number(arg))
                    .transpose()?
                    .unwrap_or(entries.len());
                if pos > entries.len() {
                    return Err(Error::arg("Bad position"));
                }
                entries.splice(pos..pos, tracks.into_iter().map(|track| track.path));
                store.write(&path, &entries, create)?;
            }
            "playlistclear" => {
                require_file(&path)?;
                store.write(&path, &[], false)?;
            }
            "playlistdelete" | "playlistmove" => {
                let mut entries = read(&path, &self.music_dir)?.ok_or(MISSING)?;
                let range = parse_range(&args[1], usize::MAX)?;
                if command == "playlistdelete" {
                    if range.start >= entries.len() {
                        return Err(Error::arg("Bad range"));
                    }
                    entries.drain(range.start..range.end.min(entries.len()));
                } else {
                    if range.end == usize::MAX {
                        return Err(Error::arg("Open-ended range not supported"));
                    }
                    let dest: usize = number(&args[2])?;
                    if range.end > entries.len() || dest > entries.len() - range.len() {
                        return Err(Error::arg("Bad range"));
                    }
                    if range.is_empty() || range.start == dest {
                        return Ok(String::new());
                    }
                    let moved: Vec<_> = entries.drain(range).collect();
                    entries.splice(dest..dest, moved);
                }
                store.write(&path, &entries, false)?;
            }
            _ => unreachable!(),
        }

        let _ = self.events.send("stored_playlist");
        Ok(String::new())
    }
}

fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && !name.starts_with('.')
        && !name.contains(['/', '\\', '\n', '\r', '\0'])
        && !(cfg!(windows) && name.contains(':'))
}

fn parse(contents: &str, music_dir: &Path) -> Vec<String> {
    contents
        .lines()
        .filter_map(|line| playlist_entry(line, music_dir))
        .map(std::borrow::Cow::into_owned)
        .collect()
}

fn playlist_entry<'a>(line: &'a str, music_dir: &Path) -> Option<std::borrow::Cow<'a, str>> {
    if line.trim().is_empty() || line.starts_with('#') {
        return None;
    }
    let path = Path::new(line);
    if path.is_absolute()
        && let Ok(relative) = path.strip_prefix(music_dir)
        && let Some(relative) = relative.to_str()
    {
        return Some(relative.replace(std::path::MAIN_SEPARATOR, "/").into());
    }
    Some(line.into())
}

fn require_file(path: &Path) -> Result<()> {
    if !fs::symlink_metadata(path).map_err(io_error)?.is_file() {
        return Err(MISSING);
    }
    Ok(())
}

fn read(path: &Path, music_dir: &Path) -> Result<Option<Vec<String>>> {
    Ok(read_contents(path)?.map(|(contents, _)| parse(&contents, music_dir)))
}

fn read_contents(path: &Path) -> Result<Option<(String, Metadata)>> {
    match require_file(path) {
        Ok(()) => {}
        Err(Error(50, _)) => return Ok(None),
        Err(error) => return Err(error),
    }
    let mut file = match open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(io_error(error)),
    };
    let metadata = file.metadata().map_err(io_error)?;
    if !metadata.is_file() {
        return Ok(None);
    }
    let mut contents = String::new();
    file.read_to_string(&mut contents).map_err(io_error)?;
    Ok(Some((contents, metadata)))
}

#[cfg(unix)]
fn open(path: &Path) -> io::Result<File> {
    use rustix::fs::{Mode, OFlags, open};
    // A symlink or FIFO can replace a playlist between checking and opening it.
    Ok(open(
        path,
        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK,
        Mode::empty(),
    )?
    .into())
}

#[cfg(not(unix))]
fn open(path: &Path) -> io::Result<File> {
    File::open(path)
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn rename(path: &Path, target: &Path) -> Result<()> {
    use rustix::fs::{CWD, RenameFlags, renameat_with};
    if path == target {
        return Err(EXISTS);
    }
    renameat_with(CWD, path, CWD, target, RenameFlags::NOREPLACE)
        .map_err(|error| io_error(error.into()))
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn rename(path: &Path, target: &Path) -> Result<()> {
    match fs::symlink_metadata(target) {
        Ok(_) => return Err(EXISTS),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(io_error(error)),
    }
    fs::rename(path, target).map_err(io_error)
}

fn resolve(library: &Library, entries: &[String]) -> Result<Vec<Track>> {
    let mut tracks = Vec::new();
    for uri in entries {
        if let Some(track) = library.track_by_path(uri)? {
            tracks.push(track);
        }
    }
    Ok(tracks)
}

fn io_error(error: io::Error) -> Error {
    match error.kind() {
        io::ErrorKind::NotFound => MISSING,
        io::ErrorKind::AlreadyExists => EXISTS,
        _ => {
            tracing::error!(%error, "stored playlist operation failed");
            Error(52, "playlist operation failed")
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_mpd_m3u() {
        let root = if cfg!(windows) { "C:/music" } else { "/music" };
        let text = format!(
            "#EXTM3U\r\n\r\n   \n# comment\n{root}/album/café.wav\nrelative.wav\n/music-other/unknown.wav\n"
        );
        assert_eq!(
            parse(&text, Path::new(root)),
            ["album/café.wav", "relative.wav", "/music-other/unknown.wav"]
        );
    }

    #[test]
    fn rejects_unsafe_playlist_names() {
        for name in [
            "",
            ".",
            "..",
            ".hidden",
            "../outside",
            "/absolute",
            "sub/file",
            "sub\\file",
            "a\nb",
            "a\rb",
            "a\0b",
        ] {
            assert!(!valid_name(name), "{name:?}");
        }
        assert!(valid_name("Dani J"));
        assert!(valid_name("café.m3u"));
    }
}
