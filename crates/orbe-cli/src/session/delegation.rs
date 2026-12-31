use std::io::{self, Write};
use std::path::Path;

use orbe_codex::{Approval, Client, Coordination, Decision, Error, OrcaAction, OrcaCall};
use orbe_core::Runtime;
use orbe_core::delegation::{
    CallId, ChatId, ChatStatus, Delegation, DelegationStore, Project, Target,
};
use orbe_core::storage::{Session, SessionId};

use super::{Local, projects};
use crate::{Result, controls, orca};

pub(super) mod status;
use status::Report;

const FENCED: &str =
    "The Orca conversation was replaced. Starting a new chat requires explicit approval.";

// Keep the exact destination and assignment shown for this approval.
pub(super) struct Preview {
    id: String,
    assignment: String,
    previous: Option<Delegation>,
    project: Option<Project>,
}

impl Preview {
    async fn still_registered(
        &self,
        home: Option<&Path>,
        call: &OrcaCall,
        source: &impl super::Worktrees,
    ) -> bool {
        match (&self.project, home, call.project.as_deref()) {
            (None, None, None) => call.coordination == Coordination::Chat,
            (Some(expected), None, None) => {
                projects::cli_project(source, Path::new(expected.path()))
                    .await
                    .as_ref()
                    == Ok(expected)
            }
            (Some(expected), Some(home), Some(name)) => {
                projects::resolve(source, home, name).await.as_ref() == Ok(expected)
            }
            _ => false,
        }
    }

    fn directory<'a>(&'a self, workspace: &'a Path) -> &'a Path {
        self.project
            .as_ref()
            .map_or(workspace, |p| Path::new(p.path()))
    }

