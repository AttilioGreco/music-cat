use std::{fmt::Write as _, ops::Range, path::Path, time::Duration};

use mcat_core::Track;
use tokio::sync::broadcast;

use crate::{
    mpd::{Error, Result, filters, matches_filters, number, song},
    output::{Output, OutputEvent},
};

#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum Playback {
    Play,
    Pause,
    #[default]
    Stop,
}

struct Song {
    id: u32,
    track: Track,
}

pub(crate) struct Player {
    output: Option<Box<dyn Output>>,
    queue: Vec<Song>,
    random_order: Vec<u32>,
    queued_next: Option<u32>,
    errors: usize,
    last_id: u32,
    version: u64,
    current: Option<u32>,
    playback: Playback,
    paused_handoff: Option<Duration>,
    repeat: bool,
    random: bool,
    single: bool,
    consume: bool,
}

impl Player {
    pub(crate) fn new(mut output: Box<dyn Output>) -> Self {
        output.set_active(true);
        Self {
            output: Some(output),
            queue: Vec::new(),
            random_order: Vec::new(),
            queued_next: None,
            errors: 0,
            last_id: 0,
            version: 0,
            current: None,
            playback: Playback::Stop,
            paused_handoff: None,
            repeat: false,
            random: false,
            single: false,
            consume: false,
        }
    }

    pub(crate) fn switch_output(
        &mut self,
        output: &mut Option<Box<dyn Output>>,
        events: &broadcast::Sender<&'static str>,
    ) -> Result<()> {
        std::mem::swap(&mut self.output, output);
        if let Some(old) = output.as_mut() {
            old.set_active(false);
        }
        if let Some(new) = self.output.as_mut() {
            new.set_active(true);
        }
        let result = (|| {
            if self.playback == Playback::Stop {
                return Ok(());
            }
            let elapsed = match (self.paused_handoff, output.as_mut()) {
                (Some(elapsed), _) => elapsed,
                (None, Some(old)) => {
                    let elapsed = old.elapsed();
                    old.stop()?;
                    elapsed
                }
                (None, None) => Duration::ZERO,
            };
            let pos = self.current_pos().ok_or(Error::MISSING_SONG)?;
            // `mpc enable only N` disables the active output before enabling N:
            // keep song, position and play state for whichever output comes next.
            let Some(new) = &mut self.output else {
                self.paused_handoff = Some(elapsed);
                return Ok(());
            };
            if self.playback == Playback::Pause {
                self.paused_handoff = Some(elapsed);
            } else {
                self.paused_handoff = None;
                new.play(&self.queue[pos].track, elapsed)?;
            }
            self.set_next()
        })();
        if result.is_err() {
            let _ = self.stop(self.current, events);
        }
        result
    }

    fn elapsed(&self) -> Duration {
        self.paused_handoff.unwrap_or_else(|| {
            self.output
                .as_ref()
                .map_or(Duration::ZERO, |out| out.elapsed())
        })
    }

    fn volume(&self) -> Option<u8> {
        self.output.as_ref().and_then(|output| output.volume())
    }

    pub(crate) fn queue_paths(&self) -> impl Iterator<Item = &str> {
        self.queue.iter().map(|song| song.track.path.as_str())
    }

    pub(crate) fn insertion_position(&self, arg: &str) -> Result<usize> {
        let bad_position = || Error::arg("Bad position");
        let current = || self.current_pos().ok_or(Error::NOT_PLAYING);
        let pos = if let Some(offset) = arg.strip_prefix('+') {
            (current()? + 1)
                .checked_add(number(offset)?)
                .ok_or_else(bad_position)?
        } else if let Some(offset) = arg.strip_prefix('-') {
            current()?
                .checked_sub(number(offset)?)
                .ok_or_else(bad_position)?
        } else {
            number(arg)?
        };
        if pos > self.queue.len() {
            return Err(bad_position());
        }
        Ok(pos)
    }

