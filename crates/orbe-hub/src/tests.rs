use std::fs;
use std::os::unix::fs::PermissionsExt;

use rustix::process::{Pid, test_kill_process};
use tempfile::TempDir;
use tokio::time::{sleep, timeout};

use super::*;

const LIMIT: Duration = Duration::from_secs(10);

// Runs the request itself as a shell script, in place of Claude. Each test can
// replace the login and the first line of the session.
const CLAUDE: &str = r#"#!/bin/sh
[ "$1|$2" = "--setting-sources|" ] || exit 1
[ "$3" != auth ] || { cat "${0%/*}/login"; [ ! -e "${0%/*}/signed-out" ]; exit; }
printf '%s ' "$@" > "${0%/*}/arguments"
cat "${0%/*}/init"
exec /bin/sh /dev/stdin
"#;
const LOGIN: &str = r#"{"loggedIn":true,"authMethod":"claude.ai","apiProvider":"firstParty","subscriptionType":"max"}"#;
const INIT: &str = r#"{"type":"system","subtype":"init","apiKeySource":"none"}"#;

// Answers each message at once. The first answer cannot be read before `go` exists.
const ORCA: &str = r#"#!/bin/sh
cd -P "$(dirname "$0")" || exit 1
printf '%s|' "$@" >> calls; echo >> calls
case "$2" in
launch) result='"worktreeId":"repo::'$PWD'","outcome":{"kind":"structured","sessionId":"chat"}' ;;
send) result='"status":"accepted","receipt":{"kind":"chat","orcaSessionId":"chat","requestId":"r"}' ;;
wait) result='"requestId":"r","orcaSessionId":"chat","status":"done","turn":"own","outcome":"success"' ;;
read) while [ ! -e go ]; do sleep 0.01; done
  result='"kind":"chat","orcaSessionId":"chat","state":"done","entries":[{"kind":"message","role":"assistant","text":"Fait."}]' ;;
esac
echo "{\"ok\":true,\"result\":{$result}}"
"#;

fn hub() -> (Hub, TempDir) {
    let dir = tempfile::tempdir().unwrap();
    let write = |name: &str, text: &str| {
        let path = dir.path().join(name);
        fs::write(&path, text).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).unwrap();
        path
    };
    write("login", LOGIN);
    write("init", &format!("{INIT}\n"));
    let programs = Programs {
        codex: dir.path().join("missing"),
        claude: write("claude", CLAUDE),
        orca: write("orca", ORCA),
    };
    let project = dir.path().canonicalize().unwrap();
    let hub = Hub::new(programs, &project, dir.path());
    (hub, dir)
}

fn script(body: &str) -> String {
    format!("{body}\nexit 0")
}

fn done(text: &str) -> String {
    script(&format!(
        "echo '{{\"type\":\"result\",\"is_error\":false,\"result\":\"{text}\"}}'"
    ))
}

async fn end(hub: &mut Hub) -> (u32, State) {
    let id = timeout(LIMIT, async {
        loop {
            if let Event::Finished(id) = hub.next().await {
                return id;
            }
        }
    });
    let id = id.await.unwrap();
    (id, hub.task(id).unwrap().state.clone())
}

