//! Interactive client for one Codex conversation.

#![forbid(unsafe_code)]

#[cfg(target_os = "macos")]
mod app;
#[cfg(target_os = "macos")]
mod capsule;
mod controls;
mod input;
mod orca;
mod session;
mod voice;

use std::env;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;

use orbe_codex::{Event, History, Status};
use orbe_core::{Runtime, ThreadId};
use session::Local;
use tokio::sync::{mpsc::Receiver, watch};

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

const USAGE: &str =
    "Usage: orbe --socket PATH [--resume THREAD_ID] [--voice]\n       orbe --agents";

struct Options {
    socket: PathBuf,
    resume: Option<ThreadId>,
    voice: bool,
}

fn options() -> Result<Option<Options>> {
    let mut args = env::args_os().skip(1);
    let mut socket = None;
    let mut resume = None;
    let mut voice = false;
    while let Some(flag) = args.next() {
        match flag.to_str() {
            Some("--help" | "-h") => return Ok(None),
            Some("--socket") if socket.is_none() => {
                socket = Some(PathBuf::from(args.next().ok_or(USAGE)?));
            }
            Some("--resume") if resume.is_none() => {
                let id = args.next().ok_or(USAGE)?;
                resume = Some(ThreadId::new(id.to_str().ok_or(USAGE)?)?);
            }
            Some("--voice") if !voice => voice = true,
            _ => return Err(USAGE.into()),
        }
    }
    Ok(Some(Options {
        socket: socket.ok_or(USAGE)?,
        resume,
        voice,
    }))
}

