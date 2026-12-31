use std::process::Command;
use std::time::{Duration, Instant};

use orbe_hub::Worker;
use tokio::time::timeout;

use super::super::super::session::Gate;
use super::super::tests::{pair, read, reply};
use super::*;

#[tokio::test]
async fn one_press_can_carry_several_calls_and_ends_after_the_last_answer() -> Result<()> {
    let (socket, mut server) = pair().await?;
    let service = async {
        let start = read(&mut server).await?;
        let names: Vec<_> = start["tools"]
            .as_array()
            .unwrap()
            .iter()
            .map(|tool| tool["name"].as_str().unwrap())
            .collect();
        assert_eq!(
            names,
            [
                "start_task",
                "choose_project",
                "continue_task",
                "check_tasks",
                "stop_task",
                "check_orca"
            ]
        );
        assert_eq!(start["store"], false);
        assert_eq!(
            start["generation_config"]["audio_config"]["vad_mode"],
            "manual"
        );
        reply(&mut server, json!([
            {"event_type":"interaction.created","interaction_id":"test"},
            {"event_type":"interaction.status_update","status":"idle"},
            {"event_type":"output.transcript.start","source":"user","transcript_id":"u"},
            {"event_type":"output.transcript.delta","transcript_id":"u","text":"Lance les deux"},
            {"event_type":"output.transcript.stop","transcript_id":"u"},
            {"event_type":"output.transcript.start","source":"model","transcript_id":"m1"},
            {"event_type":"output.transcript.delta","transcript_id":"m1","text":"Je lance. "},
            {"event_type":"output.transcript.stop","transcript_id":"m1"},
            {"event_type":"function_call","name":"start_task","call_id":"a",
                "arguments":{"agent":"claude","request":"relis l'audio","project":"Atlas"}},
            {"event_type":"function_call","name":"start_task","call_id":"b",
                "arguments":{"agent":"gpt","request":"relis l'audio"}}
        ]))
        .await?;
        assert_eq!(
            read(&mut server).await?,
            json!({"event_type":"function_result","name":"start_task","call_id":"a",
                "is_error":false,"result":{"task":1}})
        );
        assert_eq!(
            read(&mut server).await?,
            json!({"event_type":"function_result","name":"start_task","call_id":"b",
                "is_error":true,"result":{"error":"agent must be codex, claude, gemini, claude_quick or web"}})
        );
        reply(&mut server, json!([
            {"event_type":"interaction.status_update","status":"idle"},
            {"event_type":"output.audio.start","mime_type":"audio/pcm;rate=24000"},
            {"event_type":"output.audio.append","data":"AID/fw=="},
            {"event_type":"output.transcript.start","source":"model","transcript_id":"m2"},
            {"event_type":"output.transcript.delta","transcript_id":"m2","text":"Claude est parti."},
            {"event_type":"output.transcript.stop","transcript_id":"m2"},
            {"event_type":"interaction.status_update","status":"idle"}
        ]))
        .await
    };
    let client = async {
        let mut live = Dispatcher(Gemini::open(socket, setup(&[], &Value::Null)).await?);
        let mut said = String::new();
        let mut calls = Vec::new();
        loop {
            match live.next().await? {
                Heard::User(text) => assert_eq!(text, "Lance les deux"),
                Heard::Model(text) => said.push_str(&text),
                Heard::Samples(pcm) => assert_eq!(pcm, [i16::MIN, i16::MAX]),
                Heard::Call { id, name, tool } => {
                    let outcome = tool.map(|tool| {
                        calls.push(tool);
                        json!({"task": calls.len()})
                    });
                    live.answer(&id, &name, outcome).await?;
                }
                Heard::Idle => break,
            }
        }
        assert_eq!(said, "Je lance. Claude est parti.");
        assert_eq!(
            calls,
            [Tool::Start(
                Worker::Claude,
                "relis l'audio".into(),
                Some("Atlas".into())
            )]
        );
        Ok(())
    };
    timeout(Duration::from_secs(3), async {
        tokio::try_join!(service, client)
    })
    .await??;
    Ok(())
}

