use std::{
    fs::File,
    io::{Read, Seek, SeekFrom},
    ops::Range,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::Ordering::*,
        mpsc::{self, Receiver, RecvTimeoutError, Sender},
    },
    time::Duration,
};

use anyhow::{Context, Result, anyhow, bail, ensure};
use symphonia::{
    core::{
        codecs::{
            CodecParameters,
            audio::{
                AudioCodecParameters, AudioDecoder, AudioDecoderOptions,
                well_known::{CODEC_ID_AAC, CODEC_ID_FLAC},
            },
        },
        errors::Error as DecodeError,
        formats::{FormatReader, SeekMode, SeekTo, Track, TrackType, probe::Hint},
        io::MediaSourceStream,
        meta::RawValue,
        units::{Time, TimeBase, Timestamp},
    },
    default::{get_codecs, get_probe},
};

use super::{
    Command, Playback, PlaybackSync, Song, Timeline,
    stream::{BLOCK_SAMPLES, Block, DeviceCommand, Format, Pipe},
};
use crate::output::OutputEvent;

const POLL: Duration = Duration::from_millis(2);

pub(super) struct Decoder {
    reader: Box<dyn FormatReader>,
    codec: Box<dyn AudioDecoder>,
    track_id: u32,
    time_base: Option<TimeBase>,
    seek_to: Option<Timestamp>,
    aac_window: Option<Range<u64>>,
    aac: bool,
    position: Duration,
    pub(super) format: Format,
    samples: Vec<f32>,
    cursor: usize,
    frames: u64,
    eof: bool,
}

fn audio_reader(path: &Path) -> Result<Box<dyn FormatReader>> {
    let source = MediaSourceStream::new(Box::new(File::open(path)?), Default::default());
    let mut hint = Hint::new();
    if let Some(extension) = path.extension().and_then(|ext| ext.to_str()) {
        hint.with_extension(extension);
    }
    Ok(get_probe().probe(&hint, source, Default::default(), Default::default())?)
}

fn audio_track(reader: &dyn FormatReader) -> Result<(&Track, &AudioCodecParameters)> {
    let track = reader
        .default_track(TrackType::Audio)
        .context("no audio track")?;
    let Some(CodecParameters::Audio(params)) = &track.codec_params else {
        bail!("missing audio codec parameters");
    };
    Ok((track, params))
}

pub(crate) fn verify_audio(path: &Path, duration: Duration) -> Result<()> {
    let mut reader = audio_reader(path)?;
    let (track, params) = audio_track(&*reader)?;
    let (track_id, expected_frames) = (track.id, track.num_frames);
    let flac = params.codec == CODEC_ID_FLAC;
    let native_flac = flac && reader.format_info().short_name == "flac";
    let mut codec =
        get_codecs().make_audio_decoder(params, &AudioDecoderOptions::default().verify(flac))?;
    let mut decoded = 0.0;
    let mut frames = 0_u64;
    while let Some(packet) = reader.next_packet()? {
        if packet.track_id != track_id {
            continue;
        }
        // The native demuxer can resynchronize past a bad FLAC frame.
        ensure!(
            !native_flac || u64::try_from(packet.pts.get()) == Ok(frames),
            "missing FLAC frames"
        );
        // Unlike playback, refuse any error: this copy may become the only one.
        let audio = codec.decode(&packet)?;
        let rate = audio.spec().rate();
        ensure!(rate > 0, "missing sample rate");
        frames += audio.frames() as u64;
        decoded += audio.frames() as f64 / f64::from(rate);
    }
    ensure!(frames > 0, "no decoded audio");
    if flac {
        let verified = codec.finalize().verify_ok;
        ensure!(verified != Some(false), "FLAC verification failed");
        ensure!(
            expected_frames.map_or(verified.is_some(), |expected| frames == expected),
            "incomplete FLAC audio"
        );
    } else {
        ensure!(decoded + 0.5 >= duration.as_secs_f64(), "incomplete audio");
    }
    Ok(())
}

