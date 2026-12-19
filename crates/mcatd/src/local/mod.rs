mod decoder;
pub(crate) use decoder::verify_audio;
mod stream;

use std::{
    path::PathBuf,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicI64, AtomicU32, AtomicU64, Ordering::*},
        mpsc::{self, Sender},
    },
    thread::{self, JoinHandle},
    time::Duration,
};

use anyhow::{Context, Result, anyhow};
use mcat_core::Track;
use tokio::sync::mpsc::UnboundedSender;

use self::{decoder::decode_thread, stream::device_thread};
use crate::output::{Output, OutputEvent};

fn nanos(duration: Duration) -> u64 {
    duration.as_nanos().min(u128::from(u64::MAX)) as u64
}

pub(crate) struct PlaybackSync {
    transitions: Arc<Mutex<()>>,
    gate: AtomicBool,
    started: AtomicBool,
    started_id: AtomicI64,
    events: UnboundedSender<OutputEvent>,
    generation: AtomicU64,
    paused: AtomicBool,
    volume: AtomicU32,
}

pub(crate) struct CallbackGuard<'a>(&'a AtomicBool);

impl Drop for CallbackGuard<'_> {
    fn drop(&mut self) {
        self.0.store(false, Release);
    }
}

impl PlaybackSync {
    fn new(events: UnboundedSender<OutputEvent>) -> Self {
        Self {
            transitions: Arc::default(),
            gate: AtomicBool::new(false),
            started: AtomicBool::new(false),
            started_id: AtomicI64::new(0),
            events,
            generation: AtomicU64::new(0),
            paused: AtomicBool::new(false),
            volume: AtomicU32::new(1.0_f32.to_bits()),
        }
    }

    pub(crate) fn transitions(&self) -> Arc<Mutex<()>> {
        Arc::clone(&self.transitions)
    }

    fn try_gate(&self) -> Option<CallbackGuard<'_>> {
        self.gate
            .compare_exchange(false, true, Acquire, Relaxed)
            .ok()
            .map(|_| CallbackGuard(&self.gate))
    }

    pub(crate) fn lock_and_flush(&self) -> CallbackGuard<'_> {
        // Only a track boundary needs to synchronize with MPD commands. Regular rendering
        // keeps running while the server holds this gate, and the callback never waits on it.
        let guard = loop {
            if let Some(guard) = self.try_gate() {
                break guard;
            }
            thread::yield_now();
        };
        if self.started.swap(false, Relaxed) {
            let _ = self
                .events
                .send(OutputEvent::Started(self.started_id.load(Relaxed)));
        }
        guard
    }
}

#[derive(Default)]
struct Timeline {
    generation: u64,
    audible: AtomicU64,
    next: AtomicU64,
    elapsed: AtomicU64,
    rendering: AtomicBool,
}

#[derive(Clone)]
struct Song {
    track: Arc<Track>,
    token: u64,
}

enum Command {
    Play(Playback),
    Next(Option<Song>),
    Stop,
    Shutdown,
}

struct Playback {
    song: Song,
    next: Option<Song>,
    position: Duration,
    timeline: Arc<Timeline>,
}

pub(crate) struct LocalOutput {
    shared: Arc<PlaybackSync>,
    timeline: Arc<Timeline>,
    current: Option<Song>,
    next: Option<Song>,
    token: u64,
    volume: u8,
    commands: Sender<Command>,
    decoder: Option<JoinHandle<()>>,
}

impl LocalOutput {
    pub(crate) fn new(root: PathBuf, events: UnboundedSender<OutputEvent>) -> Result<Self> {
        let shared = Arc::new(PlaybackSync::new(events));
        let (device_tx, device_rx) = mpsc::channel();
        let (ready_tx, ready_rx) = mpsc::channel();
        let device = thread::Builder::new().name("mcat-audio".into()).spawn({
            let shared = Arc::clone(&shared);
            move || device_thread(device_rx, ready_tx, shared)
        })?;
        let (commands, rx) = mpsc::channel();
        if let Err(error) = ready_rx
            .recv()
            .context("audio thread exited")
            .and_then(|result| result)
        {
            let _ = device.join();
            return Err(error);
        }
        let decoder = thread::Builder::new().name("mcat-decode".into()).spawn({
            let shared = Arc::clone(&shared);
            move || {
                decode_thread(root, rx, &device_tx, &shared);
                drop(device_tx);
                let _ = device.join();
            }
        })?;
        Ok(Self {
            shared,
            timeline: Arc::default(),
            current: None,
            next: None,
            token: 0,
            volume: 100,
            commands,
            decoder: Some(decoder),
        })
    }

