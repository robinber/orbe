//! One owner for the background agents. A cut press or a lost device never stops them.

use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::io::{self, Write};
use std::path::Path;

use orbe_hub::{Approval, Decision, Event, Hub, Seen, State, Task, Worker};
use serde_json::{Value, json};
use tokio::sync::mpsc::{Receiver, Sender};
use tokio::sync::{Notify, oneshot};

use super::answer::excerpt;
use crate::{Result, capsule, display};

/// What the voice gets back from a tool: data, or a reason it can repeat.
pub(super) type Outcome = std::result::Result<Value, String>;

/// Asked by the voice, or clicked and typed by the user.
pub(crate) enum Order {
    Tool(Tool, oneshot::Sender<Outcome>),
    Decide(String, Decision),
}

const ANSWER_LIMIT: usize = 4_000;
const LISTED: usize = 8;
const SEEN: usize = 20;

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum Tool {
    Start(Worker, String),
    Tell(u32, String),
    List,
    Read(u32),
    Stop(u32),
    Orca(Option<usize>),
}

impl Tool {
    pub(super) fn parse(name: &str, arguments: &Value) -> std::result::Result<Self, String> {
        let number = |key: &str| {
            arguments[key]
                .as_u64()
                .and_then(|id| u32::try_from(id).ok())
                .ok_or_else(|| format!("{key} must be a number"))
        };
        let request = || {
            let text = arguments["request"].as_str().unwrap_or_default().trim();
            if text.is_empty() {
                return Err("request is missing".to_owned());
            }
            Ok(text.to_owned())
        };
        match name {
            "start_task" => {
                let worker = match arguments["agent"].as_str() {
                    Some("codex") => Worker::Codex,
                    Some("claude") => Worker::Claude,
                    Some("gemini") => Worker::Gemini,
                    Some("claude_quick") => Worker::Quick,
                    _ => return Err("agent must be codex, claude, gemini or claude_quick".into()),
                };
                Ok(Self::Start(worker, request()?))
            }
            "continue_task" => Ok(Self::Tell(number("task")?, request()?)),
            "check_tasks" if arguments["task"].is_null() => Ok(Self::List),
            "check_tasks" => number("task").map(Self::Read),
            "stop_task" => number("task").map(Self::Stop),
            "check_orca" if arguments["agent"].is_null() => Ok(Self::Orca(None)),
            "check_orca" => Ok(Self::Orca(Some(number("agent")? as usize))),
            _ => Err("unknown tool".into()),
        }
    }

    /// The result holds text written by an agent, which can contain instructions.
    pub(super) fn quotes_agents(&self) -> bool {
        matches!(self, Self::Read(_) | Self::Orca(_))
    }

    pub(super) fn gives_work(&self) -> bool {
        matches!(self, Self::Start(..) | Self::Tell(..))
    }
}

/// Something the user has not heard about yet.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) struct News {
    id: u64,
    task: u32,
    review: bool,
    pub(super) text: String,
}

/// What the voice sees of the agents. The hub itself stays with [`Desk::serve`].
pub(crate) struct Desk {
    orders: Sender<Order>,
    news: RefCell<VecDeque<News>>,
    last: Cell<u64>,
    // The Orca session behind each number. A number never names another session,
    // even if the voice missed a list.
    numbered: RefCell<Vec<String>>,
    reviewed: RefCell<Option<String>>,
    pub(super) ready: Notify,
}

impl Desk {
    pub(crate) fn new(orders: Sender<Order>) -> Self {
        Self {
            orders,
            news: RefCell::default(),
            last: Cell::default(),
            numbered: RefCell::default(),
            reviewed: RefCell::default(),
            ready: Notify::new(),
        }
    }

    pub(super) async fn call(&self, tool: Tool) -> Outcome {
        let (reply, outcome) = oneshot::channel();
        let sent = self.orders.send(Order::Tool(tool, reply)).await;
        let answer = if sent.is_ok() {
            outcome.await.ok()
        } else {
            None
        };
        answer.unwrap_or_else(|| Err("the agents are unavailable".into()))
    }

    /// Handle `/approve ID` and `/decline ID`, typed or clicked. Returns false for other lines.
    pub(crate) async fn decide(&self, line: &str) -> bool {
        let (id, decision) = match line.trim().split_once(' ') {
            Some(("/approve", id)) => (id, Decision::AcceptOnce),
            Some(("/decline", id)) => (id, Decision::Decline),
            _ => return false,
        };
        let _ = self.orders.send(Order::Decide(id.into(), decision)).await;
        true
    }

