use std::{
    collections::{HashMap, HashSet},
    fs::File,
    io::{self, Read},
    path::{Component, Path},
    sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering::Relaxed},
    thread,
};

use sha2::{Digest, Sha256};

#[derive(Debug, PartialEq, Eq)]
pub struct Song {
    pub size: u64,
    pub hash: [u8; 32],
    /// Library-relative paths in the same order as the group's roots.
    pub paths: Vec<String>,
}

#[derive(Debug, PartialEq, Eq)]
pub struct Group {
    pub roots: Vec<String>,
    pub songs: Vec<Song>,
}

impl Group {
    pub fn reclaimable_bytes(&self) -> u64 {
        self.songs
            .iter()
            .map(|song| song.size * (song.paths.len() as u64 - 1))
            .sum()
    }
}

#[derive(Default)]
pub struct Progress {
    done: AtomicU64,
    total: AtomicU64,
    cancel: AtomicBool,
}

impl Progress {
    /// Bytes read so far.
    pub fn done(&self) -> u64 {
        self.done.load(Relaxed)
    }

    /// Bytes scheduled for hashing.
    pub fn total(&self) -> u64 {
        self.total.load(Relaxed)
    }

    pub fn cancel(&self) {
        self.cancel.store(true, Relaxed);
    }

    fn cancelled(&self) -> bool {
        self.cancel.load(Relaxed)
    }
}

/// Finds byte-identical copies among library-relative paths. Returns `None` if cancelled.
pub fn find(root: &Path, paths: &[String], progress: &Progress) -> io::Result<Option<Vec<Group>>> {
    progress.done.store(0, Relaxed);
    progress.total.store(0, Relaxed);
    if progress.cancelled() {
        return Ok(None);
    }
    let root = root.canonicalize()?;
    let mut seen = HashSet::new();
    let mut by_size = HashMap::<u64, Vec<&str>>::new();
    for path in paths {
        if progress.cancelled() {
            return Ok(None);
        }
        let relative = Path::new(path);
        if relative.components().next().is_none()
            || !relative
                .components()
                .all(|c| matches!(c, Component::Normal(_)))
        {
            continue;
        }
        match file_metadata(&root.join(relative)) {
            Ok(Some(metadata)) if metadata.len() != 0 => {
                #[cfg(unix)]
                let identity = {
                    use std::os::unix::fs::MetadataExt;
                    (metadata.dev(), metadata.ino())
                };
                #[cfg(not(unix))]
                let identity = relative;
                if seen.insert(identity) {
                    by_size.entry(metadata.len()).or_default().push(path);
                }
            }
            Ok(_) => {}
            Err(error) => tracing::warn!(path, %error, "Skipping unavailable duplicate candidate"),
        }
    }

    let candidates: Vec<_> = by_size
        .into_iter()
        .filter(|(_, paths)| paths.len() > 1)
        .flat_map(|(size, paths)| paths.into_iter().map(move |path| (size, path)))
        .collect();
    progress
        .total
        .store(candidates.iter().map(|(size, _)| size).sum(), Relaxed);

    let next = AtomicUsize::new(0);
    let hashed = thread::scope(|scope| {
        let workers: Vec<_> = (0..4)
            .map(|_| {
                scope.spawn(|| {
                    let mut hashed = Vec::new();
                    while !progress.cancelled() {
                        let Some(&(size, path)) = candidates.get(next.fetch_add(1, Relaxed)) else {
                            break;
                        };
                        let absolute = root.join(path);
                        let result = (|| {
                            if file_size(&absolute)? != Some(size) {
                                return Ok(None);
                            }
                            let (read, hash) = hash(&absolute, Some(progress))?;
                            if read != size {
                                return Err(io::Error::other("file size changed during hashing"));
                            }
                            Ok(Some(hash))
                        })();
                        match result {
                            Ok(Some(hash)) => hashed.push((size, hash, path)),
                            Ok(None) => {}
                            Err(_) if progress.cancelled() => break,
                            Err(error) => tracing::warn!(path, %error, "Skipping unreadable duplicate candidate"),
                        }
                    }
                    hashed
                })
            })
            .collect();
        workers
            .into_iter()
            .flat_map(|worker| worker.join().expect("hash worker panicked"))
            .collect::<Vec<_>>()
    });
    if progress.cancelled() {
        return Ok(None);
    }

    let mut identical = HashMap::<_, Vec<_>>::new();
    for (size, hash, path) in hashed {
        identical.entry((size, hash)).or_default().push(path);
    }
    let mut grouped = HashMap::<_, Vec<_>>::new();
    for ((size, hash), paths) in identical.into_iter().filter(|(_, paths)| paths.len() > 1) {
        let roots = folder_roots(&paths);
        let mut copies: Vec<_> = roots.into_iter().zip(paths).collect();
        if copies
            .iter()
            .enumerate()
            .any(|(i, (root, _))| copies[..i].iter().any(|(other, _)| root == other))
        {
            for (root, path) in &mut copies {
                *root = (*path).to_owned();
            }
        }
        copies.sort_unstable_by(|(a, _), (b, _)| {
            (Path::new(a).components().count(), a.len(), a).cmp(&(
                Path::new(b).components().count(),
                b.len(),
                b,
            ))
        });
        let (roots, paths) = copies
            .into_iter()
            .map(|(root, path)| (root, path.to_owned()))
            .unzip();
        grouped
            .entry(roots)
            .or_default()
            .push(Song { size, hash, paths });
    }

    let mut groups: Vec<_> = grouped
        .into_iter()
        .map(|(roots, mut songs)| {
            songs.sort_unstable_by(|a, b| a.paths[0].cmp(&b.paths[0]));
            Group { roots, songs }
        })
        .collect();
    groups.sort_unstable_by(|a, b| {
        b.reclaimable_bytes()
            .cmp(&a.reclaimable_bytes())
            .then_with(|| a.roots.cmp(&b.roots))
    });
    Ok((!progress.cancelled()).then_some(groups))
}

