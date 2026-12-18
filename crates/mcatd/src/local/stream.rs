use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering::*},
        mpsc::{Receiver, Sender},
    },
    time::{Duration, Instant},
};

use anyhow::{Context, Result, bail, ensure};
use cpal::{
    FromSample, SampleFormat, SizedSample, StreamConfig,
    traits::{DeviceTrait, HostTrait, StreamTrait},
};
use rtrb::{Consumer, Producer, RingBuffer};

use super::{CallbackGuard, PlaybackSync, Timeline, nanos};

pub(super) const BLOCK_SAMPLES: usize = 256;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) struct Format {
    pub(super) rate: u32,
    pub(super) channels: usize,
}

pub(super) struct Block {
    pub(super) token: u64,
    pub(super) track_id: i64,
    pub(super) frames: usize,
    pub(super) start_frame: u64,
    pub(super) position: Duration,
    pub(super) samples: [f32; BLOCK_SAMPLES],
}

pub(super) struct PipeState {
    pub(super) pending: AtomicUsize,
    tail: AtomicU64,
    pub(super) failed: AtomicBool,
    pub(super) ready: AtomicBool,
    clock: Instant,
}

pub(super) struct Pipe {
    pub(super) format: Format,
    pub(super) blocks: Producer<Block>,
    pub(super) state: Arc<PipeState>,
    pub(super) prefill: usize,
}

impl Pipe {
    pub(super) fn new(format: Format) -> (Self, Consumer<Block>) {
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

    pub(super) fn drained(&self) -> bool {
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

pub(super) enum DeviceCommand {
    Open(Format, Arc<Timeline>, Sender<Result<Pipe>>),
    Close,
}

pub(super) fn device_thread(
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        local::decoder::{
            Decoder,
            tests::{WAV, write_wav},
        },
        output::OutputEvent,
    };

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
