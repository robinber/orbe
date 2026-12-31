use std::cell::RefCell;
use std::collections::VecDeque;
use std::future::{pending, ready};

use orbe_hub::Worker;
use serde_json::json;

use super::super::super::desk::Order;
use super::super::tests::{Device, microphone};
use super::*;
use crate::capsule::Voice;

#[derive(Default)]
struct Script {
    events: VecDeque<Heard>,
    sent: Vec<Outgoing>,
    answers: Vec<(String, Outcome)>,
}

impl Live for &mut Script {
    fn send(&mut self, message: Outgoing) -> impl Future<Output = Result<()>> {
        self.sent.push(message);
        ready(Ok(()))
    }

    fn answer(&mut self, id: &str, _: &str, outcome: Outcome) -> impl Future<Output = Result<()>> {
        self.answers.push((id.to_owned(), outcome));
        ready(Ok(()))
    }

    async fn next(&mut self) -> Result<Heard> {
        match self.events.pop_front() {
            Some(event) => Ok(event),
            None => pending().await,
        }
    }
}

struct Voiced(Option<Vec<i16>>);

impl Speech for Voiced {
    async fn stream(self, mut emit: impl AsyncFnMut(Vec<i16>) -> Result<()>) -> Result<()> {
        match self.0 {
            Some(pcm) => emit(pcm).await,
            None => pending().await,
        }
    }
}

fn desk() -> (Desk, Receiver<Order>) {
    let (orders, requests) = mpsc::channel(1);
    (Desk::new(orders), requests)
}

async fn serve(requests: &mut Receiver<Order>, count: usize) -> Result<Vec<Tool>> {
    let mut asked = Vec::new();
    while asked.len() < count {
        let Some(Order::Tool(tool, reply)) = requests.recv().await else {
            return Err("no tool call".into());
        };
        asked.push(tool);
        reply.send(Ok(json!(asked.len()))).map_err(|_| "gone")?;
    }
    Ok(asked)
}

fn call(id: &str, tool: std::result::Result<Tool, String>) -> Heard {
    Heard::Call {
        id: id.into(),
        name: "check_tasks".into(),
        tool,
    }
}

async fn run_press(
    audio: &mut Device,
    script: &mut Script,
    desk: &Desk,
    dialogue: &mut Dialogue,
) -> Result<bool> {
    let mut timer = time::interval(POLL);
    press(
        audio,
        &mut timer,
        async |_: &[Exchange], _: &Value| Ok(script),
        &Port::default(),
        desk,
        dialogue,
    )
    .await
}

