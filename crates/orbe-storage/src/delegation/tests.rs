use super::*;
use crate::{SqliteConnectOptions, SqlitePoolOptions, private_database};
use orbe_core::storage::Storage;
use orbe_core::{Conversation, ThreadId};
use tempfile::{TempDir, tempdir};

async fn project(root: &TempDir, name: &str) -> Result<Conversation, Error> {
    let path = root.path().join(name);
    tokio::fs::create_dir(&path).await?;
    Ok(Conversation::new(ThreadId::new(name)?, path))
}

#[track_caller]
fn denied(result: Result<(), Error>) {
    assert!(matches!(result.unwrap_err(), Error::DelegationConflict));
}

#[tokio::test]
async fn upgrades_v1_without_losing_an_open_request_and_recovers_the_chat() -> Result<(), Error> {
    let root = tempdir()?;
    let data = root.path().join("data");
    let project = project(&root, "project").await?;
    let options = SqliteConnectOptions::new().filename(private_database(&data).await?);
    let pool = SqlitePoolOptions::new().connect_with(options).await?;
    sqlx::raw_sql(include_str!("../../migrations/0001.sql"))
        .execute(&pool)
        .await?;
    let old = SqliteStore { pool, voice: None };
    let (session, parent) = old.record_intent(&project).await?;
    let turn = TurnId::new("turn")?;
    old.acknowledge(&session, &parent, &turn).await?;
    old.pool.close().await;

    let store = SqliteStore::open(&data).await?;
    let saved = store.load(project.workspace()).await?.unwrap();
    assert_eq!(saved.id, session);
    assert_eq!(saved.pending.unwrap().id, parent);
    assert_eq!(store.latest_delegation(&session).await?, None);
    let call = CallId::new("call")?;
    let chat = ChatId::new("chat")?;
    let receipt = ReceiptId::new("receipt")?;
    store
        .begin_delegation(&session, &parent, &turn, &call, Target::New)
        .await?;
    store.record_chat(&session, &call, &chat).await?;
    store
        .record_receipt(&session, &call, &chat, &receipt)
        .await?;
    store.finish_displayed(&session, &parent, &turn).await?;
    store.pool.close().await;

    let store = SqliteStore::open(&data).await?;
    let saved = store.latest_delegation(&session).await?.unwrap();
    assert_eq!(saved.parent, parent);
    assert_eq!(saved.turn, turn);
    assert_eq!(saved.call, call);
    assert_eq!(saved.chat.as_ref(), Some(&chat));
    assert_eq!(saved.receipt.as_ref(), Some(&receipt));
    assert_eq!(saved.status, ChatStatus::Accepted);
    assert!(saved.observed_at > 0);
    let host: (String, String) = sqlx::query_as("SELECT tool, host FROM delegations")
        .fetch_one(&store.pool)
        .await?;
    assert_eq!(host, ("orca".into(), "local".into()));
    let columns: Vec<String> =
        sqlx::query_scalar("SELECT name FROM pragma_table_info('delegations')")
            .fetch_all(&store.pool)
            .await?;
    assert_eq!(
        columns,
        [
            "id",
            "parent_id",
            "call_id",
            "tool",
            "host",
            "chat_id",
            "receipt_id",
            "status",
            "observed_at",
            "project",
            "instance_id",
            "tracked",
            "report",
            "run_id",
            "total",
            "completed",
            "failed",
            "blocked",
            "progress_at"
        ]
    );
    Ok(())
}

#[tokio::test]
async fn upgrades_v2_without_reassigning_an_uncertain_chat() -> Result<(), Error> {
    let root = tempdir()?;
    let data = root.path().join("data");
    let cwd = project(&root, "legacy").await?;
    let pool = SqlitePoolOptions::new()
        .connect_with(SqliteConnectOptions::new().filename(private_database(&data).await?))
        .await?;
    for migration in [
        include_str!("../../migrations/0001.sql"),
        include_str!("../../migrations/0002.sql"),
    ] {
        sqlx::raw_sql(migration).execute(&pool).await?;
    }
    let old = SqliteStore { pool, voice: None };
    let (session, request) = old.record_intent(&cwd).await?;
    old.acknowledge(&session, &request, &TurnId::new("turn")?)
        .await?;
    sqlx::query("INSERT INTO delegations (parent_id, call_id, chat_id) VALUES (?, 'call', 'chat')")
        .bind(request.as_str())
        .execute(&old.pool)
        .await?;
    old.pool.close().await;
    let store = SqliteStore::open(&data).await?;
    let old = store.latest_delegation(&session).await?.unwrap();
    assert_eq!(old.parent, request);
    assert_eq!(old.status, ChatStatus::Unconfirmed);
    assert_eq!(old.chat, Some(ChatId::new("chat")?));
    assert!(old.project.is_none());
    assert_eq!(store.project_paths(&session).await?, Vec::<String>::new());
    Ok(())
}

