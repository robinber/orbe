//! Push-to-talk with background agents. Live chooses the tools, the desk runs them.

use std::collections::HashSet;
use std::fmt;
use std::io::{self, Write};

use serde_json::Value;
use tokio::sync::mpsc::{self, Receiver, Sender};
use tokio::sync::watch;
use tokio::time::{self, Interval, MissedTickBehavior, timeout};

use super::super::desk::{Desk, Outcome, Tool};
use super::super::dialogue::{Dialogue, Exchange};
use super::{
    Audio, CONNECT_LIMIT, DRAIN_LIMIT, End, IDLE_POLL, INPUT_BLOCKS, Input, Outgoing, POLL,
    Playback, Port, RESPONSE_LIMIT, Speech, announce, drive, is_fatal,
};
use crate::Result;

/// One thing Live said, heard or asked for.
pub(in crate::voice) enum Heard {
    Samples(Vec<i16>),
    User(String),
    Model(String),
    Call {
        id: String,
        name: String,
        tool: std::result::Result<Tool, String>,
    },
    Idle,
}

pub(in crate::voice) trait Live {
    async fn send(&mut self, message: Outgoing) -> Result<()>;
    async fn answer(&mut self, id: &str, name: &str, outcome: Outcome) -> Result<()>;
    async fn next(&mut self) -> Result<Heard>;
}

pub(in crate::voice) async fn converse<L: Live, S: Speech>(
    mut audio: impl Audio,
    port: &Port,
    desk: &Desk,
    connect: impl AsyncFn(&[Exchange], &Value) -> Result<L>,
    read_aloud: impl AsyncFn(&str) -> Result<S>,
) -> Result<()> {
    let mut dialogue = Dialogue::default();
    let mut timer = time::interval(POLL);
    timer.set_missed_tick_behavior(MissedTickBehavior::Skip);
    // Speech that never started waits for a press or for fresh news before another try.
    let mut failed = None;
    loop {
        let news = desk.news().filter(|_| failed != Some(desk.latest()));
        if audio.idle() && news.is_none() {
            tokio::select! {
                biased;
                () = audio.wait_wake() => {}
                () = desk.ready.notified() => {}
                () = time::sleep(IDLE_POLL) => {}
            }
        } else {
            timer.tick().await;
        }
        match audio.poll()? {
            Some(Input::Press) => {}
            Some(Input::Cancel) => {
                audio.flush();
                continue;
            }
            None if port.capsule.ready_for_notice() => {
                let Some(news) = news else {
                    continue;
                };
                let latest = desk.latest();
                let end =
                    announce(&mut audio, &mut timer, read_aloud(&news.text), port, None).await?;
                match end {
                    End::Finished { played: true }
                    | End::Cancelled { played: true }
                    | End::Press { played: true, .. } => desk.heard(&news),
                    End::Finished { played: false } => failed = Some(latest),
                    _ => {}
                }
                if !matches!(end, End::Press { .. }) {
                    continue;
                }
            }
            _ => continue,
        }
        failed = None;
        desk.refresh();
        audio.flush();
        loop {
            match press(&mut audio, &mut timer, &connect, port, desk, &mut dialogue).await {
                Ok(true) => {}
                Ok(false) => break,
                Err(error) if is_fatal(&*error) => return Err(error),
                Err(error) => {
                    audio.flush();
                    port.capsule.voice_failed();
                    writeln!(
                        io::stderr(),
                        "Voice press failed ({error}). Ready for the next request."
                    )?;
                    break;
                }
            }
        }
        audio.finished();
    }
}

// Returns true when a new press cut this one short.
async fn press<L: Live>(
    audio: &mut impl Audio,
    timer: &mut Interval,
    connect: impl AsyncFnOnce(&[Exchange], &Value) -> Result<L>,
    port: &Port,
    desk: &Desk,
    dialogue: &mut Dialogue,
) -> Result<bool> {
    let (capture, mic) = mpsc::channel(INPUT_BLOCKS - 1);
    let (speaker, playback) = mpsc::channel(2);
    let (extend, deadline) = watch::channel(None);
    let mut heard = None;
    let known = desk.known();
    let exchange = exchange(
        connect(dialogue.recent(), &known),
        mic,
        &speaker,
        &extend,
        desk,
        port,
        &mut heard,
    );
    let exchange = async {
        let mut live = exchange.await?;
        if let Some(live) = &mut live {
            // Closing must not race the response deadline or cut playback.
            extend.send_replace(Some(DRAIN_LIMIT));
            let _ = timeout(CLOSE_LIMIT, live.send(Outgoing::Finish)).await;
        }
        Ok(())
    };
    let end = drive(
        audio,
        timer,
        Some(capture),
        playback,
        Some(deadline),
        exchange,
        port,
    )
    .await?;
    if let Some(mut entry) = heard {
        if !matches!(end, End::Finished { .. } | End::Press { drained: true, .. }) {
            entry.reply = None;
        }
        dialogue.record(entry);
    }
    Ok(matches!(end, End::Press { .. }))
}

