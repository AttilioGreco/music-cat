use std::{
    borrow::Cow,
    collections::{HashMap, HashSet},
    fs::{self, Metadata},
    io::{self, Write as _},
    path::{Component, Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{SystemTime, UNIX_EPOCH},
};

use mcat_core::{
    Library, Track,
    dupes::file_metadata,
    editions::{self, Group, Song, counterparts},
};

use super::{
    Error, Result, Server,
    dupes::{
        TrashReport, VerifiedFile, companion_tree, identical_files, move_to_trash, real_dir,
        trash_path,
    },
    number,
};
use crate::local::verify_audio;

pub(super) const TRASH_USAGE: &str = "expected scan, group, keep, and at least one seen edition";

#[derive(Default)]
pub(super) struct Search {
    id: u64,
    state: State,
    snapshot: Option<Arc<Snapshot>>,
    removed: HashSet<String>,
    report: Option<TrashReport>,
}

#[derive(Default)]
enum State {
    #[default]
    Idle,
    Scanning(Arc<AtomicBool>),
    Trashing {
        done: usize,
        total: usize,
        cancelled: bool,
    },
    Done,
    Failed,
    Cancelled,
}

struct Snapshot {
    root: PathBuf,
    groups: Vec<MatchedGroup>,
    files: HashMap<String, (Track, Metadata)>,
}

struct MatchedGroup {
    group: Group,
    matches: Vec<Vec<Vec<Option<usize>>>>,
}

impl Snapshot {
    fn new(root: PathBuf, tracks: Vec<Track>, progress: &AtomicBool) -> Option<Self> {
        let mut files = HashMap::new();
        let mut sized = Vec::new();
        for track in tracks {
            if progress.load(Ordering::Relaxed) {
                return None;
            }
            if let Some(metadata) = library_file_metadata(&root, &track)
                && metadata.len() > 0
            {
                sized.push((track.clone(), metadata.len()));
                files.insert(track.path.clone(), (track, metadata));
            }
        }

        let mut groups = Vec::new();
        let mut grouped = HashSet::new();
        for group in editions::find(&sized) {
            let mut matches = Vec::new();
            for (index, kept) in group.editions.iter().enumerate() {
                let mut row = Vec::new();
                for (other_index, other) in group.editions.iter().enumerate() {
                    if progress.load(Ordering::Relaxed) {
                        return None;
                    }
                    row.push(if index == other_index {
                        Vec::new()
                    } else {
                        counterparts(kept, other)
                    });
                }
                matches.push(row);
                grouped.extend(kept.songs.iter().map(|song| song.path.clone()));
            }
            groups.push(MatchedGroup { group, matches });
        }
        files.retain(|path, _| grouped.contains(path));
        Some(Self {
            root,
            groups,
            files,
        })
    }

    fn verify_kept<'a>(
        &self,
        song: &'a Song,
    ) -> std::result::Result<VerifiedFile<'a>, &'static str> {
        let (_, metadata) = &self.files[&song.path];
        let file = VerifiedFile::from_metadata(&self.root, &song.path, metadata)
            .ok_or("kept file changed or unavailable")?;
        let decoded = verify_audio(&file.path, song.duration);
        if !file.unchanged() {
            return Err("kept file changed or unavailable");
        }
        decoded.map_err(|_| "kept file does not play to the end")?;
        Ok(file)
    }
}

impl MatchedGroup {
    fn kept_song(
        &self,
        keep: usize,
        edition: usize,
        song: usize,
        removed: &HashSet<String>,
    ) -> Option<&Song> {
        let kept = &self.group.editions[keep].songs[self.matches[keep][edition][song]?];
        (!removed.contains(&kept.path)).then_some(kept)
    }

    fn savings(&self, keep: usize, removed: &HashSet<String>) -> (u64, usize) {
        let (mut frees, mut stays) = (0_u64, 0);
        for (edition, other) in self.group.editions.iter().enumerate() {
            if edition == keep {
                continue;
            }
            for (index, song) in other.songs.iter().enumerate() {
                if removed.contains(&song.path) {
                    continue;
                }
                if self.kept_song(keep, edition, index, removed).is_some() {
                    frees = frees.saturating_add(song.size);
                } else {
                    stays += 1;
                }
            }
        }
        (frees, stays)
    }

    /// Editions whose every song has a byte-identical twin in an earlier edition; the identical
    /// copies tab already handles them, so they count as one edition here.
    fn identical_copies(
        &self,
        removed: &HashSet<String>,
        ids: &HashMap<&str, (usize, usize)>,
    ) -> Vec<usize> {
        let mut seen: Vec<Option<Vec<(usize, usize)>>> = Vec::new();
        let mut copies = Vec::new();
        for (index, edition) in self.group.editions.iter().enumerate() {
            let key = edition
                .songs
                .iter()
                .filter(|song| !removed.contains(&song.path))
                .map(|song| ids.get(song.path.as_str()).copied())
                .collect::<Option<Vec<_>>>()
                .map(|mut key| {
                    key.sort_unstable();
                    key
                });
            if key.is_some() && seen.contains(&key) {
                copies.push(index);
            }
            seen.push(key);
        }
        copies
    }

    fn visible(&self, removed: &HashSet<String>) -> bool {
        (0..self.group.editions.len()).any(|keep| self.savings(keep, removed).0 > 0)
    }
}

impl Search {
    pub(super) fn busy(&self) -> Result<()> {
        match self.state {
            State::Scanning(_) => Err(Error(56, "edition search already running")),
            _ => self.trash_busy(),
        }
    }

    pub(super) fn trash_busy(&self) -> Result<()> {
        match self.state {
            State::Trashing { .. } => Err(Error(56, "edition trash already running")),
            _ => Ok(()),
        }
    }

    fn selection(
        &self,
        scan: u64,
        index: usize,
        keep: usize,
    ) -> Result<(&Arc<Snapshot>, &MatchedGroup)> {
        let snapshot = self
            .snapshot
            .as_ref()
            .filter(|_| self.id == scan && matches!(self.state, State::Done | State::Cancelled))
            .ok_or(Error(50, "no such finished edition search"))?;
        let group = snapshot
            .groups
            .get(index)
            .filter(|group| group.visible(&self.removed))
            .ok_or(Error(50, "no such edition group"))?;
        group
            .group
            .editions
            .get(keep)
            .filter(|edition| {
                edition
                    .songs
                    .iter()
                    .any(|song| !self.removed.contains(&song.path))
            })
            .ok_or(Error::arg("no such edition"))?;
        Ok((snapshot, group))
    }
}

