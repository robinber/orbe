//! Keep microphone and playback responsive while a provider call is pending.

use std::io::{self, Write};
use std::pin::pin;
use std::time::Duration;

use futures_util::future::{Fuse, FutureExt};
use orbe_core::TurnId;
use tokio::sync::mpsc::{self, Receiver, Sender};
use tokio::sync::oneshot;
use tokio::time::{self, Interval, MissedTickBehavior, timeout};

use super::{Intent, Port, View};
use crate::Result;

const POLL: Duration = Duration::from_millis(10);
const CONNECT_LIMIT: Duration = Duration::from_secs(10);
const HOLD_LIMIT: Duration = Duration::from_secs(120);
const RESPONSE_LIMIT: Duration = Duration::from_secs(30);
const ANSWER_LIMIT: Duration = Duration::from_secs(120);
// A 280-character excerpt with numbers can take more than 30 seconds to read.
pub(super) const ANNOUNCEMENT_LIMIT: Duration = Duration::from_secs(90);
// One mono 16 kHz block per tick. Bound startup buffering to five seconds.
const INPUT_BLOCKS: usize = 500;

pub(super) trait Audio: Sized {
    fn poll(&mut self) -> Result<Option<Input>>;
    fn can_buffer_speech(&self) -> bool;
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
    Samples(Vec<i16>, Option<TurnId>),
    Limit(Duration),
}

enum End {
    Finished,
    Press { played: bool },
}

pub(super) trait Provider {
    async fn send(&mut self, message: Outgoing) -> Result<()>;
    async fn next(&mut self) -> Result<Incoming>;
}

pub(super) trait Speech {
    async fn stream(self, emit: impl AsyncFnMut(Vec<i16>) -> Result<()>) -> Result<()>;
}

pub(super) trait Router {
    async fn decide(self, transcript: &str) -> Option<Route>;
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Route {
    Live,
    Work,
    Status,
    Replay,
}

pub(super) enum Response {
    Conversation,
    Work(String),
    Status(String),
    Replay(String),
}

#[derive(Debug, thiserror::Error)]
#[error("unexpected second Gemini tool request")]
pub(super) struct DuplicateCall;

pub(super) enum Outgoing {
    Start,
    Samples(Vec<i16>),
    End,
    Reply { id: String, response: Response },
    Finish,
}

pub(super) enum Incoming {
    Samples(Vec<i16>),
    Transcript(String),
    Call { id: String, project: Option<String> },
    Interrupted,
    Idle,
}

pub(super) async fn listen<P: Provider, R: Router, S: Speech>(
    mut audio: impl Audio,
    port: &Port,
    connect: impl AsyncFn() -> Result<(P, R)>,
    read_aloud: impl AsyncFn(&str) -> Result<S>,
) -> Result<()> {
    let mut timer = time::interval(POLL);
    timer.set_missed_tick_behavior(MissedTickBehavior::Skip);
    loop {
        timer.tick().await;
        match audio.poll()? {
            Some(Input::Press) => {}
            Some(Input::Cancel) => {
                audio.flush();
                continue;
            }
            None => {
                let Some((turn, text)) = port.capsule.take_announcement() else {
                    continue;
                };
                match announce(&mut audio, &mut timer, read_aloud(&text), port).await? {
                    End::Finished => continue,
                    End::Press { played: false } => port.reply_ready(Some((turn, text))),
                    End::Press { played: true } => {}
                }
            }
            _ => continue,
        }
        audio.flush();
        while press(&mut audio, &mut timer, connect(), port).await? {}
        audio.finished();
    }
}

// One socket per physical press. A new press drops the entire previous
// exchange, so no late transcript, function call or sample can cross over.
async fn press<P: Provider, R: Router>(
    audio: &mut impl Audio,
    timer: &mut Interval,
    connect: impl Future<Output = Result<(P, R)>>,
    port: &Port,
) -> Result<bool> {
    // The uploader owns the first block while connecting.
    let (capture, mic) = mpsc::channel(INPUT_BLOCKS - 1);
    let (speaker, playback) = mpsc::channel(2);
    let exchange = exchange(connect, mic, speaker, port);
    let end = drive(audio, timer, Some(capture), playback, exchange, port).await?;
    Ok(matches!(end, End::Press { .. }))
}

// An announcement has no microphone, router or path to submit a request.
async fn announce<S: Speech>(
    audio: &mut impl Audio,
    timer: &mut Interval,
    connect: impl Future<Output = Result<S>>,
    port: &Port,
) -> Result<End> {
    let (speaker, playback) = mpsc::channel(2);
    let speech = async {
        let provider = timeout(CONNECT_LIMIT, connect).await??;
        provider
            .stream(async |pcm| {
                speaker.send(Playback::Samples(pcm, None)).await?;
                Ok(())
            })
            .await
    };
    let exchange = async {
        if !matches!(timeout(ANNOUNCEMENT_LIMIT, speech).await, Ok(Ok(()))) {
            // Leave the verified answer available for explicit replay. Do not retry.
            port.reply_ready(None);
            writeln!(io::stderr(), "Could not read the background reply aloud.")?;
        }
        Ok(())
    };
    drive(audio, timer, None, playback, exchange, port).await
}

async fn drive(
    audio: &mut impl Audio,
    timer: &mut Interval,
    mut capture: Option<Sender<Vec<i16>>>,
    mut playback: Receiver<Playback>,
    exchange: impl Future<Output = Result<()>>,
    port: &Port,
) -> Result<End> {
    let mut played = false;
    let announcement = capture.is_none();
    let mut done = false;
    let limit = time::sleep(HOLD_LIMIT);
    tokio::pin!(exchange, limit);
    while !done || !playback.is_empty() {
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
                    return Ok(End::Press { played });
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
                    return Ok(End::Finished);
                }
                Some(Input::Press | Input::Release) | None => {}
            },
            Some(output) = playback.recv(), if !announcement || audio.can_buffer_speech() => match output {
                Playback::Samples(pcm, turn) => {
                    audio.play(&pcm)?;
                    played = true;
                    if let Some(turn) = turn {
                        port.capsule.heard(&turn);
                    }
                }
                Playback::Limit(duration) => limit.as_mut().reset(time::Instant::now() + duration),
            },
            result = &mut exchange, if !done => {
                result?;
                done = true;
            }
        }
    }
    Ok(End::Finished)
}

