use std::fmt::{self, Write as _};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use tokio::time::timeout;

use orbe_codex::Client;
use orbe_core::TurnId;
use orbe_core::delegation::{
    CallId, ChatId, ChatStatus, Delegation, DelegationStore, Project, ReceiptId, ReportState,
};

use orbe_core::storage::{RequestId, SessionId};
use orbe_storage::SqliteStore;

mod follow;

use super::Local;
use crate::session::{Worktrees, projects};
use crate::{Result, controls, orca};

pub(crate) trait ReceiptObserver {
    type Error: fmt::Display;

    async fn observe(
        &self,
        chat: &ChatId,
        receipt: &ReceiptId,
        audit: Option<&RequestId>,
    ) -> std::result::Result<Observation<Self::Error>, Self::Error>;
}

pub(crate) enum Observation<E> {
    Audit {
        status: ChatStatus,
        evidence: std::result::Result<orca::Audit, E>,
    },
    TimedOut,
    Failed,
    Interrupted,
    Refused,
    Fenced,
    // A chat read has no receipt association and can fail independently of the wait.
    ChatReplied {
        latest_chat_report: std::result::Result<Option<String>, E>,
    },
    // Other messages joined this turn. No individual reply can be inferred.
    ChatShared {
        latest_chat_report: std::result::Result<Option<String>, E>,
    },
}

// The only projection available to voice. It carries no identifiers, error text
// or coordinator output, even when the terminal can display an excerpt.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum DelegationStatus {
    Audit(String),
    Counts(String),
    Unavailable,
    LastKnown(ChatStatus),
    Current {
        status: ChatStatus,
        report_available: bool,
    },
}

enum Snapshot {
    Ambiguous(String),
    Unavailable,
    Found {
        saved: Box<Delegation>,
        message: std::result::Result<Option<String>, String>,
    },
}

impl Snapshot {
    fn status(&self) -> DelegationStatus {
        match self {
            Self::Unavailable => DelegationStatus::Unavailable,
            Self::Ambiguous(message) => DelegationStatus::Audit(message.clone()),
            Self::Found { saved, message } if saved.report.is_some() => {
                spoken_counts(saved, message.is_ok()).map_or_else(
                    || DelegationStatus::Audit(audit_status(saved, message.is_ok())),
                    DelegationStatus::Counts,
                )
            }
            Self::Found {
                saved,
                message: Err(_),
            } => DelegationStatus::LastKnown(saved.status),
            Self::Found {
                saved,
                message: Ok(message),
            } => DelegationStatus::Current {
                status: saved.status,
                report_available: message.is_some(),
            },
        }
    }

    // The project this state describes. An ambiguous one already names its own.
    fn spoken(&self, asked: Option<&Project>) -> (Option<String>, DelegationStatus) {
        let project = match self {
            Self::Ambiguous(_) => None,
            Self::Unavailable => asked,
            Self::Found { saved, .. } => saved.project.as_ref().or(asked),
        };
        (project.map(|p| p.name().to_owned()), self.status())
    }

    fn report(self) -> Report {
        if let Self::Ambiguous(message) = self {
            return Report::failed(message);
        }
        let Self::Found { saved, message } = self else {
            return Report::failed("Orca state unavailable.");
        };
        let chat = saved.chat.as_ref().map_or("unknown", ChatId::as_str);
        let receipt = saved.receipt.as_ref().map_or("unknown", ReceiptId::as_str);
        let project = saved
            .project
            .as_ref()
            .map_or_else(String::new, |p| format!("Project {:?} | ", p.path()));
        let header = format!(
            "{project}Orca host {} | chat {chat} | receipt {receipt}",
            orca::HOST
        );
        let detail = match message {
            Err(reason) if saved.report.is_some() => {
                return Report::failed(format!(
                    "{header} | {reason} {}",
                    audit_status(&saved, false)
                ));
            }
            Err(reason) => {
                return Report::failed(format!(
                    "{header} | {reason} Last check — {} Worker outcome unverified.",
                    chat_state(saved.status)
                ));
            }
            Ok(text) if saved.report.is_some() => {
                let excerpt = text.map_or_else(String::new, |text| {
                    format!(" Coordinator finding for this assignment (untrusted) {text:?}")
                });
                return Report {
                    success: saved.status != ChatStatus::Unconfirmed,
                    text: format!("{header} | {}{excerpt}", audit_status(&saved, true)),
                };
            }
            Ok(Some(text)) => message_excerpt(&text),
            Ok(None) if matches!(saved.status, ChatStatus::Replied | ChatStatus::Shared) => {
                " Latest coordinator report unavailable.".into()
            }
            Ok(None) => String::new(),
        };
        Report {
            success: saved.status != ChatStatus::Unconfirmed,
            text: format!(
                "{header} | {} Worker outcome unverified.{detail}",
                chat_state(saved.status)
            ),
        }
    }
}