impl Decoder {
    pub(super) fn open(path: &Path, position: Duration) -> Result<Self> {
        let mut reader = audio_reader(path)?;
        let (track, params) = audio_track(&*reader)?;
        let track_id = track.id;
        let time_base = track.time_base;
        let mut codec = get_codecs().make_audio_decoder(params, &Default::default())?;
        let aac = params.codec == CODEC_ID_AAC;
        let rate = params.sample_rate.unwrap_or(0);
        let aac_window = if aac && rate != 0 && reader.format_info().short_name == "isomp4" {
            aac_window(&mut *reader, path, track_id, time_base, rate)
        } else {
            None
        };
        let seek_to = if position.is_zero() {
            None
        } else {
            let target = match (&aac_window, time_base) {
                (Some(window), Some(base)) => {
                    let seconds = position.as_secs_f64() + window.start as f64 / f64::from(rate);
                    let ticks = (seconds / f64::from(base)).round();
                    ensure!(ticks < i64::MAX as f64, "seek out of range");
                    SeekTo::Timestamp {
                        ts: Timestamp::new(ticks as i64),
                        track_id,
                    }
                }
                _ => SeekTo::Time {
                    time: Time::try_from_nanos_u128(position.as_nanos())
                        .context("seek out of range")?,
                    track_id: Some(track_id),
                },
            };
            let result = reader.seek(SeekMode::Accurate, target)?;
            codec.reset();
            Some(result.required_ts)
        };

        let mut decoder = Self {
            reader,
            codec,
            track_id,
            time_base,
            seek_to,
            aac_window,
            aac,
            position,
            format: Format {
                rate: 0,
                channels: 0,
            },
            samples: Vec::new(),
            cursor: 0,
            frames: 0,
            eof: false,
        };
        if !decoder.packet()? {
            decoder.eof = true;
            let params = decoder.codec.codec_params();
            decoder.format = Format {
                rate: params.sample_rate.context("missing sample rate")?,
                channels: params
                    .channels
                    .as_ref()
                    .context("missing channel layout")?
                    .count(),
            };
            decoder.validate_format()?;
        }
        Ok(decoder)
    }

    fn validate_format(&self) -> Result<()> {
        ensure!(
            self.format.rate != 0 && (1..=BLOCK_SAMPLES).contains(&self.format.channels),
            "unsupported audio format {:?}",
            self.format
        );
        Ok(())
    }

    fn packet(&mut self) -> Result<bool> {
        self.samples.clear();
        self.cursor = 0;
        loop {
            let Some(packet) = self.reader.next_packet()? else {
                return Ok(false);
            };
            if packet.track_id != self.track_id {
                continue;
            }
            let audio = match self.codec.decode(&packet) {
                Ok(audio) => audio,
                Err(DecodeError::DecodeError(_) | DecodeError::IoError(_)) => continue,
                Err(error) => return Err(error.into()),
            };
            let format = Format {
                rate: audio.spec().rate(),
                channels: audio.num_planes(),
            };
            if audio.is_empty() {
                continue;
            }
            ensure!(
                self.format.rate == 0 || self.format == format,
                "audio format changed within track"
            );
            let mut start = 0;
            let mut end = audio.frames();
            if let Some(base) = self.time_base {
                let frames_per_tick = f64::from(base) * f64::from(format.rate);
                if let Some(target) = self.seek_to {
                    start = ((target.get() as f64 - packet.pts.get() as f64) * frames_per_tick)
                        .round() as usize;
                }
                if self.aac {
                    let packet_frames =
                        (packet.dur.get() as f64 * frames_per_tick).round() as usize;
                    if packet_frames != 0 {
                        end = end.min(packet_frames);
                    }
                    if let Some(window) = &self.aac_window {
                        let pts = (packet.pts.get() as f64 * frames_per_tick).round() as i128;
                        if pts >= i128::from(window.end) {
                            return Ok(false);
                        }
                        start = start.max((i128::from(window.start) - pts).max(0) as usize);
                        end = end.min((i128::from(window.end) - pts) as usize);
                    }
                }
            }
            if start >= end {
                continue;
            }
            self.seek_to = None;
            audio.copy_to_vec_interleaved(&mut self.samples);
            self.samples.truncate(end * format.channels);
            self.cursor = start * format.channels;
            self.format = format;
            self.validate_format()?;
            return Ok(true);
        }
    }

    pub(super) fn push(&mut self, track_id: i64, token: u64, pipe: &mut Pipe) -> Result<bool> {
        while pipe.blocks.slots() > 0 {
            if self.cursor == self.samples.len() && (self.eof || !self.packet()?) {
                self.eof = true;
                return Ok(true);
            }
            let channels = self.format.channels;
            let len = (self.samples.len() - self.cursor).min(BLOCK_SAMPLES / channels * channels);
            let mut block = Block {
                token,
                track_id,
                frames: len / channels,
                start_frame: self.frames,
                position: self.position,
                samples: [0.0; BLOCK_SAMPLES],
            };
            block.samples[..len].copy_from_slice(&self.samples[self.cursor..self.cursor + len]);
            pipe.state.pending.fetch_add(1, Relaxed);
            // The producer checked for a free slot. Only the consumer can change that now.
            assert!(pipe.blocks.push(block).is_ok());
            self.cursor += len;
            self.frames += (len / channels) as u64;
        }
        Ok(false)
    }
}

