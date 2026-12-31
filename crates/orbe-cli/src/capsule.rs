//! Main-thread display state. Only the native panel can submit a click.

mod panel;
mod sources;
pub(crate) use panel::application;

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet, VecDeque};
use std::path::Path;
use std::rc::Rc;

use objc2::rc::autoreleasepool;
use orbe_codex::{Approval, Client};
use orbe_core::storage::RequestId;
use orbe_core::{Runtime, TurnId};
use tokio::sync::Notify;
use tokio::sync::mpsc::Sender;
use tokio::time;

use crate::{
    Local, Result,
    voice::search::{Citation, Display},
};

const VOICE_FAILURE: &str = "Voice failed";

#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub(crate) enum Voice {
    #[default]
    Starting,
    Keychain,
    Reconnecting,
    Ready,
    Listening,
    Thinking,
    Speaking,
    Off,
}

#[derive(Debug, Eq, PartialEq)]
pub(crate) enum Announcement {
    Reply(TurnId, String),
    Report(TurnId),
}

impl Announcement {
    pub(crate) fn turn(&self) -> &TurnId {
        match self {
            Self::Reply(turn, _) | Self::Report(turn) => turn,
        }
    }
}

#[derive(Default)]
pub(crate) struct State {
    voice: Cell<Voice>,
    level: Cell<f64>,
    working: Cell<bool>,
    offline: Cell<bool>,
    incomplete: Cell<bool>,
    summary: RefCell<Rc<str>>,
    project: RefCell<Option<Rc<str>>>,
    notice: Cell<Option<&'static str>>,
    announcements: RefCell<VecDeque<Announcement>>,
    watching: RefCell<HashSet<TurnId>>,
    has_results: Cell<bool>,
    review: RefCell<Option<Rc<Review>>>,
    error: RefCell<Option<String>>,
    web: RefCell<Option<Rc<Display>>>,
    web_dismissed: Cell<bool>,
    codex_sources: RefCell<HashMap<TurnId, Rc<Display>>>,
    pub(crate) reading_ready: Notify,
}

impl State {
    pub(crate) fn wake_reading(&self) {
        self.reading_ready.notify_one();
    }

    pub(crate) fn show_codex_source(&self, turn: &TurnId, source: Citation) {
        // A public answer may still be waiting to speak. Switch publishers only
        // when this exact Codex turn takes the audio channel.
        self.codex_sources
            .borrow_mut()
            .insert(turn.clone(), Rc::new(Display::Codex(source)));
    }

    pub(crate) fn show_web(&self, display: Option<Display>) {
        let pending = matches!(display, Some(Display::Pending));
        if display.is_some() {
            self.web_dismissed.set(false);
        }
        self.web.replace(display.map(Rc::new));
        if !pending {
            self.reading_ready.notify_one();
        }
    }

    pub(crate) fn displayed_web(&self) -> Option<Rc<Display>> {
        self.web.borrow().clone()
    }

    pub(crate) fn take_web_dismissed(&self) -> bool {
        self.web_dismissed.replace(false)
    }

    pub(crate) fn dismiss_web(&self, displayed: &Rc<Display>) {
        if let Some(removed) = self.web.borrow_mut().take_if(|current| {
            Rc::ptr_eq(displayed, current) && !matches!(current.as_ref(), Display::Pending)
        }) && !matches!(removed.as_ref(), Display::Codex(_))
        {
            self.web_dismissed.set(true);
        }
        self.codex_sources
            .borrow_mut()
            .retain(|_, page| !Rc::ptr_eq(displayed, page));
    }

    pub(crate) fn watch_report(&self, turn: TurnId) {
        self.watching.borrow_mut().insert(turn);
    }

    pub(crate) fn has_results(&self) -> bool {
        self.has_results.get()
    }

    pub(crate) fn show_work(&self, work: &orbe_storage::Work) {
        self.has_results
            .set(!work.replies.is_empty() || work.assignments.iter().any(|a| a.report.is_some()));
        let mut queued = false;
        for turn in &work.replies {
            if self.watching.borrow_mut().remove(turn) && self.voice.get() != Voice::Off {
                self.announcements
                    .borrow_mut()
                    .push_back(Announcement::Report(turn.clone()));
                queued = true;
            }
        }
        self.summary.replace(Self::summarize(work).into());
        if queued {
            self.reading_ready.notify_one();
        }
    }

    /// Replace the project name given when the capsule opened.
    pub(crate) fn show_project(&self, name: &str) {
        if self.project.borrow().as_deref() != Some(name) {
            self.project.replace(Some(name.into()));
        }
    }