fn short_finding(text: &str) -> bool {
    text.chars().count() <= 280
        && !text.contains(['\n', '\r', '\u{2028}', '\u{2029}'])
        && !text
            .split(|ch: char| !ch.is_ascii_alphanumeric() && ch != '_')
            .any(|word| {
                let technical = word
                    .strip_prefix("run_")
                    .or_else(|| word.strip_prefix("task_"));
                technical
                    .is_some_and(|id| id.len() == 12 && id.bytes().all(|b| b.is_ascii_hexdigit()))
                    || word.len() == 32 && word.bytes().all(|b| b.is_ascii_hexdigit())
            })
}

// Read verified counts verbatim. Neither coordinator text nor tool identifiers
// enter the voice dialogue or the routing model.
fn spoken_counts(saved: &Delegation, current: bool) -> Option<String> {
    let count = saved.progress.as_ref()?;
    if !matches!(
        saved.status,
        ChatStatus::TimedOut | ChatStatus::Replied | ChatStatus::Shared
    ) {
        return None;
    }
    let project = saved.project.as_ref()?.name();
    let mut text = if current {
        format!("Projet {project}. ")
    } else {
        format!("Projet {project}. Actualisation indisponible. Dernier état connu. ")
    };
    let _ = write!(
        text,
        "{} tâches terminées sur {}.",
        count.completed, count.total
    );
    if count.failed > 0 {
        let _ = write!(text, " {} en échec.", count.failed);
    }
    if count.blocked > 0 {
        let _ = write!(text, " {} bloquées.", count.blocked);
    }
    if current && count.completed == count.total {
        text.push_str(if saved.report == Some(ReportState::Ready) {
            " Le rapport final est disponible."
        } else {
            " Le rapport final n’est pas encore confirmé."
        });
    }
    Some(text)
}

fn audit_status(assignment: &Delegation, current: bool) -> String {
    let chat = chat_state(assignment.status);
    if matches!(
        assignment.status,
        ChatStatus::TimedOut | ChatStatus::Replied | ChatStatus::Shared
    ) && let Some(progress) = &assignment.progress
    {
        let mut detail = if current {
            format!("{chat} ")
        } else {
            let since = assignment
                .progress_at
                .and_then(|ts| u64::try_from(ts).ok())
                .and_then(|ts| UNIX_EPOCH.checked_add(Duration::from_secs(ts)))
                .and_then(|then| SystemTime::now().duration_since(then).ok());
            let age = since.map_or_else(String::new, |d| format!(" {} seconds ago", d.as_secs()));
            format!("Refresh unavailable. Last observation{age}. ")
        };
        let _ = write!(
            detail,
            "{} of {} tasks completed.",
            progress.completed, progress.total
        );
        if progress.failed > 0 {
            let _ = write!(detail, " {} failed.", progress.failed);
        }
        if progress.blocked > 0 {
            let _ = write!(detail, " {} blocked.", progress.blocked);
        }
        if !current {
            return detail;
        }
        detail.push_str(if assignment.report == Some(ReportState::Ready) {
            " The final report is available."
        } else {
            " No final result confirmed."
        });
        return detail;
    }
    let prefix = if current { "" } else { "Last known state. " };
    format!("{prefix}{chat} Worker progress unverified.")
}

fn chat_state(status: ChatStatus) -> &'static str {
    match status {
        ChatStatus::Unconfirmed => "Unconfirmed delivery. Do not retry automatically.",
        ChatStatus::Accepted => "Coordinator accepted the assignment.",
        ChatStatus::TimedOut => {
            "Coordinator has not replied yet. The turn may still be queued or running."
        }
        ChatStatus::Replied => "Coordinator replied.",
        ChatStatus::Shared => "Shared coordinator turn completed.",
        ChatStatus::Failed => "Coordinator turn failed.",
        ChatStatus::Interrupted => "Coordinator turn was interrupted.",
        ChatStatus::Refused => "Orca refused the coordinator request.",
        ChatStatus::Fenced => super::FENCED,
    }
}