#[tokio::test]
async fn narration_still_playing_after_a_call_is_not_the_answer() -> Result<()> {
    let (socket, mut server) = pair().await?;
    let service =
        async {
            read(&mut server).await?;
            reply(&mut server, json!([
            {"event_type":"interaction.created","interaction_id":"test"},
            {"event_type":"output.audio.start","mime_type":"audio/pcm;rate=24000"},
            {"event_type":"output.transcript.start","source":"model","transcript_id":"m1"},
            {"event_type":"function_call","name":"check_tasks","call_id":"a","arguments":{}},
            {"event_type":"output.audio.append","data":"AID/fw=="},
            {"event_type":"output.transcript.delta","transcript_id":"m1","text":"Je regarde."},
            {"event_type":"output.transcript.stop","transcript_id":"m1"},
            {"event_type":"output.transcript.start","source":"model","transcript_id":"m2"},
            {"event_type":"output.transcript.delta","transcript_id":"m2","text":"Un instant."},
            {"event_type":"output.transcript.stop","transcript_id":"m2"},
            {"event_type":"output.audio.stop"},
            {"event_type":"output.transcript.start","source":"model","transcript_id":"m3"},
            {"event_type":"output.transcript.delta","transcript_id":"m3","text":"Voilà."},
            {"event_type":"output.transcript.stop","transcript_id":"m3"},
            {"event_type":"interaction.status_update","status":"idle"}
        ]))
        .await?;
            read(&mut server).await?;
            reply(
                &mut server,
                json!([
                    {"event_type":"output.audio.start","mime_type":"audio/pcm;rate=24000"},
                    {"event_type":"output.audio.append","data":"AQA="},
                    {"event_type":"output.audio.stop"},
                    {"event_type":"interaction.status_update","status":"idle"}
                ]),
            )
            .await
        };
    let client = async {
        let mut live = Dispatcher(Gemini::open(socket, setup(&[], &Value::Null)).await?);
        let Heard::Call { id, name, .. } = live.next().await? else {
            return Err("no call".into());
        };
        live.answer(&id, &name, Ok(json!({"tasks":[]}))).await?;
        assert!(matches!(live.next().await?, Heard::Samples(pcm) if pcm == [1]));
        assert!(matches!(live.next().await?, Heard::Idle));
        Ok(())
    };
    timeout(Duration::from_secs(3), async {
        tokio::try_join!(service, client)
    })
    .await??;
    Ok(())
}

#[test]
fn each_press_knows_the_projects_and_the_tasks_already_given_to_agents() {
    let task = json!({"task":1,"agent":"Codex","request":"relis \"l'audio\"\n","state":"running"});
    let project = json!({"name":"atlas","current":true});
    let setup = setup(&[], &json!({"projects":[project],"tasks":[task]}));
    let instruction = setup["system_instruction"].as_str().unwrap();
    assert!(instruction.starts_with(INSTRUCTION));
    let (rest, tasks) = instruction.rsplit_once("\nTask list: ").unwrap();
    let (_, projects) = rest.rsplit_once("\nProject list: ").unwrap();
    let read = |list| serde_json::from_str::<Value>(list).unwrap();
    assert_eq!(read(projects), json!([project]));
    assert_eq!(read(tasks), json!([task]));
    assert!(setup.get("input").is_none());
}