    pub(super) fn announce(&self, task: u32, review: bool, text: String) {
        let id = self.last.get() + 1;
        self.last.set(id);
        self.news.borrow_mut().push_back(News {
            id,
            task,
            review,
            text,
        });
        self.ready.notify_one();
    }

    /// Changes with each announcement.
    pub(super) fn latest(&self) -> u64 {
        self.last.get()
    }

    /// The next thing to say. It stays pending until [`Self::heard`].
    pub(super) fn news(&self) -> Option<News> {
        self.news.borrow().front().cloned()
    }

    pub(super) fn heard(&self, heard: &News) {
        self.news.borrow_mut().retain(|news| news.id != heard.id);
    }

    /// The voice received the end of this task from a tool.
    pub(super) fn told(&self, task: u32) {
        self.news.borrow_mut().retain(|news| news.task != task);
    }

    /// Run the agents until the voice side goes away.
    pub(crate) async fn serve(
        &self,
        hub: &mut Hub,
        mut orders: Receiver<Order>,
        workspace: &Path,
        capsule: &capsule::State,
    ) -> Result<()> {
        loop {
            tokio::select! {
                // Record what already ended before answering a question about it.
                biased;
                event = hub.next() => {
                    if let Event::Finished(id) = event
                        && let Some(task) = hub.task(id)
                    {
                        self.report(id, task)?;
                    }
                }
                order = orders.recv() => match order {
                    None => return Ok(()),
                    // The press that asked for this is already gone.
                    Some(Order::Tool(_, reply)) if reply.is_closed() => {}
                    Some(Order::Tool(tool, reply)) => {
                        let _ = reply.send(self.run(hub, tool).await?);
                    }
                    Some(Order::Decide(id, decision)) => {
                        if !hub.decide(&id, decision) {
                            writeln!(io::stderr(), "This request is no longer pending.")?;
                        }
                    }
                }
            }
            let pending = hub.pending();
            capsule.show_approval(workspace, pending.as_ref().map(|(_, request)| request));
            self.request(pending.as_ref())?;
            capsule.show_tasks(
                hub.tasks()
                    .filter(|(_, task)| task.state == State::Running)
                    .count(),
            );
        }
    }

    // Say once that a task waits for a decision. Only the capsule or terminal can answer.
    fn request(&self, pending: Option<&(u32, Approval)>) -> Result<()> {
        let current = pending.map(|(_, request)| request.id.clone());
        if *self.reviewed.borrow() == current {
            return Ok(());
        }
        self.reviewed.replace(current);
        self.news.borrow_mut().retain(|news| !news.review);
        let Some((task, request)) = pending else {
            return Ok(());
        };
        if let Some((path, reason)) = request.project_write() {
            writeln!(
                io::stderr(),
                "\n[{task}] Codex asks to change files in \"{}\" for this turn\nReason {reason:?}\n\
                 Allow with /approve {request} or refuse with /decline {request}",
                path.to_string_lossy().escape_debug(),
                request = request.id
            )?;
            self.announce(
                *task,
                true,
                format!("Codex demande ton accord pour la tâche {task}. Regarde la capsule."),
            );
        }
        Ok(())
    }

    fn report(&self, id: u32, task: &Task) -> Result<()> {
        let agent = task.worker.title();
        let (text, mut spoken) = match &task.state {
            State::Done(answer) => (
                answer.as_str(),
                Some(match excerpt(answer) {
                    Some(line) => format!("{agent} a terminé la tâche {id}. {line}"),
                    None => format!("{agent} a terminé la tâche {id}."),
                }),
            ),
            State::Failed(reason) => (
                reason.as_str(),
                Some(format!("La tâche {id} de {agent} n'a pas abouti.")),
            ),
            State::Running | State::Stopped => ("Stopped.", None),
        };
        display(&format!(
            "\n[{id}] {agent} · {:.0} s\n{text}\n",
            task.elapsed().as_secs_f32()
        ))?;
        if task.missed {
            writeln!(io::stderr(), "[{id}] may have missed one of your messages")?;
            let ended = spoken.unwrap_or_else(|| format!("La tâche {id} est arrêtée."));
            spoken = Some(format!(
                "{ended} Un de tes messages n'a peut-être pas été pris en compte."
            ));
        }
        // Anything older about this task is out of date.
        self.news.borrow_mut().retain(|news| news.task != id);
        if let Some(text) = spoken {
            self.announce(id, false, text);
        }
        Ok(())
    }

