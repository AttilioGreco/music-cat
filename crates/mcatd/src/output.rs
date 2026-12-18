use std::{
    sync::{Arc, Mutex},
    time::Duration,
};

use anyhow::Result;
use mcat_core::Track;
use tokio::{
    sync::{Notify, mpsc::UnboundedSender},
    task::JoinHandle,
    time::{Instant, sleep_until},
};

pub enum OutputEvent {
    /// Playback switched to the track supplied to `set_next`.
    Started(i64),
    /// Playback ended with no next track queued.
    Finished,
    /// Playback was paused, resumed or stopped outside the daemon.
    Paused,
    Resumed,
    Stopped,
    /// The current track could not be played.
    Error(String),
}

pub trait Output: Send {
    fn name(&self) -> &str;
    fn set_active(&mut self, _active: bool) {}
    /// Replace playback and start the track at the given position.
    fn play(&mut self, track: &Track, start: Duration) -> Result<()>;
    /// Pre-queue a track for a gapless switch, or clear the pending track.
    fn set_next(&mut self, track: Option<&Track>) -> Result<()>;
    fn pause(&mut self) -> Result<()>;
    fn resume(&mut self) -> Result<()>;
    fn stop(&mut self) -> Result<()>;
    fn seek(&mut self, pos: Duration) -> Result<()>;
    /// The position currently audible in the active track.
    fn elapsed(&self) -> Duration;
    fn volume(&self) -> Option<u8>;
    fn set_volume(&mut self, percent: u8);
}

#[derive(Default)]
struct Clock {
    duration: Duration,
    position: Duration,
    since: Option<Instant>,
    next: Option<(i64, Duration)>,
}

impl Clock {
    fn elapsed(&self) -> Duration {
        let running = self.since.map_or(Duration::ZERO, |start| start.elapsed());
        self.position.saturating_add(running).min(self.duration)
    }
}

pub(crate) struct NullOutput {
    clock: Arc<Mutex<Clock>>,
    changed: Arc<Notify>,
    timer: JoinHandle<()>,
}

impl NullOutput {
    pub(crate) fn new(events: UnboundedSender<OutputEvent>, transitions: Arc<Mutex<()>>) -> Self {
        let clock = Arc::new(Mutex::new(Clock::default()));
        let changed = Arc::new(Notify::new());
        let timer = tokio::spawn({
            let clock = Arc::clone(&clock);
            let changed = Arc::clone(&changed);
            async move {
                loop {
                    let (deadline, wake) = {
                        // Keep track switches and their events atomic with MPD commands.
                        let _transition = transitions.lock().unwrap();
                        let mut clock = clock.lock().unwrap();
                        let end = clock
                            .since
                            .and_then(|start| start.checked_add(clock.duration - clock.position));
                        let deadline = match end {
                            Some(end) if end <= Instant::now() => {
                                let event = if let Some((id, duration)) = clock.next.take() {
                                    *clock = Clock {
                                        duration,
                                        since: Some(end),
                                        ..Clock::default()
                                    };
                                    OutputEvent::Started(id)
                                } else {
                                    *clock = Clock::default();
                                    OutputEvent::Finished
                                };
                                if events.send(event).is_err() {
                                    return;
                                }
                                // Let the player pre-queue the following track before timing it.
                                None
                            }
                            _ => end,
                        };
                        (deadline, changed.notified())
                    };
                    if let Some(deadline) = deadline {
                        tokio::select! {
                            () = wake => {}
                            () = sleep_until(deadline) => {}
                        }
                    } else {
                        wake.await;
                    }
                }
            }
        });
        Self {
            clock,
            changed,
            timer,
        }
    }
}

impl Drop for NullOutput {
    fn drop(&mut self) {
        self.timer.abort();
    }
}

impl Output for NullOutput {
    fn name(&self) -> &str {
        "null"
    }

    fn play(&mut self, track: &Track, start: Duration) -> Result<()> {
        *self.clock.lock().unwrap() = Clock {
            duration: track.duration,
            position: start.min(track.duration),
            since: Some(Instant::now()),
            ..Clock::default()
        };
        self.changed.notify_waiters();
        Ok(())
    }

    fn set_next(&mut self, track: Option<&Track>) -> Result<()> {
        self.clock.lock().unwrap().next = track.map(|track| (track.id, track.duration));
        self.changed.notify_waiters();
        Ok(())
    }

    fn pause(&mut self) -> Result<()> {
        let mut clock = self.clock.lock().unwrap();
        clock.position = clock.elapsed();
        clock.since = None;
        self.changed.notify_waiters();
        Ok(())
    }

    fn resume(&mut self) -> Result<()> {
        self.clock
            .lock()
            .unwrap()
            .since
            .get_or_insert_with(Instant::now);
        self.changed.notify_waiters();
        Ok(())
    }

    fn stop(&mut self) -> Result<()> {
        *self.clock.lock().unwrap() = Clock::default();
        self.changed.notify_waiters();
        Ok(())
    }

    fn seek(&mut self, pos: Duration) -> Result<()> {
        let mut clock = self.clock.lock().unwrap();
        clock.position = pos.min(clock.duration);
        clock.since = clock.since.map(|_| Instant::now());
        self.changed.notify_waiters();
        Ok(())
    }

    fn elapsed(&self) -> Duration {
        self.clock.lock().unwrap().elapsed()
    }

    fn volume(&self) -> Option<u8> {
        None
    }

    fn set_volume(&mut self, _percent: u8) {}
}