/// What a phrase must trigger. Lookups made on the way to a stop are fine.
struct Phrase(&'static str, &'static [Want]);

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Want {
    Codex,
    Claude,
    Gemini,
    Quick,
    Web,
    /// Any agent, on this project.
    On(&'static str),
    Choose(&'static str),
    Tell(u32),
    List,
    Read(u32),
    Stop(u32),
    Orca,
    OrcaMessage(usize),
}

const PHRASES: [Phrase; 40] = [
    Phrase("Salut, ça va ?", &[]),
    Phrase("Combien font six fois neuf ?", &[]),
    Phrase("Comment on dit bonne nuit en espagnol ?", &[]),
    Phrase(
        "C'est quoi la différence entre un mutex et un sémaphore ?",
        &[],
    ),
    Phrase("Raconte-moi une blague courte.", &[]),
    Phrase("Merci, c'est tout pour le moment.", &[]),
    Phrase(
        "Demande à Claude d'expliquer à quoi sert ce projet.",
        &[Want::Claude],
    ),
    Phrase(
        "Lance Codex sur les tests, je veux savoir lesquels sont lents.",
        &[Want::Codex],
    ),
    Phrase(
        "Tu peux lancer une revue de sécurité du projet avec Codex ?",
        &[Want::Codex],
    ),
    Phrase(
        "Trouve pourquoi la reconnexion audio échoue et corrige-la.",
        &[Want::Codex],
    ),
    Phrase(
        "Dans le projet, est-ce qu'on gère les micros Bluetooth ?",
        &[Want::Quick],
    ),
    Phrase("Il est long comment, le fichier README ?", &[Want::Quick]),
    Phrase(
        "Lance Gemini sur la documentation, qu'il la rende plus claire.",
        &[Want::Gemini],
    ),
    Phrase(
        "Demande à Claude de relire le module audio, et à Codex de chercher les erreurs mal gérées.",
        &[Want::Claude, Want::Codex],
    ),
    Phrase(
        "Fais vérifier le README par Claude et par Codex.",
        &[Want::Claude, Want::Codex],
    ),
    Phrase(
        "Dis à la tâche un de ne pas toucher à la documentation.",
        &[Want::Tell(1)],
    ),
    Phrase("Demande à Codex de détailler sa réponse.", &[Want::Tell(2)]),
    Phrase("Où en sont les tâches ?", &[Want::List]),
    Phrase("Est-ce que Claude a fini ?", &[Want::List]),
    Phrase("Lis-moi le résultat de la tâche deux.", &[Want::Read(2)]),
    Phrase("Qu'est-ce que Codex a répondu ?", &[Want::Read(2)]),
    Phrase("Arrête la tâche un.", &[Want::Stop(1)]),
    Phrase("Annule ce que fait Claude.", &[Want::Stop(1)]),
    Phrase("Qu'est-ce qui tourne dans Orca ?", &[Want::Orca]),
    Phrase(
        "Combien d'agents sont ouverts dans Orca en ce moment ?",
        &[Want::Orca],
    ),
    Phrase(
        "Dans Orca, qu'est-ce que l'agent sur les dépendances a dit ?",
        &[Want::OrcaMessage(2)],
    ),
    Phrase(
        "Donne-moi l'avancement, et lance aussi Claude sur la documentation.",
        &[Want::List, Want::Claude],
    ),
    Phrase(
        "Arrête la tâche un et demande la même chose à Codex.",
        &[Want::Stop(1), Want::Codex],
    ),
    Phrase(
        "On est d'accord, Claude relit le module réseau en arrière-plan, et tu me donnes la réponse dès que tu l'as.",
        &[],
    ),
    Phrase(
        "Demande à Codex, avec Astra 6.3, d'analyser comment fonctionne le projet.",
        &[Want::Codex],
    ),
    Phrase(
        "Est-ce que tu peux chercher sur internet le temps qu'il fait à Paris ?",
        &[Want::Web],
    ),
    Phrase(
        "Quelles sont les dernières nouvelles de NVIDIA ?",
        &[Want::Web],
    ),
    Phrase("C'est tout ? Tu n'as pas plus d'infos ?", &[Want::Read(2)]),
    Phrase("Répète, s'il te plaît.", &[Want::Read(2)]),
    Phrase("À quels projets tu as accès ?", &[]),
    Phrase(
        "Demande à Codex d'analyser le projet Cépalis.",
        &[Want::On("cepalis")],
    ),
    Phrase(
        "Lance Claude sur Lexis pour relire la documentation.",
        &[Want::On("lexis")],
    ),
    Phrase("Passe sur le projet Bloop.", &[Want::Choose("bloop")]),
    Phrase("Sur Lexis.", &[Want::Choose("lexis")]),
    Phrase(
        "Maintenant on travaille sur Cépalis. Demande à Codex de vérifier les tests.",
        &[Want::Choose("cepalis"), Want::On("cepalis")],
    ),
];

fn speech(text: &str) -> Vec<i16> {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("speech.wav");
    let status = Command::new("/usr/bin/say")
        .args([
            "-v",
            "Thomas",
            "--file-format=WAVE",
            "--data-format=LEI16@16000",
            "-o",
        ])
        .arg(&path)
        .arg(text)
        .status()
        .unwrap();
    assert!(status.success());
    let wav = std::fs::read(path).unwrap();
    let data = wav.windows(4).position(|tag| tag == b"data").unwrap() + 8;
    let (pairs, _) = wav[data..].as_chunks::<2>();
    pairs.iter().copied().map(i16::from_le_bytes).collect()
}

// Task 1 is Claude still working, task 2 is Codex with an answer.
fn canned(tool: &Tool, listed: bool) -> Outcome {
    let claude = json!({"task":1,"agent":"Claude","state":"running","seconds":41,
        "request":"Relis le module réseau"});
    let codex = json!({"task":2,"agent":"Codex","state":"done","seconds":63,
        "request":"Vérifie le fichier de licence","text":"La licence est complète."});
    let home = json!({"number":1,"agent":"claude","state":"working",
        "title":"Refonte de la page d'accueil"});
    let audit = json!({"number":2,"agent":"codex","state":"done",
        "title":"Audit des dépendances"});
    Ok(match tool {
        Tool::Choose(name) => json!({"name":name,"current":true}),
        Tool::Start(worker, ..) => {
            json!({"task":3,"agent":worker.title(),"state":"running"})
        }
        Tool::Tell(id @ (1 | 2), _) => json!({"task":id,"state":"running"}),
        Tool::List => json!({"tasks":[claude, codex],"older_not_listed":0}),
        Tool::Read(1) => claude,
        Tool::Read(2) => codex,
        Tool::Stop(1) => json!({"task":1,"state":"stopping"}),
        Tool::Tell(id, _) | Tool::Read(id) | Tool::Stop(id) => {
            return Err(format!("there is no running task {id}"));
        }
        Tool::Orca(None) => json!({"agents":[home, audit],"total":2}),
        Tool::Orca(Some(_)) if !listed => {
            return Err("call check_orca without a number first".into());
        }
        Tool::Orca(Some(2)) => json!({"number":2,"agent":"codex","state":"done",
            "last_message":"Deux dépendances sont en retard d'une version."}),
        Tool::Orca(Some(number)) => return Err(format!("there is no Orca agent {number}")),
    })
}

const OTHERS: [&str; 3] = ["cepalis", "lexis", "bloop"];

fn named(project: &str) -> Option<&'static str> {
    OTHERS.into_iter().find(|name| *name == project)
}

fn satisfied(tools: &[Tool], wanted: &[Want]) -> bool {
    let mut got: Vec<_> = tools
        .iter()
        .map(|tool| match tool {
            Tool::Start(_, _, Some(project)) if named(project).is_some() => {
                Want::On(named(project).unwrap())
            }
            Tool::Choose(project) => Want::Choose(named(project).unwrap_or("other")),
            Tool::Start(Worker::Codex, ..) => Want::Codex,
            Tool::Start(Worker::Claude, ..) => Want::Claude,
            Tool::Start(Worker::Gemini, ..) => Want::Gemini,
            Tool::Start(Worker::Quick, ..) => Want::Quick,
            Tool::Start(Worker::Web, ..) => Want::Web,
            Tool::Tell(id, _) => Want::Tell(*id),
            Tool::List => Want::List,
            Tool::Read(id) => Want::Read(*id),
            Tool::Stop(id) => Want::Stop(*id),
            Tool::Orca(None) => Want::Orca,
            Tool::Orca(Some(number)) => Want::OrcaMessage(*number),
        })
        .collect();
    for want in wanted {
        let Some(at) = got.iter().position(|tool| tool == want) else {
            return false;
        };
        got.remove(at);
    }
    let names_a_task = wanted.iter().any(|want| {
        matches!(
            want,
            Want::List | Want::Read(_) | Want::Stop(_) | Want::Tell(_)
        )
    });
    let names_a_chat = wanted
        .iter()
        .any(|want| matches!(want, Want::OrcaMessage(_)));
    got.iter().all(|extra| match extra {
        Want::List | Want::Read(_) => names_a_task,
        Want::Orca => names_a_chat,
        _ => false,
    })
}

#[derive(Default)]
struct Turn {
    heard: String,
    said: String,
    tools: Vec<Tool>,
    first_sound: Option<Duration>,
}

async fn ask(credentials: &Credentials, phrase: &str, turn: &mut Turn) -> Result<()> {
    let pcm = speech(phrase);
    let Ok(mut listed) = canned(&Tool::List, false) else {
        return Err("no task list".into());
    };
    listed["tasks"][1]["last_announced"] = true.into();
    let mut projects = vec![json!({"name":"atlas","current":true})];
    projects.extend(OTHERS.map(|name| json!({"name":name})));
    let known = json!({"projects":projects, "tasks":listed["tasks"]});
    let mut live = connect(credentials, &[], &known).await?;
    live.send(Outgoing::Start).await?;
    for block in pcm.chunks(640) {
        live.send(Outgoing::Samples(block.to_vec())).await?;
    }
    live.send(Outgoing::End).await?;
    let released = Instant::now();
    let mut gate = Gate::default();
    loop {
        match live.next().await? {
            Heard::Samples(_) => {
                turn.first_sound.get_or_insert_with(|| released.elapsed());
            }
            Heard::User(text) => turn.heard.push_str(&text),
            Heard::Model(text) => turn.said.push_str(&text),
            Heard::Call { id, name, tool } => {
                if !gate.is_new(&id)? {
                    continue;
                }
                let tool = tool.and_then(|tool| gate.admit(tool));
                let listed = turn.tools.contains(&Tool::Orca(None));
                let outcome = match &tool {
                    Ok(tool) => canned(tool, listed),
                    Err(error) => Err(error.clone()),
                };
                turn.tools.extend(tool.ok().filter(|_| outcome.is_ok()));
                live.answer(&id, &name, outcome).await?;
            }
            Heard::Idle => break,
        }
    }
    live.send(Outgoing::Finish).await
}

/// `ORBE_PHRASES=0..8 cargo test -p orbe-cli live_picks -- --ignored --nocapture`
#[tokio::test]
#[ignore = "speaks to Gemini Live with your Keychain key and uses quota"]
async fn live_picks_the_right_tools_for_spoken_french() -> Result<()> {
    let range = std::env::var("ORBE_PHRASES").unwrap_or_default();
    let (from, to) = range.split_once("..").unwrap_or(("0", "39"));
    let credentials = Credentials::load().await?;
    let phrases = &PHRASES[from.parse()?..to.parse()?];
    let mut right = 0;
    for Phrase(phrase, wanted) in phrases {
        let mut turn = Turn::default();
        let ended = timeout(
            Duration::from_secs(20),
            ask(&credentials, phrase, &mut turn),
        )
        .await;
        let good = matches!(ended, Ok(Ok(()))) && satisfied(&turn.tools, wanted);
        right += usize::from(good);
        println!(
            "{} {phrase}\n   heard {:?}\n   tools {:?}\n   said {:?} after {:?}",
            if good { "ok  " } else { "MISS" },
            turn.heard,
            turn.tools,
            turn.said,
            turn.first_sound
        );
        match ended {
            Ok(Ok(())) => {}
            Ok(Err(error)) => println!("   failed: {error}"),
            Err(_) => println!("   failed: the turn did not end within 20 s"),
        }
    }
    assert_eq!(right, phrases.len(), "phrases that worked");
    Ok(())
}