fn display(text: &str) -> io::Result<()> {
    let mut output = io::stdout().lock();
    let safe: String = text
        .chars()
        .filter(|ch| {
            (!ch.is_control() || matches!(ch, '\n' | '\t'))
                && !matches!(ch, '\u{061c}' | '\u{200e}'..='\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
        })
        .collect();
    output.write_all(safe.as_bytes())?;
    output.flush()
}

// The CLI reports a failed turn through its exit status. Finder has no terminal
// to restart from, so the capsule shows the failure and the conversation stays open.
fn turn_failed(finder: bool, port: &voice::Port) -> Result<()> {
    if !finder {
        return Err("Codex turn failed".into());
    }
    port.turn_failed();
    Ok(())
}

async fn restore(
    history: Option<History>,
    local: &mut Local,
    finder: bool,
    port: &voice::Port,
) -> Result<Option<String>> {
    // The final message may already be in history while the turn is still active.
    let mut fallback = None;
    if let Some(history) = history {
        writeln!(
            io::stderr(),
            "turn {} {:?}",
            history.id.as_str().escape_debug(),
            history.status
        )?;
        if history.status == Status::InProgress {
            fallback = history.reply;
        } else {
            if let Some(reply) = history.reply {
                display(&reply)?;
                display("\n")?;
            }
            let recovered = local.displayed(&history.id, history.status).await?;
            if recovered && history.status == Status::Failed {
                turn_failed(finder, port)?;
            }
        }
    }
    Ok(fallback)
}

async fn restore_work(
    local: &Local,
    client: &mut orbe_codex::Client,
    port: &voice::Port,
    finder: bool,
) -> Result<()> {
    if !finder && local.assistant_home.is_none() {
        // Keep the existing CLI report for the latest target.
        local.inspection().refresh_delegation().await?;
    }
    port.follow.notify_one();
    #[cfg(target_os = "macos")]
    if finder {
        let work = local.work().await?;
        port.capsule.show_work(&work);
        // Restore a visible reference only. Reopening Orbe never starts speech.
        if let Some(turn) = work
            .replies
            .iter()
            .find(|turn| !work.assignments.iter().any(|a| a.turn == **turn))
        {
            match client.result(turn).await {
                Ok(Some(reply))
                    if reply.status == Status::Completed
                        && reply
                            .reply
                            .as_ref()
                            .is_some_and(|text| !text.trim().is_empty()) =>
                {
                    port.capsule.reply_ready(None);
                }
                Ok(_)
                | Err(
                    orbe_codex::Error::AmbiguousHistory
                    | orbe_codex::Error::IncompleteHistory
                    | orbe_codex::Error::Rejected(..),
                ) => port.capsule.reply_unavailable(),
                Err(error) => return Err(error.into()),
            }
        }
    }
    #[cfg(not(target_os = "macos"))]
    let _ = (client, port);
    Ok(())
}

enum Control {
    Continue,
    Break,
    Recovered(History),
}

async fn control(
    client: &mut orbe_codex::Client,
    local: &mut Local,
    line: &str,
    port: &voice::Port,
    finder: bool,
    voice: bool,
) -> Result<Control> {
    if finder
        && let Some(id) = line.strip_prefix("/abandon ")
        && local
            .unconfirmed_request()
            .is_none_or(|request| request.as_str() != id)
    {
        // A wake lookup can resolve delivery while this click is queued.
        return Ok(Control::Continue);
    }
    #[cfg(target_os = "macos")]
    let approved = line
        .strip_prefix("/approve ")
        .and_then(|id| client.orca_call(id).ok())
        .map(|proposal| proposal.call.clone());
    let outcome = controls::handle(client, local, line, finder).await?;
    if let controls::Outcome::Recovered(history) = outcome {
        return Ok(Control::Recovered(history));
    }
    if line.starts_with("/approve ") {
        port.follow.notify_one();
    }
    #[cfg(target_os = "macos")]
    if voice {
        let work = local.work().await?;
        if let Some(id) = approved
            && let Some(saved) = work.assignments.iter().find(|saved| saved.call == id)
            && saved.report.is_some()
            && saved.receipt.is_some()
        {
            port.capsule.watch_report(saved.turn.clone());
        }
        port.capsule.show_work(&work);
    }
    #[cfg(not(target_os = "macos"))]
    let _ = (port, voice);
    match outcome {
        controls::Outcome::Continue | controls::Outcome::Recovered(_) => {}
        controls::Outcome::Released if finder => {}
        controls::Outcome::Released | controls::Outcome::Detach => return Ok(Control::Break),
        controls::Outcome::StopRejected(id) => {
            writeln!(
                io::stderr(),
                "Codex rejected the stop request for {id}. Review the decision again."
            )?;
            #[cfg(target_os = "macos")]
            port.capsule.stop_rejected(id);
        }
    }
    Ok(Control::Continue)
}

async fn interact(
    options: &Options,
    cwd: &Path,
    directory: &Path,
    mut lines: input::Lines,
    voice: watch::Sender<bool>,
    port: &voice::Port,
) -> Result<()> {
    attach(options, cwd, directory, &mut lines, &voice, port).await
}

// One connection. Finder lends the same input and voice switch to the next one.
async fn attach(
    options: &Options,
    cwd: &Path,
    directory: &Path,
    lines: &mut input::Lines,
    voice: &watch::Sender<bool>,
    port: &voice::Port,
) -> Result<()> {
    let finder = lines.finder();
    let (mut local, mut client, history) = Local::connect(options, cwd, directory, finder).await?;
    writeln!(
        io::stderr(),
        "Codex in {}\nthread {}",
        cwd.to_string_lossy().escape_debug(),
        client.conversation().thread_id().as_str().escape_debug()
    )?;
    let fallback = restore(history, &mut local, finder, port).await?;
    restore_work(&local, &mut client, port, finder).await?;
    // Keep polling even while a foreground handler waits for the shared SQLite connection.
    let source = orca::Client::local();
    let following = local.follow(cwd, port, finder, &source);
    tokio::select! {
        () = following => Ok(()),
        result = foreground(options, local, client, lines, voice, port, fallback) => result,
    }
}

#[derive(Default)]
struct StreamState {
    fallback: Option<String>,
    streamed: bool,
    delivery: voice::Delivery,
}

impl StreamState {
    async fn apply_recovery(
        &mut self,
        history: Option<History>,
        local: &mut Local,
        client: &mut orbe_codex::Client,
        port: &voice::Port,
        finder: bool,
    ) -> Result<()> {
        if let Some(history) = history {
            self.fallback = restore(Some(history), local, finder, port).await?;
            self.streamed = false;
            self.delivery = voice::Delivery::default();
        }
        restore_work(local, client, port, finder).await
    }
}

async fn foreground(
    options: &Options,
    mut local: Local,
    mut client: orbe_codex::Client,
    lines: &mut input::Lines,
    voice: &watch::Sender<bool>,
    port: &voice::Port,
    fallback: Option<String>,
) -> Result<()> {
    let finder = lines.finder();
    if options.voice {
        // Reattaching must not restart voice, which any new value would do.
        voice.send_if_modified(|enabled| !std::mem::replace(enabled, true));
    }
    let mut state = StreamState {
        fallback,
        ..StreamState::default()
    };
    let mut eof = false;
    while !eof || (client.conversation().active_turn().is_some() && !client.has_current_approval())
    {
        #[cfg(target_os = "macos")]
        if options.voice {
            port.capsule.sync(&client, &local, finder);
        }
        tokio::select! {
            // Apply queued resolutions and terminal events before a typed decision.
            biased;
            event = client.next_event() => match event? {
                Event::Text(text) => {
                    state.fallback = None;
                    display(&text)?;
                    state.streamed |= !text.is_empty();
                }
                Event::ApprovalPending => {
                    controls::review(&mut client, &mut local).await?;
                    state.delivery.approval(&client);
                }
                Event::UnsupportedTool(id) => {
                    controls::report(client.reject_tool(&id).await, "Unsupported tool request refused.")?;
                }
                Event::ApprovalResolved => {
                    writeln!(io::stderr(), "Approval resolved elsewhere. Use /status to check remaining requests.")?;
                }
                Event::Finished(id, status) => {
                    // A client message ID can first appear in history at completion.
                    if local.unconfirmed() || (!state.streamed && state.fallback.is_none() && status == Status::Completed) {
                        let found = local.recover(&mut client, Some(&id), finder).await?;
                        if !state.streamed {
                            state.fallback = found.and_then(|turn| turn.reply).or(state.fallback);
                        }
                    }
                    if let Some(reply) = state.fallback.take() {
                        display(&reply)?;
                    }
                    state.streamed = false;
                    display("\n")?;
                    writeln!(io::stderr(), "turn {} {status:?}", id.as_str().escape_debug())?;
                    let saved = local.displayed(&id, status).await?;
                    let notify = (saved && (finder || client.web_results(&id).is_some())).then_some(port);
                    state.delivery.finished(&mut client, &local, &id, status, notify).await?;
                    if status == Status::Failed {
                        turn_failed(finder, port)?;
                    }
                }
            },
            checked = state.delivery.checked() => {
                #[cfg(target_os = "macos")]
                port.capsule.show_work(&local.work().await?);
                if let Some((reply, answer)) = checked? {
                    let _ = reply.send(answer);
                }
            }
            () = port.playback.notified() => {
                for turn in port.played.take() {
                    local.played(&turn).await?;
                }
                #[cfg(target_os = "macos")]
                port.capsule.show_work(&local.work().await?);
            }
            () = port.wake.notified() => {
                let recovered = local.recover(&mut client, None, finder).await?;
                state.apply_recovery(recovered, &mut local, &mut client, port, finder).await?;
            }
            line = lines.recv(), if !eof => {
                let Some(line) = line else { eof = true; continue };
                if !finder {
                    state.delivery.typed(port, &line);
                }
                if voice::toggle(&line, options.voice, voice)? {
                    continue;
                }
                match control(&mut client, &mut local, &line, port, finder, options.voice).await? {
                    Control::Continue => {}
                    Control::Break => break,
                    Control::Recovered(history) => {
                        state.apply_recovery(Some(history), &mut local, &mut client, port, finder).await?;
                    }
                }
            }
            Ok(request) = port.receive(), if options.voice && !eof && *voice.borrow() => {
                state.delivery.handle(request, &mut client, &mut local, port).await?;
            }
        }
    }
    Ok(())
}

async fn shutdown_signal() -> io::Result<()> {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        let mut term = signal(SignalKind::terminate())?;
        let mut hup = signal(SignalKind::hangup())?;
        tokio::select! {
            result = tokio::signal::ctrl_c() => result,
            _ = term.recv() => Ok(()),
            _ = hup.recv() => Ok(()),
        }
    }
    #[cfg(not(unix))]
    {
        tokio::signal::ctrl_c().await
    }
}

