//! Text console for the hub, standing in for the voice.

#![forbid(unsafe_code)]

use std::collections::HashSet;
use std::io::{self, BufRead, Write};
use std::path::PathBuf;
use std::process::ExitCode;

use orbe_hub::{Decision, Error, Event, Hub, Programs, State, Task, Worker};
use tokio::signal::unix::{SignalKind, signal};
use tokio::sync::mpsc::{self, Receiver};

const HELP: &str = "codex, claude, gemini, quick or web TEXT, tell N TEXT, status, show N, stop N, \
    approve ID, decline ID, projects, use PROJECT, orca or quit";

#[derive(Debug, Eq, PartialEq)]
enum Input<'a> {
    Start(Worker, &'a str),
    Tell(u32, &'a str),
    Status,
    Show(u32),
    Stop(u32),
    Decide(&'a str, Decision),
    Projects,
    Use(&'a str),
    Orca,
    Quit,
}

impl<'a> Input<'a> {
    fn parse(line: &'a str) -> Option<Self> {
        let (name, rest) = cut(line);
        Some(match name {
            "status" if rest.is_empty() => Self::Status,
            "projects" if rest.is_empty() => Self::Projects,
            "orca" if rest.is_empty() => Self::Orca,
            "quit" if rest.is_empty() => Self::Quit,
            "show" => Self::Show(rest.parse().ok()?),
            "stop" => Self::Stop(rest.parse().ok()?),
            _ if rest.is_empty() => return None,
            "codex" => Self::Start(Worker::Codex, rest),
            "claude" => Self::Start(Worker::Claude, rest),
            "gemini" => Self::Start(Worker::Gemini, rest),
            "quick" => Self::Start(Worker::Quick, rest),
            "web" => Self::Start(Worker::Web, rest),
            "use" => Self::Use(rest),
            "approve" => Self::Decide(rest, Decision::AcceptOnce),
            "decline" => Self::Decide(rest, Decision::Decline),
            "tell" => {
                let (id, text) = cut(rest);
                Self::Tell(id.parse().ok().filter(|_| !text.is_empty())?, text)
            }
            _ => return None,
        })
    }
}

fn cut(line: &str) -> (&str, &str) {
    let line = line.trim();
    line.split_once(char::is_whitespace)
        .map_or((line, ""), |(word, rest)| (word, rest.trim()))
}

fn plain(text: &str) -> String {
    text.chars()
        .filter(|c| !c.is_control() || matches!(c, '\n' | '\t'))
        .collect()
}

fn summary(text: &str) -> String {
    let line = text
        .lines()
        .find(|line| !line.trim().is_empty())
        .unwrap_or("");
    let mut short: String = line.chars().take(100).collect();
    if short.len() < line.len() {
        short.push('…');
    }
    short
}

fn describe(id: u32, task: &Task) -> String {
    let (state, detail) = match &task.state {
        State::Running => (
            "running",
            task.progress().unwrap_or_else(|| task.request.clone()),
        ),
        State::Done(answer) => ("done", answer.clone()),
        State::Failed(reason) => ("failed", reason.clone()),
        State::Stopped => ("stopped", task.request.clone()),
    };
    let missed = if task.missed {
        " · it may have missed one of your messages"
    } else {
        ""
    };
    format!(
        "[{id}] {} {state} {:.1}s · {}{missed}",
        task.worker.title(),
        task.elapsed().as_secs_f32(),
        summary(&detail)
    )
}

fn say(text: &str) -> io::Result<()> {
    writeln!(io::stdout().lock(), "{}", plain(text))
}

fn lines() -> Receiver<String> {
    let (send, receive) = mpsc::channel(1);
    // A blocked terminal read cannot be cancelled. It ends with the process.
    std::thread::spawn(move || {
        for line in io::stdin().lock().lines() {
            let Ok(line) = line else { break };
            if send.blocking_send(line).is_err() {
                break;
            }
        }
    });
    receive
}

fn show(hub: &Hub, id: u32) -> io::Result<()> {
    match hub.task(id).map(|task| &task.state) {
        Some(State::Done(text) | State::Failed(text)) => say(text),
        Some(_) => say("No answer yet."),
        None => say("Unknown task."),
    }
}

fn status(hub: &Hub) -> io::Result<()> {
    if hub.tasks().next().is_none() {
        return say("No tasks yet.");
    }
    for (id, task) in hub.tasks() {
        say(&describe(id, task))?;
    }
    Ok(())
}

fn review(hub: &Hub) -> io::Result<()> {
    let Some((id, request)) = hub.pending() else {
        return Ok(());
    };
    let Some((path, reason)) = request.project_write() else {
        return Ok(());
    };
    say(&format!(
        "[{id}] asks to change files in {:?} for this turn: {reason}\napprove {request} or decline {request}",
        path.display(),
        request = request.id
    ))
}

async fn orca(hub: &Hub) -> io::Result<()> {
    match hub.seen().await {
        Ok(agents) => {
            for seen in agents {
                say(&format!(
                    "{} {} · {}",
                    seen.agent,
                    seen.state,
                    summary(&seen.title)
                ))?;
            }
            Ok(())
        }
        Err(error) => say(&error.to_string()),
    }
}

async fn projects(hub: &mut Hub) -> io::Result<()> {
    if let Err(error) = hub.refresh().await {
        say(&error.to_string())?;
    }
    let current = hub.current();
    for project in hub.projects() {
        let mark = if project.path == current.path {
            '*'
        } else {
            ' '
        };
        say(&format!(
            "{mark} {} · {}",
            project.name,
            project.path.display()
        ))?;
    }
    Ok(())
}

async fn choose(hub: &mut Hub, name: &str) -> Result<(), Error> {
    let project = hub.find(name).await?;
    hub.choose(&project);
    Ok(())
}

async fn handle(hub: &mut Hub, line: &str) -> io::Result<bool> {
    let done = match Input::parse(line) {
        Some(Input::Start(worker, text)) => match hub.start(worker, text) {
            Ok(id) => {
                say(&format!("[{id}] {} started", worker.title()))?;
                Ok(())
            }
            Err(error) => Err(error),
        },
        Some(Input::Tell(id, text)) => hub.tell(id, text),
        Some(Input::Stop(id)) => hub.stop(id),
        Some(Input::Decide(id, decision)) => {
            if !hub.decide(id, decision) {
                say("This request is no longer pending.")?;
            }
            Ok(())
        }
        Some(Input::Use(name)) => choose(hub, name).await,
        Some(Input::Projects) => return projects(hub).await.map(|()| true),
        Some(Input::Status) => return status(hub).map(|()| true),
        Some(Input::Show(id)) => return show(hub, id).map(|()| true),
        Some(Input::Orca) => return orca(hub).await.map(|()| true),
        Some(Input::Quit) => return Ok(false),
        None => return say(HELP).map(|()| true),
    };
    if let Err(error) = done {
        say(&error.to_string())?;
    }
    Ok(true)
}

fn home() -> io::Result<PathBuf> {
    std::env::home_dir()
        .filter(|home| home.is_absolute())
        .ok_or_else(|| io::Error::other("cannot find your home directory"))
}

fn approvals(hub: &Hub) -> impl Iterator<Item = Option<String>> {
    hub.tasks()
        .filter(|(_, task)| task.state == State::Running)
        .map(|(_, task)| Some(task.approval()?.id))
}

// Every running task waits for an approval that nobody gave. One that was given
// stays pending until Codex takes it.
fn blocked(mut running: impl Iterator<Item = Option<String>>, answered: &HashSet<String>) -> bool {
    running.all(|approval| approval.is_some_and(|id| !answered.contains(&id)))
}

async fn console(hub: &mut Hub) -> io::Result<()> {
    let mut lines = lines();
    let mut open = true;
    let mut answered = HashSet::new();
    let mut terminate = signal(SignalKind::terminate())?;
    let mut hangup = signal(SignalKind::hangup())?;
    say(HELP)?;
    while open || hub.busy() {
        if !open && blocked(approvals(hub), &answered) {
            return say("No one can answer this request. Stopping.");
        }
        tokio::select! {
            result = tokio::signal::ctrl_c() => return result,
            _ = terminate.recv() => return Ok(()),
            _ = hangup.recv() => return Ok(()),
            event = hub.next() => match event {
                Event::Finished(id) => if let Some(task) = hub.task(id) {
                    say(&describe(id, task))?;
                },
                Event::Review => review(hub)?,
            },
            line = lines.recv(), if open => match line {
                Some(line) if line.trim().is_empty() => {}
                Some(line) => {
                    if let Some(Input::Decide(id, _)) = Input::parse(&line) {
                        answered.insert(id.to_owned());
                    }
                    if !handle(hub, &line).await? {
                        return Ok(());
                    }
                }
                None => open = false,
            }
        }
    }
    Ok(())
}

async fn run() -> io::Result<()> {
    let mut hub = Hub::new(Programs::default(), &std::env::current_dir()?, &home()?);
    let ended = console(&mut hub).await;
    ended.and(hub.close().await.map_err(io::Error::other))
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> ExitCode {
    match run().await {
        Err(error) if error.kind() != io::ErrorKind::BrokenPipe => {
            let _ = writeln!(io::stderr(), "orbe-hub: {error}");
            ExitCode::FAILURE
        }
        _ => ExitCode::SUCCESS,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn commands_need_their_argument_and_nothing_else() {
        assert_eq!(
            Input::parse(" codex  find the bug "),
            Some(Input::Start(Worker::Codex, "find the bug"))
        );
        assert_eq!(
            Input::parse("tell 2  also the tests"),
            Some(Input::Tell(2, "also the tests"))
        );
        assert_eq!(Input::parse("stop 2"), Some(Input::Stop(2)));
        assert_eq!(Input::parse("status"), Some(Input::Status));
        for line in [
            "claude",
            "show",
            "stop x",
            "status now",
            "tell 2",
            "approve",
            "other hello",
        ] {
            assert_eq!(Input::parse(line), None, "{line}");
        }
    }

    #[test]
    fn a_closed_console_waits_while_any_task_can_still_move() {
        let answered = HashSet::from(["a".to_owned(), "b".to_owned()]);
        for (running, expected) in [
            (vec![Some("a"), Some("b")], false),
            (vec![Some("c"), Some("b")], false),
            (vec![Some("c"), None], false),
            (vec![Some("c"), Some("d")], true),
        ] {
            let ids = running.iter().map(|id| id.map(str::to_owned));
            assert_eq!(blocked(ids, &answered), expected, "{running:?}");
        }
    }

    #[test]
    fn summaries_are_one_short_printable_line() {
        assert_eq!(summary("\n  \nDone.\nDetails"), "Done.");
        assert_eq!(summary(&"é".repeat(101)).chars().count(), 101);
        assert_eq!(plain("a\u{1b}[2Jb"), "a[2Jb");
    }
}
