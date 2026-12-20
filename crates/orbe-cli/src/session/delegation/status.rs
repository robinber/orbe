use std::fmt;
use std::io::{self, Write};

use orbe_codex::Client;
use orbe_core::delegation::{CallId, ChatId, ChatStatus, DelegationStore, ReceiptId};

use super::Local;
use crate::orca::{self, Observation};
use crate::{Result, controls};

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
        ChatStatus::Fenced => "Orca blocked the coordinator request.",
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
    pub(crate) async fn refresh_delegation(&self) -> io::Result<()> {
        if let Some(report) = self.delegation_report().await {
            writeln!(io::stderr(), "{}", report.text)?;
        }
        Ok(())
    }

    pub(super) async fn delegation_report(&self) -> Option<Report> {
        let session = &self.session.as_ref()?.id;
        let saved = match self.store.latest_delegation(session).await {
            Ok(saved) => saved?,
            Err(_) => return Some(Report::failed("Orca state unavailable.")),
        };
        let chat = saved.chat.as_ref().map_or("unknown", ChatId::as_str);
        let receipt = saved.receipt.as_ref().map_or("unknown", ReceiptId::as_str);
        let header = format!("Orca host {} | chat {chat} | receipt {receipt}", orca::HOST);
        let (Some(chat), Some(receipt)) = (&saved.chat, &saved.receipt) else {
            return Some(Report::failed(format!(
                "{header} | {} Worker outcome unverified.",
                chat_state(ChatStatus::Unconfirmed)
            )));
        };
        let (status, message) = match orca::Client::local().observe(chat, receipt).await {
            Ok(Observation::TimedOut) => (ChatStatus::TimedOut, None),
            Ok(Observation::Failed) => (ChatStatus::Failed, None),
            Ok(Observation::Interrupted) => (ChatStatus::Interrupted, None),
            Ok(Observation::Fenced) => (ChatStatus::Fenced, None),
            Ok(Observation::Refused) => (ChatStatus::Refused, None),
            Ok(Observation::ChatReplied { latest_chat_report }) => {
                (ChatStatus::Replied, Some(latest_chat_report))
            }
            Ok(Observation::ChatShared { latest_chat_report }) => {
                (ChatStatus::Shared, Some(latest_chat_report))
            }
            Err(error) => {
                return Some(Report::failed(format!(
                    "{header} | Refresh unavailable ({error}). Last check — {} Worker outcome unverified.",
                    chat_state(saved.status)
                )));
            }
        };
        if self
            .store
            .observe_chat(session, chat, receipt, status)
            .await
            .is_err()
        {
            return Some(Report::failed(format!(
                "{header} | Could not confirm the latest state. Last check — {} Worker outcome unverified.",
                chat_state(saved.status)
            )));
        }
        let detail = match message {
            Some(Ok(Some(text))) => message_excerpt(&text),
            Some(Ok(None) | Err(_)) => " Latest coordinator report unavailable.".into(),
            None => String::new(),
        };
        Some(Report {
            success: true,
            text: format!(
                "{header} | {} Worker outcome unverified.{detail}",
                chat_state(status)
            ),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