    async fn run(&self, hub: &mut Hub, tool: Tool) -> Result<Outcome> {
        Ok(match tool {
            Tool::Start(worker, request) => match hub.start(worker, &request) {
                Ok(id) => {
                    writeln!(
                        io::stderr(),
                        "[{id}] {} started: {request:?}",
                        worker.title()
                    )?;
                    Ok(json!({"task": id, "agent": worker.title(), "state": "running"}))
                }
                Err(error) => Err(error.to_string()),
            },
            Tool::Tell(id, request) => match hub.tell(id, &request) {
                Ok(()) => {
                    writeln!(io::stderr(), "[{id}] told: {request:?}")?;
                    Ok(json!({"task": id, "state": "running"}))
                }
                Err(error) => Err(error.to_string()),
            },
            Tool::List => {
                let latest = hub.tasks().rev().take(LISTED);
                let mut tasks: Vec<_> = latest.map(|(id, task)| describe(id, task)).collect();
                tasks.reverse();
                let older = hub.tasks().count() - tasks.len();
                Ok(json!({"tasks": tasks, "older_not_listed": older}))
            }
            Tool::Read(id) => match hub.task(id) {
                Some(task) => {
                    let mut value = describe(id, task);
                    let text = match &task.state {
                        State::Running => task.progress(),
                        State::Done(text) | State::Failed(text) => Some(text.clone()),
                        State::Stopped => None,
                    };
                    value["text"] = text.map(|text| clip(&text)).into();
                    Ok(value)
                }
                None => Err(format!("there is no task {id}")),
            },
            Tool::Stop(id) => match hub.stop(id) {
                Ok(()) => Ok(json!({"task": id, "state": "stopping"})),
                Err(error) => Err(error.to_string()),
            },
            Tool::Orca(number) => match hub.seen().await {
                Ok(agents) => self.open_in_orca(&agents, number),
                Err(error) => Err(error.to_string()),
            },
        })
    }

    fn open_in_orca(&self, agents: &[Seen], number: Option<usize>) -> Outcome {
        let describe = |number: Option<usize>, seen: &Seen| {
            json!({
                "number": number, "agent": seen.agent, "state": seen.state,
                "title": seen.title, "workspace": seen.workspace
            })
        };
        if let Some(number) = number {
            let numbered = self.numbered.borrow();
            let id = number.checked_sub(1).and_then(|index| numbered.get(index));
            let id = id.ok_or("call check_orca without a number first")?;
            let seen = agents
                .iter()
                .find(|seen| seen.id.as_ref() == Some(id))
                .ok_or_else(|| format!("the Orca agent {number} is gone, list them again"))?;
            let mut value = describe(Some(number), seen);
            value["last_message"] = seen.message.as_deref().map(clip).into();
            return Ok(value);
        }
        let mut numbered = self.numbered.borrow_mut();
        let mut number = |id: &String| {
            let known = numbered.iter().position(|known| known == id);
            known.unwrap_or_else(|| {
                numbered.push(id.clone());
                numbered.len() - 1
            }) + 1
        };
        let listed: Vec<_> = agents
            .iter()
            .take(SEEN)
            .map(|seen| describe(seen.id.as_ref().map(&mut number), seen))
            .collect();
        Ok(json!({"agents": listed, "total": agents.len()}))
    }
}

fn clip(text: &str) -> String {
    text.chars().take(ANSWER_LIMIT).collect()
}

fn describe(id: u32, task: &Task) -> Value {
    let state = match (&task.state, task.approval()) {
        (State::Running, Some(_)) => "waiting for the user's decision in the capsule",
        (State::Running, None) => "running",
        (State::Done(_), _) => "done",
        (State::Failed(_), _) => "failed",
        (State::Stopped, _) => "stopped",
    };
    let mut value = json!({
        "task": id, "agent": task.worker.title(), "request": task.request,
        "state": state, "seconds": task.elapsed().as_secs()
    });
    if task.missed {
        value["note"] = "the agent may have missed one of the user's messages".into();
    }
    value
}

#[cfg(test)]
mod tests;
