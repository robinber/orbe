//! Main-thread push-to-talk. `CoreAudio` prepares paused streams off the UI thread.

mod desktop;
mod sound;

use std::time::{Duration, Instant, SystemTime};

use tokio::{sync::Semaphore, task::JoinSet};

use super::{Audio, Input};
use crate::Result;
use desktop::Desktop;
use sound::Devices;

pub(super) struct Mac {
    // Drop the streams before removing the microphone indicator.
    devices: Option<Devices>,
    desktop: Desktop,
    opening: JoinSet<std::result::Result<Devices, &'static str>>,
    started: Instant,
    last_poll: SystemTime,
    release_due: bool,
}

impl Audio for Mac {
    fn open(project: &str, shortcut: &str) -> Result<Self> {
        static OPEN: Semaphore = Semaphore::const_new(1);
        let permit = OPEN.try_acquire().map_err(|_| "audio setup still busy")?;
        let desktop = objc2::rc::autoreleasepool(|_| Desktop::open(project, shortcut))?;
        let mut opening = JoinSet::new();
        // An opening task never calls play. Cancelling during discovery cannot
        // open a live microphone, even if a driver returns after voice closes.
        opening.spawn_blocking(move || {
            let _permit = permit;
            Devices::open()
        });
        Ok(Self {
            desktop,
            opening,
            started: Instant::now(),
            devices: None,
            last_poll: SystemTime::now(),
            release_due: false,
        })
    }

    fn poll(&mut self) -> Result<Option<Input>> {
        self.desktop.pump()?;
        let gap = self.last_poll.elapsed();
        self.last_poll = SystemTime::now();
        let Some(devices) = self.devices.as_mut() else {
            self.desktop.take_edge()?;
            if let Some(result) = self.opening.try_join_next() {
                self.devices = Some(result??);
                self.desktop.label("Ready");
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
                self.desktop.label("● Listening");
                devices.start()?;
                Ok(Some(Input::Press))
            }
            Some(Input::Release) if devices.recording() => {
                devices.stop()?;
                self.desktop.label("Ready");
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
                self.desktop.label("Ready");
                devices.samples(true)?;
                Ok(Some(Input::Cancel))
            }
            _ if devices.recording() => Ok(devices.samples(false)?.map(Input::Samples)),
            _ => Ok(None),
        }
    }

    fn play(&mut self, pcm: &[i16]) -> Result<()> {
        self.devices.as_mut().ok_or("audio unavailable")?.play(pcm)
    }

    fn flush(&mut self) {
        if let Some(devices) = &mut self.devices {
            devices.flush();
        }
    }
}
