//! Run several agents in the background and follow them from one place.
//!
//! Codex works on a private App Server. Claude and Gemini work in visible Orca sessions.
//! Short questions can go to `claude -p`, either to read the project or to search the web.

#![forbid(unsafe_code)]

mod codex;
mod link;
mod projects;
mod quick;
mod session;

use std::collections::BTreeMap;
use std::env;
use std::fmt;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use orbe_core::ThreadId;
use orbe_core::delegation::ChatId;
use orbe_core::storage::RequestId;
use tokio::sync::Notify;
use tokio::task::{self, JoinSet};
use tokio::time::timeout;

use codex::Codex;
use link::{Handle, Link, Order, link};
pub use orbe_codex::{Approval, Decision};
pub use orbe_orca::Seen;
pub use projects::Project;
use projects::Projects;

const MAX_RUNNING: usize = 8;
const KEPT: usize = 50;
const LIST_LIMIT: Duration = Duration::from_secs(2);

/// Why a request was not accepted or did not succeed.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// The program is missing or cannot run.
    #[error("cannot start the agent: {0}")]
    Start(#[source] io::Error),
    /// The connection to the process failed.
    #[error("lost contact with the agent: {0}")]
    Io(#[from] io::Error),
    /// The Codex App Server failed.
    #[error(transparent)]
    Codex(#[from] orbe_codex::Error),
    /// Orca failed or could not confirm the result.
    #[error(transparent)]
    Orca(#[from] orbe_orca::Error),
    /// The agent explained its own failure.
    #[error("{0}")]
    Agent(String),
    /// The process ended before announcing a result.
    #[error("the agent stopped without a result")]
    Unfinished,
    /// The agent finished without any text.
    #[error("the agent finished without an answer")]
    Empty,
    /// One output line exceeded the limit.
    #[error("the agent sent an oversized line")]
    Overflow,
    /// Neither Orca nor this session has a project by this name.
    #[error("no project named {0} is open in Orca")]
    NoProject(String),
    /// The name fits several projects.
    #[error("several projects match: {0}")]
    Ambiguous(String),
    /// Every slot is taken.
    #[error("{MAX_RUNNING} tasks are already running")]
    Full,
    /// No task has this number.
    #[error("there is no task {0}")]
    Unknown(u32),
    /// The task has already ended.
    #[error("task {0} is not running")]
    Idle(u32),
    /// The task has no conversation, lost it, or was a one-off question.
    #[error("task {0} has no conversation to continue")]
    Closed(u32),
}

/// Who does the work.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Worker {
    /// Codex on the private App Server. Writes need the user's approval.
    Codex,
    /// Claude Code in an Orca session, with the user's own Orca permissions.
    Claude,
    /// Gemini through Antigravity in an Orca session.
    Gemini,
    /// A short read-only question to `claude -p`.
    Quick,
    /// A web search by `claude -p`, without access to any file.
    Web,
}

impl Worker {
    /// Name to show and to say.
    #[must_use]
    pub fn title(self) -> &'static str {
        match self {
            Self::Codex => "Codex",
            Self::Claude | Self::Quick | Self::Web => "Claude",
            Self::Gemini => "Gemini",
        }
    }
}

/// Where a task stands.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum State {
    /// The agent is working.
    Running,
    /// The agent's answer.
    Done(String),
    /// Why there is no answer.
    Failed(String),
    /// Stopped on request.
    Stopped,
}

/// Where a finished task can be continued.
#[derive(Clone, Default)]
struct Conversation {
    thread: Option<ThreadId>,
    chat: Option<ChatId>,
}

/// One conversation with one agent.
pub struct Task {
    /// Agent handling it.
    pub worker: Worker,
    /// Where it works. A web question ignores it.
    pub project: Project,
    /// The latest request as given.
    pub request: String,
    /// Current state.
    pub state: State,
    /// The agent may not have taken one of the corrections. Nothing sends it again.
    pub missed: bool,
    turns: u32,
    conversation: Conversation,
    handle: Handle,
    running: task::Id,
    started: Instant,
    elapsed: Option<Duration>,
}