fn message_excerpt(message: &str) -> String {
    let excerpt: String = message.chars().take(2048).collect();
    let suffix = if excerpt.len() < message.len() {
        " (truncated)"
    } else {
        ""
    };
    format!(
        " Latest coordinator message (untrusted, unverified for this receipt) {excerpt:?}{suffix}"
    )
}

pub(super) struct Report {
    success: bool,
    text: String,
}

impl Report {
    pub(super) fn listed(registry: std::result::Result<Vec<Project>, impl fmt::Display>) -> Self {
        let success = registry.is_ok();
        let detail = match registry {
            Ok(list) => projects::candidates(&list),
            Err(error) => format!("Orca project list unavailable ({error})."),
        };
        Self {
            success,
            text: format!(
                "For local projects missing from Orca, continue with a targeted read-only shell search. \
                 Only registered projects can receive Orca assignments. {detail}"
            ),
        }
    }

    pub(super) fn failed(text: impl Into<String>) -> Self {
        Self {
            success: false,
            text: text.into(),
        }
    }

    pub(super) fn unconfirmed(error: impl fmt::Display) -> Self {
        Self::failed(format!(
            "Orca delivery unconfirmed ({error}). Do not retry automatically."
        ))
    }

    pub(super) fn accepted(chat: &ChatId, receipt: &ReceiptId) -> Self {
        Self {
            success: true,
            text: format!(
                "Orca host {} | chat {chat} | receipt {receipt} | {} Worker outcome unverified.",
                orca::HOST,
                chat_state(ChatStatus::Accepted)
            ),
        }
    }

    pub(super) async fn reply(self, client: &mut Client, id: &str, call: &CallId) -> Result<()> {
        writeln!(io::stderr(), "{}", self.text)?;
        let result = client.reply_orca(id, call, self.success, &self.text).await;
        if let Err(error) = result {
            controls::control_error(error)?;
        }
        Ok(())
    }
}

// Read ownership stops at the database and project registry. No Codex client,
// pending approval, message text or send method moves into a status check.
pub(crate) struct Inspection {
    store: SqliteStore,
    session: Option<SessionId>,
    assistant_home: Option<PathBuf>,
}

impl Local {
    pub(crate) fn inspection(&self) -> Inspection {
        Inspection {
            store: self.store.clone(),
            session: self.session.as_ref().map(|session| session.id.clone()),
            assistant_home: self.assistant_home.clone(),
        }
    }
}

impl Inspection {
    pub(crate) async fn pending_count(&self) -> usize {
        let Some(session) = self.session.as_ref() else {
            return 0;
        };
        self.store
            .work(session)
            .await
            .map_or(0, |work| work.replies.len())
    }