#[tokio::test]
async fn a_follow_up_needs_the_latest_receipt_for_the_same_worktree_instance() -> Result<(), Error>
{
    let root = tempdir()?;
    let data = root.path().join("data");
    let main = project(&root, "main").await?;
    let store = SqliteStore::open(&data).await?;
    let a = Project::new("/a", "alpha")?;
    let b = Project::new("/b", "beta")?;
    let replaced = Project::new("/a", "replacement")?;
    for (name, project) in [("alpha", &a), ("beta", &b)] {
        let (id, parent) = store.record_intent(&main).await?;
        let turn = TurnId::new(name)?;
        let call = CallId::new(name)?;
        let chat = ChatId::new(name)?;
        store.acknowledge(&id, &parent, &turn).await?;
        store
            .begin_for_project(&id, &parent, &turn, &call, Target::New, Some(project))
            .await?;
        store.record_chat(&id, &call, &chat).await?;
        store
            .record_receipt(&id, &call, &chat, &ReceiptId::new(name)?)
            .await?;
        store.finish_displayed(&id, &parent, &turn).await?;
    }
    store.pool.close().await;
    let store = SqliteStore::open(&data).await?;
    let (id, parent) = store.record_intent(&main).await?;
    let turn = TurnId::new("again")?;
    let call = CallId::new("again")?;
    store.acknowledge(&id, &parent, &turn).await?;
    assert_eq!(
        store.latest_delegation(&id).await?.unwrap().project,
        Some(b.clone())
    );
    assert_eq!(
        store
            .latest_for_project(&id, Some("/a"))
            .await?
            .unwrap()
            .project,
        Some(a.clone())
    );
    let chat = ChatId::new("alpha")?;
    let target = Target::FollowUp(&chat);
    for wrong in [None, Some(&b), Some(&replaced)] {
        denied(
            store
                .begin_for_project(&id, &parent, &turn, &call, target, wrong)
                .await,
        );
    }
    store
        .begin_for_project(&id, &parent, &turn, &call, target, Some(&a))
        .await?;
    assert_eq!(
        store
            .latest_for_project(&id, Some("/a"))
            .await?
            .unwrap()
            .status,
        ChatStatus::Unconfirmed
    );
    assert_eq!(
        store
            .latest_for_project(&id, Some("/b"))
            .await?
            .unwrap()
            .status,
        ChatStatus::Accepted
    );
    Ok(())
}

#[tokio::test]
async fn claims_once_across_clients_replays_and_missing_receipts() -> Result<(), Error> {
    let root = tempdir()?;
    let data = root.path().join("data");
    let project = project(&root, "project").await?;
    let (a, b) = tokio::try_join!(SqliteStore::open(&data), SqliteStore::open(&data))?;
    let (id, parent) = a.record_intent(&project).await?;
    let turn = TurnId::new("turn")?;
    let one = CallId::new("one")?;
    let two = CallId::new("two")?;
    denied(
        a.begin_delegation(&id, &parent, &turn, &one, Target::New)
            .await,
    );
    a.acknowledge(&id, &parent, &turn).await?;
    let stale = TurnId::new("stale")?;
    denied(
        a.begin_delegation(&id, &parent, &stale, &one, Target::New)
            .await,
    );
    let held = a.pool.acquire().await?;
    tokio::select! {
        biased;
        _ = a.begin_delegation(&id, &parent, &turn, &one, Target::New) => panic!("claimed without a connection"),
        () = std::future::ready(()) => {}
    }
    drop(held);
    assert_eq!(b.latest_delegation(&id).await?, None);
    let winner = match tokio::join!(
        a.begin_delegation(&id, &parent, &turn, &one, Target::New),
        b.begin_delegation(&id, &parent, &turn, &two, Target::New),
    ) {
        (Ok(()), Err(Error::DelegationConflict)) => one,
        (Err(Error::DelegationConflict), Ok(())) => two,
        other => panic!("unexpected claims {other:?}"),
    };
    let saved = b.latest_delegation(&id).await?.unwrap();
    assert_eq!(saved.call, winner);
    assert_eq!(saved.status, ChatStatus::Unconfirmed);
    assert_eq!(saved.chat, None);
    let chat = ChatId::new("chat")?;
    a.record_chat(&id, &winner, &chat).await?;
    a.pool.close().await;
    b.pool.close().await;

    let store = SqliteStore::open(&data).await?;
    let saved = store.latest_delegation(&id).await?.unwrap();
    assert_eq!(saved.chat.as_ref(), Some(&chat));
    assert_eq!(saved.receipt, None);
    denied(
        store
            .begin_delegation(&id, &parent, &turn, &winner, Target::New)
            .await,
    );
    denied(store.record_chat(&id, &winner, &chat).await);
    store.finish_displayed(&id, &parent, &turn).await?;
    let (_, next) = store.record_intent(&project).await?;
    let next_turn = TurnId::new("next")?;
    store.acknowledge(&id, &next, &next_turn).await?;
    denied(
        store
            .begin_delegation(&id, &next, &next_turn, &winner, Target::New)
            .await,
    );
    Ok(())
}

