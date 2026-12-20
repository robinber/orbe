//! Text interface for one Codex conversation.

#![forbid(unsafe_code)]

mod input;

use std::env;
use std::io::{self, Write};
use std::path::PathBuf;

use orbe_codex::{Client, Event, Status};
use orbe_core::ThreadId;
use tokio::sync::mpsc::Receiver;

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

const USAGE: &str = "Usage: orbe --socket PATH [--resume THREAD_ID]";

struct Options {
    socket: PathBuf,
    resume: Option<ThreadId>,
}

fn options() -> Result<Option<Options>> {
    let mut args = env::args_os().skip(1);
    let mut socket = None;
    let mut resume = None;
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
            _ => return Err(USAGE.into()),
        }
    }
    Ok(Some(Options {
        socket: socket.ok_or(USAGE)?,
        resume,
    }))
}

fn display(text: &str) -> io::Result<()> {
    let mut output = io::stdout().lock();
    let safe: String = text
        .chars()
        .filter(|ch| !ch.is_control() || matches!(ch, '\n' | '\t'))
        .collect();
    output.write_all(safe.as_bytes())?;
    output.flush()
}

async fn interact(options: Options, mut lines: Receiver<String>) -> Result<()> {
    let cwd = env::current_dir()?.canonicalize()?;
    let (mut client, history) =
        Client::open(&options.socket, &cwd, options.resume.as_ref()).await?;
    writeln!(
        io::stderr(),
        "Codex in {}\nthread {}",
        cwd.to_string_lossy().escape_debug(),
        client.conversation().thread_id()
    )?;
    // The final message may already be in history while the turn is still active.
    let mut fallback = None;
    if let Some(history) = history {
        writeln!(io::stderr(), "turn {} {:?}", history.id, history.status)?;
        if history.status == Status::InProgress {
            fallback = history.reply;
        } else if let Some(reply) = history.reply {
            display(&reply)?;
            display("\n")?;
        }
    }

    let mut eof = false;
    let mut pending = false;
    while !eof || (client.conversation().active_turn().is_some() && !pending) {
        tokio::select! {
            line = lines.recv(), if !eof => {
                let Some(line) = line else { eof = true; continue };
                match line.trim() {
                    "" => {}
                    "/detach" => break,
                    _ if client.conversation().active_turn().is_some() => {
                        writeln!(io::stderr(), "Turn active. Wait or use /detach. Input not sent.")?;
                    }
                    text if text.starts_with('/') => writeln!(io::stderr(), "Unknown command. Use /detach to leave.")?,
                    text => {
                        let turn = client.start_turn(text).await?;
                        writeln!(io::stderr(), "turn {turn} InProgress")?;
                    }
                }
            }
            event = client.next_event() => match event? {
                Event::Text(text) => {
                    fallback = None;
                    display(&text)?;
                }
                Event::ApprovalPending => {
                    pending = true;
                    writeln!(io::stderr(), "Approval pending. Use /detach to leave it unanswered.")?;
                }
                Event::Finished(id, status) => {
                    pending = false;
                    if let Some(reply) = fallback.take() {
                        display(&reply)?;
                    }
                    display("\n")?;
                    writeln!(io::stderr(), "turn {id} {status:?}")?;
                    if status == Status::Failed {
                        return Err("Codex turn failed".into());
                    }
                }
            }
        }
    }
    Ok(())
}

/// Run the interactive client with process arguments and standard streams.
///
/// # Errors
///
/// Returns argument, input, output and runtime failures to the binary.
pub fn run() -> Result<()> {
    let Some(options) = options()? else {
        return Ok(writeln!(io::stdout(), "{USAGE}")?);
    };
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    input::with_lines(|lines| {
        runtime.block_on(async {
            tokio::select! {
                result = interact(options, lines) => result,
                signal = tokio::signal::ctrl_c() => Ok(signal?),
            }
        })
    })
}
