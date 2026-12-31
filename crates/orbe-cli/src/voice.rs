//! Optional, independently cancellable voice input and playback.

use std::cell::Cell;
use std::io::{self, Write};

use orbe_codex::{Client, Status};
use orbe_core::{Runtime, TurnId};
use tokio::sync::{oneshot, watch};

use crate::controls::{self, REFUSED, Sent};
use crate::{Local, Result};

mod answer;
#[cfg(target_os = "macos")]
pub(super) mod desk;
#[cfg(target_os = "macos")]
mod dialogue;
#[cfg(target_os = "macos")]
mod gemini;
#[cfg(target_os = "macos")]
pub(super) use gemini::NOTICE;
#[cfg(target_os = "macos")]
mod mac;
#[cfg(target_os = "macos")]
pub(crate) mod search;
#[cfg(target_os = "macos")]
mod session;
#[cfg(target_os = "macos")]
use session::{Audio, Incoming, Input, Outgoing, Provider};

#[cfg(all(test, target_os = "macos"))]
pub(crate) mod tests;

#[derive(PartialEq, Eq)]
enum Intent {
    Ask,
    FollowUp(String),
    Inspect(View, Option<String>),
    #[cfg(target_os = "macos")]
    Verify(Option<String>, search::Requirement),
    #[cfg(target_os = "macos")]
    Offline(Option<String>),
}

#[derive(Clone, PartialEq, Eq)]
enum View {
    Status,
    LastAnswer,
    Audit,
    Pending,
    Report(TurnId),
}

pub(super) struct Request {
    intent: Intent,
    transcript: String,
    reply: oneshot::Sender<answer::Answer>,
}

// The terminal offers one slot only while selecting input. If another event
// wins, its receiver drops before that event runs. Never queue a future turn.
#[derive(Default)]
pub(super) struct Port {
    slot: Cell<Option<oneshot::Sender<Request>>>,
    superseded: Cell<bool>,
    pub(super) wake: tokio::sync::Notify,
    pub(super) playback: tokio::sync::Notify,
    pub(super) follow: tokio::sync::Notify,
    pub(super) played: Cell<Vec<TurnId>>,
    #[cfg(target_os = "macos")]
    pub(super) capsule: crate::capsule::State,
    #[cfg(target_os = "macos")]
    search: search::Lookup,
    #[cfg(target_os = "macos")]
    foreground: Cell<Option<answer::Answer>>,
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
    fn drained(&self, turn: TurnId) {
        let mut turns = self.played.take();
        turns.push(turn);
        self.played.set(turns);
        self.playback.notify_one();
    }

    pub(super) fn turn_failed(&self) {
        #[cfg(target_os = "macos")]
        self.capsule.turn_failed();
    }

    fn reply_ready(&self, announcement: Option<(TurnId, String)>) {
        #[cfg(target_os = "macos")]
        self.capsule.reply_ready(announcement);
        #[cfg(not(target_os = "macos"))]
        drop(announcement);
    }

    #[cfg(target_os = "macos")]
    pub(super) fn set_notice(&self, message: Option<&'static str>) {
        self.search.notice.set(message);
        if message.is_some() {
            self.capsule.wake_reading();
        }
    }

    #[cfg(target_os = "macos")]
    pub(super) fn set_foreground(&self, answer: Option<answer::Answer>) {
        let wake = answer.is_some();
        self.foreground.set(answer);
        if wake {
            self.capsule.wake_reading();
        }
    }

    #[cfg(target_os = "macos")]
    pub(super) fn has_foreground(&self) -> bool {
        let value = self.foreground.take();
        let present = value.is_some();
        self.foreground.set(value);
        present
    }

    #[cfg(target_os = "macos")]
    fn submit(&self, intent: Intent, transcript: String) -> oneshot::Receiver<answer::Answer> {
        let (reply, receive) = oneshot::channel();
        let request = Request {
            intent,
            transcript,
            reply,
        };
        let refused = match self.slot.take() {
            Some(slot) => slot.send(request).err(),
            None => Some(request),
        };
        // Any other request that gets no reply may have reached Codex.
        if let Some(request) = refused {
            let _ = request.reply.send(answer::Answer::outcome(
                "Orbe is busy. Nothing sent. Please repeat.",
                answer::Outcome::Blocked,
            ));
        }
        receive
    }
}