fn selection_args(args: &[String]) -> Result<(u64, usize, usize)> {
    Ok((number(&args[0])?, number(&args[1])?, number(&args[2])?))
}

pub(super) fn tag(value: &str) -> String {
    value
        .chars()
        .map(|ch| if ch.is_control() { ' ' } else { ch })
        .collect()
}

impl Server {
    pub(super) fn start_editions(self: &Arc<Self>) -> Result<()> {
        let progress = Arc::new(AtomicBool::default());
        let id = {
            let dupes = self.dupes.lock().unwrap();
            let mut search = self.editions.lock().unwrap();
            search.busy()?;
            if let Some(dupes) = dupes.as_ref() {
                dupes.busy()?;
            }
            let now = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos() as u64;
            let id = now.max(search.id + 1);
            *search = Search {
                id,
                state: State::Scanning(Arc::clone(&progress)),
                ..Search::default()
            };
            let _ = self.dupes_events.send(());
            id
        };
        let worker = Arc::clone(self);
        let worker_progress = Arc::clone(&progress);
        let task = tokio::task::spawn_blocking(move || worker.find_editions(&worker_progress));
        let server = Arc::clone(self);
        tokio::spawn(async move {
            let result = task.await;
            let mut search = server.editions.lock().unwrap();
            search.state = match result {
                Ok(Ok(Some(snapshot))) if !progress.load(Ordering::Relaxed) => {
                    search.snapshot = Some(Arc::new(snapshot));
                    State::Done
                }
                Ok(Ok(_)) => State::Cancelled,
                Ok(Err(error)) => {
                    tracing::error!(scan = id, %error, "Edition search failed");
                    State::Failed
                }
                Err(error) => {
                    tracing::error!(scan = id, %error, "Edition search worker failed");
                    State::Failed
                }
            };
            let _ = server.dupes_events.send(());
        });
        Ok(())
    }

    fn find_editions(&self, progress: &AtomicBool) -> anyhow::Result<Option<Snapshot>> {
        let root = self.music_dir.canonicalize()?;
        let library = Library::open(&self.db_path, &self.music_dir)?;
        Ok(Snapshot::new(root, library.tracks_under("")?, progress))
    }

    pub(super) fn cancel_editions(&self) {
        match &mut self.editions.lock().unwrap().state {
            State::Scanning(progress) => progress.store(true, Ordering::Relaxed),
            State::Trashing { cancelled, .. } => *cancelled = true,
            _ => {}
        }
    }

    pub(super) fn list_editions(&self, out: &mut Vec<u8>) {
        let dupes = self.dupes.lock().unwrap();
        let search = self.editions.lock().unwrap();
        let state = match search.state {
            State::Idle => {
                let _ = writeln!(out, "state: idle");
                return;
            }
            State::Scanning(_) => "scanning",
            State::Trashing { .. } => "trashing",
            State::Done => "done",
            State::Failed => "failed",
            State::Cancelled => "cancelled",
        };
        let root = self.music_dir.canonicalize().ok();
        let ids = dupes
            .as_ref()
            .zip(root)
            .and_then(|(dupes, root)| dupes.identical_ids(&root));
        let _ = writeln!(out, "scan: {}", search.id);
        if ids.is_none() {
            let _ = writeln!(out, "identical_unknown: 1");
        }
        let _ = writeln!(out, "state: {state}");
        // Groups are listed while files move too, so clients keep drawing them.
        if let State::Trashing { done, total, .. } = search.state {
            let _ = write!(out, "done: {done}\ntotal: {total}\n");
        }
        if let Some(report) = &search.report {
            report.write_to(out);
        }
        let Some(snapshot) = &search.snapshot else {
            return;
        };
        for (index, group) in snapshot.groups.iter().enumerate() {
            // Treating the duplicate editions' songs as gone keeps savings and visibility honest.
            let copies = ids
                .as_ref()
                .map(|ids| group.identical_copies(&search.removed, ids))
                .unwrap_or_default();
            let removed = if copies.is_empty() {
                Cow::Borrowed(&search.removed)
            } else {
                let mut removed = search.removed.clone();
                for &copy in &copies {
                    removed.extend(
                        group.group.editions[copy]
                            .songs
                            .iter()
                            .map(|song| song.path.clone()),
                    );
                }
                Cow::Owned(removed)
            };
            if !group.visible(&removed) {
                continue;
            }
            let _ = write!(
                out,
                "group: {index}\nartist: {}\ntitle: {}\n",
                tag(&group.group.artist),
                tag(&group.group.title)
            );
            for (keep, edition) in group.group.editions.iter().enumerate() {
                let (mut songs, mut bytes, mut duration) = (0, 0_u64, 0_u128);
                let mut folders = HashSet::new();
                for song in &edition.songs {
                    if !removed.contains(&song.path) {
                        songs += 1;
                        bytes = bytes.saturating_add(song.size);
                        duration = duration.saturating_add(song.duration.as_nanos());
                        folders.insert(Path::new(&song.path).parent().unwrap());
                    }
                }
                if songs == 0 {
                    continue;
                }
                let bitrate = (u128::from(bytes) * 8_000_000)
                    .checked_div(duration)
                    .unwrap_or(0);
                let _ = write!(
                    out,
                    "edition: {keep}\nalbum: {}\nsongs: {songs}\nbytes: {bytes}\nlossless: {}\nbitrate: {}\n",
                    tag(&edition.title),
                    u8::from(edition.lossless),
                    bitrate.min(u128::from(u64::MAX))
                );
                for folder in &edition.folders {
                    if folders.contains(Path::new(folder)) {
                        let _ = writeln!(out, "folder: {folder}");
                    }
                }
                let (frees, stays) = group.savings(keep, &removed);
                let _ = write!(out, "frees: {frees}\nstays: {stays}\n");
            }
        }
    }