    pub(crate) fn show_tasks(&self, running: usize) {
        self.summary.replace(match running {
            0 => "".into(),
            1 => "1 task running".into(),
            count => format!("{count} tasks running").into(),
        });
    }

    fn summarize(work: &orbe_storage::Work) -> String {
        use orbe_core::delegation::ChatStatus;
        use orbe_storage::Issue;

        let mut parts = Vec::new();
        if let Some(issue) = work.issue {
            parts.push(
                match issue {
                    Issue::Failed => "Turn failed",
                    Issue::Refused => "Request refused",
                    Issue::Interrupted => "Turn interrupted",
                    Issue::Unverified => "Unverified reply",
                }
                .to_owned(),
            );
        }
        match work.replies.len() {
            0 => {}
            1 => parts.push("1 reply pending".into()),
            count => parts.push(format!("{count} replies pending")),
        }
        let mut others = Vec::new();
        for assignment in &work.assignments {
            if assignment.report.is_some()
                && matches!(
                    assignment.status,
                    ChatStatus::TimedOut | ChatStatus::Replied | ChatStatus::Shared
                )
                && let Some(progress) = &assignment.progress
            {
                let name = assignment.project.as_ref().map_or("Orca", |p| p.name());
                let label = if progress.failed > 0 {
                    format!("{} failed", progress.failed)
                } else if progress.blocked > 0 {
                    format!("{} blocked", progress.blocked)
                } else if assignment.report == Some(orbe_core::delegation::ReportState::Ready) {
                    if work.replies.contains(&assignment.turn) {
                        "Report ready".to_owned()
                    } else {
                        "Report played".to_owned()
                    }
                } else if progress.total == progress.completed {
                    "Report pending".to_owned()
                } else {
                    "In progress".to_owned()
                };
                parts.push(format!(
                    "{name} · {}/{} · {label}",
                    progress.completed, progress.total
                ));
            } else {
                others.push(assignment);
            }
        }
        Self::coordinators(&others, &mut parts);
        if work.truncated {
            parts.push("More in history".into());
        }
        parts.join(" · ")
    }

    fn coordinators(others: &[&orbe_core::delegation::Delegation], parts: &mut Vec<String>) {
        use orbe_core::delegation::ChatStatus;

        match others {
            [] => {}
            [only] => {
                let status = match only.status {
                    ChatStatus::Unconfirmed => "Delivery unconfirmed",
                    ChatStatus::Accepted => "Assignment accepted",
                    ChatStatus::TimedOut if only.report.is_some() => "Awaiting coordinator",
                    ChatStatus::TimedOut => "Wait timed out",
                    ChatStatus::Replied | ChatStatus::Shared => {
                        "Coordinator replied · Workers unverified"
                    }
                    ChatStatus::Failed => "Coordinator failed",
                    ChatStatus::Interrupted => "Coordinator interrupted",
                    ChatStatus::Refused => "Assignment refused",
                    ChatStatus::Fenced => "Chat replaced",
                };
                let project = only.project.as_ref().map_or("Orca", |p| p.name());
                parts.push(format!("{project} · {status}"));
            }
            assignments => {
                let mut pending = 0;
                let mut replied = 0;
                let mut failed = 0;
                let mut uncertain = 0;
                for assignment in assignments {
                    match assignment.status {
                        ChatStatus::Accepted | ChatStatus::TimedOut => pending += 1,
                        ChatStatus::Replied | ChatStatus::Shared => replied += 1,
                        ChatStatus::Unconfirmed => uncertain += 1,
                        ChatStatus::Failed
                        | ChatStatus::Interrupted
                        | ChatStatus::Refused
                        | ChatStatus::Fenced => failed += 1,
                    }
                }
                parts.push("Orca".into());
                for (count, label) in [
                    (failed, "unsuccessful"),
                    (uncertain, "unconfirmed"),
                    (pending, "pending"),
                    (replied, "coordinator replies · Workers unverified"),
                ] {
                    if count > 0 {
                        parts.push(format!("{count} {label}"));
                    }
                }
            }
        }
    }

    pub(crate) fn ready_for_notice(&self) -> bool {
        self.voice.get() == Voice::Ready
    }

    pub(crate) fn awaiting_decision(&self) -> bool {
        self.review
            .borrow()
            .as_ref()
            .is_some_and(|r| r.kind != Kind::Unconfirmed)
    }

