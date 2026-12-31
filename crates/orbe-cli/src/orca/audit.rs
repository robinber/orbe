//! Correlate one approved message with one run. A receipt proves only the chat turn.

use std::collections::HashSet;

use orbe_core::delegation::{ChatId, Progress, RunId};
use orbe_core::storage::RequestId;
use serde_json::Value;

use super::{Client, Error};

// A partial list cannot prove that a run is unique, so every page is read.
// Orca allows at most 100 runs per page. At about 30 ms each, 50 pages cost 1.5 s,
// within the five seconds allowed for a status request.
const RUNS_PER_PAGE: usize = 100;
const RUN_PAGES: usize = 50;

pub(crate) struct Audit {
    pub(crate) progress: Progress,
    pub(crate) finding: Option<String>,
}

// This exact suffix is both shown for approval and checked in the local chat.
pub(crate) fn protocol(parent: &RequestId) -> Option<String> {
    let token = parent.as_str();
    if token.len() != 32
        || !token
            .bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
    {
        return None;
    }
    Some(format!(
        "\n\nUse Orca orchestration locally on this machine in this current workspace. \
         Create a fresh run using orchestration run-create --objective 'Orbe:{token}' exactly. \
         Track all requested workers as tasks in that run. As coordinator, once the workers \
         have finished successfully, end your final answer with a line in exactly this format \
         replacing placeholders with actual data: ORBE_FINAL {token} <run_id> <one short French sentence with the verified finding>. \
         Do not make up identifiers or a result."
    ))
}

impl Client {
    pub(super) async fn audit(&self, chat: &ChatId, parent: &RequestId) -> Result<Audit, Error> {
        let target = format!("orca_session_id:{chat}");
        let (exit, result) = self
            .cli
            .run(&["agent", "read", &target, "--limit", "100"])
            .await?;
        if exit != 0
            || result["kind"] != "chat"
            || result["orcaSessionId"] != chat.as_str()
            || result["limited"] != false
        {
            return Err(Error::Unproven);
        }
        let entries = result["entries"].as_array().ok_or(Error::Unproven)?;
        if entries.len() > 100 || result["state"].as_str().is_none_or(str::is_empty) {
            return Err(Error::Unproven);
        }
        let replies = replies(entries, parent)?;
        let run = self.find_run(parent).await?;
        let (exit, tasks) = self
            .cli
            .run(&[
                "orchestration",
                "task-list",
                "--run",
                run.as_str(),
                "--full",
            ])
            .await?;
        if exit != 0 {
            return Err(Error::Unproven);
        }
        let (progress, tasks) = counts(&tasks, run)?;
        let finding = if result["state"] == "done" && progress.total == progress.completed {
            conclusion(replies, parent, &progress.run, &tasks)
        } else {
            None
        };
        Ok(Audit { progress, finding })
    }

    async fn find_run(&self, parent: &RequestId) -> Result<RunId, Error> {
        let goal = format!("Orbe:{parent}");
        let mut matched = None;
        let mut cursor = String::new();
        let mut ids = HashSet::new();
        let limit = RUNS_PER_PAGE.to_string();
        for _ in 0..RUN_PAGES {
            let mut args = vec!["orchestration", "run-list", "--limit", &limit];
            if !cursor.is_empty() {
                args.extend(["--cursor", &cursor]);
            }
            args.push("--full");
            let (exit, page) = self.cli.run(&args).await?;
            let runs = page["runs"].as_array().ok_or(Error::Unproven)?;
            if exit != 0 || runs.len() > RUNS_PER_PAGE {
                return Err(Error::Unproven);
            }
            for run in runs {
                let id = run["id"].as_str().ok_or(Error::Unproven)?;
                if !ids.insert(id.to_owned()) {
                    return Err(Error::Unproven);
                }
                if run["objective"] == goal {
                    if matched.is_some()
                        || (run["legacy"].as_u64() != Some(0)
                            && run["legacy"].as_bool() != Some(false))
                    {
                        return Err(Error::Unproven);
                    }
                    matched = Some(RunId::new(id).map_err(Error::InvalidId)?);
                }
            }
            match page.get("nextCursor") {
                Some(Value::Null) => return matched.ok_or(Error::Unproven),
                Some(Value::String(next))
                    if !next.is_empty()
                        && next.len() <= 512
                        && !next.starts_with('-')
                        && !next.chars().any(char::is_control) =>
                {
                    cursor.clone_from(next);
                }
                _ => return Err(Error::Unproven),
            }
        }
        Err(Error::Unproven)
    }
}