    pub(crate) async fn next_result(
        &self,
        transcript: &str,
        selector: Option<&str>,
        after: Option<&TurnId>,
    ) -> std::result::Result<(TurnId, bool), &'static str> {
        const NONE: &str = "Aucun résultat en attente.";
        const UNCERTAIN: &str = "Je ne peux pas attribuer un résultat à ce projet.";
        let session = self.session.as_ref().ok_or(NONE)?;
        let mut work = self.store.work(session).await.map_err(|_| UNCERTAIN)?;
        if let Some(index) = work.replies.iter().position(|id| Some(id) == after) {
            work.replies.rotate_left(index + 1);
        }
        let paths = self
            .store
            .project_paths(session)
            .await
            .map_err(|_| UNCERTAIN)?;
        let requested = projects::spoken(&paths, transcript, selector).map_err(|_| UNCERTAIN)?;
        for turn in work.replies {
            let assignment = work.assignments.iter().find(|a| a.turn == turn);
            if let Some(name) = requested
                && !assignment
                    .and_then(|a| a.project.as_ref())
                    .is_some_and(|p| {
                        p.path() == name || p.name().to_lowercase() == name.to_lowercase()
                    })
            {
                continue;
            }
            return Ok((turn, assignment.is_some()));
        }
        Err(NONE)
    }

    pub(crate) async fn spoken_status(
        &self,
        transcript: &str,
        selector: Option<&str>,
        replay: bool,
        source: &(impl Worktrees + ReceiptObserver),
    ) -> std::result::Result<Option<(Option<String>, DelegationStatus)>, &'static str> {
        let paths = match (&self.assistant_home, &self.session) {
            (Some(_), Some(session)) => self
                .store
                .project_paths(session)
                .await
                .map_err(|_| projects::CLARIFY)?,
            _ => Vec::new(),
        };
        let project = if let Some(home) = &self.assistant_home {
            let name = projects::spoken(&paths, transcript, selector)?;
            match name {
                Some(name) => Some(
                    projects::resolve(source, home, name)
                        .await
                        .map_err(|_| projects::CLARIFY)?,
                ),
                None if replay => return Ok(None),
                None => None,
            }
        } else if replay {
            return Ok(None);
        } else {
            None
        };
        if let Some(snapshot) = self.audits(project.as_ref(), source).await {
            return Ok(Some(snapshot.spoken(project.as_ref())));
        }
        let Some(project) = project else {
            if let Some(session) = &self.session
                && paths.len() == 1
                && let Ok(work) = self.store.work(session).await
                && !work.truncated
                && let [only] = work.assignments.as_slice()
                && only.receipt.is_some()
            {
                return Ok(self
                    .inspect(Some(&only.turn), None, source)
                    .await
                    .map(|s| s.spoken(None)));
            }
            if !paths.is_empty() {
                return Err(projects::CLARIFY);
            }
            return Ok(None);
        };
        let state = self
            .inspect(None, Some(&project), source)
            .await
            .ok_or(projects::CLARIFY)?;
        Ok(Some(state.spoken(Some(&project))))
    }

    // A replay always checks the evidence again. Never read an arbitrary message
    // from the chat or use a different assignment to fill a missing result.
    pub(crate) async fn finding(
        &self,
        parent: Option<&TurnId>,
        transcript: &str,
        selector: Option<&str>,
        source: &(impl Worktrees + ReceiptObserver),
    ) -> (Option<TurnId>, String) {
        const MISSING: &str = "Je ne peux pas confirmer le résultat de cet audit.";
        let project = if transcript.is_empty() && parent.is_some() {
            None // Automatic playback has an exact assignment and no utterance.
        } else {
            let home = self
                .assistant_home
                .clone()
                .or_else(|| crate::session::home().ok());
            let Some(home) = home else {
                return (None, MISSING.into());
            };
            match projects::spoken_project(source, &home, transcript, selector).await {
                Ok(project) if parent.is_some() || project.is_some() => project,
                _ => {
                    return (
                        None,
                        "Précise le nom du projet ou demande le prochain résultat en attente."
                            .into(),
                    );
                }
            }
        };
        let snapshot = if let Some(turn) = parent {
            self.inspect(Some(turn), project.as_ref(), source).await
        } else {
            self.audits(project.as_ref(), source).await
        };
        match snapshot {
            Some(Snapshot::Found { saved, message: Ok(Some(text)) })
                if saved.report == Some(ReportState::Ready) && saved.progress.is_some() =>
            {
                let name = saved.project.as_ref().map_or("Orca", Project::name);
                let finding = if short_finding(&text) {
                    text
                } else {
                    "Le rapport est disponible. Consulte-le dans Orca pour le détail.".into()
                };
                (Some(saved.turn), format!("Audit du projet {name}. {finding}"))
            }
            Some(Snapshot::Ambiguous(_)) => (None, "Plusieurs audits correspondent. Précise le projet ou demande le prochain résultat en attente.".into()),
            Some(Snapshot::Found { saved, message }) if saved.report.is_some() =>
                (None, spoken_counts(&saved, message.is_ok()).unwrap_or_else(|| MISSING.into())),
            _ => (None, MISSING.into()),
        }
    }

    // Only read-only inspection can infer a target. Preserve assignment order even
    // when several receipts share a worktree and a coordinator turn.
    async fn audits(
        &self,
        project: Option<&Project>,
        source: &(impl Worktrees + ReceiptObserver),
    ) -> Option<Snapshot> {
        let Ok(work) = self.store.work(self.session.as_ref()?).await else {
            return Some(Snapshot::Unavailable);
        };
        let matching: Vec<_> = work
            .assignments
            .iter()
            .filter(|a| {
                a.report.is_some()
                    && project
                        .is_none_or(|p| a.project.as_ref().is_some_and(|a| a.path() == p.path()))
            })
            .collect();
        if matching.is_empty() {
            return None;
        }
        if work.truncated {
            return Some(Snapshot::Unavailable);
        }
        if let [only] = matching.as_slice() {
            return self.inspect(Some(&only.turn), project, source).await;
        }
        let mut message = String::new();
        for (index, saved) in matching.iter().take(2).enumerate() {
            let name = saved.project.as_ref().map_or("Orca", Project::name);
            let name: String = name.chars().take(64).collect();
            let summary = match self.inspect(Some(&saved.turn), project, source).await {
                Some(Snapshot::Found { saved, message }) => audit_status(&saved, message.is_ok()),
                _ => "Progress unverified.".into(),
            };
            let _ = write!(message, "Assignment {} in {name:?}. {summary} ", index + 1);
        }
        if matching.len() > 2 {
            let _ = write!(message, "{} more assignments. ", matching.len() - 2);
        }
        if matching.len() == 2 && matching[0].project == matching[1].project {
            message.push_str(
                "Both assignments are for the same project. Give both states in this order.",
            );
        } else {
            message.push_str("Which project do you mean?");
        }
        Some(Snapshot::Ambiguous(message))
    }

    pub(crate) async fn refresh_delegation(&self) -> io::Result<()> {
        if let Some(report) = self.delegation_report(None).await {
            writeln!(io::stderr(), "{}", report.text)?;
        }
        Ok(())
    }

    pub(super) async fn delegation_report(&self, project: Option<&Project>) -> Option<Report> {
        let source = orca::Client::local();
        let snapshot = match self.audits(project, &source).await {
            Some(snapshot) => snapshot,
            None => self.inspect(None, project, &source).await?,
        };
        Some(snapshot.report())
    }

    pub(crate) async fn delegation_status(
        &self,
        parent: Option<&TurnId>,
    ) -> Option<DelegationStatus> {
        if let (Some(turn), Some(session)) = (parent, &self.session)
            && let Ok(Some(saved)) = self.store.assignment(session, turn).await
            && saved.report.is_some()
        {
            // The dispatch answer must not wait for a worker or expose its text.
            return Some(DelegationStatus::Audit(audit_status(&saved, true)));
        }
        self.inspect(parent, None, &orca::Client::local())
            .await
            .as_ref()
            .map(Snapshot::status)
    }

    async fn inspect(
        &self,
        parent: Option<&TurnId>,
        project: Option<&Project>,
        observer: &(impl ReceiptObserver + Worktrees),
    ) -> Option<Snapshot> {
        let session = self.session.as_ref()?;
        let path = project.map(Project::path);
        let load = async || match parent {
            Some(turn) => self.store.assignment(session, turn).await,
            None => self.store.latest_for_project(session, path).await,
        };
        let saved = match load().await {
            Ok(saved) => saved?,
            Err(_) => return Some(Snapshot::Unavailable),
        };
        if project.is_some() && saved.project.as_ref() != project {
            return Some(Snapshot::Unavailable);
        }
        let outcome = timeout(
            Duration::from_secs(5),
            refresh(
                &self.store,
                session,
                &saved,
                self.assistant_home.as_deref(),
                project,
                observer,
            ),
        )
        .await
        .unwrap_or_else(|_| Err("Refresh unavailable.".into()));
        // Another client can submit a new assignment while the wait is in flight.
        // A valid receipt for the old assignment is no longer the latest result.
        let Ok(Some(current)) = load().await else {
            return Some(Snapshot::Unavailable);
        };
        if current.project != saved.project
            || current.call != saved.call
            || current.receipt != saved.receipt
            || current.chat != saved.chat
        {
            return Some(Snapshot::Unavailable);
        }
        let message = match outcome {
            Ok((status, text)) if status == current.status => Ok(text.filter(|_| {
                current.report.is_none() || current.report == Some(ReportState::Ready)
            })),
            Ok(_) => return Some(Snapshot::Unavailable),
            Err(reason) => Err(reason),
        };
        Some(Snapshot::Found {
            saved: Box::new(current),
            message,
        })
    }
}

