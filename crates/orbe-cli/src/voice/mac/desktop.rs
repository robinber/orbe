//! `AppKit` status item and application-wide shortcut, owned by the main thread.

use std::sync::Once;

use global_hotkey::{
    GlobalHotKeyEvent, GlobalHotKeyManager, HotKeyState,
    hotkey::{HotKey, Modifiers},
};
use macos_privacy::{AuthorizationStatus, Permission};
use objc2::{
    MainThreadMarker,
    rc::{Retained, autoreleasepool},
};
use objc2_app_kit::{
    NSApplication, NSApplicationActivationPolicy, NSEventMask, NSStatusBar, NSStatusBarButton,
    NSStatusItem, NSVariableStatusItemLength,
};
use objc2_foundation::{NSDate, NSString, ns_string};
use rightkit_power::{Event, Power};

use super::Input;
use crate::Result;

#[must_use = "dropping Desktop removes the shortcut and menu bar indicator"]
pub(super) struct Desktop {
    app: Retained<NSApplication>,
    item: Retained<NSStatusItem>,
    button: Retained<NSStatusBarButton>,
    project: String,
    power: Power,
    _manager: GlobalHotKeyManager,
    shortcut: HotKey,
    held: bool,
}

impl Desktop {
    pub(super) fn open(project: &str, shortcut: &str) -> Result<Self> {
        static LAUNCH: Once = Once::new();
        let shortcut = parse(shortcut)?;
        let mtm = MainThreadMarker::new().ok_or("voice needs the macOS main thread")?;
        match macos_privacy::status(Permission::Microphone).known() {
            Some(AuthorizationStatus::Authorized) => {}
            Some(AuthorizationStatus::NotDetermined) => {
                macos_privacy::prompt(Permission::Microphone)?;
                // Never start recording from the asynchronous grant callback.
                return Err("allow microphone access, then re-enable voice".into());
            }
            _ => return Err("allow microphone access in System Settings".into()),
        }

        let app = NSApplication::sharedApplication(mtm);
        // Setting the current policy again may return false on reactivation.
        if app.activationPolicy() != NSApplicationActivationPolicy::Accessory
            && !app.setActivationPolicy(NSApplicationActivationPolicy::Accessory)
        {
            return Err("could not initialize the menu bar".into());
        }
        LAUNCH.call_once(|| app.finishLaunching());
        let power = Power::spawn(|| {});
        if !power.is_reading() {
            return Err("sleep notifications unavailable".into());
        }

        let manager = GlobalHotKeyManager::new()?;
        // The global queue outlives each individual voice session.
        for _ in GlobalHotKeyEvent::receiver().try_iter().take(32) {}
        if !GlobalHotKeyEvent::receiver().is_empty() {
            return Err("keyboard event backlog".into());
        }
        manager.register(shortcut)?;

        let bar = NSStatusBar::systemStatusBar();
        let item = bar.statusItemWithLength(NSVariableStatusItemLength);
        item.setVisible(true);
        let Some(button) = item.button(mtm) else {
            bar.removeStatusItem(&item);
            return Err("menu bar indicator unavailable".into());
        };
        let project = project.escape_debug().take(18).collect();
        let desktop = Self {
            app,
            item,
            button,
            project,
            power,
            _manager: manager,
            shortcut,
            held: false,
        };
        desktop.label("Starting");
        Ok(desktop)
    }

    pub(super) fn label(&self, state: &str) {
        autoreleasepool(|_| {
            self.button
                .setTitle(&NSString::from_str(&format!("{state} · {}", self.project)));
        });
    }

    pub(super) fn pump(&self) -> Result<()> {
        // AppKit and Carbon share the main run loop. A distant-past deadline
        // and a bounded batch leave time for terminal and network events.
        autoreleasepool(|_| {
            let past = NSDate::distantPast();
            for _ in 0..32 {
                let Some(event) = self.app.nextEventMatchingMask_untilDate_inMode_dequeue(
                    NSEventMask(u64::MAX),
                    Some(&past),
                    ns_string!("kCFRunLoopDefaultMode"),
                    true,
                ) else {
                    break;
                };
                self.app.sendEvent(&event);
            }
        });
        if self.power.events().iter().any(stop_for_power) {
            return Err("voice disabled after sleep or session change".into());
        }
        Ok(())
    }

    pub(super) fn take_edge(&mut self) -> Result<Option<Input>> {
        let receiver = GlobalHotKeyEvent::receiver();
        let events = receiver
            .try_iter()
            .take(32)
            .filter(|e| e.id == self.shortcut.id());
        let input = edge(&mut self.held, events.map(|event| event.state));
        if !receiver.is_empty() {
            return Err("keyboard event backlog".into());
        }
        Ok(input)
    }
}

impl Drop for Desktop {
    fn drop(&mut self) {
        self.item.setVisible(false);
        NSStatusBar::systemStatusBar().removeStatusItem(&self.item);
    }
}

fn stop_for_power(event: &Event) -> bool {
    match event {
        Event::Suspending(ack) | Event::EndingSession(ack) => {
            ack.done();
            true
        }
        Event::Resumed | Event::Locked | Event::SessionInactive => true,
        _ => false,
    }
}

fn parse(shortcut: &str) -> Result<HotKey> {
    let key: HotKey = shortcut.parse().map_err(|_| "invalid voice shortcut")?;
    if !key
        .mods
        .intersects(Modifiers::CONTROL | Modifiers::ALT | Modifiers::META)
    {
        return Err("voice shortcut requires Control, Option or Command".into());
    }
    Ok(key)
}

// Do not start capture on a stale down/up pair or splice two rapid holds.
fn edge(held: &mut bool, keys: impl Iterator<Item = HotKeyState>) -> Option<Input> {
    let mut event = None;
    for key in keys {
        let pressed = key == HotKeyState::Pressed;
        if pressed != *held {
            *held = pressed;
            event = Some(match (event, pressed) {
                (Some(_), _) => Input::Cancel,
                (None, true) => Input::Press,
                (None, false) => Input::Release,
            });
        }
    }
    event
}

#[cfg(test)]
mod tests {
    use super::*;
    use HotKeyState::{Pressed, Released};

    #[test]
    fn shortcut_requires_a_deliberate_modifier() {
        assert!(parse("Control+Shift+Space").is_ok());
        assert!(parse("Alt+KeyK").is_ok());
        assert!(parse("Shift+A").is_err());
        assert!(parse("Space").is_err());
        assert!(parse("NotAKey").is_err());
    }

    #[test]
    fn stale_key_sequences_and_repeats_cannot_open_a_microphone() {
        let mut held = false;
        let mut tick = |keys: &[HotKeyState]| edge(&mut held, keys.iter().copied());
        assert!(matches!(tick(&[Pressed, Released]), Some(Input::Cancel)));
        assert!(matches!(tick(&[Pressed]), Some(Input::Press)));
        assert!(tick(&[Pressed]).is_none());
        assert!(matches!(tick(&[Released, Pressed]), Some(Input::Cancel)));
        assert!(tick(&[Pressed]).is_none());
        assert!(matches!(tick(&[Released]), Some(Input::Release)));
        assert!(matches!(tick(&[Pressed]), Some(Input::Press)));
    }

    #[test]
    fn sleep_wake_and_lock_all_require_fresh_activation() {
        assert!(stop_for_power(&Event::Resumed));
        assert!(stop_for_power(&Event::Locked));
        assert!(stop_for_power(&Event::SessionInactive));
        assert!(!stop_for_power(&Event::SessionActive));
    }
}
