use std::fmt;
use std::io::{self, Write};

use orbe_codex::Client;
use orbe_core::TurnId;
use orbe_core::delegation::{
    CallId, ChatId, ChatStatus, Delegation, DelegationStore, Project, ReceiptId,
};

use super::Local;
use crate::session::{Worktrees, projects};
use crate::{Result, controls, orca};

pub(crate) trait ReceiptObserver {
    type Error: fmt::Display;

    async fn observe(
        &self,
        chat: &ChatId,
        receipt: &ReceiptId,
    ) -> std::result::Result<Observation<Self::Error>, Self::Error>;
}

pub(crate) enum Observation<E> {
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
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum DelegationStatus {
    Unavailable,
    LastKnown(ChatStatus),
    Current {
        status: ChatStatus,
        report_available: bool,
    },
}

enum Snapshot {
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

    fn report(self) -> Report {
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
            Err(reason) => {
                return Report::failed(format!(
                    "{header} | {reason} Last check — {} Worker outcome unverified.",
                    chat_state(saved.status)
                ));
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

impl Local {
    pub(crate) async fn spoken_status(
        &self,
        transcript: &str,
        selector: Option<&str>,
        replay: bool,
        source: &(impl Worktrees + ReceiptObserver),
    ) -> std::result::Result<Option<DelegationStatus>, &'static str> {
        let Some(home) = &self.assistant_home else {
            return Ok(None);
        };
        let paths = match &self.session {
            Some(session) => self
                .store
                .project_paths(&session.id)
                .await
                .map_err(|_| projects::CLARIFY)?,
            None => Vec::new(),
        };
        let Some(name) = projects::spoken(&paths, transcript, selector)? else {
            if !replay && !paths.is_empty() {
                return Err(projects::CLARIFY);
            }
            return Ok(None);
        };
        let project = projects::resolve(source, home, name)
            .await
            .map_err(|_| projects::CLARIFY)?;
        let state = self
            .inspect(None, Some(&project), source)
            .await
            .ok_or(projects::CLARIFY)?;
        Ok(Some(state.status()))
    }

    // A restart is a read, never a request to resume or replace an assignment.
    // The receipt can be older than the current chat target.
    pub(crate) async fn reconcile_assignments(
        &self,
        assignments: &[Delegation],
        source: &(impl Worktrees + ReceiptObserver),
    ) {
        let mut registry = None;
        for saved in assignments {
            if !matches!(saved.status, ChatStatus::Accepted | ChatStatus::TimedOut) {
                continue;
            }
            if let Some(project) = &saved.project {
                let Some(home) = self.assistant_home.as_deref() else {
                    continue;
                };
                if registry.is_none() {
                    let Ok(projects) = projects::registered(source, home).await else {
                        return;
                    };
                    registry = Some(projects);
                }
                if !registry
                    .as_ref()
                    .is_some_and(|projects| projects.contains(project))
                {
                    continue;
                }
            } else if self.assistant_home.is_some() {
                continue;
            }
            self.inspect(Some(&saved.turn), saved.project.as_ref(), source)
                .await;
        }
    }

    pub(crate) async fn refresh_delegation(&self) -> io::Result<Option<CallId>> {
        let Some(snapshot) = self.inspect(None, None, &orca::Client::local()).await else {
            return Ok(None);
        };
        let call = match &snapshot {
            Snapshot::Found { saved, .. } => Some(saved.call.clone()),
            Snapshot::Unavailable => None,
        };
        writeln!(io::stderr(), "{}", snapshot.report().text)?;
        Ok(call)
    }

    pub(super) async fn delegation_report(&self, project: Option<&Project>) -> Option<Report> {
        self.inspect(None, project, &orca::Client::local())
            .await
            .map(Snapshot::report)
    }

    pub(crate) async fn delegation_status(
        &self,
        parent: Option<&TurnId>,
    ) -> Option<DelegationStatus> {
        self.inspect(parent, None, &orca::Client::local())
            .await
            .as_ref()
            .map(Snapshot::status)
    }

    async fn inspect(
        &self,
        parent: Option<&TurnId>,
        project: Option<&Project>,
        observer: &impl ReceiptObserver,
    ) -> Option<Snapshot> {
        let session = &self.session.as_ref()?.id;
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
        let (Some(chat), Some(receipt)) = (&saved.chat, &saved.receipt) else {
            return Some(Snapshot::Found {
                saved: Box::new(saved),
                message: Ok(None),
            });
        };
        let outcome = match observer.observe(chat, receipt).await {
            Ok(observation) => {
                let (status, message) = observation.parts();
                self.store
                    .observe_chat(session, chat, receipt, status)
                    .await
                    .map(|()| (status, message))
                    .map_err(|_| "Could not confirm the latest state.".to_owned())
            }
            Err(error) => Err(format!("Refresh unavailable ({error}).")),
        };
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
            Ok((status, text)) if status == current.status => Ok(text),
            Ok(_) => return Some(Snapshot::Unavailable),
            Err(reason) => Err(reason),
        };
        Some(Snapshot::Found {
            saved: Box::new(current),
            message,
        })
    }
}

impl<E> Observation<E> {
    fn parts(self) -> (ChatStatus, Option<String>) {
        let (status, report) = match self {
            Self::TimedOut => return (ChatStatus::TimedOut, None),
            Self::Failed => return (ChatStatus::Failed, None),
            Self::Interrupted => return (ChatStatus::Interrupted, None),
            Self::Fenced => return (ChatStatus::Fenced, None),
            Self::Refused => return (ChatStatus::Refused, None),
            Self::ChatReplied { latest_chat_report } => (ChatStatus::Replied, latest_chat_report),
            Self::ChatShared { latest_chat_report } => (ChatStatus::Shared, latest_chat_report),
        };
        // An unavailable report does not invalidate the verified receipt.
        match report {
            Ok(text) => (status, text),
            Err(_) => (status, None),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use orbe_core::delegation::Target;
    use orbe_core::storage::Storage;
    use orbe_core::{Conversation, ThreadId};
    use orbe_storage::SqliteStore;

    enum Probe<'a> {
        Offline,
        Shared,
        Fenced,
        Superseded(&'a SqliteStore, &'a Conversation),
    }

    impl ReceiptObserver for Probe<'_> {
        type Error = &'static str;

        async fn observe(
            &self,
            chat: &ChatId,
            receipt: &ReceiptId,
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
            .inspect(None, None, &Probe::Superseded(&local.store, &project))
            .await
            .unwrap();
        assert_eq!(old.status(), DelegationStatus::Unavailable);
        assert!(!old.report().text.contains("Late reply"));
        let new = local.inspect(None, None, &Probe::Shared).await.unwrap();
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
                .inspect(Some(&later), None, &Probe::Shared)
                .await
                .is_none()
        );
        let unavailable = local.inspect(None, None, &Probe::Offline).await.unwrap();
        assert_eq!(
            unavailable.status(),
            DelegationStatus::LastKnown(ChatStatus::Accepted)
        );
        let shared = local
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
        let fenced = local.inspect(None, None, &Probe::Fenced).await.unwrap();
        assert_eq!(
            fenced.status(),
            DelegationStatus::Current {
                status: ChatStatus::Fenced,
                report_available: false
            }
        );
        let stale = local.inspect(None, None, &Probe::Shared).await.unwrap();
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
