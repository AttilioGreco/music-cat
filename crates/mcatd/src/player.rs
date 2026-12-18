use std::{fmt::Write as _, ops::Range};

use mcat_core::Track;
use tokio::sync::broadcast;

use crate::mpd::{Error, Result, filters, matches_filters, number, song};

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

#[derive(Default)]
pub(crate) struct Player {
    queue: Vec<Song>,
    last_id: u32,
    version: u64,
    current: Option<u32>,
    playback: Playback,
    volume: u8,
    repeat: bool,
    random: bool,
    single: bool,
    consume: bool,
}

impl Player {
    pub(crate) fn new() -> Self {
        Self {
            volume: 100,
            ..Self::default()
        }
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
            self.last_id = last;
            self.queue_changed(events);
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

    fn next_pos(&self, pos: usize) -> Option<usize> {
        if pos + 1 < self.queue.len() {
            Some(pos + 1)
        } else {
            self.repeat.then_some(0)
        }
    }

    fn queue_changed(&mut self, events: &broadcast::Sender<&'static str>) {
        self.version += 1;
        let _ = events.send("playlist");
        if self.current.is_some() && self.current_pos().is_none() {
            self.set_playback(None, Playback::Stop, events);
        }
    }

    fn set_playback(
        &mut self,
        current: Option<u32>,
        playback: Playback,
        events: &broadcast::Sender<&'static str>,
    ) {
        if self.current != current || self.playback != playback {
            self.current = current;
            self.playback = playback;
            let _ = events.send("player");
        }
    }

    fn play(&mut self, pos: usize, events: &broadcast::Sender<&'static str>) -> Result<()> {
        let id = self.queue.get(pos).ok_or(Error::MISSING_SONG)?.id;
        self.set_playback(Some(id), Playback::Play, events);
        Ok(())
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
            self.volume,
            u8::from(self.repeat),
            u8::from(self.random),
            u8::from(self.single),
            u8::from(self.consume),
            self.version,
            self.queue.len(),
        );
        if let Some(pos) = self.current_pos() {
            let Song { id, track } = &self.queue[pos];
            let _ = write!(
                out,
                "song: {pos}\nsongid: {id}\nelapsed: 0.000\ntime: 0:{}\nduration: {:.3}\n",
                track.duration.as_secs(),
                track.duration.as_secs_f64(),
            );
            if let Some(next) = self.next_pos(pos) {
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
                    self.queue.drain(range);
                    self.queue_changed(events);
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
                }
            }
            "shuffle" => {
                let range = args
                    .first()
                    .map_or(Ok(0..len), |arg| parse_range(arg, len))?;
                if range.len() > 1 {
                    fastrand::shuffle(&mut self.queue[range]);
                    self.queue_changed(events);
                }
            }
            "play" | "playid" => {
                let pos = match args.first() {
                    Some(arg) if command == "playid" => self.pos_of(number(arg)?)?,
                    Some(arg) => number(arg)?,
                    None if len == 0 => return Ok(()),
                    None => self.current_pos().unwrap_or(0),
                };
                self.play(pos, events)?;
            }
            "pause" => {
                let pause = args
                    .first()
                    .map_or(Ok(self.playback == Playback::Play), |arg| flag(arg))?;
                if self.playback != Playback::Stop {
                    let playback = if pause {
                        Playback::Pause
                    } else {
                        Playback::Play
                    };
                    self.set_playback(self.current, playback, events);
                }
            }
            "stop" => self.set_playback(self.current, Playback::Stop, events),
            "next" | "previous" => {
                let next = match self.current_pos() {
                    Some(pos) if command == "next" => self.next_pos(pos),
                    Some(pos) => Some(pos.saturating_sub(1)),
                    None if len != 0 => Some(0),
                    None => None,
                };
                if let Some(pos) = next {
                    self.play(pos, events)?;
                } else {
                    self.set_playback(self.current, Playback::Stop, events);
                }
            }
            "seek" | "seekid" | "seekcur" => {}
            "getvol" => {
                let _ = writeln!(out, "volume: {}", self.volume);
            }
            "setvol" | "volume" => {
                let value: i32 = number(&args[0])?;
                self.volume = if command == "setvol" {
                    if !(0..=100).contains(&value) {
                        return Err(Error::arg("volume must be between 0 and 100"));
                    }
                    value as u8
                } else {
                    i32::from(self.volume).saturating_add(value).clamp(0, 100) as u8
                };
                let _ = events.send("mixer");
            }
            "repeat" | "random" | "single" | "consume" | "crossfade" => {
                match command {
                    "repeat" => self.repeat = flag(&args[0])?,
                    "random" => self.random = flag(&args[0])?,
                    "single" => self.single = flag(&args[0])?,
                    "consume" => self.consume = flag(&args[0])?,
                    _ => {}
                }
                let _ = events.send("options");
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

fn parse_range(arg: &str, len: usize) -> Result<Range<usize>> {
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

    #[test]
    fn parses_queue_ranges() {
        assert_eq!(parse_range("3", 8).unwrap(), 3..4);
        assert_eq!(parse_range("2:5", 8).unwrap(), 2..5);
        assert_eq!(parse_range("2:", 8).unwrap(), 2..8);
        assert!(parse_range("5:2", 8).is_err());
        assert!(parse_range("8", 8).is_err());
    }
}
