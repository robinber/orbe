use orbe_codex::{Client, Error, History, Status};
use orbe_core::TurnId;
use orbe_core::delegation::ChatStatus;

use crate::session::DelegationStatus;
use crate::{Local, Result};

const MISSING: &str = "No matching recent answer is available. Check the terminal.";
const PRIVATE: &str = "The answer is in the terminal. No spoken excerpt is available.";

pub(super) async fn read(
    client: &mut Client,
    local: &Local,
    expected: Option<&TurnId>,
) -> Result<String> {
    let Some(id) = expected else {
        return Ok(MISSING.into());
    };
    let history = match client.history().await {
        Ok(history) => history,
        Err(Error::Rejected(_) | Error::IncompleteHistory | Error::AmbiguousHistory) => {
            return Ok(MISSING.into());
        }
        Err(error) => return Err(error.into()),
    };
    let reply = match select(&history, id) {
        Ok(reply) => reply,
        Err(reason) => return Ok(reason.into()),
    };
    // Completing a dispatch turn says nothing about the workers. Only a
    // later, separately requested answer can speak for Codex's analysis.
    if let Some(state) = local.delegation_status(Some(id)).await {
        return Ok(delegation(state));
    }
    Ok(reply.map_or_else(|| MISSING.into(), spoken))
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

fn spoken(reply: &str) -> String {
    if let Some(text) = excerpt(reply) {
        return text.into();
    }
    // A formatted reference alone says nothing about fault or success.
    if let Some(rest) = reply
        .strip_prefix("Le commit ")
        .or_else(|| reply.strip_prefix("The commit "))
        && let Some(word) = rest
            .lines()
            .next()
            .and_then(|line| line.split_whitespace().next())
    {
        let hash = word.trim_matches(['*', '`']);
        if short_hash(hash) {
            return format!(
                "The answer mentions commit {hash}. Check the terminal for the conclusion."
            );
        }
    }
    PRIVATE.into()
}

fn short_hash(word: &str) -> bool {
    (7..=8).contains(&word.len()) && word.bytes().all(|b| b.is_ascii_hexdigit())
}

// Only plain opening prose. A short commit reference can be a useful
// conclusion, but never read back an opaque identifier, path or code block.
fn excerpt(reply: &str) -> Option<&str> {
    let line = reply.lines().next()?.trim_end();
    let text = line.find(". ").map_or(line, |end| &line[..=end]);
    let body = text.strip_suffix(['.', '!', '?']).unwrap_or(text);
    if !body.starts_with(char::is_alphabetic)
        || text.chars().nth(280).is_some()
        || !body
            .chars()
            .all(|c| c.is_alphabetic() || c.is_ascii_digit() || " ,’'-€\u{a0}\u{202f}".contains(c))
    {
        return None;
    }
    // Allow a euro suffix, including French non-breaking spaces before it.
    // Keep the amount subject to the same numeric limits as other words.
    for (at, symbol) in body.match_indices(['€', '\u{a0}', '\u{202f}']) {
        let rest = &body[at + symbol.len()..];
        if symbol == "€" {
            if !body[..at]
                .trim_end()
                .ends_with(|c: char| c.is_ascii_digit())
                || rest.starts_with(char::is_alphanumeric)
            {
                return None;
            }
        } else if !rest.starts_with('€') {
            return None;
        }
    }
    let lower = body.to_lowercase();
    if lower.contains("mot de passe") {
        return None;
    }
    let mut commit = false;
    for word in lower
        .split([' ', ',', '’', '\'', '-', '€', '\u{a0}', '\u{202f}'])
        .filter(|word| !word.is_empty())
    {
        let hex = word.bytes().all(|b| b.is_ascii_hexdigit());
        let hash = commit && short_hash(word);
        if !hash
            && (word.chars().nth(24).is_some()
                || (hex && word.len() >= 7)
                || (word.bytes().any(|b| b.is_ascii_digit())
                    && (word.len() > 4 || !word.bytes().all(|b| b.is_ascii_digit()))))
        {
            return None;
        }
        if matches!(
            word,
            "key"
                | "clé"
                | "cle"
                | "token"
                | "jeton"
                | "password"
                | "secret"
                | "secrète"
                | "bearer"
                | "credential"
                | "sudo"
                | "curl"
        ) {
            return None;
        }
        commit = word == "commit";
    }
    Some(text)
}

#[cfg(test)]
mod tests {
    use super::*;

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
    fn a_marked_up_commit_is_only_a_reference() {
        let reference =
            "The answer mentions commit 5395447. Check the terminal for the conclusion.";
        for line in [
            "Le commit **`5395447`** (« Include the boundary in the capacity check ») a introduit la surréservation.\ndiff --git a/file b/file",
            "The commit `5395447` did not cause the issue.",
        ] {
            assert_eq!(spoken(line), reference);
        }
        for line in [
            "The commit **abcdef1234567890** was reviewed.",
            "Le commit **1234xyz** est en cause.",
            "Details about the commit **5395447**.",
        ] {
            assert_eq!(spoken(line), PRIVATE);
        }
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
    fn reads_euro_amounts_without_exposing_private_details() {
        for line in [
            "Le total atteint 899 € pour 37 articles.",
            "Le montant est de 39,50€.",
            "Le coût est de 19\u{a0}€.",
            "Les achats représentent 853\u{202f}€.",
        ] {
            assert_eq!(spoken(line), line);
        }
        for line in [
            "Le prix est de 12345 €.",
            "Le prix est de 12345€.",
            "Le total est de 12 € avec le token abc.",
            "La clé€ est privée.",
            "La valeur est sec€ret.",
            "La valeur est 123€456.",
        ] {
            assert_eq!(spoken(line), PRIVATE, "{line}");
        }
    }

    #[test]
    fn only_a_short_plain_conclusion_leaves_the_terminal() {
        assert_eq!(
            excerpt("Les tests passent.\nPrivate details."),
            Some("Les tests passent.")
        );
        for text in [
            "Le commit 5395447 a introduit le problème.",
            "Le commit efd75e92 est en cause.",
        ] {
            assert_eq!(excerpt(text), Some(text));
        }
        for text in [
            "diff --git a/file b/file",
            "~~~rust",
            "curl https://example.invalid",
            "PASSWORD is hidden",
            "token abc",
            "Clé secrète",
            "Turn abcd1234",
            "7f35dea",
            "Le commit 0011223344556677 est en cause.",
            "La commande est `git status`.",
            "/Users/example/project",
            "Orca report: output",
            "Connection string postgres://localhost",
            &"one ".repeat(100),
        ] {
            assert_eq!(excerpt(text), None, "{text}");
        }
    }
}