    pub(crate) fn busy(&self) -> bool {
        self.working.get()
            || self.offline.get()
            || self.incomplete.get()
            || self.review.borrow().is_some()
    }

    /// Codex is unreachable until the next [`Self::sync`].
    pub(crate) fn offline(&self) -> bool {
        self.offline.get()
    }

    // A decision can only reach the connection that asked for it.
    pub(crate) fn disconnected(&self) {
        self.offline.set(true);
        self.working.set(false);
        self.incomplete.set(false);
        self.review.replace(None);
    }

    pub(crate) fn can_announce(&self) -> bool {
        self.voice.get() == Voice::Ready && self.review.borrow().is_none()
    }

    pub(crate) fn set_voice(&self, voice: Voice) {
        if voice == Voice::Off {
            self.announcements.borrow_mut().clear();
            self.codex_sources.borrow_mut().clear();
        }
        if voice == Voice::Listening
            || (matches!(voice, Voice::Starting | Voice::Reconnecting)
                && self.notice.get() == Some(VOICE_FAILURE))
        {
            self.notice.set(None);
        }
        let changed = self.voice.replace(voice) != voice;
        if changed || voice == Voice::Off {
            self.level.set(0.0);
            self.error.replace(None);
            if voice == Voice::Ready {
                self.reading_ready.notify_one();
            }
        }
    }

    pub(crate) fn failed(&self, message: String) {
        self.set_voice(Voice::Off);
        self.error.replace(Some(message));
    }

    pub(crate) fn reconnecting(&self) {
        self.set_voice(Voice::Reconnecting);
        self.error.replace(Some(
            "Waiting for the Mac's built-in microphone and previous output. Retry voice uses the current output.".into(),
        ));
    }

    pub(crate) fn meter(&self, pcm: &[i16]) {
        // Use the already converted 40 ms mono block. Never touch the audio callback.
        let peak = pcm
            .iter()
            .map(|sample| sample.unsigned_abs())
            .max()
            .unwrap_or(0);
        let level = (f64::from(peak) / 8192.0).min(1.0).sqrt();
        // Match the ~100 ms envelope of the former 10 ms * 0.83 per-tick decay (0.83^4 ≈ 0.47).
        self.level.set(level.max(self.level.get() * 0.47));
    }

    pub(crate) fn turn_failed(&self) {
        self.notice.set(Some("Turn failed"));
    }

    pub(crate) fn nothing_heard(&self) {
        self.notice.set(Some("Nothing heard"));
    }

    pub(crate) fn voice_failed(&self) {
        self.notice.set(Some(VOICE_FAILURE));
    }