impl fmt::Debug for Task {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Task")
            .field("worker", &self.worker)
            .finish_non_exhaustive()
    }
}

impl Task {
    /// The latest text from the agent, when it reports any before finishing.
    #[must_use]
    pub fn progress(&self) -> Option<String> {
        self.handle.progress.borrow().clone()
    }

    /// The request waiting for the user, if any.
    #[must_use]
    pub fn approval(&self) -> Option<Approval> {
        self.handle.approval.borrow().clone()
    }

    /// Time spent on the latest request.
    #[must_use]
    pub fn elapsed(&self) -> Duration {
        self.elapsed.unwrap_or_else(|| self.started.elapsed())
    }

    // Fails only once the worker has ended, just before the hub hears about it.
    fn order(&self, id: u32, order: Order) -> Result<(), Error> {
        let sent = self.handle.orders.send(order);
        sent.map_err(|_| Error::Idle(id))
    }
}

/// Something the user may want to know about.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Event {
    /// This task ended.
    Finished(u32),
    /// The approvals waiting for the user changed.
    Review,
}

/// Which local programs to run.
#[derive(Clone, Debug)]
pub struct Programs {
    /// The Codex CLI.
    pub codex: PathBuf,
    /// The Claude Code CLI.
    pub claude: PathBuf,
    /// The Orca CLI.
    pub orca: PathBuf,
}

impl Default for Programs {
    /// Find each program in `PATH`.
    fn default() -> Self {
        Self {
            codex: "codex".into(),
            claude: "claude".into(),
            orca: "orca".into(),
        }
    }
}

struct Agents {
    codex: Codex,
    orca: orbe_orca::Client,
    claude: PathBuf,
}

impl Agents {
    async fn run(
        &self,
        worker: Worker,
        directory: &Path,
        request: &str,
        id: &RequestId,
        conversation: &mut Conversation,
        link: &mut Link,
    ) -> Result<State, Error> {
        let agent = match worker {
            Worker::Codex => {
                return self
                    .codex
                    .run(directory, request, id, &mut conversation.thread, link)
                    .await;
            }
            Worker::Quick => {
                return quick::run(&self.claude, directory, &quick::FILES, request, link).await;
            }
            Worker::Web => {
                // Text from the web must not meet private files.
                let away = env::temp_dir();
                return quick::run(&self.claude, &away, &quick::WEB, request, link).await;
            }
            Worker::Claude => {
                // Orca can add its own settings. This only covers the saved login.
                quick::subscribed(&self.claude, directory).await?;
                "claude"
            }
            Worker::Gemini => "antigravity",
        };
        session::run(
            &self.orca,
            agent,
            directory,
            request,
            &mut conversation.chat,
            link,
        )
        .await
    }
}

struct Ended {
    state: State,
    conversation: Conversation,
    missed: bool,
}

/// Owns every task. Orca sessions stay open after it.
///
/// Prefer [`Self::close`]. After a drop, Codex and quick questions end within seconds.
pub struct Hub {
    agents: Arc<Agents>,
    projects: Projects,
    tasks: BTreeMap<u32, Task>,
    workers: JoinSet<Ended>,
    changed: Arc<Notify>,
}

impl fmt::Debug for Hub {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Hub").finish_non_exhaustive()
    }
}

impl Hub {
    /// Run agents in this directory until another project is chosen. `home` protects
    /// private folders from write grants.
    #[must_use]
    pub fn new(programs: Programs, directory: &Path, home: &Path) -> Self {
        Self {
            agents: Arc::new(Agents {
                codex: Codex::new(programs.codex, directory.to_owned(), home.to_owned()),
                orca: orbe_orca::Client::new(programs.orca, None),
                claude: programs.claude,
            }),
            projects: Projects::new(directory, home),
            tasks: BTreeMap::new(),
            workers: JoinSet::new(),
            changed: Arc::default(),
        }
    }