    pub(super) fn list_edition_songs(&self, args: &[String], out: &mut Vec<u8>) -> Result<()> {
        let (scan, index, keep) = selection_args(args)?;
        let search = self.editions.lock().unwrap();
        let (_, group) = search.selection(scan, index, keep)?;
        for (edition, other) in group.group.editions.iter().enumerate() {
            for (index, song) in other.songs.iter().enumerate() {
                if search.removed.contains(&song.path) {
                    continue;
                }
                let _ = write!(
                    out,
                    "edition: {edition}\nsong: {}\ntitle: {}\ntime: {}\n",
                    song.path,
                    tag(&song.title),
                    song.duration.as_secs()
                );
                if edition != keep
                    && let Some(kept) = group.kept_song(keep, edition, index, &search.removed)
                {
                    let _ = writeln!(out, "kept: {}", kept.path);
                }
            }
        }
        Ok(())
    }

    pub(super) fn trash_editions(self: &Arc<Self>, args: &[String]) -> Result<()> {
        self.start_edition_trash(args, trash_path)
    }

    fn start_edition_trash(
        self: &Arc<Self>,
        args: &[String],
        trash: impl Fn(&Path) -> io::Result<()> + Send + 'static,
    ) -> Result<()> {
        if args.len() < 4 {
            return Err(Error::arg(TRASH_USAGE));
        }
        let (scan, index, keep) = selection_args(args)?;
        let (snapshot, removed, seen) = {
            let dupes = self.dupes.lock().unwrap();
            let mut search = self.editions.lock().unwrap();
            self.tag_change_busy()?;
            search.busy()?;
            if let Some(dupes) = dupes.as_ref() {
                dupes.busy()?;
            }
            let (snapshot, group) = search.selection(scan, index, keep)?;
            let snapshot = Arc::clone(snapshot);
            let total = group
                .group
                .editions
                .iter()
                .enumerate()
                .filter(|(index, _)| *index != keep)
                .flat_map(|(_, edition)| &edition.songs)
                .filter(|song| !search.removed.contains(&song.path))
                .count();
            let mut seen = HashSet::new();
            for arg in &args[3..] {
                let edition: usize = number(arg)?;
                if edition >= group.group.editions.len() {
                    return Err(Error::arg("no such edition"));
                }
                seen.insert(edition);
            }
            search.state = State::Trashing {
                done: 0,
                total,
                cancelled: false,
            };
            search.report = Some(TrashReport::default());
            let _ = self.dupes_events.send(());
            (snapshot, search.removed.clone(), seen)
        };
        let worker = Arc::clone(self);
        let task = tokio::task::spawn_blocking(move || {
            worker.move_editions(&snapshot, index, keep, &removed, &seen, &trash)
        });
        let server = Arc::clone(self);
        tokio::spawn(async move {
            let result = task.await;
            server.start_scan(false);
            let mut search = server.editions.lock().unwrap();
            search.state = match result {
                Err(error) => {
                    tracing::error!(scan, %error, "Edition trash worker failed");
                    State::Failed
                }
                Ok(())
                    if matches!(
                        search.state,
                        State::Trashing {
                            cancelled: true,
                            ..
                        }
                    ) =>
                {
                    State::Cancelled
                }
                Ok(()) => State::Done,
            };
            let _ = server.dupes_events.send(());
            drop(search);
            server.tag_queue.wake();
        });
        Ok(())
    }

    fn edition_trash_cancelled(&self) -> bool {
        matches!(
            self.editions.lock().unwrap().state,
            State::Trashing {
                cancelled: true,
                ..
            }
        )
    }

    fn move_editions(
        &self,
        snapshot: &Snapshot,
        index: usize,
        keep: usize,
        removed: &HashSet<String>,
        seen: &HashSet<usize>,
        trash: &dyn Fn(&Path) -> io::Result<()>,
    ) {
        let group = &snapshot.groups[index];
        let root = &snapshot.root;
        // Companion cleanup can recurse into folders that belong to another edition.
        let protected_folders: Vec<_> = group
            .group
            .editions
            .iter()
            .enumerate()
            .filter(|(index, _)| *index == keep || !seen.contains(index))
            .flat_map(|(_, edition)| &edition.folders)
            .map(|path| root.join(path))
            .collect();
        // Check the whole edition first, so that a damaged song does not leave
        // the playable album split between two folders.
        let mut checked = HashMap::new();
        let mut damaged = false;
        for (edition, other) in group.group.editions.iter().enumerate() {
            if edition == keep {
                continue;
            }
            for (index, copy) in other.songs.iter().enumerate() {
                if self.edition_trash_cancelled() {
                    return;
                }
                if removed.contains(&copy.path) {
                    continue;
                }
                if let Some(kept) = group.kept_song(keep, edition, index, removed)
                    && !checked.contains_key(&kept.path)
                {
                    let result = snapshot.verify_kept(kept);
                    if let Err(reason) = result {
                        damaged = true;
                        let mut search = self.editions.lock().unwrap();
                        let report = search.report.as_mut().unwrap();
                        report.skipped.push((PathBuf::from(&kept.path), reason));
                    }
                    checked.insert(&kept.path, result);
                }
            }
        }
        if damaged {
            return;
        }
        for (edition, other) in group.group.editions.iter().enumerate() {
            if edition == keep {
                continue;
            }
            let hidden = !seen.contains(&edition);
            let mut folders = HashSet::new();
            for (index, copy) in other.songs.iter().enumerate() {
                if self.edition_trash_cancelled() {
                    return;
                }
                if removed.contains(&copy.path) {
                    continue;
                }
                let result = if let Some(kept) = group.kept_song(keep, edition, index, removed) {
                    checked[&kept.path]
                        .as_ref()
                        .map_err(|reason| *reason)
                        .and_then(|file| {
                            if !self.music_root_matches(root) {
                                return Err("copy changed or unavailable");
                            }
                            if hidden && !identical_files(&root.join(&copy.path), &file.path) {
                                return Err("no longer identical to the kept one");
                            }
                            let (_, metadata) = &snapshot.files[&copy.path];
                            let copy = VerifiedFile::from_metadata(root, &copy.path, metadata)
                                .ok_or("copy changed or unavailable")?;
                            self.move_song(&copy, file, Some(&snapshot.files[&kept.path].0), trash)
                        })
                } else {
                    Err("not in the kept edition")
                };

                let mut search = self.editions.lock().unwrap();
                let report = search.report.as_mut().unwrap();
                match result {
                    Ok(()) => {
                        report.moved += 1;
                        search.removed.insert(copy.path.clone());
                        folders.insert(root.join(Path::new(&copy.path).parent().unwrap()));
                    }
                    Err(reason) => report.skipped.push((PathBuf::from(&copy.path), reason)),
                }
                if let State::Trashing { done, .. } = &mut search.state {
                    *done += 1;
                }
                let _ = self.dupes_events.send(());
            }
            if hidden || folders.is_empty() || self.edition_trash_cancelled() {
                continue;
            }
            for folder in folders {
                self.move_edition_companions(root, &folder, &protected_folders, trash);
            }
            if other.folders.len() > 1 {
                let mut folders = other.folders.iter().map(|path| root.join(path));
                let first = folders.next().unwrap();
                if let Some(parent) = first.parent()
                    && std::iter::once(first.clone()).chain(folders).all(|folder| {
                        folder.parent() == Some(parent)
                            && disc_folder(&folder)
                            && folder_gone(&folder)
                    })
                    && !has_folders(parent)
                {
                    self.move_edition_companions(root, parent, &protected_folders, trash);
                }
            }
        }
    }

