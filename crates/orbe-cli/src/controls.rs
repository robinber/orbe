use std::io::{self, Write};

use orbe_codex::{Approval, Client, Decision, Error, History};
use orbe_core::{ConversationError, Runtime, TurnId};

use crate::session::{Abandon, Local};
use crate::{Result, display};

pub(super) const HELP: &str = "Use /status, /history, /steer TEXT, /interrupt, /approve ID, /decline ID or /detach.\nWith --voice, use /voice off or /voice on.";

pub(super) async fn review(client: &mut Client, local: &mut Local) -> Result<()> {
    if let Some(request) = client.approvals().last() {
        if request.orca.is_some() {
            let id = request.id.clone();
            local.orca_request(client, &id).await?;
        } else {
            approval(request)?;
        }
    }
    Ok(())
}

fn approval(request: &Approval) -> io::Result<()> {
    let mut out = io::stderr().lock();
    writeln!(
        out,
        "\nApproval pending {} for turn {}",
        request.id,
        request.turn.as_str().escape_debug()
    )?;
    if let Some(command) = &request.command {
        writeln!(out, "Command {command:?}")?;
    }
    if let Some(cwd) = &request.cwd {
        writeln!(
            out,
            "Directory \"{}\"",
            cwd.to_string_lossy().escape_debug()
        )?;
    }
    if request.can_accept {
        writeln!(out, "Allow once with /approve {}", request.id)?;
    }
    if request.can_decline {
        writeln!(out, "Refuse with /decline {}", request.id)?;
    }
    if !request.can_accept && !request.can_decline {
        writeln!(out, "No supported decision is available for this request.")?;
    }
    writeln!(
        out,
        "Use /interrupt to stop the turn or /detach to leave it unanswered."
    )
}

const FINALIZING: &str = "Controls closed, waiting for the final event.";

fn status(client: &Client, local: &Local) -> io::Result<()> {
    let conversation = client.conversation();
    writeln!(
        io::stderr(),
        "thread {}",
        conversation.thread_id().as_str().escape_debug()
    )?;
    if let Some(turn) = conversation.active_turn() {
        let state = if client.awaiting_final_event() {
            FINALIZING
        } else {
            "InProgress"
        };
        writeln!(
            io::stderr(),
            "turn {} {state}",
            turn.as_str().escape_debug()
        )?;
    } else {
        writeln!(io::stderr(), "No active turn.")?;
    }
    if local.unconfirmed() {
        writeln!(io::stderr(), "Send unconfirmed. New messages are blocked.")?;
    }
    for request in client.approvals() {
        if let Some(call) = &request.orca {
            local.show_preview(request, call, conversation.workspace())?;
        } else {
            approval(request)?;
        }
    }
    Ok(())
}

async fn history(client: &mut Client) -> Result<()> {
    let turns = match client.history().await {
        Ok(turns) => turns,
        Err(Error::Rejected(..)) => {
            writeln!(io::stderr(), "Codex could not provide recent history.")?;
            return Ok(());
        }
        Err(error) => return Err(error.into()),
    };
    if turns.is_empty() {
        writeln!(io::stderr(), "No turns yet.")?;
    }
    for turn in turns {
        writeln!(
            io::stderr(),
            "turn {} {:?}",
            turn.id.as_str().escape_debug(),
            turn.status
        )?;
        if let Some(reply) = turn.reply {
            display(&reply)?;
            display("\n")?;
        }
    }
    Ok(())
}

pub(super) fn report(result: std::result::Result<(), Error>, success: &str) -> Result<()> {
    match result {
        Ok(()) => Ok(writeln!(io::stderr(), "{success}")?),
        Err(error) => control_error(error),
    }
}

pub(super) fn control_error(error: Error) -> Result<()> {
    match error {
        Error::StaleApproval
        | Error::UnsupportedDecision
        | Error::EmptyDirection
        | Error::Conversation(ConversationError::StaleTurn)
        | Error::Rejected(..) => {
            writeln!(
                io::stderr(),
                "{error}. Use /status to check the current turn."
            )?;
            Ok(())
        }
        other => Err(other.into()),
    }
}

