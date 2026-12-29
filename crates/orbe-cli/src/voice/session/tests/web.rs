use super::*;
use crate::voice::search::{self, Citation, Display, Failure, Page, Search};

struct Slow<'a>(&'a RefCell<Vec<Question>>);

impl Search for Slow<'_> {
    async fn lookup(&self, question: &Question) -> std::result::Result<Page, Failure> {
        self.0.borrow_mut().push(Question {
            text: question.text.clone(),
            subject: question.subject.clone(),
            source: Requirement::Any,
        });
        time::sleep(Duration::from_secs(2)).await;
        Ok(Page {
            answer: "Une réponse vérifiée.".into(),
            sources: vec![Citation {
                title: "example.org".into(),
                url: search::HttpsUrl::parse("https://example.org/news").unwrap(),
            }],
            suggestions: Vec::new(),
        })
    }
}

fn lookup_route(linked: bool) -> Route {
    Route::Lookup {
        linked,
        named: false,
    }
}

#[tokio::test(start_paused = true)]
async fn direct_late_and_duplicate_calls_cannot_leak_speech_or_repeat_a_lookup() -> Result<()> {
    for late in [false, true] {
        let port = Port::default();
        let calls = RefCell::new(Vec::<Question>::new());
        let mut codex = port.ready();
        let exercise = async {
            let question = format!("{} donne la source.", "é".repeat(513));
            let mut first = Script {
                events: [
                    Incoming::Samples(vec![91]),
                    Incoming::Transcript(question.clone()),
                    Incoming::Spoken("Already verified!".into()),
                    Incoming::Samples(vec![92]),
                ]
                .into(),
                ..Script::default()
            };
            if late {
                first.events.extend([call(), call()]);
            } else {
                first.events.push_back(Incoming::Idle);
            }
            let mut audio = microphone();
            press(
                &mut audio,
                &mut time::interval(POLL),
                ready(Ok((&mut first, lookup_route(false)))),
                &port,
            )
            .await?;
            assert!(!audio.playback_started);
            assert!(matches!(
                port.capsule.displayed_web().as_deref(),
                Some(Display::Pending)
            ));
            let mut next = Script {
                events: [call(), transcript()].into(),
                reply: vec![Incoming::Samples(vec![54]), Incoming::Idle],
                ..Script::default()
            };
            let mut audio = microphone();
            press(
                &mut audio,
                &mut time::interval(POLL),
                ready(Ok((&mut next, Route::Live))),
                &port,
            )
            .await?;
            assert_eq!(audio.played, [54]);
            assert_eq!(calls.borrow()[0].text, question);
            let extra = || Question {
                text: "Not queued".into(),
                subject: None,
                source: Requirement::Any,
            };
            assert!(!port.lookup(extra()));
            time::sleep(Duration::from_secs(3)).await;
            assert!(matches!(
                port.capsule.displayed_web().as_deref(),
                Some(Display::Found(_))
            ));
            assert!(!port.lookup(extra()));
            assert_eq!(
                port.search.announcement.take().as_deref(),
                Some("Une réponse vérifiée.")
            );
            assert_eq!(calls.borrow().len(), 1);
            assert!(matches!(
                codex.try_recv(),
                Err(oneshot::error::TryRecvError::Empty)
            ));
            Result::Ok(())
        };
        tokio::select! {
            biased;
            result = search::run(&port, Slow(&calls)) => result?,
            result = exercise => result?,
        }
        assert!(port.capsule.displayed_web().is_none());
    }
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn only_a_short_public_subject_crosses_the_boundary_and_exit_never_retries() -> Result<()> {
    let calls = RefCell::new(Vec::<Question>::new());
    let port = Port::default();
    let mut recent = [
        Exchange::new("VIOLET-71"),
        Exchange::new("Parlons de Tokyo."),
        Exchange::new("Rappelle le nom."),
    ];
    recent[2].spoken("Violet-71");
    recent[0].tool();
    let exercise = async {
        for subject in [
            Some("Violet-71"),
            Some("/private/path"),
            None,
            Some("Tokyo"),
        ] {
            let question = Question {
                text: "Et sa population ?".into(),
                subject: subject.map(str::to_owned),
                source: Requirement::Any,
            };
            lookup(&port, question, true, &recent);
        }
        time::sleep(POLL).await;
        assert!(matches!(
            port.capsule.displayed_web().as_deref(),
            Some(Display::Pending)
        ));
    };
    tokio::select! {
        biased;
        result = search::run(&port, Slow(&calls)) => result?,
        () = exercise => {}
    }
    assert!(port.capsule.displayed_web().is_none());
    assert!(
        timeout(Duration::from_secs(4), search::run(&port, Slow(&calls)))
            .await
            .is_err()
    );
    let calls = calls.borrow();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].subject.as_deref(), Some("Tokyo"));
    assert_eq!(calls[0].text, "Et sa population ?");
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn ambiguity_without_a_call_and_conflicting_requests_use_only_a_local_notice() -> Result<()> {
    let port = Port::default();
    let mut codex = port.ready();
    for route in [Route::Work, Route::Conflict, Route::Status] {
        let mut script = Script {
            events: [Incoming::Samples(vec![42]), transcript(), Incoming::Idle].into(),
            ..Script::default()
        };
        let mut audio = microphone();
        press(
            &mut audio,
            &mut time::interval(POLL),
            ready(Ok((&mut script, route))),
            &port,
        )
        .await?;
        assert!(!audio.playback_started);
        assert!(port.search.notice.take().is_some_and(|s| s.contains('?')));
        assert!(port.capsule.displayed_web().is_none());
        assert!(matches!(
            codex.try_recv(),
            Err(oneshot::error::TryRecvError::Empty)
        ));
    }
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn oversized_early_speech_and_a_refused_replay_do_not_escape_or_disable_voice() -> Result<()>
{
    let port = Port::default();
    let mut timer = time::interval(POLL);
    let mut audio = microphone();
    let mut early = Script {
        events: [
            Incoming::Samples(vec![1; 72_000]),
            Incoming::Samples(vec![2; 72_000]),
            transcript(),
            Incoming::Idle,
        ]
        .into(),
        ..Script::default()
    };
    press(
        &mut audio,
        &mut timer,
        ready(Ok((&mut early, Route::Live))),
        &port,
    )
    .await?;
    assert!(!audio.playback_started && port.search.notice.take().is_some());

    let request = port.ready();
    let mut replay = Script {
        events: [
            transcript(),
            call(),
            Incoming::Samples(vec![371]),
            Incoming::Idle,
        ]
        .into(),
        reply: vec![Incoming::Samples(vec![914]), Incoming::Idle],
        ..Script::default()
    };
    let mut audio = microphone();
    let refuse = async {
        request
            .await?
            .reply
            .send(Answer::notice("No proof."))
            .map_err(|_| "closed")?;
        Result::Ok(())
    };
    tokio::try_join!(
        press(
            &mut audio,
            &mut timer,
            ready(Ok((&mut replay, Route::Replay))),
            &port
        ),
        refuse
    )?;
    assert!(!audio.playback_started);
    assert!(
        port.search
            .notice
            .take()
            .is_some_and(|s| s.contains("relire"))
    );
    Ok(())
}