    /// Stop Codex and quick questions, and let the App Server remove its files.
    ///
    /// # Errors
    ///
    /// Fails if the App Server cannot be cleaned up.
    pub async fn close(mut self) -> Result<(), Error> {
        self.workers.shutdown().await;
        self.agents.codex.stop().await
    }

    /// Read again which projects are open in Orca. The last list stays on failure.
    ///
    /// # Errors
    ///
    /// Fails if Orca is missing, too slow or returns an incomplete list.
    pub async fn refresh(&mut self) -> Result<(), Error> {
        let open = timeout(LIST_LIMIT, self.agents.orca.worktrees())
            .await
            .map_err(|_| orbe_orca::Error::Timeout)??;
        self.projects.update(&open);
        Ok(())
    }

    /// The projects known since the last [`Self::refresh`].
    #[must_use]
    pub fn projects(&self) -> &[Project] {
        self.projects.all()
    }

    /// Where new tasks go unless told otherwise.
    #[must_use]
    pub fn current(&self) -> Project {
        self.projects.current()
    }

    /// Find a project by its spoken name. Asks Orca again before giving up.
    ///
    /// # Errors
    ///
    /// Refuses unknown and ambiguous names. Reports why Orca could not be asked.
    pub async fn find(&mut self, name: &str) -> Result<Project, Error> {
        match self.projects.find(name) {
            Err(Error::NoProject(_)) => {
                self.refresh().await?;
                self.projects.find(name)
            }
            found => found,
        }
    }

    /// Send the next tasks to this project. Running tasks stay where they are.
    pub fn choose(&mut self, project: &Project) {
        self.projects.choose(project);
    }

    /// Start a task in the current project, as [`Self::start_in`] does.
    ///
    /// # Errors
    ///
    /// Refuses new work while every slot is taken.
    pub fn start(&mut self, worker: Worker, request: &str) -> Result<u32, Error> {
        self.start_in(self.current(), worker, request)
    }

    /// Start a task and return its number at once. Later failures appear in the task.
    /// Only the latest finished tasks are kept.
    ///
    /// # Errors
    ///
    /// Refuses new work while every slot is taken.
    pub fn start_in(
        &mut self,
        project: Project,
        worker: Worker,
        request: &str,
    ) -> Result<u32, Error> {
        let id = self.tasks.last_key_value().map_or(1, |(id, _)| id + 1);
        let (handle, running) =
            self.spawn(worker, &project, id, 1, request, Conversation::default())?;
        self.tasks.insert(
            id,
            Task {
                worker,
                project,
                request: request.to_owned(),
                state: State::Running,
                missed: false,
                turns: 1,
                conversation: Conversation::default(),
                handle,
                running,
                started: Instant::now(),
                elapsed: None,
            },
        );
        while self.tasks.len() > KEPT {
            let ended = self.tasks.iter().find(|(_, task)| task.elapsed.is_some());
            let Some((&oldest, _)) = ended else { break };
            self.tasks.remove(&oldest);
        }
        Ok(id)
    }

    /// Redirect a running task, or continue the conversation of a finished one.
    ///
    /// # Errors
    ///
    /// Refuses unknown tasks, quick questions and conversations that never opened.
    pub fn tell(&mut self, id: u32, text: &str) -> Result<(), Error> {
        let task = self.tasks.get(&id).ok_or(Error::Unknown(id))?;
        if matches!(task.worker, Worker::Quick | Worker::Web) {
            return Err(Error::Closed(id));
        }
        if task.state == State::Running {
            return task.order(id, Order::Steer(text.to_owned()));
        }
        let conversation = task.conversation.clone();
        if conversation.thread.is_none() && conversation.chat.is_none() {
            return Err(Error::Closed(id));
        }
        let (worker, project, turns) = (task.worker, task.project.clone(), task.turns + 1);
        let (handle, running) = self.spawn(worker, &project, id, turns, text, conversation)?;
        let task = self.tasks.get_mut(&id).ok_or(Error::Unknown(id))?;
        text.clone_into(&mut task.request);
        task.state = State::Running;
        task.missed = false;
        task.turns = turns;
        task.handle = handle;
        task.running = running;
        task.started = Instant::now();
        task.elapsed = None;
        Ok(())
    }