// The same chat can contain several assignments, including a shared turn.
// Accept exactly one original instruction for this token and only later reports.
fn replies<'a>(entries: &'a [Value], parent: &RequestId) -> Result<&'a [Value], Error> {
    let suffix = protocol(parent).ok_or(Error::Unproven)?;
    let mut replies = None;
    for (index, entry) in entries.iter().enumerate() {
        if entry["kind"] == "message" && entry["role"] == "user" {
            let text = entry["text"].as_str().ok_or(Error::Unproven)?;
            if text.contains(parent.as_str()) {
                let body = text.strip_suffix(&suffix).ok_or(Error::Unproven)?;
                if replies.is_some() || body.trim().is_empty() || body.contains(parent.as_str()) {
                    return Err(Error::Unproven);
                }
                replies = Some(&entries[index + 1..]);
            }
        }
    }
    replies.ok_or(Error::Unproven)
}

fn unsafe_character(c: char) -> bool {
    c.is_control()
        || matches!(
            c,
            '\u{061c}' | '\u{200e}'..='\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}'
        )
}

fn conclusion(
    entries: &[Value],
    parent: &RequestId,
    run: &RunId,
    tasks: &HashSet<&str>,
) -> Option<String> {
    let marker = format!("ORBE_FINAL {parent} ");
    let mut finding = None;
    for entry in entries {
        if entry["kind"] != "message" {
            continue;
        }
        // Some worker notifications reach the shared chat after a coordinator reply.
        // Only a task from this run invalidates its earlier conclusion.
        if finding.is_some()
            && entry["role"] == "user"
            && entry["text"]
                .as_str()?
                .split(|c: char| !c.is_ascii_alphanumeric() && c != '_')
                .any(|token| tasks.contains(token))
        {
            finding = None;
        }
        if entry["role"] == "assistant" {
            let text = entry["text"].as_str()?;
            if !text.contains(&marker) {
                continue;
            }
            let line = text.trim_end().lines().last()?;
            let value = line
                .strip_prefix(&marker)?
                .strip_prefix(run.as_str())?
                .strip_prefix(' ')?;
            if finding.is_some()
                || text.matches(&marker).count() != 1
                || value.trim().is_empty()
                || value.len() > 1024
                || value.contains(['<', '>'])
                || value.contains("ORBE_FINAL")
                || value.contains(parent.as_str())
                || value.chars().any(unsafe_character)
            {
                return None;
            }
            finding = Some(value.to_owned());
        }
    }
    finding
}

fn counts(list: &Value, run: RunId) -> Result<(Progress, HashSet<&str>), Error> {
    let tasks = list["tasks"].as_array().ok_or(Error::Unproven)?;
    if list["runId"] != run.as_str()
        || list["legacyReadOnly"] != false
        || list["count"] != tasks.len()
        || tasks.is_empty()
        || list["truncated"] == true
        || !list["nextCursor"].is_null()
    {
        return Err(Error::Unproven);
    }
    let mut progress = Progress {
        run,
        total: tasks.len().try_into().map_err(|_| Error::Unproven)?,
        completed: 0,
        failed: 0,
        blocked: 0,
    };
    let mut seen = HashSet::new();
    for task in tasks {
        let id = task["id"].as_str().ok_or(Error::Unproven)?;
        let suffix = id.strip_prefix("task_").ok_or(Error::Unproven)?;
        if suffix.len() != 12
            || !suffix
                .bytes()
                .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
            || !seen.insert(id)
            || task["run_id"] != progress.run.as_str()
        {
            return Err(Error::Unproven);
        }
        match task["status"].as_str() {
            Some("completed")
                if task["result"]
                    .as_str()
                    .is_some_and(|s| !s.trim().is_empty())
                    && task["completed_at"].as_str().is_some_and(completion_time) =>
            {
                progress.completed += 1;
            }
            Some("failed") => progress.failed += 1,
            Some("blocked") => progress.blocked += 1,
            Some("pending" | "ready" | "dispatched") => {}
            _ => return Err(Error::Unproven),
        }
    }
    Ok((progress, seen))
}

fn completion_time(value: &str) -> bool {
    let pattern = b"0000-00-00T00:00:00.000Z";
    value.len() == pattern.len()
        && value.bytes().zip(pattern).all(|(byte, expected)| {
            if *expected == b'0' {
                byte.is_ascii_digit()
            } else {
                byte == *expected
            }
        })
}

#[cfg(test)]
mod tests;