#[tokio::test]
async fn follow_up_needs_the_latest_confirmed_chat_in_this_session() -> Result<(), Error> {
    let root = tempdir()?;
    let store = SqliteStore::open(&root.path().join("data")).await?;
    let a = project(&root, "first").await?;
    let b = project(&root, "second").await?;
    let (id, parent) = store.record_intent(&a).await?;
    let (other, second) = store.record_intent(&b).await?;
    let turn = TurnId::new("turn")?;
    let call = CallId::new("call")?;
    let chat = ChatId::new("chat")?;
    let wrong = ChatId::new("wrong")?;
    let receipt = ReceiptId::new("receipt")?;
    store.acknowledge(&id, &parent, &turn).await?;
    store.acknowledge(&other, &second, &turn).await?;
    denied(
        store
            .begin_delegation(&other, &parent, &turn, &call, Target::New)
            .await,
    );
    store
        .begin_delegation(&id, &parent, &turn, &call, Target::New)
        .await?;
    denied(store.record_chat(&other, &call, &chat).await);
    store.record_chat(&id, &call, &chat).await?;
    denied(store.record_receipt(&id, &call, &wrong, &receipt).await);
    denied(store.record_receipt(&other, &call, &chat, &receipt).await);
    store.record_receipt(&id, &call, &chat, &receipt).await?;
    denied(store.record_not_sent(&id, &call).await);
    denied(
        store
            .observe_chat(&other, &chat, &receipt, ChatStatus::Replied)
            .await,
    );
    assert_eq!(store.latest_delegation(&other).await?, None);
    store.finish_displayed(&id, &parent, &turn).await?;

    let (_, next) = store.record_intent(&a).await?;
    let follow = CallId::new("follow")?;
    let next_turn = TurnId::new("next")?;
    store.acknowledge(&id, &next, &next_turn).await?;
    denied(
        store
            .begin_delegation(&other, &second, &turn, &follow, Target::FollowUp(&chat))
            .await,
    );
    denied(
        store
            .begin_delegation(&id, &next, &next_turn, &follow, Target::FollowUp(&wrong))
            .await,
    );
    store
        .begin_delegation(&id, &next, &next_turn, &follow, Target::FollowUp(&chat))
        .await?;
    denied(store.record_chat(&id, &follow, &wrong).await);
    store.finish_displayed(&id, &next, &next_turn).await?;
    store
        .observe_chat(&id, &chat, &receipt, ChatStatus::Replied)
        .await?;
    let latest = store.latest_delegation(&id).await?.unwrap();
    assert_eq!(latest.call, follow);
    assert_eq!(latest.turn, next_turn);
    assert_eq!(latest.chat.as_ref(), Some(&chat));
    assert_eq!(latest.status, ChatStatus::Unconfirmed);
    store.finish_displayed(&other, &second, &turn).await?;
    let third_call = CallId::new("third")?;
    denied(
        store
            .begin_delegation(&other, &second, &turn, &third_call, Target::New)
            .await,
    );

    let (_, third) = store.record_intent(&a).await?;
    let last = TurnId::new("third")?;
    store.acknowledge(&id, &third, &last).await?;
    denied(
        store
            .begin_delegation(&id, &third, &last, &third_call, Target::FollowUp(&chat))
            .await,
    );
    Ok(())
}

