//! Main-thread push-to-talk. `CoreAudio` prepares paused streams off the UI thread.

mod desktop;
mod sound;

use std::time::{Duration, Instant, SystemTime};

use tokio::{sync::Semaphore, task::JoinSet};

use super::{Audio, Input};
use crate::Result;
use crate::capsule::{State, Voice};
use desktop::Desktop;
use sound::Devices;

pub(super) struct Mac<'a> {
    // Drop the streams before removing the microphone indicator.
    devices: Option<Devices>,
    desktop: Desktop,
    capsule: &'a State,
    thinking: bool,
    opening: JoinSet<std::result::Result<Devices, &'static str>>,
    started: Instant,
    last_poll: SystemTime,
    release_due: bool,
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
            thinking: false,
            opening,
            started: Instant::now(),
            devices: None,
            last_poll: SystemTime::now(),
            release_due: false,
        })
    }
}

impl Audio for Mac<'_> {
    fn poll(&mut self) -> Result<Option<Input>> {
        self.desktop.check_power()?;
        let gap = self.last_poll.elapsed();
        self.last_poll = SystemTime::now();
        let Some(devices) = self.devices.as_mut() else {
            self.desktop.take_edge()?;
            if let Some(result) = self.opening.try_join_next() {
                self.devices = Some(result??);
                self.capsule.set_voice(Voice::Ready);
            } else if self.started.elapsed() > Duration::from_secs(4) {
                return Err("audio devices did not become ready".into());
            }
            // A press that began before the devices were ready is never replayed.
            return Ok(None);
        };
        devices.check()?;
        // SystemTime also advances through sleep. A stalled event pump cannot
        // safely infer a continuously held key from a delayed event.
        if !gap.is_ok_and(|elapsed| elapsed <= Duration::from_millis(750)) {
            return Err("voice paused after a gap in keyboard events".into());
        }
        if std::mem::take(&mut self.release_due) {
            return Ok(Some(Input::Release));
        }
        match self.desktop.take_edge()? {
            Some(Input::Press) => {
                devices.start()?;
                self.capsule.set_voice(Voice::Listening);
                Ok(Some(Input::Press))
            }
            Some(Input::Release) if devices.recording() => {
                devices.stop()?;
                self.thinking = true;
                self.capsule.set_voice(Voice::Thinking);
                if let Some(pcm) = devices.samples(true)? {
                    self.release_due = true;
                    Ok(Some(Input::Samples(pcm)))
                } else {
                    Ok(Some(Input::Release))
                }
            }
            Some(Input::Cancel) => {
                devices.stop()?;
                devices.flush();
                self.thinking = false;
                self.capsule.set_voice(Voice::Ready);
                devices.samples(true)?;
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
        }
    }

    fn play(&mut self, pcm: &[i16]) -> Result<()> {
        self.devices.as_mut().ok_or("audio unavailable")?.play(pcm)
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
        if let Some(devices) = &mut self.devices {
            devices.flush();
        }
    }

    fn finished(&mut self) {
        self.thinking = false;
    }
}