async fn refresh(
    store: &SqliteStore,
    session: &SessionId,
    saved: &Delegation,
    home: Option<&Path>,
    verified: Option<&Project>,
    observer: &(impl ReceiptObserver + Worktrees),
) -> std::result::Result<(ChatStatus, Option<String>), String> {
    if let Some(project) = &saved.project {
        if verified != Some(project) {
            let current = match home {
                Some(home) => projects::resolve(observer, home, project.path()).await?,
                None => projects::cli_project(observer, Path::new(project.path())).await?,
            };
            if current != *project {
                return Err("The registered project changed.".into());
            }
        }
    } else if home.is_some() || saved.report.is_some() {
        return Err("The project cannot be verified.".into());
    }
    let (Some(chat), Some(receipt)) = (&saved.chat, &saved.receipt) else {
        return Ok((saved.status, None));
    };
    let observation = observer
        .observe(chat, receipt, saved.report.map(|_| &saved.parent))
        .await
        .map_err(|error| format!("Refresh unavailable ({error})."))?;
    let (status, message) = match observation {
        Observation::TimedOut => (ChatStatus::TimedOut, None),
        Observation::Failed => (ChatStatus::Failed, None),
        Observation::Interrupted => (ChatStatus::Interrupted, None),
        Observation::Fenced => (ChatStatus::Fenced, None),
        Observation::Refused => (ChatStatus::Refused, None),
        Observation::ChatReplied { latest_chat_report } => {
            (ChatStatus::Replied, latest_chat_report.ok().flatten())
        }
        Observation::ChatShared { latest_chat_report } => {
            (ChatStatus::Shared, latest_chat_report.ok().flatten())
        }
        Observation::Audit { status, evidence } => {
            store
                .observe_chat(session, chat, receipt, status)
                .await
                .map_err(|_| "Could not confirm the latest state.")?;
            let audit = evidence.map_err(|_| "Worker progress unverified.")?;
            let finding = audit.finding.filter(|_| status != ChatStatus::TimedOut);
            let report = if finding.is_some() {
                ReportState::Ready
            } else {
                ReportState::Waiting
            };
            store
                .record_progress(session, saved, &audit.progress, report)
                .await
                .map_err(|_| "Run evidence changed.")?;
            return Ok((status, finding));
        }
    };
    store
        .observe_chat(session, chat, receipt, status)
        .await
        .map_err(|_| "Could not confirm the latest state.")?;
    Ok((status, message.filter(|_| saved.report.is_none())))
}

