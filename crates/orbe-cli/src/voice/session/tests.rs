use super::*;
use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::future::{pending, ready};

#[derive(Default)]
pub(super) struct Device {
    pub(super) events: VecDeque<Input>,
    pub(super) idle_polls: usize,
    pub(super) played: Vec<i16>,
    playback_started: bool,
    speech_finished: usize,
    fail_poll_after: Option<usize>,
    stuck_speaking: bool,
    queued: usize,
    peak: usize,
}

impl Audio for Device {
    fn finished(&mut self) {}

    fn speaking(&self) -> bool {
        self.stuck_speaking || self.queued > 0
    }

    fn can_buffer_speech(&self) -> bool {
        self.queued < 3 * 24_000
    }

    fn poll(&mut self) -> Result<Option<Input>> {
        if let Some(remaining) = &mut self.fail_poll_after {
            if *remaining == 0 {
                return Err("audio device disconnected".into());
            }
            *remaining -= 1;
        }
        if !self.stuck_speaking {
            self.queued = self.queued.saturating_sub(240);
        }
        if self.idle_polls > 0 {
            self.idle_polls -= 1;
            return Ok(None);
        }
        Ok(self.events.pop_front())
    }

    fn play(&mut self, pcm: &[i16]) -> Result<()> {
        self.queued += pcm.len();
        self.peak = self.peak.max(self.queued);
        self.playback_started = true;
        self.played.extend_from_slice(pcm);
        Ok(())
    }

    fn finish_speech(&mut self) -> Result<()> {
        self.speech_finished += 1;
        Ok(())
    }

