//! `CoreAudio` callbacks move mono frames through bounded, allocation-free rings.
//! Conversion runs outside the callbacks at the native rates of the devices.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{Sample, Stream, StreamConfig};
use fixed_resample::audioadapter_buffers::direct::InterleavedSlice;
use fixed_resample::{Interleaved, LastPacketInfo, PacketResampler, ResamplerConfig};
use rtrb::{Consumer, Producer, RingBuffer};

use crate::Result;

const MIC_RATE: u32 = 16_000;
const SPEECH_RATE: u32 = 24_000;
const OPEN_TIMEOUT: Duration = Duration::from_secs(3);

pub(super) struct Devices {
    input: Stream,
    recording_since: Option<Instant>,
    capture: Consumer<f32>,
    microphone: Converter,
    output: Stream,
    last_play: Option<Instant>,
    playback: Producer<f32>,
    speaker: Converter,
    discard: Arc<AtomicUsize>,
    failed: Arc<AtomicBool>,
}

type Setup<T> = std::result::Result<T, &'static str>;

impl Devices {
    pub(super) fn open() -> Setup<Self> {
        let host = cpal::default_host();
        let mic = host
            .default_input_device()
            .ok_or("microphone unavailable")?;
        let source = mic
            .default_input_config()
            .map_err(|_| "microphone format unavailable")?
            .config();
        let source_rate = rate(&source)?;
        let failed = Arc::new(AtomicBool::new(false));
        // A flag only reports failure. The ring publishes its own samples.
        let error = || {
            let failed = Arc::clone(&failed);
            move |_: cpal::Error| failed.store(true, Ordering::Relaxed)
        };
        let (mut writer, capture) = RingBuffer::new(source_rate / 2);
        let channels = source.channels;
        let overrun = Arc::clone(&failed);
        let input = mic
            .build_input_stream(
                source,
                move |frames: &[f32], _| {
                    if !mix(frames, channels, &mut writer) {
                        overrun.store(true, Ordering::Relaxed);
                    }
                },
                error(),
                Some(OPEN_TIMEOUT),
            )
            .map_err(|_| "could not prepare microphone")?;

        // Bind to this device by ID so unplugging headphones cannot reroute
        // a private answer to the Mac's speakers.
        let id = host
            .default_output_device()
            .ok_or("speaker unavailable")?
            .id()
            .map_err(|_| "unknown playback device")?;
        let speaker = host.device_by_id(&id).ok_or("speaker disconnected")?;
        let target = speaker
            .default_output_config()
            .map_err(|_| "speaker format unavailable")?
            .config();
        let target_rate = rate(&target)?;
        let (playback, mut reader) = RingBuffer::new(target_rate * 15);
        let channels = usize::from(target.channels);
        let discard = Arc::new(AtomicUsize::new(0));
        let skip = Arc::clone(&discard);
        let output = speaker
            .build_output_stream(
                target,
                move |frames: &mut [f32], _| render(frames, channels, &mut reader, &skip),
                error(),
                Some(OPEN_TIMEOUT),
            )
            .map_err(|_| "could not prepare speaker")?;
        Ok(Self {
            input,
            output,
            recording_since: None,
            last_play: None,
            capture,
            playback,
            failed,
            discard,
            microphone: Converter::new(source.sample_rate, MIC_RATE),
            speaker: Converter::new(SPEECH_RATE, target.sample_rate),
        })
    }

    pub(super) fn check(&mut self) -> Result<()> {
        self.check_fault()?;
        if self
            .recording_since
            .is_some_and(|last| last.elapsed() > Duration::from_secs(2))
        {
            return Err("microphone stopped delivering samples".into());
        }
        if let Some(last) = self.last_play {
            if last.elapsed() > Duration::from_millis(300) && self.speaker.received != 0 {
                let tail = self.speaker.convert(&[], true)?;
                self.enqueue(&tail)?;
            }
            if last.elapsed() > Duration::from_millis(600) && self.queued() == 0 {
                self.output.pause()?;
                self.last_play = None;
            }
        }
        Ok(())
    }

    fn check_fault(&self) -> Result<()> {
        if self.failed.load(Ordering::Relaxed) {
            return Err("audio device disconnected or buffer overrun".into());
        }
        Ok(())
    }

    pub(super) fn start(&mut self) -> Result<()> {
        self.flush();
        self.check_fault()?;
        self.input.play()?;
        self.recording_since = Some(Instant::now());
        Ok(())
    }

    pub(super) fn recording(&self) -> bool {
        self.recording_since.is_some()
    }

    pub(super) fn speaking(&self) -> bool {
        // A temporarily empty ring can still have a resampler tail. check()
        // clears last_play only after the output stream drains and pauses.
        self.last_play.is_some()
    }

