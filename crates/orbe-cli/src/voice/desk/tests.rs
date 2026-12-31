use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use orbe_hub::Programs;
use tempfile::TempDir;
use tokio::net::UnixListener;
use tokio::sync::mpsc;
use tokio::time::timeout;
use tokio_tungstenite::{accept_async, tungstenite::Message};

use super::*;

const LIMIT: Duration = Duration::from_secs(10);

// Quick questions run the request as a shell script. Orca lists the agents file.
// Codex connects to the socket named "server" in this directory.
fn hub() -> (Hub, TempDir) {
    let dir = tempfile::tempdir_in("/tmp").unwrap();
    let program = |name: &str, script: &str| {
        let path = dir.path().join(name);
        fs::write(&path, format!("#!/bin/sh\n{script}\n")).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).unwrap();
        path
    };
    let claude = r#"[ "$3" != auth ] || {
        echo '{"loggedIn":true,"authMethod":"claude.ai","apiProvider":"firstParty","subscriptionType":"max"}'
        exit
    }
    echo '{"type":"system","subtype":"init","apiKeySource":"none"}'
    exec /bin/sh /dev/stdin"#;
    let orca = r#"if [ "$1" = worktree ]; then exec cat "${0%/*}/worktrees"; fi
    printf '{"ok":true,"result":{"truncated":false,"agents":%s}}' "$(cat "${0%/*}/agents")""#;
    let programs = Programs {
        codex: program(
            "codex",
            "ln -s \"${0%/*}/server\" \"${5#unix://}\"; exec sleep 120",
        ),
        claude: program("claude", claude),
        orca: program("orca", orca),
    };
    let project = dir.path().join("project");
    fs::create_dir(&project).unwrap();
    let hub = Hub::new(programs, &project.canonicalize().unwrap(), dir.path());
    (hub, dir)
}

fn answer(text: &str) -> String {
    format!("echo '{{\"type\":\"result\",\"is_error\":false,\"result\":\"{text}\"}}'\nexit 0")
}

// Ask for one write and return the user's answer as the result of the turn.
async fn app_server(listener: UnixListener, project: &Path) {
    loop {
        let (stream, _) = listener.accept().await.unwrap();
        // The hub first checks that the socket opens, without a handshake.
        let Ok(mut socket) = accept_async(stream).await else {
            continue;
        };
        let thread = json!({"id":"t", "ephemeral":false, "cwd":project, "turns":[]});
        let mut granted = Value::Null;
        while let Some(Ok(message)) = socket.next().await {
            let Ok(request) = serde_json::from_str::<Value>(message.to_text().unwrap()) else {
                break;
            };
            let turn = |status: &str, text: &str| {
                json!({"id":"turn", "status":status, "itemsView":"full",
                    "items":[{"type":"agentMessage", "text":text}]})
            };
            let mut events = Vec::new();
            let result = match request["method"].as_str() {
                Some("account/read") => {
                    json!({"account":{"type":"chatgpt"}, "requiresOpenaiAuth":true})
                }
                Some("thread/start") => json!({"thread":thread, "cwd":project,
                    "approvalPolicy":"on-request", "approvalsReviewer":"user",
                    "sandbox":{"type":"readOnly", "networkAccess":false}}),
                Some("thread/read") => json!({"thread":thread}),
                Some("turn/start") => {
                    events.push(
                        json!({"id":"ask", "method":"item/permissions/requestApproval",
                        "params":{"threadId":"t", "turnId":"turn", "itemId":"p",
                        "environmentId":"local", "cwd":project, "reason":"Corriger le test",
                        "permissions":{"fileSystem":{"write":[project]}}}}),
                    );
                    json!({"turn":{"id":"turn"}})
                }
                Some("thread/turns/list") => json!({"nextCursor":null,
                    "data":[turn("completed", &granted.to_string())]}),
                Some("initialized") => continue,
                Some(_) => json!({}),
                None => {
                    granted = request["result"]["permissions"].clone();
                    let done = json!({"method":"turn/completed", "params":{"threadId":"t",
                        "turnId":"turn", "turn":{"id":"turn", "status":"completed"}}});
                    socket.send(Message::text(done.to_string())).await.unwrap();
                    continue;
                }
            };
            events.insert(0, json!({"id":request["id"], "result":result}));
            for event in events {
                socket.send(Message::text(event.to_string())).await.unwrap();
            }
        }
    }
}

async fn with_desk(check: impl AsyncFnOnce(&Desk, &Path, &capsule::State)) {
    let (mut hub, dir) = hub();
    let (orders, requests) = mpsc::channel(1);
    let desk = Desk::new(orders);
    let capsule = capsule::State::default();
    let project = dir.path().join("project").canonicalize().unwrap();
    let listener = UnixListener::bind(dir.path().join("server")).unwrap();
    let serve = desk.serve(&mut hub, requests, &capsule);
    let run = async {
        tokio::select! {
            ended = serve => panic!("{ended:?}"),
            () = app_server(listener, &project) => {}
            () = check(&desk, &project, &capsule) => {}
        }
    };
    timeout(LIMIT, run).await.unwrap();
}

#[test]
fn tool_calls_need_a_known_agent_a_request_and_a_task_number() {
    let parse = |name, arguments| Tool::parse(name, &arguments);
    for (agent, worker) in [
        ("codex", Worker::Codex),
        ("claude", Worker::Claude),
        ("gemini", Worker::Gemini),
        ("claude_quick", Worker::Quick),
        ("web", Worker::Web),
    ] {
        assert_eq!(
            parse("start_task", json!({"agent":agent, "request":" relis "})),
            Ok(Tool::Start(worker, "relis".into(), None))
        );
    }
    assert_eq!(
        parse("continue_task", json!({"task":2, "request":"encore"})),
        Ok(Tool::Tell(2, "encore".into()))
    );
    assert_eq!(parse("check_tasks", json!({})), Ok(Tool::List));
    assert_eq!(parse("check_tasks", json!({"task":2})), Ok(Tool::Read(2)));
    assert_eq!(parse("stop_task", json!({"task":2})), Ok(Tool::Stop(2)));
    assert_eq!(parse("check_orca", json!({})), Ok(Tool::Orca(None)));
    assert_eq!(
        parse("check_orca", json!({"agent":2})),
        Ok(Tool::Orca(Some(2)))
    );
    for (name, arguments) in [
        ("start_task", json!({"request":"relis"})),
        ("start_task", json!({"agent":"gpt", "request":"relis"})),
        ("start_task", json!({"agent":"codex", "request":" "})),
        ("continue_task", json!({"request":"encore"})),
        ("check_tasks", json!({"task":"deux"})),
        ("stop_task", json!({"task":-1})),
        ("stop_task", json!({})),
        ("approve", json!({"task":1})),
    ] {
        assert!(parse(name, arguments).is_err(), "{name}");
    }
}

#[tokio::test]
async fn a_result_waits_for_the_voice_unless_it_was_already_asked() {
    with_desk(async |desk, project, _| {
        let quick = |body: &str| Tool::Start(Worker::Quick, body.to_owned(), None);
        let slow = format!(
            "until [ -e go ]; do sleep 0.01; done\n{}",
            answer("Tout va bien.")
        );
        assert_eq!(desk.call(quick(&slow)).await.unwrap()["task"], 1);
        assert_eq!(desk.call(quick("exit 1")).await.unwrap()["task"], 2);
        desk.ready.notified().await;
        let listed = desk.call(Tool::List).await.unwrap();
        assert_eq!(listed["tasks"][0]["state"], "running");
        assert_eq!(listed["tasks"][1]["state"], "failed");
        let known = &desk.known()["tasks"];
        assert_eq!(known.as_array().unwrap().len(), 2);
        assert_eq!(known[0]["state"], "running");
        assert_eq!(known[1]["state"], "failed");
        assert_eq!(known[1]["request"], "exit 1");
        let news = desk.news().unwrap();
        assert_eq!(news.text, "La tâche 2 de Claude n'a pas abouti.");
        desk.call(Tool::Read(2)).await.unwrap();
        assert_eq!(desk.news(), Some(news));
        desk.told(2);
        assert!(desk.news().is_none());

        fs::write(project.join("go"), []).unwrap();
        while desk.news().is_none() {
            desk.ready.notified().await;
        }
        let news = desk.news().unwrap();
        assert_eq!(news.text, "Claude a terminé la tâche 1. Tout va bien.");
        assert!(desk.known()["tasks"][0].get("last_announced").is_none());
        desk.heard(&news);
        assert!(desk.news().is_none());
        assert_eq!(desk.known()["tasks"][0]["last_announced"], true);
        assert!(desk.known()["tasks"][1].get("last_announced").is_none());
        let read = desk.call(Tool::Read(1)).await.unwrap();
        assert_eq!(read["text"], "Tout va bien.");
        assert!(desk.call(Tool::Read(3)).await.is_err());
    })
    .await;
}

#[tokio::test]
async fn work_goes_to_the_named_project_and_then_to_the_chosen_one() {
    with_desk(async |desk, project, _| {
        let dir = project.parent().unwrap();
        let open = |names: &[&str]| {
            let rows: Vec<_> = names
                .iter()
                .map(|name| {
                    let path = dir.join(name);
                    fs::create_dir_all(&path).unwrap();
                    json!({"hostId":"local", "isArchived":false, "isBare":false,
                        "isMainWorktree":true, "path":path, "instanceId":name, "repoId":name})
                })
                .collect();
            let listed = json!({"ok":true, "result":{"worktrees":rows, "truncated":false,
                "totalCount":names.len(), "hostScope":{"hostIds":["local"], "omittedHostIds":[]}}});
            fs::write(dir.join("worktrees"), listed.to_string()).unwrap();
        };
        let place =
            r#"printf '{"type":"result","is_error":false,"result":"%s"}\n' "${PWD##*/}"; exit 0"#;
        let ask = async |id: u32, worker, name: Option<&str>| {
            let request = Tool::Start(worker, place.into(), name.map(str::to_owned));
            let started = desk.call(request).await?;
            loop {
                let read = desk.call(Tool::Read(id)).await?;
                if read["state"] != "running" {
                    assert_eq!(read["project"], started["project"]);
                    return Ok::<_, String>(read["text"].as_str().unwrap().to_owned());
                }
                tokio::task::yield_now().await;
            }
        };
        assert_eq!(ask(1, Worker::Quick, None).await.unwrap(), "project");
        assert!(ask(2, Worker::Quick, Some("Atlas")).await.is_err());

        // Opened in Orca after the last list.
        open(&["project", "atlas", "notes"]);
        assert_eq!(ask(2, Worker::Quick, Some("Atlas")).await.unwrap(), "atlas");
        while !desk.news.borrow().iter().any(|news| news.task == 2) {
            tokio::task::yield_now().await;
        }
        let said = |task| {
            let news = desk.news.borrow();
            news.iter()
                .find(|news| news.task == task)
                .unwrap()
                .text
                .clone()
        };
        assert_eq!(said(1), "Claude a terminé la tâche 1. project");
        assert_eq!(said(2), "Claude a terminé la tâche 2 sur atlas. atlas");
        assert_eq!(
            desk.known()["projects"],
            json!([{"name":"project","current":true}, {"name":"atlas"}, {"name":"notes"}])
        );

        assert!(desk.call(Tool::Choose("autre".into())).await.is_err());
        let chosen = desk.call(Tool::Choose("Notes".into())).await.unwrap();
        assert_eq!(chosen, json!({"name":"notes", "current":true}));
        assert_eq!(ask(3, Worker::Quick, None).await.unwrap(), "notes");
        assert_eq!(desk.known()["projects"][2]["current"], true);
        assert!(desk.known()["projects"][0].get("current").is_none());
    })
    .await;
}