fn aac_window(
    reader: &mut dyn FormatReader,
    path: &Path,
    track_id: u32,
    time_base: Option<TimeBase>,
    rate: u32,
) -> Option<Range<u64>> {
    // Symphonia's MP4 demuxer currently leaves AAC encoder delay and padding in the
    // packets. Prefer the sample-exact iTunes metadata when the file supplies it.
    if let Some(metadata) = reader.metadata().current() {
        for tag in &metadata.media.tags {
            if tag.raw.key.rsplit(':').next() == Some("iTunSMPB")
                && let RawValue::String(value) = &tag.raw.value
            {
                let mut fields = value.split_ascii_whitespace().skip(1);
                if let (Some(delay), Some(length)) = (fields.next(), fields.nth(1))
                    && let (Ok(delay), Ok(length)) = (
                        u64::from_str_radix(delay, 16),
                        u64::from_str_radix(length, 16),
                    )
                    && length != 0
                    && let Some(end) = delay.checked_add(length)
                {
                    return Some(delay..end);
                }
            }
        }
    }

    let mut file = File::open(path).ok()?;
    let size = file.metadata().ok()?.len();
    let movie = mp4_atom(&mut file, 0..size, b"moov")?.0;
    let header = mp4_atom(&mut file, movie.clone(), b"mvhd")?.0;
    let movie_scale = match mp4_bytes::<1>(&mut file, &header, 0)?[0] {
        0 => 12,
        1 => 20,
        _ => return None,
    };
    let movie_scale = u32::from_be_bytes(mp4_bytes(&mut file, &header, movie_scale)?);
    let mut tracks = movie;
    while let Some((track, end)) = mp4_atom(&mut file, tracks.clone(), b"trak") {
        tracks.start = end;
        let header = mp4_atom(&mut file, track.clone(), b"tkhd")?.0;
        let id_offset = match mp4_bytes::<1>(&mut file, &header, 0)?[0] {
            0 => 12,
            1 => 20,
            _ => continue,
        };
        if u32::from_be_bytes(mp4_bytes(&mut file, &header, id_offset)?) != track_id {
            continue;
        }
        let edits = mp4_atom(&mut file, track, b"edts")?.0;
        let list = mp4_atom(&mut file, edits, b"elst")?.0;
        // A single, normal-speed edit describes one contiguous window. Other edits
        // can intentionally insert gaps or reorder media and cannot be treated as trim.
        if u32::from_be_bytes(mp4_bytes(&mut file, &list, 4)?) != 1 || movie_scale == 0 {
            return None;
        }
        let (duration, start, rate_offset) = match mp4_bytes::<1>(&mut file, &list, 0)?[0] {
            0 => (
                u64::from(u32::from_be_bytes(mp4_bytes(&mut file, &list, 8)?)),
                i64::from(i32::from_be_bytes(mp4_bytes(&mut file, &list, 12)?)),
                16,
            ),
            1 => (
                u64::from_be_bytes(mp4_bytes(&mut file, &list, 8)?),
                i64::from_be_bytes(mp4_bytes(&mut file, &list, 16)?),
                24,
            ),
            _ => return None,
        };
        if start < 0
            || duration == 0
            || mp4_bytes::<4>(&mut file, &list, rate_offset)? != [0, 1, 0, 0]
        {
            return None;
        }
        let start = (start as f64 * f64::from(time_base?) * f64::from(rate)).round() as u64;
        let length = (duration as f64 / f64::from(movie_scale) * f64::from(rate)).round() as u64;
        return Some(start..start.checked_add(length)?);
    }
    None
}

fn mp4_bytes<const N: usize>(file: &mut File, range: &Range<u64>, offset: u64) -> Option<[u8; N]> {
    let pos = range.start.checked_add(offset)?;
    if pos.checked_add(N as u64)? > range.end {
        return None;
    }
    let mut bytes = [0; N];
    file.seek(SeekFrom::Start(pos)).ok()?;
    file.read_exact(&mut bytes).ok()?;
    Some(bytes)
}

fn mp4_atom(file: &mut File, mut parent: Range<u64>, kind: &[u8; 4]) -> Option<(Range<u64>, u64)> {
    while parent.start < parent.end {
        let header: [u8; 8] = mp4_bytes(file, &parent, 0)?;
        let (size, header_size) = match u32::from_be_bytes(header[..4].try_into().ok()?) {
            0 => (parent.end - parent.start, 8),
            1 => (u64::from_be_bytes(mp4_bytes(file, &parent, 8)?), 16),
            size => (u64::from(size), 8),
        };
        let end = parent.start.checked_add(size)?;
        if size < header_size || end > parent.end {
            return None;
        }
        if &header[4..] == kind {
            return Some((parent.start + header_size..end, end));
        }
        parent.start = end;
    }
    None
}

