//! One short question to `claude -p`, on the project or on the web. No session, no follow-up.

use std::io;
use std::path::Path;
use std::process::Stdio;
use std::time::Duration;

use orbe_codex::SPOKEN;
use orbe_process::Group;
use serde_json::Value;
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::process::Command;
use tokio::time::timeout;

use crate::link::{Link, Report, stopped};
use crate::{Error, State};

const MAX_LINE: u64 = 8 * 1024 * 1024;
const EXIT_GRACE: Duration = Duration::from_secs(5);
const LOGIN_LIMIT: Duration = Duration::from_secs(10);
const BILLED: &str = "Claude is not using its subscription login, sign in with `claude auth login`";

pub(crate) const FILES: [&str; 2] = ["--tools", "Read,Grep,Glob"];
pub(crate) const WEB: [&str; 4] = ["--tools", "WebSearch", "--allowedTools", "WebSearch"];

// These take precedence over the subscription login and bill API usage.
const KEYS: [&str; 5] = [
    "ANTHROPIC_API_KEY",
    "ANTHROPIC_AUTH_TOKEN",
    "CLAUDE_CODE_USE_BEDROCK",
    "CLAUDE_CODE_USE_VERTEX",
    "CLAUDE_CODE_USE_FOUNDRY",
];

#[derive(Debug, Eq, PartialEq)]
enum Line {
    Started,
    Message(String),
    Done(Option<String>),
    Failed(String),
}

fn text(value: &Value) -> Option<String> {
    value
        .as_str()
        .filter(|text| !text.trim().is_empty())
        .map(str::to_owned)
}

fn read(line: &Value) -> Option<Line> {
    match line["type"].as_str()? {
        // An administrator's managed settings always apply. Only this line reveals
        // their key, and Claude prints it once it has the prompt.
        "system" if line["subtype"] == "init" => Some(if line["apiKeySource"] == "none" {
            Line::Started
        } else {
            Line::Failed(BILLED.into())
        }),
        "assistant" => line["message"]["content"]
            .as_array()?
            .iter()
            .rev()
            .find_map(|part| text(&part["text"]))
            .map(Line::Message),
        "result" if line["is_error"] == false => Some(Line::Done(text(&line["result"]))),
        "result" => Some(Line::Failed(
            text(&line["result"]).unwrap_or_else(|| "Claude reported an error".into()),
        )),
        _ => None,
    }
}

async fn next_line(
    output: &mut (impl AsyncBufRead + Unpin),
    line: &mut Vec<u8>,
) -> Result<bool, Error> {
    line.clear();
    output.take(MAX_LINE + 1).read_until(b'\n', line).await?;
    if line.len() as u64 > MAX_LINE {
        return Err(Error::Overflow);
    }
    Ok(!line.is_empty())
}

async fn answer(
    output: &mut (impl AsyncBufRead + Unpin),
    report: &Report,
) -> Result<String, Error> {
    let mut line = Vec::new();
    let mut started = false;
    while next_line(output, &mut line).await? {
        // Notices can be mixed with the JSON lines.
        let Ok(value) = serde_json::from_slice::<Value>(&line) else {
            continue;
        };
        match read(&value) {
            Some(Line::Started) => started = true,
            Some(Line::Message(_) | Line::Done(_)) if !started => {
                return Err(Error::Agent(BILLED.into()));
            }
            Some(Line::Message(text)) => report.progress(text),
            Some(Line::Done(text)) => return text.or_else(|| report.latest()).ok_or(Error::Empty),
            Some(Line::Failed(reason)) => return Err(Error::Agent(reason)),
            None => {}
        }
    }
    Err(Error::Unfinished)
}

// The check and the question must read the same settings, and none can add a key.
fn claude(program: &Path, directory: &Path) -> Command {
    let mut command = Command::new(program);
    command.args(["--setting-sources", ""]);
    for key in KEYS {
        command.env_remove(key);
    }
    command.current_dir(directory).stderr(Stdio::null());
    command
}

