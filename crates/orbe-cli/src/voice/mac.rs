//! Main-thread push-to-talk. `CoreAudio` prepares paused streams off the UI thread.

mod desktop;
mod sound;

use std::time::{Duration, Instant, SystemTime, SystemTimeError};

use tokio::{sync::Semaphore, task::JoinSet};

use super::{Audio, Input};
use crate::Result;
use crate::capsule::{State, Voice};
use desktop::Desktop;
pub(super) use desktop::PowerWatch;
use sound::Devices;

const MAX_GAP: Duration = Duration::from_millis(750);

pub(super) struct Mac<'a> {
    // Drop the streams before removing the microphone indicator.
    devices: Option<Devices>,
    desktop: Desktop,
    capsule: &'a State,
    activity: Option<rightkit_power::Activity>,
    busy: bool,
    thinking: bool,
    opening: JoinSet<std::result::Result<Devices, &'static str>>,
    started: Instant,
    last_poll: Instant,
    last_wall: SystemTime,
    release_due: bool,
}

fn gap_exceeded(monotonic: Duration, wall: std::result::Result<Duration, SystemTimeError>) -> bool {
    // Monotonic elapsed detects an event-pump stall; forward wall-clock elapsed
    // also advances through macOS sleep. A backward NTP step alone is harmless.
    monotonic > MAX_GAP || wall.is_ok_and(|elapsed| elapsed > MAX_GAP)
}

fn sleep_detected(
    monotonic: Duration,
    wall: std::result::Result<Duration, SystemTimeError>,
) -> bool {
    // macOS Instant (CLOCK_UPTIME_RAW) pauses during sleep while SystemTime advances.
    // App Nap throttles timers with both clocks advancing together.
    wall.is_ok_and(|elapsed| elapsed.saturating_sub(monotonic) > MAX_GAP)
}

impl<'a> Mac<'a> {
    pub(super) fn open(capsule: &'a State, shortcut: &str) -> Result<Self> {
        static OPEN: Semaphore = Semaphore::const_new(1);
        let permit = OPEN.try_acquire().map_err(|_| "audio setup still busy")?;
        let desktop = objc2::rc::autoreleasepool(|_| Desktop::open(shortcut))?;
        let mut opening = JoinSet::new();
        // An opening task never calls play. Cancelling during discovery cannot
        // open a live microphone, even if a driver returns after voice closes.
        opening.spawn_blocking(move || {
            let _permit = permit;
            Devices::open()
        });
        Ok(Self {
            desktop,
            capsule,
            activity: None,
            busy: false,
            thinking: false,
            opening,
            started: Instant::now(),
            devices: None,
            last_poll: Instant::now(),
            last_wall: SystemTime::now(),
            release_due: false,
        })
    }

    fn reset_clock(&mut self) {
        self.last_poll = Instant::now();
        self.last_wall = SystemTime::now();
    }

    fn sync_activity(&mut self) {
        let active = self.busy
            || self.thinking
            || self.devices.as_ref().is_some_and(|devices| !devices.idle());
        if active {
            self.activity
                .get_or_insert_with(|| rightkit_power::Activity::begin("Orbe voice"));
        } else {
            self.activity = None;
        }
    }
}

