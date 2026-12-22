use std::{
    collections::{HashMap, HashSet},
    fs::{self, Metadata},
    io::{self, Write as _},
    panic::{self, AssertUnwindSafe},
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use mcat_core::{
    Library, Track,
    dupes::{self, Group, Progress, unchanged},
};

use super::{Error, Result, Server, number};

pub(super) const SUBSYSTEM: &str = "mcat_dupes";

pub(super) struct Search {
    id: u64,
    state: SearchState,
    groups: Vec<Arc<Group>>,
    removed: HashSet<String>,
    report: Option<TrashReport>,
}

enum SearchState {
    Scanning(Arc<Progress>),
    Trashing {
        done: usize,
        total: usize,
        cancelled: bool,
    },
    Done,
    Cancelled,
    Failed,
}

struct TrashGroup {
    group: Arc<Group>,
    keep: usize,
    songs: Vec<usize>,
}

#[derive(Default)]
pub(super) struct TrashReport {
    pub(super) moved: usize,
    pub(super) skipped: Vec<(PathBuf, &'static str)>,
    stopped: bool,
}

impl TrashReport {
    pub(super) fn write_to(&self, out: &mut Vec<u8>) {
        let _ = writeln!(out, "moved: {}", self.moved);
        for (path, reason) in &self.skipped {
            let _ = write!(out, "skipped: {}\nreason: {reason}\n", path.display());
        }
        if self.stopped {
            let _ = writeln!(out, "stopped: 1");
        }
    }
}

pub(super) struct VerifiedFile<'a> {
    relative: &'a str,
    pub(super) path: PathBuf,
    metadata: Metadata,
}

impl<'a> VerifiedFile<'a> {
    fn new(root: &Path, relative: &'a str, song: &dupes::Song) -> Option<Self> {
        let path = root.join(relative);
        let metadata = dupes::file_metadata(&path).ok()??;
        (metadata.len() == song.size
            && dupes::hash_file(&path).ok()? == song.hash
            && unchanged(&path, &metadata))
        .then_some(Self {
            relative,
            path,
            metadata,
        })
    }

    pub(super) fn from_metadata(
        root: &Path,
        relative: &'a str,
        metadata: &Metadata,
    ) -> Option<Self> {
        let path = root.join(relative);
        unchanged(&path, metadata).then(|| Self {
            relative,
            path,
            metadata: metadata.clone(),
        })
    }

    pub(super) fn unchanged(&self) -> bool {
        unchanged(&self.path, &self.metadata)
    }
}

impl Search {
    fn new(id: u64, state: SearchState, groups: Vec<Group>) -> Self {
        Self {
            id,
            state,
            groups: groups.into_iter().map(Arc::new).collect(),
            removed: HashSet::new(),
            report: None,
        }
    }

    fn copies<'a>(&'a self, song: &'a dupes::Song) -> impl Iterator<Item = &'a String> {
        song.paths
            .iter()
            .filter(|path| !self.removed.contains(*path))
    }

    /// Maps each surviving path to its (group, song) so editions can tell byte-identical files apart.
    /// Files changed since the scan started are left out: the scan's hash no longer vouches for them.
    /// `None` while the scan has no complete result.
    pub(super) fn identical_ids(&self, root: &Path) -> Option<HashMap<&str, (usize, usize)>> {
        let started = UNIX_EPOCH + Duration::from_nanos(self.id);
        matches!(self.state, SearchState::Done | SearchState::Trashing { .. }).then(|| {
            let songs = self.groups.iter().enumerate().flat_map(|(group, found)| {
                found
                    .songs
                    .iter()
                    .enumerate()
                    .flat_map(move |(song, copies)| {
                        copies
                            .paths
                            .iter()
                            .map(move |path| (path, copies, (group, song)))
                    })
            });
            songs
                .filter(|(path, copies, _)| {
                    !self.removed.contains(*path)
                        && still_identical(&root.join(path), copies, started)
                })
                .map(|(path, _, id)| (path.as_str(), id))
                .collect()
        })
    }

    fn write_groups(&self, out: &mut Vec<u8>) {
        for (index, group) in self.groups.iter().enumerate() {
            let (mut songs, mut bytes) = (0, 0);
            for song in &group.songs {
                let copies = self.copies(song).count();
                if copies > 1 {
                    songs += 1;
                    bytes += song.size * (copies as u64 - 1);
                }
            }
            if songs == 0 {
                continue;
            }
            let _ = write!(out, "group: {index}\nsongs: {songs}\nbytes: {bytes}\n");
            for root in &group.roots {
                let _ = writeln!(out, "root: {root}");
            }
        }
    }

    fn group(&self, index: usize) -> Result<&Arc<Group>> {
        self.groups
            .get(index)
            .filter(|group| group.songs.iter().any(|song| self.copies(song).count() > 1))
            .ok_or(Error(50, "no such duplicate group"))
    }

    pub(super) fn busy(&self) -> Result<()> {
        match self.state {
            SearchState::Scanning(_) => Err(Error(56, "duplicate search already running")),
            _ => self.trash_busy(),
        }
    }

    pub(super) fn trash_busy(&self) -> Result<()> {
        match self.state {
            SearchState::Trashing { .. } => Err(Error(56, "duplicate trash already running")),
            _ => Ok(()),
        }
    }
}

impl Server {
    pub(super) fn start_dupes(self: &Arc<Self>) -> Result<()> {
        let progress = Arc::new(Progress::default());
        let id = {
            let mut search = self.dupes.lock().unwrap();
            if let Some(search) = search.as_ref() {
                search.busy()?;
            }
            self.editions.lock().unwrap().busy()?;
            let now = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos() as u64;
            let id = search.as_ref().map_or(now, |search| now.max(search.id + 1));
            *search = Some(Search::new(
                id,
                SearchState::Scanning(Arc::clone(&progress)),
                Vec::new(),
            ));
            let _ = self.dupes_events.send(());
            id
        };
        let server = Arc::clone(self);
        let worker = Arc::clone(self);
        let task = tokio::task::spawn_blocking(move || worker.find_dupes(&progress));
        tokio::spawn(async move {
            let (state, groups) = match task.await {
                Ok(Ok(Some(groups))) => (SearchState::Done, groups),
                Ok(Ok(None)) => (SearchState::Cancelled, Vec::new()),
                Ok(Err(error)) => {
                    tracing::error!(scan = id, %error, "Duplicate search failed");
                    (SearchState::Failed, Vec::new())
                }
                Err(error) => {
                    tracing::error!(scan = id, %error, "Duplicate search worker failed");
                    (SearchState::Failed, Vec::new())
                }
            };
            let mut search = server.dupes.lock().unwrap();
            *search = Some(Search::new(id, state, groups));
            let _ = server.dupes_events.send(());
        });
        Ok(())
    }

    fn find_dupes(&self, progress: &Progress) -> anyhow::Result<Option<Vec<Group>>> {
        let tracks = self.state.lock().unwrap().library.tracks_under("")?;
        let paths: Vec<_> = tracks.into_iter().map(|track| track.path).collect();
        Ok(dupes::find(&self.music_dir, &paths, progress)?)
    }

    pub(super) fn cancel_dupes(&self) {
        if let Some(search) = self.dupes.lock().unwrap().as_mut() {
            match &mut search.state {
                SearchState::Scanning(progress) => progress.cancel(),
                SearchState::Trashing { cancelled, .. } => *cancelled = true,
                _ => {}
            }
        }
    }

    pub(super) fn list_dupes(&self, out: &mut Vec<u8>) {
        let search = self.dupes.lock().unwrap();
        let Some(search) = search.as_ref() else {
            let _ = writeln!(out, "state: idle");
            return;
        };
        let _ = writeln!(out, "scan: {}", search.id);
        match &search.state {
            SearchState::Scanning(progress) => {
                let _ = write!(
                    out,
                    "state: scanning\ndone: {}\ntotal: {}\n",
                    progress.done(),
                    progress.total()
                );
            }
            SearchState::Trashing { done, total, .. } => {
                let _ = write!(out, "state: trashing\ndone: {done}\ntotal: {total}\n");
                // Clients keep drawing the list while files move instead of blanking the page.
                search.write_groups(out);
            }
            SearchState::Done | SearchState::Failed => {
                let state = if matches!(search.state, SearchState::Done) {
                    "done"
                } else {
                    "failed"
                };
                let _ = writeln!(out, "state: {state}");
                if let Some(report) = &search.report {
                    report.write_to(out);
                }
                search.write_groups(out);
            }
            SearchState::Cancelled => {
                let _ = writeln!(out, "state: cancelled");
            }
        }
    }

    pub(super) fn list_dupe_songs(&self, args: &[String], out: &mut Vec<u8>) -> Result<()> {
        let scan: u64 = number(&args[0])?;
        let group: usize = number(&args[1])?;
        let search = self.dupes.lock().unwrap();
        let Some(search) = search
            .as_ref()
            .filter(|search| search.id == scan && matches!(search.state, SearchState::Done))
        else {
            return Err(Error(50, "no such finished duplicate search"));
        };
        for song in &search.group(group)?.songs {
            if search.copies(song).count() < 2 {
                continue;
            }
            let _ = writeln!(out, "size: {}", song.size);
            for path in search.copies(song) {
                let _ = writeln!(out, "copy: {path}");
            }
        }
        Ok(())
    }

    pub(super) fn trash_dupes(self: &Arc<Self>, args: &[String]) -> Result<()> {
        self.start_trash_group(args, trash_path)
    }

    pub(super) fn trash_all_dupes(self: &Arc<Self>, args: &[String]) -> Result<()> {
        self.start_trash_all(args, trash_path)
    }

    pub(super) fn start_trash_group(
        self: &Arc<Self>,
        args: &[String],
        trash: impl Fn(&Path) -> io::Result<()> + Send + 'static,
    ) -> Result<()> {
        self.start_trash(
            number(&args[0])?,
            vec![(number(&args[1])?, number(&args[2])?)],
            trash,
        )
    }

    fn start_trash_all(
        self: &Arc<Self>,
        args: &[String],
        trash: impl Fn(&Path) -> io::Result<()> + Send + 'static,
    ) -> Result<()> {
        let (scan, pairs) = args
            .split_first()
            .ok_or(Error::arg("missing duplicate scan"))?;
        let scan: u64 = number(scan)?;
        if pairs.is_empty() {
            return Err(Error::arg("missing duplicate group:keep pair"));
        }
        let pairs = pairs
            .iter()
            .map(|pair| {
                let (group, keep) = pair
                    .split_once(':')
                    .ok_or(Error::arg("expected duplicate group:keep pair"))?;
                Ok((number(group)?, number(keep)?))
            })
            .collect::<Result<_>>()?;
        self.start_trash(scan, pairs, trash)
    }

    fn start_trash(
        self: &Arc<Self>,
        scan: u64,
        pairs: Vec<(usize, usize)>,
        trash: impl Fn(&Path) -> io::Result<()> + Send + 'static,
    ) -> Result<()> {
        let groups = {
            let mut search = self.dupes.lock().unwrap();
            self.tag_change_busy()?;
            if let Some(search) = search.as_ref() {
                search.busy()?;
            }
            self.editions.lock().unwrap().busy()?;
            let search = search
                .as_mut()
                .filter(|search| search.id == scan && matches!(search.state, SearchState::Done))
                .ok_or(Error(50, "no such finished duplicate search"))?;
            let mut seen = HashSet::new();
            let mut groups = Vec::with_capacity(pairs.len());
            for (index, keep) in pairs {
                if !seen.insert(index) {
                    return Err(Error::arg("duplicate group given more than once"));
                }
                let group = Arc::clone(search.group(index)?);
                if keep >= group.roots.len() {
                    return Err(Error::arg("no such duplicate root"));
                }
                let songs = group
                    .songs
                    .iter()
                    .enumerate()
                    .filter(|(_, song)| search.copies(song).count() > 1)
                    .map(|(index, _)| index)
                    .collect();
                groups.push(TrashGroup { group, keep, songs });
            }
            search.state = SearchState::Trashing {
                done: 0,
                total: groups.iter().map(|group| group.songs.len()).sum(),
                cancelled: false,
            };
            search.report = Some(TrashReport::default());
            let _ = self.dupes_events.send(());
            groups
        };
        let worker = Arc::clone(self);
        let task = tokio::task::spawn_blocking(move || {
            let root = worker
                .music_dir
                .canonicalize()
                .unwrap_or_else(|_| worker.music_dir.clone());
            let library = Library::open(&worker.db_path, &worker.music_dir)
                .inspect_err(
                    |error| tracing::warn!(%error, "Cannot open library for duplicate trash"),
                )
                .ok();
            // A copy selected to stay in any group must survive every group in the batch.
            let kept_paths: HashSet<_> = groups
                .iter()
                .flat_map(|selection| {
                    selection
                        .group
                        .songs
                        .iter()
                        .map(|song| song.paths[selection.keep].as_str())
                })
                .collect();
            let kept_roots: HashSet<_> = groups
                .iter()
                .map(|selection| root.join(&selection.group.roots[selection.keep]))
                .collect();
            for selection in &groups {
                if worker.trash_cancelled() {
                    break;
                }
                worker.move_group(
                    selection,
                    &kept_paths,
                    &kept_roots,
                    &root,
                    library.as_ref(),
                    &trash,
                );
            }
        });
        let server = Arc::clone(self);
        tokio::spawn(async move {
            let state = match task.await {
                Ok(()) => SearchState::Done,
                Err(error) => {
                    tracing::error!(scan, %error, "Duplicate trash worker failed");
                    SearchState::Failed
                }
            };
            server.start_scan(false);
            let mut slot = server.dupes.lock().unwrap();
            let search = slot.as_mut().unwrap();
            if let (
                SearchState::Trashing {
                    done,
                    total,
                    cancelled: true,
                },
                Some(report),
            ) = (&search.state, &mut search.report)
            {
                report.stopped = done < total;
            }
            search.state = state;
            let _ = server.dupes_events.send(());
            drop(slot);
            server.tag_queue.wake();
        });
        Ok(())
    }

    fn trash_cancelled(&self) -> bool {
        matches!(
            self.dupes.lock().unwrap().as_ref().unwrap().state,
            SearchState::Trashing {
                cancelled: true,
                ..
            }
        )
    }

    fn move_group(
        &self,
        selection: &TrashGroup,
        kept_paths: &HashSet<&str>,
        kept_roots: &HashSet<PathBuf>,
        root: &Path,
        library: Option<&Library>,
        trash: &dyn Fn(&Path) -> io::Result<()>,
    ) {
        let TrashGroup { group, keep, songs } = selection;
        let keep = *keep;
        let mut directories = vec![HashSet::new(); group.roots.len()];
        for &index in songs {
            if self.trash_cancelled() {
                return;
            }
            let song = &group.songs[index];
            let copies: Vec<_> = {
                let search = self.dupes.lock().unwrap();
                let removed = &search.as_ref().unwrap().removed;
                song.paths
                    .iter()
                    .enumerate()
                    .filter(|(_, path)| !removed.contains(*path))
                    .collect()
            };
            if copies.len() < 2 {
                self.finish_trash_song();
                continue;
            }
            let kept_path = &song.paths[keep];
            let kept = copies
                .iter()
                .any(|&(index, _)| index == keep)
                .then(|| VerifiedFile::new(root, kept_path, song))
                .flatten();
            let track = kept.as_ref().and_then(|kept| {
                library?
                    .track_by_path(kept.relative)
                    .inspect_err(|error| tracing::warn!(%error, "Cannot look up kept track"))
                    .ok()
                    .flatten()
            });
            for (index, copy) in copies {
                if index == keep {
                    continue;
                }
                if self.trash_cancelled() {
                    return;
                }
                let result = match &kept {
                    _ if kept_paths.contains(copy.as_str()) => Err("kept by another group"),
                    Some(kept) if kept_path != copy && kept.unchanged() => {
                        VerifiedFile::new(root, copy, song)
                            .ok_or("copy changed or unavailable")
                            .and_then(|copy| self.move_song(&copy, kept, track.as_ref(), trash))
                    }
                    _ => Err("kept file changed or unavailable"),
                };
                let mut search = self.dupes.lock().unwrap();
                let search = search.as_mut().unwrap();
                let report = search.report.as_mut().unwrap();
                match result {
                    Ok(()) => {
                        search.removed.insert(copy.clone());
                        report.moved += 1;
                        if let Some(parent) = root.join(copy).parent() {
                            directories[index].insert(parent.to_owned());
                        }
                    }
                    Err(reason) => report.skipped.push((PathBuf::from(copy), reason)),
                }
            }
            self.finish_trash_song();
        }
        let kept_root = root.join(&group.roots[keep]);
        for (copy_root, directories) in group.roots.iter().zip(directories) {
            self.move_companions(
                root,
                &kept_root,
                kept_roots,
                &root.join(copy_root),
                directories,
                trash,
            );
        }
    }

    fn finish_trash_song(&self) {
        let mut search = self.dupes.lock().unwrap();
        if let SearchState::Trashing { done, .. } = &mut search.as_mut().unwrap().state {
            *done += 1;
        }
    }

    fn copy_in_use(&self, copy: &str) -> bool {
        let _transition = self.transitions.lock().unwrap();
        let mut state = self.state.lock().unwrap();
        let _callback = self.sync_output(&mut state);
        state.player.uses_path(copy)
    }

    pub(super) fn move_song(
        &self,
        copy: &VerifiedFile<'_>,
        kept: &VerifiedFile<'_>,
        track: Option<&Track>,
        trash: &dyn Fn(&Path) -> io::Result<()>,
    ) -> std::result::Result<(), &'static str> {
        if copy.path == kept.path || !kept.unchanged() {
            return Err("kept file changed or unavailable");
        }
        if same_file(&copy.metadata, &kept.metadata) {
            return Err("same file as the kept one");
        }
        if self.copy_in_use(copy.relative) {
            return Err("in use");
        }

        let access = self.playlists.access.lock().unwrap();
        self.playlists
            .replace_path(&self.music_dir, copy.relative, kept.relative, &self.events)
            .map_err(|error| error.1)?;

        // Keep playback from starting the copy between the final check and the move.
        let transition = self.transitions.lock().unwrap();
        {
            let mut state = self.state.lock().unwrap();
            let _callback = self.sync_output(&mut state);
            if state.player.uses_path(copy.relative) {
                return Err("in use");
            }
            if state.player.queue_paths().any(|path| path == copy.relative) {
                let track = track.ok_or("kept track missing from library")?;
                state
                    .player
                    .replace_path(copy.relative, track, &self.events)
                    .map_err(|error| error.1)?;
            }
        }
        if !kept.unchanged() {
            return Err("kept file changed or unavailable");
        }
        if !copy.unchanged() {
            return Err("copy changed or unavailable");
        }
        // ponytail: A stalled gio blocks playback control. Add a timeout on the child if needed.
        // Release both locks before propagating a trash worker panic.
        let result = panic::catch_unwind(AssertUnwindSafe(|| move_to_trash(&copy.path, trash)));
        drop(transition);
        drop(access);
        result.unwrap_or_else(|error| panic::resume_unwind(error))
    }

    fn move_companions(
        &self,
        root: &Path,
        kept_root: &Path,
        kept_roots: &HashSet<PathBuf>,
        copy_root: &Path,
        directories: HashSet<PathBuf>,
        trash: &dyn Fn(&Path) -> io::Result<()>,
    ) {
        if self.trash_cancelled() || directories.is_empty() || !real_dir(kept_root) {
            return;
        }
        let mut companions = HashSet::new();
        let mut cleanup = HashSet::new();
        for dir in directories {
            if cleanup.contains(&dir)
                || (kept_root.starts_with(copy_root) && dir.starts_with(kept_root))
            {
                continue;
            }
            let ancestors = || dir.ancestors().take_while(|dir| dir.starts_with(copy_root));
            let mut subtree = None;
            for ancestor in ancestors() {
                if kept_root.starts_with(ancestor) {
                    break;
                }
                let Some(entries) = companion_tree(ancestor) else {
                    break;
                };
                subtree = Some(entries);
            }
            if let Some((dirs, files)) = subtree {
                companions.extend(files);
                cleanup.extend(dirs);
                cleanup.extend(ancestors().map(Path::to_owned));
            }
        }
        for path in companions {
            if self.trash_cancelled() {
                return;
            }
            // Another group in the batch may keep this folder, so its artwork stays too.
            if path
                .ancestors()
                .any(|dir| dir != kept_root && kept_roots.contains(dir))
            {
                continue;
            }
            let kept = kept_root.join(path.strip_prefix(copy_root).unwrap());
            if identical_files(&path, &kept)
                && let Err(reason) = move_to_trash(&path, trash)
            {
                let relative = path.strip_prefix(root).unwrap_or(&path);
                self.dupes
                    .lock()
                    .unwrap()
                    .as_mut()
                    .unwrap()
                    .report
                    .as_mut()
                    .unwrap()
                    .skipped
                    .push((relative.to_owned(), reason));
            }
        }
        let mut cleanup: Vec<_> = cleanup.into_iter().collect();
        cleanup.sort_unstable_by_key(|dir| std::cmp::Reverse(dir.components().count()));
        for dir in cleanup {
            if dir != root && !kept_root.starts_with(&dir) && real_dir(&dir) {
                let _ = fs::remove_dir(dir);
            }
        }
    }
}