async fn run_session(
    voice: bool,
    cwd: &Path,
    terminal: Option<Receiver<String>>,
    session: impl AsyncFnOnce(input::Lines, watch::Sender<bool>, &voice::Port) -> Result<()>,
) -> Result<()> {
    let (switch, enabled) = watch::channel(false);
    let port = voice::Port::default();
    #[cfg(target_os = "macos")]
    let finder = terminal.is_none();
    #[cfg(target_os = "macos")]
    let show = voice && (finder || voice::shortcut().is_ok());
    let (lines, clicks) = input::Lines::new(terminal);
    let ui = async {
        #[cfg(target_os = "macos")]
        if show {
            return capsule::run((!finder).then_some(cwd), &port.capsule, clicks).await;
        }
        drop(clicks);
        std::future::pending().await
    };
    tokio::select! {
        result = session(lines, switch, &port) => result,
        result = voice::run(enabled, &port) => result,
        result = ui => result,
        signal = shutdown_signal() => Ok(signal?),
    }
}

#[cfg(target_os = "macos")]
async fn run_agents(directory: &Path, home: &Path, terminal: Receiver<String>) -> Result<()> {
    let (switch, enabled) = watch::channel(false);
    switch.send_replace(true);
    let port = voice::Port::default();
    let (orders, requests) = tokio::sync::mpsc::channel(1);
    let desk = voice::desk::Desk::new(orders);
    let mut hub = orbe_hub::Hub::new(orbe_hub::Programs::default(), directory, home);
    let (mut lines, clicks) = input::Lines::new(Some(terminal));
    let commands = async {
        while let Some(line) = lines.recv().await {
            let line = line.trim();
            if line == "/detach" {
                break;
            }
            if !line.is_empty() && !desk.decide(line).await && !voice::toggle(line, true, &switch)?
            {
                writeln!(
                    io::stderr(),
                    "Use /approve ID, /decline ID, /voice on, /voice off or /detach."
                )?;
            }
        }
        Ok(())
    };
    let ended = tokio::select! {
        result = commands => result,
        result = desk.serve(&mut hub, requests, directory, &port.capsule) => result,
        result = voice::run_agents(enabled, &port, &desk) => result,
        result = capsule::run(Some(directory), &port.capsule, clicks) => result,
        signal = shutdown_signal() => signal.map_err(Into::into),
    };
    ended.and(hub.close().await.map_err(Into::into))
}