    pub(crate) fn add(
        &mut self,
        tracks: Vec<Track>,
        pos: Option<usize>,
        events: &broadcast::Sender<&'static str>,
    ) -> Result<u32> {
        let pos = pos.unwrap_or(self.queue.len());
        if pos > self.queue.len() {
            return Err(Error::MISSING_SONG);
        }
        let count = u32::try_from(tracks.len()).map_err(|_| Error::arg("too many songs"))?;
        let last = self
            .last_id
            .checked_add(count)
            .ok_or(Error::arg("song IDs exhausted"))?;
        if count != 0 {
            self.queue.splice(
                pos..pos,
                (self.last_id + 1..=last)
                    .zip(tracks)
                    .map(|(id, track)| Song { id, track }),
            );
            if self.random {
                let first = self.current_pos().map_or(0, |pos| self.order_of(pos) + 1);
                for id in self.last_id + 1..=last {
                    let at = fastrand::usize(first..=self.random_order.len());
                    self.random_order.insert(at, id);
                }
            }
            self.last_id = last;
            self.queue_changed(events);
            self.set_next()?;
        }
        Ok(last)
    }

    fn pos_of(&self, id: u32) -> Result<usize> {
        self.queue
            .iter()
            .position(|song| song.id == id)
            .ok_or(Error::MISSING_SONG)
    }

    fn current_pos(&self) -> Option<usize> {
        self.current.and_then(|id| self.pos_of(id).ok())
    }

    fn order_of(&self, pos: usize) -> usize {
        if !self.random {
            return pos;
        }
        let id = self.queue[pos].id;
        self.random_order
            .iter()
            .position(|&entry| entry == id)
            .unwrap()
    }

    fn pos_at_order(&self, order: usize) -> usize {
        if self.random {
            self.pos_of(self.random_order[order]).unwrap()
        } else {
            order
        }
    }

    fn next_pos(&self, pos: usize, automatic: bool) -> Option<usize> {
        if self.single {
            if self.repeat && !self.consume {
                return Some(pos);
            }
            if automatic && !self.repeat {
                return None;
            }
        }
        self.following_pos(pos)
    }

    fn following_pos(&self, pos: usize) -> Option<usize> {
        let order = self.order_of(pos);
        if order + 1 < self.queue.len() {
            return Some(self.pos_at_order(order + 1));
        }
        (self.repeat && (order > 0 || !self.consume)).then(|| self.pos_at_order(0))
    }

    fn set_next(&mut self) -> Result<()> {
        let next = self.playing_pos().ok().and_then(|pos| {
            let next = self.next_pos(pos, true)?;
            let order = self.order_of(pos);
            if self.random && self.order_of(next) < order {
                return Some(
                    self.queued_next
                        .and_then(|id| self.pos_of(id).ok())
                        .filter(|&next| next != pos)
                        .unwrap_or_else(|| self.pos_at_order(fastrand::usize(..order))),
                );
            }
            Some(next)
        });
        let song = next.map(|pos| &self.queue[pos]);
        if self.paused_handoff.is_none()
            && let Some(output) = &mut self.output
        {
            output.set_next(song.map(|song| &song.track))?;
        }
        self.queued_next = song.map(|song| song.id);
        Ok(())
    }

    fn queue_changed(&mut self, events: &broadcast::Sender<&'static str>) {
        self.version += 1;
        let _ = events.send("playlist");
    }

    pub(crate) fn uses_path(&self, path: &str) -> bool {
        self.playing_pos()
            .is_ok_and(|pos| self.queue[pos].track.path == path)
    }

    pub(crate) fn uses_retag_path(&self, root: &Path, path: &str) -> bool {
        let Ok(current) = self.playing_pos() else {
            return false;
        };
        let next = self
            .queued_next
            .filter(|_| self.output.is_some() && self.paused_handoff.is_none())
            .and_then(|id| self.pos_of(id).ok());
        let resolved = root.join(path).canonicalize().ok();
        std::iter::once(current).chain(next).any(|pos| {
            let playing = &self.queue[pos].track.path;
            playing == path
                || resolved.as_ref().is_some_and(|resolved| {
                    root.join(playing)
                        .canonicalize()
                        .is_ok_and(|playing| playing == *resolved)
                })
        })
    }

