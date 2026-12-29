use super::*;
use serde_json::json;

fn conversation(user: &str, spoken: &str) -> Script {
    Script {
        events: [Incoming::Transcript(user.into()), call()].into(),
        reply: vec![
            Incoming::Samples(vec![1; 480]),
            Incoming::Spoken(spoken.into()),
            Incoming::Idle,
        ],
        ..Script::default()
    }
}

struct Recall;

impl Router for Recall {
    fn decide(self, transcript: &str, recent: &[Exchange]) -> impl Future<Output = Option<Route>> {
        match transcript {
            "Six fois neuf ?" => assert!(recent.is_empty()),
            "Et sept de plus ?" => {
                assert_eq!(
                    dialogue::context(recent),
                    json!([{"user":"Six fois neuf ?", "orbe":"Cinquante-quatre.", "partial":false}])
                );
            }
            _ => panic!("unexpected transcript"),
        }
        ready(Some(Route::Live))
    }
}

#[tokio::test(start_paused = true)]
async fn live_and_the_router_share_only_this_conversations_dialogue() {
    // Each listener belongs to one workspace. Opening the next one starts empty.
    for _ in 0..2 {
        let port = Port::default();
        let mut unused = port.ready();
        let mut first = conversation("Six fois neuf ?", "Cinquante-quatre.");
        let mut second = conversation("Et sept de plus ?", "Soixante et un.");
        let scripts = RefCell::new(VecDeque::from([&mut first, &mut second]));
        let mut audio = Device::default();
        for _ in 0..2 {
            audio.events.push_back(Input::Press);
            audio.events.extend(microphone().events);
            // Two device polls drain the answer before the next press.
            audio
                .events
                .extend([Input::Samples(vec![]), Input::Samples(vec![])]);
        }
        let listen = listen(
            audio,
            &port,
            |recent: &[Exchange]| {
                let mut scripts = scripts.borrow_mut();
                if scripts.len() == 2 {
                    assert!(recent.is_empty());
                } else {
                    assert_eq!(recent.len(), 1);
                    assert_eq!(recent[0].user, "Six fois neuf ?");
                    assert_eq!(recent[0].reply.as_deref(), Some("Cinquante-quatre."));
                }
                ready(Ok((scripts.pop_front().unwrap(), Recall)))
            },
            |_: &str| pending::<Result<&mut Script>>(),
        );
        assert!(timeout(Duration::from_secs(1), listen).await.is_err());
        assert!(scripts.borrow().is_empty());
        assert!(matches!(
            unused.try_recv(),
            Err(oneshot::error::TryRecvError::Empty)
        ));
        for script in [first, second] {
            assert_eq!(
                script
                    .sent
                    .iter()
                    .filter(|m| matches!(m, Outgoing::Reply { .. }))
                    .count(),
                1
            );
            assert!(matches!(script.sent.last(), Some(Outgoing::Finish)));
        }
    }
}

