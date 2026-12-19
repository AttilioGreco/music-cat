use std::{
    io::Write as _,
    sync::Arc,
    time::{SystemTime, UNIX_EPOCH},
};

use mcat_core::dupes::{self, Group, Progress};

use super::{Error, Result, Server, number};

pub(super) const SUBSYSTEM: &str = "mcat_dupes";

pub(super) struct Search {
    id: u64,
    state: SearchState,
}

enum SearchState {
    Scanning(Arc<Progress>),
    Done(Vec<Group>),
    Cancelled,
    Failed,
}

impl Server {
    pub(super) fn start_dupes(self: &Arc<Self>) -> Result<()> {
        let progress = Arc::new(Progress::default());
        let id = {
            let mut search = self.dupes.lock().unwrap();
            if matches!(
                search.as_ref().map(|search| &search.state),
                Some(SearchState::Scanning(_))
            ) {
                return Err(Error(56, "duplicate search already running"));
            }
            let now = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos() as u64;
            let id = search.as_ref().map_or(now, |search| now.max(search.id + 1));
            *search = Some(Search {
                id,
                state: SearchState::Scanning(Arc::clone(&progress)),
            });
            let _ = self.dupes_events.send(());
            id
        };
        let server = Arc::clone(self);
        let worker = Arc::clone(self);
        let task = tokio::task::spawn_blocking(move || worker.find_dupes(&progress));
        tokio::spawn(async move {
            let state = match task.await {
                Ok(Ok(Some(groups))) => SearchState::Done(groups),
                Ok(Ok(None)) => SearchState::Cancelled,
                Ok(Err(error)) => {
                    tracing::error!(scan = id, %error, "Duplicate search failed");
                    SearchState::Failed
                }
                Err(error) => {
                    tracing::error!(scan = id, %error, "Duplicate search worker failed");
                    SearchState::Failed
                }
            };
            let mut search = server.dupes.lock().unwrap();
            *search = Some(Search { id, state });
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
        if let Some(Search {
            state: SearchState::Scanning(progress),
            ..
        }) = &*self.dupes.lock().unwrap()
        {
            progress.cancel();
        }
    }

    pub(super) fn list_dupes(&self, out: &mut Vec<u8>) {
        let search = self.dupes.lock().unwrap();
        let Some(Search { id, state }) = &*search else {
            let _ = writeln!(out, "state: idle");
            return;
        };
        let _ = writeln!(out, "scan: {id}");
        match state {
            SearchState::Scanning(progress) => {
                let _ = write!(
                    out,
                    "state: scanning\ndone: {}\ntotal: {}\n",
                    progress.done(),
                    progress.total()
                );
            }
            SearchState::Done(groups) => {
                let _ = writeln!(out, "state: done");
                for (index, group) in groups.iter().enumerate() {
                    let _ = write!(
                        out,
                        "group: {index}\nsongs: {}\nbytes: {}\n",
                        group.songs.len(),
                        group.reclaimable_bytes()
                    );
                    for root in &group.roots {
                        let _ = writeln!(out, "root: {root}");
                    }
                }
            }
            SearchState::Cancelled => {
                let _ = writeln!(out, "state: cancelled");
            }
            SearchState::Failed => {
                let _ = writeln!(out, "state: failed");
            }
        }
    }

    pub(super) fn list_dupe_songs(&self, args: &[String], out: &mut Vec<u8>) -> Result<()> {
        let scan: u64 = number(&args[0])?;
        let group: usize = number(&args[1])?;
        let search = self.dupes.lock().unwrap();
        let Some(Search {
            state: SearchState::Done(groups),
            ..
        }) = search.as_ref().filter(|search| search.id == scan)
        else {
            return Err(Error(50, "no such finished duplicate search"));
        };
        let group = groups
            .get(group)
            .ok_or(Error(50, "no such duplicate group"))?;
        for song in &group.songs {
            let _ = writeln!(out, "size: {}", song.size);
            for path in &song.paths {
                let _ = writeln!(out, "copy: {path}");
            }
        }
        Ok(())
    }
}