const APPROVAL: &str = "Codex needs a decision. Review it in the Orbe capsule.";

fn busy(client: &Client, local: &Local) -> Option<&'static str> {
    if local.unconfirmed() {
        Some("Delivery is unconfirmed. New work is paused. Review it in Orbe.")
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

type StatusReply = (oneshot::Sender<answer::Answer>, answer::Answer);

// A later press can drop the reply channel without ending this turn.
// Only work accepted in this session can trigger an announcement.
#[derive(Default)]
pub(super) struct Delivery {
    // At most one read. Dropping this set cancels an outstanding local CLI process.
    check: tokio::task::JoinSet<Option<(StatusReply, Option<TurnId>)>>,
    // A missing source must not hide the rest of the pending replies.
    unavailable: Option<TurnId>,
    turn: Option<TurnId>,
    reply: Option<oneshot::Sender<answer::Answer>>,
}

impl Delivery {
    pub(super) async fn checked(&mut self) -> Result<Option<StatusReply>> {
        if let Some(result) = self.check.join_next().await {
            let Some((reply, unavailable)) = result? else {
                return Ok(None);
            };
            if unavailable.is_some() {
                self.unavailable = unavailable;
            }
            Ok(Some(reply))
        } else {
            std::future::pending().await
        }
    }

    // Supersede even an answer already queued for playback.
    pub(super) fn typed(&mut self, port: &Port, line: &str) {
        if !matches!(line.trim(), "" | "/status" | "/history") {
            port.superseded.set(true);
            *self = Self::default();
        }
    }

    fn inspect(
        &mut self,
        inspection: crate::session::Inspection,
        view: View,
        project: Option<String>,
        turn: Option<&'static str>,
        transcript: String,
        mut reply: oneshot::Sender<answer::Answer>,
    ) {
        self.check.spawn(async move {
            let read = async {
                if view == View::Status {
                    return answer::status(&inspection, turn, project.as_deref(), &transcript)
                        .await;
                }
                let parent = if let View::Report(id) = &view {
                    Some(id)
                } else {
                    None
                };
                let (id, message) = inspection
                    .finding(
                        parent,
                        &transcript,
                        project.as_deref(),
                        &crate::orca::Client::local(),
                    )
                    .await;
                answer::Answer::speech(message, id)
            };
            tokio::select! {
                () = reply.closed() => None,
                response = read => {
                    let unavailable = match view {
                        View::Report(id) if !transcript.is_empty() && response.turn.is_none() => Some(id),
                        _ => None,
                    };
                    Some(((reply, response), unavailable))
                }
            }
        });
    }

    async fn dispatch_work(
        &mut self,
        intent: Intent,
        text: &str,
        reply: oneshot::Sender<answer::Answer>,
        client: &mut Client,
        local: &mut Local,
        port: &Port,
    ) -> Result<()> {
        use orbe_codex::WebAccess;
        let (context, web) = match &intent {
            Intent::FollowUp(context) => (Some(context.as_str()), WebAccess::Default),
            #[cfg(target_os = "macos")]
            Intent::Offline(context) => (context.as_deref(), WebAccess::Prohibited),
            #[cfg(target_os = "macos")]
            Intent::Verify(context, _) => (context.as_deref(), WebAccess::Required),
            _ => (None, WebAccess::Default),
        };
        let result = match controls::message(client, local, text, context, Some(web)).await? {
            Sent::Started(id) => {
                #[cfg(target_os = "macos")]
                if let Intent::Verify(_, requirement) = intent {
                    local.verification = Some((id.clone(), requirement));
                }
                writeln!(io::stderr(), "Voice submitted {text:?}")?;
                self.turn = Some(id);
                self.reply = Some(reply);
                return Ok(());
            }
            Sent::Refused => {
                #[cfg(target_os = "macos")]
                port.capsule.show_work(&local.work().await?);
                #[cfg(not(target_os = "macos"))]
                let _ = port;
                writeln!(io::stderr(), "{REFUSED}")?;
                answer::Answer::outcome(REFUSED, answer::Outcome::Refused)
            }
            Sent::Blocked => {
                let state = busy(client, local).unwrap_or("Check Orbe.");
                answer::Answer::outcome(
                    format!("{state} No new request was sent."),
                    answer::Outcome::Blocked,
                )
            }
        };
        let _ = reply.send(result);
        Ok(())
    }

    pub(super) async fn handle(
        &mut self,
        request: Request,
        client: &mut Client,
        local: &mut Local,
        port: &Port,
    ) -> Result<()> {
        self.reply = None;
        self.check.shutdown().await;
        let Request {
            intent,
            transcript,
            reply,
        } = request;
        if reply.is_closed() {
            return Ok(());
        }
        let text = transcript.trim();
        let result = match intent {
            Intent::Inspect(_, ref project)
                if !answer::project_matches(client, local, project.as_deref()) =>
            {
                answer::Answer::notice("This CLI conversation belongs to a different project.")
            }
            Intent::Inspect(View::Status, _) if client.has_current_approval() => {
                answer::Answer::notice(APPROVAL)
            }
            Intent::Inspect(View::LastAnswer, _) => answer::replay(client, local).await?,
            Intent::Inspect(view, project) => {
                let view = if view == View::Pending {
                    let (turn, delegated) = match local
                        .inspection()
                        .next_result(text, project.as_deref(), self.unavailable.as_ref())
                        .await
                    {
                        Ok(selection) => selection,
                        Err(reason) => {
                            let _ = reply.send(answer::Answer::speech(reason, None));
                            return Ok(());
                        }
                    };
                    if !delegated {
                        let response = answer::pending(client, local, &turn).await?;
                        if response.turn.is_none() {
                            self.unavailable = Some(turn);
                        }
                        let _ = reply.send(response);
                        return Ok(());
                    }
                    View::Report(turn)
                } else {
                    view
                };
                self.inspect(
                    local.inspection(),
                    view,
                    project,
                    busy(client, local),
                    transcript,
                    reply,
                );
                return Ok(());
            }
            _ if text.is_empty() || text.starts_with('/') => {
                let state = busy(client, local).unwrap_or("Voice cannot run controls.");
                answer::Answer::notice(format!("Nothing sent. {state}"))
            }
            _ => {
                return self
                    .dispatch_work(intent, text, reply, client, local, port)
                    .await;
            }
        };
        // A new press or a disconnect only withdraws interest in speech.
        let _ = reply.send(result);
        Ok(())
    }

    pub(super) fn approval(&mut self, client: &Client) {
        // A Finder project grant is handled on screen. Keep the reply for the answer.
        if client
            .current_approval()
            .is_some_and(|request| request.project_write().is_none())
            && let Some(id) = client.conversation().active_turn()
            && self.turn.as_ref() == Some(id)
            && let Some(reply) = self.reply.take()
        {
            let _ = reply.send(answer::Answer::outcome(APPROVAL, answer::Outcome::Approval));
        }
    }

    pub(super) async fn finished(
        &mut self,
        client: &mut Client,
        local: &Local,
        id: &TurnId,
        status: Status,
        notify: Option<&Port>,
    ) -> Result<()> {
        let started_here = self.turn.take_if(|pending| pending == id).is_some();
        let pending = if started_here {
            self.reply.take()
        } else {
            None
        };
        if notify.is_none()
            && pending.as_ref().is_none_or(oneshot::Sender::is_closed)
            && client.offline_search(id).is_none()
        {
            return Ok(());
        }
        let answer = if status == Status::Completed {
            answer::read(client, local, answer::Target::Exact(id), notify).await?
        } else {
            answer::Answer::outcome(
                "Codex did not complete the request.",
                answer::Outcome::Failed,
            )
        };
        #[cfg(target_os = "macos")]
        if answer.turn.is_none()
            && started_here
            && client.web_results(id).is_some()
            && let Some(port) = notify
            && pending.as_ref().is_none_or(oneshot::Sender::is_closed)
        {
            port.set_notice(Some(
                "Codex n’a pas pu confirmer cette réponse avec une source.",
            ));
        }
        #[cfg(target_os = "macos")]
        if let Some(port) = notify {
            port.capsule.show_work(&local.work().await?);
        }
        // The socket can be interrupted between the function result and
        // the first audio sample. Keep the excerpt until playback starts.
        if answer.turn.is_some()
            && let Some(port) = notify
        {
            port.reply_ready(started_here.then(|| (id.clone(), answer.message.clone())));
        }
        if let Some(reply) = pending {
            let _ = reply.send(answer);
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
async fn supervise(
    mut switch: watch::Receiver<bool>,
    port: &Port,
    listen: impl AsyncFn() -> Result<()>,
) -> Result<()> {
    // Keep the capsule in Starting while the project connection is opening.
    switch.changed().await?;
    #[cfg(target_os = "macos")]
    let power = mac::PowerWatch::new();
    let mut enabled = *switch.borrow_and_update();
    loop {
        #[cfg(target_os = "macos")]
        let stop = power.stop(&port.wake, enabled);
        #[cfg(not(target_os = "macos"))]
        let stop = std::future::pending::<&'static str>();
        let error = tokio::select! {
            biased;
            message = stop => if enabled { message.to_owned() } else { continue },
            changed = switch.changed() => {
                changed?;
                enabled = *switch.borrow_and_update();
                #[cfg(target_os = "macos")]
                if !enabled {
                    port.foreground.take();
                    port.capsule.set_voice(crate::capsule::Voice::Off);
                }
                continue;
            }
            result = listen(), if enabled => match result {
                Ok(()) => return Ok(()),
                Err(error) => error.to_string(),
            },
        };
        enabled = false;
        writeln!(
            io::stderr(),
            "Voice off ({error}). Use /voice on to try again."
        )?;
        #[cfg(target_os = "macos")]
        {
            port.foreground.take();
            port.capsule.failed(error);
        }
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

pub(super) async fn run(switch: watch::Receiver<bool>, port: &Port) -> Result<()> {
    supervise(switch, port, async || listen(port).await).await
}

/// Voice in front of background agents, without a main Codex conversation.
#[cfg(target_os = "macos")]
pub(super) async fn run_agents(
    switch: watch::Receiver<bool>,
    port: &Port,
    desk: &desk::Desk,
) -> Result<()> {
    supervise(switch, port, async || {
        let (audio, credentials) = open(port, gemini::AGENTS_NOTICE).await?;
        let client = gemini::client()?;
        Box::pin(session::converse(
            audio,
            port,
            desk,
            async |recent, known| gemini::dispatcher(&credentials, recent, known).await,
            async |text| gemini::read_aloud(&client, &credentials, text).await,
        ))
        .await
    })
    .await
}

#[cfg(target_os = "macos")]
async fn open<'a>(port: &'a Port, notice: &str) -> Result<(mac::Mac<'a>, gemini::Credentials)> {
    use crate::capsule::Voice;

    let shortcut = shortcut()?;
    writeln!(io::stderr(), "{notice}")?;
    port.capsule.set_voice(Voice::Keychain);
    let credentials = gemini::Credentials::load().await?;
    port.capsule.set_voice(Voice::Starting);
    let audio = mac::Mac::open(&port.capsule, &shortcut)?;
    writeln!(
        io::stderr(),
        "Hold {shortcut:?} to speak. Use /voice off to stop."
    )?;
    Ok((audio, credentials))
}

#[cfg(target_os = "macos")]
async fn listen(port: &Port) -> Result<()> {
    let (audio, credentials) = open(port, NOTICE).await?;
    let client = gemini::client()?;
    tokio::select! {
        result = search::run(port, gemini::Flash(&client, &credentials)) => result,
        result = Box::pin(session::listen(
            audio,
            port,
            async |recent| gemini::connect(&client, &credentials, recent).await,
            async |text| gemini::read_aloud(&client, &credentials, text).await,
        )) => result,
    }
}

#[cfg(not(target_os = "macos"))]
async fn listen(_: &Port) -> Result<()> {
    Err("voice mode requires macOS".into())
}
