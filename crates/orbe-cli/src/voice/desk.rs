//! One owner for the background agents. A cut press or a lost device never stops them.

use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::io::{self, Write};

use orbe_hub::{Approval, Decision, Event, Hub, Project, Seen, State, Task, Worker};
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
    Refresh,
    Decide(String, Decision),
}

const ANSWER_LIMIT: usize = 16_000;
// About one minute of speech.
const ANNOUNCED: usize = 800;
const LISTED: usize = 8;
const BRIEF: usize = 200;
const SEEN: usize = 20;
const PROJECTS: usize = 50;

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum Tool {
    /// Agent, request and project, or the current one.
    Start(Worker, String, Option<String>),
    Choose(String),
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
        let project = || {
            let name = arguments["project"].as_str().map(str::trim);
            name.filter(|name| !name.is_empty()).map(str::to_owned)
        };
        match name {
            "start_task" => {
                let worker = match arguments["agent"].as_str() {
                    Some("codex") => Worker::Codex,
                    Some("claude") => Worker::Claude,
                    Some("gemini") => Worker::Gemini,
                    Some("claude_quick") => Worker::Quick,
                    Some("web") => Worker::Web,
                    _ => {
                        return Err(
                            "agent must be codex, claude, gemini, claude_quick or web".into()
                        );
                    }
                };
                Ok(Self::Start(worker, request()?, project()))
            }
            "choose_project" => project()
                .map(Self::Choose)
                .ok_or("project is missing".into()),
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
        matches!(self, Self::Start(..) | Self::Tell(..) | Self::Choose(_))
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
    projects: RefCell<Vec<Value>>,
    tasks: RefCell<Vec<Value>>,
    announced: Cell<Option<u32>>,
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
            projects: RefCell::default(),
            tasks: RefCell::default(),
            announced: Cell::default(),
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

    /// The projects and recent tasks. Each press opens a new conversation that knows
    /// nothing about them.
    pub(super) fn known(&self) -> Value {
        let mut tasks = self.tasks.borrow().clone();
        for task in &mut tasks {
            if self.announced.get().is_some_and(|id| task["task"] == id) {
                task["last_announced"] = true.into();
            }
        }
        json!({"projects": *self.projects.borrow(), "tasks": tasks})
    }

    /// Look for projects opened since the last press, without making this one wait.
    pub(super) fn refresh(&self) {
        let _ = self.orders.try_send(Order::Refresh);
    }

    /// The next thing to say. It stays pending until [`Self::heard`].
    pub(super) fn news(&self) -> Option<News> {
        self.news.borrow().front().cloned()
    }

    pub(super) fn heard(&self, heard: &News) {
        if !heard.review {
            self.announced.set(Some(heard.task));
        }
        self.news.borrow_mut().retain(|news| news.id != heard.id);
    }

    /// The voice received the end of this task from a tool.
    pub(super) fn told(&self, task: u32) {
        self.announced.set(Some(task));
        self.news.borrow_mut().retain(|news| news.task != task);
    }

    /// Run the agents until the voice side goes away.
    pub(crate) async fn serve(
        &self,
        hub: &mut Hub,
        mut orders: Receiver<Order>,
        capsule: &capsule::State,
    ) -> Result<()> {
        // Without Orca, the current project still works.
        let _ = hub.refresh().await;
        self.record(hub, capsule)?;
        loop {
            tokio::select! {
                // Record what already ended before answering a question about it.
                biased;
                event = hub.next() => {
                    if let Event::Finished(id) = event
                        && let Some(task) = hub.task(id)
                    {
                        self.report(hub, id, task)?;
                    }
                }
                order = orders.recv() => match order {
                    None => return Ok(()),
                    // The press that asked for this is already gone.
                    Some(Order::Tool(_, reply)) if reply.is_closed() => {}
                    Some(Order::Tool(tool, reply)) => {
                        let _ = reply.send(self.run(hub, tool).await?);
                    }
                    Some(Order::Refresh) => {
                        let _ = hub.refresh().await;
                    }
                    Some(Order::Decide(id, decision)) => {
                        if !hub.decide(&id, decision) {
                            writeln!(io::stderr(), "This request is no longer pending.")?;
                        }
                    }
                }
            }
            self.record(hub, capsule)?;
        }
    }

    // What the next press, the capsule and the user should know now.
    fn record(&self, hub: &Hub, capsule: &capsule::State) -> Result<()> {
        let current = hub.current();
        let projects = hub.projects().iter().take(PROJECTS);
        self.projects.replace(
            projects
                .map(|project| listed(project, project.path == current.path))
                .collect(),
        );
        self.tasks.replace(
            latest(hub)
                .into_iter()
                .map(|(id, task)| brief(id, task, BRIEF))
                .collect(),
        );
        capsule.show_project(&current.name);
        let pending = hub.pending();
        let place = pending.as_ref().and_then(|(id, _)| hub.task(*id));
        capsule.show_approval(
            &place.map_or(&current, |task| &task.project).path,
            pending.as_ref().map(|(_, request)| request),
        );
        self.request(hub, pending.as_ref())?;
        capsule.show_tasks(
            hub.tasks()
                .filter(|(_, task)| task.state == State::Running)
                .count(),
        );
        Ok(())
    }

    // Say once that a task waits for a decision. Only the capsule or terminal can answer.
    fn request(&self, hub: &Hub, pending: Option<&(u32, Approval)>) -> Result<()> {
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
                format!(
                    "Codex demande ton accord pour la tâche {task}{}. Regarde la capsule.",
                    hub.task(*task)
                        .map_or_else(String::new, |task| elsewhere(hub, task))
                ),
            );
        }
        Ok(())
    }

    fn report(&self, hub: &Hub, id: u32, task: &Task) -> Result<()> {
        let agent = task.worker.title();
        let place = elsewhere(hub, task);
        let (text, mut spoken) = match &task.state {
            State::Done(answer) => (
                answer.as_str(),
                Some(match excerpt(answer, ANNOUNCED) {
                    Some(line) => format!("{agent} a terminé la tâche {id}{place}. {line}"),
                    None => format!("{agent} a terminé la tâche {id}{place}."),
                }),
            ),
            State::Failed(reason) => (
                reason.as_str(),
                Some(format!("La tâche {id} de {agent}{place} n'a pas abouti.")),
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
            Tool::Start(worker, request, project) => {
                let project = match project {
                    Some(name) if worker != Worker::Web => hub.find(&name).await,
                    _ => Ok(hub.current()),
                };
                let started = project.and_then(|project| {
                    let id = hub.start_in(project.clone(), worker, &request)?;
                    Ok((id, project))
                });
                match started {
                    Ok((id, project)) => {
                        let place = match worker {
                            Worker::Web => "on the web".into(),
                            _ => format!("in {}", project.name),
                        };
                        writeln!(
                            io::stderr(),
                            "[{id}] {} started {place}: {request:?}",
                            worker.title()
                        )?;
                        Ok(hub
                            .task(id)
                            .map_or(Value::Null, |task| brief(id, task, BRIEF)))
                    }
                    Err(error) => Err(error.to_string()),
                }
            }
            Tool::Choose(name) => match hub.find(&name).await {
                Ok(project) => {
                    hub.choose(&project);
                    writeln!(
                        io::stderr(),
                        "Current project {} · {}",
                        project.name,
                        project.path.to_string_lossy().escape_debug()
                    )?;
                    Ok(listed(&project, true))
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
                let tasks: Vec<_> = latest(hub)
                    .into_iter()
                    .map(|(id, task)| describe(id, task))
                    .collect();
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
                    value["text"] = text.map(|text| clip(&text, ANSWER_LIMIT)).into();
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
            value["last_message"] = seen
                .message
                .as_deref()
                .map(|text| clip(text, ANSWER_LIMIT))
                .into();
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

fn clip(text: &str, limit: usize) -> String {
    text.chars().take(limit).collect()
}

fn latest(hub: &Hub) -> Vec<(u32, &Task)> {
    let mut tasks: Vec<_> = hub.tasks().rev().take(LISTED).collect();
    tasks.reverse();
    tasks
}

fn listed(project: &Project, current: bool) -> Value {
    let mut value = json!({"name": project.name});
    if let Some(title) = &project.title {
        value["title"] = clip(title, BRIEF).into();
    }
    if current {
        value["current"] = true.into();
    }
    value
}

// Name the project of a task only when it is not the one in use.
fn elsewhere(hub: &Hub, task: &Task) -> String {
    if task.worker == Worker::Web || task.project.path == hub.current().path {
        return String::new();
    }
    format!(" sur {}", task.project.name)
}

fn brief(id: u32, task: &Task, limit: usize) -> Value {
    let state = match (&task.state, task.approval()) {
        (State::Running, Some(_)) => "waiting for the user's decision in the capsule",
        (State::Running, None) => "running",
        (State::Done(_), _) => "done",
        (State::Failed(_), _) => "failed",
        (State::Stopped, _) => "stopped",
    };
    let mut value = json!({
        "task": id, "agent": task.worker.title(), "request": clip(&task.request, limit),
        "state": state
    });
    if task.worker != Worker::Web {
        value["project"] = task.project.name.as_str().into();
    }
    value
}

fn describe(id: u32, task: &Task) -> Value {
    let mut value = brief(id, task, usize::MAX);
    value["seconds"] = task.elapsed().as_secs().into();
    if task.missed {
        value["note"] = "the agent may have missed one of the user's messages".into();
    }
    value
}

#[cfg(test)]
mod tests;