    fn music_root_matches(&self, root: &Path) -> bool {
        self.music_dir.canonicalize().is_ok_and(|path| path == root)
    }

    fn move_edition_companions(
        &self,
        root: &Path,
        folder: &Path,
        protected: &[PathBuf],
        trash: &dyn Fn(&Path) -> io::Result<()>,
    ) {
        if self.edition_trash_cancelled()
            || folder == root
            || !folder.starts_with(root)
            || protected
                .iter()
                .any(|path| folder.starts_with(path) || path.starts_with(folder))
            || !self.music_root_matches(root)
        {
            return;
        }
        let Some((dirs, files)) = companion_tree(folder) else {
            return;
        };
        for path in files {
            if self.edition_trash_cancelled() {
                return;
            }
            let relative = path.strip_prefix(root).unwrap();
            let result = if path
                .symlink_metadata()
                .is_ok_and(|metadata| metadata.is_file())
                && path.parent().is_some_and(real_dir)
            {
                move_to_trash(&path, trash)
            } else {
                Err("copy changed or unavailable")
            };
            if let Err(reason) = result {
                self.editions
                    .lock()
                    .unwrap()
                    .report
                    .as_mut()
                    .unwrap()
                    .skipped
                    .push((relative.to_owned(), reason));
            }
        }
        for dir in dirs.into_iter().rev() {
            if self.edition_trash_cancelled() {
                return;
            }
            if real_dir(&dir) {
                let _ = fs::remove_dir(dir);
            }
        }
    }
}

pub(super) fn library_file_metadata(root: &Path, track: &Track) -> Option<Metadata> {
    if track.path.is_empty()
        || !Path::new(&track.path)
            .components()
            .all(|component| matches!(component, Component::Normal(_)))
    {
        return None;
    }
    let metadata = file_metadata(&root.join(&track.path)).ok()??;
    (mtime(&metadata) == Some(track.mtime)).then_some(metadata)
}

fn mtime(metadata: &Metadata) -> Option<i64> {
    let elapsed = metadata.modified().ok()?.duration_since(UNIX_EPOCH).ok()?;
    i64::try_from(elapsed.as_secs()).ok()
}

/// "CD1" or "Disc 2 - Live": a folder that only makes sense inside its album's folder.
fn disc_folder(folder: &Path) -> bool {
    let name = folder
        .file_name()
        .unwrap_or_default()
        .to_string_lossy()
        .to_lowercase();
    ["cd", "disc", "disk", "disco"].iter().any(|prefix| {
        name.strip_prefix(prefix).is_some_and(|rest| {
            rest.trim_start_matches([' ', '-', '_', '.'])
                .starts_with(|ch: char| ch.is_ascii_digit())
        })
    })
}

fn has_folders(folder: &Path) -> bool {
    fs::read_dir(folder).map_or(true, |mut entries| {
        entries.any(|entry| entry.map_or(true, |entry| entry.path().is_dir()))
    })
}

