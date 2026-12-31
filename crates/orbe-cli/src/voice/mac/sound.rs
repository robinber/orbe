//! `CoreAudio` callbacks move mono frames through bounded, allocation-free rings.
//! Conversion runs outside the callbacks at the native rates of the devices.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::time::{Duration, Instant};

use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{DeviceId, Sample, Stream, StreamConfig};
use fixed_resample::audioadapter_buffers::direct::InterleavedSlice;
use fixed_resample::{Interleaved, LastPacketInfo, PacketResampler, ResamplerConfig};
use rtrb::{Consumer, Producer, RingBuffer};

use crate::Result;

const MIC_RATE: u32 = 16_000;
const SPEECH_RATE: u32 = 24_000;
const OPEN_TIMEOUT: Duration = Duration::from_secs(3);
// Keep the output stream briefly open after the ring empties so CoreAudio and
// Bluetooth hardware buffers finish playing the final syllable before pause.
const OUTPUT_TAIL: Duration = Duration::from_millis(300);

enum OutputState {
    Idle,
    Playing { empty_since: Option<Instant> },
    Draining { empty_since: Option<Instant> },
    Flushing,
}

pub(super) struct Devices {
    route: Route,
    input: Stream,
    recording_since: Option<Instant>,
    delivered: bool,
    capture: Consumer<f32>,
    capture_chunk: usize,
    microphone: Converter,
    output: Stream,
    output_state: OutputState,
    playback: Producer<(u32, f32)>,
    speaker: Converter,
    generation: u32,
    active: Arc<AtomicU32>,
    faults: Arc<Faults>,
    input_rate_changed: Arc<AtomicBool>,
    output_rate_changed: Arc<AtomicBool>,
}

pub(super) type Setup<T> = std::result::Result<T, &'static str>;

// CoreAudio object numbers can change across a reconnect. CPAL's DeviceId
// contains the persistent UID. Never automatically substitute another device.
#[derive(Clone, PartialEq, Eq)]
pub(super) struct Route {
    mic: DeviceId,
    speaker: DeviceId,
}

impl Route {
    fn current(host: &cpal::Host) -> Setup<Self> {
        let devices = host.devices().map_err(|_| "could not list audio devices")?;
        let mic = built_in_microphone(devices.filter_map(|device| device.id().ok()))?;
        let speaker = host.default_output_device().ok_or("speaker unavailable")?;
        Ok(Self {
            mic,
            speaker: speaker.id().map_err(|_| "unknown playback device")?,
        })
    }

    fn select(previous: Option<&Self>, current: Setup<Self>) -> Setup<Option<Self>> {
        if previous.is_some() && current.as_ref().ok() != previous {
            return Ok(None);
        }
        current.map(Some)
    }
}

fn built_in_microphone(mut devices: impl Iterator<Item = DeviceId>) -> Setup<DeviceId> {
    // Match the CoreAudio UID, independent of the display name and system input.
    // An unrecognized Mac must never fall back to a headset or another microphone.
    devices
        .find(|id| id.host() == cpal::HostId::CoreAudio && id.id() == "BuiltInMicrophoneDevice")
        .ok_or("Mac built-in microphone unavailable")
}

#[derive(Default)]
struct Faults {
    disconnected: AtomicBool,
    failed: AtomicBool,
}

fn record_stream_error(kind: cpal::ErrorKind, faults: &Faults, rate_changed: &AtomicBool) {
    match kind {
        // CoreAudio AUHAL adapts to Bluetooth A2DP <-> HFP sample-rate switches
        // via an internal AudioConverter, while cpal's DisconnectManager pauses
        // the stream and emits StreamInvalidated. check() resumes it if active.
        cpal::ErrorKind::StreamInvalidated => rate_changed.store(true, Ordering::Release),
        // Transient CoreAudio kAudioDeviceProcessorOverload during profile switches
        // or heavy CPU load does not invalidate the stream; capture ring overruns
        // are tracked directly by mix().
        cpal::ErrorKind::Xrun => {}
        cpal::ErrorKind::DeviceNotAvailable => faults.disconnected.store(true, Ordering::Relaxed),
        _ => faults.failed.store(true, Ordering::Relaxed),
    }
}