    fn flush(&mut self) {
        self.queued = 0;
        self.played.clear();
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Duplicate {
    Waiting,
    Replied,
}

#[derive(Clone, Copy, Default)]
enum Close {
    #[default]
    Confirmed,
    Lost,
    Stalled,
}

#[derive(Default)]
struct Script {
    events: VecDeque<Incoming>,
    call_at: Option<time::Instant>,
    idle_at: Option<time::Instant>,
    reply: Vec<Incoming>,
    sent: Vec<Outgoing>,
    stall: bool,
    duplicate: Option<Duplicate>,
    close: Close,
    spoken: bool,
}

impl Speech for &mut Script {
    async fn stream(mut self, mut emit: impl AsyncFnMut(Vec<i16>) -> Result<()>) -> Result<()> {
        loop {
            match self.next().await? {
                Incoming::Samples(pcm) => emit(pcm).await?,
                Incoming::Idle => {
                    self.spoken = true;
                    return Ok(());
                }
                _ => return Err("invalid speech stream".into()),
            }
        }
    }
}

impl Provider for &mut Script {
    async fn send(&mut self, message: Outgoing) -> Result<()> {
        if matches!(message, Outgoing::Reply { .. }) {
            self.events.extend(self.reply.drain(..));
        }
        let finish = matches!(message, Outgoing::Finish);
        self.sent.push(message);
        match self.close {
            Close::Lost if finish => Err("closed early".into()),
            Close::Stalled if finish => pending().await,
            _ if self.stall => pending().await,
            _ => Ok(()),
        }
    }

    async fn next(&mut self) -> Result<Incoming> {
        if matches!(self.events.front(), Some(Incoming::Idle))
            && let Some(at) = self.idle_at
        {
            time::sleep_until(at).await;
        }
        if matches!(self.events.front(), Some(Incoming::Call { .. }))
            && let Some(at) = self.call_at
        {
            time::sleep_until(at).await;
        }
        match self.events.pop_front() {
            Some(event) => Ok(event),
            None if self.duplicate == Some(Duplicate::Waiting) => Err(DuplicateCall.into()),
            None if self.duplicate == Some(Duplicate::Replied)
                && matches!(self.sent.last(), Some(Outgoing::Reply { .. })) =>
            {
                Err(DuplicateCall.into())
            }
            None => pending().await,
        }
    }
}

impl Router for Route {
    fn decide(self, _: &str, _: &[Exchange]) -> impl Future<Output = Option<Route>> {
        ready(Some(self))
    }
}

struct Deferred(oneshot::Sender<String>, oneshot::Receiver<Option<Route>>);

impl Router for Deferred {
    async fn decide(self, text: &str, _: &[Exchange]) -> Option<Route> {
        self.0.send(text.to_owned()).unwrap();
        self.1.await.unwrap()
    }
}

async fn press<P: Provider, R: Router>(
    audio: &mut Device,
    timer: &mut Interval,
    connect: impl Future<Output = Result<(P, R)>>,
    port: &Port,
) -> Result<bool> {
    super::press(
        audio,
        timer,
        |_: &[Exchange]| connect,
        port,
        &mut Dialogue::default(),
    )
    .await
}

fn answer(message: &str) -> Answer {
    Answer {
        message: message.into(),
        turn: Some(TurnId::new("one").unwrap()),
        speech: false,
        outcome: Outcome::Other,
    }
}

fn call() -> Incoming {
    Incoming::Call {
        id: "c".into(),
        project: None,
        source: None,
        subject: None,
    }
}

fn transcript() -> Incoming {
    Incoming::Transcript("Épelle Orbe".into())
}

pub(super) fn microphone() -> Device {
    Device {
        events: [
            Input::Samples(vec![1]),
            Input::Samples(vec![2]),
            Input::Release,
        ]
        .into(),
        ..Device::default()
    }
}

#[tokio::test(start_paused = true)]
async fn a_press_takes_priority_and_only_an_unheard_reply_waits_for_another_chance() {
    for (event, deferred) in [
        (None, true),
        (Some(Incoming::Samples(vec![7])), false),
        (Some(call()), false),
    ] {
        let port = Port::default();
        let mut unused = port.ready();
        port.capsule.set_voice(crate::capsule::Voice::Ready);
        port.reply_ready(Some((TurnId::new("one").unwrap(), "Tests passed.".into())));
        let mut first = Script {
            events: event.into_iter().collect(),
            ..Script::default()
        };
        let mut second = Script {
            events: [Incoming::Samples(vec![8]), Incoming::Idle].into(),
            ..Script::default()
        };
        let mut question = Script {
            events: [call(), transcript()].into(),
            reply: vec![Incoming::Idle],
            ..Script::default()
        };
        let mut audio = microphone();
        audio.idle_polls = 1;
        audio.events.push_front(Input::Press);
        let speech = RefCell::new(VecDeque::from([&mut first, &mut second]));
        let next = Cell::new(Some(&mut question));
        let listen = listen(
            audio,
            &port,
            |_: &[Exchange]| ready(Ok((next.take().unwrap(), Route::Live))),
            |text: &str| {
                assert_eq!(text, "Réponse de Codex. Tests passed.");
                ready(Ok(speech.borrow_mut().pop_front().unwrap()))
            },
        );
        assert!(timeout(Duration::from_millis(150), listen).await.is_err());
        assert!(matches!(
            unused.try_recv(),
            Err(oneshot::error::TryRecvError::Empty)
        ));
        assert!(matches!(question.sent.last(), Some(Outgoing::Finish)));
        assert!(first.sent.is_empty());
        assert_eq!(second.spoken, deferred);
    }
}

#[tokio::test(start_paused = true)]
async fn only_playback_of_the_matching_result_consumes_a_pending_announcement() -> Result<()> {
    for (route, result, played, pending) in [
        (Route::Work, "Done.", false, true),
        (Route::Work, "Done.", true, false),
        (Route::Replay, "Done.", false, true),
        (Route::Replay, "Done.", true, false),
        (Route::Replay, "No matching answer.", true, true),
        (Route::Status, "Done.", true, true),
    ] {
        let port = Port::default();
        port.capsule.set_voice(crate::capsule::Voice::Ready);
        let request = port.ready();
        let id = TurnId::new("one")?;
        if route != Route::Work {
            port.reply_ready(Some((id.clone(), "Done.".into())));
        }
        let mut script = Script {
            // Speech before the function result cannot acknowledge the answer.
            events: [call(), transcript(), Incoming::Samples(vec![1])].into(),
            reply: if played {
                vec![Incoming::Samples(vec![2])]
            } else {
                Vec::new()
            },
            ..Script::default()
        };
        let terminal = async {
            let request = request.await?;
            if route == Route::Work {
                port.reply_ready(Some((id.clone(), "Done.".into())));
            }
            let mut answer = answer(result);
            if result != "Done." {
                answer.turn = Some(TurnId::new("other")?);
            }
            request.reply.send(answer).map_err(|_| "closed")?;
            Result::Ok(())
        };
        let mut timer = time::interval(POLL);
        let mut audio = microphone();
        audio.events.push_back(Input::Press);
        let (restart, ()) = tokio::try_join!(
            press(
                &mut audio,
                &mut timer,
                ready(Ok((&mut script, route))),
                &port
            ),
            terminal
        )?;
        assert!(restart);
        assert_eq!(audio.playback_started, played || route != Route::Replay);
        assert!(matches!(script.sent.last(), Some(Outgoing::Reply { .. })));
        assert_eq!(
            port.capsule.take_announcement(),
            pending.then_some(Announcement::Reply(id, "Done.".into()))
        );
    }
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn fast_synthesis_cannot_overfill_the_fifteen_second_speaker_buffer() -> Result<()> {
    let port = Port::default();
    let mut timer = time::interval(POLL);
    let mut audio = Device::default();
    let mut script = Script::default();
    for _ in 0..350 {
        script.events.push_back(Incoming::Samples(vec![1; 2400]));
    }
    script.events.push_back(Incoming::Idle);
    let end = announce(
        &mut audio,
        &mut timer,
        ready(Ok(&mut script)),
        &port,
        Some(&TurnId::new("test")?),
    )
    .await?;
    assert!(matches!(end, End::Finished { .. }));
    assert_eq!(audio.played.len(), 35 * 24_000);
    assert!(audio.peak < 15 * 24_000);
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn a_long_announcement_finishes_and_a_stalled_connection_is_not_retried() -> Result<()> {
    let port = Port::default();
    port.capsule.set_voice(crate::capsule::Voice::Ready);
    let mut audio = Device::default();
    let mut timer = time::interval(POLL);
    let mut script = Script {
        events: [Incoming::Samples(vec![1]), Incoming::Idle].into(),
        idle_at: Some(time::Instant::now() + RESPONSE_LIMIT + Duration::from_secs(1)),
        ..Script::default()
    };
    let end = announce(
        &mut audio,
        &mut timer,
        ready(Ok(&mut script)),
        &port,
        Some(&TurnId::new("test")?),
    )
    .await?;
    assert!(matches!(end, End::Finished { .. }));
    assert!(script.spoken);
    assert_eq!(audio.played, [1]);

    let slow = pending::<Result<&mut Script>>();
    let end = timeout(
        CONNECT_LIMIT + POLL,
        announce(
            &mut audio,
            &mut timer,
            slow,
            &port,
            Some(&TurnId::new("test")?),
        ),
    )
    .await??;
    assert!(matches!(end, End::Finished { .. }));
    assert!(port.capsule.take_announcement().is_none());
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn routing_overlaps_the_call_and_an_uncertain_answer_only_asks_for_clarification()
-> Result<()> {
    let port = Port::default();
    let mut unused = port.ready();
    let start = time::Instant::now();
    let mut script = Script {
        events: [transcript(), call()].into(),
        call_at: Some(start + Duration::from_secs(1)),
        reply: vec![Incoming::Samples(vec![1]), Incoming::Idle],
        ..Script::default()
    };
    let (sent, text) = oneshot::channel();
    let (release, outcome) = oneshot::channel();
    let route = async {
        assert_eq!(text.await?, "Épelle Orbe");
        assert!(start.elapsed() < Duration::from_secs(1));
        time::sleep(Duration::from_secs(1)).await;
        release.send(None).unwrap();
        Result::Ok(())
    };
    let mut audio = microphone();
    let mut timer = time::interval(POLL);
    let (restart, ()) = tokio::try_join!(
        press(
            &mut audio,
            &mut timer,
            ready(Ok((&mut script, Deferred(sent, outcome)))),
            &port
        ),
        route
    )?;
    assert!(!restart);
    assert!(start.elapsed() < Duration::from_millis(1100));
    assert!(matches!(
        unused.try_recv(),
        Err(oneshot::error::TryRecvError::Empty)
    ));
    assert!(matches!(
        script.sent.as_slice(),
        [
            Outgoing::Start,
            Outgoing::Samples(_),
            Outgoing::Samples(_),
            Outgoing::End
        ]
    ));
    assert_eq!(audio.played, Vec::<i16>::new());
    assert!(
        port.search
            .notice
            .take()
            .is_some_and(|message| message.contains("reformuler"))
    );
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn a_new_press_cancels_the_router_even_after_the_call() -> Result<()> {
    let port = Port::default();
    let mut unused = port.ready();
    let (sent, text) = oneshot::channel();
    let (release, outcome) = oneshot::channel();
    let mut script = Script {
        events: [call(), transcript()].into(),
        ..Script::default()
    };
    let mut audio = microphone();
    audio.events.push_back(Input::Press);
    assert!(
        press(
            &mut audio,
            &mut time::interval(POLL),
            ready(Ok((&mut script, Deferred(sent, outcome)))),
            &port
        )
        .await?
    );
    assert_eq!(text.await?, "Épelle Orbe");
    assert!(release.send(Some(Route::Work)).is_err());
    assert!(matches!(
        unused.try_recv(),
        Err(oneshot::error::TryRecvError::Empty)
    ));
    assert!(matches!(script.sent.last(), Some(Outgoing::End)));
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn only_status_uses_the_project_supplied_by_the_voice_provider() -> Result<()> {
    for (route, project, expected) in [
        (
            Route::Status,
            Some("Atlas"),
            Intent::Inspect(View::Status, Some("Atlas".into())),
        ),
        (Route::Replay, None, Intent::Inspect(View::LastAnswer, None)),
        (Route::Work, Some("Atlas"), Intent::Ask),
    ] {
        let port = Port::default();
        let request = port.ready();
        let tool = Incoming::Call {
            id: "c".into(),
            project: project.map(str::to_owned),
            source: None,
            subject: None,
        };
        let mut script = Script {
            events: [tool, transcript()].into(),
            reply: vec![Incoming::Idle],
            ..Script::default()
        };
        let terminal = async {
            let request = request.await?;
            assert!(request.intent == expected);
            assert_eq!(request.transcript, "Épelle Orbe");
            request
                .reply
                .send(answer("message"))
                .map_err(|_| "closed")?;
            Result::Ok(())
        };
        let mut audio = microphone();
        let mut timer = time::interval(POLL);
        tokio::try_join!(
            press(
                &mut audio,
                &mut timer,
                ready(Ok((&mut script, route))),
                &port
            ),
            terminal
        )?;
        assert!(matches!(
            (route, &script.sent[4]),
            (
                Route::Work,
                Outgoing::Reply {
                    response: Response::Work(_),
                    ..
                }
            ) | (
                Route::Status,
                Outgoing::Reply {
                    response: Response::Status(_),
                    ..
                }
            ) | (
                Route::Replay,
                Outgoing::Reply {
                    response: Response::Replay(_),
                    ..
                }
            )
        ));
    }
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn a_conversation_never_submits_or_inherits_an_answer_from_an_earlier_press() -> Result<()> {
    let port = Port::default();
    let request = port.ready();
    let mut timer = time::interval(POLL);
    let mut first = Script {
        events: [call(), transcript()].into(),
        ..Script::default()
    };
    let mut audio = microphone();
    audio.events.push_back(Input::Press);
    let terminal = async {
        let accepted = request.await?;
        assert!(accepted.intent == Intent::Ask && !accepted.reply.is_closed());
        Result::Ok(accepted.reply)
    };
    let (restart, late) = tokio::try_join!(
        press(
            &mut audio,
            &mut timer,
            ready(Ok((&mut first, Route::Work))),
            &port
        ),
        terminal
    )?;
    assert!(restart);
    assert!(matches!(first.sent.last(), Some(Outgoing::End)));

    let mut unused = port.ready();
    let mut next = Script {
        events: [Incoming::Transcript("Six fois neuf ?".into()), call()].into(),
        reply: vec![Incoming::Samples(vec![54]), Incoming::Idle],
        ..Script::default()
    };
    let mut audio = microphone();
    press(
        &mut audio,
        &mut timer,
        ready(Ok((&mut next, Route::Live))),
        &port,
    )
    .await?;
    assert!(late.send(answer("previous answer")).is_err());
    assert!(matches!(
        unused.try_recv(),
        Err(oneshot::error::TryRecvError::Empty)
    ));
    assert_eq!(audio.played, [54]);
    assert!(matches!(next.sent.as_slice(), [
        Outgoing::Start, Outgoing::Samples(_), Outgoing::Samples(_),
        Outgoing::End, Outgoing::Reply {id, response: Response::Conversation}, Outgoing::Finish
    ] if id == "c"));
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn preserves_early_syllables_and_accepts_either_event_order() -> Result<()> {
    for pair in [
        vec![call(), transcript()],
        vec![transcript(), call()],
        vec![call(), Incoming::Idle, transcript()],
    ] {
        let mut audio = microphone();
        let mut script = Script::default();
        script.events.extend(pair);
        // The asynchronous call stays open through speech and intermediate idle events.
        script.events.extend([
            Incoming::Samples(vec![3]),
            Incoming::Idle,
            Incoming::Samples(vec![4, -4]),
            Incoming::Idle,
        ]);
        script.reply = vec![Incoming::Samples(vec![-5, 5]), Incoming::Idle];
        let connect = async {
            time::sleep(Duration::from_secs(1)).await;
            Ok((&mut script, Route::Work))
        };
        let port = Port::default();
        let request = port.ready();
        let terminal = async {
            let request = request.await?;
            assert!(request.intent == Intent::Ask);
            assert_eq!(request.transcript, "Épelle Orbe");
            time::sleep(Duration::from_secs(40)).await;
            request.reply.send(answer("answer")).map_err(|_| "closed")?;
            Result::Ok(())
        };
        let mut timer = time::interval(POLL);
        let (restart, ()) =
            tokio::try_join!(press(&mut audio, &mut timer, connect, &port), terminal)?;
        assert!(!restart);
        assert!(matches!(script.sent.as_slice(), [
            Outgoing::Start, Outgoing::Samples(first), Outgoing::Samples(last),
            Outgoing::End, Outgoing::Reply {id, response:Response::Work(result)}, Outgoing::Finish
        ] if first == &[1] && last == &[2] && id == "c" && result == "answer"));
        assert_eq!(audio.played, [3, 4, -4, -5, 5]);
    }
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn duplicate_conversation_call_requests_clarification_without_dispatch() -> Result<()> {
    let port = Port::default();
    let mut request = port.ready();
    let mut script = Script {
        events: [call(), transcript()].into(),
        duplicate: Some(Duplicate::Replied),
        ..Script::default()
    };
    let mut timer = time::interval(POLL);
    press(
        &mut microphone(),
        &mut timer,
        ready(Ok((&mut script, Route::Live))),
        &port,
    )
    .await?;
    assert!(request.try_recv().is_err());
    assert!(
        port.search
            .notice
            .take()
            .is_some_and(|text| text.contains("reformuler"))
    );
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn a_duplicate_before_or_after_the_result_ends_only_this_press() -> Result<()> {
    let port = Port::default();
    for duplicate in [Some(Duplicate::Waiting), Some(Duplicate::Replied), None] {
        let request = port.ready();
        let mut script = Script {
            events: [call(), transcript()].into(),
            reply: if duplicate.is_some() {
                vec![]
            } else {
                vec![Incoming::Idle]
            },
            duplicate,
            ..Script::default()
        };
        let terminal = async {
            let reply = request.await?.reply;
            if duplicate == Some(Duplicate::Waiting) {
                assert!(reply.is_closed());
            } else {
                reply.send(answer("answer")).map_err(|_| "closed")?;
            }
            Result::Ok(())
        };
        let mut timer = time::interval(POLL);
        let mut audio = microphone();
        tokio::try_join!(
            press(
                &mut audio,
                &mut timer,
                ready(Ok((&mut script, Route::Work))),
                &port
            ),
            terminal
        )?;
        assert_eq!(
            script
                .sent
                .iter()
                .filter(|m| matches!(m, Outgoing::Reply { .. }))
                .count(),
            usize::from(duplicate != Some(Duplicate::Waiting))
        );
        assert_eq!(
            matches!(script.sent.last(), Some(Outgoing::Finish)),
            duplicate.is_none()
        );
    }
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn a_long_turn_yields_one_timeout_result_and_discards_late_speech() -> Result<()> {
    let port = Port::default();
    let request = port.ready();
    let mut script = Script {
        events: [call(), transcript(), Incoming::Idle].into(),
        reply: vec![Incoming::Samples(vec![7]), Incoming::Idle],
        ..Script::default()
    };
    let mut audio = microphone();
    let started = time::Instant::now();
    press(
        &mut audio,
        &mut time::interval(POLL),
        ready(Ok((&mut script, Route::Work))),
        &port,
    )
    .await?;
    assert!((ANSWER_LIMIT..ANSWER_LIMIT + Duration::from_secs(1)).contains(&started.elapsed()));
    assert!(request.await?.reply.send(answer("late answer")).is_err());
    assert!(matches!(script.sent.as_slice(), [
        Outgoing::Start, Outgoing::Samples(_), Outgoing::Samples(_),
        Outgoing::End, Outgoing::Reply {id, response:Response::Status(result)}, Outgoing::Finish
    ] if id == "c" && result == "The two-minute voice wait expired. No final answer yet. \
        You can ask for progress."));
    assert_eq!(audio.played, [7]);
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn typed_work_supersedes_an_already_queued_answer() -> Result<()> {
    let port = Port::default();
    let request = port.ready();
    let mut script = Script {
        events: [call(), transcript()].into(),
        reply: vec![Incoming::Samples(vec![1]), Incoming::Idle],
        ..Script::default()
    };
    let terminal = async {
        let request = request.await?;
        request
            .reply
            .send(answer("old answer"))
            .map_err(|_| "closed")?;
        crate::voice::Delivery::default().typed(&port, "Next question");
        Result::Ok(())
    };
    let mut timer = time::interval(POLL);
    let mut audio = microphone();
    tokio::try_join!(
        press(
            &mut audio,
            &mut timer,
            ready(Ok((&mut script, Route::Work))),
            &port
        ),
        terminal
    )?;
    assert_eq!(audio.played, Vec::<i16>::new());
    assert!(
        !script
            .sent
            .iter()
            .any(|m| matches!(m, Outgoing::Reply { .. }))
    );
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn a_result_cannot_trigger_another_call() -> Result<()> {
    let port = Port::default();
    let request = port.ready();
    let mut script = Script {
        events: [call(), transcript()].into(),
        reply: vec![call(), transcript()],
        ..Script::default()
    };
    let terminal = async {
        let request = request.await?;
        request.reply.send(answer("answer")).map_err(|_| "closed")?;
        Result::Ok(())
    };
    let mut timer = time::interval(POLL);
    let mut audio = microphone();
    let (result, terminal) = tokio::join!(
        press(
            &mut audio,
            &mut timer,
            ready(Ok((&mut script, Route::Work))),
            &port
        ),
        terminal
    );
    terminal?;
    assert!(result.is_err());
    assert!(matches!(
        script.sent.as_slice(),
        [
            Outgoing::Start,
            Outgoing::Samples(_),
            Outgoing::Samples(_),
            Outgoing::End,
            Outgoing::Reply { .. }
        ]
    ));
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn a_new_press_or_cancel_revokes_unconsumed_work() -> Result<()> {
    for action in [Input::Cancel, Input::Press] {
        let port = Port::default();
        let request = port.ready();
        let mut script = Script {
            events: [call(), transcript(), Incoming::Samples(vec![1])].into(),
            ..Script::default()
        };
        let mut audio = microphone();
        audio.events.push_back(action);
        press(
            &mut audio,
            &mut time::interval(POLL),
            ready(Ok((&mut script, Route::Work))),
            &port,
        )
        .await?;
        assert!(request.await?.reply.is_closed());
        assert!(audio.playback_started && audio.played.is_empty());
    }
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn refuses_unpaired_or_ambiguous_calls_and_never_responds_twice() -> Result<()> {
    for events in [
        vec![call(), Incoming::Idle],
        vec![call(), Incoming::Transcript(" ".into())],
        vec![transcript(), transcript(), call()],
        vec![call(), call(), transcript()],
        vec![call(), transcript(), call()],
        vec![call(), transcript(), Incoming::Samples(vec![1]), call()],
        vec![call(), transcript(), Incoming::Interrupted],
        vec![transcript(), Incoming::Interrupted, call()],
    ] {
        let mut script = Script {
            events: events.into(),
            ..Script::default()
        };
        let result = press(
            &mut microphone(),
            &mut time::interval(POLL),
            ready(Ok((&mut script, Route::Work))),
            &Port::default(),
        )
        .await;
        assert!(result.is_err());
        assert_eq!(
            script
                .sent
                .iter()
                .filter(|m| matches!(m, Outgoing::Reply { .. }))
                .count(),
            0
        );
    }
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn a_stalled_upload_after_release_has_a_deadline() -> Result<()> {
    let mut script = Script {
        stall: true,
        ..Script::default()
    };
    let mut audio = microphone();
    let mut timer = time::interval(POLL);
    let result = timeout(
        Duration::from_secs(45),
        press(
            &mut audio,
            &mut timer,
            ready(Ok((&mut script, Route::Work))),
            &Port::default(),
        ),
    )
    .await?;
    assert!(result.is_err());
    assert!(audio.events.is_empty());
    assert!(matches!(script.sent.as_slice(), [Outgoing::Start]));
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn a_new_press_or_cancel_discards_in_flight_playback() -> Result<()> {
    for (action, restart) in [(Input::Cancel, false), (Input::Press, true)] {
        let mut audio = microphone();
        audio.events.push_back(action);
        let mut script = Script {
            events: [Incoming::Samples(vec![9]), transcript()].into(),
            ..Script::default()
        };
        assert_eq!(
            press(
                &mut audio,
                &mut time::interval(POLL),
                ready(Ok((&mut script, Route::Live))),
                &Port::default(),
            )
            .await?,
            restart
        );
        assert!(audio.playback_started);
        assert_eq!(audio.played, Vec::<i16>::new());
        assert!(matches!(script.sent.last(), Some(Outgoing::End)));
    }
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn cancelled_capture_drops_partial_audio_and_requires_a_new_press() {
    let port = Port::default();
    let mut interrupted = Script::default();
    let mut fresh = Script {
        events: [call(), transcript()].into(),
        reply: vec![Incoming::Samples(vec![54]), Incoming::Idle],
        ..Script::default()
    };
    let scripts = RefCell::new([&mut interrupted, &mut fresh].into_iter());
    let device = Device {
        events: [
            Input::Press,
            Input::Samples(vec![1]),
            Input::Cancel,
            Input::Release,
            Input::Press,
            Input::Samples(vec![2]),
            Input::Release,
        ]
        .into(),
        ..Device::default()
    };
    let running = listen(
        device,
        &port,
        |_: &[Exchange]| ready(Ok((scripts.borrow_mut().next().unwrap(), Route::Live))),
        |_: &str| pending::<Result<&mut Script>>(),
    );
    assert!(timeout(Duration::from_millis(200), running).await.is_err());
    assert_eq!(scripts.into_inner().len(), 0);
    assert!(
        matches!(interrupted.sent.as_slice(), [Outgoing::Start, Outgoing::Samples(chunk)] if chunk == &[1])
    );
    assert!(
        matches!(fresh.sent.as_slice(), [Outgoing::Start, Outgoing::Samples(chunk), Outgoing::End, Outgoing::Reply { .. }, Outgoing::Finish] if chunk == &[2])
    );
}

#[tokio::test(start_paused = true)]
async fn an_empty_tap_stays_local_and_keeps_voice_available() -> Result<()> {
    let mut audio = Device {
        events: [Input::Samples(Vec::new()), Input::Release].into(),
        ..Device::default()
    };
    let connect = pending::<Result<(&mut Script, Route)>>();
    assert!(
        !press(
            &mut audio,
            &mut time::interval(POLL),
            connect,
            &Port::default()
        )
        .await?
    );
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn overflow_discards_the_utterance_instead_of_truncating_it() {
    let mut audio = Device::default();
    audio
        .events
        .extend((0..=INPUT_BLOCKS).map(|_| Input::Samples(vec![0])));
    let slow = pending::<Result<(&mut Script, Route)>>();
    let result = press(
        &mut audio,
        &mut time::interval(POLL),
        slow,
        &Port::default(),
    )
    .await;
    assert!(result.unwrap_err().to_string().contains("overflow"));
}

#[tokio::test(start_paused = true)]
async fn a_failed_close_keeps_the_whole_answer_and_the_next_press() -> Result<()> {
    for close in [Close::Lost, Close::Stalled] {
        let port = Port::default();
        let request = port.ready();
        let mut script = Script {
            events: [call(), transcript()].into(),
            reply: vec![
                Incoming::Samples(vec![1, 2]),
                Incoming::Samples(vec![3]),
                Incoming::Idle,
            ],
            close,
            ..Script::default()
        };
        let terminal = async {
            request
                .await?
                .reply
                .send(answer("answer"))
                .map_err(|_| "closed")?;
            Result::Ok(())
        };
        let mut timer = time::interval(POLL);
        let mut audio = microphone();
        // An error here would close the audio devices and turn voice off.
        let (restart, ()) = tokio::try_join!(
            press(
                &mut audio,
                &mut timer,
                ready(Ok((&mut script, Route::Work))),
                &port
            ),
            terminal
        )?;
        assert!(!restart);
        assert_eq!(audio.played, [1, 2, 3]);
        assert!(matches!(script.sent.last(), Some(Outgoing::Finish)));
    }
    Ok(())
}

mod follow_up;
mod web;

#[tokio::test(start_paused = true)]
async fn durable_playback_needs_a_complete_stream_and_an_empty_device() -> Result<()> {
    let id = TurnId::new("one")?;
    for (interrupt, failed) in [(true, false), (false, true), (false, false)] {
        let port = Port::default();
        let mut audio = Device {
            idle_polls: 2,
            ..Device::default()
        };
        if interrupt {
            audio.events.push_back(Input::Press);
        }
        let mut script = Script {
            events: [
                Incoming::Samples(vec![1; 4800]),
                if failed { call() } else { Incoming::Idle },
            ]
            .into(),
            ..Script::default()
        };
        let end = announce(
            &mut audio,
            &mut time::interval(POLL),
            ready(Ok(&mut script)),
            &port,
            Some(&id),
        )
        .await?;
        assert_eq!(
            matches!(
                end,
                End::Press {
                    played: true,
                    drained: false
                }
            ),
            interrupt
        );
        let played = port.played.take();
        if failed || interrupt {
            assert_eq!(played, [] as [TurnId; 0]);
        } else {
            assert_eq!(played, std::slice::from_ref(&id));
            assert!(!audio.speaking());
        }
    }
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn review_arriving_during_connection_defers_the_first_sample() -> Result<()> {
    let port = Port::default();
    port.capsule.set_voice(crate::capsule::Voice::Ready);
    let id = TurnId::new("report")?;
    port.capsule.defer(Announcement::Report(id.clone()));
    let reading = Reading::take(&port).unwrap();
    let mut audio = Device::default();
    let mut script = Script {
        events: [Incoming::Samples(vec![1]), Incoming::Idle].into(),
        ..Script::default()
    };
    let connect = async {
        port.capsule.mock_decision(true);
        Ok(&mut script)
    };
    let end = announce(
        &mut audio,
        &mut time::interval(POLL),
        connect,
        &port,
        reading.turn(),
    )
    .await?;
    assert!(matches!(end, End::Deferred));
    assert!(!audio.playback_started && port.played.take().is_empty());
    reading.defer(&port);
    assert!(Reading::take(&port).is_none());
    port.capsule.mock_decision(false);
    assert_eq!(Reading::take(&port).unwrap().turn(), Some(&id));
    assert!(Reading::take(&port).is_none());
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn manual_read_claims_one_report_even_if_synthesis_fails() -> Result<()> {
    let port = Port::default();
    port.capsule.set_voice(crate::capsule::Voice::Ready);
    let id = TurnId::new("report")?;
    port.capsule.defer(Announcement::Report(id.clone()));
    port.foreground
        .set(Some(Answer::speech("Finding", Some(id.clone()))));
    let reading = Reading::take(&port).unwrap();
    assert_eq!(reading.text(&port).await?, "Finding");
    let mut audio = Device::default();
    audio.events.push_back(Input::Press);
    let mut timer = time::interval(POLL);
    let end = announce(
        &mut audio,
        &mut timer,
        pending::<Result<&mut Script>>(),
        &port,
        reading.turn(),
    )
    .await?;
    assert!(matches!(end, End::Press { played: false, .. }));
    reading.defer(&port);
    let next = Reading::take(&port).unwrap();
    assert_eq!(next.turn(), Some(&id));
    let failed = ready(Result::<&mut Script>::Err("disconnected".into()));
    announce(&mut audio, &mut timer, failed, &port, next.turn()).await?;
    assert!(!audio.playback_started && port.played.take().is_empty());
    assert!(Reading::take(&port).is_none());
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn audit_counts_and_findings_only_reach_the_speech_channel() -> Result<()> {
    for route in [Route::Status, Route::PendingResult, Route::AuditResult] {
        let port = Port::default();
        port.capsule.set_voice(crate::capsule::Voice::Ready);
        let request = port.ready();
        let mut script = Script {
            events: [
                transcript(),
                call(),
                Incoming::Samples(vec![9]),
                Incoming::Idle,
            ]
            .into(),
            duplicate: Some(Duplicate::Replied),
            ..Script::default()
        };
        let mut audio = microphone();
        let mut dialogue = Dialogue::default();
        let mut timer = time::interval(POLL);
        let terminal = async {
            let inspection = request.await?;
            assert!(matches!(inspection.intent, Intent::Inspect(..)));
            let id = (route != Route::Status).then(|| TurnId::new("parent").unwrap());
            inspection
                .reply
                .send(Answer::speech("Private answer", id))
                .map_err(|_| "closed")?;
            Result::Ok(())
        };
        let connected = ready(Ok((&mut script, route)));
        tokio::try_join!(
            super::press(
                &mut audio,
                &mut timer,
                |_: &[Exchange]| connected,
                &port,
                &mut dialogue
            ),
            terminal,
        )?;
        assert!(dialogue.recent().is_empty() && audio.played.is_empty());
        assert!(
            !script
                .sent
                .iter()
                .any(|out| matches!(out, Outgoing::Reply { .. }))
        );
        let reading = Reading::take(&port).unwrap();
        assert_eq!(reading.text(&port).await?, "Private answer");
        assert_eq!(reading.turn().is_some(), route != Route::Status);
    }
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn long_live_reply_is_paced_through_the_fifteen_second_speaker_buffer() -> Result<()> {
    // 30 chunks of 3 seconds (90s total) exercise the full ANNOUNCEMENT_LIMIT
    // and backpressure on the speaker channel when draining starts.
    let port = Port::default();
    let mut timer = time::interval(POLL);
    let mut audio = microphone();
    let mut reply = Vec::new();
    for _ in 0..30 {
        reply.push(Incoming::Samples(vec![1; 3 * 24_000]));
    }
    reply.push(Incoming::Idle);
    let mut script = Script {
        events: [call(), transcript()].into(),
        reply,
        ..Script::default()
    };
    let restart = press(
        &mut audio,
        &mut timer,
        ready(Ok((&mut script, Route::Live))),
        &port,
    )
    .await?;
    assert!(!restart);
    assert_eq!(audio.played.len(), 90 * 24_000);
    assert!(audio.peak < 15 * 24_000);
    assert_eq!(audio.speech_finished, 1);
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn transient_press_failure_keeps_voice_ready_while_fatal_errors_stop_it() -> Result<()> {
    let port = Port::default();
    port.capsule.set_voice(crate::capsule::Voice::Ready);
    let mut good = Script {
        events: [call(), transcript()].into(),
        reply: vec![Incoming::Samples(vec![54]), Incoming::Idle],
        ..Script::default()
    };
    let good_cell = Cell::new(Some(&mut good));
    let attempts = Cell::new(0usize);
    let mut audio = Device::default();
    audio.events.push_back(Input::Press);
    audio.events.extend(microphone().events);
    let failed_loop = listen(
        audio,
        &port,
        |_: &[Exchange]| {
            attempts.set(attempts.get() + 1);
            ready(Result::<(&mut Script, Route)>::Err(
                "could not connect to Gemini Live".into(),
            ))
        },
        |_: &str| pending::<Result<&mut Script>>(),
    );
    assert!(
        timeout(Duration::from_millis(100), failed_loop)
            .await
            .is_err()
    );
    assert_eq!(attempts.get(), 1);
    assert_eq!(port.capsule.label_for_test(), "Voice failed");

    let mut second_audio = Device::default();
    second_audio.events.push_back(Input::Press);
    second_audio.events.extend(microphone().events);
    let recovered = listen(
        second_audio,
        &port,
        |_: &[Exchange]| {
            attempts.set(attempts.get() + 1);
            ready(Ok((good_cell.take().unwrap(), Route::Live)))
        },
        |_: &str| pending::<Result<&mut Script>>(),
    );
    assert!(
        timeout(Duration::from_millis(150), recovered)
            .await
            .is_err()
    );
    assert_eq!(attempts.get(), 2);
    assert!(matches!(good.sent.last(), Some(Outgoing::Finish)));

    let mut fatal_audio = Device::default();
    fatal_audio.events.push_back(Input::Press);
    fatal_audio.events.extend(microphone().events);
    let err = listen(
        fatal_audio,
        &port,
        |_: &[Exchange]| {
            ready(Result::<(&mut Script, Route)>::Err(
                Fatal("access denied").into(),
            ))
        },
        |_: &str| pending::<Result<&mut Script>>(),
    )
    .await
    .unwrap_err();
    assert_eq!(err.to_string(), "access denied");
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn audio_fault_and_drain_timeout_stop_voice() -> Result<()> {
    let port = Port::default();
    // Fail poll() on the second call so Input::Press enters press()/drive()
    // and AudioFault propagates out of listen().
    let mut broken_audio = Device {
        fail_poll_after: Some(1),
        ..Device::default()
    };
    broken_audio.events.push_back(Input::Press);
    let err = listen(
        broken_audio,
        &port,
        |_: &[Exchange]| pending::<Result<(&mut Script, Route)>>(),
        |_: &str| pending::<Result<&mut Script>>(),
    )
    .await
    .unwrap_err();
    assert_eq!(err.to_string(), "audio device disconnected");

    // A stalled output callback that never drains is an AudioFault, not a transient error.
    let mut stuck_audio = Device {
        stuck_speaking: true,
        ..Device::default()
    };
    stuck_audio.events.push_back(Input::Press);
    stuck_audio.events.extend(microphone().events);
    let mut stuck_script = Script {
        events: [call(), transcript()].into(),
        reply: vec![Incoming::Samples(vec![1]), Incoming::Idle],
        ..Script::default()
    };
    let stuck_cell = Cell::new(Some(&mut stuck_script));
    let err = listen(
        stuck_audio,
        &port,
        |_: &[Exchange]| ready(Ok((stuck_cell.take().unwrap(), Route::Live))),
        |_: &str| pending::<Result<&mut Script>>(),
    )
    .await
    .unwrap_err();
    assert_eq!(err.to_string(), "voice playback did not drain");
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn verify_surfaces_approval_and_refusal_instead_of_verification_failure() -> Result<()> {
    for (outcome, expected) in [
        (Outcome::Approval, "capsule"),
        (Outcome::Refused, "refusé"),
        (Outcome::Unverified, "confirmer"),
        (Outcome::Other, "confirmer"),
    ] {
        let port = Port::default();
        let request = port.ready();
        let mut script = Script {
            events: [call(), transcript()].into(),
            ..Script::default()
        };
        let terminal = async {
            request
                .await?
                .reply
                .send(Answer::outcome("Codex notice", outcome))
                .map_err(|_| "closed")?;
            Result::Ok(())
        };
        let mut audio = microphone();
        let mut timer = time::interval(POLL);
        tokio::try_join!(
            press(
                &mut audio,
                &mut timer,
                ready(Ok((
                    &mut script,
                    Route::Verify {
                        linked: false,
                        named: false
                    }
                ))),
                &port
            ),
            terminal
        )?;
        let notice = port.search.notice.take().unwrap();
        assert!(
            notice.contains(expected),
            "{notice:?} did not contain {expected:?}"
        );
    }
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn a_request_lost_with_codex_is_never_reported_as_unsent() -> Result<()> {
    let verify = Route::Verify {
        linked: false,
        named: false,
    };
    for (route, lost, expected) in [
        (Route::Work, true, "Do not repeat"),
        (verify, true, "Ne la répète pas"),
        (Route::Work, false, "se reconnecte"),
        (verify, false, "se reconnecte"),
    ] {
        let port = Port::default();
        let request = port.ready();
        let mut script = Script {
            events: [call(), transcript()].into(),
            reply: vec![Incoming::Idle],
            ..Script::default()
        };
        if !lost {
            port.capsule.disconnected();
        }
        let terminal = async {
            if lost {
                // Codex can already be back when the voice learns about it.
                drop(request.await?);
            }
            Result::Ok(())
        };
        let mut audio = microphone();
        let mut timer = time::interval(POLL);
        tokio::try_join!(
            press(
                &mut audio,
                &mut timer,
                ready(Ok((&mut script, route))),
                &port
            ),
            terminal
        )?;
        let status = script.sent.iter().find_map(|message| match message {
            Outgoing::Reply {
                response: Response::Status(text),
                ..
            } => Some(text.as_str()),
            _ => None,
        });
        let message = port.search.notice.take().or(status).unwrap();
        assert!(message.contains(expected), "{message:?}");
    }
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn offline_preserves_status_and_timeout_notices_while_flagging_violations() -> Result<()> {
    // Offline approval and 2-minute timeout surface as status rather than an offline violation.
    for send_reply in [true, false] {
        let port = Port::default();
        let request = port.ready();
        let mut script = Script {
            events: [call(), transcript()].into(),
            reply: vec![Incoming::Samples(vec![7]), Incoming::Idle],
            ..Script::default()
        };
        let mut audio = microphone();
        let mut timer = time::interval(POLL);
        if send_reply {
            let terminal = async {
                request
                    .await?
                    .reply
                    .send(Answer::outcome(crate::voice::APPROVAL, Outcome::Approval))
                    .map_err(|_| "closed")?;
                Result::Ok(())
            };
            tokio::try_join!(
                press(
                    &mut audio,
                    &mut timer,
                    ready(Ok((&mut script, Route::Offline { linked: false }))),
                    &port
                ),
                terminal
            )?;
        } else {
            let _keep_open = request;
            press(
                &mut audio,
                &mut timer,
                ready(Ok((&mut script, Route::Offline { linked: false }))),
                &port,
            )
            .await?;
            assert!(matches!(
                &script.sent[4],
                Outgoing::Reply { response: Response::Status(message), .. }
                if message.contains("two-minute")
            ));
        }
        assert_eq!(audio.played, [7]);
        assert!(port.search.notice.take().is_none());
    }

    // An actual offline prohibition violation still triggers the local French notice.
    let port = Port::default();
    let request = port.ready();
    let mut script = Script {
        events: [call(), transcript()].into(),
        ..Script::default()
    };
    let terminal = async {
        request
            .await?
            .reply
            .send(Answer::outcome(
                "Codex used web search.",
                Outcome::Unverified,
            ))
            .map_err(|_| "closed")?;
        Result::Ok(())
    };
    let mut audio = microphone();
    let mut timer = time::interval(POLL);
    tokio::try_join!(
        press(
            &mut audio,
            &mut timer,
            ready(Ok((&mut script, Route::Offline { linked: false }))),
            &port
        ),
        terminal
    )?;
    assert!(
        port.search
            .notice
            .take()
            .is_some_and(|message| message.contains("hors ligne"))
    );
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn new_press_discards_stale_notice_and_dismiss_clears_search_announcement() -> Result<()> {
    let port = Port::default();
    port.capsule.set_voice(crate::capsule::Voice::Ready);
    port.search.notice.set(Some(REPEAT));
    let mut first = Script::default();
    let mut second = Script {
        events: [call(), transcript()].into(),
        reply: vec![Incoming::Samples(vec![54]), Incoming::Idle],
        ..Script::default()
    };
    let next = Cell::new(Some(&mut second));
    let speech = RefCell::new(VecDeque::from([&mut first]));
    let mut audio = microphone();
    audio.idle_polls = 1;
    audio.events.push_front(Input::Press);
    let spoken_texts = RefCell::new(Vec::<String>::new());
    let listen_task = listen(
        audio,
        &port,
        |_: &[Exchange]| ready(Ok((next.take().unwrap(), Route::Live))),
        |text: &str| {
            spoken_texts.borrow_mut().push(text.to_owned());
            ready(Ok(speech.borrow_mut().pop_front().unwrap()))
        },
    );
    assert!(
        timeout(Duration::from_millis(150), listen_task)
            .await
            .is_err()
    );
    assert_eq!(spoken_texts.borrow().len(), 1);
    assert!(port.search.notice.take().is_none());

    let page = crate::voice::search::Page {
        answer: "Réponse publique.".into(),
        sources: Vec::new(),
        suggestions: Vec::new(),
    };
    port.capsule
        .show_web(Some(crate::voice::search::Display::Found(page)));
    port.search
        .announcement
        .set(Some("Réponse publique.".into()));
    let displayed = port.capsule.displayed_web().unwrap();
    port.capsule.dismiss_web(&displayed);
    assert!(Reading::take(&port).is_none());
    assert!(port.search.announcement.take().is_none());
    Ok(())
}

struct IdleDevice<'a> {
    inner: Device,
    queued: &'a RefCell<VecDeque<Input>>,
    polls: &'a Cell<usize>,
    wake: &'a tokio::sync::Notify,
}

impl Audio for IdleDevice<'_> {
    fn poll(&mut self) -> Result<Option<Input>> {
        self.polls.set(self.polls.get() + 1);
        if let Some(event) = self.queued.borrow_mut().pop_front() {
            return Ok(Some(event));
        }
        self.inner.poll()
    }

    fn idle(&self) -> bool {
        !self.inner.speaking() && self.inner.events.is_empty() && self.queued.borrow().is_empty()
    }

    async fn wait_wake(&self) {
        self.wake.notified().await;
    }

    fn can_buffer_speech(&self) -> bool {
        self.inner.can_buffer_speech()
    }

    fn speaking(&self) -> bool {
        self.inner.speaking()
    }

    fn play(&mut self, pcm: &[i16]) -> Result<()> {
        self.inner.play(pcm)
    }

    fn flush(&mut self) {
        self.inner.flush();
    }

    fn finished(&mut self) {
        self.inner.finished();
    }
}

#[tokio::test(start_paused = true)]
async fn idle_listener_sleeps_at_idle_cadence_and_wakes_immediately_on_reading() -> Result<()> {
    // Idle polling stays at IDLE_POLL (4 Hz) instead of 100 Hz.
    let port = Port::default();
    port.capsule.set_voice(crate::capsule::Voice::Ready);
    let polls = Cell::new(0usize);
    let wake = tokio::sync::Notify::new();
    let queued = RefCell::new(VecDeque::new());
    let device = IdleDevice {
        inner: Device::default(),
        queued: &queued,
        polls: &polls,
        wake: &wake,
    };
    let loop_task = listen(
        device,
        &port,
        |_: &[Exchange]| pending::<Result<(&mut Script, Route)>>(),
        |_: &str| pending::<Result<&mut Script>>(),
    );
    assert!(timeout(Duration::from_secs(1), loop_task).await.is_err());
    assert!(
        polls.get() <= 5,
        "expected <= 5 idle polls in 1s, got {}",
        polls.get()
    );

    // Queuing a new reading wakes an idle listener immediately (well under IDLE_POLL).
    let port = Port::default();
    port.capsule.set_voice(crate::capsule::Voice::Ready);
    let polls = Cell::new(0usize);
    let wake = tokio::sync::Notify::new();
    let queued = RefCell::new(VecDeque::new());
    let device = IdleDevice {
        inner: Device::default(),
        queued: &queued,
        polls: &polls,
        wake: &wake,
    };
    let mut script = Script {
        events: [Incoming::Samples(vec![7]), Incoming::Idle].into(),
        ..Script::default()
    };
    let spoken = Cell::new(Some(&mut script));
    let trigger = async {
        time::sleep(Duration::from_millis(20)).await;
        port.reply_ready(Some((TurnId::new("one").unwrap(), "Done.".into())));
        time::sleep(Duration::from_millis(60)).await;
    };
    let loop_task = listen(
        device,
        &port,
        |_: &[Exchange]| pending::<Result<(&mut Script, Route)>>(),
        |_: &str| ready(Ok(spoken.take().unwrap())),
    );
    tokio::select! {
        _ = loop_task => {}
        () = trigger => {}
    }
    assert!(script.spoken);
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn idle_listener_wakes_immediately_on_hotkey_notification() -> Result<()> {
    let port = Port::default();
    port.capsule.set_voice(crate::capsule::Voice::Ready);
    let polls = Cell::new(0usize);
    let wake = tokio::sync::Notify::new();
    let queued = RefCell::new(VecDeque::new());
    let mut reply_script = Script {
        events: [call(), transcript()].into(),
        reply: vec![Incoming::Samples(vec![9]), Incoming::Idle],
        ..Script::default()
    };
    let next = Cell::new(Some(&mut reply_script));
    let device = IdleDevice {
        inner: Device::default(),
        queued: &queued,
        polls: &polls,
        wake: &wake,
    };
    let trigger = async {
        time::sleep(Duration::from_millis(20)).await;
        queued.borrow_mut().push_back(Input::Press);
        queued.borrow_mut().extend(microphone().events);
        wake.notify_one();
        time::sleep(Duration::from_millis(80)).await;
    };
    let loop_task = listen(
        device,
        &port,
        |_: &[Exchange]| ready(Ok((next.take().unwrap(), Route::Live))),
        |_: &str| pending::<Result<&mut Script>>(),
    );
    tokio::select! {
        _ = loop_task => {}
        () = trigger => {}
    }
    assert!(matches!(reply_script.sent.last(), Some(Outgoing::Finish)));
    Ok(())
}
