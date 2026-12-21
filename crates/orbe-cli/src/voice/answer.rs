use orbe_codex::{Client, Error, History, Status};
use orbe_core::TurnId;

use crate::Result;

const MISSING: &str = "No matching recent answer is available. Check the terminal.";
const PRIVATE: &str = "The answer is in the terminal. No spoken excerpt is available.";

pub(super) async fn read(client: &mut Client, expected: Option<&TurnId>) -> Result<String> {
    let Some(id) = expected else {
        return Ok(MISSING.into());
    };
    match client.history().await {
        Ok(history) => Ok(select(&history, id)),
        Err(Error::Rejected(_) | Error::IncompleteHistory | Error::AmbiguousHistory) => {
            Ok(MISSING.into())
        }
        Err(error) => Err(error.into()),
    }
}

fn select(history: &[History], expected: &TurnId) -> String {
    let Some((latest, earlier)) = history.split_last() else {
        return MISSING.into();
    };
    if latest.id != *expected || earlier.iter().any(|entry| entry.id == *expected) {
        return MISSING.into();
    }
    match latest.status {
        Status::Completed => match latest.reply.as_deref() {
            Some(reply) if !reply.trim().is_empty() => spoken(reply),
            _ => MISSING.into(),
        },
        Status::InProgress => "The request is still in progress.".into(),
        Status::Interrupted => "The latest request was interrupted.".into(),
        Status::Failed => "The latest request failed.".into(),
    }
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
            .all(|c| c.is_alphabetic() || c.is_ascii_digit() || " ,’'-".contains(c))
    {
        return None;
    }
    let lower = body.to_lowercase();
    if lower.contains("mot de passe") {
        return None;
    }
    let mut commit = false;
    for word in lower
        .split([' ', ',', '’', '\'', '-'])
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
    fn a_marked_up_commit_is_only_a_reference() -> Result<()> {
        let id = TurnId::new("latest")?;
        let reply = |text: &str| {
            select(
                &[History {
                    id: id.clone(),
                    status: Status::Completed,
                    reply: Some(text.into()),
                }],
                &id,
            )
        };
        let reference =
            "The answer mentions commit 5395447. Check the terminal for the conclusion.";
        for line in [
            "Le commit **`5395447`** (« Include the boundary in the capacity check ») a introduit la surréservation.\ndiff --git a/file b/file",
            "The commit `5395447` did not cause the issue.",
        ] {
            assert_eq!(reply(line), reference);
        }
        for line in [
            "The commit **abcdef1234567890** was reviewed.",
            "Le commit **1234xyz** est en cause.",
            "Details about the commit **5395447**.",
        ] {
            assert_eq!(reply(line), PRIVATE);
        }
        Ok(())
    }

    #[test]
    fn refuses_older_ambiguous_failed_and_incomplete_work() -> Result<()> {
        let id = TurnId::new("latest")?;
        let entry = |status| History {
            id: id.clone(),
            status,
            reply: Some("Sensitive answer".into()),
        };
        assert_eq!(select(&[], &id), MISSING);
        assert_eq!(
            select(&[entry(Status::Completed)], &TurnId::new("other")?),
            MISSING
        );
        assert_eq!(
            select(&[entry(Status::Completed), entry(Status::Completed)], &id),
            MISSING
        );
        for status in [Status::Failed, Status::Interrupted, Status::InProgress] {
            assert!(!select(&[entry(status)], &id).contains("Sensitive"));
        }
        let missing = History {
            reply: None,
            ..entry(Status::Completed)
        };
        assert_eq!(select(&[missing], &id), MISSING);
        Ok(())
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