pub(super) fn companion_tree(dir: &Path) -> Option<(Vec<PathBuf>, Vec<PathBuf>)> {
    let mut dirs = vec![dir.to_owned()];
    let mut files = Vec::new();
    let mut next = 0;
    while let Some(dir) = dirs.get(next) {
        if !real_dir(dir) {
            return None;
        }
        for entry in fs::read_dir(dir).ok()? {
            let entry = entry.ok()?;
            let kind = entry.file_type().ok()?;
            let path = entry.path();
            if kind.is_dir() {
                dirs.push(path);
            } else if kind.is_file()
                && path
                    .extension()
                    .and_then(|ext| ext.to_str())
                    .is_some_and(|ext| {
                        [
                            "jpg", "jpeg", "png", "gif", "webp", "bmp", "txt", "log", "cue", "m3u",
                            "m3u8", "accurip", "ffp", "md5", "sfv", "nfo", "htm", "html", "ini",
                            "pdf", "db",
                        ]
                        .iter()
                        .any(|allowed| ext.eq_ignore_ascii_case(allowed))
                    })
            {
                fs::File::open(&path).ok()?;
                files.push(path);
            } else {
                return None;
            }
        }
        next += 1;
    }
    Some((dirs, files))
}

fn same_file(_source: &Metadata, _target: &Metadata) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        (_source.dev(), _source.ino()) == (_target.dev(), _target.ino())
    }
    #[cfg(not(unix))]
    false
}