/// Check the saved login before any request leaves this process.
pub(crate) async fn subscribed(program: &Path, directory: &Path) -> Result<(), Error> {
    let mut command = claude(program, directory);
    command
        .args(["auth", "status", "--json"])
        .stdin(Stdio::null())
        .kill_on_drop(true);
    let output = timeout(LOGIN_LIMIT, command.output())
        .await
        .map_err(|_| Error::Unfinished)?
        .map_err(Error::Start)?;
    let status: Value = serde_json::from_slice(&output.stdout).unwrap_or_default();
    if output.status.success()
        && status["loggedIn"] == true
        && status["authMethod"] == "claude.ai"
        && status["apiProvider"] == "firstParty"
        && text(&status["subscriptionType"]).is_some()
    {
        return Ok(());
    }
    Err(Error::Agent(BILLED.into()))
}

/// Dropping this future also ends Claude and every process it started.
pub(crate) async fn run(
    program: &Path,
    directory: &Path,
    tools: &[&str],
    prompt: &str,
    link: &mut Link,
) -> Result<State, Error> {
    subscribed(program, directory).await?;
    let mut prompt = prompt.to_owned();
    if !link.revise(&mut prompt) {
        return Ok(State::Stopped);
    }
    prompt.push_str(SPOKEN);
    let mut command = claude(program, directory);
    command
        .args([
            "-p",
            "--output-format",
            "stream-json",
            "--verbose",
            "--strict-mcp-config",
            "--permission-mode",
            "manual",
            "--permission-prompts",
            "none",
            "--no-session-persistence",
        ])
        .args(tools)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped());
    let mut group = Group::spawn(&mut command, None).map_err(Error::Start)?;
    let mut input = group.stdin().ok_or(Error::Unfinished)?;
    let mut output = BufReader::new(group.stdout().ok_or(Error::Unfinished)?);
    let write = async {
        match input.write_all(prompt.as_bytes()).await {
            // Claude's own output explains why it stopped reading.
            Err(error) if error.kind() != io::ErrorKind::BrokenPipe => Err(Error::Io(error)),
            _ => {
                drop(input);
                Ok(())
            }
        }
    };
    let work = async { tokio::try_join!(write, answer(&mut output, &link.report)) };
    let answer = tokio::select! {
        done = work => done?.1,
        () = stopped(&mut link.orders) => return Ok(State::Stopped),
    };
    // The answer is safe from here. A late stop cannot discard it.
    let _ = timeout(EXIT_GRACE, async {
        let mut rest = tokio::io::sink();
        tokio::join!(tokio::io::copy(&mut output, &mut rest), group.exited())
    })
    .await;
    Ok(State::Done(answer))
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn lines_give_progress_then_an_answer_or_an_error() {
        let init = |source| json!({"type":"system","subtype":"init","apiKeySource":source});
        assert_eq!(read(&init("none")), Some(Line::Started));
        assert!(matches!(
            read(&init("ANTHROPIC_API_KEY")),
            Some(Line::Failed(_))
        ));
        assert!(matches!(
            read(&json!({"type":"system","subtype":"init"})),
            Some(Line::Failed(_))
        ));
        assert_eq!(
            read(&json!({"type":"assistant","message":{"content":[
                {"type":"text","text":"ready"},{"type":"tool_use","name":"Read"}]}})),
            Some(Line::Message("ready".into()))
        );
        assert_eq!(
            read(&json!({"type":"result","is_error":false,"result":"ready"})),
            Some(Line::Done(Some("ready".into())))
        );
        assert_eq!(
            read(&json!({"type":"result","is_error":true,"result":"Not logged in"})),
            Some(Line::Failed("Not logged in".into()))
        );
        assert!(matches!(
            read(&json!({"type":"result"})),
            Some(Line::Failed(_))
        ));
    }
}
