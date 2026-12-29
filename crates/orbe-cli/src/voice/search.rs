//! One transient public lookup, independent of the microphone and the Codex turn.

use std::{
    cell::Cell,
    io::{self, Write},
    time::Duration,
};

use reqwest::Url;
use tokio::{sync::oneshot, time::timeout};

use super::Port;
use crate::Result;

pub(super) trait Search {
    async fn lookup(&self, question: &Question) -> std::result::Result<Page, Failure>;
}

pub(super) struct Question {
    pub(super) text: String,
    pub(super) subject: Option<String>,
    pub(super) source: Requirement,
}

#[derive(PartialEq, Eq)]
pub(crate) enum Requirement {
    Any,
    Domain(String),
    Unknown,
}

impl Requirement {
    pub(super) fn new(named: bool, hint: Option<&str>) -> Self {
        if !named {
            return Self::Any;
        }
        match hint {
            Some(host) if domain(host) => Self::Domain(host.to_ascii_lowercase()),
            _ => Self::Unknown,
        }
    }

    pub(super) fn accepts(&self, host: &str) -> bool {
        match self {
            Self::Any => true,
            Self::Unknown => false,
            Self::Domain(required) => {
                let host = host.to_ascii_lowercase();
                host == *required
                    || host
                        .strip_suffix(required)
                        .is_some_and(|prefix| prefix.ends_with('.'))
            }
        }
    }
}

pub(super) fn domain(host: &str) -> bool {
    host.len() <= 253
        && host.contains('.')
        && host.split('.').all(|label| {
            !label.is_empty()
                && label.len() <= 63
                && !label.starts_with('-')
                && !label.ends_with('-')
                && label
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || c == b'-')
        })
        && host
            .rsplit('.')
            .next()
            .is_some_and(|s| s.len() > 1 && s.bytes().all(|b| b.is_ascii_alphabetic()))
}

fn https(link: &str) -> Option<Url> {
    if link.len() > 8192
        || link.contains(['\\', '<', '>', '"'])
        || link.contains(char::is_whitespace)
        || link.contains(char::is_control)
    {
        return None;
    }
    let url = Url::parse(link).ok()?;
    (url.scheme() == "https"
        && url.username().is_empty()
        && url.password().is_none()
        && url.port().is_none()
        && domain(url.domain()?))
    .then_some(url)
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct HttpsUrl(Url);

impl HttpsUrl {
    pub(crate) fn parse(link: &str) -> Option<Self> {
        https(link).map(Self)
    }

    pub(super) fn domain(&self) -> Option<&str> {
        self.0.domain()
    }

    pub(super) fn path(&self) -> &str {
        self.0.path()
    }

    pub(crate) fn as_str(&self) -> &str {
        self.0.as_str()
    }
}

pub(crate) struct Citation {
    pub(crate) title: String,
    pub(crate) url: HttpsUrl,
}

pub(crate) struct Page {
    pub(crate) answer: String,
    pub(crate) sources: Vec<Citation>,
    pub(crate) suggestions: Vec<Citation>,
}

pub(crate) enum Display {
    Pending,
    Found(Page),
    Failed(&'static str),
    Codex(Citation),
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum Failure {
    Unavailable,
    Inconclusive,
}

pub(super) fn codex_source(
    client: &orbe_codex::Client,
    turn: &orbe_core::TurnId,
    requirement: &Requirement,
    reply: &str,
) -> Option<Citation> {
    client.web_results(turn)?.iter().find_map(|link| {
        let url = HttpsUrl::parse(link)?;
        let host = url.domain()?.to_owned();
        let cited = reply
            .split([' ', '\n', '\r', '\t', '(', ')', '<', '>'])
            .any(|token| token == link);
        (cited && requirement.accepts(&host)).then_some(Citation { title: host, url })
    })
}

#[derive(Default)]
pub(super) struct Lookup {
    slot: Cell<Option<oneshot::Sender<Question>>>,
    pub(super) announcement: Cell<Option<String>>,
    pub(super) notice: Cell<Option<&'static str>>,
}

impl Lookup {
    pub(super) fn has_announcement(&self) -> bool {
        let value = self.announcement.take();
        let present = value.is_some();
        self.announcement.set(value);
        present
    }
}

impl Port {
    pub(super) fn lookup(&self, question: Question) -> bool {
        if self.capsule.take_web_dismissed() {
            self.search.announcement.take();
        }
        if self.search.has_announcement() {
            self.set_notice(Some(
                "Une réponse attend encore d’être lue. Aucune autre recherche lancée.",
            ));
            return false;
        }
        // A sender exists only when the worker is free. Never queue another search.
        if self
            .search
            .slot
            .take()
            .is_some_and(|slot| slot.send(question).is_ok())
        {
            self.capsule.show_web(Some(Display::Pending));
            true
        } else {
            self.set_notice(Some(
                "Une recherche est déjà en cours. Aucune autre recherche lancée.",
            ));
            false
        }
    }
}

pub(super) async fn run(port: &Port, provider: impl Search) -> Result<()> {
    let _reset = std::mem::DropGuard::new((), |()| {
        port.search.slot.take();
        port.search.announcement.take();
        port.search.notice.take();
        port.capsule.show_web(None);
    });
    loop {
        let (send, receive) = oneshot::channel();
        port.search.slot.set(Some(send));
        let question = receive.await?;
        let result = timeout(Duration::from_secs(30), provider.lookup(&question))
            .await
            .unwrap_or(Err(Failure::Unavailable));
        let (display, speech) = match result {
            Ok(page) => {
                let speech = page.answer.clone();
                (Display::Found(page), speech)
            }
            Err(Failure::Inconclusive) => (
                Display::Failed("No matching source"),
                "Je n’ai pas pu confirmer cette réponse avec une source pertinente.".into(),
            ),
            Err(Failure::Unavailable) => (
                Display::Failed("Search unavailable"),
                "La recherche en ligne est indisponible. Je n’ai pas pu vérifier.".into(),
            ),
        };
        writeln!(
            io::stderr(),
            "Web lookup finished. Cited answer: {}",
            matches!(display, Display::Found(_))
        )?;
        port.capsule.show_web(Some(display));
        port.search.announcement.set(Some(speech));
        port.capsule.wake_reading();
    }
}