pub(super) fn real_dir(path: &Path) -> bool {
    path.symlink_metadata()
        .is_ok_and(|metadata| metadata.is_dir())
        && path.canonicalize().is_ok_and(|canonical| canonical == path)
}

/// File times come from a clock that advances in ticks, and some file systems keep them in
/// whole seconds: this close to the scan's start they cannot tell before from after.
const RACY: Duration = Duration::from_secs(2);

/// Whether the file still has the content the scan hashed. Its times decide when they are
/// clearly before or after the scan's start; in between the file is hashed again.
fn still_identical(path: &Path, song: &dupes::Song, since: SystemTime) -> bool {
    let Ok(Some(metadata)) = dupes::file_metadata(path) else {
        return false;
    };
    let Ok(modified) = metadata.modified() else {
        return false;
    };
    #[cfg(unix)]
    let changed = {
        use std::os::unix::fs::MetadataExt;
        let ctime = Duration::new(metadata.ctime().max(0) as u64, metadata.ctime_nsec() as u32);
        modified.max(UNIX_EPOCH + ctime)
    };
    #[cfg(not(unix))]
    let changed = modified;
    if metadata.len() != song.size || changed > since + RACY {
        false
    } else if changed + RACY <= since {
        true
    } else {
        dupes::hash_file(path).is_ok_and(|hash| hash == song.hash)
    }
}

