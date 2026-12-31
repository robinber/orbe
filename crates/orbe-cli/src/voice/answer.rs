use orbe_codex::{Client, Error, History, Status};
use orbe_core::delegation::ChatStatus;
use orbe_core::{Runtime, TurnId};

use super::busy;
use crate::session::{DelegationStatus, Inspection, same_name};
use crate::{Local, Result};

const MISSING: &str = "No matching recent answer is available.";
const EXCERPT_LIMIT: usize = 280;

pub(super) fn project_matches(client: &Client, local: &Local, selector: Option<&str>) -> bool {
    if local.assistant_home.is_none()
        && let Some(name) = selector
    {
        let cwd = client.conversation().workspace();
        return cwd.to_str() == Some(name)
            || cwd
                .file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| same_name(n, name));
    }
    true
}

pub(super) async fn status(
    inspection: &Inspection,
    turn: Option<&str>,
    selector: Option<&str>,
    text: &str,
) -> Answer {
    let mut answer = match inspection
        .spoken_status(text, selector, false, &crate::orca::Client::local())
        .await
    {
        Err(reason) => Answer::notice(
            turn.map_or_else(|| reason.into(), |status| format!("{status} {reason}")),
        ),
        Ok(Some((_, DelegationStatus::Counts(text)))) => Answer::speech(text, None),
        // The user can hear which project was understood.
        Ok(Some((Some(name), state))) => {
            Answer::notice(format!("Project {name:?}. {}", delegation(state)))
        }
        Ok(Some((None, state))) => Answer::notice(delegation(state)),
        Ok(None) => {
            let turn = turn.unwrap_or("Codex is idle.");
            Answer::notice(match inspection.delegation_status(None).await {
                Some(state) => format!("{turn} {}", delegation(state)),
                None => turn.into(),
            })
        }
    };
    let count = inspection.pending_count().await;
    if count > 0 {
        use std::fmt::Write as _;
        if answer.speech {
            let _ = write!(
                answer.message,
                " {count} résultat{} en attente de lecture.",
                if count == 1 { "" } else { "s" }
            );
        } else {
            let _ = write!(answer.message, " {count} pending for playback.");
        }
    }
    answer
}

pub(super) async fn pending(client: &mut Client, local: &Local, id: &TurnId) -> Result<Answer> {
    if busy(client, local).is_some() {
        return Ok(Answer::speech(
            "Codex est occupé. Redemande cette réponse après le travail en cours.",
            None,
        ));
    }
    let answer = read(client, local, Target::Exact(id), None).await?;
    let message = if answer.turn.is_some() {
        format!("Réponse de Codex. {}", answer.message)
    } else {
        "Cette réponse de Codex est indisponible.".into()
    };
    Ok(Answer::speech(message, answer.turn))
}

