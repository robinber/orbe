use serde_json::json;

use super::*;
use crate::orca::tests::fake;
use crate::session::{Observation, ReceiptObserver};
use orbe_core::delegation::{ChatStatus, ReceiptId};

const RUN: &str = "run_000000000001";
const NEXT: &str = "run_000000000002";

fn parent(digit: char) -> RequestId {
    RequestId::new(digit.to_string().repeat(32)).unwrap()
}

fn task(index: u8, status: &str) -> Value {
    json!({"id":format!("task_{index:012x}"),"run_id":RUN,"status":status,
        "completed_at":"2026-03-05T06:07:08.111Z","result":"private task result"})
}

fn list(tasks: &[Value]) -> Value {
    json!({"runId":RUN,"legacyReadOnly":false,"count":tasks.len(),"tasks":tasks})
}

fn instruction(id: &RequestId) -> Value {
    json!({"kind":"message","role":"user","text":format!("Review{}", protocol(id).unwrap())})
}

fn final_line(id: &RequestId, run: &str, finding: &str) -> Value {
    json!({"kind":"message","role":"assistant",
        "text":format!("Private notes.\nORBE_FINAL {id} {run} {finding}")})
}

#[test]
fn only_distinct_current_tasks_with_complete_outcomes_count() {
    let run = RunId::new(RUN).unwrap();
    let mut tasks: Vec<_> = (0..4).map(|id| task(id, "completed")).collect();
    let before = counts(&list(&tasks), run.clone()).unwrap().0;
    assert_eq!((before.completed, before.total), (4, 4));
    tasks.push(task(4, "dispatched"));
    let later = counts(&list(&tasks), run.clone()).unwrap().0;
    assert_eq!((later.completed, later.total), (4, 5));
    tasks[0] = task(0, "failed");
    tasks[4] = task(4, "blocked");
    let later = counts(&list(&tasks), run.clone()).unwrap().0;
    assert_eq!((later.completed, later.failed, later.blocked), (3, 1, 1));
    for (field, invalid) in [
        ("id", json!("task_000000000001")),
        ("run_id", json!(NEXT)),
        ("status", json!("unknown")),
        ("completed_at", json!("missing")),
        ("result", json!("  ")),
    ] {
        let mut bad = list(&tasks);
        bad["tasks"][2][field] = invalid;
        assert!(counts(&bad, run.clone()).is_err());
    }
    for (field, invalid) in [
        ("runId", json!(NEXT)),
        ("legacyReadOnly", json!(true)),
        ("count", json!(6)),
        ("truncated", json!(true)),
    ] {
        let mut bad = list(&tasks);
        bad[field] = invalid;
        assert!(counts(&bad, run.clone()).is_err());
    }
    assert!(counts(&list(&[]), run).is_err());
}

#[test]
fn an_older_conclusion_cannot_cover_a_later_worker_notification() {
    let id = parent('a');
    let run = RunId::new(RUN).unwrap();
    let tasks = HashSet::from(["task_000000000005"]);
    let read = |messages: &[Value]| conclusion(messages, &id, &run, &tasks);
    let mut messages = vec![final_line(&id, RUN, "Early conclusion.")];
    messages.push(json!({"kind":"message","role":"user","text":"task_000000000006"}));
    assert_eq!(read(&messages).as_deref(), Some("Early conclusion."));
    messages.push(json!({"kind":"message","role":"user","text":"(task_000000000005)"}));
    assert!(read(&messages).is_none());
    messages.push(final_line(&id, RUN, "Updated conclusion."));
    assert_eq!(read(&messages).as_deref(), Some("Updated conclusion."));
    messages.push(final_line(&id, RUN, "Ambiguous."));
    assert!(read(&messages).is_none());
    for bad in [
        final_line(&id, NEXT, "Wrong run."),
        final_line(&parent('b'), RUN, "Wrong assignment."),
        final_line(&id, RUN, "<placeholder>"),
        final_line(&id, RUN, "Not final.\nMore content."),
        json!({"kind":"tool","role":"assistant","text":format!("ORBE_FINAL {id} {RUN} Wrong role.")}),
    ] {
        assert!(read(&[bad]).is_none());
    }
}

