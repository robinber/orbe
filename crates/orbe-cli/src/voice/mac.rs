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
use sound::{Devices, Route, Setup};

const MAX_GAP: Duration = Duration::from_millis(750);
const RECONNECT_INTERVAL: Duration = Duration::from_secs(2);
// People let go of the key on their last word.
const TAIL: Duration = Duration::from_millis(300);

pub(super) struct Mac<'a> {
    // Drop the streams before removing the microphone indicator.
    devices: Option<Devices>,
    desktop: Desktop,
    capsule: &'a State,
    activity: Option<rightkit_power::Activity>,
    busy: bool,
    thinking: bool,
    opening: JoinSet<Setup<Devices>>,
    last_poll: Instant,
    last_wall: SystemTime,
    release_due: bool,
    tail: Tail,
}

/// The end of a hold. The microphone stays open a little after the key goes up,
/// unless it was only a tap.
#[derive(Default)]
struct Tail(Option<Instant>);

impl Tail {
    fn apply(&mut self, edge: Option<Input>, listening: bool, now: Instant) -> Option<Input> {
        match edge {
            Some(Input::Release) if listening => {
                self.0 = Some(now + TAIL);
                None
            }
            // The recording never stopped, so this is still the same request.
            Some(Input::Press) if self.0.take().is_some() => None,
            None if self.0.is_some_and(|end| now >= end) => {
                self.0 = None;
                Some(Input::Release)
            }
            Some(Input::Cancel) => {
                self.0 = None;
                edge
            }
            _ => edge,
        }
    }
}

// Reconnect waits for the built-in mic and original output. A driver failure has
// a deadline and an explicit retry. Dropping the voice session stops the wait.
async fn wait_for_devices<T, F>(mut open: impl FnMut() -> F) -> Setup<T>
where
    F: Future<Output = Setup<Option<T>>>,
{
    loop {
        let result = tokio::time::timeout(Duration::from_secs(4), open())
            .await
            .map_err(|_| "audio devices did not become ready")?;
        if let Some(devices) = result? {
            return Ok(devices);
        }
        tokio::time::sleep(RECONNECT_INTERVAL).await;
    }
}

async fn prepare(previous: Option<Route>) -> Setup<Devices> {
    static OPEN: Semaphore = Semaphore::const_new(1);
    if previous.is_some() {
        // The disconnect callback can precede the system default change.
        tokio::time::sleep(RECONNECT_INTERVAL).await;
    }
    wait_for_devices(|| {
        let expected = previous.clone();
        async move {
            let permit = OPEN.try_acquire().map_err(|_| "audio setup still busy")?;
            // The worker never calls play. A driver that outlives cancellation
            // keeps the permit and cannot open a live microphone.
            tokio::task::spawn_blocking(move || {
                let _permit = permit;
                Devices::open(expected.as_ref())
            })
            .await
            .map_err(|_| "audio setup failed")?
        }
    })
    .await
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
        let desktop = objc2::rc::autoreleasepool(|_| Desktop::open(shortcut))?;
        let mut opening = JoinSet::new();
        opening.spawn(prepare(None));
        Ok(Self {
            desktop,
            capsule,
            activity: None,
            busy: false,
            thinking: false,
            opening,
            devices: None,
            last_poll: Instant::now(),
            last_wall: SystemTime::now(),
            release_due: false,
            tail: Tail::default(),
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
        let Some(devices) = &self.devices else {
            return true;
        };
        !self.busy
            && !self.thinking
            && !self.release_due
            && !self.desktop.is_held()
            && devices.idle()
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
            }
            // A press that began before the devices were ready is never replayed.
            return Ok(None);
        };
        if let Some(route) = devices.lost_route() {
            // Drop both rings and cancel the current exchange, including a
            // partially captured press. Reopening only prepares paused streams.
            self.devices = None;
            self.tail = Tail::default();
            self.capsule.reconnecting();
            self.opening.spawn(prepare(Some(route)));
            return Ok(Some(Input::Cancel));
        }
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
        let edge = self.desktop.take_edge()?;
        let outcome = match self.tail.apply(edge, devices.listening(), Instant::now()) {
            Some(Input::Press) => {
                devices.start()?;
                // Switching Bluetooth headsets to HFP can exceed MAX_GAP synchronously.
                self.reset_clock();
                self.capsule.set_voice(Voice::Starting);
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
                    // The device takes a moment to deliver its first sound.
                    self.capsule.set_voice(Voice::Listening);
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
        self.tail = Tail::default();
        if let Some(devices) = &mut self.devices {
            devices.flush();
        }
        self.sync_activity();
    }

    fn finished(&mut self) {
        self.thinking = false;
        self.release_due = false;
        self.tail = Tail::default();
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

    #[tokio::test(start_paused = true)]
    async fn reconnect_waits_for_the_pair_without_spinning_or_retrying_driver_errors() {
        let mut calls = 0;
        let started = tokio::time::Instant::now();
        let resumed = wait_for_devices(|| {
            calls += 1;
            std::future::ready(Ok((calls == 18).then_some("headset")))
        })
        .await;
        assert_eq!(resumed, Ok("headset"));
        assert_eq!(started.elapsed(), Duration::from_secs(34));
        assert_eq!(calls, 18);

        let denied =
            wait_for_devices::<(), _>(|| std::future::ready(Err("permission denied"))).await;
        assert_eq!(denied, Err("permission denied"));
        let stalled = wait_for_devices::<(), _>(std::future::pending).await;
        assert_eq!(stalled, Err("audio devices did not become ready"));
    }

    #[tokio::test(start_paused = true)]
    async fn stopping_voice_cancels_the_reconnect_wait() {
        let mut calls = 0;
        let waiting = wait_for_devices::<(), _>(|| {
            calls += 1;
            std::future::ready(Ok(None))
        });
        assert!(
            tokio::time::timeout(Duration::from_secs(3), waiting)
                .await
                .is_err()
        );
        tokio::time::advance(Duration::from_secs(10)).await;
        assert_eq!(calls, 2);
    }

    #[test]
    fn a_hold_ends_shortly_after_the_key_goes_up() {
        let start = Instant::now();
        let mut tail = Tail::default();
        assert!(matches!(
            tail.apply(Some(Input::Press), false, start),
            Some(Input::Press)
        ));
        assert!(
            tail.apply(Some(Input::Release), true, start).is_none(),
            "the last word is still coming"
        );
        assert!(tail.apply(None, true, start + TAIL / 2).is_none());
        assert!(matches!(
            tail.apply(None, true, start + TAIL),
            Some(Input::Release)
        ));
        assert!(tail.apply(None, false, start + TAIL * 2).is_none());

        assert!(tail.apply(Some(Input::Release), true, start).is_none());
        assert!(tail.apply(Some(Input::Press), true, start).is_none());
        assert!(tail.apply(None, true, start + TAIL * 2).is_none());

        assert!(tail.apply(Some(Input::Release), true, start).is_none());
        assert!(matches!(
            tail.apply(Some(Input::Cancel), true, start),
            Some(Input::Cancel)
        ));
        assert!(tail.apply(None, false, start + TAIL).is_none());

        assert!(matches!(
            tail.apply(Some(Input::Release), false, start),
            Some(Input::Release)
        ));
    }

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