    #[cfg(test)]
    pub(crate) fn label_for_test(&self) -> &'static str {
        self.label()
    }

    pub(crate) fn reply_unavailable(&self) {
        self.notice.set(Some("Reply unavailable"));
    }

    pub(crate) fn read_failed(&self) {
        if !self.working.get() && self.notice.get().is_none() {
            self.notice.set(Some("Reply ready"));
        }
    }

    pub(crate) fn reply_ready(&self, announcement: Option<(TurnId, String)>) {
        self.notice.set(Some("Reply ready"));
        if self.voice.get() != Voice::Off
            && let Some((turn, text)) = announcement
        {
            let mut queue = self.announcements.borrow_mut();
            if !queue.iter().any(|pending| pending.turn() == &turn) {
                queue.push_back(Announcement::Reply(turn, text));
                self.reading_ready.notify_one();
            }
        }
    }

    #[cfg(test)]
    pub(crate) fn matching_reply(&self, text: &str) -> Option<TurnId> {
        self.announcements
            .borrow()
            .iter()
            .find_map(|pending| match pending {
                Announcement::Reply(id, message) if message == text => Some(id.clone()),
                _ => None,
            })
    }

    // A manual read owns the result even if the speech connection fails.
    // Only device drain updates SQLite.
    pub(crate) fn claim(&self, turn: &TurnId) {
        self.watching.borrow_mut().remove(turn);
        self.announcements
            .borrow_mut()
            .retain(|pending| pending.turn() != turn);
    }

    pub(crate) fn started(&self, turn: &TurnId) {
        self.claim(turn);
        self.codex_sources.borrow_mut().remove(turn);
        if self.announcements.borrow().is_empty() {
            self.notice.set(None);
        }
    }

    pub(crate) fn defer(&self, announcement: Announcement) {
        self.announcements.borrow_mut().push_front(announcement);
        self.reading_ready.notify_one();
    }

    pub(crate) fn has_announcement(&self) -> bool {
        if !self.can_announce() || self.working.get() || self.offline.get() {
            return false;
        }
        let queue = self.announcements.borrow();
        let Some(front) = queue.front() else {
            return false;
        };
        !(self.codex_sources.borrow().contains_key(front.turn())
            && matches!(self.web.borrow().as_deref(), Some(Display::Pending)))
    }

    pub(crate) fn take_announcement(&self) -> Option<Announcement> {
        if !self.has_announcement() {
            return None;
        }
        let mut queue = self.announcements.borrow_mut();
        if let Some(page) = self.codex_sources.borrow().get(queue.front()?.turn()) {
            self.web.replace(Some(page.clone()));
        }
        self.notice.set(None);
        queue.pop_front()
    }

    pub(crate) fn sync(&self, client: &Client, local: &Local, finder: bool) {
        let conversation = client.conversation();
        let working = conversation.active_turn().is_some();
        let prev_working = self.working.replace(working);
        self.offline.set(false);
        self.incomplete.set(local.incomplete);
        if working {
            self.notice.set(None);
        }
        let next = client.current_approval();
        // The CLI prints the release command instead.
        let unconfirmed = local
            .unconfirmed_request()
            .filter(|_| finder && !working)
            .map(RequestId::as_str);
        let review_cleared =
            self.replace_review(next.map(|r| r.id.as_str()).or(unconfirmed), || {
                next.and_then(|request| {
                    let workspace = conversation.workspace();
                    let destination = request
                        .orca
                        .as_ref()
                        .and_then(|call| local.destination(request, call, workspace));
                    Review::new(request, workspace, destination)
                })
                .or_else(|| unconfirmed.map(Review::unconfirmed))
            });
        if review_cleared || (prev_working && !working) {
            self.reading_ready.notify_one();
        }
    }

    // Returns true when the user no longer has anything to review.
    fn replace_review(&self, id: Option<&str>, build: impl FnOnce() -> Option<Review>) -> bool {
        let mut current = self.review.borrow_mut();
        if current.as_ref().map(|review| review.id.as_str()) == id {
            return false;
        }
        *current = build().map(Rc::new);
        current.is_none()
    }

    /// Show the approval a background task is waiting for, or clear it.
    pub(crate) fn show_approval(&self, workspace: &Path, request: Option<&Approval>) {
        self.replace_review(request.map(|request| request.id.as_str()), || {
            request.and_then(|request| Review::new(request, workspace, None))
        });
    }

    pub(crate) fn stop_rejected(&self, id: &str) {
        let mut current = self.review.borrow_mut();
        if let Some(review) = current.as_mut().filter(|r| r.id == id) {
            // Replace the panel's snapshot only on an explicit rejection.
            Rc::make_mut(review).title = "Stop rejected. Review this command again.";
        }
    }

    fn needs_refresh(&self, displayed: Option<&Rc<Review>>, error: Option<&str>) -> bool {
        match (displayed, self.review.borrow().as_ref()) {
            (Some(old), Some(current)) => !Rc::ptr_eq(old, current),
            (None, None) => self.error.borrow().as_deref() != error,
            _ => true,
        }
    }

    fn label(&self) -> &'static str {
        match self.voice.get() {
            Voice::Listening => "Listening",
            Voice::Speaking => "Speaking",
            _ if self.offline.get() => "Reconnecting Codex",
            _ if self.review.borrow().is_some() => "Review",
            _ if self.working.get() => "Working",
            _ if self.incomplete.get() => "Check history",
            Voice::Starting => "Starting",
            Voice::Keychain => "Checking Keychain",
            Voice::Reconnecting => "Reconnecting audio",
            Voice::Ready => self.notice.get().unwrap_or("Ready"),
            Voice::Thinking => "Thinking",
            Voice::Off => "Voice off",
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    /// Codex accepts an explicit refusal.
    Decision,
    /// The only refusal is to stop the turn.
    StopOnly,
    /// A send without a receipt. There is nothing to refuse.
    Unconfirmed,
}

#[derive(Clone)]
struct Review {
    id: String,
    title: &'static str,
    details: String,
    accept: Option<&'static str>,
    kind: Kind,
}

