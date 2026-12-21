//! Keep microphone and playback responsive while a provider call is pending.

use std::io::{self, Write};
use std::time::Duration;

use tokio::sync::mpsc::{self, Receiver, Sender};
use tokio::sync::oneshot;
use tokio::time::{self, Interval, MissedTickBehavior, timeout};

use super::{Intent, Port};
use crate::Result;

const POLL: Duration = Duration::from_millis(10);
const HOLD_LIMIT: Duration = Duration::from_secs(120);
const RESPONSE_LIMIT: Duration = Duration::from_secs(30);
const ANSWER_LIMIT: Duration = Duration::from_secs(120);
// One mono 16 kHz block per tick. Bound startup buffering to five seconds.
const INPUT_BLOCKS: usize = 500;

pub(super) trait Audio: Sized {
    fn poll(&mut self) -> Result<Option<Input>>;
    fn play(&mut self, pcm: &[i16]) -> Result<()>;
    fn flush(&mut self);
    fn finished(&mut self);
}

pub(super) enum Input {
    Press,
    Samples(Vec<i16>),
    Release,
    Cancel,
}

enum Playback {
    Samples(Vec<i16>),
    Limit(Duration),
}

pub(super) trait Provider: Sized {
    async fn connect() -> Result<Self>;
    async fn send(&mut self, message: Outgoing) -> Result<()>;
    async fn next(&mut self) -> Result<Incoming>;
}

#[derive(Debug, thiserror::Error)]
#[error("unexpected second Gemini tool request")]
pub(super) struct DuplicateCall;

pub(super) enum Outgoing {
    Start,
    Samples(Vec<i16>),
    End,
    Reply {
        id: String,
        intent: Intent,
        result: String,
    },
    Finish,
}

pub(super) enum Incoming {
    Samples(Vec<i16>),
    Transcript(String),
    Call { id: String, intent: Intent },
    Interrupted,
    Idle,
}

pub(super) async fn listen<P: Provider>(mut audio: impl Audio, port: &Port) -> Result<()> {
    let mut timer = time::interval(POLL);
    timer.set_missed_tick_behavior(MissedTickBehavior::Skip);
    loop {
        timer.tick().await;
        match audio.poll()? {
            Some(Input::Press) => {
                audio.flush();
                while press(&mut audio, &mut timer, P::connect(), port).await? {}
                audio.finished();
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
    port: &Port,
) -> Result<bool> {
    // The uploader owns the first block while connecting.
    let (capture, mic) = mpsc::channel(INPUT_BLOCKS - 1);
    let mut capture = Some(capture);
    let (speaker, mut playback) = mpsc::channel(2);
    let exchange = exchange(connect, mic, speaker, port);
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
            Some(output) = playback.recv() => match output {
                Playback::Samples(pcm) => audio.play(&pcm)?,
                Playback::Limit(duration) => limit.as_mut().reset(time::Instant::now() + duration),
            },
            result = &mut exchange => {
                result?;
                while let Ok(output) = playback.try_recv() {
                    if let Playback::Samples(pcm) = output {
                        audio.play(&pcm)?;
                    }
                }
                return Ok(false);
            }
        }
    }
}

async fn exchange<P: Provider>(
    connect: impl Future<Output = Result<P>>,
    mut mic: Receiver<Vec<i16>>,
    speaker: Sender<Playback>,
    port: &Port,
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
    if let Err(error) = respond(&mut provider, &speaker, port).await {
        if error.is::<DuplicateCall>() {
            // Drop this socket without a second action. The next press starts fresh.
            writeln!(
                io::stderr(),
                "Voice stopped this reply after a duplicate tool request."
            )?;
            return Ok(());
        }
        return Err(error);
    }
    // Nothing more to receive. A failed close must not cut off playback or stop voice.
    let close = timeout(Duration::from_secs(2), provider.send(Outgoing::Finish)).await;
    if !matches!(close, Ok(Ok(()))) {
        writeln!(
            io::stderr(),
            "Gemini did not confirm the end of this reply."
        )?;
    }
    Ok(())
}

const AMBIGUOUS: &str = "ambiguous voice request, please repeat";

async fn respond(
    provider: &mut impl Provider,
    speaker: &Sender<Playback>,
    port: &Port,
) -> Result<()> {
    let mut transcript = None;
    let mut call = None;
    while transcript.is_none() || call.is_none() {
        match provider.next().await? {
            Incoming::Samples(pcm) => speaker.send(Playback::Samples(pcm)).await?,
            Incoming::Transcript(text) if transcript.is_none() && !text.trim().is_empty() => {
                writeln!(io::stderr(), "Voice heard {text:?}")?;
                transcript = Some(text);
            }
            Incoming::Call { id, intent } if call.is_none() => call = Some((id, intent)),
            Incoming::Idle if call.is_none() => return Ok(()),
            Incoming::Idle => {}
            Incoming::Interrupted => return Err("voice response interrupted".into()),
            _ => return Err(AMBIGUOUS.into()),
        }
    }

    let (id, intent) = call.ok_or(AMBIGUOUS)?;
    let reply = port.submit(intent.clone(), transcript.ok_or(AMBIGUOUS)?);
    speaker
        .send(Playback::Limit(ANSWER_LIMIT + RESPONSE_LIMIT))
        .await?;
    let result = match timeout(ANSWER_LIMIT, wait(provider, reply, speaker)).await {
        Ok(result) => {
            result?.unwrap_or_else(|| "Orbe is busy. Nothing sent. Please repeat.".into())
        }
        Err(_) => "The two-minute voice wait expired. No final answer yet. \
            No automatic follow-up. You can ask for progress."
            .into(),
    };
    speaker.send(Playback::Limit(RESPONSE_LIMIT)).await?;
    if port.superseded.get() {
        return Ok(());
    }
    provider
        .send(Outgoing::Reply { id, intent, result })
        .await?;
    play(provider, speaker).await
}

// Keep watching the socket while waiting. A closed connection or a second
// call drops the receiver, invalidating a request the terminal hasn't taken.
async fn wait(
    provider: &mut impl Provider,
    mut reply: oneshot::Receiver<String>,
    speaker: &Sender<Playback>,
) -> Result<Option<String>> {
    loop {
        tokio::select! {
            biased;
            event = provider.next() => match event? {
                Incoming::Samples(pcm) => speaker.send(Playback::Samples(pcm)).await?,
                Incoming::Idle => {}
                _ => return Err(AMBIGUOUS.into()),
            },
            text = &mut reply => return Ok(text.ok()),
        }
    }
}

async fn play(provider: &mut impl Provider, speaker: &Sender<Playback>) -> Result<()> {
    loop {
        match provider.next().await? {
            Incoming::Samples(pcm) => speaker.send(Playback::Samples(pcm)).await?,
            Incoming::Idle => return Ok(()),
            _ => return Err(AMBIGUOUS.into()),
        }
    }
}

#[cfg(test)]
mod tests;
