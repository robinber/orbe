use super::*;
use std::collections::VecDeque;
use std::future::{pending, ready};

#[derive(Default)]
struct Device {
    events: VecDeque<Input>,
    played: Vec<i16>,
    playback_started: bool,
}

impl Audio for Device {
    fn open(_: &str, _: &str) -> Result<Self> {
        Ok(Self::default())
    }

    fn poll(&mut self) -> Result<Option<Input>> {
        Ok(self.events.pop_front())
    }

    fn play(&mut self, pcm: &[i16]) -> Result<()> {
        self.playback_started = true;
        self.played.extend_from_slice(pcm);
        Ok(())
    }

    fn flush(&mut self) {
        self.played.clear();
    }
}

#[derive(Default)]
struct Script {
    events: VecDeque<Incoming>,
    sent: Vec<Outgoing>,
    stall: bool,
}

impl Provider for &mut Script {
    fn connect() -> impl Future<Output = Result<Self>> {
        ready(Err("offline".into()))
    }

    async fn send(&mut self, message: Outgoing) -> Result<()> {
        self.sent.push(message);
        if self.stall { pending().await } else { Ok(()) }
    }

    async fn next(&mut self) -> Result<Incoming> {
        match self.events.pop_front() {
            Some(event) => Ok(event),
            None => pending().await,
        }
    }
}

fn call() -> Incoming {
    Incoming::Call { id: "c".into() }
}

fn transcript() -> Incoming {
    Incoming::Transcript("Épelle Orbe".into())
}

fn microphone() -> Device {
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
async fn preserves_early_syllables_and_accepts_either_event_order() -> Result<()> {
    for pair in [[call(), transcript()], [transcript(), call()]] {
        let mut audio = microphone();
        let mut script = Script::default();
        script.events.extend(pair);
        script
            .events
            .extend([Incoming::Samples(vec![4, -4]), Incoming::Idle]);
        let connect = async {
            time::sleep(Duration::from_secs(1)).await;
            Ok(&mut script)
        };
        assert!(!press(&mut audio, &mut time::interval(POLL), connect).await?);
        assert!(matches!(script.sent.as_slice(), [
            Outgoing::Start, Outgoing::Samples(first), Outgoing::Samples(last),
            Outgoing::End, Outgoing::Reply {id, ..}, Outgoing::Finish
        ] if first == &[1] && last == &[2] && id == "c"));
        assert_eq!(audio.played, [4, -4]);
    }
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn refuses_unpaired_or_ambiguous_calls_and_never_responds_twice() -> Result<()> {
    for (events, replies) in [
        (vec![call(), Incoming::Idle], 0),
        (vec![call(), Incoming::Transcript(" ".into())], 0),
        (vec![transcript(), transcript(), call()], 0),
        (vec![call(), call(), transcript()], 0),
        (vec![call(), transcript(), call()], 1),
        (vec![transcript(), Incoming::Interrupted, call()], 0),
    ] {
        let mut script = Script {
            events: events.into(),
            ..Script::default()
        };
        let result = press(
            &mut microphone(),
            &mut time::interval(POLL),
            ready(Ok(&mut script)),
        )
        .await;
        assert!(result.is_err());
        assert_eq!(
            script
                .sent
                .iter()
                .filter(|m| matches!(m, Outgoing::Reply { .. }))
                .count(),
            replies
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
        press(&mut audio, &mut timer, ready(Ok(&mut script))),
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
            events: [Incoming::Samples(vec![9]), call()].into(),
            ..Script::default()
        };
        assert_eq!(
            press(
                &mut audio,
                &mut time::interval(POLL),
                ready(Ok(&mut script))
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
async fn an_empty_tap_stays_local_and_keeps_voice_available() -> Result<()> {
    let mut audio = Device {
        events: [Input::Samples(Vec::new()), Input::Release].into(),
        ..Device::default()
    };
    let connect = pending::<Result<&mut Script>>();
    assert!(!press(&mut audio, &mut time::interval(POLL), connect).await?);
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn overflow_discards_the_utterance_instead_of_truncating_it() {
    let mut audio = Device::default();
    audio
        .events
        .extend((0..=INPUT_BLOCKS).map(|_| Input::Samples(vec![0])));
    let slow = pending::<Result<&mut Script>>();
    let result = press(&mut audio, &mut time::interval(POLL), slow).await;
    assert!(result.unwrap_err().to_string().contains("overflow"));
}
