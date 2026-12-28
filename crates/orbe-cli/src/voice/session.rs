//! Keep microphone and playback responsive while a provider call is pending.

use std::io::{self, Write};
use std::pin::pin;
use std::time::Duration;

use futures_util::future::{Fuse, FutureExt};
use tokio::sync::mpsc::{self, Receiver, Sender};
use tokio::sync::oneshot;
use tokio::time::{self, Interval, MissedTickBehavior, timeout};

use super::{Intent, Port, View};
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

pub(super) trait Provider {
    async fn send(&mut self, message: Outgoing) -> Result<()>;
    async fn next(&mut self) -> Result<Incoming>;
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

pub(super) async fn listen<P: Provider, R: Router>(
    mut audio: impl Audio,
    port: &Port,
    connect: impl AsyncFn() -> Result<(P, R)>,
) -> Result<()> {
    let mut timer = time::interval(POLL);
    timer.set_missed_tick_behavior(MissedTickBehavior::Skip);
    loop {
        timer.tick().await;
        match audio.poll()? {
            Some(Input::Press) => {
                audio.flush();
                while press(&mut audio, &mut timer, connect(), port).await? {}
                audio.finished();
            }
            Some(Input::Cancel) => audio.flush(),
            _ => {}
        }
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
    let (mut provider, router) = timeout(Duration::from_secs(10), connect)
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
                Incoming::Samples(pcm) => speaker.send(Playback::Samples(pcm)).await?,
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
    provider.send(Outgoing::Reply { id, response }).await?;
    play(provider, speaker).await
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
            No automatic follow-up. You can ask for progress."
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
