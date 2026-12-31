//! Keep microphone and playback responsive while a provider call is pending.

use std::io::{self, Write};
use std::pin::pin;
use std::time::Duration;

use futures_util::future::{Fuse, FutureExt};
use orbe_core::TurnId;
use tokio::sync::mpsc::{self, Receiver, Sender};
use tokio::sync::{oneshot, watch};
use tokio::time::{self, Interval, MissedTickBehavior, timeout};

use super::answer::{Answer, Outcome};
use super::dialogue::{self, Dialogue, Exchange};
use super::search::{Question, Requirement};
use super::{Intent, Port, View};
use crate::Result;
use crate::capsule::Announcement;

mod dispatch;
#[cfg(test)]
pub(super) use dispatch::Gate;
pub(super) use dispatch::{Heard, Live, converse};

const POLL: Duration = Duration::from_millis(10);
// Poll gently while idle (still well under the 750 ms sleep/disconnect watchdog);
// hotkeys and new announcements wake listen() immediately.
const IDLE_POLL: Duration = Duration::from_millis(250);
const CONNECT_LIMIT: Duration = Duration::from_secs(10);
const HOLD_LIMIT: Duration = Duration::from_secs(120);
const RESPONSE_LIMIT: Duration = Duration::from_secs(30);
const ANSWER_LIMIT: Duration = Duration::from_secs(120);
// Allow the full 15-second output ring and the device tail to drain.
const DRAIN_LIMIT: Duration = Duration::from_secs(20);
// A 280-character excerpt with numbers can take more than 30 seconds to read.
pub(super) const ANNOUNCEMENT_LIMIT: Duration = Duration::from_secs(90);
// A detailed answer the user asked for. A press cuts it short.
const REPLY_LIMIT: Duration = Duration::from_secs(240);
// One mono 16 kHz 40 ms block per capture chunk. Bound startup buffering to 20 seconds.
const INPUT_BLOCKS: usize = 500;

pub(super) trait Audio: Sized {
    fn poll(&mut self) -> Result<Option<Input>>;
    fn idle(&self) -> bool {
        false
    }
    fn set_busy(&mut self, _busy: bool) {}
    fn wait_wake(&self) -> impl Future<Output = ()> {
        std::future::pending()
    }
    fn can_buffer_speech(&self) -> bool;
    fn speaking(&self) -> bool;
    fn play(&mut self, pcm: &[i16]) -> Result<()>;
    fn finish_speech(&mut self) -> Result<()> {
        Ok(())
    }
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
    Complete(TurnId),
}

enum End {
    Finished { played: bool },
    Cancelled { played: bool },
    Deferred,
    Press { played: bool, drained: bool },
}

pub(super) trait Provider {
    async fn send(&mut self, message: Outgoing) -> Result<()>;
    async fn next(&mut self) -> Result<Incoming>;
}

pub(super) trait Speech {
    async fn stream(self, emit: impl AsyncFnMut(Vec<i16>) -> Result<()>) -> Result<()>;
}