pub(super) fn identical_files(path: &Path, kept: &Path) -> bool {
    let files = || -> Option<bool> {
        let source = dupes::file_metadata(path).ok()??;
        let target = dupes::file_metadata(kept).ok()??;
        Some(
            source.len() == target.len()
                && !same_file(&source, &target)
                && dupes::hash_file(path).ok()? == dupes::hash_file(kept).ok()?
                && unchanged(kept, &target)
                && unchanged(path, &source),
        )
    };
    path != kept && files() == Some(true)
}

#[cfg(not(any(windows, target_os = "macos")))]
pub(super) fn trash_path(path: &Path) -> io::Result<()> {
    let output = std::process::Command::new("gio")
        .arg("trash")
        .arg("--")
        .arg(path)
        .output()?;
    if output.status.success() {
        Ok(())
    } else {
        Err(io::Error::other(format!(
            "gio trash exited with {}: {}",
            output.status,
            String::from_utf8_lossy(&output.stderr).trim(),
        )))
    }
}

#[cfg(target_os = "macos")]
pub(super) fn trash_path(path: &Path) -> io::Result<()> {
    use trash::macos::{DeleteMethod, TrashContextExtMacos};

    let mut context = trash::TrashContext::new();
    context.set_delete_method(DeleteMethod::NsFileManager);
    context.delete(path).map_err(io::Error::other)
}

#[cfg(windows)]
pub(super) fn trash_path(path: &Path) -> io::Result<()> {
    trash::delete(path).map_err(io::Error::other)
}