pub(super) async fn replay(client: &mut Client, local: &Local) -> Result<Answer> {
    match busy(client, local) {
        Some(state) => Ok(Answer::notice(format!(
            "{state} No confirmed answer is available yet."
        ))),
        None => read(client, local, Target::Latest(local.last_displayed()), None).await,
    }
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
#[cfg_attr(test, derive(Debug))]
pub(super) enum Outcome {
    #[default]
    Other,
    Approval,
    Refused,
    Blocked,
    Failed,
    #[cfg(target_os = "macos")]
    Unverified,
}

#[cfg_attr(test, derive(Debug, PartialEq, Eq))]
pub(crate) struct Answer {
    pub(crate) message: String,
    pub(super) turn: Option<TurnId>,
    pub(super) speech: bool,
    pub(super) outcome: Outcome,
}

impl Answer {
    pub(super) fn speech(message: impl Into<String>, turn: Option<TurnId>) -> Self {
        Self {
            message: message.into(),
            turn,
            speech: true,
            outcome: Outcome::Other,
        }
    }

    pub(super) fn notice(message: impl Into<String>) -> Self {
        Self::outcome(message, Outcome::Other)
    }

    pub(super) fn outcome(message: impl Into<String>, outcome: Outcome) -> Self {
        Self {
            message: message.into(),
            turn: None,
            speech: false,
            outcome,
        }
    }
}

pub(super) enum Target<'a> {
    Latest(Option<&'a TurnId>),
    Exact(&'a TurnId),
}

pub(super) async fn read(
    client: &mut Client,
    local: &Local,
    target: Target<'_>,
    notify: Option<&super::Port>,
) -> Result<Answer> {
    let (id, result) = match target {
        Target::Latest(None) => return Ok(Answer::notice(MISSING)),
        Target::Latest(Some(id)) => (id, client.history().await),
        Target::Exact(id) => (
            id,
            client
                .result(id)
                .await
                .map(|turn| turn.into_iter().collect()),
        ),
    };
    let history = match result {
        Ok(history) => history,
        Err(Error::Rejected(..) | Error::IncompleteHistory | Error::AmbiguousHistory) => {
            return Ok(Answer::notice(MISSING));
        }
        Err(error) => return Err(error.into()),
    };
    let reply = match select(&history, id) {
        Ok(reply) => reply,
        Err(reason) => return Ok(Answer::notice(reason)),
    };
    // Completing a dispatch turn says nothing about the workers. Only a
    // later, separately requested answer can speak for Codex's analysis.
    if let Some(state) = local.inspection().delegation_status(Some(id)).await {
        return Ok(Answer::notice(delegation(state)));
    }
    #[cfg(target_os = "macos")]
    if local.needs_web_proof(id).await? {
        if let Some(searched) = client.offline_search(id) {
            if searched {
                return Ok(Answer::outcome(
                    "Codex used web search despite the prohibition.",
                    Outcome::Unverified,
                ));
            }
        } else {
            let Some((_, requirement)) = local.verification.as_ref().filter(|(turn, _)| turn == id)
            else {
                return Ok(Answer::outcome(
                    "No verified source is available for this reply.",
                    Outcome::Unverified,
                ));
            };
            let Some(source) =
                super::search::codex_source(client, id, requirement, reply.unwrap_or_default())
            else {
                return Ok(Answer::outcome(
                    "Codex did not supply a matching verified source.",
                    Outcome::Unverified,
                ));
            };
            if let Some(port) = notify {
                port.capsule.show_codex_source(id, source);
            }
        }
        local.confirm_web(id).await?;
    }
    #[cfg(not(target_os = "macos"))]
    let _ = notify;
    Ok(reply.map_or_else(|| Answer::notice(MISSING), |text| spoken(text, id)))
}

fn select<'a>(
    history: &'a [History],
    expected: &TurnId,
) -> std::result::Result<Option<&'a str>, &'static str> {
    let Some((latest, earlier)) = history.split_last() else {
        return Err(MISSING);
    };
    if latest.id != *expected || earlier.iter().any(|entry| entry.id == *expected) {
        return Err(MISSING);
    }
    match latest.status {
        Status::Completed => Ok(latest
            .reply
            .as_deref()
            .filter(|text| !text.trim().is_empty())),
        Status::InProgress => Err("The request is still in progress."),
        Status::Interrupted => Err("The latest request was interrupted."),
        Status::Failed => Err("The latest request failed."),
    }
}

// Never relay coordinator text, approval details or receipt identifiers.
pub(super) fn delegation(state: DelegationStatus) -> String {
    let (prefix, status, report) = match state {
        DelegationStatus::Audit(status) | DelegationStatus::Counts(status) => return status,
        DelegationStatus::Unavailable => {
            return "The assignment state is unavailable. Worker results are unverified.".into();
        }
        DelegationStatus::LastKnown(status) => (
            "Refresh unavailable. Last known state only. ",
            status,
            false,
        ),
        DelegationStatus::Current {
            status,
            report_available,
        } => ("", status, report_available),
    };
    let message = match status {
        ChatStatus::Unconfirmed => {
            "Assignment delivery is unconfirmed. Do not retry automatically."
        }
        ChatStatus::Accepted => "The coordinator accepted the assignment.",
        ChatStatus::TimedOut => {
            "The coordinator accepted the assignment. No reply was confirmed in time."
        }
        ChatStatus::Replied => "The coordinator replied.",
        ChatStatus::Shared => "The coordinator completed a shared turn.",
        ChatStatus::Failed => "The coordinator turn failed.",
        ChatStatus::Interrupted => "The coordinator turn was interrupted.",
        ChatStatus::Refused => "The coordinator request was refused.",
        ChatStatus::Fenced => {
            "The coordinator chat was replaced. A new assignment requires approval."
        }
    };
    let mut result = format!("{prefix}{message} Worker results are unverified.");
    if matches!(status, ChatStatus::Replied | ChatStatus::Shared) {
        result.push_str(if report {
            " You can ask Codex to summarize the latest coordinator report. Its link to this assignment is uncertain."
        } else {
            " The coordinator report is unavailable."
        });
    }
    result
}

/// The first line of a reply, short enough to read aloud.
pub(super) fn excerpt(reply: &str, limit: usize) -> Option<String> {
    let line = reply
        .trim_start()
        .lines()
        .next()
        .unwrap_or_default()
        .trim_end();
    let Some((limit, _)) = line.char_indices().nth(limit) else {
        return Some(line.into());
    };
    // Keep non-breaking spaces intact and leave room for an ellipsis.
    let (prefix, _) = line[..limit].rsplit_once([' ', '\t'])?;
    Some(format!("{}…", prefix.trim_end()))
}

fn spoken(reply: &str, id: &TurnId) -> Answer {
    let Some(message) = excerpt(reply, EXCERPT_LIMIT) else {
        return Answer::notice("The answer is too long to read aloud.");
    };
    Answer {
        message,
        turn: Some(id.clone()),
        speech: false,
        outcome: Outcome::Other,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn spoken(text: &str) -> Answer {
        super::spoken(text, &TurnId::new("one").unwrap())
    }

    #[test]
    fn only_a_current_coordinator_report_can_prompt_an_offer_to_summarize() {
        for (status, evidence) in [
            (ChatStatus::Unconfirmed, "unconfirmed"),
            (ChatStatus::Accepted, "accepted"),
            (ChatStatus::TimedOut, "No reply"),
            (ChatStatus::Replied, "replied"),
            (ChatStatus::Shared, "shared turn"),
            (ChatStatus::Failed, "failed"),
            (ChatStatus::Interrupted, "interrupted"),
            (ChatStatus::Refused, "refused"),
            (ChatStatus::Fenced, "replaced"),
        ] {
            let last = delegation(DelegationStatus::LastKnown(status));
            assert!(last.contains("Refresh unavailable") && last.contains(evidence));
            assert!(!last.contains("summarize"));
            for report_available in [false, true] {
                let current = delegation(DelegationStatus::Current {
                    status,
                    report_available,
                });
                assert!(
                    current.contains(evidence) && current.contains("Worker results are unverified")
                );
                let may_offer =
                    report_available && matches!(status, ChatStatus::Replied | ChatStatus::Shared);
                assert_eq!(current.contains("ask Codex to summarize"), may_offer);
                assert_eq!(
                    current.contains("link to this assignment is uncertain"),
                    may_offer
                );
            }
        }
        assert!(delegation(DelegationStatus::Unavailable).contains("unavailable"));
    }

    #[test]
    fn preserves_the_first_nonempty_line_without_rewriting_its_contents() {
        for line in [
            "The commit `5395447` did not cause the issue.",
            "Le total atteint 899 € pour 37 articles.",
            "Le montant est de 39,50€.",
            "Le coût est de 19\u{a0}€.",
            "Les achats représentent 853\u{202f}€.",
            "12345 € — **+10 %**.",
            "The token count in src/main.rs is 123456.",
            "Use `git status` to check the branch.",
            "The tests pass. Deployment is pending.",
        ] {
            let answer = spoken(line);
            assert!(answer.turn.is_some());
            assert_eq!(answer.message, line);
        }
        assert_eq!(
            spoken("1. Chiffre d’affaires : 743 €\n2. Articles : 27").message,
            "1. Chiffre d’affaires : 743 €"
        );
        assert_eq!(spoken("\n  Résumé\r\nMore details.").message, "Résumé");
    }

    #[test]
    fn refuses_older_ambiguous_failed_and_incomplete_work() -> Result<()> {
        let id = TurnId::new("latest")?;
        let entry = |status| History {
            id: id.clone(),
            status,
            reply: Some("Sensitive answer".into()),
        };
        assert_eq!(select(&[], &id), Err(MISSING));
        assert_eq!(
            select(&[entry(Status::Completed)], &TurnId::new("other")?),
            Err(MISSING)
        );
        assert_eq!(
            select(&[entry(Status::Completed), entry(Status::Completed)], &id),
            Err(MISSING)
        );
        for status in [Status::Failed, Status::Interrupted, Status::InProgress] {
            assert!(
                select(&[entry(status)], &id).is_err_and(|reason| !reason.contains("Sensitive"))
            );
        }
        let missing = History {
            reply: None,
            ..entry(Status::Completed)
        };
        assert_eq!(select(&[missing], &id), Ok(None));
        Ok(())
    }

    #[test]
    fn bounds_long_replies_at_a_word_boundary() {
        let exact = "é".repeat(280);
        assert_eq!(spoken(&exact).message, exact);
        let oversized = spoken(&"é".repeat(281));
        assert!(oversized.turn.is_none());
        assert_eq!(oversized.message, "The answer is too long to read aloud.");
        let prefix = "é".repeat(278);
        assert_eq!(
            spoken(&format!("{prefix} 12345 €")).message,
            format!("{prefix}…")
        );
        let prefix = "é".repeat(276);
        assert_eq!(
            spoken(&format!("{prefix}\t1\u{202f}234 €")).message,
            format!("{prefix}…")
        );
    }
}