    pub(crate) fn playback_sync(&self) -> Arc<PlaybackSync> {
        Arc::clone(&self.shared)
    }

    fn send(&self, command: Command) -> Result<()> {
        self.commands
            .send(command)
            .map_err(|_| anyhow!("decoder thread exited"))
    }

    fn song(&mut self, track: &Track) -> Song {
        self.token += 1;
        Song {
            track: Arc::new(track.clone()),
            token: self.token,
        }
    }

    fn promote(&mut self) -> bool {
        let audible = self.timeline.audible.load(Acquire);
        if self.next.as_ref().is_some_and(|song| song.token == audible) {
            self.current = self.next.take();
            return true;
        }
        false
    }

    fn start(&mut self, song: Song, position: Duration, paused: bool) -> Result<()> {
        let position = if song.track.duration.is_zero() {
            position
        } else {
            position.min(song.track.duration)
        };
        let generation = self.shared.generation.fetch_add(1, AcqRel) + 1;
        self.timeline = Arc::new(Timeline {
            generation,
            audible: AtomicU64::new(song.token),
            next: AtomicU64::new(self.next.as_ref().map_or(0, |song| song.token)),
            elapsed: AtomicU64::new(nanos(position)),
            rendering: AtomicBool::new(false),
        });
        self.shared.paused.store(paused, Release);
        self.current = Some(song.clone());
        self.send(Command::Play(Playback {
            song,
            next: self.next.clone(),
            position,
            timeline: Arc::clone(&self.timeline),
        }))
    }
}

impl Drop for LocalOutput {
    fn drop(&mut self) {
        let _ = self.send(Command::Shutdown);
        if let Some(decoder) = self.decoder.take() {
            let _ = decoder.join();
        }
    }
}

impl Output for LocalOutput {
    fn name(&self) -> &str {
        "local"
    }

    fn play(&mut self, track: &Track, start: Duration) -> Result<()> {
        self.next = None;
        let song = self.song(track);
        self.start(song, start, false)
    }

    fn set_next(&mut self, track: Option<&Track>) -> Result<()> {
        let switched = self.promote();
        if !switched && self.next.as_ref().map(|song| song.track.id) == track.map(|track| track.id)
        {
            return Ok(());
        }
        self.next = track.map(|track| self.song(track));
        self.timeline
            .next
            .store(self.next.as_ref().map_or(0, |song| song.token), Release);
        self.send(Command::Next(self.next.clone()))
    }

    fn pause(&mut self) -> Result<()> {
        self.shared.paused.store(true, SeqCst);
        // A callback that started just before pause may still be publishing its position.
        while self.timeline.rendering.load(SeqCst) {
            thread::yield_now();
        }
        Ok(())
    }

    fn resume(&mut self) -> Result<()> {
        self.shared.paused.store(false, Release);
        Ok(())
    }

    fn stop(&mut self) -> Result<()> {
        self.shared.generation.fetch_add(1, AcqRel);
        self.timeline = Arc::default();
        self.current = None;
        self.next = None;
        self.send(Command::Stop)
    }

    fn seek(&mut self, pos: Duration) -> Result<()> {
        self.promote();
        let song = self.current.clone().context("no track to seek")?;
        self.start(song, pos, self.shared.paused.load(Acquire))
    }

    fn elapsed(&self) -> Duration {
        Duration::from_nanos(self.timeline.elapsed.load(Acquire))
    }

    fn volume(&self) -> Option<u8> {
        Some(self.volume)
    }

    fn set_volume(&mut self, percent: u8) {
        // A squared gain gives finer control at low volumes.
        self.volume = percent.min(100);
        let gain = (f32::from(self.volume) / 100.0).powi(2);
        self.shared.volume.store(gain.to_bits(), Relaxed);
    }
}