const CLOSE_LIMIT: time::Duration = time::Duration::from_secs(2);
const FIRST_LIMIT: time::Duration = time::Duration::from_secs(10);
const CALLS: usize = 16;
const CONFIRM: &str = "not sent, ask the user to say this again as a new request";
// Stands in for the reply in later presses, which could otherwise obey it.
const QUOTED: &str = "J'ai lu à voix haute ce qu'un agent a écrit.";

/// How much sound a press carried, to tell a silent microphone from a silent service.
#[derive(Default)]
struct Sound {
    samples: usize,
    peak: u16,
}

impl Sound {
    fn add(&mut self, pcm: &[i16]) {
        self.samples += pcm.len();
        let peak = pcm.iter().map(|sample| sample.unsigned_abs()).max();
        self.peak = self.peak.max(peak.unwrap_or_default());
    }
}

impl fmt::Display for Sound {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let tenths = self.samples / 1_600;
        let peak = u32::from(self.peak) * 100 / 32_768;
        write!(
            f,
            "{}.{} s of sound, peak {peak} %",
            tenths / 10,
            tenths % 10
        )
    }
}

/// What one press may still do.
#[derive(Default)]
pub(in crate::voice) struct Gate {
    calls: HashSet<String>,
    quoted: bool,
}

impl Gate {
    /// Returns false for a repeated call, which must not run again.
    pub(in crate::voice) fn is_new(&mut self, id: &str) -> Result<bool> {
        if self.calls.contains(id) {
            return Ok(false);
        }
        if self.calls.len() == CALLS {
            return Err("too many tool calls in one request".into());
        }
        Ok(self.calls.insert(id.to_owned()))
    }

    /// Text from an agent must not be able to start or redirect work.
    pub(in crate::voice) fn admit(&mut self, tool: Tool) -> std::result::Result<Tool, String> {
        if self.quoted && tool.gives_work() {
            return Err(CONFIRM.into());
        }
        self.quoted |= tool.quotes_agents();
        Ok(tool)
    }
}

async fn exchange<L: Live>(
    connect: impl Future<Output = Result<L>>,
    mut mic: Receiver<Vec<i16>>,
    speaker: &Sender<Playback>,
    extend: &watch::Sender<Option<time::Duration>>,
    desk: &Desk,
    port: &Port,
    heard: &mut Option<Exchange>,
) -> Result<Option<L>> {
    // A key tap without samples must not open a session or prompt for a key.
    let Some(first) = mic.recv().await else {
        return Ok(None);
    };
    let mut live = timeout(CONNECT_LIMIT, connect)
        .await
        .map_err(|_| "voice connection timed out")??;
    live.send(Outgoing::Start).await?;
    let mut sound = Sound::default();
    sound.add(&first);
    live.send(Outgoing::Samples(first)).await?;
    while let Some(pcm) = mic.recv().await {
        sound.add(&pcm);
        live.send(Outgoing::Samples(pcm)).await?;
    }
    live.send(Outgoing::End).await?;
    let mut reply = String::new();
    let mut gate = Gate::default();
    // A press without words can get no event at all.
    let Ok(first) = timeout(FIRST_LIMIT, live.next()).await else {
        port.capsule.nothing_heard();
        writeln!(
            io::stderr(),
            "Nothing heard in {sound}. Hold the key and speak again."
        )?;
        return Ok(Some(live));
    };
    let mut event = first?;
    loop {
        match event {
            Heard::Samples(pcm) => speaker.send(Playback::Samples(pcm, None)).await?,
            Heard::User(text) => {
                writeln!(io::stderr(), "Voice heard {text:?}")?;
                *heard = Some(Exchange::new(&text));
            }
            Heard::Model(text) => {
                writeln!(io::stderr(), "Orbe said {text:?}")?;
                reply.push_str(&text);
                if let Some(entry) = heard {
                    entry.spoken(if gate.quoted { QUOTED } else { &reply });
                }
            }
            Heard::Call { id, name, tool } if gate.is_new(&id)? => {
                let tool = tool.and_then(|tool| gate.admit(tool));
                let read = match &tool {
                    Ok(Tool::Read(task)) => Some(*task),
                    _ => None,
                };
                let outcome = match tool {
                    Ok(tool) => desk.call(tool).await,
                    Err(reason) => Err(reason),
                };
                let ended = outcome
                    .as_ref()
                    .is_ok_and(|task| task["state"] == "done" || task["state"] == "failed");
                live.answer(&id, &name, outcome).await?;
                if let Some(task) = read.filter(|_| ended) {
                    desk.told(task);
                }
                extend.send_replace(Some(RESPONSE_LIMIT));
            }
            Heard::Call { .. } => {}
            Heard::Idle => return Ok(Some(live)),
        }
        event = live.next().await?;
    }
}

#[cfg(test)]
mod tests;