    pub(crate) fn replace_path(
        &mut self,
        path: &str,
        kept: &Track,
        events: &broadcast::Sender<&'static str>,
    ) -> Result<()> {
        let mut changed = false;
        for song in &mut self.queue {
            if song.track.path == path {
                song.track = kept.clone();
                changed = true;
            }
        }
        if changed {
            self.queue_changed(events);
            self.set_next()?;
        }
        Ok(())
    }

    fn remove(&mut self, range: Range<usize>, events: &broadcast::Sender<&'static str>) {
        for song in self.queue.drain(range) {
            if let Some(order) = self.random_order.iter().position(|&id| id == song.id) {
                self.random_order.remove(order);
            }
        }
        self.queue_changed(events);
    }

    fn set_playback(
        &mut self,
        current: Option<u32>,
        playback: Playback,
        events: &broadcast::Sender<&'static str>,
    ) {
        self.current = current;
        self.playback = playback;
        if playback != Playback::Pause {
            self.paused_handoff = None;
        }
        let _ = events.send("player");
    }

    fn play(
        &mut self,
        pos: usize,
        selected: bool,
        events: &broadcast::Sender<&'static str>,
    ) -> Result<()> {
        let song = self.queue.get(pos).ok_or(Error::MISSING_SONG)?;
        self.output
            .as_mut()
            .ok_or(Error::NO_OUTPUT)?
            .play(&song.track, Duration::ZERO)?;
        if selected {
            self.errors = 0;
            if self.random {
                let from = self.order_of(pos);
                let to = self
                    .current_pos()
                    .map_or(0, |current| self.order_of(current));
                let id = self.random_order.remove(from);
                self.random_order.insert(to, id);
            }
        }
        self.queued_next = None;
        self.set_playback(Some(song.id), Playback::Play, events);
        self.set_next()
    }

    fn playing_pos(&self) -> Result<usize> {
        self.current_pos()
            .filter(|_| self.playback != Playback::Stop)
            .ok_or(Error::NOT_PLAYING)
    }

    fn pause(&mut self, pause: bool, events: &broadcast::Sender<&'static str>) -> Result<()> {
        match (self.playback, pause) {
            (Playback::Play, true) => {
                self.output.as_mut().ok_or(Error::NO_OUTPUT)?.pause()?;
                self.set_playback(self.current, Playback::Pause, events);
            }
            (Playback::Pause, false) => {
                let handoff = self.paused_handoff;
                let pos = self.playing_pos()?;
                let output = self.output.as_mut().ok_or(Error::NO_OUTPUT)?;
                if let Some(elapsed) = handoff {
                    output.play(&self.queue[pos].track, elapsed)?;
                } else {
                    output.resume()?;
                }
                self.set_playback(self.current, Playback::Play, events);
                if handoff.is_some() {
                    self.set_next()?;
                }
            }
            _ => {}
        }
        Ok(())
    }

    fn stop(
        &mut self,
        current: Option<u32>,
        events: &broadcast::Sender<&'static str>,
    ) -> Result<()> {
        if let Some(output) = &mut self.output {
            output.stop()?;
        }
        self.set_playback(current, Playback::Stop, events);
        self.set_next()
    }