struct DecodeJob {
    playback: Playback,
    decoder: Option<Decoder>,
    following: Option<Decoder>,
    next_failed: bool,
    following_error: Option<String>,
    pipe: Option<Pipe>,
    error: Option<String>,
}

impl DecodeJob {
    fn new(playback: Playback, root: &Path) -> Self {
        let opened = Self::open(root, &playback.song, playback.position);
        let (decoder, error) = match opened {
            Ok(decoder) => (Some(decoder), None),
            Err(error) => (None, Some(format!("{error:#}"))),
        };
        Self {
            playback,
            decoder,
            following: None,
            next_failed: false,
            following_error: None,
            pipe: None,
            error,
        }
    }

    fn open(root: &Path, song: &Song, position: Duration) -> Result<Decoder> {
        let path = root.join(&song.track.path);
        Decoder::open(&path, position).with_context(|| format!("decoding {}", path.display()))
    }

    fn promote(&mut self) -> bool {
        if self
            .playback
            .next
            .as_ref()
            .is_some_and(|song| song.token == self.playback.timeline.audible.load(Acquire))
        {
            self.playback.song = self.playback.next.take().unwrap();
            self.decoder = self.following.take();
            self.error = self.following_error.take();
            self.next_failed = false;
            return true;
        }
        false
    }

    fn step(&mut self, root: &Path, device: &Sender<DeviceCommand>) -> Result<bool> {
        self.promote();
        if self.error.is_some() {
            return Ok(false);
        }
        if self
            .pipe
            .as_ref()
            .is_some_and(|pipe| pipe.state.failed.load(Acquire))
        {
            bail!("audio stream failed");
        }
        if let Some(decoder) = &mut self.decoder {
            let pipe = match &mut self.pipe {
                Some(pipe) => pipe,
                slot => slot.insert(request_stream(
                    device,
                    decoder.format,
                    &self.playback.timeline,
                )?),
            };
            let song = &self.playback.song;
            let eof = decoder.push(song.track.id, song.token, pipe)?;
            if eof || pipe.state.pending.load(Acquire) >= pipe.prefill {
                pipe.state.ready.store(true, Release);
            }
            if !eof {
                return Ok(false);
            }
            self.decoder = None;
        }

        let drained = self.pipe.as_ref().is_none_or(Pipe::drained);
        let Some(song) = &self.playback.next else {
            return Ok(drained);
        };
        if self.next_failed {
            return Ok(drained);
        }
        if self.following.is_none() {
            match Self::open(root, song, Duration::ZERO) {
                Ok(decoder) => self.following = Some(decoder),
                Err(_) => {
                    // Let the player select this track and report the failure as its current song.
                    self.next_failed = true;
                    return Ok(drained);
                }
            }
        }
        let decoder = self.following.as_mut().unwrap();
        if self
            .pipe
            .as_ref()
            .is_none_or(|pipe| pipe.format != decoder.format)
        {
            if !drained {
                return Ok(false);
            }
            match request_stream(device, decoder.format, &self.playback.timeline) {
                Ok(pipe) => self.pipe = Some(pipe),
                Err(_) => {
                    self.next_failed = true;
                    self.pipe = None;
                    return Ok(true);
                }
            }
        }
        let pipe = self.pipe.as_mut().unwrap();
        match decoder.push(song.track.id, song.token, pipe) {
            Ok(eof) => {
                pipe.state.ready.store(true, Release);
                if eof && decoder.frames == 0 {
                    self.next_failed = true;
                }
            }
            Err(error) => {
                self.next_failed = true;
                if decoder.frames != 0 {
                    self.following_error = Some(format!("{}: {error:#}", song.track.path));
                    pipe.state.ready.store(true, Release);
                }
            }
        }
        Ok(false)
    }
}

fn request_stream(
    device: &Sender<DeviceCommand>,
    format: Format,
    timeline: &Arc<Timeline>,
) -> Result<Pipe> {
    let (reply, result) = mpsc::channel();
    device
        .send(DeviceCommand::Open(format, Arc::clone(timeline), reply))
        .map_err(|_| anyhow!("audio thread exited"))?;
    result.recv().context("audio thread exited")?
}