fn file_size(path: &Path) -> io::Result<Option<u64>> {
    Ok(file_metadata(path)?
        .map(|metadata| metadata.len())
        .filter(|&size| size != 0))
}

/// Returns metadata for a regular file with one link and a canonical path.
pub fn file_metadata(path: &Path) -> io::Result<Option<std::fs::Metadata>> {
    let metadata = path.symlink_metadata()?;
    if !metadata.is_file() {
        return Ok(None);
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if metadata.nlink() != 1 {
            return Ok(None);
        }
    }
    if path.canonicalize()? != path {
        return Ok(None);
    }
    Ok(Some(metadata))
}

pub fn unchanged(path: &Path, before: &std::fs::Metadata) -> bool {
    let Ok(Some(after)) = file_metadata(path) else {
        return false;
    };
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

pub fn hash_file(path: &Path) -> io::Result<[u8; 32]> {
    hash(path, None).map(|(_, hash)| hash)
}

fn hash(path: &Path, progress: Option<&Progress>) -> io::Result<(u64, [u8; 32])> {
    let mut file = File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buffer = [0; 64 * 1024];
    let mut size = 0;
    loop {
        if progress.is_some_and(Progress::cancelled) {
            return Err(io::Error::new(
                io::ErrorKind::Interrupted,
                "duplicate search cancelled",
            ));
        }
        let count = match file.read(&mut buffer) {
            Ok(0) => break,
            Ok(count) => count,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error),
        };
        hasher.update(&buffer[..count]);
        size += count as u64;
        if let Some(progress) = progress {
            progress.done.fetch_add(count as u64, Relaxed);
        }
    }
    Ok((size, hasher.finalize().into()))
}