#[tokio::test]
async fn a_late_wait_never_downgrades_a_verified_chat_outcome() -> Result<(), Error> {
    let root = tempdir()?;
    let store = SqliteStore::open(&root.path().join("data")).await?;
    let project = project(&root, "project").await?;
    let chat = ChatId::new("chat")?;
    for (i, outcome) in [
        ChatStatus::Replied,
        ChatStatus::Shared,
        ChatStatus::Failed,
        ChatStatus::Refused,
        ChatStatus::Interrupted,
        ChatStatus::Fenced,
    ]
    .into_iter()
    .enumerate()
    {
        let (id, parent) = store.record_intent(&project).await?;
        let turn = TurnId::new(format!("turn-{i}"))?;
        let call = CallId::new(format!("call-{i}"))?;
        let receipt = ReceiptId::new(format!("receipt-{i}"))?;
        store.acknowledge(&id, &parent, &turn).await?;
        let target = if i == 0 {
            Target::New
        } else {
            Target::FollowUp(&chat)
        };
        store
            .begin_delegation(&id, &parent, &turn, &call, target)
            .await?;
        if i == 0 {
            store.record_chat(&id, &call, &chat).await?;
        }
        store.record_receipt(&id, &call, &chat, &receipt).await?;
        store.finish_displayed(&id, &parent, &turn).await?;
        store
            .observe_chat(&id, &chat, &receipt, ChatStatus::TimedOut)
            .await?;
        if outcome == ChatStatus::Fenced {
            // Replacement revokes the target even when it previously answered.
            store
                .observe_chat(&id, &chat, &receipt, ChatStatus::Replied)
                .await?;
        }
        store.observe_chat(&id, &chat, &receipt, outcome).await?;
        denied(
            store
                .observe_chat(&id, &chat, &receipt, ChatStatus::TimedOut)
                .await,
        );
        assert_eq!(store.latest_delegation(&id).await?.unwrap().status, outcome);
        if outcome == ChatStatus::Fenced {
            denied(
                store
                    .observe_chat(&id, &chat, &receipt, ChatStatus::Replied)
                    .await,
            );
        }
    }
    // The latest receipt is fenced. Earlier receipts for the same chat cannot authorize reuse.
    let (id, parent) = store.record_intent(&project).await?;
    let turn = TurnId::new("next")?;
    let call = CallId::new("next")?;
    store.acknowledge(&id, &parent, &turn).await?;
    denied(
        store
            .begin_delegation(&id, &parent, &turn, &call, Target::FollowUp(&chat))
            .await,
    );
    store
        .begin_delegation(&id, &parent, &turn, &call, Target::New)
        .await?;
    Ok(())
}

#[tokio::test]
async fn an_unsent_call_stays_claimed_and_cannot_acquire_a_late_chat() -> Result<(), Error> {
    let root = tempdir()?;
    let store = SqliteStore::open(&root.path().join("data")).await?;
    let project = project(&root, "project").await?;
    let (session, parent) = store.record_intent(&project).await?;
    let turn = TurnId::new("turn")?;
    let call = CallId::new("call")?;
    store.acknowledge(&session, &parent, &turn).await?;
    store
        .begin_delegation(&session, &parent, &turn, &call, Target::New)
        .await?;
    store.record_not_sent(&session, &call).await?;
    assert_eq!(store.latest_delegation(&session).await?, None);
    denied(store.record_not_sent(&session, &call).await);
    denied(
        store
            .record_chat(&session, &call, &ChatId::new("late")?)
            .await,
    );
    denied(
        store
            .begin_delegation(&session, &parent, &turn, &call, Target::New)
            .await,
    );
    Ok(())
}

async fn record_two_assignments(
    store: &SqliteStore,
    conversation: &Conversation,
) -> Result<ChatId, Error> {
    let workspace = Project::new("/Atlas", "instance")?;
    let chat = ChatId::new("same")?;
    for name in ["first", "second"] {
        let (id, parent) = store.record_intent(conversation).await?;
        let turn = TurnId::new(name)?;
        let call = CallId::new(name)?;
        let receipt = ReceiptId::new(name)?;
        store.acknowledge(&id, &parent, &turn).await?;
        let target = if name == "first" {
            Target::New
        } else {
            Target::FollowUp(&chat)
        };
        store
            .begin_for_project(&id, &parent, &turn, &call, target, Some(&workspace))
            .await?;
        store.expect_report(&id, &call).await?;
        if name == "first" {
            store.record_chat(&id, &call, &chat).await?;
        }
        store.record_receipt(&id, &call, &chat, &receipt).await?;
        store
            .observe_chat(&id, &chat, &receipt, ChatStatus::Shared)
            .await?;
        store.finish_displayed(&id, &parent, &turn).await?;
    }
    Ok(chat)
}

