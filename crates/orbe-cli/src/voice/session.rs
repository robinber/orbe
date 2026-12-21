//! Keep microphone and playback responsive while a provider call is pending.

use std::io::{self, Write};
use std::time::Duration;

use tokio::sync::mpsc::{self, Receiver, Sender};
use tokio::time::{self, Interval, MissedTickBehavior, timeout};

use crate::Result;

const POLL: Duration = Duration::from_millis(10);
const HOLD_LIMIT: Duration = Duration::from_secs(120);
const RESPONSE_LIMIT: Duration = Duration::from_secs(30);
// One mono 16 kHz block per tick. Bound startup buffering to five seconds.
const INPUT_BLOCKS: usize = 500;

pub(super) trait Audio: Sized {
    fn open(project: &str, shortcut: &str) -> Result<Self>;
    fn poll(&mut self) -> Result<Option<Input>>;
    fn play(&mut self, pcm: &[i16]) -> Result<()>;
    fn flush(&mut self);
}

pub(super) enum Input {
    Press,
    Samples(Vec<i16>),
    Release,
    Cancel,
}

pub(super) trait Provider: Sized {
    async fn connect() -> Result<Self>;
    async fn send(&mut self, message: Outgoing) -> Result<()>;
    async fn next(&mut self) -> Result<Incoming>;
}

pub(super) enum Outgoing {
    Start,
    Samples(Vec<i16>),
    End,
    Reply { id: String, result: String },
    Finish,
}

pub(super) enum Incoming {
    Samples(Vec<i16>),
    Transcript(String),
    Call { id: String },
    Interrupted,
    Idle,
}

pub(super) async fn listen<P: Provider>(mut audio: impl Audio) -> Result<()> {
    let mut timer = time::interval(POLL);
    timer.set_missed_tick_behavior(MissedTickBehavior::Skip);
    loop {
        timer.tick().await;
        match audio.poll()? {
            Some(Input::Press) => {
                audio.flush();
                while press(&mut audio, &mut timer, P::connect()).await? {}
            }
            Some(Input::Cancel) => audio.flush(),
            _ => {}
        }
    }
}

// One socket per physical press. A new press drops the entire previous
// exchange, so no late transcript, function call or sample can cross over.
async fn press<P: Provider>(
    audio: &mut impl Audio,
    timer: &mut Interval,
    connect: impl Future<Output = Result<P>>,
) -> Result<bool> {
    // The uploader owns the first block while connecting.
    let (capture, mic) = mpsc::channel(INPUT_BLOCKS - 1);
    let mut capture = Some(capture);
    let (speaker, mut playback) = mpsc::channel(2);
    let exchange = exchange(connect, mic, speaker);
    let limit = time::sleep(HOLD_LIMIT);
    tokio::pin!(exchange, limit);
    loop {
        tokio::select! {
            biased;
            () = &mut limit => return Err(if capture.is_some() {
                "voice hold limit reached"
            } else {
                "voice response timed out"
            }.into()),
            _ = timer.tick() => match audio.poll()? {
                Some(Input::Press) if capture.is_none() => {
                    audio.flush();
                    return Ok(true);
                }
                Some(Input::Samples(pcm)) => {
                    if let Some(tx) = &capture && !pcm.is_empty() {
                        tx.try_send(pcm).map_err(|_| "voice input overflow, please repeat")?;
                    }
                }
                Some(Input::Release) if capture.is_some() => {
                    capture = None;
                    // Bound outstanding uploads too, including a stalled write.
                    limit.as_mut().reset(time::Instant::now() + RESPONSE_LIMIT);
                }
                Some(Input::Cancel) => {
                    audio.flush();
                    return Ok(false);
                }
                Some(Input::Press | Input::Release) | None => {}
            },
            Some(pcm) = playback.recv() => audio.play(&pcm)?,
            result = &mut exchange => {
                result?;
                while let Ok(pcm) = playback.try_recv() {
                    audio.play(&pcm)?;
                }
                return Ok(false);
            }
        }
    }
}

async fn exchange<P: Provider>(
    connect: impl Future<Output = Result<P>>,
    mut mic: Receiver<Vec<i16>>,
    speaker: Sender<Vec<i16>>,
) -> Result<()> {
    // A key tap without samples must not open a session or prompt for a key.
    let Some(first) = mic.recv().await else {
        return Ok(());
    };
    let mut provider = timeout(Duration::from_secs(10), connect)
        .await
        .map_err(|_| "voice connection timed out")??;
    provider.send(Outgoing::Start).await?;
    provider.send(Outgoing::Samples(first)).await?;
    while let Some(pcm) = mic.recv().await {
        provider.send(Outgoing::Samples(pcm)).await?;
    }
    provider.send(Outgoing::End).await?;
    respond(&mut provider, speaker).await?;
    timeout(Duration::from_secs(2), provider.send(Outgoing::Finish)).await?
}

async fn respond(provider: &mut impl Provider, speaker: Sender<Vec<i16>>) -> Result<()> {
    let mut transcribed = false;
    let mut call = None;
    let mut answered = false;
    loop {
        match provider.next().await? {
            Incoming::Samples(pcm) => speaker.send(pcm).await?,
            Incoming::Transcript(text) if !transcribed && !text.trim().is_empty() => {
                writeln!(io::stderr(), "Voice test heard {text:?}. No work started.")?;
                transcribed = true;
            }
            Incoming::Call { id } if !answered && call.is_none() => call = Some(id),
            Incoming::Idle if call.is_none() => return Ok(()),
            Incoming::Interrupted => return Err("voice response interrupted".into()),
            _ => return Err("ambiguous voice request, please repeat".into()),
        }
        if transcribed && let Some(id) = call.take() {
            provider
                .send(Outgoing::Reply {
                    id,
                    result: "Voice test succeeded. No work started.".into(),
                })
                .await?;
            answered = true;
        }
    }
}

#[cfg(test)]
mod tests;