impl Review {
    fn new(
        request: &Approval,
        workspace: &Path,
        destination: Option<(String, &str)>,
    ) -> Option<Self> {
        let (title, details, accept, decline) = if request.orca.is_some() {
            let (destination, text) = destination?;
            // Distinguish invisible characters from their literal escape sequences.
            // Only the preview is escaped. Orca receives the original assignment.
            let mut assignment = String::new();
            for ch in text.chars() {
                match ch {
                    '\n' | '\'' | '"' => assignment.push(ch),
                    _ => assignment.extend(ch.escape_debug()),
                }
            }
            (
                "Orca assignment",
                format!(
                    "{destination}\nOrca agents use their own permissions.\n\nAssignment\n{assignment}"
                ),
                Some("Allow once"),
                true,
            )
        } else if let Some((path, reason)) = request.project_write() {
            (
                "Project write access",
                format!(
                    "Directory \"{}\"\nCodex can change files here for this turn only. Network access stays off.\n\nReason\n{reason:?}",
                    path.to_string_lossy().escape_debug()
                ),
                Some("Allow for this turn"),
                true,
            )
        } else {
            let command = request.command.as_deref().map_or_else(
                || "No verifiable command provided.".into(),
                |text| format!("{text:?}"),
            );
            let directory = request.cwd.as_ref().map_or_else(
                || {
                    format!(
                        "Not provided. Project \"{}\"",
                        workspace.to_string_lossy().escape_debug()
                    )
                },
                |path| format!("\"{}\"", path.to_string_lossy().escape_debug()),
            );
            let warning = if request.can_accept {
                "This command may run outside the read-only sandbox."
            } else {
                "One-time approval is unavailable for this request."
            };
            (
                "Codex command",
                format!("Directory {directory}\n{warning}\n\nCommand\n{command}"),
                request.can_accept.then_some("Allow once"),
                request.can_decline,
            )
        };
        Some(Self {
            id: request.id.clone(),
            title: if request.revised() {
                "Request changed. Review it again."
            } else {
                title
            },
            details,
            accept,
            kind: if decline {
                Kind::Decision
            } else {
                Kind::StopOnly
            },
        })
    }

    fn unconfirmed(id: &str) -> Self {
        Self {
            id: id.to_owned(),
            title: "Delivery unconfirmed",
            details: "Orbe could not confirm that Codex received your last request. \
                It does not appear in the conversation history.\n\n\
                New requests are paused. Release this one to continue. Orbe will not send it \
                again. Releasing it does not cancel work that may have started."
                .into(),
            accept: Some("Release request"),
            kind: Kind::Unconfirmed,
        }
    }

    fn action(&self, allow: bool) -> Option<String> {
        if allow {
            self.accept?;
        }
        let verb = match (self.kind, allow) {
            (Kind::Unconfirmed, true) => "/abandon",
            (Kind::Unconfirmed, false) => return None,
            (_, true) => "/approve",
            (Kind::Decision, false) => "/decline",
            (Kind::StopOnly, false) => "/interrupt",
        };
        Some(format!("{verb} {}", self.id))
    }
}

#[derive(Debug, PartialEq, Eq)]
enum Dispatch {
    Continue,
    Sent { retry: bool },
    Stop,
}

fn dispatch_action(
    actions: &Sender<String>,
    pending: &mut Option<String>,
    incoming: Option<String>,
) -> Dispatch {
    if incoming.as_deref() == Some("/detach") {
        return Dispatch::Stop;
    }
    if let Some(action) = incoming {
        *pending = Some(action);
    }
    let Some(action) = pending.take() else {
        return Dispatch::Continue;
    };
    let retry = action == "/voice on";
    match actions.try_send(action) {
        Ok(()) => Dispatch::Sent { retry },
        Err(tokio::sync::mpsc::error::TrySendError::Full(action)) => {
            *pending = Some(action);
            Dispatch::Continue
        }
        Err(tokio::sync::mpsc::error::TrySendError::Closed(_)) => Dispatch::Stop,
    }
}

pub(super) async fn run(
    project: Option<&Path>,
    state: &State,
    actions: Sender<String>,
) -> Result<()> {
    let name = project.map(|path| {
        path.file_name()
            .unwrap_or(path.as_os_str())
            .to_string_lossy()
    });
    let mut panel = autoreleasepool(|_| panel::Panel::open(name.as_deref()))?;
    let mut pending = None;
    loop {
        time::sleep(panel.tick_interval(state, pending.is_some())).await;
        let incoming = autoreleasepool(|_| panel.pump(state, pending.is_none()))?;
        match dispatch_action(&actions, &mut pending, incoming) {
            Dispatch::Continue => {}
            Dispatch::Sent { retry } => {
                if retry {
                    panel.reset_for_retry();
                }
            }
            Dispatch::Stop => return Ok(()),
        }
    }
}

#[cfg(test)]
mod tests;
