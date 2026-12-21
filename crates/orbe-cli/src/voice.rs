//! Optional, independently cancellable voice input and playback.

use std::cell::Cell;
use std::io::{self, Write};

use orbe_codex::{Client, Status};
use orbe_core::{Runtime, TurnId};
use tokio::sync::{mpsc, oneshot, watch};

use crate::{Local, Result, controls};

mod answer;
#[cfg(target_os = "macos")]
mod gemini;
#[cfg(target_os = "macos")]
pub(super) use gemini::NOTICE;
#[cfg(target_os = "macos")]
mod mac;
#[cfg(target_os = "macos")]
mod session;
#[cfg(target_os = "macos")]
use session::{Audio, Incoming, Input, Outgoing, Provider};

#[cfg(all(test, target_os = "macos"))]
pub(crate) mod tests;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Intent {
    Ask,
    Status,
    Result,
}

pub(super) struct Request {
    intent: Intent,
    transcript: String,
    replies: mpsc::Sender<String>,
}

// The terminal offers one slot only while selecting input. If another event
// wins, its receiver drops before that event runs. Never queue a future turn.
#[derive(Default)]
pub(super) struct Port {
    slot: Cell<Option<oneshot::Sender<Request>>>,
    wants_update: Cell<bool>,
    #[cfg(target_os = "macos")]
    pub(super) capsule: crate::capsule::State,
}

impl Port {
    fn ready(&self) -> oneshot::Receiver<Request> {
        let (send, receive) = oneshot::channel();
        self.slot.set(Some(send));
        receive
    }

    pub(super) async fn receive(&self) -> Result<Request> {
        Ok(self.ready().await?)
    }

    #[cfg(target_os = "macos")]
    fn submit(&self, intent: Intent, transcript: String) -> mpsc::Receiver<String> {
        let (replies, receive) = mpsc::channel(2);
        self.wants_update.set(intent == Intent::Ask);
        if let Some(slot) = self.slot.take() {
            let _ = slot.send(Request {
                intent,
                transcript,
                replies,
            });
        }
        receive
    }
}

const APPROVAL: &str = "Codex needs a decision. Review it in the Orbe capsule.";

fn busy(client: &Client, local: &Local) -> Option<&'static str> {
    if local.unconfirmed() {
        Some("Delivery is unconfirmed. New work is paused until this is resolved.")
    } else if client.has_current_approval() {
        Some(APPROVAL)
    } else if client.awaiting_final_event() {
        Some("Codex is finishing the current turn.")
    } else if client.conversation().active_turn().is_some() {
        Some("Codex is working on the current turn.")
    } else {
        None
    }
}

// Only the matching press may receive a follow-up. Neither the receipt nor
// the update carries a terminal command, an approval handle or a turn ID.
#[derive(Default)]
pub(super) struct Delivery(Option<(TurnId, mpsc::Sender<String>)>);

impl Delivery {
    // Drop even a completion queued behind the spoken acknowledgement
    // when a new typed task or decision supersedes it.
    pub(super) fn typed(&mut self, port: &Port, line: &str) {
        if !matches!(line.trim(), "" | "/status" | "/history") {
            port.wants_update.set(false);
            self.0 = None;
        }
    }

    pub(super) async fn handle(
        &mut self,
        request: Request,
        client: &mut Client,
        local: &mut Local,
    ) -> Result<()> {
        self.0 = None;
        let Request {
            intent,
            transcript,
            replies,
        } = request;
        if replies.is_closed() {
            return Ok(());
        }
        let text = transcript.trim();
        let result = match intent {
            Intent::Status => {
                let turn = busy(client, local).unwrap_or("Codex is idle.");
                match local.delegation_status(None).await {
                    Some(state) => format!("{turn} {}", answer::delegation(state)),
                    None => turn.into(),
                }
            }
            Intent::Result => match busy(client, local) {
                Some(state) => format!("{state} No confirmed answer is available yet."),
                None => answer::read(client, local, local.last_displayed()).await?,
            },
            Intent::Ask if text.is_empty() || text.starts_with('/') => {
                let state = busy(client, local).unwrap_or("Voice cannot run controls.");
                format!("Nothing sent. {state}")
            }
            Intent::Ask => {
                if let Some(id) = controls::message(client, local, text).await? {
                    writeln!(io::stderr(), "Voice submitted {text:?}")?;
                    self.0 = Some((id, replies.clone()));
                    "Codex accepted the request. The answer is pending.".into()
                } else {
                    let state = busy(client, local).unwrap_or("Check Orbe.");
                    format!("{state} No new request was sent.")
                }
            }
        };
        // A new press or a disconnect only withdraws interest in speech.
        let _ = replies.try_send(result);
        Ok(())
    }