    fn complete(
        &mut self,
        pos: usize,
        next: Option<usize>,
        started: bool,
        events: &broadcast::Sender<&'static str>,
    ) -> Result<()> {
        let current = self.queue[pos].id;
        let next_id = next.map(|next| self.queue[next].id);
        if self.random
            && let Some(next) = next
        {
            let order = self.order_of(next);
            if order < self.order_of(pos) {
                // Keep the pre-queued track first when shuffling the new cycle.
                self.random_order.swap(0, order);
                fastrand::shuffle(&mut self.random_order[1..]);
            }
        }
        if self.consume {
            self.remove(pos..pos + 1, events);
        }
        match next_id {
            Some(id) if started => {
                self.set_playback(Some(id), self.playback, events);
                self.set_next()
            }
            Some(id) => self.play(self.pos_of(id)?, false, events),
            None => self.stop((!self.consume).then_some(current), events),
        }
    }

    pub(crate) fn output_event(
        &mut self,
        event: OutputEvent,
        events: &broadcast::Sender<&'static str>,
    ) {
        let Some(pos) = self
            .current_pos()
            .filter(|_| self.playback != Playback::Stop)
        else {
            return;
        };
        let result = match event {
            OutputEvent::Started(id) => {
                let next = self
                    .queued_next
                    .and_then(|id| self.pos_of(id).ok())
                    .filter(|&next| self.queue[next].track.id == id)
                    .or_else(|| self.queue.iter().position(|song| song.track.id == id));
                self.errors = 0;
                self.complete(pos, next, true, events)
            }
            OutputEvent::Finished => {
                self.errors = 0;
                let next = self
                    .queued_next
                    .and_then(|id| self.pos_of(id).ok())
                    .or_else(|| self.repeat.then(|| self.next_pos(pos, true)).flatten());
                self.complete(pos, next, false, events)
            }
            OutputEvent::Paused | OutputEvent::Resumed | OutputEvent::Stopped => {
                let playback = match event {
                    OutputEvent::Paused => Playback::Pause,
                    OutputEvent::Resumed => Playback::Play,
                    _ => Playback::Stop,
                };
                if playback == Playback::Stop {
                    self.queued_next = None;
                }
                if playback != self.playback {
                    self.set_playback(self.current, playback, events);
                }
                Ok(())
            }
            OutputEvent::Error(error) => {
                tracing::warn!(%error, "Playback failed");
                self.errors += 1;
                let next = (self.consume || self.errors < self.queue.len())
                    .then(|| self.following_pos(pos))
                    .flatten()
                    .filter(|&next| next != pos);
                self.complete(pos, next, false, events)
            }
        };
        if result.is_err() {
            let _ = self.stop(self.current, events);
        }
    }

    pub(crate) fn status(&self, out: &mut String) {
        let state = match self.playback {
            Playback::Play => "play",
            Playback::Pause => "pause",
            Playback::Stop => "stop",
        };
        let _ = write!(
            out,
            "volume: {}\nrepeat: {}\nrandom: {}\nsingle: {}\nconsume: {}\nplaylist: {}\nplaylistlength: {}\nstate: {state}\n",
            self.volume().map_or(-1, i16::from),
            u8::from(self.repeat),
            u8::from(self.random),
            u8::from(self.single),
            u8::from(self.consume),
            self.version,
            self.queue.len(),
        );
        if let Some(pos) = self.current_pos() {
            let Song { id, track } = &self.queue[pos];
            let _ = write!(out, "song: {pos}\nsongid: {id}\n");
            if self.playback != Playback::Stop {
                let elapsed = self.elapsed();
                let _ = write!(
                    out,
                    "elapsed: {:.3}\ntime: {}:{}\nduration: {:.3}\n",
                    elapsed.as_secs_f64(),
                    elapsed.as_secs(),
                    track.duration.as_secs(),
                    track.duration.as_secs_f64(),
                );
            }
            let next = if self.playback == Playback::Stop {
                self.next_pos(pos, true)
            } else {
                self.queued_next.and_then(|id| self.pos_of(id).ok())
            };
            if let Some(next) = next {
                let _ = write!(
                    out,
                    "nextsong: {next}\nnextsongid: {}\n",
                    self.queue[next].id
                );
            }
        }
    }