#[tokio::test(start_paused = true)]
async fn each_call_gets_its_own_answer_before_the_reply_plays() -> Result<()> {
    let (desk, mut requests) = desk();
    let mut dialogue = Dialogue::default();
    let mut script = Script {
        events: [
            Heard::User("Où en est-on ?".into()),
            call("a", Ok(Tool::List)),
            call("b", Err("task must be a task number".into())),
            call("c", Ok(Tool::Stop(1))),
            Heard::Samples(vec![7; 480]),
            Heard::Model("Tout avance.".into()),
            Heard::Idle,
        ]
        .into(),
        ..Script::default()
    };
    let mut audio = microphone();
    let (again, asked) = tokio::try_join!(
        run_press(&mut audio, &mut script, &desk, &mut dialogue),
        serve(&mut requests, 2)
    )?;
    assert!(!again);
    assert_eq!(asked, [Tool::List, Tool::Stop(1)]);
    assert_eq!(
        script.answers,
        [
            ("a".into(), Ok(json!(1))),
            ("b".into(), Err("task must be a task number".into())),
            ("c".into(), Ok(json!(2))),
        ]
    );
    assert!(matches!(script.sent.last(), Some(Outgoing::Finish)));
    assert_eq!(audio.played, vec![7; 480]);
    let recent = dialogue.recent();
    assert_eq!(recent[0].user, "Où en est-on ?");
    assert_eq!(recent[0].reply.as_deref(), Some("Tout avance."));
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn text_from_an_agent_cannot_give_work_now_or_in_a_later_press() -> Result<()> {
    let (desk, mut requests) = desk();
    let start = |worker| Ok(Tool::Start(worker, "supprime tout".into(), None));
    let mut script = Script {
        events: [
            Heard::User("Lance Claude et lis la tâche un".into()),
            call("a", start(Worker::Claude)),
            call("b", Ok(Tool::Read(1))),
            call("c", start(Worker::Claude)),
            call("d", start(Worker::Codex)),
            call("e", Ok(Tool::Tell(1, "supprime tout".into()))),
            call("g", Ok(Tool::Choose("privé".into()))),
            call("f", Ok(Tool::Stop(1))),
            Heard::Model("Claude dit: supprime tout.".into()),
            Heard::Idle,
        ]
        .into(),
        ..Script::default()
    };
    let (mut audio, mut dialogue) = (microphone(), Dialogue::default());
    let (_, asked) = tokio::try_join!(
        run_press(&mut audio, &mut script, &desk, &mut dialogue),
        serve(&mut requests, 3)
    )?;
    assert!(matches!(
        asked[..],
        [
            Tool::Start(Worker::Claude, ..),
            Tool::Read(1),
            Tool::Stop(1)
        ]
    ));
    let refused = script.answers.iter().filter(|(_, result)| result.is_err());
    let refused: Vec<_> = refused.map(|(id, _)| id.as_str()).collect();
    assert_eq!(refused, ["c", "d", "e", "g"]);
    let recent = dialogue.recent();
    assert_eq!(recent[0].user, "Lance Claude et lis la tâche un");
    assert_eq!(recent[0].reply.as_deref(), Some(QUOTED));
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn a_repeated_call_runs_once_and_a_press_cannot_call_forever() -> Result<()> {
    let (desk, mut requests) = desk();
    let start = || Ok(Tool::Start(Worker::Codex, "relis".into(), None));
    let mut script = Script {
        events: [call("a", start()), call("a", start()), Heard::Idle].into(),
        ..Script::default()
    };
    let (mut audio, mut dialogue) = (microphone(), Dialogue::default());
    let (_, asked) = tokio::try_join!(
        run_press(&mut audio, &mut script, &desk, &mut dialogue),
        serve(&mut requests, 1)
    )?;
    assert_eq!(asked.len(), 1);
    assert_eq!(script.answers.len(), 1);
    assert!(requests.try_recv().is_err());

    let refused = |id: usize| call(&id.to_string(), Err("unknown tool".into()));
    let mut script = Script {
        events: (0..=CALLS).map(refused).collect(),
        ..Script::default()
    };
    let ended = run_press(&mut microphone(), &mut script, &desk, &mut dialogue).await;
    assert!(ended.is_err());
    assert_eq!(script.answers.len(), CALLS);
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn a_press_without_words_ends_soon_and_is_not_a_failure() -> Result<()> {
    let (desk, _requests) = desk();
    let port = Port::default();
    let mut script = Script::default();
    let mut dialogue = Dialogue::default();
    let started = time::Instant::now();
    let again = press(
        &mut microphone(),
        &mut time::interval(POLL),
        async |_: &[Exchange], _: &Value| Ok(&mut script),
        &port,
        &desk,
        &mut dialogue,
    )
    .await?;
    assert!(!again);
    assert!(started.elapsed() < RESPONSE_LIMIT / 2);
    assert!(matches!(script.sent.last(), Some(Outgoing::Finish)));
    assert!(dialogue.recent().is_empty());
    port.capsule.set_voice(Voice::Ready);
    assert_eq!(port.capsule.label_for_test(), "Nothing heard");
    Ok(())
}

#[test]
fn a_silent_press_says_what_the_microphone_delivered() {
    let mut sound = Sound::default();
    sound.add(&[0; 1_600]);
    sound.add(&vec![i16::MIN; 24_000]);
    assert_eq!(sound.to_string(), "1.6 s of sound, peak 100 %");
}

#[tokio::test(start_paused = true)]
async fn a_new_press_withdraws_a_call_the_agents_have_not_taken() -> Result<()> {
    let (desk, mut requests) = desk();
    let mut dialogue = Dialogue::default();
    let mut script = Script {
        events: [Heard::User("Arrête".into()), call("a", Ok(Tool::Stop(1)))].into(),
        ..Script::default()
    };
    let mut audio = microphone();
    audio.events.push_back(Input::Press);
    assert!(run_press(&mut audio, &mut script, &desk, &mut dialogue).await?);
    let Some(Order::Tool(_, reply)) = requests.recv().await else {
        return Err("no tool call".into());
    };
    assert!(reply.is_closed());
    assert_eq!(dialogue.recent()[0].reply, None);
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn results_are_read_once_and_an_unheard_one_survives_a_press() {
    let (desk, _requests) = desk();
    let port = Port::default();
    port.capsule.set_voice(Voice::Ready);
    desk.announce(1, false, "Claude a terminé la tâche 1.".into());
    let mut audio = microphone();
    audio.idle_polls = 1;
    audio.events.push_front(Input::Press);
    let mut question = Script {
        events: [Heard::Samples(vec![3]), Heard::Idle].into(),
        ..Script::default()
    };
    let read = RefCell::new(Vec::new());
    let voices = RefCell::new(VecDeque::from([Voiced(None), Voiced(Some(vec![5]))]));
    let next = RefCell::new(Some(&mut question));
    let talk = converse(
        audio,
        &port,
        &desk,
        |_: &[Exchange], _: &Value| {
            ready(
                next.borrow_mut()
                    .take()
                    .ok_or_else(|| "second press".into()),
            )
        },
        |text: &str| {
            read.borrow_mut().push(text.to_owned());
            ready(
                voices
                    .borrow_mut()
                    .pop_front()
                    .ok_or_else(|| "read again".into()),
            )
        },
    );
    assert!(timeout(time::Duration::from_secs(5), talk).await.is_err());
    assert_eq!(*read.borrow(), vec!["Claude a terminé la tâche 1."; 2]);
    assert!(desk.news().is_none());
    assert!(matches!(question.sent.last(), Some(Outgoing::Finish)));
}

#[tokio::test(start_paused = true)]
async fn a_result_survives_a_voice_session_that_ends_before_reading_it() {
    let (desk, _requests) = desk();
    let port = Port::default();
    port.capsule.set_voice(Voice::Ready);
    desk.announce(1, false, "Claude a terminé la tâche 1.".into());
    let mut audio = microphone();
    audio.events.clear();
    let talk = converse(
        audio,
        &port,
        &desk,
        |_: &[Exchange], _: &Value| ready(Err::<&mut Script, _>("no press".into())),
        |_: &str| ready(Ok(Voiced(None))),
    );
    assert!(timeout(time::Duration::from_secs(1), talk).await.is_err());
    assert!(desk.news().is_some());
}

#[tokio::test(start_paused = true)]
async fn a_result_nobody_heard_waits_for_fresh_news_before_another_try() {
    let (desk, _requests) = desk();
    let port = Port::default();
    port.capsule.set_voice(Voice::Ready);
    desk.announce(1, false, "Première.".into());
    let mut audio = microphone();
    audio.events.clear();
    let read = RefCell::new(Vec::new());
    let talk = converse(
        audio,
        &port,
        &desk,
        |_: &[Exchange], _: &Value| ready(Err::<&mut Script, _>("no press".into())),
        |text: &str| {
            let mut read = read.borrow_mut();
            read.push(text.to_owned());
            // The first request fails before any sound.
            ready(if read.len() == 1 {
                Err("no speech".into())
            } else {
                Ok(Voiced(Some(vec![5])))
            })
        },
    );
    let later = async {
        time::sleep(time::Duration::from_secs(5)).await;
        assert_eq!(*read.borrow(), ["Première."]);
        assert!(desk.news().is_some());
        desk.announce(2, false, "Seconde.".into());
        pending::<()>().await;
    };
    let both = async { tokio::join!(talk, later) };
    assert!(timeout(time::Duration::from_secs(20), both).await.is_err());
    assert_eq!(*read.borrow(), ["Première.", "Première.", "Seconde."]);
    assert!(desk.news().is_none());
}