#[tokio::test]
async fn a_task_stopped_on_request_is_not_announced() {
    with_desk(async |desk, _, _| {
        let request = Tool::Start(Worker::Quick, "exec sleep 120".into(), None);
        desk.call(request).await.unwrap();
        desk.call(Tool::Stop(1)).await.unwrap();
        while desk.call(Tool::Read(1)).await.unwrap()["state"] != "stopped" {
            tokio::task::yield_now().await;
        }
        assert!(desk.news().is_none());
        assert!(desk.call(Tool::Stop(1)).await.is_err());
        assert!(desk.call(Tool::Tell(1, "encore".into())).await.is_err());
    })
    .await;
}

#[tokio::test]
async fn a_write_is_announced_once_and_only_the_shown_request_can_be_answered() {
    with_desk(async |desk, _, capsule| {
        let request = Tool::Start(Worker::Codex, "corrige".into(), None);
        desk.call(request).await.unwrap();
        desk.ready.notified().await;
        assert!(capsule.awaiting_decision());
        let read = desk.call(Tool::List).await.unwrap();
        assert_eq!(
            read["tasks"][0]["state"],
            "waiting for the user's decision in the capsule"
        );
        let shown = desk.reviewed.borrow().clone().unwrap();
        assert!(desk.decide("/approve other").await);
        desk.call(Tool::List).await.unwrap();
        assert!(capsule.awaiting_decision());
        assert_eq!(desk.news.borrow().len(), 1);

        assert!(desk.decide(&format!("/decline {shown}")).await);
        while desk.call(Tool::Read(1)).await.unwrap()["state"] != "done" {
            tokio::task::yield_now().await;
        }
        assert!(!capsule.awaiting_decision());
        assert_eq!(desk.news.borrow().len(), 1);
        assert!(desk.news().unwrap().text.starts_with("Codex a terminé"));
        let read = desk.call(Tool::Read(1)).await.unwrap();
        assert_eq!(read["text"], "{}");
    })
    .await;
}

