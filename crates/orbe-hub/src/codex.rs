//! Codex tasks on one private App Server. Each task keeps its own thread.

use std::path::{Path, PathBuf};
use std::time::Duration;

use orbe_codex::{Client, Error as CodexError, Event, Server, Status};
use orbe_core::storage::RequestId;
use orbe_core::{ConversationError, Runtime, ThreadId, TurnId};
use tokio::sync::{Mutex, oneshot};
use tokio::task::JoinSet;
use tokio::time::{Instant, sleep_until};

use crate::link::{Link, Order};
use crate::{Error, State};

const STOP_LIMIT: Duration = Duration::from_secs(10);
const PROGRESS: usize = 4096;

/// Starts the server with the first task and replaces it if it died.
#[derive(Debug)]
pub(crate) struct Codex {
    program: PathBuf,
    directory: PathBuf,
    home: PathBuf,
    server: Mutex<Option<Running>>,
}

// The task cleans up as soon as the server ends, even while no agent uses it.
#[derive(Debug)]
struct Running {
    socket: PathBuf,
    stop: oneshot::Sender<()>,
    ended: JoinSet<Result<(), CodexError>>,
}

impl Running {
    fn new(mut server: Server) -> Self {
        let socket = server.socket().to_owned();
        let (stop, stopped) = oneshot::channel();
        let mut ended = JoinSet::new();
        ended.spawn(async move {
            tokio::select! {
                _ = server.exited() => {}
                _ = stopped => {}
            }
            server.stop().await
        });
        Self {
            socket,
            stop,
            ended,
        }
    }
}

impl Codex {
    pub(crate) fn new(program: PathBuf, directory: PathBuf, home: PathBuf) -> Self {
        Self {
            program,
            directory,
            home,
            server: Mutex::new(None),
        }
    }

    async fn socket(&self) -> Result<PathBuf, Error> {
        let mut slot = self.server.lock().await;
        if let Some(running) = &mut *slot
            && running.ended.try_join_next().is_none()
        {
            return Ok(running.socket.clone());
        }
        *slot = None;
        let server = Server::start(&self.program, None, &self.directory).await?;
        Ok(slot.insert(Running::new(server)).socket.clone())
    }

    pub(crate) async fn stop(&self) -> Result<(), Error> {
        let Some(mut running) = self.server.lock().await.take() else {
            return Ok(());
        };
        drop(running.stop);
        match running.ended.join_next().await {
            Some(Ok(stopped)) => Ok(stopped?),
            _ => Ok(()),
        }
    }

    /// Run one turn. The thread is reported as soon as it can take a follow-up.
    pub(crate) async fn run(
        &self,
        request: &str,
        id: &RequestId,
        thread: &mut Option<ThreadId>,
        link: &mut Link,
    ) -> Result<State, Error> {
        let socket = self.socket().await?;
        turn(
            &socket,
            &self.directory,
            &self.home,
            request,
            id,
            thread,
            link,
        )
        .await
    }
}

async fn turn(
    socket: &Path,
    directory: &Path,
    home: &Path,
    request: &str,
    id: &RequestId,
    thread: &mut Option<ThreadId>,
    link: &mut Link,
) -> Result<State, Error> {
    let (mut client, _) = Client::open_worker(socket, directory, thread.as_ref(), home).await?;
    *thread = Some(client.conversation().thread_id().clone());
    let mut request = request.to_owned();
    if !link.revise(&mut request) {
        return Ok(State::Stopped);
    }
    let turn = client.start_turn(&request, id).await?;
    let status = follow(&mut client, &turn, link).await?;
    link.report.review(None);
    Ok(match status {
        Status::Interrupted => State::Stopped,
        Status::Completed => {
            let reply = client.result(&turn).await?.and_then(|turn| turn.reply);
            State::Done(
                reply
                    .filter(|text| !text.trim().is_empty())
                    .ok_or(Error::Empty)?,
            )
        }
        Status::Failed | Status::InProgress => {
            return Err(Error::Agent("Codex did not complete the request".into()));
        }
    })
}

async fn follow(client: &mut Client, turn: &TurnId, link: &mut Link) -> Result<Status, Error> {
    let mut text = String::new();
    let mut deadline = None;
    loop {
        tokio::select! {
            event = client.next_event() => match event? {
                Event::Text(part) => {
                    text.push_str(&part);
                    let excess = text.len().saturating_sub(PROGRESS);
                    text.drain(..text.ceil_char_boundary(excess));
                    if let Some(line) = text.lines().rev().find(|line| !line.trim().is_empty()) {
                        link.report.progress(line.to_owned());
                    }
                }
                Event::ApprovalPending | Event::ApprovalResolved => {}
                Event::UnsupportedTool(id) => {
                    delivered(client.reject_tool(&id).await)?;
                }
                Event::Finished(_, status) => return Ok(status),
            },
            Some(order) = link.orders.recv() => match order {
                Order::Decide(id, decision) => {
                    delivered(client.decide(&id, decision).await)?;
                }
                Order::Steer(text) => link.missed |= !delivered(client.steer(turn, &text).await)?,
                Order::Stop => {
                    delivered(client.interrupt(turn).await)?;
                    deadline.get_or_insert_with(|| Instant::now() + STOP_LIMIT);
                }
            },
            () = sleep_until(deadline.unwrap_or_else(Instant::now)), if deadline.is_some() => {
                return Err(Error::Agent("Codex did not confirm that it stopped".into()));
            }
        }
        link.report.review(client.current_approval());
    }
}

// The turn can move on between a click and its order. The next event says how.
fn delivered(result: Result<(), CodexError>) -> Result<bool, Error> {
    match result {
        Ok(()) => Ok(true),
        Err(
            CodexError::StaleApproval
            | CodexError::UnsupportedDecision
            | CodexError::EmptyDirection
            | CodexError::Rejected(..)
            | CodexError::Conversation(ConversationError::StaleTurn),
        ) => Ok(false),
        Err(error) => Err(error.into()),
    }
}

#[cfg(test)]
mod tests;
