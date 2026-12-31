//! A visible agent session in Orca. It belongs to the user and outlives Orbe.

use std::path::Path;
use std::time::Duration;

use orbe_codex::SPOKEN;
use orbe_core::delegation::{ChatId, ReceiptId};
use orbe_orca::{Client, Turn};
use tokio::time::{sleep, timeout};

use crate::link::{Link, Order};
use crate::{Error, State};

const WAIT: Duration = Duration::from_secs(60);
const RETRY: Duration = Duration::from_secs(2);
const RETRIES: u32 = 5;
const STOP_LIMIT: Duration = Duration::from_secs(20);
const UNSTOPPED: &str = "the agent did not confirm that it stopped, check it in Orca";
const MIXED: &str = "the answer may belong to another message, read it in Orca";
const STOP: &str = "The user cancelled every earlier request in this chat. Do not continue or restart \
    any of them. Do nothing else and answer only: OK";

/// Send one request and follow its turn. The chat is reported as soon as it exists
/// and forgotten once Orca replaces its conversation.
pub(crate) async fn run(
    client: &Client,
    agent: &str,
    directory: &Path,
    request: &str,
    slot: &mut Option<ChatId>,
    link: &mut Link,
) -> Result<State, Error> {
    let chat = match slot {
        Some(chat) => chat.clone(),
        None => slot.insert(client.launch(agent, directory).await?).clone(),
    };
    let mut sent = request.to_owned();
    if !link.revise(&mut sent) {
        return Ok(State::Stopped);
    }
    // This ending also tells Orbe's messages from the same words typed in Orca.
    sent.push_str(SPOKEN);
    let mut receipt = client.send(&chat, &sent).await?;
    let mut corrected = false;
    let ((turn, steady), stopping) = loop {
        tokio::select! {
            turn = end(client, &chat, &receipt) => break (turn?, false),
            Some(order) = link.orders.recv() => match order {
                Order::Stop => break ((stop(client, &chat, STOP_LIMIT).await?, true), true),
                Order::Steer(text) => {
                    // The earlier turn can end before the one that takes this message.
                    sent = text + SPOKEN;
                    receipt = client.steer(&chat, &sent).await?;
                    corrected = true;
                }
                // Orca shows this agent's own permission requests.
                Order::Decide(..) => {}
            }
        }
    };
    let failed = |reason: &str| Err(Error::Agent(reason.into()));
    match turn {
        Turn::Replied { .. } | Turn::Interrupted if stopping => Ok(State::Stopped),
        // Orbe's own corrections also make Orca report a shared turn.
        Turn::Replied { shared: true } if !corrected => failed(MIXED),
        // After an outage, a later turn can already fill the page.
        Turn::Replied { shared } => match client.reply(&chat, &sent, !shared && steady).await? {
            Some(reply) => Ok(State::Done(reply)),
            None => failed(MIXED),
        },
        Turn::Interrupted => Ok(State::Stopped),
        Turn::Fenced => {
            *slot = None;
            failed("the conversation was replaced in Orca, start a new task")
        }
        _ if stopping => failed(UNSTOPPED),
        Turn::Refused => failed("the agent refused the message in Orca"),
        Turn::Failed | Turn::Running => failed("the agent's turn failed in Orca"),
    }
}

// Orca cannot force a chat to stop. The agent reads the message and may ignore it.
async fn stop(client: &Client, chat: &ChatId, limit: Duration) -> Result<Turn, Error> {
    let stopped = async {
        let receipt = client.steer(chat, STOP).await?;
        Ok(end(client, chat, &receipt).await?.0)
    };
    timeout(limit, stopped)
        .await
        .unwrap_or_else(|_| Err(Error::Agent(UNSTOPPED.into())))
}

// Orca can restart while the agent works. Reading again never sends anything.
// Also says whether the turn was followed right up to its end.
async fn end(client: &Client, chat: &ChatId, receipt: &ReceiptId) -> Result<(Turn, bool), Error> {
    let mut failures = 0;
    loop {
        match client.wait(chat, receipt, WAIT).await {
            Ok(Turn::Running) => failures = 0,
            Ok(turn) => return Ok((turn, failures == 0)),
            Err(_) if failures < RETRIES => {
                failures += 1;
                sleep(RETRY * failures).await;
            }
            Err(error) => return Err(error.into()),
        }
    }
}

#[cfg(test)]
mod tests;