#[tokio::test]
async fn an_orca_number_keeps_naming_the_agent_that_was_listed() {
    with_desk(async |desk, project, _| {
        let show = |agents: &[(&str, &str)]| {
            let agents: Vec<_> = agents
                .iter()
                .map(|(id, title)| {
                    json!({"orcaSessionId":id, "agent":"codex", "state":"done", "title":title,
                        "workspace":"atlas", "lastAssistantMessage":format!("{title} fini")})
                })
                .collect();
            let path = project.parent().unwrap().join("agents");
            fs::write(path, json!(agents).to_string()).unwrap();
        };
        show(&[("a", "Accueil"), ("b", "Audit")]);
        assert!(desk.call(Tool::Orca(Some(1))).await.is_err());
        let listed = desk.call(Tool::Orca(None)).await.unwrap();
        assert_eq!(listed["total"], 2);
        assert_eq!(listed["agents"][1]["number"], 2);
        assert!(!listed.to_string().contains("fini"));

        show(&[("c", "Privé"), ("b", "Audit")]);
        for number in [0, 1, 3] {
            assert!(desk.call(Tool::Orca(Some(number))).await.is_err());
        }
        // The voice can miss this list. The numbers it knows still hold.
        let listed = desk.call(Tool::Orca(None)).await.unwrap();
        assert_eq!(listed["agents"][0]["number"], 3);
        assert_eq!(listed["agents"][1]["number"], 2);
        assert!(desk.call(Tool::Orca(Some(1))).await.is_err());
        let read = desk.call(Tool::Orca(Some(2))).await.unwrap();
        assert_eq!(read["last_message"], "Audit fini");
    })
    .await;
}

#[tokio::test]
async fn only_an_explicit_command_with_an_id_is_a_decision() {
    let (orders, mut requests) = mpsc::channel(1);
    let desk = Desk::new(orders);
    assert!(desk.decide("/approve 7-1").await);
    assert!(matches!(
        requests.recv().await,
        Some(Order::Decide(id, Decision::AcceptOnce)) if id == "7-1"
    ));
    assert!(desk.decide("/decline 7-1").await);
    assert!(matches!(
        requests.recv().await,
        Some(Order::Decide(id, Decision::Decline)) if id == "7-1"
    ));
    for line in ["/approve", "approve 7-1", "/voice on"] {
        assert!(!desk.decide(line).await, "{line}");
    }
}