fn folder_gone(folder: &Path) -> bool {
    folder
        .symlink_metadata()
        .is_err_and(|error| error.kind() == io::ErrorKind::NotFound)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mpd::dupes::tests::{Fixture, args, write};
    use std::time::Duration;

    const FILENAMES: &[&str] = &["one.wav", "two.wav", "three.wav", "bonus.wav"];

    fn fixture(editions: &[(&str, usize)]) -> Fixture {
        let paths: Vec<_> = editions
            .iter()
            .flat_map(|(folder, count)| {
                FILENAMES[..*count]
                    .iter()
                    .map(move |name| format!("{folder}/{name}"))
            })
            .collect();
        let lengths: Vec<_> = paths.iter().map(|path| (path.as_str(), 64_000)).collect();
        let fixture = Fixture::new(&lengths);
        let db = rusqlite::Connection::open(&fixture.server.db_path).unwrap();
        for path in &paths {
            let name = Path::new(path).file_name().unwrap().to_str().unwrap();
            let index = FILENAMES.iter().position(|file| *file == name).unwrap();
            let title = ["Opening", "Moonlight", "Symphony", "Overture"][index];
            db.execute(
                "UPDATE tracks SET title = ?1, artist = 'Artist', album = 'Record',
                 track_no = ?2, duration_ms = 4000 WHERE path = ?3",
                rusqlite::params![title, index as u32 + 1, path],
            )
            .unwrap();
        }
        // The fixture's files are all byte-identical; most tests want plain editions.
        *fixture.server.dupes.lock().unwrap() = None;
        fixture
    }

    async fn find_identical(fixture: &Fixture) {
        fixture.server.start_dupes().unwrap();
        wait(fixture).await;
    }

    fn make_different(fixture: &Fixture, folder: &str) {
        for name in &FILENAMES[..3] {
            let path = fixture.music.join(folder).join(name);
            let mut bytes = fs::read(&path).unwrap();
            *bytes.last_mut().unwrap() = 1;
            fs::write(path, bytes).unwrap();
        }
        reindex(fixture);
    }

    #[tokio::test]
    async fn identical_copies_count_as_one_edition() {
        let fixture = fixture(&[("A", 3), ("B", 3), ("C", 3)]);
        make_different(&fixture, "C");
        find_identical(&fixture).await;
        scan(&fixture).await;
        let listing = listing(&fixture);
        assert!(!listing.contains("identical_unknown"), "{listing}");
        assert_eq!(listing.matches("\nedition: ").count(), 2, "{listing}");
        assert!(listing.contains("folder: A\n") && listing.contains("folder: C\n"));
        assert!(!listing.contains("folder: B\n"));
        assert!(listing.contains("frees: 192132\nstays: 0\n"), "{listing}");
    }

    #[tokio::test]
    async fn only_identical_copies_leave_no_group() {
        let fixture = fixture(&[("A", 3), ("B", 3)]);
        find_identical(&fixture).await;
        dispatch(&fixture, "mcat_editions_scan", &[], true)
            .await
            .unwrap();
        wait(&fixture).await;
        let listing = listing(&fixture);
        assert!(listing.contains("state: done\n"), "{listing}");
        assert!(!listing.contains("group:"), "{listing}");
    }

    #[tokio::test]
    async fn a_file_changed_after_the_identical_search_is_listed() {
        let fixture = fixture(&[("A", 3), ("B", 3)]);
        find_identical(&fixture).await;
        let path = fixture.music.join("B/one.wav");
        let mut data = fs::read(&path).unwrap();
        *data.last_mut().unwrap() = 1;
        fs::write(path, data).unwrap();
        reindex(&fixture);
        scan(&fixture).await;
        let listing = listing(&fixture);
        assert_eq!(listing.matches("\nedition: ").count(), 2, "{listing}");
        assert!(listing.contains("folder: B\n"), "{listing}");
    }

    #[tokio::test]
    async fn hidden_identical_copy_is_trashed_without_its_companions() {
        let fixture = fixture(&[("A", 3), ("B", 3), ("C", 3)]);
        make_different(&fixture, "C");
        let booklet = fixture.music.join("B/booklet.pdf");
        write(&booklet, b"unique booklet");
        write(&fixture.music.join("C/cover.jpg"), b"visible cover");
        find_identical(&fixture).await;
        let id = scan(&fixture).await;
        let before = listing(&fixture);
        assert!(!before.contains("folder: B\n"), "{before}");
        let keep = edition_for_folder(&before, "A");
        let result = run(&fixture, &id, keep, fixture.rename_to_trash()).await;
        assert!(result.contains("moved: 6\n"), "{result}");
        for song in &FILENAMES[..3] {
            assert!(!fixture.music.join("B").join(song).exists());
            assert!(fixture.trash.join("B").join(song).is_file());
        }
        assert_eq!(fs::read(&booklet).unwrap(), b"unique booklet");
        assert!(!fixture.trash.join("B/booklet.pdf").exists());
        assert!(fixture.trash.join("C/cover.jpg").is_file());
    }

    #[tokio::test]
    async fn seen_editions_protect_hidden_copies_without_duplicate_results() {
        let fixture = fixture(&[("A", 3), ("B", 3), ("C", 3)]);
        make_different(&fixture, "C");
        find_identical(&fixture).await;
        let id = scan(&fixture).await;
        let before = listing(&fixture);
        assert_eq!(before.matches("\nedition: ").count(), 2, "{before}");
        let keep = edition_for_folder(&before, "A");
        let other = edition_for_folder(&before, "C");
        let args = super::super::parse_args(
            "mcat_editions_trash",
            &format!("{id} 0 {keep} {keep} {other}"),
        )
        .unwrap();

        *fixture.server.dupes.lock().unwrap() = None;
        let path = fixture.music.join("B/one.wav");
        let mut bytes = fs::read(&path).unwrap();
        *bytes.last_mut().unwrap() = 1;
        fs::write(&path, bytes).unwrap();

        fixture
            .server
            .start_edition_trash(&args, fixture.rename_to_trash())
            .unwrap();
        wait(&fixture).await;
        let result = listing(&fixture);
        assert!(result.contains("moved: 5\n"), "{result}");
        assert!(
            result.contains("skipped: B/one.wav\nreason: no longer identical to the kept one\n"),
            "{result}"
        );
        assert!(path.exists());
        assert!(!fixture.music.join("B/two.wav").exists());
        assert!(!fixture.music.join("C/one.wav").exists());
    }

    #[tokio::test]
    async fn missing_seen_edition_indices_are_rejected() {
        let fixture = fixture(&[("A", 3), ("B", 3)]);
        let id = scan(&fixture).await;
        let error =
            super::super::parse_args("mcat_editions_trash", &format!("{id} 0 0")).unwrap_err();
        assert_eq!((error.0, error.1), (2, TRASH_USAGE));
        let error = dispatch(&fixture, "mcat_editions_trash", &[&id, "0", "0"], true)
            .await
            .unwrap_err();
        assert_eq!((error.0, error.1), (2, TRASH_USAGE));
    }

    #[tokio::test]
    async fn invalid_seen_edition_indices_are_rejected() {
        let fixture = fixture(&[("A", 3), ("B", 3)]);
        let id = scan(&fixture).await;
        for (invalid, message) in [("2", "no such edition"), ("abc", "invalid number")] {
            let error = dispatch(
                &fixture,
                "mcat_editions_trash",
                &[&id, "0", "0", "0", invalid],
                true,
            )
            .await
            .unwrap_err();
            assert_eq!((error.0, error.1), (2, message));
        }
    }

    #[tokio::test]
    async fn editions_are_unchanged_until_identical_copies_are_searched() {
        let fixture = fixture(&[("A", 3), ("B", 3)]);
        scan(&fixture).await;
        let listing = listing(&fixture);
        assert!(listing.contains("identical_unknown: 1\n"), "{listing}");
        assert_eq!(listing.matches("\nedition: ").count(), 2, "{listing}");
    }

    /// Records the files as they are now, as a library scan would.
    fn reindex(fixture: &Fixture) {
        let db = rusqlite::Connection::open(&fixture.server.db_path).unwrap();
        let mut select = db.prepare("SELECT path FROM tracks").unwrap();
        let paths: Vec<String> = select
            .query_map([], |row| row.get(0))
            .unwrap()
            .map(std::result::Result::unwrap)
            .collect();
        for path in paths {
            let modified = mtime(&fixture.music.join(&path).metadata().unwrap());
            db.execute(
                "UPDATE tracks SET mtime = ?1 WHERE path = ?2",
                rusqlite::params![modified, path],
            )
            .unwrap();
        }
    }

    async fn dispatch(
        fixture: &Fixture,
        command: &str,
        values: &[&str],
        local: bool,
    ) -> Result<String> {
        let mut out = Vec::new();
        fixture
            .server
            .dispatch(command, args(values), local, &mut 8192, &mut out)
            .await?;
        Ok(String::from_utf8(out).unwrap())
    }

    async fn wait(fixture: &Fixture) {
        let server = &fixture.server;
        let mut edits = server.dupes_events.subscribe();
        let mut events = server.events.subscribe();
        tokio::time::timeout(Duration::from_secs(5), async {
            while server.editions.lock().unwrap().busy().is_err()
                || server
                    .dupes
                    .lock()
                    .unwrap()
                    .as_ref()
                    .is_some_and(|search| search.busy().is_err())
            {
                edits.changed().await.unwrap();
            }
            while server.state.lock().unwrap().scanning {
                events.recv().await.unwrap();
            }
        })
        .await
        .unwrap();
    }

    async fn scan(fixture: &Fixture) -> String {
        dispatch(fixture, "mcat_editions_scan", &[], true)
            .await
            .unwrap();
        let progress = listing(fixture);
        assert!(progress.ends_with("state: scanning\n"));
        wait(fixture).await;
        let listing = listing(fixture);
        assert!(listing.contains("state: done\ngroup: 0\n"), "{listing}");
        listing
            .lines()
            .next()
            .unwrap()
            .strip_prefix("scan: ")
            .unwrap()
            .to_owned()
    }

    fn listing(fixture: &Fixture) -> String {
        let mut out = Vec::new();
        fixture.server.list_editions(&mut out);
        String::from_utf8(out).unwrap()
    }

    fn edition_for_folder<'a>(listing: &'a str, folder: &str) -> &'a str {
        for edition in listing.split("\nedition: ").skip(1) {
            let (index, fields) = edition.split_once('\n').unwrap();
            if fields
                .lines()
                .any(|line| line.strip_prefix("folder: ") == Some(folder))
            {
                return index;
            }
        }
        panic!("no edition for {folder} in {listing}");
    }

    async fn run(
        fixture: &Fixture,
        scan: &str,
        keep: &str,
        trash: impl Fn(&Path) -> io::Result<()> + Send + 'static,
    ) -> String {
        let listing_before = listing(fixture);
        let mut values = vec![scan, "0", keep];
        values.extend(
            listing_before
                .lines()
                .filter_map(|line| line.strip_prefix("edition: ")),
        );
        fixture
            .server
            .start_edition_trash(&args(&values), trash)
            .unwrap();
        wait(fixture).await;
        listing(fixture)
    }

    #[tokio::test]
    async fn either_edition_can_be_kept() {
        for (keep, kept, copy) in [("0", "A", "B"), ("1", "B", "A")] {
            let fixture = fixture(&[("A", 3), ("B", 3)]);
            write(&fixture.music.join("A/cover.jpg"), b"cover A");
            write(&fixture.music.join("B/cover.jpg"), b"cover B");
            write(&fixture.music.join("unrelated/cover.jpg"), b"unrelated");
            let id = scan(&fixture).await;
            let before = listing(&fixture);
            assert!(
                before.contains(
                    "album: Record\nsongs: 3\nbytes: 192132\nlossless: 1\nbitrate: 128\n"
                )
            );
            assert!(before.contains("frees: 192132\nstays: 0\n"));
            let songs = dispatch(&fixture, "mcat_editions_songs", &[&id, "0", keep], true)
                .await
                .unwrap();
            assert!(songs.contains(&format!(
                "song: {copy}/one.wav\ntitle: Opening\ntime: 4\nkept: {kept}/one.wav\n"
            )));
            let result = run(&fixture, &id, keep, fixture.rename_to_trash()).await;
            assert_eq!(
                result,
                format!("scan: {id}\nidentical_unknown: 1\nstate: done\nmoved: 3\n")
            );
            for name in FILENAMES[..3].iter().chain(&["cover.jpg"]) {
                assert!(fixture.music.join(kept).join(name).is_file());
                assert!(fixture.trash.join(copy).join(name).is_file());
            }
            assert!(!fixture.music.join(copy).exists());
            assert!(fixture.music.join("unrelated/cover.jpg").is_file());
        }
    }

    #[tokio::test]
    async fn unmatched_bonus_stays_and_only_matched_groups_remain_visible() {
        for third in [false, true] {
            let mut editions = vec![("A", 4), ("B", 3)];
            if third {
                editions.push(("C", 4));
            }
            let fixture = fixture(&editions);
            write(&fixture.music.join("A/cover.jpg"), b"cover");
            let id = scan(&fixture).await;
            let keep = if third { "2" } else { "1" };
            assert!(listing(&fixture).contains(&format!(
                "folder: B\nfrees: {}\nstays: {}\n",
                if third { 384264 } else { 192132 },
                if third { 2 } else { 1 }
            )));
            let result = run(&fixture, &id, keep, fixture.rename_to_trash()).await;
            assert!(result.contains("skipped: A/bonus.wav\nreason: not in the kept edition\n"));
            assert_eq!(result.contains("group: 0\n"), third);
            assert!(fixture.music.join("A/bonus.wav").is_file());
            assert!(fixture.music.join("A/cover.jpg").is_file());
            if third {
                assert!(result.contains("folder: A\nfrees: 64044\nstays: 3\n"));
                assert!(result.contains("edition: 2\n"));
                let result = run(&fixture, &id, "0", fixture.rename_to_trash()).await;
                assert!(result.contains("moved: 1\n"));
                assert!(!result.contains("group: "));
                assert!(fixture.music.join("B/one.wav").is_file());
                assert!(fixture.music.join("A/bonus.wav").is_file());
            }
        }
    }

    #[tokio::test]
    async fn disc_folders_and_parent_respect_kept_folder_boundaries() {
        for (kept, nested) in [("A", false), ("B/Disc 1/A", true), ("B/A", true)] {
            let fixture = fixture(&[(kept, 3), ("B/Disc 1", 2)]);
            let source = fixture.music.join("B/Disc 1/two.wav");
            let target = fixture.music.join("B/Disc 2/three.wav");
            write(&target, fs::read(&source).unwrap());
            let db = rusqlite::Connection::open(&fixture.server.db_path).unwrap();
            db.execute(
                "INSERT INTO tracks (path, mtime, title, artist, album, track_no, duration_ms)
                 VALUES ('B/Disc 2/three.wav', 0, 'Symphony', 'Artist', 'Record', 3, 4000)",
                [],
            )
            .unwrap();
            reindex(&fixture);
            for folder in [kept, "B", "B/Disc 1", "B/Disc 2"] {
                write(&fixture.music.join(folder).join("cover.jpg"), folder);
            }
            let id = scan(&fixture).await;
            let before = listing(&fixture);
            let keep = edition_for_folder(&before, kept);
            let result = run(&fixture, &id, keep, fixture.rename_to_trash()).await;
            assert!(result.contains("moved: 3\n"), "{before}\n{result}");
            assert!(fixture.music.join(kept).join("one.wav").is_file());
            assert!(fixture.music.join(kept).join("cover.jpg").is_file());
            assert!(!fixture.music.join("B/Disc 2").exists());
            assert_eq!(
                fixture.music.join("B/Disc 1").exists(),
                kept.starts_with("B/Disc 1/")
            );
            assert_eq!(fixture.music.join("B/cover.jpg").is_file(), nested);
            assert_eq!(fixture.music.join("B").exists(), nested);
        }
    }

    #[tokio::test]
    async fn trash_updates_paths_and_skips_a_loaded_song() {
        let fixture = fixture(&[("A", 3), ("B", 3)]);
        let playlist = fixture.playlists.join("mixed.m3u");
        write(&playlist, "B/one.wav\nB/two.wav\n");
        fixture.command("add", &["B/one.wav"]);
        fixture.command("add", &["B/two.wav"]);
        fixture.command("play", &["1"]);
        fixture.command("pause", &["1"]);
        let id = scan(&fixture).await;
        let result = run(&fixture, &id, "0", fixture.rename_to_trash()).await;
        assert!(result.contains("moved: 2\nskipped: B/two.wav\nreason: in use\n"));
        assert!(fixture.music.join("B/two.wav").is_file());
        assert_eq!(
            fs::read_to_string(playlist).unwrap(),
            "A/one.wav\nB/two.wav\n"
        );
        let queue = fixture.command("playlistinfo", &[]);
        assert!(queue.contains("file: A/one.wav\n"));
        assert!(queue.contains("file: B/two.wav\n"));
    }

    #[tokio::test]
    async fn a_copy_changed_after_the_scan_stays() {
        let fixture = fixture(&[("A", 3), ("B", 3)]);
        let id = scan(&fixture).await;
        let path = fixture.music.join("B/one.wav");
        let mut data = fs::read(&path).unwrap();
        *data.last_mut().unwrap() = 1;
        fs::write(&path, data).unwrap();
        let result = run(&fixture, &id, "0", fixture.rename_to_trash()).await;
        assert!(
            result.contains("moved: 2\nskipped: B/one.wav\nreason: copy changed or unavailable\n")
        );
        assert!(path.is_file());
    }

    #[tokio::test]
    async fn nothing_moves_when_a_kept_song_is_missing_or_truncated() {
        for truncated in [false, true] {
            let fixture = fixture(&[("A", 3), ("B", 3), ("C", 3)]);
            let path = fixture.music.join("A/three.wav");
            if truncated {
                let file = fs::OpenOptions::new().write(true).open(&path).unwrap();
                file.set_len(16_044).unwrap();
                reindex(&fixture);
            }
            let id = scan(&fixture).await;
            let keep = edition_for_folder(&listing(&fixture), "A").to_owned();
            let reason = if truncated {
                "kept file does not play to the end"
            } else {
                fs::remove_file(&path).unwrap();
                "kept file changed or unavailable"
            };
            let result = run(&fixture, &id, &keep, |_| unreachable!()).await;
            assert!(
                result.contains(&format!(
                    "state: done\nmoved: 0\nskipped: A/three.wav\nreason: {reason}\ngroup: 0\n"
                )),
                "{result}"
            );
        }
    }

    #[tokio::test]
    async fn files_newer_than_their_tags_are_left_out() {
        let fixture = fixture(&[("A", 3), ("B", 3), ("C", 3)]);
        let file = fs::OpenOptions::new()
            .write(true)
            .open(fixture.music.join("C/one.wav"))
            .unwrap();
        file.set_modified(UNIX_EPOCH + Duration::from_secs(1))
            .unwrap();
        let id = scan(&fixture).await;
        let songs = dispatch(&fixture, "mcat_editions_songs", &[&id, "0", "0"], true)
            .await
            .unwrap();
        assert!(songs.contains("B/one.wav\n"));
        assert!(!songs.contains("C/one.wav\n"), "{songs}");
    }

    #[tokio::test]
    async fn shared_parent_is_cleaned_only_around_disc_folders() {
        for (folder, other_album, cleaned) in [
            ("Disc", false, true),
            ("Disc", true, false),
            ("Record Disc", false, false),
        ] {
            let fixture = fixture(&[("A", 3), ("B/x1", 1), ("B/x2", 3)]);
            let db = rusqlite::Connection::open(&fixture.server.db_path).unwrap();
            db.execute("DELETE FROM tracks WHERE path = 'B/x2/one.wav'", [])
                .unwrap();
            fs::remove_file(fixture.music.join("B/x2/one.wav")).unwrap();
            for disc in ["1", "2"] {
                let target = format!("B/{folder} {disc}");
                fs::rename(
                    fixture.music.join(format!("B/x{disc}")),
                    fixture.music.join(&target),
                )
                .unwrap();
                db.execute(
                    "UPDATE tracks SET path = replace(path, ?1, ?2)",
                    [format!("B/x{disc}"), target],
                )
                .unwrap();
            }
            write(&fixture.music.join("B/info.pdf"), b"info");
            if other_album {
                write(&fixture.music.join("B/Other/booklet.jpg"), b"other");
            }
            let id = scan(&fixture).await;
            let keep = edition_for_folder(&listing(&fixture), "A").to_owned();
            let result = run(&fixture, &id, &keep, fixture.rename_to_trash()).await;
            assert!(result.contains("moved: 3\n"), "{result}");
            assert!(!fixture.music.join(format!("B/{folder} 1")).exists());
            assert_eq!(fixture.music.join("B/info.pdf").exists(), !cleaned);
            assert_eq!(
                fixture.music.join("B/Other/booklet.jpg").exists(),
                other_album
            );
        }
    }

    #[tokio::test]
    async fn commands_enforce_local_trash_and_mutual_exclusion() {
        let fixture = fixture(&[("A", 3), ("B", 3)]);
        let server = &fixture.server;
        make_different(&fixture, "B");
        assert_eq!(listing(&fixture), "state: idle\n");
        for local in [false, true] {
            let commands = dispatch(&fixture, "commands", &[], local).await.unwrap();
            assert!(commands.contains("command: mcat_editions_scan\n"));
            assert_eq!(commands.contains("command: mcat_editions_trash\n"), local);
        }
        let denied = dispatch(
            &fixture,
            "mcat_editions_trash",
            &["0", "0", "0", "0"],
            false,
        )
        .await
        .unwrap_err();
        assert_eq!(denied.0, 4);
        server.start_dupes().unwrap();
        assert_eq!(server.start_editions().unwrap_err().0, 56);
        assert_eq!(
            server
                .start_edition_trash(&args(&["0", "0", "0", "0"]), |_| unreachable!())
                .unwrap_err()
                .0,
            56
        );
        wait(&fixture).await;
        dispatch(&fixture, "mcat_editions_scan", &[], true)
            .await
            .unwrap();
        assert_eq!(server.start_dupes().unwrap_err().0, 56);
        assert_eq!(
            server.trash_dupes(&args(&["0", "0", "0"])).unwrap_err().0,
            56
        );
        dispatch(&fixture, "mcat_editions_cancel", &[], true)
            .await
            .unwrap();
        wait(&fixture).await;
        assert!(listing(&fixture).ends_with("state: cancelled\n"));
        let id = scan(&fixture).await;
        for (values, code) in [
            (["0", "0", "0", "0"], 50),
            ([&id, "99", "0", "0"], 50),
            ([&id, "0", "99", "0"], 2),
        ] {
            let stale = dispatch(&fixture, "mcat_editions_trash", &values, true)
                .await
                .unwrap_err();
            assert_eq!(stale.0, code);
        }
    }

    #[tokio::test]
    async fn cancellation_preserves_partial_moves_and_trash_can_retry() {
        let fixture = fixture(&[("A", 3), ("B", 3)]);
        let id = scan(&fixture).await;
        write(&fixture.music.join("B/cover.jpg"), b"cover");
        let renamer = fixture.rename_to_trash();
        let server = Arc::clone(&fixture.server);
        let result = run(&fixture, &id, "0", move |path| {
            renamer(path)?;
            server.cancel_editions();
            Ok(())
        })
        .await;
        assert!(result.contains("state: cancelled\nmoved: 1\n"));
        assert!(fixture.music.join("B/two.wav").is_file());
        assert!(fixture.music.join("B/cover.jpg").is_file());
        let renamer = fixture.rename_to_trash();
        let result = run(&fixture, &id, "0", move |path| {
            if path.ends_with("two.wav") {
                return Err(io::Error::other("injected failure"));
            }
            renamer(path)
        })
        .await;
        assert!(
            result.contains("state: done\nmoved: 1\nskipped: B/two.wav\nreason: trash failed\n")
        );
        assert!(fixture.music.join("B/cover.jpg").is_file());
        let result = run(&fixture, &id, "0", fixture.rename_to_trash()).await;
        assert!(result.ends_with("state: done\nmoved: 1\n"));
        assert!(!fixture.music.join("B").exists());
    }

    #[tokio::test]
    async fn worker_panic_releases_trash_state_and_locks() {
        let fixture = fixture(&[("A", 3), ("B", 3)]);
        let id = scan(&fixture).await;
        let result = run(&fixture, &id, "0", |_| panic!("injected trash panic")).await;
        assert!(result.contains("state: failed\nmoved: 0\n"));
        fixture.command("add", &["B/one.wav"]);
        let id = scan(&fixture).await;
        let result = run(&fixture, &id, "0", fixture.rename_to_trash()).await;
        assert!(result.ends_with("state: done\nmoved: 3\n"));
        assert!(
            fixture
                .command("playlistinfo", &[])
                .contains("file: A/one.wav\n")
        );
    }

    #[tokio::test]
    async fn tag_control_characters_cannot_inject_lines() {
        let fixture = fixture(&[("A", 3), ("B", 3)]);
        let db = rusqlite::Connection::open(&fixture.server.db_path).unwrap();
        db.execute(
            "UPDATE tracks SET artist = ?1, album = ?2, title = title || ?3",
            [
                "Artist\nstate: failed",
                "Record\r\ngroup: 42",
                "\nkept: injected",
            ],
        )
        .unwrap();
        let id = scan(&fixture).await;
        let listing = listing(&fixture);
        assert!(listing.contains("artist: Artist state: failed\n"));
        assert!(listing.contains("title: Record  group: 42\n"));
        assert!(listing.contains("album: Record  group: 42\n"));
        assert!(!listing.contains("\ngroup: 42\n"));
        let songs = dispatch(&fixture, "mcat_editions_songs", &[&id, "0", "0"], true)
            .await
            .unwrap();
        assert!(songs.contains("title: Opening kept: injected\n"));
        assert!(!songs.contains("\nkept: injected\n"));
    }
}