/// Run the interactive client with process arguments and standard streams.
///
/// # Errors
///
/// Returns argument, input, output and runtime failures to the binary.
pub fn run() -> Result<()> {
    #[cfg(target_os = "macos")]
    if env::current_exe()?.ends_with("Contents/MacOS/Orbe") {
        return app::run();
    }
    #[cfg(target_os = "macos")]
    if env::args_os().skip(1).eq(["--agents"]) {
        let cwd = env::current_dir()?.canonicalize()?;
        let home = session::home()?;
        return with_runtime(|runtime| {
            input::with_lines(|lines| runtime.block_on(run_agents(&cwd, &home, lines)))
        });
    }
    let Some(options) = options()? else {
        return Ok(writeln!(io::stdout(), "{USAGE}\n{}", controls::HELP)?);
    };
    let cwd = env::current_dir()?.canonicalize()?;
    let directory = session::data_directory(&session::home()?, &cwd)?;
    with_runtime(|runtime| {
        input::with_lines(|lines| {
            runtime.block_on(run_session(
                options.voice,
                &cwd,
                Some(lines),
                async |lines, switch, port| {
                    interact(&options, &cwd, &directory, lines, switch, port).await
                },
            ))
        })
    })
}

fn with_runtime(run: impl FnOnce(&tokio::runtime::Runtime) -> Result<()>) -> Result<()> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let result = run(&runtime);
    // A macOS permission dialog can outlive a canceled blocking setup call.
    runtime.shutdown_timeout(Duration::from_secs(2));
    result
}