impl Audio for Mac<'_> {
    fn idle(&self) -> bool {
        !self.busy
            && !self.thinking
            && !self.release_due
            && !self.desktop.is_held()
            && self.devices.as_ref().is_some_and(Devices::idle)
    }

    fn set_busy(&mut self, busy: bool) {
        self.busy = busy;
        self.sync_activity();
    }

    async fn wait_wake(&self) {
        self.desktop.wait_event().await;
    }

    fn poll(&mut self) -> Result<Option<Input>> {
        let monotonic = self.last_poll.elapsed();
        let wall = self.last_wall.elapsed();
        self.reset_clock();
        let Some(devices) = self.devices.as_mut() else {
            self.desktop.take_edge()?;
            if let Some(result) = self.opening.try_join_next() {
                self.devices = Some(result??);
                self.capsule.set_voice(Voice::Ready);
                self.reset_clock();
            } else if self.started.elapsed() > Duration::from_secs(4) {
                return Err("audio devices did not become ready".into());
            }
            // A press that began before the devices were ready is never replayed.
            return Ok(None);
        };
        if devices.check()? {
            self.last_poll = Instant::now();
            self.last_wall = SystemTime::now();
        }
        let idle = !self.busy
            && !self.thinking
            && !self.release_due
            && !self.desktop.is_held()
            && devices.idle();
        if idle {
            if sleep_detected(monotonic, wall) {
                return Err("voice paused after a gap in keyboard events".into());
            }
            if monotonic > MAX_GAP {
                // App Nap or WindowServer stalls while idle must not kill voice,
                // but discard any buffered press that arrived during the stall.
                self.desktop.discard_stale();
                self.sync_activity();
                return Ok(None);
            }
        } else if gap_exceeded(monotonic, wall) {
            return Err("voice paused after a gap in keyboard events".into());
        }
        if std::mem::take(&mut self.release_due) {
            self.sync_activity();
            return Ok(Some(Input::Release));
        }
        let outcome = match self.desktop.take_edge()? {
            Some(Input::Press) => {
                devices.start()?;
                // Switching Bluetooth headsets to HFP can exceed MAX_GAP synchronously.
                self.reset_clock();
                self.capsule.set_voice(Voice::Listening);
                Ok(Some(Input::Press))
            }
            Some(Input::Release) if devices.recording() => {
                devices.stop()?;
                let tail = devices.samples(true)?;
                self.reset_clock();
                self.thinking = true;
                self.capsule.set_voice(Voice::Thinking);
                if let Some(pcm) = tail {
                    self.release_due = true;
                    Ok(Some(Input::Samples(pcm)))
                } else {
                    Ok(Some(Input::Release))
                }
            }
            Some(Input::Cancel) => {
                devices.stop()?;
                devices.flush();
                devices.samples(true)?;
                self.reset_clock();
                self.thinking = false;
                self.capsule.set_voice(Voice::Ready);
                Ok(Some(Input::Cancel))
            }
            _ if devices.recording() => {
                let samples = devices.samples(false)?;
                if let Some(pcm) = &samples {
                    self.capsule.meter(pcm);
                }
                Ok(samples.map(Input::Samples))
            }
            _ => {
                self.capsule.set_voice(if devices.speaking() {
                    Voice::Speaking
                } else if self.thinking {
                    Voice::Thinking
                } else {
                    Voice::Ready
                });
                Ok(None)
            }
        };
        self.sync_activity();
        outcome
    }

    fn play(&mut self, pcm: &[i16]) -> Result<()> {
        let result = self.devices.as_mut().ok_or("audio unavailable")?.play(pcm);
        self.reset_clock();
        self.sync_activity();
        result
    }

    fn finish_speech(&mut self) -> Result<()> {
        self.devices
            .as_mut()
            .ok_or("audio unavailable")?
            .finish_speech()
    }

    fn speaking(&self) -> bool {
        self.devices.as_ref().is_some_and(Devices::speaking)
    }

    fn can_buffer_speech(&self) -> bool {
        self.devices
            .as_ref()
            .is_some_and(Devices::can_buffer_speech)
    }

    fn flush(&mut self) {
        self.thinking = false;
        self.release_due = false;
        if let Some(devices) = &mut self.devices {
            devices.flush();
        }
        self.sync_activity();
    }

    fn finished(&mut self) {
        self.thinking = false;
        self.release_due = false;
        let voice = if let Some(devices) = &mut self.devices {
            if devices.recording() {
                let _ = devices.stop();
                let _ = devices.samples(true);
                self.last_poll = Instant::now();
                self.last_wall = SystemTime::now();
            }
            Some(if devices.speaking() {
                Voice::Speaking
            } else {
                Voice::Ready
            })
        } else {
            None
        };
        if let Some(voice) = voice {
            self.capsule.set_voice(voice);
        }
        self.sync_activity();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn watchdog_catches_stalls_and_sleep_but_ignores_backward_ntp_steps() {
        let now = SystemTime::now();
        let future = now + Duration::from_secs(5);
        let backward = now.duration_since(future);
        assert!(backward.is_err());
        assert!(!gap_exceeded(
            Duration::from_millis(10),
            Ok(Duration::from_millis(10))
        ));
        assert!(!gap_exceeded(Duration::from_millis(10), backward.clone()));
        assert!(gap_exceeded(
            Duration::from_millis(800),
            Ok(Duration::from_millis(10))
        ));
        assert!(gap_exceeded(
            Duration::from_millis(10),
            Ok(Duration::from_secs(2))
        ));

        // While idle, App Nap advances monotonic and wall clocks equally,
        // whereas macOS sleep advances wall clock ahead of monotonic.
        assert!(!sleep_detected(
            Duration::from_secs(5),
            Ok(Duration::from_secs(5))
        ));
        assert!(!sleep_detected(
            Duration::from_secs(5),
            Ok(Duration::from_millis(5_200))
        ));
        assert!(sleep_detected(
            Duration::from_millis(50),
            Ok(Duration::from_secs(2))
        ));
        assert!(!sleep_detected(Duration::from_millis(50), backward));
    }
}