pub(super) trait Router {
    async fn decide(self, transcript: &str, recent: &[Exchange]) -> Option<Route>;
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Route {
    Live,
    Work,
    FollowUp,
    Status,
    Replay,
    AuditResult,
    PendingResult,
    Lookup { linked: bool, named: bool },
    Verify { linked: bool, named: bool },
    Offline { linked: bool },
    Conflict,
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

/// Fatal voice configuration, credential or billing error that disables voice mode.
#[derive(Debug, thiserror::Error)]
#[error("{0}")]
pub(super) struct Fatal(pub(super) &'static str);

#[derive(Debug, thiserror::Error)]
#[error(transparent)]
struct AudioFault(Box<dyn std::error::Error>);

fn is_fatal(error: &(dyn std::error::Error + 'static)) -> bool {
    error.is::<Fatal>() || error.is::<AudioFault>()
}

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
    Spoken(String),
    Call {
        id: String,
        project: Option<String>,
        source: Option<String>,
        subject: Option<String>,
    },
    Interrupted,
    Idle,
}

// Read exactly one item on the output channel. A user press can preempt even
// the read-only evidence check, before a speech connection has been opened.
enum Reading {
    Foreground(Answer),
    Notice(&'static str),
    Search(String),
    Background(Announcement),
}

impl Reading {
    fn available(port: &Port) -> bool {
        if port.capsule.ready_for_notice() && port.search.notice.get().is_some() {
            return true;
        }
        if !port.capsule.can_announce() {
            return false;
        }
        port.has_foreground() || port.search.has_announcement() || port.capsule.has_announcement()
    }

    fn take(port: &Port) -> Option<Self> {
        if port.capsule.ready_for_notice()
            && let Some(message) = port.search.notice.take()
        {
            return Some(Self::Notice(message));
        }
        if !port.capsule.can_announce() {
            return None;
        }
        if let Some(answer) = port.foreground.take() {
            if let Some(turn) = &answer.turn {
                port.capsule.claim(turn);
            }
            return Some(Self::Foreground(answer));
        }
        if port.capsule.take_web_dismissed() {
            port.search.announcement.take();
        }
        port.search
            .announcement
            .take()
            .map(Self::Search)
            .or_else(|| port.capsule.take_announcement().map(Self::Background))
    }

    fn turn(&self) -> Option<&TurnId> {
        match self {
            Self::Foreground(answer) => answer.turn.as_ref(),
            Self::Background(announcement) => Some(announcement.turn()),
            _ => None,
        }
    }

    async fn text(&self, port: &Port) -> Result<String> {
        match self {
            Self::Foreground(answer) => Ok(answer.message.clone()),
            Self::Notice(text) => Ok((*text).to_owned()),
            Self::Search(text) => Ok(text.clone()),
            Self::Background(Announcement::Reply(_, text)) => {
                Ok(format!("Réponse de Codex. {text}"))
            }
            Self::Background(Announcement::Report(id)) => {
                let result = port
                    .submit(
                        Intent::Inspect(View::Report(id.clone()), None),
                        String::new(),
                    )
                    .await?;
                if result.turn.as_ref() != Some(id) {
                    return Err("report evidence unavailable".into());
                }
                Ok(result.message)
            }
        }
    }

    fn defer(self, port: &Port) {
        match self {
            Self::Foreground(answer) => port.set_foreground(Some(answer)),
            Self::Notice(message) => port.set_notice(Some(message)),
            Self::Search(text) => {
                port.search.announcement.set(Some(text));
                port.capsule.wake_reading();
            }
            Self::Background(item) => port.capsule.defer(item),
        }
    }

    fn defer_for_press(self, port: &Port) {
        // A new physical press supersedes any unplayed foreground notice from
        // the previous turn, while preserving unheard answers and reports.
        if !matches!(self, Self::Notice(_)) {
            self.defer(port);
        }
    }
}

pub(super) async fn listen<P: Provider, R: Router, S: Speech>(
    mut audio: impl Audio,
    port: &Port,
    connect: impl AsyncFn(&[Exchange]) -> Result<(P, R)>,
    read_aloud: impl AsyncFn(&str) -> Result<S>,
) -> Result<()> {
    let mut dialogue = Dialogue::default();
    let mut timer = time::interval(POLL);
    timer.set_missed_tick_behavior(MissedTickBehavior::Skip);
    loop {
        if audio.idle() {
            let reading = port.capsule.reading_ready.notified();
            tokio::pin!(reading);
            reading.as_mut().enable();
            if !Reading::available(port) {
                tokio::select! {
                    biased;
                    () = audio.wait_wake() => {}
                    () = &mut reading => {}
                    () = time::sleep(IDLE_POLL) => {}
                }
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
            None => {
                let Some(reading) = Reading::take(port) else {
                    continue;
                };
                let connect = async {
                    let text = reading.text(port).await?;
                    read_aloud(&text).await
                };
                match announce(&mut audio, &mut timer, connect, port, reading.turn()).await? {
                    End::Finished { .. } | End::Cancelled { .. } => continue,
                    End::Deferred => {
                        reading.defer(port);
                        continue;
                    }
                    End::Press { played: false, .. } => reading.defer_for_press(port),
                    End::Press { played: true, .. } => {}
                }
            }
            _ => continue,
        }
        audio.flush();
        loop {
            match press(&mut audio, &mut timer, &connect, port, &mut dialogue).await {
                Ok(true) => {}
                Ok(false) => break,
                Err(error) if is_fatal(&*error) => return Err(error),
                Err(error) => {
                    audio.flush();
                    port.capsule.voice_failed();
                    let _ = writeln!(
                        io::stderr(),
                        "Voice press failed ({error}). Ready for the next request."
                    );
                    break;
                }
            }
        }
        audio.finished();
    }
}

// One socket per physical press. A new press drops the entire previous
// exchange, so no late transcript, function call or sample can cross over.
async fn press<P: Provider, R: Router>(
    audio: &mut impl Audio,
    timer: &mut Interval,
    connect: impl AsyncFnOnce(&[Exchange]) -> Result<(P, R)>,
    port: &Port,
    dialogue: &mut Dialogue,
) -> Result<bool> {
    // The uploader owns the first block while connecting.
    let (capture, mic) = mpsc::channel(INPUT_BLOCKS - 1);
    let (speaker, playback) = mpsc::channel(2);
    let (deadline_tx, deadline_rx) = watch::channel(None::<Duration>);
    let mut pending = None;
    let recent = dialogue.recent();
    let exchange = exchange(
        connect(recent),
        mic,
        speaker,
        deadline_tx,
        port,
        recent,
        &mut pending,
    );
    let end = drive(
        audio,
        timer,
        Some(capture),
        playback,
        Some(deadline_rx),
        exchange,
        port,
    )
    .await?;
    if let Some(mut entry) = pending
        && !matches!(end, End::Press { played: false, .. })
    {
        if !matches!(end, End::Finished { .. } | End::Press { drained: true, .. }) {
            entry.reply = None;
        }
        dialogue.record(entry);
    }
    Ok(matches!(end, End::Press { .. }))
}

// An announcement has no microphone and cannot dispatch new work.
async fn announce<S: Speech>(
    audio: &mut impl Audio,
    timer: &mut Interval,
    connect: impl Future<Output = Result<S>>,
    port: &Port,
    turn: Option<&TurnId>,
) -> Result<End> {
    let (speaker, playback) = mpsc::channel(2);
    audio.set_busy(true);
    let speech = async {
        let provider = timeout(CONNECT_LIMIT, connect).await??;
        let mut played = false;
        provider
            .stream(async |pcm| {
                if !pcm.is_empty() {
                    let started = if played { None } else { turn.cloned() };
                    speaker.send(Playback::Samples(pcm, started)).await?;
                    played = true;
                }
                Ok(())
            })
            .await?;
        if !played {
            return Err("speech stream contained no audio".into());
        }
        if let Some(turn) = turn {
            speaker.send(Playback::Complete(turn.clone())).await?;
        }
        Result::Ok(())
    };
    let exchange = async {
        if !matches!(timeout(ANNOUNCEMENT_LIMIT, speech).await, Ok(Ok(()))) {
            // Leave the verified answer available for explicit replay. Do not retry.
            if turn.is_some() {
                port.capsule.read_failed();
            }
            writeln!(io::stderr(), "Could not read the background reply aloud.")?;
        }
        Ok(())
    };
    let result = drive(audio, timer, None, playback, None, exchange, port).await;
    audio.set_busy(false);
    result
}

async fn next_deadline(
    deadline: &mut Option<watch::Receiver<Option<Duration>>>,
) -> Option<Duration> {
    let rx = deadline.as_mut()?;
    if rx.changed().await.is_ok() {
        *rx.borrow_and_update()
    } else {
        *deadline = None;
        None
    }
}

async fn drive(
    audio: &mut impl Audio,
    timer: &mut Interval,
    mut capture: Option<Sender<Vec<i16>>>,
    mut playback: Receiver<Playback>,
    mut deadline: Option<watch::Receiver<Option<Duration>>>,
    exchange: impl Future<Output = Result<()>>,
    port: &Port,
) -> Result<End> {
    let mut played = false;
    let announcement = capture.is_none();
    let mut done = false;
    let mut finalized = false;
    let mut complete = None;
    let mut speech_cap = None;
    let limit = time::sleep(HOLD_LIMIT);
    tokio::pin!(exchange, limit);
    // A socket can finish while the output device still has seconds of speech queued.
    while !done || !playback.is_empty() || audio.speaking() {
        if done && playback.is_empty() && !finalized {
            if played {
                audio.finish_speech().map_err(AudioFault)?;
            }
            finalized = true;
        }
        // poll() may flush the device as soon as it sees a press.
        let drained = playback.is_empty() && !audio.speaking();
        tokio::select! {
            biased;
            () = &mut limit => return Err(if done {
                AudioFault("voice playback did not drain".into()).into()
            } else if capture.is_some() {
                "voice hold limit reached".into()
            } else {
                "voice response timed out".into()
            }),
            duration = next_deadline(&mut deadline), if deadline.is_some() => {
                if let Some(duration) = duration {
                    speech_cap = None;
                    limit.as_mut().reset(time::Instant::now() + duration);
                }
            }
            _ = timer.tick() => match audio.poll().map_err(AudioFault)? {
                Some(Input::Press) if capture.is_none() => {
                    if drained && let Some(turn) = complete {
                        port.drained(turn);
                    }
                    audio.flush();
                    return Ok(End::Press { played, drained });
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
                    return Ok(End::Cancelled { played });
                }
                Some(Input::Press | Input::Release) | None => {}
            },
            Some(output) = playback.recv(), if audio.can_buffer_speech() => match output {
                Playback::Samples(pcm, turn) => {
                    if announcement && !played && turn.is_some() && port.capsule.awaiting_decision() {
                        return Ok(End::Deferred);
                    }
                    audio.play(&pcm).map_err(AudioFault)?;
                    played = true;
                    if !announcement && !done {
                        // Paced long Live replies need time to stream, bounded by REPLY_LIMIT.
                        let now = time::Instant::now();
                        let cap = *speech_cap.get_or_insert(now + REPLY_LIMIT);
                        let target = (now + RESPONSE_LIMIT).min(cap);
                        if target > limit.deadline() {
                            limit.as_mut().reset(target);
                        }
                    }
                    if let Some(turn) = turn {
                        port.capsule.started(&turn);
                    }
                }
                Playback::Complete(turn) => complete = Some(turn),
            },
            result = &mut exchange, if !done => {
                result?;
                done = true;
                limit.as_mut().reset(time::Instant::now() + DRAIN_LIMIT);
            }
        }
    }
    if let Some(turn) = complete {
        port.drained(turn);
    }
    Ok(End::Finished { played })
}

async fn exchange<P: Provider, R: Router>(
    connect: impl Future<Output = Result<(P, R)>>,
    mut mic: Receiver<Vec<i16>>,
    speaker: Sender<Playback>,
    deadline: watch::Sender<Option<Duration>>,
    port: &Port,
    recent: &[Exchange],
    pending: &mut Option<Exchange>,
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
    match respond(
        &mut provider,
        router,
        &speaker,
        &deadline,
        port,
        recent,
        pending,
    )
    .await
    {
        Ok(false) => return Ok(()),
        Ok(true) => {}
        Err(error) if error.is::<DuplicateCall>() => {
            if pending.as_ref().is_some_and(|entry| !entry.from_tool) {
                port.set_notice(Some(REPEAT));
            }
            // Drop this socket without a second action. The next press starts fresh.
            writeln!(
                io::stderr(),
                "Voice stopped this reply after a duplicate tool request."
            )?;
            return Ok(());
        }
        Err(error) => return Err(error),
    }
    // Closing the socket and draining queued audio must not race the response deadline.
    deadline.send_replace(Some(DRAIN_LIMIT));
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

const REPEAT: &str = "Peux-tu reformuler ta demande ? Je n’ai rien envoyé.";
const AMBIGUOUS: &str = "ambiguous voice request, please repeat";

struct Routed {
    id: Option<String>,
    project: Option<String>,
    source: Option<String>,
    subject: Option<String>,
    text: String,
    route: Option<Route>,
}

async fn classify(
    provider: &mut impl Provider,
    router: impl Router,
    speaker: &Sender<Playback>,
    recent: &[Exchange],
    pending: &mut Option<Exchange>,
) -> Result<Option<Routed>> {
    // Start classification at the final transcript, even if the tool call
    // has not arrived yet. Dropping this press cancels both reads.
    let mut router = Some(router);
    let mut decision = pin!(Fuse::terminated());
    let mut request = None;
    let mut call = None;
    let mut spoken = None;
    let mut early = Vec::new();
    let mut overflow = false;
    let mut audio = false;
    let mut direct = false;
    while request.is_none() || (!direct && call.is_none()) {
        tokio::select! {
            biased;
            result = &mut decision => {
                let (text, route): (String, _) = result;
                if !overflow && call.is_none() && route == Some(Route::Live) {
                    *pending = Some(Exchange::new(&text));
                    if !early.is_empty() {
                        speaker.send(Playback::Samples(std::mem::take(&mut early), None)).await?;
                    }
                }
                request = Some((text, route));
            }
            event = provider.next(), if !direct && (call.is_none() || router.is_some()) => match event? {
                Incoming::Samples(pcm) => {
                    audio |= !pcm.is_empty();
                    if pending.is_some() {
                        speaker.send(Playback::Samples(pcm, None)).await?;
                    } else if request.is_none() {
                        // At most five seconds of speculative 24 kHz mono speech.
                        if pcm.len() > 5 * 24_000 - early.len() {
                            early.clear();
                            overflow = true;
                        } else if !overflow {
                            early.extend(pcm);
                        }
                    }
                }
                Incoming::Spoken(text) if call.is_none() => spoken = Some(text),
                Incoming::Transcript(text) if !text.trim().is_empty() => {
                    let router = router.take().ok_or(AMBIGUOUS)?;
                    writeln!(io::stderr(), "Voice heard {text:?}")?;
                    decision.set(async move {
                        let route = router.decide(&text, recent).await;
                        (text, route)
                    }.fuse());
                }
                Incoming::Call { id, project, source, subject } if call.is_none() => {
                    *pending = None;
                    call = Some((id, project, source, subject));
                }
                Incoming::Idle if call.is_none() => {
                    // Wait for classification even if a direct answer finishes first.
                    // A status update must not displace the conversation topic.
                    if router.is_some() {
                        *pending = None;
                        return Ok(None);
                    }
                    direct = true;
                }
                Incoming::Idle => {}
                Incoming::Interrupted => return Err("voice response interrupted".into()),
                _ => return Err(AMBIGUOUS.into()),
            }
        }
    }
    let (text, route) = request.ok_or(AMBIGUOUS)?;
    let (id, project, source, subject) = match call {
        Some((id, project, source, subject)) => (Some(id), project, source, subject),
        None if route == Some(Route::Live) && audio && !overflow => {
            if let (Some(entry), Some(text)) = (pending, spoken) {
                entry.spoken(&text);
            }
            return Ok(None);
        }
        None => {
            *pending = None;
            (None, None, None, None)
        }
    };
    Ok(Some(Routed {
        id,
        project,
        source,
        subject,
        text,
        route,
    }))
}

fn lookup(port: &Port, mut question: Question, linked: bool, recent: &[Exchange]) {
    if linked {
        let subject = question.subject.as_deref().filter(|value| {
            value.chars().count() <= 60
                && value.split_whitespace().count() <= 5
                && value
                    .chars()
                    .all(|c| c.is_alphanumeric() || matches!(c, ' ' | '-' | '’' | '\''))
                && dialogue::public_subject(recent, value)
        });
        if subject.is_none() {
            port.set_notice(Some("Quel sujet public dois-je vérifier ?"));
            return;
        }
    } else {
        question.subject = None;
    }
    port.lookup(question);
}

// A separate speech request reads the verified excerpt. Ignore all Live output.
async fn verify(
    port: &Port,
    deadline: &watch::Sender<Option<Duration>>,
    text: String,
    source: Requirement,
    linked: bool,
    recent: &[Exchange],
) {
    if linked && recent.is_empty() {
        port.set_notice(Some("Quel sujet dois-je demander à Codex de vérifier ?"));
        return;
    }
    let intent = Intent::Verify(
        linked.then(|| dialogue::context(recent).to_string()),
        source,
    );
    deadline.send_replace(Some(ANSWER_LIMIT + RESPONSE_LIMIT));
    let notice = match timeout(ANSWER_LIMIT, port.submit(intent, text)).await {
        Ok(Ok(reply)) if reply.turn.is_some() => None,
        Ok(Ok(reply)) => Some(match reply.outcome {
            Outcome::Approval => "Codex attend ta décision dans la capsule Orbe.",
            Outcome::Refused => "Codex a refusé la demande. Aucun tour n’a démarré.",
            Outcome::Blocked => "Codex est occupé. La demande n’a pas été envoyée.",
            Outcome::Failed => "Codex n’a pas terminé la demande.",
            Outcome::Unverified | Outcome::Other => {
                "Codex n’a pas pu confirmer cette réponse avec une source."
            }
        }),
        Ok(Err(_)) => Some(
            "Codex s’est déconnecté. Orbe vérifie si ta demande est arrivée. Ne la répète pas encore.",
        ),
        Err(_) => Some("Codex n’a pas encore donné de réponse vérifiée."),
    };
    if notice.is_some() {
        port.set_notice(notice);
    }
}

// Foreground notices remain audible while a decision pauses background speech.
// The dispatch path rechecks the live turn before an actual send.
fn notice(port: &Port, route: Option<Route>) -> Option<&'static str> {
    match route? {
        Route::Work | Route::FollowUp | Route::Offline { .. } | Route::Verify { .. }
            if port.capsule.busy() =>
        {
            Some(if port.capsule.offline() {
                "Codex se reconnecte. La nouvelle demande n’a pas été envoyée."
            } else {
                "Codex est occupé. La nouvelle demande n’a pas été envoyée."
            })
        }
        Route::Status if port.capsule.awaiting_decision() => {
            Some("Codex attend ta décision dans la capsule Orbe.")
        }
        Route::Conflict => {
            Some("Dois-je vérifier cette information en ligne ou répondre sans recherche ?")
        }
        _ => None,
    }
}

async fn inspect(
    port: &Port,
    route: Route,
    project: Option<String>,
    text: String,
) -> Option<String> {
    let view = match route {
        Route::AuditResult => View::Audit,
        Route::PendingResult => View::Pending,
        _ => View::Status,
    };
    let answer = timeout(
        Duration::from_secs(22),
        port.submit(Intent::Inspect(view, project), text),
    )
    .await;
    match answer {
        Ok(Ok(reply)) if reply.speech => {
            port.set_foreground(Some(reply));
            None
        }
        Ok(Ok(reply)) => Some(reply.message),
        _ => {
            port.set_notice(Some("Je n’ai pas pu vérifier cette demande."));
            None
        }
    }
}

fn work_intent(route: Option<Route>, recent: &[Exchange]) -> Intent {
    match route {
        Some(Route::Offline { linked }) => {
            Intent::Offline(linked.then(|| dialogue::context(recent).to_string()))
        }
        Some(Route::FollowUp) => Intent::FollowUp(dialogue::context(recent).to_string()),
        _ => Intent::Ask,
    }
}

// Web answers bypass Live entirely. Closing the socket cannot cancel an accepted search.
async fn respond(
    provider: &mut impl Provider,
    router: impl Router,
    speaker: &Sender<Playback>,
    deadline: &watch::Sender<Option<Duration>>,
    port: &Port,
    recent: &[Exchange],
    pending: &mut Option<Exchange>,
) -> Result<bool> {
    let Some(request) = classify(provider, router, speaker, recent, pending).await? else {
        return Ok(true);
    };
    let Routed {
        id,
        project,
        source,
        subject,
        text,
        route,
    } = request;
    port.superseded.set(false);
    if let Some(message) = notice(port, route) {
        port.set_notice(Some(message));
        return Ok(false);
    }
    let entry = Exchange::new(&text);
    let narrate = !matches!(route, Some(Route::Replay | Route::Offline { .. }));
    let mut submit = async |intent, text| {
        let reply = port.submit(intent, text);
        local_answer(provider, reply, speaker, deadline, narrate).await
    };
    let mut turn = None;
    let response = match route {
        Some(Route::Lookup { linked, named }) => {
            let question = Question {
                text,
                subject,
                source: Requirement::new(named, source.as_deref()),
            };
            lookup(port, question, linked, recent);
            return Ok(false);
        }
        Some(Route::Verify { linked, named }) => {
            let source = Requirement::new(named, source.as_deref());
            verify(port, deadline, text, source, linked, recent).await;
            return Ok(false);
        }
        Some(Route::Status) if id.is_none() && !port.capsule.has_results() => {
            port.set_notice(Some(REPEAT));
            return Ok(true);
        }
        Some(route @ (Route::AuditResult | Route::PendingResult | Route::Status)) => {
            let Some(status) = inspect(port, route, project, text).await else {
                return Ok(false);
            };
            if id.is_none() {
                port.set_notice(Some(REPEAT));
                return Ok(false);
            }
            Response::Status(status)
        }
        _ if id.is_none() => {
            port.set_notice(Some(REPEAT));
            return Ok(true);
        }
        Some(Route::Live) => Response::Conversation,
        Some(Route::FollowUp | Route::Offline { linked: true }) if recent.is_empty() => {
            Response::Status("The reference is missing. Please specify it. Nothing sent.".into())
        }
        Some(Route::Work | Route::FollowUp | Route::Offline { .. }) => {
            let answer = submit(work_intent(route, recent), text).await?;
            if answer.turn.is_some() {
                turn = answer.turn;
                Response::Work(answer.message)
            } else if matches!(route, Some(Route::Offline { .. }))
                && answer.outcome == Outcome::Unverified
            {
                port.set_notice(Some(
                    "Je n’ai pas de réponse confirmée hors ligne de Codex.",
                ));
                return Ok(false);
            } else {
                Response::Status(answer.message)
            }
        }
        Some(Route::Replay) if project.is_none() => {
            let answer = submit(Intent::Inspect(View::LastAnswer, None), text).await?;
            if answer.turn.is_none() {
                port.set_notice(Some("Je n’ai pas de réponse confirmée de Codex à relire."));
                return Ok(false);
            }
            turn = answer.turn;
            Response::Replay(answer.message)
        }
        Some(Route::Replay | Route::Conflict) | None => {
            port.set_notice(Some(REPEAT));
            return Ok(false);
        }
    };
    if port.superseded.get() {
        return Ok(false);
    }
    let id = id.ok_or(AMBIGUOUS)?;
    relay(provider, speaker, id, response, turn, entry, pending).await?;
    Ok(true)
}

async fn relay(
    provider: &mut impl Provider,
    speaker: &Sender<Playback>,
    id: String,
    response: Response,
    turn: Option<TurnId>,
    mut entry: Exchange,
    pending: &mut Option<Exchange>,
) -> Result<()> {
    if matches!(response, Response::Work(_) | Response::Replay(_)) {
        entry.tool();
    }
    let remember = !matches!(response, Response::Status(_));
    provider.send(Outgoing::Reply { id, response }).await?;
    if remember {
        *pending = Some(entry);
    }
    play(provider, speaker, turn, pending.as_mut()).await
}

async fn local_answer(
    provider: &mut impl Provider,
    reply: oneshot::Receiver<Answer>,
    speaker: &Sender<Playback>,
    deadline: &watch::Sender<Option<Duration>>,
    narrate: bool,
) -> Result<Answer> {
    deadline.send_replace(Some(ANSWER_LIMIT + RESPONSE_LIMIT));
    let result = match timeout(
        ANSWER_LIMIT,
        wait(provider, reply, narrate.then_some(speaker)),
    )
    .await
    {
        Ok(result) => result?.unwrap_or_else(|| {
            Answer::notice(
                "Codex disconnected. Orbe is checking whether it received the request. \
                Do not repeat it yet.",
            )
        }),
        Err(_) => Answer::notice(
            "The two-minute voice wait expired. No final answer yet. \
            You can ask for progress.",
        ),
    };
    deadline.send_replace(Some(RESPONSE_LIMIT));
    Ok(result)
}

// Keep watching the socket while waiting. A closed connection or a second
// call drops the receiver, invalidating a request the terminal hasn't taken.
async fn wait(
    provider: &mut impl Provider,
    mut reply: oneshot::Receiver<Answer>,
    speaker: Option<&Sender<Playback>>,
) -> Result<Option<Answer>> {
    loop {
        tokio::select! {
            biased;
            event = provider.next() => match event? {
                Incoming::Samples(pcm) => if let Some(speaker) = speaker {
                    speaker.send(Playback::Samples(pcm, None)).await?;
                },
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
    turn: Option<TurnId>,
    entry: Option<&mut Exchange>,
) -> Result<()> {
    let mut audio = false;
    let mut spoken = None;
    loop {
        match provider.next().await? {
            Incoming::Samples(pcm) => {
                if !pcm.is_empty() {
                    let started = if audio { None } else { turn.clone() };
                    speaker.send(Playback::Samples(pcm, started)).await?;
                    audio = true;
                }
            }
            Incoming::Spoken(text) => spoken = Some(text),
            Incoming::Idle => {
                if audio && let Some(turn) = turn {
                    speaker.send(Playback::Complete(turn)).await?;
                }
                if audio && let (Some(entry), Some(text)) = (entry, spoken) {
                    entry.spoken(&text);
                }
                return Ok(());
            }
            _ => return Err(AMBIGUOUS.into()),
        }
    }
}

#[cfg(test)]
mod tests;
