//! Recent foreground speech belongs to one open voice conversation.

use serde_json::{Value, json};

const EXCHANGES: usize = 3;
const CHARACTERS: usize = 512;

#[derive(Default)]
pub(super) struct Dialogue {
    recent: Vec<Exchange>,
}

pub(super) struct Exchange {
    pub(super) user: String,
    pub(super) from_tool: bool,
    // None means partial or unconfirmed playback. Never guess which words were heard.
    pub(super) reply: Option<String>,
}

impl Dialogue {
    pub(super) fn recent(&self) -> &[Exchange] {
        &self.recent
    }

    pub(super) fn record(&mut self, exchange: Exchange) {
        if self.recent.len() == EXCHANGES {
            self.recent.remove(0);
        }
        self.recent.push(exchange);
    }
}

impl Exchange {
    pub(super) fn new(user: &str) -> Self {
        Self {
            user: excerpt(user),
            from_tool: false,
            reply: None,
        }
    }

    pub(super) fn tool(&mut self) {
        self.from_tool = true;
    }

    pub(super) fn spoken(&mut self, text: &str) {
        if !text.trim().is_empty() {
            self.reply = Some(excerpt(text));
        }
    }
}

// A later Live echo does not make an earlier tool result public.
pub(super) fn public_subject(recent: &[Exchange], subject: &str) -> bool {
    let subject = subject.to_lowercase();
    let mut found = false;
    for entry in recent {
        if entry.user.to_lowercase().contains(&subject)
            || entry
                .reply
                .as_ref()
                .is_some_and(|text| text.to_lowercase().contains(&subject))
        {
            if entry.from_tool {
                return false;
            }
            found = true;
        }
    }
    found
}

fn excerpt(text: &str) -> String {
    let mut chars = text.trim().chars();
    let mut excerpt: String = chars.by_ref().take(CHARACTERS).collect();
    if chars.next().is_some() {
        excerpt.pop();
        excerpt.push('…');
    }
    excerpt
}

pub(super) fn context(recent: &[Exchange]) -> Value {
    Value::Array(
        recent.iter().map(|exchange| {
            json!({"user": exchange.user, "orbe": exchange.reply, "partial": exchange.reply.is_none()})
        }).collect(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_three_bounded_exchanges_survive_in_order() {
        let mut dialogue = Dialogue::default();
        for user in ["first", "second", "third", "fourth"] {
            let mut entry = Exchange::new(user);
            entry.spoken(&"é".repeat(513));
            dialogue.record(entry);
        }
        let recent = dialogue.recent();
        assert_eq!(
            recent.iter().map(|e| e.user.as_str()).collect::<Vec<_>>(),
            ["second", "third", "fourth"]
        );
        assert_eq!(
            recent[0].reply.as_deref().unwrap(),
            format!("{}…", "é".repeat(511))
        );
        for size in [0, 1, 511, 512] {
            let text = "🙂".repeat(size);
            assert_eq!(Exchange::new(&text).user, text);
        }
    }
}