    fn target(&self, action: OrcaAction) -> std::result::Result<Target<'_>, Error> {
        match action {
            OrcaAction::Start => Ok(Target::New),
            OrcaAction::FollowUp => Ok(Target::FollowUp(
                self.follow_up().ok_or(Error::StaleApproval)?,
            )),
            OrcaAction::Status => Err(Error::UnsupportedDecision),
        }
    }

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
    pub(crate) fn destination(
        &self,
        request: &Approval,
        call: &OrcaCall,
        workspace: &Path,
    ) -> Option<(String, &str)> {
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
        let project = preview
            .project
            .as_ref()
            .map_or_else(String::new, |p| format!("Project {:?}\n", p.name()));
        let directory = preview.directory(workspace).to_string_lossy();
        Some((
            format!(
                "Orca host {}\n{target}\n{project}Directory \"{}\"",
                orca::HOST,
                directory.escape_debug()
            ),
            &preview.assignment,
        ))
    }

    pub(crate) fn show_preview(
        &self,
        request: &Approval,
        call: &OrcaCall,
        workspace: &Path,
    ) -> io::Result<()> {
        let Some((destination, assignment)) = self.destination(request, call, workspace) else {
            return Ok(());
        };
        let mut out = io::stderr().lock();
        writeln!(
            out,
            "\nApproval pending {} for turn {}",
            request.id,
            request.turn.as_str().escape_debug()
        )?;
        if request.revised() {
            writeln!(out, "The assignment or target changed. Review it again.")?;
        }
        writeln!(out, "{destination}")?;
        writeln!(out, "Assignment {assignment:?}")?;
        writeln!(out, "Allow once with /approve {}", request.id)?;
        writeln!(out, "Refuse with /decline {}", request.id)?;
        writeln!(out, "Use /detach to leave it unanswered.")
    }

    pub(crate) async fn orca_request(&mut self, client: &mut Client, id: &str) -> Result<()> {
        let call = match client.orca_call(id) {
            Ok(call) => call,
            Err(error) => return controls::control_error(error),
        };
        let call_id = call.call.clone();
        let project = match (self.assistant_home.as_deref(), call.project.as_deref()) {
            (None, None) => None,
            (Some(home), Some("")) if call.action == OrcaAction::Status => {
                let registry = projects::registered(&orca::Client::local(), home).await;
                return Report::listed(registry).reply(client, id, &call_id).await;
            }
            (Some(home), Some(name)) => {
                match projects::resolve(&orca::Client::local(), home, name).await {
                    Ok(project) => Some(project),
                    Err(reason) => return Report::failed(reason).reply(client, id, &call_id).await,
                }
            }
            _ => {
                return Report::failed(
                    "Invalid project selection. Ask which project to use. No assignment sent.",
                )
                .reply(client, id, &call_id)
                .await;
            }
        };
        let report = if call.action == OrcaAction::Status {
            self.inspection()
                .delegation_report(project.as_ref())
                .await
                .unwrap_or_else(|| Report::failed("No Orca delegation recorded."))
        } else {
            let Some(request) = client.approvals().iter().find(|r| r.id == id) else {
                return Ok(());
            };
            match self.preview(client, request, call, project).await {
                Ok(preview) => {
                    self.preview = Some(preview);
                    self.show_preview(request, call, client.conversation().workspace())?;
                    return Ok(());
                }
                Err(reason) => Report::failed(reason),
            }
        };
        report.reply(client, id, &call_id).await
    }

    async fn preview(
        &self,
        client: &Client,
        request: &Approval,
        call: &OrcaCall,
        project: Option<Project>,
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
        let latest = self
            .store
            .latest_delegation(&session.id)
            .await
            .map_err(|_| "Cannot verify the latest Orca target.")?;
        if latest
            .as_ref()
            .is_some_and(|d| d.parent == parent.id || d.call == call.call)
        {
            return Err("Orca delegation already recorded. Do not retry.");
        }
        let previous = match &project {
            Some(project) => self
                .store
                .latest_for_project(&session.id, Some(project.path()))
                .await
                .map_err(|_| "Cannot verify the latest project chat.")?,
            None => latest,
        };
        let project = if self.assistant_home.is_none()
            && (call.coordination == Coordination::Workers
                || (call.action == OrcaAction::FollowUp
                    && previous.as_ref().is_some_and(|p| p.project.is_some())))
        {
            Some(
                projects::cli_project(&orca::Client::local(), client.conversation().workspace())
                    .await?,
            )
        } else {
            project
        };
        if call.action == OrcaAction::FollowUp
            && previous.as_ref().is_some_and(|p| p.project != project)
        {
            return Err("The registered project changed. Do not reuse the previous chat.");
        }
        if call.action == OrcaAction::FollowUp
            && previous
                .as_ref()
                .is_some_and(|d| d.status == ChatStatus::Fenced)
        {
            return Err(FENCED);
        }
        let mut assignment = call.assignment.clone();
        if call.coordination == Coordination::Workers {
            assignment
                .push_str(&orca::protocol(&parent.id).ok_or("Invalid orchestration reference.")?);
        }
        let preview = Preview {
            assignment,
            id: request.id.clone(),
            previous,
            project,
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
        if decision == Decision::AcceptOnce
            && call.action == OrcaAction::Start
            && !preview
                .still_registered(
                    self.assistant_home.as_deref(),
                    &call,
                    &orca::Client::local(),
                )
                .await
        {
            let fresh = match client.revise_orca(id, &call.call).await {
                Ok(fresh) => fresh,
                Err(error) => return controls::control_error(error),
            };
            return self.orca_request(client, &fresh).await;
        }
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

    async fn claim_delegation(
        &self,
        id: &SessionId,
        parent: &orbe_core::storage::RequestId,
        turn: &orbe_core::TurnId,
        preview: &Preview,
        call: &OrcaCall,
        target: Target<'_>,
    ) -> Option<Report> {
        if self
            .store
            .begin_for_project(
                id,
                parent,
                turn,
                &call.call,
                target,
                preview.project.as_ref(),
            )
            .await
            .is_err()
        {
            return Some(Report::failed(
                "Orca target changed or assignment already recorded. No retry.",
            ));
        }
        if call.coordination == Coordination::Workers
            && self.store.expect_report(id, &call.call).await.is_err()
        {
            return Some(
                if self.store.record_not_sent(id, &call.call).await.is_err() {
                    Report::unconfirmed("could not register the orchestration")
                } else {
                    Report::failed("Could not register the orchestration. No assignment sent.")
                },
            );
        }
        None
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
        let target = preview.target(call.action)?;
        if let Some(report) = self
            .claim_delegation(id, &parent.id, turn, preview, call, target)
            .await
        {
            return Ok(report);
        }
        let orca = orca::Client::local();
        let home = self.assistant_home.as_deref();
        if !preview.still_registered(home, call, &orca).await {
            if self.store.record_not_sent(id, &call.call).await.is_err() {
                return Ok(Report::unconfirmed("could not record the changed project"));
            }
            return Ok(Report::failed(
                "Project changed or unavailable. No assignment sent. Ask before retrying.",
            ));
        }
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
                let chat = match orca
                    .cli
                    .launch(
                        "codex",
                        preview.directory(client.conversation().workspace()),
                    )
                    .await
                {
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
                // A worktree can be replaced at the same path while the chat starts.
                if !preview.still_registered(home, call, &orca).await {
                    return Ok(Report::failed(
                        "The chat exists but the project changed or became unavailable. No assignment sent. Do not retry.",
                    ));
                }
                client.check_orca(&preview.id, &call.call).await?;
                chat
            }
        };
        let receipt = match orca.cli.send(&chat, &preview.assignment).await {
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