    pub(super) fn can_buffer_speech(&self) -> bool {
        // Keep about three seconds ahead in the 15-second ring. After a
        // flush the first write restarts the stream to discard the old tail.
        self.last_play.is_none() || self.queued() < self.playback.buffer().capacity() / 5
    }

    pub(super) fn stop(&mut self) -> Result<()> {
        if self.recording_since.take().is_some() {
            self.input.pause()?;
        }
        self.check_fault()
    }

    pub(super) fn samples(&mut self, finish: bool) -> Result<Option<Vec<i16>>> {
        let count = self.capture.slots();
        if count == 0 && !finish {
            return Ok(None);
        }
        let mut frames = vec![0.0; count];
        self.capture
            .pop_entire_slice(&mut frames)
            .map_err(|_| "microphone buffer unavailable")?;
        let mono = self.microphone.convert(&frames, finish)?;
        if !finish {
            self.recording_since = Some(Instant::now());
        }
        Ok((!mono.is_empty()).then(|| {
            mono.into_iter()
                .map(|value| i16::from_sample(value.clamp(-1.0, 1.0)))
                .collect()
        }))
    }

    fn queued(&self) -> usize {
        self.playback.buffer().capacity() - self.playback.slots()
    }

    pub(super) fn flush(&mut self) {
        if self.last_play.take().is_some() {
            if self.output.pause().is_err() {
                self.failed.store(true, Ordering::Relaxed);
            }
            // Only the paused stream can read. Publish the exact old prefix
            // before any new samples are appended.
            self.discard.store(self.queued(), Ordering::Release);
            self.speaker.clear();
        }
    }

    fn enqueue(&mut self, frames: &[f32]) -> Result<()> {
        self.playback
            .push_entire_slice(frames)
            .map_err(|_| "speech playback buffer full".into())
    }

    pub(super) fn play(&mut self, pcm: &[i16]) -> Result<()> {
        let samples: Vec<_> = pcm.iter().copied().map(f32::from_sample).collect();
        let frames = self.speaker.convert(&samples, false)?;
        self.enqueue(&frames)?;
        if self.last_play.is_none() {
            self.output.play()?;
        }
        self.last_play = Some(Instant::now());
        Ok(())
    }
}

fn rate(config: &StreamConfig) -> Setup<usize> {
    let rate = config.sample_rate;
    // Bound the FFT and ring sizes even for unusual virtual audio devices.
    if config.channels == 0 || !(8_000..=192_000).contains(&rate) || !rate.is_multiple_of(50) {
        return Err("unsupported device format");
    }
    usize::try_from(rate).map_err(|_| "invalid sample rate")
}

fn mix(frames: &[f32], channels: u16, writer: &mut Producer<f32>) -> bool {
    frames.chunks_exact(usize::from(channels)).all(|frame| {
        let sample = frame.iter().sum::<f32>() / f32::from(channels);
        sample.is_finite() && writer.push(sample).is_ok()
    })
}

fn render(frames: &mut [f32], channels: usize, reader: &mut Consumer<f32>, discard: &AtomicUsize) {
    // Acquire pairs with flush's publication before playback restarts.
    let skip = discard.swap(0, Ordering::Acquire);
    if skip != 0
        && let Ok(old) = reader.read_chunk(skip)
    {
        old.commit_all();
    }
    for frame in frames.chunks_exact_mut(channels) {
        frame.fill(reader.pop().unwrap_or(0.0).clamp(-1.0, 1.0));
    }
}

struct Converter {
    resampler: PacketResampler<f32, Interleaved<f32>>,
    received: u64,
    sent: u64,
}

impl Converter {
    fn new(source: u32, target: u32) -> Self {
        let config = ResamplerConfig {
            chunk_size: 240,
            ..ResamplerConfig::default()
        };
        Self {
            resampler: PacketResampler::new(1, source, target, config),
            received: 0,
            sent: 0,
        }
    }

    fn clear(&mut self) {
        self.resampler.reset();
        self.received = 0;
        self.sent = 0;
    }

    fn convert(&mut self, frames: &[f32], finish: bool) -> Result<Vec<f32>> {
        let input = InterleavedSlice::new(frames, 1, frames.len())?;
        self.received = self.received.strict_add(u64::try_from(frames.len())?);
        let last = finish.then(|| LastPacketInfo {
            desired_output_frames: Some(
                self.resampler
                    .out_alloc_frames(self.received)
                    .saturating_sub(self.sent),
            ),
        });
        let mut output = Vec::new();
        self.resampler.process(
            &input,
            None,
            None,
            |samples, _| output.extend_from_slice(samples),
            last,
            true,
        );
        if finish {
            self.clear();
        } else {
            self.sent = self.sent.strict_add(u64::try_from(output.len())?);
        }
        Ok(output)
    }
}

#[cfg(test)]
mod tests;