    fn spawn(
        &mut self,
        worker: Worker,
        project: &Project,
        id: u32,
        turn: u32,
        request: &str,
        mut conversation: Conversation,
    ) -> Result<(Handle, task::Id), Error> {
        if self.workers.len() >= MAX_RUNNING {
            return Err(Error::Full);
        }
        let (mut link, handle) = link(Arc::clone(&self.changed));
        let agents = Arc::clone(&self.agents);
        let directory = project.path.clone();
        let request = request.to_owned();
        let receipt = RequestId::new(format!("orbe-task-{id}-{turn}"))
            .map_err(orbe_codex::Error::Conversation)?;
        let running = self.workers.spawn(async move {
            let result = agents
                .run(
                    worker,
                    &directory,
                    &request,
                    &receipt,
                    &mut conversation,
                    &mut link,
                )
                .await;
            let state = result.unwrap_or_else(|error| State::Failed(error.to_string()));
            Ended {
                state,
                conversation,
                missed: link.close(),
            }
        });
        Ok((handle, running.id()))
    }

    /// Whether an agent is still working.
    #[must_use]
    pub fn busy(&self) -> bool {
        !self.workers.is_empty()
    }

    /// Wait for the next event, in order. Safe to cancel.
    pub async fn next(&mut self) -> Event {
        loop {
            let (running, ended) = tokio::select! {
                Some(ended) = self.workers.join_next_with_id() => match ended {
                    Ok(ended) => ended,
                    Err(error) => (error.id(), Ended {
                        state: State::Failed("internal error".into()),
                        conversation: Conversation::default(),
                        missed: false,
                    }),
                },
                () = self.changed.notified() => return Event::Review,
            };
            let task = self
                .tasks
                .iter_mut()
                .find(|(_, task)| task.running == running);
            let Some((&id, task)) = task else { continue };
            task.elapsed = Some(task.started.elapsed());
            task.conversation = ended.conversation;
            task.missed = ended.missed;
            task.state = ended.state;
            return Event::Finished(id);
        }
    }

    /// Ask a running task to stop. [`Self::next`] reports it once stopped.
    ///
    /// # Errors
    ///
    /// Refuses unknown and finished tasks.
    pub fn stop(&self, id: u32) -> Result<(), Error> {
        let task = self.tasks.get(&id).ok_or(Error::Unknown(id))?;
        if task.state != State::Running {
            return Err(Error::Idle(id));
        }
        task.order(id, Order::Stop)
    }

    /// The oldest task waiting for the user's approval.
    #[must_use]
    pub fn pending(&self) -> Option<(u32, Approval)> {
        self.tasks()
            .find_map(|(id, task)| Some((id, task.approval()?)))
    }

    /// Answer the approval shown to the user. Returns false if it is gone.
    #[must_use]
    pub fn decide(&self, approval: &str, decision: Decision) -> bool {
        self.tasks().any(|(id, task)| {
            task.approval().is_some_and(|shown| shown.id == approval)
                && task
                    .order(id, Order::Decide(approval.to_owned(), decision))
                    .is_ok()
        })
    }

    /// Look up one task.
    #[must_use]
    pub fn task(&self, id: u32) -> Option<&Task> {
        self.tasks.get(&id)
    }

    /// Every task of this session, oldest first.
    pub fn tasks(&self) -> impl DoubleEndedIterator<Item = (u32, &Task)> {
        self.tasks.iter().map(|(id, task)| (*id, task))
    }

    /// The agents already open in Orca, whoever started them.
    ///
    /// # Errors
    ///
    /// Fails if Orca is missing, too slow or returns an incomplete list.
    pub async fn seen(&self) -> Result<Vec<Seen>, Error> {
        Ok(self.agents.orca.agents().await?)
    }
}

#[cfg(test)]
mod tests;