#[tokio::test]
async fn shared_chat_correlates_each_receipt_across_pages_without_using_the_latest_text() {
    let (dir, client) = fake(
        r#"
        case "$*" in
          'agent wait receipt --timeout 1 --environment local --json') method=wait ;;
          'agent read orca_session_id:chat --limit 100 --environment local --json') method=read ;;
          'orchestration run-list --limit 100 --full --environment local --json') method=page1 ;;
          'orchestration run-list --limit 100 --cursor next --full --environment local --json') method=page2 ;;
          'orchestration task-list --run run_000000000001 --full --environment local --json') method=tasks ;;
          *) exit 3 ;;
        esac
        cat "$0.$method"
    "#,
    );
    let save = |method: &str, value: &Value| {
        let data = json!({"ok":true,"result":value});
        std::fs::write(dir.path().join(format!("fake.{method}")), data.to_string()).unwrap();
    };
    let (id, other) = (parent('a'), parent('b'));
    let chat = ChatId::new("chat").unwrap();
    let receipt = ReceiptId::new("receipt").unwrap();
    let check = async || {
        let Ok(Observation::Audit {
            status: ChatStatus::Shared,
            evidence,
        }) = client.observe(&chat, &receipt, Some(&id)).await
        else {
            panic!("expected shared coordinator receipt")
        };
        evidence
    };
    save(
        "wait",
        &json!({"requestId":"receipt","orcaSessionId":"chat","status":"done","turn":"shared","outcome":"success"}),
    );
    let mut history = json!({"kind":"chat","orcaSessionId":"chat","limited":false,"state":"done","entries":[
        instruction(&id),instruction(&other), final_line(&id, RUN, "First result."),
        final_line(&other, NEXT, "Other result."), {"kind":"message","role":"assistant","text":"Unrelated"}
    ]});
    save("read", &history);
    save(
        "page1",
        &json!({"nextCursor":"next","runs":[{"id":NEXT,"objective":format!("Orbe:{other}"),"legacy":false}]}),
    );
    let mut page =
        json!({"nextCursor":null,"runs":[{"id":RUN,"objective":format!("Orbe:{id}"),"legacy":0}]});
    save("page2", &page);
    save("tasks", &list(&[task(1, "dispatched")]));
    assert!(check().await.unwrap().finding.is_none());
    save("tasks", &list(&[task(1, "completed")]));
    for legacy in [
        json!(false),
        json!(0),
        json!(true),
        json!(1),
        json!("0"),
        Value::Null,
    ] {
        page["runs"][0]["legacy"] = legacy.clone();
        save("page2", &page);
        let result = check().await;
        if legacy == false || legacy == 0 {
            assert_eq!(result.unwrap().finding.as_deref(), Some("First result."));
        } else {
            assert!(result.is_err());
        }
    }
    page["runs"][0]["legacy"] = json!(0);
    save("page2", &page);
    history["limited"] = json!(true);
    save("read", &history);
    assert!(check().await.is_err());
    history["limited"] = json!(false);
    history["entries"][0] = instruction(&other);
    save("read", &history);
    assert!(check().await.is_err());
    history["entries"][0] = instruction(&id);
    save("read", &history);
    save(
        "page1",
        &json!({"nextCursor":"next","runs":[{"id":NEXT,"objective":format!("Orbe:{id}"),"legacy":false}]}),
    );
    assert!(check().await.is_err());

    let tasks = HashSet::from(["task_000000000001"]);
    let run = RunId::new(RUN).unwrap();
    let entries = [final_line(&id, RUN, "Result \u{202e}spoofed.")];
    assert!(conclusion(&entries, &id, &run, &tasks).is_none());
}

#[tokio::test]
async fn a_run_is_found_in_a_long_history_only_when_every_page_is_read() {
    let (dir, client) = fake(
        r#"
        page=1
        [ "$5" != --cursor ] || page=$6
        echo "$page" >> "$0.calls"
        next=null
        read -r last own matches < "$0.history"
        [ "$page" = "$last" ] || next="\"$((page + 1))\""
        goal=other
        case " $matches " in *" $page "*) goal=$own ;; esac
        printf '{"ok":true,"result":{"nextCursor":%s,"runs":[{"id":"run_%012x","objective":"%s","legacy":0}]}}' "$next" "$page" "$goal"
    "#,
    );
    let id = parent('a');
    let save = |name: &str, value: &str| {
        std::fs::write(dir.path().join(format!("fake.{name}")), value).unwrap();
    };
    let find = async |pages: usize, matches: &str| {
        save("history", &format!("{pages} Orbe:{id} {matches}\n"));
        save("calls", "");
        let found = client.find_run(&id).await;
        let calls = std::fs::read_to_string(dir.path().join("fake.calls")).unwrap();
        (found, calls.lines().count())
    };
    let (found, calls) = find(RUN_PAGES, "5").await;
    assert_eq!(found.unwrap().as_str(), "run_000000000005");
    assert_eq!(calls, RUN_PAGES);
    assert!(find(4, "2 4").await.0.is_err());
    let (found, calls) = find(RUN_PAGES + 1, "5").await;
    assert!(found.is_err());
    assert_eq!(calls, RUN_PAGES);
}