#[tokio::test(start_paused = true)]
async fn the_next_press_omits_speech_interrupted_during_or_after_streaming() -> Result<()> {
    for after_idle in [false, true] {
        let mut script = conversation("Quel nombre ?", "Do not retain.");
        if !after_idle {
            script.reply.pop();
        }
        let mut audio = microphone();
        audio.events.push_back(Input::Press);
        let mut dialogue = Dialogue::default();
        let connection = ready(Ok((&mut script, Route::Live)));
        let restart = super::super::press(
            &mut audio,
            &mut time::interval(POLL),
            |_: &[Exchange]| connection,
            &Port::default(),
            &mut dialogue,
        )
        .await?;
        assert!(restart && audio.playback_started && audio.played.is_empty());
        assert_eq!(
            matches!(script.sent.last(), Some(Outgoing::Finish)),
            after_idle
        );
        assert_eq!(
            dialogue::context(dialogue.recent()),
            json!([{"user":"Quel nombre ?", "orbe":null, "partial":true}])
        );
    }
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn a_direct_acknowledgement_without_a_call_preserves_corrections_and_cannot_dispatch()
-> Result<()> {
    let port = Port::default();
    let mut unused = port.ready();
    let mut dialogue = Dialogue::default();
    for (user, spoken, route) in [
        ("Le code est douze.", "Compris.", Route::Live),
        ("Je corrige, dix-sept.", "D’accord.", Route::Live),
        ("Où en es-tu ?", "En cours.", Route::Status),
        ("Travaille.", "Non.", Route::Work),
    ] {
        let (sent, text) = oneshot::channel();
        let (release, outcome) = oneshot::channel();
        let mut script = Script {
            events: [
                Incoming::Transcript(user.into()),
                Incoming::Spoken(spoken.into()),
                Incoming::Samples(vec![5]),
                Incoming::Idle,
            ]
            .into(),
            ..Script::default()
        };
        let mut audio = microphone();
        let mut timer = time::interval(POLL);
        let decide = async {
            assert_eq!(text.await?, user);
            release.send(Some(route)).unwrap();
            Result::Ok(())
        };
        tokio::try_join!(
            super::super::press(
                &mut audio,
                &mut timer,
                |_: &[Exchange]| ready(Ok((&mut script, Deferred(sent, outcome)))),
                &port,
                &mut dialogue,
            ),
            decide
        )?;
        assert!(matches!(
            script.sent.as_slice(),
            [
                Outgoing::Start,
                Outgoing::Samples(_),
                Outgoing::Samples(_),
                Outgoing::End,
                Outgoing::Finish
            ]
        ));
    }
    assert!(matches!(
        unused.try_recv(),
        Err(oneshot::error::TryRecvError::Empty)
    ));
    assert_eq!(
        dialogue::context(dialogue.recent()),
        json!([
            {"user":"Le code est douze.", "orbe":"Compris.", "partial":false},
            {"user":"Je corrige, dix-sept.", "orbe":"D’accord.", "partial":false}
        ])
    );
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn only_linked_work_carries_context_and_only_a_spoken_answer_can_replace_the_topic()
-> Result<()> {
    let mut dialogue = Dialogue::default();
    let mut first = Exchange::new("Quelle capitale ?");
    first.spoken("Tokyo.");
    dialogue.record(first);
    for route in [Route::Status, Route::Work, Route::FollowUp] {
        let port = Port::default();
        let request = port.ready();
        let mut script = conversation("Ajoute cette ville.", "C’est fait.");
        let terminal = async {
            let request = request.await?;
            assert_eq!(request.transcript, "Ajoute cette ville.");
            let answer = match request.intent {
                Intent::FollowUp(context) => {
                    assert_eq!(route, Route::FollowUp);
                    assert_eq!(
                        context,
                        json!([{"user":"Quelle capitale ?", "orbe":"Tokyo.", "partial":false}])
                            .to_string()
                    );
                    Answer {
                        speech: false,
                        message: "Private tool result".into(),
                        turn: Some(TurnId::new("one")?),
                        outcome: Outcome::Other,
                    }
                }
                Intent::Ask => {
                    assert_eq!(route, Route::Work);
                    Answer::notice(crate::voice::APPROVAL)
                }
                Intent::Verify(..) | Intent::Offline(_) => unreachable!(),
                Intent::Inspect(..) => {
                    assert_eq!(route, Route::Status);
                    Answer::notice("Working.")
                }
            };
            request.reply.send(answer).map_err(|_| "closed")?;
            Result::Ok(())
        };
        let mut audio = microphone();
        let mut timer = time::interval(POLL);
        let connection = ready(Ok((&mut script, route)));
        tokio::try_join!(
            super::super::press(
                &mut audio,
                &mut timer,
                |_: &[Exchange]| connection,
                &port,
                &mut dialogue
            ),
            terminal
        )?;
    }
    assert_eq!(
        dialogue::context(dialogue.recent()),
        json!([
            {"user":"Quelle capitale ?", "orbe":"Tokyo.", "partial":false},
            {"user":"Ajoute cette ville.", "orbe":"C’est fait.", "partial":false}
        ])
    );
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn missing_references_do_not_start_a_turn() -> Result<()> {
    let port = Port::default();
    let mut unused = port.ready();
    let mut script = conversation("Enregistre ce résultat.", "Quel résultat ?");
    press(
        &mut microphone(),
        &mut time::interval(POLL),
        ready(Ok((&mut script, Route::FollowUp))),
        &port,
    )
    .await?;
    assert!(matches!(
        unused.try_recv(),
        Err(oneshot::error::TryRecvError::Empty)
    ));
    assert!(
        matches!(&script.sent[4], Outgoing::Reply { response: Response::Status(text), .. } if text.contains("missing"))
    );
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn a_late_response_gets_a_separate_bounded_playback_deadline() -> Result<()> {
    let mut dialogue = Dialogue::default();
    let mut audio = microphone();
    let start = time::Instant::now();
    let mut script = conversation("Épelle Orbe.", "Orbe.");
    script.call_at = Some(start + RESPONSE_LIMIT - Duration::from_millis(300));
    script.reply[0] = Incoming::Samples(vec![1; 24_000]);
    let connection = ready(Ok((&mut script, Route::Live)));
    super::super::press(
        &mut audio,
        &mut time::interval(POLL),
        |_: &[Exchange]| connection,
        &Port::default(),
        &mut dialogue,
    )
    .await?;
    assert!(start.elapsed() > RESPONSE_LIMIT);
    assert_eq!(audio.queued, 0);
    assert_eq!(dialogue.recent()[0].reply.as_deref(), Some("Orbe."));
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn a_press_during_socket_close_keeps_an_already_drained_reply() -> Result<()> {
    for routed in [true, false] {
        let mut dialogue = Dialogue::default();
        let mut audio = microphone();
        let mut script = conversation("Six fois neuf ?", "Cinquante-quatre.");
        script.close = Close::Stalled;
        if !routed {
            script.events.pop_back();
            script.events.extend(script.reply.drain(..));
        }
        // Allow three device polls for 20 ms of audio. The socket still awaits its close.
        audio
            .events
            .extend((0..3).map(|_| Input::Samples(Vec::new())));
        audio.events.push_back(Input::Press);
        let connection = ready(Ok((&mut script, Route::Live)));
        let restart = super::super::press(
            &mut audio,
            &mut time::interval(POLL),
            |_: &[Exchange]| connection,
            &Port::default(),
            &mut dialogue,
        )
        .await?;
        assert!(restart && audio.playback_started);
        assert!(matches!(script.sent.last(), Some(Outgoing::Finish)));
        assert_eq!(
            dialogue.recent()[0].reply.as_deref(),
            Some("Cinquante-quatre.")
        );
    }
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn refusal_is_a_status_even_if_the_provider_invents_an_answer() -> Result<()> {
    let port = Port::default();
    let request = port.ready();
    let mut dialogue = Dialogue::default();
    let mut script = conversation("Demande le calcul à Codex.", "57.");
    let mut audio = microphone();
    let mut timer = time::interval(POLL);
    let refuse = async {
        request
            .await?
            .reply
            .send(Answer::notice(crate::controls::REFUSED))
            .map_err(|_| "closed")?;
        Result::Ok(())
    };
    let connection = ready(Ok((&mut script, Route::Work)));
    tokio::try_join!(
        super::super::press(
            &mut audio,
            &mut timer,
            |_: &[Exchange]| connection,
            &port,
            &mut dialogue
        ),
        refuse
    )?;
    assert!(
        matches!(&script.sent[4], Outgoing::Reply {response: Response::Status(text), ..} if text == crate::controls::REFUSED)
    );
    assert!(dialogue.recent().is_empty());
    Ok(())
}