pub(super) fn move_to_trash(
    path: &Path,
    trash: &dyn Fn(&Path) -> io::Result<()>,
) -> std::result::Result<(), &'static str> {
    if let Err(error) = trash(path) {
        tracing::warn!(path = %path.display(), %error, "Cannot trash duplicate file");
        return Err("trash failed");
    }
    match path.symlink_metadata() {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        _ => Err("could not confirm file was moved"),
    }
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use crate::mpd::{OutputConfig, ServerPaths, create_server};
    use std::{sync::mpsc, time::Duration};
    use tempfile::TempDir;

    pub(in crate::mpd) struct Fixture {
        pub(in crate::mpd) server: Arc<Server>,
        pub(in crate::mpd) music: PathBuf,
        pub(in crate::mpd) playlists: PathBuf,
        pub(in crate::mpd) trash: PathBuf,
        _temp: TempDir,
    }

    pub(in crate::mpd) fn write(path: &Path, contents: impl AsRef<[u8]>) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, contents).unwrap();
    }

    impl Fixture {
        pub(in crate::mpd) fn new(songs: &[(&str, u32)]) -> Self {
            let temp = tempfile::tempdir().unwrap();
            let music = temp.path().canonicalize().unwrap().join("music");
            let trash = temp.path().join("trash");
            let playlists = temp.path().join("playlists");
            for &(path, length) in songs {
                let mut wav = b"RIFF".to_vec();
                wav.extend((36 + length).to_le_bytes());
                wav.extend(b"WAVEfmt \x10\0\0\0\x01\0\x01\0");
                wav.extend(8_000_u32.to_le_bytes());
                wav.extend(16_000_u32.to_le_bytes());
                wav.extend(b"\x02\0\x10\0data");
                wav.extend(length.to_le_bytes());
                wav.resize(44 + length as usize, 0);
                write(&music.join(path), wav);
            }
            let db_path = temp.path().join("library.db");
            let mut library = Library::open(&db_path, &music).unwrap();
            library.update().unwrap();
            let server = create_server(
                library,
                ServerPaths {
                    db_path,
                    music_dir: music.clone(),
                    playlist_dir: playlists.clone(),
                    config_path: None,
                    metadata: Box::new(
                        crate::musicbrainz::Client::new(&Default::default()).unwrap(),
                    ),
                },
                None,
                OutputConfig::Null.into(),
                None,
            )
            .unwrap();
            let groups = server.find_dupes(&Progress::default()).unwrap().unwrap();
            *server.dupes.lock().unwrap() = Some(Search::new(1, SearchState::Done, groups));
            Self {
                server,
                music,
                trash,
                playlists,
                _temp: temp,
            }
        }

        pub(in crate::mpd) fn rename_to_trash(&self) -> impl Fn(&Path) -> io::Result<()> + use<> {
            let root = self.music.clone();
            let trash = self.trash.clone();
            move |path| {
                let target = trash.join(path.strip_prefix(&root).unwrap());
                fs::create_dir_all(target.parent().unwrap())?;
                fs::rename(path, target)
            }
        }

        fn listing(&self) -> String {
            let mut out = Vec::new();
            self.server.list_dupes(&mut out);
            String::from_utf8(out).unwrap()
        }

        fn songs(&self, group: &str) -> String {
            let mut out = Vec::new();
            self.server
                .list_dupe_songs(&args(&["1", group]), &mut out)
                .unwrap();
            String::from_utf8(out).unwrap()
        }

        pub(in crate::mpd) fn command(&self, command: &str, values: &[&str]) -> String {
            let mut out = String::new();
            self.server
                .command(command, &args(values), true, &mut out)
                .unwrap();
            out
        }

        async fn wait(&self) {
            let mut dupes = self.server.dupes_events.subscribe();
            let mut events = self.server.events.subscribe();
            tokio::time::timeout(Duration::from_secs(5), async {
                loop {
                    let busy = self
                        .server
                        .dupes
                        .lock()
                        .unwrap()
                        .as_ref()
                        .unwrap()
                        .busy()
                        .is_err();
                    if !busy {
                        break;
                    }
                    dupes.changed().await.unwrap();
                }
                while self.server.state.lock().unwrap().scanning {
                    events.recv().await.unwrap();
                }
            })
            .await
            .unwrap();
        }

        async fn run(&self, keep: &str) {
            self.server
                .start_trash_group(&args(&["1", "0", keep]), self.rename_to_trash())
                .unwrap();
            self.wait().await;
        }
    }

    pub(in crate::mpd) fn args(values: &[&str]) -> Vec<String> {
        values.iter().map(|value| (*value).to_owned()).collect()
    }

    #[tokio::test]
    async fn trash_nested_copies_and_companions_in_both_directions() {
        for (keep, kept, copy, link) in [
            ("0", "X", "X/X", false),
            ("1", "X/X", "X", false),
            #[cfg(unix)]
            ("0", "X", "X/X", true),
        ] {
            let fixture = Fixture::new(&[("X/one.wav", 16), ("X/X/one.wav", 16)]);
            let kept = fixture.music.join(kept);
            let copy = fixture.music.join(copy);
            write(&kept.join("art/deep/cover.jpg"), b"same");
            write(&copy.join("art/deep/cover.jpg"), b"same");
            write(&copy.join("notes/only-here.log"), b"preserve");
            if keep == "1" {
                write(&kept.join("guard.log"), b"same");
                write(&kept.join("X/guard.log"), b"same");
            }
            #[cfg(unix)]
            if link {
                std::os::unix::fs::symlink(kept.join("art"), copy.join("link")).unwrap();
            }
            fixture.run(keep).await;

            assert!(kept.join("one.wav").is_file());
            assert!(kept.join("art/deep/cover.jpg").is_file());
            let blocked = keep == "1" || link;
            assert_eq!(copy.join("art/deep/cover.jpg").is_file(), blocked);
            assert_eq!(copy.join("art").exists(), blocked);
            assert!(!copy.join("one.wav").exists());
            assert!(copy.join("notes/only-here.log").is_file());
            if keep == "1" {
                assert!(kept.join("guard.log").is_file());
                assert!(kept.join("X/guard.log").is_file());
            }
            assert_eq!(fixture.listing(), "scan: 1\nstate: done\nmoved: 1\n");
        }
    }

    #[tokio::test]
    async fn trash_disc_companions_only_from_finished_subtrees() {
        for wma in [false, true] {
            let fixture = Fixture::new(&[
                ("A/Disc 1/one.wav", 16),
                ("B/Disc 1/one.wav", 16),
                ("A/Disc 2/two.wav", 32),
                ("B/Disc 2/two.wav", 32),
            ]);
            for album in ["A", "B"] {
                for cover in ["Cover.JPG", "Disc 1/cover.jpg"] {
                    write(&fixture.music.join(album).join(cover), b"same");
                }
                if wma {
                    write(&fixture.music.join(album).join("Disc 1/other.wma"), b"same");
                }
            }

            fixture.run("0").await;

            assert!(!fixture.music.join("B/Disc 1/one.wav").exists());
            assert!(!fixture.music.join("B/Disc 2").exists());
            for cover in ["Cover.JPG", "Disc 1/cover.jpg"] {
                assert_eq!(fixture.music.join("B").join(cover).is_file(), wma);
                assert_eq!(fixture.trash.join("B").join(cover).is_file(), !wma);
            }
            assert_eq!(fixture.music.join("B/Disc 1/other.wma").is_file(), wma);
            assert_eq!(fixture.music.join("B").exists(), wma);
        }
    }

    #[tokio::test]
    async fn trash_loose_song_preserves_sibling_folders() {
        let fixture = Fixture::new(&[("one.wav", 16), ("A/one.wav", 16)]);
        for folder in ["other", "A/other"] {
            write(&fixture.music.join(folder).join("cover.jpg"), b"same");
        }
        fs::create_dir(fixture.music.join("empty")).unwrap();

        fixture.run("1").await;

        assert!(!fixture.music.join("one.wav").exists());
        assert!(fixture.music.join("A/one.wav").is_file());
        assert!(fixture.music.join("other/cover.jpg").is_file());
        assert!(fixture.music.join("empty").is_dir());
    }

    #[tokio::test]
    async fn trash_continues_after_failure_and_preserves_group_indices() {
        let fixture = Fixture::new(&[
            ("A/one.wav", 16),
            ("B/one.wav", 16),
            ("C/one.wav", 16),
            ("A/two.wav", 32),
            ("B/two.wav", 32),
            ("C/two.wav", 32),
            ("D/other.wav", 8),
            ("E/other.wav", 8),
        ]);
        let rename = fixture.rename_to_trash();
        fixture
            .server
            .start_trash_group(&args(&["1", "0", "0"]), move |path| {
                if path.ends_with("C/one.wav") {
                    return Err(io::Error::other("injected failure"));
                }
                rename(path)
            })
            .unwrap();
        fixture.wait().await;
        assert!(
            fixture.listing().contains(
                "moved: 3\nskipped: C/one.wav\nreason: trash failed\ngroup: 0\nsongs: 1\n",
            )
        );
        assert_eq!(
            fixture.songs("0"),
            "size: 60\ncopy: A/one.wav\ncopy: C/one.wav\n"
        );
        assert!(fixture.music.join("C/one.wav").is_file());
        assert!(!fixture.music.join("B").exists());
        assert!(!fixture.music.join("C/two.wav").exists());

        fixture.run("0").await;
        assert!(
            fixture
                .listing()
                .starts_with("scan: 1\nstate: done\nmoved: 1\ngroup: 1\n")
        );
        assert_eq!(
            fixture.songs("1"),
            "size: 52\ncopy: D/other.wav\ncopy: E/other.wav\n"
        );
        assert!(fixture.music.join("A/one.wav").is_file());
        assert!(fixture.music.join("A/two.wav").is_file());
        assert!(!fixture.music.join("C").exists());
    }

    #[tokio::test]
    async fn trash_skips_changed_copies_and_changed_or_missing_kept_files() {
        let fixture = Fixture::new(&[
            ("A/one.wav", 16),
            ("B/one.wav", 16),
            ("C/one.wav", 16),
            ("A/two.wav", 32),
            ("B/two.wav", 32),
            ("C/two.wav", 32),
            ("A/three.wav", 48),
            ("B/three.wav", 48),
            ("C/three.wav", 48),
        ]);
        for changed in ["B/one.wav", "A/two.wav"] {
            let path = fixture.music.join(changed);
            let mut bytes = fs::read(&path).unwrap();
            *bytes.last_mut().unwrap() = 1;
            fs::write(path, bytes).unwrap();
        }
        fs::remove_file(fixture.music.join("A/three.wav")).unwrap();

        fixture.run("0").await;
        let listing = fixture.listing();
        assert!(listing.contains("moved: 1\n"));
        assert!(listing.contains("skipped: B/one.wav\nreason: copy changed or unavailable\n"));
        for copy in ["B/two.wav", "C/two.wav", "B/three.wav", "C/three.wav"] {
            assert!(listing.contains(&format!(
                "skipped: {copy}\nreason: kept file changed or unavailable\n"
            )));
            assert!(fixture.music.join(copy).is_file());
        }
        assert!(fixture.music.join("B/one.wav").is_file());
        assert!(fixture.trash.join("C/one.wav").is_file());
    }

    #[tokio::test]
    async fn trash_rewrites_playlist_and_queue_entries_but_skips_loaded_song() {
        let fixture = Fixture::new(&[
            ("A/one.wav", 16),
            ("B/one.wav", 16),
            ("A/two.wav", 32_000),
            ("B/two.wav", 32_000),
        ]);
        let list = fixture.playlists.join("mixed.m3u");
        write(&fixture.music.join("A/cover.jpg"), b"same");
        write(&fixture.music.join("B/cover.jpg"), b"same");
        let absolute = fixture.music.join("B/one.wav");
        write(
            &list,
            format!(
                "# B/one.wav\r\nB/one.wav\r\n\n{}\nB/two.wav\nother.wav\nB/one.wav",
                absolute.display()
            ),
        );
        #[cfg(unix)]
        use std::os::unix::fs::PermissionsExt;
        #[cfg(unix)]
        fs::set_permissions(&list, fs::Permissions::from_mode(0o664)).unwrap();
        let untouched = fixture.playlists.join("other.m3u");
        write(&untouched, "# B/one.wav\nA/one.wav");
        let unchanged = fs::metadata(&untouched).unwrap().modified().unwrap();
        fixture.command("add", &["B/one.wav"]);
        fixture.command("add", &["B/one.wav"]);
        fixture.command("add", &["B/two.wav"]);
        fixture.command("play", &["2"]);
        fixture.command("pause", &["1"]);
        let previous = fixture.command("playlistinfo", &[]);
        let version = || {
            let status = fixture.command("status", &[]);
            status
                .lines()
                .find_map(|line| line.strip_prefix("playlist: "))
                .unwrap()
                .parse::<u64>()
                .unwrap()
        };
        let old_version = version();
        let mut events = fixture.server.events.subscribe();

        fixture.run("0").await;

        assert_eq!(
            fixture.command("playlistinfo", &[]),
            previous.replace("B/one.wav", "A/one.wav")
        );
        assert_eq!(version(), old_version + 1);
        assert_eq!(
            fs::read_to_string(&list).unwrap(),
            format!(
                "# B/one.wav\r\nA/one.wav\r\n\n{}\nB/two.wav\nother.wav\nA/one.wav",
                fixture.music.join("A/one.wav").display(),
            )
        );
        #[cfg(unix)]
        assert_eq!(
            fs::metadata(&list).unwrap().permissions().mode() & 0o777,
            0o664
        );
        assert_eq!(
            fs::metadata(untouched).unwrap().modified().unwrap(),
            unchanged
        );
        assert!(
            fixture
                .listing()
                .contains("skipped: B/two.wav\nreason: in use\n")
        );
        assert!(fixture.music.join("B/two.wav").is_file());
        assert!(fixture.music.join("B/cover.jpg").is_file());
        let events: Vec<_> = std::iter::from_fn(|| events.try_recv().ok()).collect();
        assert_eq!(
            events
                .iter()
                .filter(|&&event| event == "stored_playlist")
                .count(),
            1
        );
        assert_eq!(
            events.iter().filter(|&&event| event == "playlist").count(),
            1
        );
    }

    #[tokio::test]
    async fn trash_requires_playlist_update_and_move_confirmation() {
        let fixture = Fixture::new(&[("A/one.wav", 16), ("B/one.wav", 16)]);
        let playlist = fixture.playlists.join("mix.m3u");
        write(&playlist, [0xff]);
        fixture.run("0").await;
        assert!(
            fixture
                .listing()
                .contains("moved: 0\nskipped: B/one.wav\nreason: playlist operation failed\n",)
        );
        assert!(fixture.music.join("B/one.wav").is_file());

        write(&playlist, "B/one.wav\n");
        fixture
            .server
            .start_trash_group(&args(&["1", "0", "0"]), |_| Ok(()))
            .unwrap();
        fixture.wait().await;
        assert!(
            fixture.listing().contains(
                "moved: 0\nskipped: B/one.wav\nreason: could not confirm file was moved\n",
            )
        );
        assert!(fixture.music.join("B/one.wav").is_file());
        assert_eq!(fs::read_to_string(playlist).unwrap(), "A/one.wav\n");
    }

    #[tokio::test]
    async fn trash_all_validates_before_moving_any_file() {
        let fixture = Fixture::new(&[
            ("A/one.wav", 16),
            ("B/one.wav", 16),
            ("C/two.wav", 32),
            ("D/two.wav", 32),
        ]);
        let before = fixture.listing();
        for (values, code, message) in [
            (&["1"][..], 2, "missing duplicate group:keep pair"),
            (&["2", "0:0"], 50, "no such finished duplicate search"),
            (&["1", "0:0", "1"], 2, "expected duplicate group:keep pair"),
            (&["1", "0:0", "1:0:1"], 2, "invalid number"),
            (&["1", "0:0", "2:0"], 50, "no such duplicate group"),
            (&["1", "0:0", "1:2"], 2, "no such duplicate root"),
            (
                &["1", "0:0", "0:1"],
                2,
                "duplicate group given more than once",
            ),
        ] {
            let mut out = Vec::new();
            fixture
                .server
                .start_trash_all(&args(values), fixture.rename_to_trash())
                .unwrap_err()
                .ack(&mut out, 0, "mcat_dupes_trash_all");
            assert_eq!(
                String::from_utf8(out).unwrap(),
                format!("ACK [{code}@0] {{mcat_dupes_trash_all}} {message}\n")
            );
            assert_eq!(fixture.listing(), before);
            assert!(!fixture.trash.exists());
        }
    }

    #[tokio::test]
    async fn trash_all_accumulates_progress_and_report() {
        let fixture = Fixture::new(&[
            ("A/one.wav", 128),
            ("B/one.wav", 128),
            ("C/two.wav", 32),
            ("D/two.wav", 32),
            ("C/three.wav", 48),
            ("D/three.wav", 48),
        ]);
        let (resume, wait) = mpsc::channel();
        let entered = Arc::new(tokio::sync::Notify::new());
        let notify = Arc::clone(&entered);
        let rename = fixture.rename_to_trash();
        fixture
            .server
            .start_trash_all(&args(&["1", "0:0", "1:1"]), move |path| {
                if path.ends_with("C/three.wav") {
                    notify.notify_one();
                    wait.recv_timeout(Duration::from_secs(5)).unwrap();
                    return Err(io::Error::other("injected failure"));
                }
                rename(path)
            })
            .unwrap();
        tokio::time::timeout(Duration::from_secs(5), entered.notified())
            .await
            .unwrap();
        assert!(
            fixture
                .listing()
                .starts_with("scan: 1\nstate: trashing\ndone: 1\ntotal: 3\n")
        );
        resume.send(()).unwrap();
        fixture.wait().await;
        assert!(fixture.listing().starts_with(
            "scan: 1\nstate: done\nmoved: 2\nskipped: C/three.wav\nreason: trash failed\n"
        ));
        for path in ["B/one.wav", "C/two.wav"] {
            assert!(fixture.trash.join(path).is_file());
        }
        for path in ["A/one.wav", "D/two.wav", "C/three.wav", "D/three.wav"] {
            assert!(fixture.music.join(path).is_file());
        }
    }

    #[tokio::test]
    async fn trash_all_preserves_kept_copies_in_overlapping_groups() {
        let fixture = Fixture::new(&[
            ("A/one.wav", 16),
            ("B/one.wav", 16),
            ("C/one.wav", 16),
            ("D/one.wav", 16),
        ]);
        {
            let mut search = fixture.server.dupes.lock().unwrap();
            let search = search.as_mut().unwrap();
            let song = &search.groups[0].songs[0];
            let groups = [&[0, 1, 2][..], &[1, 2], &[0, 2, 3]]
                .into_iter()
                .map(|indices| {
                    Arc::new(Group {
                        roots: indices
                            .iter()
                            .map(|&i| search.groups[0].roots[i].clone())
                            .collect(),
                        songs: vec![dupes::Song {
                            size: song.size,
                            hash: song.hash,
                            paths: indices.iter().map(|&i| song.paths[i].clone()).collect(),
                        }],
                    })
                })
                .collect();
            search.groups = groups;
        }
        fixture
            .server
            .start_trash_all(
                &args(&["1", "0:0", "1:1", "2:1"]),
                fixture.rename_to_trash(),
            )
            .unwrap();
        fixture.wait().await;
        assert!(fixture.listing().starts_with(concat!(
            "scan: 1\nstate: done\nmoved: 2\n",
            "skipped: C/one.wav\nreason: kept by another group\n",
            "skipped: A/one.wav\nreason: kept by another group\n",
        )));
        for path in ["A/one.wav", "C/one.wav"] {
            assert!(fixture.music.join(path).is_file());
        }
        for path in ["B/one.wav", "D/one.wav"] {
            assert!(fixture.trash.join(path).is_file());
        }
    }

    #[tokio::test]
    async fn trash_all_keeps_artwork_of_folders_kept_by_other_groups() {
        let fixture = Fixture::new(&[
            ("A/one.wav", 16),
            ("B/one.wav", 16),
            ("A/art/two.wav", 32),
            ("C/two.wav", 32),
        ]);
        for cover in ["A/art/cover.jpg", "B/art/cover.jpg", "C/cover.jpg"] {
            write(&fixture.music.join(cover), b"same");
        }
        let pairs: Vec<_> = {
            let search = fixture.server.dupes.lock().unwrap();
            let groups = &search.as_ref().unwrap().groups;
            assert_eq!(groups.len(), 2);
            groups
                .iter()
                .enumerate()
                .map(|(index, group)| {
                    let keep = group
                        .roots
                        .iter()
                        .position(|root| root == "A" || root == "C")
                        .unwrap();
                    format!("{index}:{keep}")
                })
                .collect()
        };
        fixture
            .server
            .start_trash_all(
                &args(&["1", &pairs[0], &pairs[1]]),
                fixture.rename_to_trash(),
            )
            .unwrap();
        fixture.wait().await;
        assert!(
            fixture
                .listing()
                .starts_with("scan: 1\nstate: done\nmoved: 2\n")
        );
        assert!(fixture.music.join("A/art/cover.jpg").is_file());
        assert!(fixture.trash.join("A/art/two.wav").is_file());
        assert!(fixture.trash.join("B/art/cover.jpg").is_file());
    }

    #[tokio::test]
    async fn trash_all_cancels_between_files_and_before_later_groups() {
        let fixture = Fixture::new(&[
            ("A/Disc 1/one.wav", 16),
            ("B/Disc 1/one.wav", 16),
            ("C/Disc 1/one.wav", 16),
            ("A/Disc 2/two.wav", 32),
            ("B/Disc 2/two.wav", 32),
            ("C/Disc 2/two.wav", 32),
            ("D/other.wav", 48),
            ("E/other.wav", 48),
        ]);
        for album in ["A", "B", "C"] {
            for cover in ["Disc 1/cover.jpg", "Disc 2/cover.jpg"] {
                write(&fixture.music.join(album).join(cover), b"same");
            }
        }
        let request = |values: &[&str]| {
            fixture
                .server
                .start_trash_group(&args(values), |_| panic!("unexpected move"))
        };
        for (values, ack) in [
            (
                ["0", "0", "0"],
                "ACK [50@0] {mcat_dupes_trash} no such finished duplicate search\n",
            ),
            (
                ["1", "2", "0"],
                "ACK [50@0] {mcat_dupes_trash} no such duplicate group\n",
            ),
            (
                ["1", "0", "3"],
                "ACK [2@0] {mcat_dupes_trash} no such duplicate root\n",
            ),
        ] {
            let mut out = Vec::new();
            request(&values)
                .unwrap_err()
                .ack(&mut out, 0, "mcat_dupes_trash");
            assert_eq!(out, ack.as_bytes());
        }
        let (resume, wait) = mpsc::channel();
        let entered = Arc::new(tokio::sync::Notify::new());
        let notify = Arc::clone(&entered);
        let rename = fixture.rename_to_trash();
        let mut events = fixture.server.dupes_events.subscribe();
        fixture
            .server
            .start_trash_all(&args(&["1", "0:0", "1:0"]), move |path| {
                if path.ends_with("one.wav") {
                    notify.notify_one();
                    wait.recv_timeout(Duration::from_secs(5)).unwrap();
                }
                rename(path)
            })
            .unwrap();
        events.changed().await.unwrap();
        tokio::time::timeout(Duration::from_secs(5), entered.notified())
            .await
            .unwrap();
        assert!(
            fixture
                .listing()
                .starts_with("scan: 1\nstate: trashing\ndone: 0\ntotal: 3\n")
        );
        assert_eq!(fixture.server.start_dupes().unwrap_err().0, 56);
        assert_eq!(request(&["1", "0", "0"]).unwrap_err().0, 56);

        fixture.server.cancel_dupes();
        resume.send(()).unwrap();
        fixture.wait().await;
        assert!(events.has_changed().unwrap());
        assert!(
            fixture
                .listing()
                .starts_with("scan: 1\nstate: done\nmoved: 1\nstopped: 1\n")
        );
        assert_eq!(
            fixture.songs("0"),
            "size: 60\ncopy: A/Disc 1/one.wav\ncopy: C/Disc 1/one.wav\nsize: 76\ncopy: A/Disc 2/two.wav\ncopy: B/Disc 2/two.wav\ncopy: C/Disc 2/two.wav\n"
        );
        assert!(fixture.trash.join("B/Disc 1/one.wav").is_file());
        assert!(fixture.music.join("B/Disc 1/cover.jpg").is_file());
        assert!(fixture.music.join("B/Disc 2/cover.jpg").is_file());
        assert!(fixture.music.join("C/Disc 1/cover.jpg").is_file());
        assert!(fixture.music.join("E/other.wav").is_file());
    }

    #[tokio::test]
    async fn trash_worker_panic_retains_progress_and_allows_search() {
        let fixture = Fixture::new(&[
            ("A/one.wav", 16),
            ("B/one.wav", 16),
            ("A/two.wav", 32),
            ("B/two.wav", 32),
        ]);
        let rename = fixture.rename_to_trash();
        fixture
            .server
            .start_trash_group(&args(&["1", "0", "0"]), move |path| {
                assert!(!path.ends_with("B/two.wav"), "injected panic");
                rename(path)
            })
            .unwrap();
        fixture.wait().await;
        assert!(
            fixture
                .listing()
                .starts_with("scan: 1\nstate: failed\nmoved: 1\ngroup: 0\nsongs: 1\n")
        );
        assert!(fixture.music.join("B/two.wav").is_file());
        fixture.command("playlistinfo", &[]);
        assert!(fixture.server.playlist("listplaylists", &[]).is_ok());
        fixture.server.start_dupes().unwrap();
        fixture.wait().await;
        assert!(
            fixture
                .listing()
                .contains("state: done\ngroup: 0\nsongs: 1\n")
        );
    }
}