#[tokio::test]
async fn each_run_stays_with_one_receipt_across_restarts_and_stale_observations()
-> Result<(), Error> {
    let root = tempdir()?;
    let data = root.path().join("data");
    let store = SqliteStore::open(&data).await?;
    let conversation = project(&root, "main").await?;
    let chat = record_two_assignments(&store, &conversation).await?;
    let id = store.load(conversation.workspace()).await?.unwrap().id;
    let work = store.work(&id).await?;
    let [first, second] = work.assignments.as_slice() else {
        panic!("expected two receipts")
    };
    let mut tasks = Progress {
        run: RunId::new("run_000000000001")?,
        total: 4,
        completed: 3,
        failed: 1,
        blocked: 0,
    };
    denied(
        store
            .record_progress(&id, first, &tasks, ReportState::Ready)
            .await,
    );
    store
        .record_progress(&id, first, &tasks, ReportState::Waiting)
        .await?;
    assert!(
        store
            .record_progress(&id, second, &tasks, ReportState::Waiting)
            .await
            .is_err()
    );
    // A coordinator reply or an incomplete run cannot acknowledge a result.
    store.played(&id, &first.turn).await?;
    assert_eq!(store.work(&id).await?.replies, [] as [TurnId; 0]);
    tasks.total = 5;
    tasks.completed = 5;
    tasks.failed = 0;
    store
        .record_progress(&id, first, &tasks, ReportState::Ready)
        .await?;
    denied(
        store
            .record_progress(&id, first, &tasks, ReportState::Waiting)
            .await,
    );
    tasks.run = RunId::new("run_000000000002")?;
    denied(
        store
            .record_progress(&id, first, &tasks, ReportState::Ready)
            .await,
    );
    store
        .record_progress(&id, second, &tasks, ReportState::Ready)
        .await?;
    store.pool.close().await;

    let store = SqliteStore::open(&data).await?;
    let work = store.work(&id).await?;
    assert_eq!(work.replies, [first.turn.clone(), second.turn.clone()]);
    store.played(&id, &first.turn).await?;
    store.played(&id, &first.turn).await?;
    assert_eq!(
        store.work(&id).await?.replies,
        std::slice::from_ref(&second.turn)
    );
    assert_eq!(work.assignments[0].report, Some(ReportState::Ready));
    assert_ne!(work.assignments[0].progress, work.assignments[1].progress);
    assert_eq!(work.assignments[1].progress.as_ref(), Some(&tasks));
    assert!(work.assignments[0].progress_at.is_some());
    store
        .observe_chat(&id, &chat, &ReceiptId::new("second")?, ChatStatus::Fenced)
        .await?;
    denied(
        store
            .record_progress(&id, second, &tasks, ReportState::Ready)
            .await,
    );
    assert_ne!(
        store.work(&id).await?.assignments[1].report,
        Some(ReportState::Ready)
    );
    assert_eq!(store.work(&id).await?.replies, [] as [TurnId; 0]);
    Ok(())
}

#[tokio::test]
async fn record_not_sent_and_record_receipt_survive_parent_turn_completion() -> Result<(), Error> {
    let root = tempdir()?;
    let store = SqliteStore::open(&root.path().join("data")).await?;
    let conversation = project(&root, "project").await?;

    // Unsent rollback still succeeds and clears tracked/report after parent finishes.
    let (session, first_req) = store.record_intent(&conversation).await?;
    let first_turn = TurnId::new("first")?;
    let first_call = CallId::new("first-call")?;
    store.acknowledge(&session, &first_req, &first_turn).await?;
    store
        .begin_delegation(&session, &first_req, &first_turn, &first_call, Target::New)
        .await?;
    store.expect_report(&session, &first_call).await?;
    store
        .finish_displayed(&session, &first_req, &first_turn)
        .await?;
    store.record_not_sent(&session, &first_call).await?;
    assert_eq!(
        store.work(&session).await?.assignments,
        [] as [Delegation; 0]
    );

    // An accepted Orca receipt is still recorded if the parent turn finished concurrently.
    let (_, second_req) = store.record_intent(&conversation).await?;
    let second_turn = TurnId::new("second")?;
    let second_call = CallId::new("second-call")?;
    let chat = ChatId::new("chat-late")?;
    let receipt = ReceiptId::new("receipt-late")?;
    store
        .acknowledge(&session, &second_req, &second_turn)
        .await?;
    store
        .begin_delegation(
            &session,
            &second_req,
            &second_turn,
            &second_call,
            Target::New,
        )
        .await?;
    store
        .finish_displayed(&session, &second_req, &second_turn)
        .await?;
    store.record_chat(&session, &second_call, &chat).await?;
    store
        .record_receipt(&session, &second_call, &chat, &receipt)
        .await?;
    let saved = store.latest_delegation(&session).await?.unwrap();
    assert_eq!(saved.status, ChatStatus::Accepted);
    assert_eq!(saved.receipt, Some(receipt));
    Ok(())
}
