use std::{
    fs::File,
    io::{Read, Seek, SeekFrom},
    ops::Range,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicI64, AtomicU32, AtomicU64, AtomicUsize, Ordering::*},
        mpsc::{self, Receiver, RecvTimeoutError, Sender},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

use anyhow::{Context, Result, anyhow, bail, ensure};
use cpal::{
    FromSample, SampleFormat, SizedSample, StreamConfig,
    traits::{DeviceTrait, HostTrait, StreamTrait},
};
use mcat_core::Track;
use rtrb::{Consumer, Producer, RingBuffer};
use symphonia::{
    core::{
        codecs::{
            CodecParameters,
            audio::{AudioDecoder, well_known::CODEC_ID_AAC},
        },
        errors::Error as DecodeError,
        formats::{FormatReader, SeekMode, SeekTo, TrackType, probe::Hint},
        io::MediaSourceStream,
        meta::RawValue,
        units::{Time, TimeBase, Timestamp},
    },
    default::{get_codecs, get_probe},
};
use tokio::sync::mpsc::UnboundedSender;

use crate::output::{Output, OutputEvent};

const BLOCK_SAMPLES: usize = 256;
const POLL: Duration = Duration::from_millis(2);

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

    fn play(&mut self, track: &Track) -> Result<()> {
        self.next = None;
        let song = self.song(track);
        self.start(song, Duration::ZERO, false)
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
        let position = if song.track.duration.is_zero() {
            pos
        } else {
            pos.min(song.track.duration)
        };
        self.start(song, position, self.shared.paused.load(Acquire))
    }

    fn elapsed(&self) -> Duration {
        Duration::from_nanos(self.timeline.elapsed.load(Acquire))
    }

    fn set_volume(&mut self, percent: u8) {
        // A squared gain gives finer control at low volumes.
        let gain = (f32::from(percent.min(100)) / 100.0).powi(2);
        self.shared.volume.store(gain.to_bits(), Relaxed);
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct Format {
    rate: u32,
    channels: usize,
}

struct Decoder {
    reader: Box<dyn FormatReader>,
    codec: Box<dyn AudioDecoder>,
    track_id: u32,
    time_base: Option<TimeBase>,
    seek_to: Option<Timestamp>,
    aac_window: Option<Range<u64>>,
    aac: bool,
    position: Duration,
    format: Format,
    samples: Vec<f32>,
    cursor: usize,
    frames: u64,
    eof: bool,
}

impl Decoder {
    fn open(path: &Path, position: Duration) -> Result<Self> {
        let source = MediaSourceStream::new(Box::new(File::open(path)?), Default::default());
        let mut hint = Hint::new();
        if let Some(extension) = path.extension().and_then(|ext| ext.to_str()) {
            hint.with_extension(extension);
        }
        let mut reader =
            get_probe().probe(&hint, source, Default::default(), Default::default())?;
        let track = reader
            .default_track(TrackType::Audio)
            .context("no audio track")?;
        let Some(CodecParameters::Audio(params)) = &track.codec_params else {
            bail!("missing audio codec parameters");
        };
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

    fn push(&mut self, track_id: i64, token: u64, pipe: &mut Pipe) -> Result<bool> {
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

struct Block {
    token: u64,
    track_id: i64,
    frames: usize,
    start_frame: u64,
    position: Duration,
    samples: [f32; BLOCK_SAMPLES],
}

struct PipeState {
    pending: AtomicUsize,
    tail: AtomicU64,
    failed: AtomicBool,
    ready: AtomicBool,
    clock: Instant,
}

struct Pipe {
    format: Format,
    blocks: Producer<Block>,
    state: Arc<PipeState>,
    prefill: usize,
}

impl Pipe {
    fn new(format: Format) -> (Self, Consumer<Block>) {
        let frames_per_block = BLOCK_SAMPLES / format.channels;
        let capacity = (format.rate as usize * 3 / 4)
            .div_ceil(frames_per_block)
            .max(1);
        let (blocks, consumer) = RingBuffer::new(capacity);
        let state = Arc::new(PipeState {
            pending: AtomicUsize::new(0),
            tail: AtomicU64::new(0),
            failed: AtomicBool::new(false),
            ready: AtomicBool::new(false),
            clock: Instant::now(),
        });
        (
            Self {
                format,
                blocks,
                state,
                prefill: (capacity / 10).max(1),
            },
            consumer,
        )
    }

    fn drained(&self) -> bool {
        self.state.pending.load(Acquire) == 0
            && nanos(self.state.clock.elapsed()) >= self.state.tail.load(Acquire)
    }
}

struct Renderer {
    blocks: Consumer<Block>,
    state: Arc<PipeState>,
    timeline: Arc<Timeline>,
    shared: Arc<PlaybackSync>,
    format: Format,
    block: Option<Block>,
    frame: usize,
}

impl Renderer {
    fn render<T: SizedSample + FromSample<f32>>(
        &mut self,
        data: &mut [T],
        channels: usize,
        latency: Duration,
    ) {
        data.fill(T::from_sample(0.0));
        if !self.state.ready.load(Acquire) || self.shared.paused.load(SeqCst) {
            return;
        }
        self.timeline.rendering.store(true, SeqCst);
        let rendering = CallbackGuard(&self.timeline.rendering);
        if self.shared.paused.load(SeqCst) {
            return;
        }
        let gain = f32::from_bits(self.shared.volume.load(Relaxed));
        let mut written = 0;
        let mut released = 0;
        // A queue edit can invalidate a predecoded suffix. Bound the work spent discarding
        // it in a callback even if the decoder is adding more blocks concurrently.
        let mut discarded = 0;
        while written < data.len() / channels
            && self.shared.generation.load(Acquire) == self.timeline.generation
            && !self.shared.paused.load(Acquire)
        {
            if self.block.is_none() {
                self.block = self.blocks.pop().ok();
                self.frame = 0;
            }
            let Some(block) = &self.block else {
                break;
            };
            let switching = block.token != self.timeline.audible.load(Relaxed);
            let _guard = if switching {
                let Some(guard) = self.shared.try_gate() else {
                    break;
                };
                if block.token != self.timeline.next.load(Acquire) {
                    self.block = None;
                    released += 1;
                    discarded += 1;
                    if discarded == 16 {
                        break;
                    }
                    continue;
                }
                if self.shared.generation.load(Acquire) != self.timeline.generation
                    || self.shared.paused.load(Acquire)
                {
                    break;
                }
                Some(guard)
            } else {
                None
            };

            let frames = (block.frames - self.frame).min(data.len() / channels - written);
            for dst in
                data[written * channels..(written + frames) * channels].chunks_exact_mut(channels)
            {
                let start = self.frame * self.format.channels;
                let src = &block.samples[start..start + self.format.channels];
                if src.len() == 1 {
                    dst.fill(T::from_sample(src[0] * gain));
                } else {
                    for (dst, sample) in dst.iter_mut().zip(src) {
                        *dst = T::from_sample(*sample * gain);
                    }
                }
                self.frame += 1;
            }
            written += frames;
            let position = block.position
                + Duration::from_secs_f64(
                    (block.start_frame + self.frame as u64) as f64 / f64::from(self.format.rate),
                );
            self.timeline.elapsed.store(nanos(position), Release);
            if switching {
                self.timeline.audible.store(block.token, Release);
                self.shared.started_id.store(block.track_id, Relaxed);
                self.shared.started.store(true, Release);
            }
            if self.frame == block.frames {
                self.block = None;
                released += 1;
            }
        }
        if written != 0 {
            let duration = Duration::from_secs_f64(written as f64 / f64::from(self.format.rate));
            self.state.tail.store(
                nanos(self.state.clock.elapsed() + latency + duration),
                Release,
            );
        }
        self.state.pending.fetch_sub(released, Release);
        drop(rendering);
    }
}

enum DeviceCommand {
    Open(Format, Arc<Timeline>, Sender<Result<Pipe>>),
    Close,
}

fn device_thread(
    commands: Receiver<DeviceCommand>,
    ready: Sender<Result<()>>,
    shared: Arc<PlaybackSync>,
) {
    let setup = (|| {
        let device = cpal::default_host()
            .default_output_device()
            .context("no default audio device")?;
        let default = device
            .default_output_config()
            .context("reading default output configuration")?;
        let config = default.config();
        let format = Format {
            rate: config.sample_rate,
            channels: usize::from(config.channels),
        };
        ensure!(
            (1..=BLOCK_SAMPLES).contains(&format.channels),
            "unsupported default channel count"
        );
        let (stream, _) = build_stream(
            &device,
            format,
            &config,
            default.sample_format(),
            Arc::default(),
            &shared,
        )
        .context("opening default audio device")?;
        drop(stream);
        Ok((device, default))
    })();
    let (device, default) = match setup {
        Ok(setup) => setup,
        Err(error) => {
            let _ = ready.send(Err(error));
            return;
        }
    };
    if ready.send(Ok(())).is_err() {
        return;
    }
    let mut stream = None;
    for command in commands {
        drop(stream.take());
        let DeviceCommand::Open(format, timeline, reply) = command else {
            continue;
        };
        match open_stream(&device, &default, format, timeline, &shared) {
            Ok((opened, pipe)) => {
                if reply.send(Ok(pipe)).is_ok() {
                    stream = Some(opened);
                }
            }
            Err(error) => {
                let _ = reply.send(Err(error));
            }
        }
    }
}

fn open_stream(
    device: &cpal::Device,
    default: &cpal::SupportedStreamConfig,
    format: Format,
    timeline: Arc<Timeline>,
    shared: &Arc<PlaybackSync>,
) -> Result<(cpal::Stream, Pipe)> {
    let native = StreamConfig {
        sample_rate: format.rate,
        channels: format.channels as u16,
        ..default.config()
    };
    let default_sample = default.sample_format();
    let mut last_error = match build_stream(
        device,
        format,
        &native,
        default_sample,
        Arc::clone(&timeline),
        shared,
    ) {
        Ok(opened) => return Ok(opened),
        Err(error) => error,
    };
    tracing::warn!(
        rate = format.rate, channels = format.channels, %last_error,
        "Native audio configuration rejected, trying compatible device formats"
    );

    // ponytail: No resampler. Add rubato if a device rejects a track's sample rate.
    let mut configs: Vec<_> = device
        .supported_output_configs()?
        .filter_map(|range| range.try_with_sample_rate(format.rate))
        .filter(|config| {
            let channels = usize::from(config.channels());
            channels == format.channels || (format.channels == 1 && channels == 2)
        })
        .collect();
    configs.sort_by_key(|config| {
        (
            usize::from(config.channels()).abs_diff(format.channels),
            config.sample_format() != default_sample,
        )
    });
    for config in configs {
        let sample = config.sample_format();
        let config = config.config();
        if config.channels == native.channels && sample == default_sample {
            continue;
        }
        match build_stream(
            device,
            format,
            &config,
            sample,
            Arc::clone(&timeline),
            shared,
        ) {
            Ok(opened) => return Ok(opened),
            Err(error) => last_error = error,
        }
    }
    Err(last_error).with_context(|| {
        format!(
            "no compatible output for {} Hz, {} channels",
            format.rate, format.channels
        )
    })
}

fn build_stream(
    device: &cpal::Device,
    format: Format,
    config: &StreamConfig,
    sample: SampleFormat,
    timeline: Arc<Timeline>,
    shared: &Arc<PlaybackSync>,
) -> Result<(cpal::Stream, Pipe)> {
    let (pipe, blocks) = Pipe::new(format);
    let mut renderer = Renderer {
        blocks,
        state: Arc::clone(&pipe.state),
        timeline,
        shared: Arc::clone(shared),
        format,
        block: None,
        frame: 0,
    };
    let channels = usize::from(config.channels);
    let failed = Arc::clone(&pipe.state);
    macro_rules! build {
        ($sample:ty) => {
            device.build_output_stream(
                *config,
                move |data: &mut [$sample], info| {
                    let ts = info.timestamp();
                    renderer.render(data, channels, ts.playback.duration_since(ts.callback));
                },
                move |_| failed.failed.store(true, Release),
                None,
            )?
        };
    }
    let stream = match sample {
        SampleFormat::F32 => build!(f32),
        SampleFormat::F64 => build!(f64),
        SampleFormat::I8 => build!(i8),
        SampleFormat::I16 => build!(i16),
        SampleFormat::I24 => build!(cpal::I24),
        SampleFormat::I32 => build!(i32),
        SampleFormat::I64 => build!(i64),
        SampleFormat::U8 => build!(u8),
        SampleFormat::U16 => build!(u16),
        SampleFormat::U32 => build!(u32),
        SampleFormat::U64 => build!(u64),
        _ => bail!("unsupported device sample format {sample}"),
    };
    stream.play()?;
    Ok((stream, pipe))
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

fn decode_thread(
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
mod tests {
    use std::io::Write;

    use super::*;

    const WAV: Format = Format {
        rate: 8_000,
        channels: 1,
    };

    fn write_wav(path: &Path, frames: u32, sample: i16) -> Result<()> {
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

    #[test]
    fn decoder_gapless_wav_boundary() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let (mut pipe, blocks) = Pipe::new(WAV);
        for (token, (id, length, sample)) in [(10, 305, 16_384), (20, 193, -16_384)]
            .into_iter()
            .enumerate()
        {
            let path = temp.path().join(format!("{id}.wav"));
            write_wav(&path, length, sample)?;
            let mut decoder = Decoder::open(&path, Duration::ZERO)?;
            assert_eq!(decoder.format, WAV);
            assert!(decoder.push(id, token as u64 + 1, &mut pipe)?);
        }

        let (tx, mut events) = tokio::sync::mpsc::unbounded_channel();
        let shared = Arc::new(PlaybackSync::new(tx));
        let timeline = Arc::new(Timeline {
            audible: AtomicU64::new(1),
            next: AtomicU64::new(2),
            ..Timeline::default()
        });
        let mut renderer = Renderer {
            blocks,
            state: Arc::clone(&pipe.state),
            timeline: Arc::clone(&timeline),
            shared: Arc::clone(&shared),
            format: WAV,
            block: None,
            frame: 0,
        };
        pipe.state.ready.store(true, Release);
        let mut audio = [0.0_f32; 499];
        renderer.render(&mut audio[..304], 1, Duration::ZERO);
        drop(shared.lock_and_flush());
        assert!(events.try_recv().is_err());
        assert_eq!(timeline.elapsed.load(Acquire), 38_000_000);

        shared.paused.store(true, SeqCst);
        let mut paused = [1.0_f32; 32];
        renderer.render(&mut paused, 1, Duration::ZERO);
        assert_eq!(paused, [0.0; 32]);
        assert_eq!(timeline.elapsed.load(Acquire), 38_000_000);
        shared.paused.store(false, Release);

        renderer.render(&mut audio[304..], 1, Duration::ZERO);
        drop(shared.lock_and_flush());
        assert!(matches!(events.try_recv(), Ok(OutputEvent::Started(20))));
        assert!(events.try_recv().is_err());
        assert_eq!(audio[..305], [0.5; 305]);
        assert_eq!(audio[305..498], [-0.5; 193]);
        assert_eq!(audio[498], 0.0);
        assert_eq!(timeline.elapsed.load(Acquire), 24_125_000);
        assert_eq!(pipe.state.pending.load(Acquire), 0);
        Ok(())
    }
}