pub(super) fn decode_thread(
    root: PathBuf,
    commands: Receiver<Command>,
    device: &Sender<DeviceCommand>,
    shared: &PlaybackSync,
) {
    let mut job: Option<DecodeJob> = None;
    loop {
        let command = if job.is_some() {
            commands.recv_timeout(POLL)
        } else {
            commands.recv().map_err(|_| RecvTimeoutError::Disconnected)
        };
        match command {
            Ok(Command::Play(playback)) => {
                if playback.timeline.generation != shared.generation.load(Acquire) {
                    continue;
                }
                let _ = device.send(DeviceCommand::Close);
                job = Some(DecodeJob::new(playback, &root));
            }
            Ok(Command::Stop) => {
                let _ = device.send(DeviceCommand::Close);
                job = None;
            }
            Ok(Command::Next(next)) => {
                if let Some(job) = &mut job {
                    job.promote();
                    job.playback.next = next;
                    job.following = None;
                    job.next_failed = false;
                    job.following_error = None;
                }
            }
            Ok(Command::Shutdown) | Err(RecvTimeoutError::Disconnected) => return,
            Err(RecvTimeoutError::Timeout) => {}
        }
        let Some(active) = &mut job else {
            continue;
        };
        let generation = active.playback.timeline.generation;
        if generation != shared.generation.load(Acquire) {
            continue;
        }
        let finished = if active.error.is_none() {
            match active.step(&root, device) {
                Ok(finished) => finished,
                Err(error) => {
                    active.error = Some(format!("{}: {error:#}", active.playback.song.track.path));
                    false
                }
            }
        } else {
            false
        };
        // Delivery and MPD commands use the same order, so a replace or seek cannot
        // leave a terminal event belonging to the former playback in the channel.
        if (finished || active.error.is_some() || shared.started.load(Acquire))
            && let Ok(_transition) = shared.transitions.try_lock()
        {
            let _callback = shared.lock_and_flush();
            if generation != shared.generation.load(Acquire) {
                continue;
            }
            let switched = active.promote();
            let next = active.playback.next.as_ref().map_or(0, |song| song.token);
            let event = if let Some(error) = active.error.take() {
                Some(OutputEvent::Error(error))
            } else if finished && !switched && next == active.playback.timeline.next.load(Acquire) {
                Some(OutputEvent::Finished)
            } else {
                None
            };
            if let Some(event) = event {
                let _ = shared.events.send(event);
                let _ = device.send(DeviceCommand::Close);
                job = None;
            }
        }
    }
}

#[cfg(test)]
pub(super) mod tests {
    use std::io::Write;

    use super::*;

    pub(in crate::local) const WAV: Format = Format {
        rate: 8_000,
        channels: 1,
    };

    pub(in crate::local) fn write_wav(path: &Path, frames: u32, sample: i16) -> Result<()> {
        let mut file = File::create(path)?;
        let bytes = frames * 2;
        file.write_all(b"RIFF")?;
        file.write_all(&(36 + bytes).to_le_bytes())?;
        file.write_all(b"WAVEfmt ")?;
        file.write_all(&16_u32.to_le_bytes())?;
        file.write_all(&1_u16.to_le_bytes())?;
        file.write_all(&1_u16.to_le_bytes())?;
        file.write_all(&WAV.rate.to_le_bytes())?;
        file.write_all(&(WAV.rate * 2).to_le_bytes())?;
        file.write_all(&2_u16.to_le_bytes())?;
        file.write_all(&16_u16.to_le_bytes())?;
        file.write_all(b"data")?;
        file.write_all(&bytes.to_le_bytes())?;
        for _ in 0..frames {
            file.write_all(&sample.to_le_bytes())?;
        }
        Ok(())
    }

    #[test]
    fn decoder_wav_format_and_frame_count() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let path = temp.path().join("track.wav");
        write_wav(&path, 805, 16_384)?;
        let mut decoder = Decoder::open(&path, Duration::ZERO)?;
        assert_eq!(decoder.format, WAV);

        let (mut pipe, mut samples) = Pipe::new(WAV);
        assert!(decoder.push(10, 1, &mut pipe)?);
        let mut frames = 0;
        while let Ok(block) = samples.pop() {
            assert_eq!(block.track_id, 10);
            assert_eq!(block.start_frame, frames);
            assert!(
                block.samples[..block.frames]
                    .iter()
                    .all(|&sample| sample == 0.5)
            );
            frames += block.frames as u64;
        }
        assert_eq!(frames, 805);

        let mut decoder = Decoder::open(&path, Duration::from_millis(37))?;
        assert!(decoder.push(10, 1, &mut pipe)?);
        assert_eq!(decoder.frames, 805 - 296);
        Ok(())
    }
}