    pub(super) fn approval(&mut self, client: &Client) {
        if client.has_current_approval()
            && let Some(id) = client.conversation().active_turn()
            && let Some((_, replies)) = self.0.take_if(|(pending, _)| pending == id)
        {
            let _ = replies.try_send(APPROVAL.into());
        }
    }

    pub(super) async fn finished(
        &mut self,
        client: &mut Client,
        local: &Local,
        id: &TurnId,
        status: Status,
    ) -> Result<()> {
        if let Some((_, replies)) = self.0.take_if(|(pending, _)| pending == id)
            && !replies.is_closed()
        {
            let message = if status == Status::Completed {
                answer::read(client, local, Some(id)).await?
            } else {
                "Codex did not complete the request.".into()
            };
            let _ = replies.try_send(message);
        }
        Ok(())
    }
}

pub(super) fn toggle(line: &str, allowed: bool, switch: &watch::Sender<bool>) -> Result<bool> {
    let enabled = match line.trim() {
        "/voice off" => false,
        "/voice on" => true,
        _ => return Ok(false),
    };
    if allowed {
        switch.send_replace(enabled);
        if !enabled {
            writeln!(io::stderr(), "Voice off.")?;
        }
    } else {
        writeln!(
            io::stderr(),
            "Start Orbe with --voice to enable voice mode."
        )?;
    }
    Ok(true)
}

// The text client owns the switch. Any change drops the current audio devices,
// remaining playback and the current request, even if off/on were coalesced.
pub(super) async fn run(mut switch: watch::Receiver<bool>, port: &Port) -> Result<()> {
    // Keep the capsule in Starting while the project connection is opening.
    switch.changed().await?;
    loop {
        let enabled = *switch.borrow_and_update();
        if enabled {
            tokio::select! {
                biased;
                changed = switch.changed() => {
                    changed?;
                    continue;
                }
                result = listen(port) => if let Err(error) = result {
                    #[cfg(target_os = "macos")]
                    port.capsule.failed(error.to_string());
                    writeln!(io::stderr(), "Voice off ({error}). Use /voice on to try again.")?;
                },
            }
        } else {
            #[cfg(target_os = "macos")]
            port.capsule.set_voice(crate::capsule::Voice::Off);
        }
        switch.changed().await?;
    }
}

#[cfg(target_os = "macos")]
pub(super) fn shortcut() -> Result<String> {
    match std::env::var("ORBE_VOICE_SHORTCUT") {
        Ok(value) if !value.is_empty() && value.len() <= 128 => Ok(value),
        Err(std::env::VarError::NotPresent) => Ok("Control+Shift+Space".into()),
        _ => Err("invalid ORBE_VOICE_SHORTCUT".into()),
    }
}

#[cfg(target_os = "macos")]
async fn listen(port: &Port) -> Result<()> {
    port.capsule.set_voice(crate::capsule::Voice::Starting);
    let shortcut = shortcut()?;
    writeln!(io::stderr(), "{NOTICE}")?;
    let audio = mac::Mac::open(&port.capsule, &shortcut)?;
    writeln!(
        io::stderr(),
        "Hold {shortcut:?} to speak. Use /voice off to stop."
    )?;
    session::listen::<gemini::Gemini>(audio, port).await
}

#[cfg(not(target_os = "macos"))]
async fn listen(_: &Port) -> Result<()> {
    Err("voice mode requires macOS".into())
}