    fn write_song(&self, pos: usize, out: &mut String) {
        let Song { id, track } = &self.queue[pos];
        song(out, track);
        let _ = write!(out, "Pos: {pos}\nId: {id}\n");
    }

    pub(crate) fn command(
        &mut self,
        command: &str,
        args: &[String],
        out: &mut String,
        events: &broadcast::Sender<&'static str>,
    ) -> Result<()> {
        let len = self.queue.len();
        match command {
            "currentsong" => {
                if let Some(pos) = self.current_pos() {
                    self.write_song(pos, out);
                }
            }
            "playlistinfo" | "playlistid" => {
                let range = match args.first() {
                    Some(arg) if command == "playlistinfo" => parse_range(arg, len)?,
                    Some(arg) => {
                        let pos = self.pos_of(number(arg)?)?;
                        pos..pos + 1
                    }
                    None => 0..len,
                };
                for pos in range {
                    self.write_song(pos, out);
                }
            }
            "plchanges" | "plchangesposid" => {
                if number::<u64>(&args[0])? < self.version {
                    for pos in 0..len {
                        if command == "plchanges" {
                            self.write_song(pos, out);
                        } else {
                            let _ = write!(out, "cpos: {pos}\nId: {}\n", self.queue[pos].id);
                        }
                    }
                }
            }
            "playlistfind" | "playlistsearch" => {
                let search = command == "playlistsearch";
                let filters = filters(args, search)?;
                for (pos, song) in self.queue.iter().enumerate() {
                    if matches_filters(&song.track, &filters, search) {
                        self.write_song(pos, out);
                    }
                }
            }
            "delete" | "deleteid" | "clear" => {
                let range = match command {
                    "delete" => parse_range(&args[0], len)?,
                    "deleteid" => {
                        let pos = self.pos_of(number(&args[0])?)?;
                        pos..pos + 1
                    }
                    _ => 0..len,
                };
                if !range.is_empty() {
                    let removed = self.current_pos().filter(|pos| range.contains(pos));
                    let successor = removed
                        .filter(|_| self.playback != Playback::Stop)
                        .and_then(|pos| {
                            if self.single && self.repeat && !self.consume {
                                return None;
                            }
                            let start = self.order_of(pos);
                            let end = if self.repeat { start + len } else { len };
                            (start + 1..end)
                                .map(|order| self.pos_at_order(order % len))
                                .find(|pos| !range.contains(pos))
                                .map(|pos| self.queue[pos].id)
                        });
                    self.remove(range, events);
                    if removed.is_some() {
                        if let Some(id) = successor.filter(|_| self.playback == Playback::Play) {
                            self.play(self.pos_of(id)?, false, events)?;
                        } else {
                            self.stop(successor, events)?;
                        }
                    } else {
                        self.set_next()?;
                    }
                }
            }
            "move" | "moveid" => {
                let from = if command == "move" {
                    number(&args[0])?
                } else {
                    self.pos_of(number(&args[0])?)?
                };
                let to = number(&args[1])?;
                if from >= len || to >= len {
                    return Err(Error::MISSING_SONG);
                }
                if from != to {
                    let song = self.queue.remove(from);
                    self.queue.insert(to, song);
                    self.queue_changed(events);
                    self.set_next()?;
                }
            }
            "shuffle" => {
                let mut range = args
                    .first()
                    .map_or(Ok(0..len), |arg| parse_range(arg, len))?;
                if range.len() > 1 {
                    if self.playback == Playback::Stop {
                        self.current = None;
                    } else if let Some(pos) = self.current_pos().filter(|pos| range.contains(pos)) {
                        self.queue.swap(pos, range.start);
                        range.start += 1;
                    }
                    fastrand::shuffle(&mut self.queue[range]);
                    self.queue_changed(events);
                    self.set_next()?;
                }
            }
            "play" | "playid" => {
                let pos = match args.first() {
                    Some(arg) if command == "playid" => self.pos_of(number(arg)?)?,
                    Some(arg) => number(arg)?,
                    None if len == 0 => return Ok(()),
                    None if self.playback != Playback::Stop => return self.pause(false, events),
                    None => self.current_pos().unwrap_or_else(|| self.pos_at_order(0)),
                };
                self.play(pos, true, events)?;
            }
            "pause" => {
                let pause = args
                    .first()
                    .map_or(Ok(self.playback == Playback::Play), |arg| flag(arg))?;
                self.pause(pause, events)?;
            }
            "stop" => self.stop(self.current, events)?,
            "next" | "previous" => {
                let pos = self.playing_pos()?;
                self.errors = 0;
                if command == "next" {
                    let next = self
                        .queued_next
                        .and_then(|id| self.pos_of(id).ok())
                        .or_else(|| self.next_pos(pos, false));
                    self.complete(pos, next, false, events)?;
                    if next.is_none() {
                        self.current = None;
                    }
                } else {
                    let order = self.order_of(pos);
                    let previous = if order == 0 && self.repeat {
                        len - 1
                    } else {
                        order.saturating_sub(1)
                    };
                    self.play(self.pos_at_order(previous), false, events)?;
                }
            }
            "seek" | "seekid" | "seekcur" => {
                let (pos, seconds) = match command {
                    "seek" => (number(&args[0])?, &args[1]),
                    "seekid" => (self.pos_of(number(&args[0])?)?, &args[1]),
                    _ => (self.playing_pos()?, &args[0]),
                };
                let mut target: f64 = number(seconds)?;
                if !target.is_finite() {
                    return Err(Error::arg("invalid seek time"));
                }
                if command == "seekcur" && seconds.starts_with(['+', '-']) {
                    target += self.elapsed().as_secs_f64();
                    target = target.max(0.0);
                }
                let target = Duration::try_from_secs_f64(target)
                    .map_err(|_| Error::arg("invalid seek time"))?;
                if self.playback == Playback::Stop || self.current_pos() != Some(pos) {
                    self.play(pos, true, events)?;
                }
                if let Some(elapsed) = &mut self.paused_handoff {
                    let duration = self.queue[pos].track.duration;
                    *elapsed = if duration.is_zero() {
                        target
                    } else {
                        target.min(duration)
                    };
                } else {
                    self.output.as_mut().ok_or(Error::NO_OUTPUT)?.seek(target)?;
                }
                let _ = events.send("player");
                self.set_next()?;
            }
            "getvol" => {
                if let Some(volume) = self.volume() {
                    let _ = writeln!(out, "volume: {volume}");
                }
            }
            "setvol" | "volume" => {
                let value: i32 = number(&args[0])?;
                let volume = if command == "setvol" {
                    if !(0..=100).contains(&value) {
                        return Err(Error::arg("volume must be between 0 and 100"));
                    }
                    value as u8
                } else {
                    let Some(volume) = self.volume() else {
                        return Ok(());
                    };
                    i32::from(volume).saturating_add(value).clamp(0, 100) as u8
                };
                if let Some(output) = &mut self.output {
                    output.set_volume(volume);
                }
                let _ = events.send("mixer");
            }
            "repeat" | "random" | "single" | "consume" | "crossfade" => {
                match command {
                    "repeat" => self.repeat = flag(&args[0])?,
                    "random" => {
                        let random = flag(&args[0])?;
                        if random != self.random {
                            self.random = random;
                            self.random_order.clear();
                            if random {
                                self.random_order
                                    .extend(self.queue.iter().map(|song| song.id));
                                fastrand::shuffle(&mut self.random_order);
                                if let Some(pos) = self.current_pos() {
                                    let order = self.order_of(pos);
                                    self.random_order.swap(0, order);
                                }
                            }
                        }
                    }
                    "single" => self.single = flag(&args[0])?,
                    "consume" => self.consume = flag(&args[0])?,
                    _ => {}
                }
                let _ = events.send("options");
                self.set_next()?;
            }
            _ => return Err(Error::UNKNOWN),
        }
        Ok(())
    }
}

