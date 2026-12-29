//! Only the sleep observer stays alive while voice is disabled.

use global_hotkey::{
    GlobalHotKeyEvent, GlobalHotKeyManager, HotKeyState,
    hotkey::{HotKey, Modifiers},
};
use macos_privacy::{AuthorizationStatus, Permission};
use rightkit_power::{Event, Power};
use std::collections::VecDeque;
use std::sync::{Arc, Mutex, Once, PoisonError};
use tokio::sync::Notify;

use super::Input;
use crate::Result;

pub(crate) struct PowerWatch {
    power: Power,
    changed: Arc<Notify>,
}

impl PowerWatch {
    pub(crate) fn new() -> Self {
        let changed = Arc::new(Notify::new());
        let signal = changed.clone();
        let power = Power::spawn(move || signal.notify_one());
        Self { power, changed }
    }

    pub(crate) async fn stop(&self, wake: &Notify, enabled: bool) -> &'static str {
        if enabled && !self.power.is_reading() {
            return "sleep notifications unavailable";
        }
        loop {
            self.changed.notified().await;
            let events = self.power.events();
            if events.iter().any(|e| matches!(e, Event::Resumed)) {
                wake.notify_one();
            }
            // Process every acknowledgement, even for coalesced sleep/wake.
            if events
                .iter()
                .map(stop_for_power)
                .fold(false, |stop, event| stop | event)
            {
                return "voice disabled after sleep or session change";
            }
        }
    }
}

struct HotkeyBus {
    queue: Mutex<VecDeque<GlobalHotKeyEvent>>,
    notify: Notify,
}

impl HotkeyBus {
    const fn new() -> Self {
        Self {
            queue: Mutex::new(VecDeque::new()),
            notify: Notify::const_new(),
        }
    }

    fn push(&self, event: GlobalHotKeyEvent) {
        let mut queue = self.queue.lock().unwrap_or_else(PoisonError::into_inner);
        // Retaining 33 events triggers take_edge's >32 overflow check while
        // letting the next Desktop::open drain the single remainder on retry.
        if queue.len() < 33 {
            queue.push_back(event);
        }
        drop(queue);
        self.notify.notify_one();
    }

    fn drain_batch(&self) -> (Vec<GlobalHotKeyEvent>, bool) {
        let mut queue = self.queue.lock().unwrap_or_else(PoisonError::into_inner);
        let count = queue.len().min(32);
        let batch = queue.drain(..count).collect();
        let overflow = !queue.is_empty();
        (batch, overflow)
    }

    fn clear(&self) {
        self.queue
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clear();
    }
}

static BUS: HotkeyBus = HotkeyBus::new();

fn hotkey_bus() -> &'static HotkeyBus {
    static HANDLER: Once = Once::new();
    HANDLER.call_once(|| {
        GlobalHotKeyEvent::set_event_handler(Some(|event| BUS.push(event)));
    });
    &BUS
}

#[must_use = "dropping Desktop removes the shortcut"]
pub(super) struct Desktop {
    _manager: GlobalHotKeyManager,
    shortcut: HotKey,
    held: bool,
}

impl Desktop {
    pub(super) fn open(shortcut: &str) -> Result<Self> {
        let shortcut = parse(shortcut)?;
        match macos_privacy::status(Permission::Microphone).known() {
            Some(AuthorizationStatus::Authorized) => {}
            Some(AuthorizationStatus::NotDetermined) => {
                macos_privacy::prompt(Permission::Microphone)?;
                // Never start recording from the asynchronous grant callback.
                return Err("allow microphone access, then re-enable voice".into());
            }
            _ => return Err("allow microphone access in System Settings".into()),
        }

        let bus = hotkey_bus();
        let manager = GlobalHotKeyManager::new()?;
        // The global queue outlives each individual voice session.
        let (_, overflow) = bus.drain_batch();
        if overflow {
            return Err("keyboard event backlog".into());
        }
        manager.register(shortcut)?;

        Ok(Self {
            _manager: manager,
            shortcut,
            held: false,
        })
    }

    pub(super) fn is_held(&self) -> bool {
        self.held
    }

    pub(super) fn discard_stale(&mut self) {
        self.held = false;
        hotkey_bus().clear();
    }

    pub(super) async fn wait_event(&self) {
        let bus = hotkey_bus();
        let notified = bus.notify.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();
        let has_event = !bus
            .queue
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .is_empty();
        if !has_event {
            notified.await;
        }
    }

    pub(super) fn take_edge(&mut self) -> Result<Option<Input>> {
        let (batch, overflow) = hotkey_bus().drain_batch();
        let input = edge(
            &mut self.held,
            batch
                .into_iter()
                .filter(|e| e.id == self.shortcut.id())
                .map(|event| event.state),
        );
        if overflow {
            return Err("keyboard event backlog".into());
        }
        Ok(input)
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

    #[test]
    fn hotkey_bus_flags_overflow_at_33_and_clears_on_retry_drain() {
        let bus = HotkeyBus::new();
        for _ in 0..40 {
            bus.push(GlobalHotKeyEvent {
                id: 1,
                state: Pressed,
            });
        }
        let (first, overflow) = bus.drain_batch();
        assert_eq!(first.len(), 32);
        assert!(overflow);
        let (retry, overflow) = bus.drain_batch();
        assert_eq!(retry.len(), 1);
        assert!(!overflow);
    }
}