fn folder_roots(paths: &[&str]) -> Vec<String> {
    let parents: Vec<Vec<_>> = paths
        .iter()
        .map(|path| {
            Path::new(path)
                .parent()
                .expect("relative file path has a parent")
                .components()
                .map(|part| part.as_os_str().to_str().expect("UTF-8 path"))
                .collect()
        })
        .collect();
    let mut stripped = parents[0]
        .iter()
        .rev()
        .enumerate()
        .take_while(|(i, part)| {
            parents
                .iter()
                .all(|p| p.iter().rev().nth(*i) == Some(*part))
        })
        .count();
    let roots = |stripped| {
        parents
            .iter()
            .map(|parent| parent[..parent.len() - stripped].join("/"))
            .collect::<Vec<_>>()
    };
    let initial = roots(stripped);
    if stripped > 0
        && initial.iter().enumerate().any(|(i, root)| {
            initial
                .iter()
                .enumerate()
                .any(|(j, other)| i != j && Path::new(other).starts_with(root))
        })
    {
        // Keep one shared directory when stripping would put copies under overlapping roots.
        stripped -= 1;
        return roots(stripped);
    }
    initial
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn write_files(root: &Path, files: &[(&str, &[u8])]) -> io::Result<Vec<String>> {
        files
            .iter()
            .map(|&(path, data)| {
                let absolute = root.join(path);
                fs::create_dir_all(absolute.parent().unwrap())?;
                fs::write(absolute, data)?;
                Ok(path.to_owned())
            })
            .collect()
    }

    #[test]
    fn groups_duplicate_albums_by_folder() -> io::Result<()> {
        let temp = tempfile::tempdir()?;
        let paths = write_files(
            temp.path(),
            &[
                ("N/Aero/Aero/1991/c.mp3", b"second album"),
                ("N/Aero/1991/c.mp3", b"second album"),
                ("N/Aero/1990/b.mp3", b"track b"),
                ("N/Aero/Aero/1990/b.mp3", b"track b"),
                ("N/Aero/Aero/1990/a.mp3", b"track a"),
                ("N/Aero/1990/a.mp3", b"track a"),
                ("N/racc/JethroTull/1978/a.mp3", b"tull"),
                ("N/Jethro Tull/1978/a.mp3", b"tull"),
                ("N/racc/Alestorm/x/a.mp3", b"ale!"),
                ("N/Alestorm/x/a.mp3", b"ale!"),
            ],
        )?;
        let groups = find(temp.path(), &paths, &Progress::default())?.unwrap();
        assert_eq!(groups.len(), 3);
        assert_eq!(groups[0].roots, ["N/Aero", "N/Aero/Aero"]);
        assert_eq!(groups[1].roots, ["N/Alestorm", "N/racc/Alestorm"]);
        assert_eq!(groups[2].roots, ["N/Jethro Tull", "N/racc/JethroTull"]);
        let songs = &groups[0].songs;
        assert_eq!(songs.len(), 3);
        assert_eq!(
            songs[0].paths,
            ["N/Aero/1990/a.mp3", "N/Aero/Aero/1990/a.mp3"]
        );
        assert_eq!(songs[1].paths[0], "N/Aero/1990/b.mp3");
        assert_eq!(songs[2].paths[0], "N/Aero/1991/c.mp3");
        assert_eq!(
            songs[0].hash,
            hash_file(&temp.path().join(&songs[0].paths[0]))?
        );
        Ok(())
    }

    #[test]
    fn orders_copies_and_skips_missing_empty_and_unique_files() -> io::Result<()> {
        let temp = tempfile::tempdir()?;
        let mut paths = write_files(
            temp.path(),
            &[
                ("a/copy.mp3", b"xyz"),
                ("bb/song.mp3", b"abc"),
                ("z/song.mp3", b"abc"),
                ("a/song.mp3", b"xyz"),
                ("long/c/song.mp3", b"abc"),
                ("other.mp3", b"def"),
                ("empty.mp3", b""),
                ("a/empty.mp3", b""),
                ("unique.mp3", b"unique size"),
            ],
        )?;
        paths.extend(["missing.mp3".to_owned(), "a".to_owned(), paths[5].clone()]);
        let progress = Progress::default();
        let groups = find(temp.path(), &paths, &progress)?.unwrap();
        assert_eq!(groups.len(), 2);
        assert_eq!(groups[0].roots, ["z", "bb", "long/c"]);
        assert_eq!(
            groups[0].songs[0].paths,
            ["z/song.mp3", "bb/song.mp3", "long/c/song.mp3"]
        );
        assert_eq!(groups[1].roots, ["a/copy.mp3", "a/song.mp3"]);
        assert_eq!(groups[1].songs[0].paths, groups[1].roots);
        assert_eq!(progress.done(), 18);
        assert_eq!(progress.total(), 18);
        progress.cancel();
        assert!(find(temp.path(), &paths, &progress)?.is_none());
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn excludes_symbolic_and_hard_links() -> io::Result<()> {
        use std::os::unix::fs::symlink;

        let temp = tempfile::tempdir()?;
        let root = temp.path();
        let mut paths = write_files(
            root,
            &[
                ("a/song.mp3", b"song"),
                ("b/song.mp3", b"song"),
                ("c/song.mp3", b"song"),
            ],
        )?;
        symlink("a/song.mp3", root.join("sym.mp3"))?;
        symlink("b", root.join("sym-dir"))?;
        fs::hard_link(root.join("c/song.mp3"), root.join("hard.mp3"))?;
        paths.extend(["sym.mp3", "sym-dir/song.mp3", "hard.mp3"].map(str::to_owned));
        let groups = find(root, &paths, &Progress::default())?.unwrap();
        assert_eq!(groups.len(), 1);
        assert_eq!(groups[0].roots, ["a", "b"]);
        assert_eq!(groups[0].songs[0].paths, ["a/song.mp3", "b/song.mp3"]);
        Ok(())
    }

    #[test]
    #[ignore = "read-only scan of MCAT_DUPES_ROOT"]
    fn scan_real_library() -> io::Result<()> {
        use crate::library::is_audio;
        use std::path::PathBuf;
        use walkdir::WalkDir;

        let root = PathBuf::from(std::env::var_os("MCAT_DUPES_ROOT").expect("set MCAT_DUPES_ROOT"));
        let mut paths = Vec::new();
        for entry in WalkDir::new(&root).follow_links(false) {
            let entry = entry?;
            if entry.file_type().is_file()
                && is_audio(entry.path())
                && let Some(path) = entry.path().strip_prefix(&root).unwrap().to_str()
            {
                paths.push(path.replace(std::path::MAIN_SEPARATOR, "/"));
            }
        }
        let groups = find(&root, &paths, &Progress::default())?.unwrap();
        let mut copies = 0;
        let mut bytes = 0;
        for group in &groups {
            let reclaimable = group.reclaimable_bytes();
            println!(
                "{} | {} songs | {:.2} MB",
                group.roots.join(" | "),
                group.songs.len(),
                reclaimable as f64 / 1e6
            );
            copies += group.songs.len() * (group.roots.len() - 1);
            bytes += reclaimable;
        }
        println!(
            "{} groups | {copies} extra copies | {bytes} bytes ({:.2} GB)",
            groups.len(),
            bytes as f64 / 1e9
        );
        Ok(())
    }
}