async fn wait_for(path: &Path) -> String {
    timeout(LIMIT, async {
        loop {
            if let Ok(text) = fs::read_to_string(path)
                && text.ends_with('\n')
            {
                return text;
            }
            sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap()
}

#[tokio::test]
async fn a_later_task_can_finish_while_an_earlier_one_still_runs() {
    let (mut hub, dir) = hub();
    let wait = "until [ -e go ]; do sleep 0.01; done";
    let first = format!("{wait}\n{}", done("first"));
    let first = hub.start(Worker::Quick, &first).unwrap();
    let second = hub.start(Worker::Quick, &done("second")).unwrap();
    assert_eq!(end(&mut hub).await, (second, State::Done("second".into())));
    assert_eq!(hub.task(first).unwrap().state, State::Running);
    fs::write(dir.path().join("go"), []).unwrap();
    assert_eq!(end(&mut hub).await, (first, State::Done("first".into())));
    assert!(!hub.busy());
}

#[tokio::test]
async fn a_web_question_has_no_project_and_no_file_tool() {
    let (mut hub, dir) = hub();
    let place = r#"printf '{"type":"result","is_error":false,"result":"%s"}\n' "$(pwd -P)""#;
    for (worker, directory, tools) in [
        (
            Worker::Quick,
            dir.path().to_owned(),
            "--tools Read,Grep,Glob ",
        ),
        (
            Worker::Web,
            env::temp_dir(),
            "--tools WebSearch --allowedTools WebSearch ",
        ),
    ] {
        let id = hub.start(worker, &script(place)).unwrap();
        let place = directory.canonicalize().unwrap();
        let place = place.to_str().unwrap().to_owned();
        assert_eq!(end(&mut hub).await, (id, State::Done(place)));
        let arguments = fs::read_to_string(dir.path().join("arguments")).unwrap();
        assert!(arguments.ends_with(tools), "{arguments}");
        assert!(matches!(hub.tell(id, "encore"), Err(Error::Closed(_))));
    }
}

#[tokio::test]
async fn stopping_kills_the_agent_and_the_tools_it_started() {
    let (mut hub, dir) = hub();
    let request = "sleep 120 & echo $! > pid; exec sleep 120";
    let id = hub.start(Worker::Quick, request).unwrap();
    let tool = wait_for(&dir.path().join("pid")).await;
    let tool = Pid::from_raw(tool.trim().parse().unwrap()).unwrap();
    assert!(test_kill_process(tool).is_ok());
    hub.stop(id).unwrap();
    assert_eq!(end(&mut hub).await, (id, State::Stopped));
    assert!(matches!(hub.stop(id), Err(Error::Idle(_))));
    timeout(LIMIT, async {
        while test_kill_process(tool).is_ok() {
            sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn failures_stay_attached_to_their_task() {
    let (mut hub, _dir) = hub();
    let empty = script("echo '{\"type\":\"result\",\"is_error\":false,\"result\":\"\"}'");
    let quota = script("echo '{\"type\":\"result\",\"is_error\":true,\"result\":\"quota\"}'");
    for (worker, request, expected) in [
        (Worker::Quick, script("echo notice"), "without a result"),
        (Worker::Quick, empty, "without an answer"),
        (Worker::Quick, quota, "quota"),
        (Worker::Codex, "relis".into(), "Codex"),
    ] {
        let id = hub.start(worker, &request).unwrap();
        let (ended, state) = end(&mut hub).await;
        assert_eq!(ended, id);
        assert!(
            matches!(&state, State::Failed(reason) if reason.contains(expected)),
            "{expected}: {state:?}"
        );
        assert!(matches!(hub.tell(id, "encore"), Err(Error::Closed(_))));
    }
}

#[tokio::test]
async fn a_request_never_reaches_a_login_that_bills_an_api_key() {
    let (mut hub, dir) = hub();
    let request = format!("touch released\n{}", done("ready"));
    let key = LOGIN.replace("claude.ai", "api_key");
    let provider = LOGIN.replace("firstParty", "bedrock");
    let out = LOGIN.replace("true", "false");
    let free = LOGIN.replace("max", "");
    let marker = dir.path().join("signed-out");
    for (login, code) in [
        (key.as_str(), 0),
        (&provider, 0),
        (&out, 0),
        (&free, 0),
        ("", 0),
        ("{}", 0),
        (LOGIN, 1),
    ] {
        fs::write(dir.path().join("login"), login).unwrap();
        if code == 1 {
            fs::write(&marker, []).unwrap();
        }
        for worker in [Worker::Quick, Worker::Claude] {
            hub.start(worker, &request).unwrap();
            let (_, state) = end(&mut hub).await;
            assert!(matches!(state, State::Failed(reason) if reason.contains("subscription")));
        }
    }
    assert!(!dir.path().join("released").exists());
    assert!(!dir.path().join("calls").exists());

    fs::remove_file(marker).unwrap();
    for init in ["", &INIT.replace("none", "ANTHROPIC_API_KEY")] {
        fs::write(dir.path().join("init"), format!("{init}\n")).unwrap();
        hub.start(Worker::Quick, &done("ready")).unwrap();
        let (_, state) = end(&mut hub).await;
        assert!(matches!(state, State::Failed(reason) if reason.contains("subscription")));
    }
}

#[tokio::test]
async fn an_answer_survives_a_stop_that_comes_too_late() {
    let (mut hub, dir) = hub();
    let answer = "echo '{\"type\":\"result\",\"is_error\":false,\"result\":\"ready\"}'";
    // Leaving its output open keeps the worker waiting for a clean exit.
    let request = format!("{answer}\necho > said\nsleep 0.5");
    let id = hub.start(Worker::Quick, &request).unwrap();
    wait_for(&dir.path().join("said")).await;
    sleep(Duration::from_millis(100)).await;
    hub.stop(id).unwrap();
    assert_eq!(end(&mut hub).await, (id, State::Done("ready".into())));
}

#[tokio::test]
async fn a_correction_that_comes_too_late_is_reported_and_never_sent_alone() {
    let (mut hub, dir) = hub();
    let id = hub.start(Worker::Gemini, "Relis").unwrap();
    let calls = dir.path().join("calls");
    while !wait_for(&calls).await.contains("agent|read|") {
        sleep(Duration::from_millis(5)).await;
    }
    hub.tell(id, "Et le README").unwrap();
    fs::write(dir.path().join("go"), []).unwrap();
    assert_eq!(end(&mut hub).await, (id, State::Done("Fait.".into())));
    assert!(hub.task(id).unwrap().missed);
    assert!(!hub.busy());
    let sent = || {
        let calls = fs::read_to_string(&calls).unwrap();
        calls.matches("--text=Et le README").count()
    };
    assert_eq!(sent(), 0);

    hub.tell(id, "Et le README").unwrap();
    assert_eq!(end(&mut hub).await, (id, State::Done("Fait.".into())));
    assert!(!hub.task(id).unwrap().missed);
    assert_eq!(sent(), 1);
}

#[tokio::test]
async fn only_the_latest_finished_tasks_are_kept() {
    let (mut hub, _dir) = hub();
    let running = hub.start(Worker::Quick, "exec sleep 120").unwrap();
    for _ in 0..KEPT + 2 {
        hub.start(Worker::Codex, "relis").unwrap();
        end(&mut hub).await;
    }
    assert_eq!(hub.tasks().count(), KEPT);
    assert!(hub.task(running).is_some() && hub.task(2).is_none());
    assert_eq!(hub.start(Worker::Codex, "relis").unwrap(), 54);
}

#[tokio::test]
async fn a_full_hub_refuses_work_instead_of_queueing_it() {
    let (mut hub, _dir) = hub();
    for _ in 0..MAX_RUNNING {
        hub.start(Worker::Quick, "exec sleep 120").unwrap();
    }
    assert!(matches!(
        hub.start(Worker::Quick, "exit 0"),
        Err(Error::Full)
    ));
    hub.stop(3).unwrap();
    assert_eq!(end(&mut hub).await, (3, State::Stopped));
    assert_eq!(hub.start(Worker::Quick, "exit 0").unwrap(), 9);
    assert!(matches!(hub.stop(42), Err(Error::Unknown(42))));
}