#[cfg(test)]
mod tests {
    use super::*;
    use orbe_core::delegation::Target;
    use orbe_core::storage::Storage;
    use orbe_core::{Conversation, ThreadId};
    use orbe_storage::SqliteStore;

    #[test]
    fn spoken_findings_exclude_raw_identifiers_and_multiple_lines() {
        assert!(short_finding("Five checks passed."));
        for text in [
            "Result for run_000000000001.",
            "See task_4fe888eeeeee for details.",
            "00112233445566778899001122334455",
            "A finding.\nA second line.",
            &"é".repeat(281),
        ] {
            assert!(!short_finding(text));
        }
    }

    enum Probe<'a> {
        Offline,
        Shared,
        Fenced,
        Superseded(&'a SqliteStore, &'a Conversation),
    }

    impl Worktrees for Probe<'_> {
        type Error = &'static str;

        fn worktrees(
            &self,
        ) -> impl Future<Output = std::result::Result<Vec<Project>, Self::Error>> {
            std::future::ready(Err("no projects"))
        }
    }

    impl ReceiptObserver for Probe<'_> {
        type Error = &'static str;

        async fn observe(
            &self,
            chat: &ChatId,
            receipt: &ReceiptId,
            _audit: Option<&RequestId>,
        ) -> std::result::Result<Observation<Self::Error>, Self::Error> {
            assert_eq!(chat.as_str(), "chat");
            assert_eq!(receipt.as_str(), "receipt");
            match self {
                Self::Offline => Err("offline"),
                Self::Shared => Ok(Observation::ChatShared {
                    latest_chat_report: Ok(Some("Private, unverified claim".into())),
                }),
                Self::Fenced => Ok(Observation::Fenced),
                Self::Superseded(store, conversation) => {
                    let (session, parent) = store.record_intent(conversation).await.unwrap();
                    let turn = TurnId::new("other").unwrap();
                    let call = CallId::new("other-call").unwrap();
                    store.acknowledge(&session, &parent, &turn).await.unwrap();
                    store
                        .begin_delegation(&session, &parent, &turn, &call, Target::New)
                        .await
                        .unwrap();
                    Ok(Observation::ChatReplied {
                        latest_chat_report: Ok(Some("Late reply".into())),
                    })
                }
            }
        }
    }

    async fn accepted(root: &tempfile::TempDir) -> Result<(Local, Conversation)> {
        let project = Conversation::new(ThreadId::new("thread")?, root.path().canonicalize()?);
        let store = SqliteStore::open(&root.path().join("data")).await?;
        let (session, parent) = store.record_intent(&project).await?;
        let turn = TurnId::new("original")?;
        let call = CallId::new("call")?;
        let chat = ChatId::new("chat")?;
        store.acknowledge(&session, &parent, &turn).await?;
        store
            .begin_delegation(&session, &parent, &turn, &call, Target::New)
            .await?;
        store.record_chat(&session, &call, &chat).await?;
        store
            .record_receipt(&session, &call, &chat, &ReceiptId::new("receipt")?)
            .await?;
        store.finish_displayed(&session, &parent, &turn).await?;
        let session = store.load(project.workspace()).await?;
        Ok((
            Local {
                assistant_home: None,
                store,
                session,
                preview: None,
                incomplete: false,
                #[cfg(target_os = "macos")]
                verification: None,
            },
            project,
        ))
    }

    #[tokio::test]
    async fn a_late_reply_cannot_override_a_new_unconfirmed_assignment() -> Result<()> {
        let root = tempfile::tempdir()?;
        let (local, project) = accepted(&root).await?;
        let old = local
            .inspection()
            .inspect(None, None, &Probe::Superseded(&local.store, &project))
            .await
            .unwrap();
        assert_eq!(old.status(), DelegationStatus::Unavailable);
        assert!(!old.report().text.contains("Late reply"));
        let new = local
            .inspection()
            .inspect(None, None, &Probe::Shared)
            .await
            .unwrap();
        assert_eq!(
            new.status(),
            DelegationStatus::Current {
                status: ChatStatus::Unconfirmed,
                report_available: false
            }
        );
        Ok(())
    }

    #[tokio::test]
    async fn only_the_assignment_turn_uses_the_receipt_and_reports_stay_local() -> Result<()> {
        let root = tempfile::tempdir()?;
        let (local, _) = accepted(&root).await?;
        let later = TurnId::new("analysis")?;
        assert!(
            local
                .inspection()
                .inspect(Some(&later), None, &Probe::Shared)
                .await
                .is_none()
        );
        let unavailable = local
            .inspection()
            .inspect(None, None, &Probe::Offline)
            .await
            .unwrap();
        assert_eq!(
            unavailable.status(),
            DelegationStatus::LastKnown(ChatStatus::Accepted)
        );
        let shared = local
            .inspection()
            .inspect(local.last_displayed(), None, &Probe::Shared)
            .await
            .unwrap();
        assert_eq!(
            shared.status(),
            DelegationStatus::Current {
                status: ChatStatus::Shared,
                report_available: true
            }
        );
        assert!(shared.report().text.contains("Private, unverified claim"));
        let fenced = local
            .inspection()
            .inspect(None, None, &Probe::Fenced)
            .await
            .unwrap();
        assert_eq!(
            fenced.status(),
            DelegationStatus::Current {
                status: ChatStatus::Fenced,
                report_available: false
            }
        );
        let stale = local
            .inspection()
            .inspect(None, None, &Probe::Shared)
            .await
            .unwrap();
        assert_eq!(
            stale.status(),
            DelegationStatus::LastKnown(ChatStatus::Fenced)
        );
        assert!(!stale.report().text.contains("Private, unverified claim"));
        Ok(())
    }

    #[test]
    fn coordinator_text_is_labelled_escaped_and_bounded() {
        let message = format!(
            "\n\u{1b}[2J\u{202e}{}Never include this tail",
            "é".repeat(3000)
        );
        let excerpt = message_excerpt(&message);
        assert!(excerpt.contains("untrusted, unverified for this receipt"));
        assert!(!excerpt.contains(['\n', '\u{1b}', '\u{202e}']));
        assert!(excerpt.contains('é'));
        assert!(excerpt.ends_with("(truncated)"));
        assert!(!excerpt.contains("Never include this tail"));
    }
}
