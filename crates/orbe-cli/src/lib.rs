//! Interactive client for one Codex conversation.

#![forbid(unsafe_code)]

mod controls;
mod input;
mod orca;
mod session;
mod voice;

use std::env;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;

use orbe_codex::{Event, Status};
use orbe_core::{Runtime, ThreadId};
use session::Local;
use tokio::sync::{mpsc::Receiver, watch};

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

const USAGE: &str = "Usage: orbe --socket PATH [--resume THREAD_ID] [--voice]";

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

async fn interact(
    options: &Options,
    cwd: &Path,
    directory: &Path,
    mut lines: Receiver<String>,
    voice: watch::Sender<bool>,
    port: &voice::Port,
) -> Result<()> {
    let (mut local, mut client, history) = Local::connect(options, cwd, directory).await?;
    writeln!(
        io::stderr(),
        "Codex in {}\nthread {}",
        cwd.to_string_lossy().escape_debug(),
        client.conversation().thread_id().as_str().escape_debug()
    )?;
    local.refresh_delegation().await?;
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
            let recovered = local.displayed(&history.id).await?;
            if recovered && history.status == Status::Failed {
                return Err("Codex turn failed".into());
            }
        }
    }

    if options.voice {
        voice.send_replace(true);
    }
    let mut streamed = false;
    let mut delivery = voice::Delivery::default();
    let mut eof = false;
    while !eof || (client.conversation().active_turn().is_some() && !client.has_current_approval())
    {
        tokio::select! {
            // Apply queued resolutions and terminal events before a typed decision.
            biased;
            event = client.next_event() => match event? {
                Event::Text(text) => {
                    fallback = None;
                    display(&text)?;
                    streamed |= !text.is_empty();
                }
                Event::ApprovalPending => {
                    if let Some(request) = client.approvals().last() {
                        if request.orca.is_some() {
                            let id = request.id.clone();
                            local.orca_request(&mut client, &id).await?;
                        } else {
                            controls::approval(request)?;
                        }
                        delivery.approval(&client);
                    }
                }
                Event::UnsupportedTool(id) => {
                    controls::report(client.reject_tool(&id).await, "Unsupported tool request refused.")?;
                }
                Event::ApprovalResolved => {
                    writeln!(io::stderr(), "Approval resolved elsewhere. Use /status to check remaining requests.")?;
                }
                Event::Finished(id, status) => {
                    // A client message ID can first appear in history at completion.
                    if local.unconfirmed() || (!streamed && fallback.is_none() && status == Status::Completed) {
                        let found = local.recover(&mut client, Some(&id)).await?;
                        if !streamed {
                            fallback = found.and_then(|turn| turn.reply).or(fallback);
                        }
                    }
                    if let Some(reply) = fallback.take() {
                        display(&reply)?;
                    }
                    streamed = false;
                    display("\n")?;
                    writeln!(io::stderr(), "turn {} {status:?}", id.as_str().escape_debug())?;
                    local.displayed(&id).await?;
                    delivery.finished(&mut client, &local, &id, status).await?;
                    if status == Status::Failed {
                        return Err("Codex turn failed".into());
                    }
                }
            },
            line = lines.recv(), if !eof => {
                let Some(line) = line else { eof = true; continue };
                delivery.typed(port, &line);
                if voice::toggle(&line, options.voice, &voice)? {
                    continue;
                }
                if controls::handle(&mut client, &mut local, &line).await?.is_break() {
                    break;
                }
            }
            Ok(request) = port.receive(), if options.voice && !eof && *voice.borrow() => {
                delivery.handle(request, &mut client, &mut local).await?;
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
        return Ok(writeln!(io::stdout(), "{USAGE}\n{}", controls::HELP)?);
    };
    let cwd = env::current_dir()?.canonicalize()?;
    let directory = session::data_directory(&cwd)?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let result = input::with_lines(|lines| {
        let (switch, enabled) = watch::channel(false);
        let port = voice::Port::default();
        runtime.block_on(async {
            tokio::select! {
                result = interact(&options, &cwd, &directory, lines, switch, &port) => result,
                result = voice::run(&cwd, enabled, &port) => result,
                signal = tokio::signal::ctrl_c() => Ok(signal?),
            }
        })
    });
    // A macOS permission dialog can outlive a canceled blocking setup call.
    runtime.shutdown_timeout(Duration::from_secs(2));
    result
}
