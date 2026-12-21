use std::io::{self, Write};
use std::path::Path;

use orbe_codex::{Approval, Client, Decision, Error, OrcaAction, OrcaCall};
use orbe_core::Runtime;
use orbe_core::delegation::{CallId, ChatId, ChatStatus, Delegation, DelegationStore, Target};
use orbe_core::storage::{Session, SessionId};

use super::Local;
use crate::{Result, controls, orca};

pub(super) mod status;
use status::Report;

const FENCED: &str =
    "The Orca conversation was replaced. Starting a new chat requires explicit approval.";

// Keep the exact destination shown for this token. The runtime owns the assignment.
pub(super) struct Preview {
    id: String,
    previous: Option<Delegation>,
}

impl Preview {
    fn follow_up(&self) -> Option<&ChatId> {
        self.previous
            .as_ref()
            .filter(|d| d.receipt.is_some())?
            .chat
            .as_ref()
    }
}

impl Local {
    // Both interfaces show the same verified destination and replacement warning.
    pub(crate) fn destination(&self, request: &Approval, call: &OrcaCall) -> Option<String> {
        let preview = self.preview.as_ref().filter(|p| p.id == request.id)?;
        let target = match call.action {
            OrcaAction::Status => return None,
            OrcaAction::FollowUp => format!("Existing Orca chat {}", preview.follow_up()?),
            OrcaAction::Start => {
                let warning = match &preview.previous {
                    Some(previous) if previous.receipt.is_none() =>
                        "\nPrevious Orca delegation is unconfirmed. A new chat would replace it and could duplicate work.".into(),
                    Some(Delegation { chat: Some(chat), .. }) => format!(
                        "\nThis replaces chat {chat} as the follow-up target. Prior work may still be running."
                    ),
                    _ => String::new(),
                };
                format!("New Orca chat{warning}")
            }
        };
        Some(format!("Orca host {}\n{target}", orca::HOST))
    }

    pub(crate) fn show_preview(
        &self,
        request: &Approval,
        call: &OrcaCall,
        workspace: &Path,
    ) -> io::Result<()> {
        let Some(destination) = self.destination(request, call) else {
            return Ok(());
        };
        let mut out = io::stderr().lock();
        writeln!(
            out,
            "\nApproval pending {} for turn {}",
            request.id,
            request.turn.as_str().escape_debug()
        )?;
        writeln!(out, "{destination}")?;
        writeln!(
            out,
            "Directory \"{}\"",
            workspace.to_string_lossy().escape_debug()
        )?;
        writeln!(out, "Assignment {:?}", call.assignment)?;
        writeln!(out, "Allow once with /approve {}", request.id)?;
        writeln!(out, "Refuse with /decline {}", request.id)?;
        writeln!(out, "Use /detach to leave it unanswered.")
    }

    pub(crate) async fn orca_request(&mut self, client: &mut Client, id: &str) -> Result<()> {
        let call = match client.orca_call(id) {
            Ok(call) => call,
            Err(error) => return controls::control_error(error),
        };
        let report = if self.assistant {
            Report::failed("Orca is unavailable in the main conversation. No assignment sent.")
        } else if call.action == OrcaAction::Status {
            self.delegation_report()
                .await
                .unwrap_or_else(|| Report::failed("No Orca delegation recorded."))
        } else {
            let Some(request) = client.approvals().iter().find(|r| r.id == id) else {
                return Ok(());
            };
            match self.preview(client, request, call).await {
                Ok(preview) => {
                    self.preview = Some(preview);
                    self.show_preview(request, call, client.conversation().workspace())?;
                    return Ok(());
                }
                Err(reason) => Report::failed(reason),
            }
        };
        let call_id = call.call.clone();
        report.reply(client, id, &call_id).await
    }