impl Devices {
    pub(super) fn open(previous: Option<&Route>) -> Setup<Option<Self>> {
        let host = cpal::default_host();
        let Some(route) = Route::select(previous, Route::current(&host))? else {
            return Ok(None);
        };
        let mic = host
            .device_by_id(&route.mic)
            .ok_or("microphone disconnected")?;
        let source = mic
            .default_input_config()
            .map_err(|_| "microphone format unavailable")?
            .config();
        let source_rate = rate(&source)?;
        let faults = Arc::new(Faults::default());
        let input_rate_changed = Arc::new(AtomicBool::new(false));
        let output_rate_changed = Arc::new(AtomicBool::new(false));
        // Flags only report stream state. The rings publish their own samples.
        let error = |rate_changed: &Arc<AtomicBool>| {
            let faults = Arc::clone(&faults);
            let rate_changed = Arc::clone(rate_changed);
            move |err: cpal::Error| record_stream_error(err.kind(), &faults, &rate_changed)
        };
        let (mut writer, capture) = RingBuffer::new(source_rate / 2);
        let channels = source.channels;
        let overrun = Arc::clone(&faults);
        let input = mic
            .build_input_stream(
                source,
                move |frames: &[f32], _| {
                    if !mix(frames, channels, &mut writer) {
                        overrun.failed.store(true, Ordering::Relaxed);
                    }
                },
                error(&input_rate_changed),
                Some(OPEN_TIMEOUT),
            )
            .map_err(|_| "could not prepare microphone")?;

        // Bind to this device by ID so unplugging headphones cannot reroute
        // a private answer to the Mac's speakers.
        let speaker = host
            .device_by_id(&route.speaker)
            .ok_or("speaker disconnected")?;
        let target = speaker
            .default_output_config()
            .map_err(|_| "speaker format unavailable")?
            .config();
        let target_rate = rate(&target)?;
        let (playback, mut reader) = RingBuffer::new(target_rate * 15);
        let channels = usize::from(target.channels);
        let active = Arc::new(AtomicU32::new(0));
        let output_generation = Arc::clone(&active);
        let output = speaker
            .build_output_stream(
                target,
                move |frames: &mut [f32], _| {
                    render(frames, channels, &mut reader, &output_generation);
                },
                error(&output_rate_changed),
                Some(OPEN_TIMEOUT),
            )
            .map_err(|_| "could not prepare speaker")?;
        Ok(Some(Self {
            route,
            input,
            output,
            recording_since: None,
            delivered: false,
            output_state: OutputState::Idle,
            capture,
            capture_chunk: capture_chunk(source_rate),
            playback,
            faults,
            input_rate_changed,
            output_rate_changed,
            generation: 0,
            active,
            microphone: Converter::new(source.sample_rate, MIC_RATE),
            speaker: Converter::new(SPEECH_RATE, target.sample_rate),
        }))
    }

    pub(super) fn lost_route(&self) -> Option<Route> {
        self.faults
            .disconnected
            .load(Ordering::Relaxed)
            .then(|| self.route.clone())
    }

    pub(super) fn check(&mut self) -> Result<bool> {
        self.check_fault()?;
        if self
            .recording_since
            .is_some_and(|last| last.elapsed() > Duration::from_secs(2))
        {
            return Err("microphone stopped delivering samples".into());
        }
        let empty = self.queued() == 0;
        let mut stream_changed = false;
        match &mut self.output_state {
            OutputState::Idle => {}
            OutputState::Playing { empty_since } => {
                if !empty {
                    *empty_since = None;
                } else if empty_since.get_or_insert_with(Instant::now).elapsed() >= OUTPUT_TAIL {
                    if self.speaker.received != 0 {
                        let tail = self.speaker.convert(&[], true)?;
                        self.enqueue(&tail)?;
                        self.output_state = OutputState::Draining { empty_since: None };
                    } else {
                        self.output.pause()?;
                        self.output_state = OutputState::Idle;
                        stream_changed = true;
                    }
                }
            }
            OutputState::Draining { empty_since } => {
                if empty {
                    let since = *empty_since.get_or_insert_with(Instant::now);
                    if since.elapsed() >= OUTPUT_TAIL {
                        self.output.pause()?;
                        self.output_state = OutputState::Idle;
                        stream_changed = true;
                    }
                } else {
                    *empty_since = None;
                }
            }
            OutputState::Flushing => {
                if empty {
                    self.output.pause()?;
                    self.output_state = OutputState::Idle;
                    stream_changed = true;
                }
            }
        }
        // Resume active streams paused by cpal's DisconnectManager during a
        // Bluetooth A2DP <-> HFP sample-rate change.
        if self.input_rate_changed.swap(false, Ordering::AcqRel) && self.recording() {
            self.input.play()?;
            stream_changed = true;
        }
        if self.output_rate_changed.swap(false, Ordering::AcqRel)
            && !matches!(self.output_state, OutputState::Idle)
        {
            self.output.play()?;
            stream_changed = true;
        }
        Ok(stream_changed)
    }

    fn check_fault(&self) -> Result<()> {
        if self.faults.failed.load(Ordering::Relaxed) {
            return Err("audio stream error or buffer overrun".into());
        }
        Ok(())
    }

    pub(super) fn start(&mut self) -> Result<()> {
        self.flush();
        while self.capture.pop().is_ok() {}
        self.microphone.clear();
        self.check_fault()?;
        self.input_rate_changed.store(false, Ordering::Release);
        self.input.play()?;
        self.recording_since = Some(Instant::now());
        self.delivered = false;
        Ok(())
    }