pub(super) enum Outcome<'a> {
    Continue,
    Detach,
    Released,
    Recovered(History),
    StopRejected(&'a str),
}

pub(super) async fn handle<'a>(
    client: &mut Client,
    local: &mut Local,
    line: &'a str,
    finder: bool,
) -> Result<Outcome<'a>> {
    let text = line.trim();
    let (name, args) = text
        .split_once(char::is_whitespace)
        .map_or((text, ""), |(name, rest)| (name, rest.trim_start()));
    match (name, args) {
        ("", "") => {}
        ("/detach", "") => return Ok(Outcome::Detach),
        ("/status", "") => {
            status(client, local)?;
            local.inspection().refresh_delegation().await?;
        }
        ("/history", "") => history(client).await?,
        ("/approve" | "/decline", id) if !id.is_empty() && !id.contains(char::is_whitespace) => {
            let (decision, message) = if name == "/approve" {
                (Decision::AcceptOnce, "One-time approval sent.")
            } else {
                (Decision::Decline, "Decline sent.")
            };
            if client
                .approvals()
                .iter()
                .any(|a| a.id == id && a.orca.is_some())
            {
                local.orca_decision(client, id, decision).await?;
            } else {
                report(client.decide(id, decision).await, message)?;
            }
        }
        ("/interrupt", id) if !id.is_empty() => {
            let result = client.interrupt_pending(id).await;
            if matches!(result, Err(Error::Rejected("turn/interrupt", _))) {
                return Ok(Outcome::StopRejected(id));
            }
            report(result, "Interruption requested.")?;
        }
        ("/steer", _) | ("/interrupt", "") => {
            if let Some(turn) = client.conversation().active_turn().cloned() {
                if name == "/steer" {
                    report(client.steer(&turn, args).await, "Steering sent.")?;
                } else {
                    report(client.interrupt(&turn).await, "Interruption requested.")?;
                }
            } else {
                writeln!(io::stderr(), "No active turn. Nothing sent.")?;
            }
        }
        ("/abandon", id) if client.conversation().active_turn().is_none() && !id.is_empty() => {
            match local.abandon(client, id, finder).await? {
                Abandon::Released => return Ok(Outcome::Released),
                Abandon::Incomplete => {}
                Abandon::Recovered(history) => return Ok(Outcome::Recovered(history)),
            }
        }
        _ if text.starts_with('/') => writeln!(io::stderr(), "{HELP}")?,
        _ => {
            if matches!(
                message(client, local, text, None, None).await?,
                Sent::Refused
            ) {
                return Err(REFUSED.into());
            }
        }
    }
    Ok(Outcome::Continue)
}

pub(super) const REFUSED: &str = "Codex refused the request. No turn started.";

pub(super) enum Sent {
    Started(TurnId),
    Refused,
    Blocked,
}

// Ordinary text from either input has exactly one route into a new turn.
pub(super) async fn message(
    client: &mut Client,
    local: &mut Local,
    text: &str,
    dialogue: Option<&str>,
    voice: Option<orbe_codex::WebAccess>,
) -> Result<Sent> {
    if client.awaiting_final_event() {
        writeln!(io::stderr(), "{FINALIZING} Input not sent.")?;
    } else if client.conversation().active_turn().is_some() {
        writeln!(
            io::stderr(),
            "Turn active. Input not sent. Use /steer TEXT to redirect it."
        )?;
    } else if local.unconfirmed() {
        writeln!(
            io::stderr(),
            "Send unconfirmed. Input not sent. Use /detach or the exact /abandon command."
        )?;
    } else {
        let Some(turn) = local.send(client, text, dialogue, voice).await? else {
            return Ok(Sent::Refused);
        };
        writeln!(
            io::stderr(),
            "turn {} InProgress",
            turn.as_str().escape_debug()
        )?;
        return Ok(Sent::Started(turn));
    }
    Ok(Sent::Blocked)
}