    async fn preview(
        &self,
        client: &Client,
        request: &Approval,
        call: &OrcaCall,
    ) -> std::result::Result<Preview, &'static str> {
        if self
            .preview
            .as_ref()
            .is_some_and(|p| client.approvals().iter().any(|a| a.id == p.id))
        {
            return Err("Another Orca assignment is awaiting approval.");
        }
        let session = self.session.as_ref().ok_or("No attached Orbe session.")?;
        let parent = session
            .pending
            .as_ref()
            .filter(|p| p.turn.as_ref() == Some(&request.turn))
            .ok_or("No confirmed parent turn. No assignment sent.")?;
        let previous = self
            .store
            .latest_delegation(&session.id)
            .await
            .map_err(|_| "Cannot verify the latest Orca target.")?;
        if previous
            .as_ref()
            .is_some_and(|d| d.parent == parent.id || d.call == call.call)
        {
            return Err("Orca delegation already recorded. Do not retry.");
        }
        if call.action == OrcaAction::FollowUp
            && previous
                .as_ref()
                .is_some_and(|d| d.status == ChatStatus::Fenced)
        {
            return Err(FENCED);
        }
        let preview = Preview {
            id: request.id.clone(),
            previous,
        };
        if call.action == OrcaAction::FollowUp && preview.follow_up().is_none() {
            return Err(
                "No confirmed Orca chat. No message sent. Ask before starting a replacement.",
            );
        }
        Ok(preview)
    }

    pub(crate) async fn orca_decision(
        &mut self,
        client: &mut Client,
        id: &str,
        decision: Decision,
    ) -> Result<()> {
        let call = match client.orca_call(id) {
            Ok(call) => call.clone(),
            Err(error) => return controls::control_error(error),
        };
        let Some(preview) = self.preview.take_if(|p| p.id == id) else {
            return controls::control_error(Error::StaleApproval);
        };
        let report = match decision {
            Decision::Decline => Report::failed("User declined the Orca assignment. Do not retry."),
            Decision::AcceptOnce => match self.delegate(client, &preview, &call).await {
                Ok(report) => report,
                Err(error) => return controls::control_error(error),
            },
        };
        report.reply(client, id, &call.call).await
    }

    // Only the first external command can establish that no work started.
    // Once a process ran, even a missing or malformed response is uncertain.
    async fn first_command_failed(
        &self,
        session: &SessionId,
        call: &CallId,
        error: orca::Error,
    ) -> Report {
        if let orca::Error::Spawn(reason) = &error
            && matches!(
                reason.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::PermissionDenied
            )
        {
            if self.store.record_not_sent(session, call).await.is_err() {
                return Report::unconfirmed("could not record the failed attempt");
            }
            return Report::failed(format!(
                "Assignment not sent ({error}). Do not retry automatically."
            ));
        }
        Report::unconfirmed(error)
    }

    async fn delegate(
        &self,
        client: &mut Client,
        preview: &Preview,
        call: &OrcaCall,
    ) -> std::result::Result<Report, Error> {
        let Some(Session {
            id,
            pending: Some(parent),
            ..
        }) = &self.session
        else {
            return Err(Error::StaleApproval);
        };
        let turn = client
            .conversation()
            .active_turn()
            .ok_or(Error::StaleApproval)?;
        let target = match call.action {
            OrcaAction::Start => Target::New,
            OrcaAction::FollowUp => {
                Target::FollowUp(preview.follow_up().ok_or(Error::StaleApproval)?)
            }
            OrcaAction::Status => return Err(Error::UnsupportedDecision),
        };
        if self
            .store
            .begin_delegation(id, &parent.id, turn, &call.call, target)
            .await
            .is_err()
        {
            return Ok(Report::failed(
                "Orca target changed or assignment already recorded. No retry.",
            ));
        }
        let orca = orca::Client::local();
        if let Err(error) = client.check_orca(&preview.id, &call.call).await {
            if let Err(reason) = self.store.record_not_sent(id, &call.call).await {
                writeln!(
                    io::stderr(),
                    "No Orca command ran, but delivery remains unconfirmed in storage ({reason})."
                )?;
            }
            return Err(error);
        }
        let chat = match target {
            Target::FollowUp(chat) => chat.clone(),
            Target::New => {
                let chat = match orca.launch(client.conversation().workspace()).await {
                    Ok(chat) => chat,
                    Err(error) => {
                        return Ok(self.first_command_failed(id, &call.call, error).await);
                    }
                };
                if self.store.record_chat(id, &call.call, &chat).await.is_err() {
                    return Ok(Report::unconfirmed(
                        "could not save the new chat, no assignment sent",
                    ));
                }
                // A terminal event or request resolution can arrive while Orca starts.
                client.check_orca(&preview.id, &call.call).await?;
                chat
            }
        };
        let receipt = match orca.send(&chat, &call.assignment).await {
            Ok(receipt) => receipt,
            Err(error) if matches!(target, Target::FollowUp(_)) => {
                return Ok(self.first_command_failed(id, &call.call, error).await);
            }
            Err(error) => return Ok(Report::unconfirmed(error)),
        };
        if self
            .store
            .record_receipt(id, &call.call, &chat, &receipt)
            .await
            .is_err()
        {
            return Ok(Report::unconfirmed("could not save the receipt"));
        }
        Ok(Report::accepted(&chat, &receipt))
    }
}