fn flag(arg: &str) -> Result<bool> {
    match arg {
        "0" => Ok(false),
        "1" => Ok(true),
        _ => Err(Error::arg("expected 0 or 1")),
    }
}

pub(crate) fn parse_range(arg: &str, len: usize) -> Result<Range<usize>> {
    if let Some((start, end)) = arg.split_once(':') {
        let start = number(start)?;
        let end = if end.is_empty() { len } else { number(end)? };
        if start > len {
            return Err(Error::MISSING_SONG);
        }
        if start > end {
            return Err(Error::arg("range end precedes start"));
        }
        return Ok(start..end.min(len));
    }
    let pos = number(arg)?;
    if pos >= len {
        return Err(Error::MISSING_SONG);
    }
    Ok(pos..pos + 1)
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Mixer(u8);

    impl Output for Mixer {
        fn name(&self) -> &str {
            "test mixer"
        }

        fn play(&mut self, _: &Track, _: Duration) -> anyhow::Result<()> {
            unreachable!()
        }

        fn set_next(&mut self, _: Option<&Track>) -> anyhow::Result<()> {
            unreachable!()
        }

        fn pause(&mut self) -> anyhow::Result<()> {
            unreachable!()
        }

        fn resume(&mut self) -> anyhow::Result<()> {
            unreachable!()
        }

        fn stop(&mut self) -> anyhow::Result<()> {
            unreachable!()
        }

        fn seek(&mut self, _: Duration) -> anyhow::Result<()> {
            unreachable!()
        }

        fn elapsed(&self) -> Duration {
            unreachable!()
        }

        fn volume(&self) -> Option<u8> {
            Some(self.0)
        }

        fn set_volume(&mut self, percent: u8) {
            self.0 = percent;
        }
    }

    fn track(duration: Duration) -> Track {
        Track {
            id: 7,
            path: "track.wav".into(),
            mtime: 0,
            title: None,
            artist: None,
            album: None,
            album_artist: None,
            genre: None,
            date: None,
            track_no: None,
            disc_no: None,
            duration,
        }
    }

    #[tokio::test]
    async fn null_output_consumes_duplicate_tracks_by_queue_id() {
        use std::sync::{Arc, Mutex};

        use crate::output::NullOutput;
        use tokio::{sync::mpsc, time::timeout};

        let (tx, mut rx) = mpsc::unbounded_channel();
        let transitions = Arc::new(Mutex::new(()));
        let output = NullOutput::new(tx, Arc::clone(&transitions));
        let mut player = Player::new(Box::new(output));
        let (events, _) = broadcast::channel(8);
        let track = track(Duration::from_millis(100));
        {
            let _transition = transitions.lock().unwrap();
            player
                .add(vec![track.clone(), track], None, &events)
                .unwrap();
            player.consume = true;
            player.play(0, true, &events).unwrap();
            player.pause(true, &events).unwrap();
            player
                .command("seekcur", &["0.09".into()], &mut String::new(), &events)
                .unwrap();
            assert_eq!(player.elapsed(), Duration::from_millis(90));
            player.pause(false, &events).unwrap();
        }

        for current in [Some(2), None] {
            let event = timeout(Duration::from_secs(1), rx.recv())
                .await
                .unwrap()
                .unwrap();
            let _transition = transitions.lock().unwrap();
            player.output_event(event, &events);
            assert_eq!(player.current, current);
        }
        assert!(player.queue.is_empty());
        assert!(player.playback == Playback::Stop);
    }

    #[tokio::test]
    async fn switch_output_preserves_paused_track_and_position() {
        use crate::output::NullOutput;
        use tokio::sync::mpsc;

        let (tx, _) = mpsc::unbounded_channel();
        let mut player = Player::new(Box::new(NullOutput::new(tx.clone(), Default::default())));
        let mut other: Option<Box<dyn Output>> =
            Some(Box::new(NullOutput::new(tx, Default::default())));
        let (events, _) = broadcast::channel(8);

        player
            .add(vec![track(Duration::from_secs(60))], None, &events)
            .unwrap();
        player.play(0, true, &events).unwrap();
        player.pause(true, &events).unwrap();
        let position = Duration::from_secs(23);
        player.output.as_mut().unwrap().seek(position).unwrap();

        player.switch_output(&mut other, &events).unwrap();
        assert_eq!(player.current, Some(1));
        assert!(player.playback == Playback::Pause);
        assert_eq!(player.elapsed(), position);
        assert_eq!(player.output.as_ref().unwrap().elapsed(), Duration::ZERO);
        assert_eq!(other.unwrap().elapsed(), Duration::ZERO);

        player.pause(false, &events).unwrap();
        assert!(player.playback == Playback::Play);
        assert!(player.elapsed() >= position);
        player.pause(true, &events).unwrap();

        // No active output in between, like `mpc enable only`: nothing is lost.
        player.pause(false, &events).unwrap();
        let mut disabled = None;
        player.switch_output(&mut disabled, &events).unwrap();
        assert!(player.playback == Playback::Play);
        assert_eq!(player.current, Some(1));
        let parked = player.elapsed();
        assert!(parked >= position);
        player.switch_output(&mut disabled, &events).unwrap();
        assert!(player.playback == Playback::Play);
        assert!(player.output.as_ref().unwrap().elapsed() >= parked);
    }

    #[test]
    fn volume_follows_active_output_without_writing_on_switch() {
        let mut player = Player::new(Box::new(Mixer(37)));
        let mut other: Option<Box<dyn Output>> = Some(Box::new(Mixer(21)));
        let (events, _) = broadcast::channel(8);
        let mut out = String::new();

        player.status(&mut out);
        assert!(out.starts_with("volume: 37\n"));
        player
            .command("setvol", &["55".into()], &mut out, &events)
            .unwrap();
        player.switch_output(&mut other, &events).unwrap();
        out.clear();
        player.command("getvol", &[], &mut out, &events).unwrap();
        assert_eq!(out, "volume: 21\n");
        player
            .command("volume", &["-3".into()], &mut out, &events)
            .unwrap();
        player.switch_output(&mut other, &events).unwrap();
        assert_eq!(player.volume(), Some(55));
        assert_eq!(other.unwrap().volume(), Some(18));
    }

    #[tokio::test]
    async fn started_while_paused_accepts_unexpected_track_without_resuming() {
        use crate::output::NullOutput;
        use tokio::sync::mpsc;

        let (tx, _) = mpsc::unbounded_channel();
        let mut player = Player::new(Box::new(NullOutput::new(tx, Default::default())));
        let (events, _) = broadcast::channel(8);
        let first = track(Duration::from_secs(60));
        let next = Track {
            id: 8,
            ..first.clone()
        };
        let old_next = Track {
            id: 9,
            ..first.clone()
        };
        player
            .add(vec![first, next, old_next], None, &events)
            .unwrap();
        player.play(0, true, &events).unwrap();
        player.pause(true, &events).unwrap();
        assert_eq!(player.queued_next, Some(2));

        player.output_event(OutputEvent::Started(9), &events);
        assert_eq!(player.current, Some(3));
        assert!(player.playback == Playback::Pause);

        player.output_event(OutputEvent::Started(10), &events);
        assert!(player.playback == Playback::Stop);
    }

    #[test]
    fn parses_queue_ranges() {
        assert_eq!(parse_range("3", 8).unwrap(), 3..4);
        assert_eq!(parse_range("2:5", 8).unwrap(), 2..5);
        assert_eq!(parse_range("2:", 8).unwrap(), 2..8);
        assert!(parse_range("5:2", 8).is_err());
        assert!(parse_range("8", 8).is_err());
    }
}