    pub(super) fn recording(&self) -> bool {
        self.recording_since.is_some()
    }

    /// The microphone has started and its first sound was read.
    pub(super) fn listening(&self) -> bool {
        self.recording() && self.delivered
    }

    pub(super) fn speaking(&self) -> bool {
        matches!(
            self.output_state,
            OutputState::Playing { .. } | OutputState::Draining { .. }
        )
    }

    pub(super) fn idle(&self) -> bool {
        !self.recording() && matches!(self.output_state, OutputState::Idle)
    }

    pub(super) fn can_buffer_speech(&self) -> bool {
        // Keep about three seconds ahead in the 15-second ring, including while
        // a flushed prefix is still draining out of the output callback.
        !self.faults.disconnected.load(Ordering::Relaxed)
            && self.queued() < self.playback.buffer().capacity() / 5
    }

    pub(super) fn finish_speech(&mut self) -> Result<()> {
        if !matches!(self.output_state, OutputState::Playing { .. }) {
            return Ok(());
        }
        if self.speaker.received != 0 {
            let tail = self.speaker.convert(&[], true)?;
            self.enqueue(&tail)?;
        }
        self.output_state = OutputState::Draining { empty_since: None };
        Ok(())
    }

    pub(super) fn stop(&mut self) -> Result<()> {
        self.input_rate_changed.store(false, Ordering::Release);
        if self.recording_since.take().is_some()
            && let Err(error) = self.input.pause()
        {
            self.faults.failed.store(true, Ordering::Relaxed);
            return Err(error.into());
        }
        self.check_fault()
    }

    pub(super) fn samples(&mut self, finish: bool) -> Result<Option<Vec<i16>>> {
        let count = self.capture.slots();
        if !finish && count < self.capture_chunk {
            return Ok(None);
        }
        let mut frames = vec![0.0; count];
        self.capture
            .pop_entire_slice(&mut frames)
            .map_err(|_| "microphone buffer unavailable")?;
        let mono = self.microphone.convert(&frames, finish)?;
        if !finish {
            self.recording_since = Some(Instant::now());
            self.delivered = true;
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
        if !matches!(
            self.output_state,
            OutputState::Playing { .. } | OutputState::Draining { .. }
        ) {
            return;
        }
        // Advance the active generation so the running callback drops every
        // earlier frame without pausing or racing against an in-flight IOProc.
        self.generation = self.generation.wrapping_add(1);
        self.active.store(self.generation, Ordering::Release);
        self.speaker.clear();
        self.output_state = OutputState::Flushing;
    }

    fn enqueue(&mut self, frames: &[f32]) -> Result<()> {
        if frames.is_empty() {
            return Ok(());
        }
        let chunk = self
            .playback
            .write_chunk_uninit(frames.len())
            .map_err(|_| "speech playback buffer full")?;
        let generation = self.generation;
        let _ = chunk.fill_from_iter(frames.iter().map(|&sample| (generation, sample)));
        Ok(())
    }

    pub(super) fn play(&mut self, pcm: &[i16]) -> Result<()> {
        let samples: Vec<_> = pcm.iter().copied().map(f32::from_sample).collect();
        let frames = self.speaker.convert(&samples, false)?;
        self.enqueue(&frames)?;
        let resume = self.output_rate_changed.swap(false, Ordering::AcqRel);
        if matches!(self.output_state, OutputState::Idle) || resume {
            self.output.play()?;
        }
        self.output_state = OutputState::Playing { empty_since: None };
        Ok(())
    }
}

fn capture_chunk(source_rate: usize) -> usize {
    // 40 ms batches cut live WebSocket/TLS framing overhead 4x while staying
    // responsive; release flushes all remaining samples immediately.
    source_rate / 25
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

fn render(
    frames: &mut [f32],
    channels: usize,
    reader: &mut Consumer<(u32, f32)>,
    generation: &AtomicU32,
) {
    // Acquire pairs with flush's publication. If a flush+play happens after
    // our initial load, the reload after popping synchronizes with it via the ring.
    let mut active = generation.load(Ordering::Acquire);
    let mut stale = None;
    for frame in frames.chunks_exact_mut(channels) {
        let sample = loop {
            match reader.pop() {
                Ok((id, value)) if id == active => break value,
                Ok((id, value)) => {
                    if stale != Some(id) {
                        let latest = generation.load(Ordering::Acquire);
                        if latest != active {
                            active = latest;
                            if id == active {
                                stale = None;
                                break value;
                            }
                        }
                        stale = Some(id);
                    }
                }
                Err(_) => break 0.0,
            }
        };
        frame.fill(sample.clamp(-1.0, 1.0));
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