async fn exchange<P: Provider, R: Router>(
    connect: impl Future<Output = Result<(P, R)>>,
    mut mic: Receiver<Vec<i16>>,
    speaker: Sender<Playback>,
    port: &Port,
) -> Result<()> {
    // A key tap without samples must not open a session or prompt for a key.
    let Some(first) = mic.recv().await else {
        return Ok(());
    };
    let (mut provider, router) = timeout(CONNECT_LIMIT, connect)
        .await
        .map_err(|_| "voice connection timed out")??;
    provider.send(Outgoing::Start).await?;
    provider.send(Outgoing::Samples(first)).await?;
    while let Some(pcm) = mic.recv().await {
        provider.send(Outgoing::Samples(pcm)).await?;
    }
    provider.send(Outgoing::End).await?;
    if let Err(error) = respond(&mut provider, router, &speaker, port).await {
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
    finish(&mut provider).await
}

// Nothing more to receive. A failed close must not cut off playback or stop voice.
async fn finish(provider: &mut impl Provider) -> Result<()> {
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
    router: impl Router,
    speaker: &Sender<Playback>,
    port: &Port,
) -> Result<()> {
    // Start classification at the final transcript, even if the tool call
    // has not arrived yet. Dropping this press cancels both reads.
    let mut router = Some(router);
    let mut decision = pin!(Fuse::terminated());
    let mut request = None;
    let mut call = None;
    while request.is_none() || call.is_none() {
        tokio::select! {
            biased;
            result = &mut decision => request = Some(result),
            event = provider.next() => match event? {
                Incoming::Samples(pcm) => speaker.send(Playback::Samples(pcm, None)).await?,
                Incoming::Transcript(text) if !text.trim().is_empty() => {
                    let router = router.take().ok_or(AMBIGUOUS)?;
                    writeln!(io::stderr(), "Voice heard {text:?}")?;
                    decision.set(async move {
                        let route = router.decide(&text).await;
                        (text, route)
                    }.fuse());
                }
                Incoming::Call { id, project } if call.is_none() => call = Some((id, project)),
                Incoming::Idle if call.is_none() => return Ok(()),
                Incoming::Idle => {}
                Incoming::Interrupted => return Err("voice response interrupted".into()),
                _ => return Err(AMBIGUOUS.into()),
            }
        }
    }
    let (id, project) = call.ok_or(AMBIGUOUS)?;
    let (text, route) = request.ok_or(AMBIGUOUS)?;
    port.superseded.set(false);
    let submit = async |intent| {
        let reply = port.submit(intent, text);
        local_answer(provider, reply, speaker).await
    };
    let response = match route {
        Some(Route::Live) => Response::Conversation,
        Some(Route::Work) => Response::Work(submit(Intent::Ask).await?),
        Some(Route::Status) => {
            Response::Status(submit(Intent::Inspect(View::Status, project)).await?)
        }
        Some(Route::Replay) if project.is_none() => {
            Response::Replay(submit(Intent::Inspect(View::LastAnswer, None)).await?)
        }
        Some(Route::Replay) | None => Response::Status(
            "I could not route this request. Nothing sent. Please rephrase.".into(),
        ),
    };
    if port.superseded.get() {
        return Ok(());
    }
    let turn = match &response {
        Response::Work(text) | Response::Replay(text) => port.capsule.matching_reply(text),
        Response::Status(_) | Response::Conversation => None,
    };
    provider.send(Outgoing::Reply { id, response }).await?;
    play(provider, speaker, turn).await
}

async fn local_answer(
    provider: &mut impl Provider,
    reply: oneshot::Receiver<String>,
    speaker: &Sender<Playback>,
) -> Result<String> {
    speaker
        .send(Playback::Limit(ANSWER_LIMIT + RESPONSE_LIMIT))
        .await?;
    let result = match timeout(ANSWER_LIMIT, wait(provider, reply, speaker)).await {
        Ok(result) => {
            result?.unwrap_or_else(|| "Orbe is busy. Nothing sent. Please repeat.".into())
        }
        Err(_) => "The two-minute voice wait expired. No final answer yet. \
            You can ask for progress."
            .into(),
    };
    speaker.send(Playback::Limit(RESPONSE_LIMIT)).await?;
    Ok(result)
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
                Incoming::Samples(pcm) => speaker.send(Playback::Samples(pcm, None)).await?,
                Incoming::Idle => {}
                _ => return Err(AMBIGUOUS.into()),
            },
            text = &mut reply => return Ok(text.ok()),
        }
    }
}

async fn play(
    provider: &mut impl Provider,
    speaker: &Sender<Playback>,
    mut turn: Option<TurnId>,
) -> Result<()> {
    loop {
        match provider.next().await? {
            Incoming::Samples(pcm) => speaker.send(Playback::Samples(pcm, turn.take())).await?,
            Incoming::Idle => return Ok(()),
            _ => return Err(AMBIGUOUS.into()),
        }
    }
}

#[cfg(test)]
mod tests;
