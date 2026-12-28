use super::*;
use orbe_core::delegation::{ChatId, ChatStatus, DelegationStore, ReceiptId};
use std::os::unix::fs::PermissionsExt;
use tempfile::tempdir;

#[tokio::test]
async fn restart_preserves_lost_receipts_and_unseen_results() -> Result<(), Error> {
    let root = tempdir()?;
    let data = root.path().join("data");
    let project = root.path().join("project");
    fs::create_dir(&project).await?;
    let thread = ThreadId::new("thread")?;
    let turn = TurnId::new("turn")?;
    let store = SqliteStore::open(&data).await?;
    let conversation = Conversation::new(thread.clone(), project.clone());
    let (id, request) = store.record_intent(&conversation).await?;
    store.pool.close().await;

    let store = SqliteStore::open(&data).await?;
    let recovered = store.load(&project).await?.unwrap();
    assert_eq!(recovered.id, id);
    assert_eq!(recovered.thread, thread);
    let unknown = recovered.pending.unwrap();
    assert_eq!(unknown.id, request);
    assert_eq!(unknown.turn, None);
    assert!(matches!(
        store.record_intent(&conversation).await,
        Err(Error::Pending)
    ));
    store.acknowledge(&id, &request, &turn).await?;
    store.pool.close().await;

    let store = SqliteStore::open(&data).await?;
    let recovered = store.load(&project).await?.unwrap();
    assert_eq!(recovered.last_displayed, None);
    assert_eq!(recovered.pending.unwrap().turn.as_ref(), Some(&turn));
    assert!(matches!(
        store.record_intent(&conversation).await,
        Err(Error::Pending)
    ));
    assert!(matches!(
        store.abandon(&id, &request).await,
        Err(Error::StaleRequest)
    ));
    store.finish_displayed(&id, &request, &turn).await?;
    store.pool.close().await;

    let store = SqliteStore::open(&data).await?;
    let recovered = store.load(&project).await?.unwrap();
    assert_eq!(recovered.last_displayed, Some(turn));
    assert_eq!(recovered.pending, None);
    let (same_id, next) = store.record_intent(&conversation).await?;
    assert_eq!(same_id, id);
    assert_ne!(request, next);
    Ok(())
}

#[tokio::test]
async fn canonical_workspaces_keep_separate_sessions() -> Result<(), Error> {
    let root = tempdir()?;
    let store = SqliteStore::open(&root.path().join("data")).await?;
    let a = root.path().join("first");
    let b = root.path().join("second");
    let alias = root.path().join("alias");
    fs::create_dir(&a).await?;
    fs::create_dir(&b).await?;
    fs::symlink(&a, &alias).await?;
    let first = ThreadId::new("one")?;
    let second = ThreadId::new("two")?;
    let conversation = Conversation::new(first.clone(), a.clone());
    let (id, request) = store.record_intent(&conversation).await?;
    assert_eq!(store.load(&alias).await?.unwrap().id, id);
    assert_eq!(store.load(&b).await?, None);
    assert!(matches!(
        store
            .record_intent(&Conversation::new(second.clone(), alias))
            .await,
        Err(Error::AlreadyBound)
    ));
    assert!(matches!(
        store
            .record_intent(&Conversation::new(first, b.clone()))
            .await,
        Err(Error::AlreadyBound)
    ));
    let (other, _) = store.record_intent(&Conversation::new(second, b)).await?;
    let turn = TurnId::new("turn")?;
    assert!(matches!(
        store.acknowledge(&other, &request, &turn).await,
        Err(Error::StaleRequest)
    ));
    assert!(matches!(
        store.abandon(&other, &request).await,
        Err(Error::StaleRequest)
    ));
    store.abandon(&id, &request).await?;
    let (_, next) = store.record_intent(&conversation).await?;
    assert_ne!(request, next);
    assert!(matches!(
        store.acknowledge(&id, &request, &turn).await,
        Err(Error::StaleRequest)
    ));
    assert_eq!(store.load(&a).await?.unwrap().pending.unwrap().id, next);
    Ok(())
}

#[tokio::test]
async fn concurrent_clients_cannot_both_send() -> Result<(), Error> {
    let root = tempdir()?;
    let data = root.path().join("data");
    let project = root.path().join("project");
    fs::create_dir(&project).await?;
    let (a, b) = tokio::try_join!(SqliteStore::open(&data), SqliteStore::open(&data))?;
    let conversation = Conversation::new(ThreadId::new("thread")?, project.clone());
    let (_, winner) = match tokio::join!(
        a.record_intent(&conversation),
        b.record_intent(&conversation)
    ) {
        (Ok(request), Err(Error::Pending)) | (Err(Error::Pending), Ok(request)) => request,
        other => panic!("expected exactly one committed intent, got {other:?}"),
    };
    assert_eq!(b.load(&project).await?.unwrap().pending.unwrap().id, winner);
    Ok(())
}

#[tokio::test]
async fn cancellation_before_a_write_creates_no_session() -> Result<(), Error> {
    let root = tempdir()?;
    let store = SqliteStore::open(&root.path().join("data")).await?;
    let project = root.path().join("project");
    fs::create_dir(&project).await?;
    let conversation = Conversation::new(ThreadId::new("thread")?, project.clone());
    let held = store.pool.acquire().await?;
    tokio::select! {
        biased;
        result = store.record_intent(&conversation) => panic!("write ran without a connection: {result:?}"),
        () = std::future::ready(()) => {}
    }
    drop(held);
    assert_eq!(store.load(&project).await?, None);
    Ok(())
}

#[tokio::test]
async fn stale_turn_or_failed_cursor_update_keeps_the_request_open() -> Result<(), Error> {
    let root = tempdir()?;
    let store = SqliteStore::open(&root.path().join("data")).await?;
    let project = root.path().join("project");
    fs::create_dir(&project).await?;
    let conversation = Conversation::new(ThreadId::new("thread")?, project.clone());
    let (id, request) = store.record_intent(&conversation).await?;
    let turn = TurnId::new("active")?;
    let stale = TurnId::new("stale")?;
    store.acknowledge(&id, &request, &turn).await?;
    assert!(matches!(
        store.acknowledge(&id, &request, &stale).await,
        Err(Error::StaleRequest)
    ));
    assert!(matches!(
        store.finish_displayed(&id, &request, &stale).await,
        Err(Error::StaleRequest)
    ));

    sqlx::query(
        "CREATE TRIGGER ignore_cursor BEFORE UPDATE OF last_displayed ON sessions
         BEGIN SELECT RAISE(IGNORE); END",
    )
    .execute(&store.pool)
    .await?;
    assert!(matches!(
        store.finish_displayed(&id, &request, &turn).await,
        Err(Error::StaleRequest)
    ));
    let recovered = store.load(&project).await?.unwrap();
    assert_eq!(recovered.last_displayed, None);
    assert_eq!(recovered.pending.unwrap().turn, Some(turn));
    Ok(())
}

#[tokio::test]
async fn unknown_schema_is_left_untouched() -> Result<(), Error> {
    let root = tempdir()?;
    let data = root.path().join("data");
    let store = SqliteStore::open(&data).await?;
    sqlx::query("PRAGMA user_version = 7")
        .execute(&store.pool)
        .await?;
    assert!(matches!(
        SqliteStore::open(&data).await,
        Err(Error::Schema(7))
    ));
    let version: i64 = sqlx::query_scalar("PRAGMA user_version")
        .fetch_one(&store.pool)
        .await?;
    assert_eq!(version, 7);
    Ok(())
}

#[tokio::test]
async fn reject_public_or_redirected_storage() -> Result<(), Error> {
    let root = tempdir()?;
    let data = root.path().join("data");
    let file = data.join("orbe.sqlite3");
    let store = SqliteStore::open(&data).await?;
    store.pool.close().await;
    assert_eq!(fs::metadata(&data).await?.mode() & 0o777, 0o700);
    assert_eq!(fs::metadata(&file).await?.mode() & 0o777, 0o600);
    let alias = root.path().join("alias");
    fs::symlink(&data, &alias).await?;
    assert!(matches!(
        SqliteStore::open(&alias).await,
        Err(Error::InsecurePath)
    ));
    let trailing = PathBuf::from(format!("{}/", alias.display()));
    assert!(matches!(
        SqliteStore::open(&trailing).await,
        Err(Error::InsecurePath)
    ));
    let nested = alias.join("child");
    assert!(matches!(
        SqliteStore::open(&nested).await,
        Err(Error::InsecurePath)
    ));
    assert!(!data.join("child").exists());
    assert!(matches!(
        SqliteStore::open(&data.join("..").join("data")).await,
        Err(Error::InsecurePath)
    ));
    assert!(matches!(
        SqliteStore::open(Path::new("relative/data")).await,
        Err(Error::InsecurePath)
    ));
    let blocker = root.path().join("blocker");
    fs::write(&blocker, b"not a directory").await?;
    assert!(matches!(
        SqliteStore::open(&blocker.join("data")).await,
        Err(Error::InsecurePath)
    ));
    fs::set_permissions(&file, std::fs::Permissions::from_mode(0o644)).await?;
    assert!(matches!(
        SqliteStore::open(&data).await,
        Err(Error::InsecurePath)
    ));
    fs::set_permissions(&file, std::fs::Permissions::from_mode(0o600)).await?;
    fs::rename(&file, data.join("original")).await?;
    fs::symlink("original", &file).await?;
    assert!(matches!(
        SqliteStore::open(&data).await,
        Err(Error::InsecurePath)
    ));
    Ok(())
}

#[tokio::test]
async fn dispatch_commits_before_sending_and_never_replays_a_lost_receipt() -> Result<(), Error> {
    use orbe_core::{DispatchError, Runtime, dispatch};

    struct Disconnected {
        conversation: Conversation,
        observer: SqliteStore,
        sends: usize,
    }

    impl Runtime for Disconnected {
        type Error = Error;

        fn conversation(&self) -> &Conversation {
            &self.conversation
        }

        fn refused(_: &Error) -> bool {
            false
        }

        async fn start_turn(&mut self, _: &str, request: &RequestId) -> Result<TurnId, Error> {
            self.sends += 1;
            let stored = self
                .observer
                .load(self.conversation.workspace())
                .await?
                .unwrap();
            let pending = stored.pending.unwrap();
            assert_eq!(pending.id, *request);
            assert_eq!(pending.turn, None);
            Err(io::Error::from(io::ErrorKind::ConnectionReset).into())
        }
    }

    let root = tempdir()?;
    let data = root.path().join("data");
    let store = SqliteStore::open(&data).await?;
    let project = root.path().join("project");
    fs::create_dir(&project).await?;
    let mut runtime = Disconnected {
        conversation: Conversation::new(ThreadId::new("thread")?, project),
        observer: SqliteStore::open(&data).await?,
        sends: 0,
    };
    assert!(matches!(
        dispatch(&store, &mut runtime, "task").await,
        Err(DispatchError::Send(_))
    ));
    assert!(matches!(
        dispatch(&store, &mut runtime, "retry").await,
        Err(DispatchError::Intent(Error::Pending))
    ));
    assert_eq!(runtime.sends, 1);
    Ok(())
}

#[tokio::test]
async fn an_explicit_refusal_closes_the_intent_and_allows_the_next_send() -> Result<(), Error> {
    use orbe_core::{DispatchError, Runtime, dispatch};

    struct Refusing(Conversation, Vec<RequestId>);

    impl Runtime for Refusing {
        type Error = io::Error;

        fn conversation(&self) -> &Conversation {
            &self.0
        }

        fn refused(error: &io::Error) -> bool {
            error.kind() == io::ErrorKind::InvalidInput
        }

        fn start_turn(
            &mut self,
            text: &str,
            request: &RequestId,
        ) -> impl Future<Output = io::Result<TurnId>> {
            self.1.push(request.clone());
            std::future::ready(Err(match text {
                "refused" => io::ErrorKind::InvalidInput.into(),
                _ => io::ErrorKind::ConnectionReset.into(),
            }))
        }
    }

    let root = tempdir()?;
    let store = SqliteStore::open(&root.path().join("data")).await?;
    let project = root.path().join("project");
    fs::create_dir(&project).await?;
    let conversation = Conversation::new(ThreadId::new("thread")?, project.clone());
    let mut runtime = Refusing(conversation, Vec::new());
    assert!(matches!(
        dispatch(&store, &mut runtime, "refused").await,
        Err(DispatchError::Refused(_))
    ));
    let saved = store.load(&project).await?.unwrap();
    assert_eq!(saved.pending, None);
    assert_eq!(store.work(&saved.id).await?.issue, Some(Issue::Refused));
    assert!(matches!(
        dispatch(&store, &mut runtime, "lost").await,
        Err(DispatchError::Send(_))
    ));
    let pending = store.load(&project).await?.unwrap().pending.unwrap();
    assert_eq!(pending.turn, None);
    assert_ne!(runtime.1[0], runtime.1[1]);
    assert_eq!(runtime.1, [runtime.1[0].clone(), pending.id]);
    Ok(())
}

#[tokio::test]
async fn version_three_requests_remain_ordinary_and_only_a_checked_turn_can_be_confirmed()
-> Result<(), Error> {
    let dir = tempdir()?;
    let database = dir.path().join("data");
    let options = SqliteConnectOptions::new().filename(private_database(&database).await?);
    let pool = SqlitePoolOptions::new().connect_with(options).await?;
    for migration in [
        include_str!("../migrations/0001.sql"),
        include_str!("../migrations/0002.sql"),
        include_str!("../migrations/0003.sql"),
    ] {
        sqlx::raw_sql(migration).execute(&pool).await?;
    }
    let old = SqliteStore { pool, voice: None };
    let project = Conversation::new(ThreadId::new("thread")?, dir.path().to_owned());
    let (session, request) = old.record_intent(&project).await?;
    let first = TurnId::new("first")?;
    old.acknowledge(&session, &request, &first).await?;
    sqlx::query("UPDATE requests SET state = 'finished' WHERE id = ?")
        .bind(request.as_str())
        .execute(&old.pool)
        .await?;
    sqlx::query("UPDATE sessions SET last_displayed = ? WHERE id = ?")
        .bind(first.as_str())
        .bind(session.as_str())
        .execute(&old.pool)
        .await?;
    for (name, status) in [("old", "replied"), ("a", "accepted"), ("b", "timed_out")] {
        sqlx::query(
            "INSERT INTO requests(id, session_id, turn_id, state) VALUES (?1, ?2, ?1, 'finished')",
        )
        .bind(name)
        .bind(session.as_str())
        .execute(&old.pool)
        .await?;
        sqlx::query(
            "INSERT INTO delegations(parent_id, call_id, chat_id, receipt_id, project, instance_id, status)
             VALUES (?1, ?1, 'shared-chat', ?1, '/Atlas', 'original', ?2)",
        ).bind(name).bind(status).execute(&old.pool).await?;
    }
    old.pool.close().await;
    let store = SqliteStore::open(&database).await?;
    let chat = ChatId::new("shared-chat")?;
    for (receipt, status) in [("b", ChatStatus::Shared), ("a", ChatStatus::Failed)] {
        store
            .observe_chat(&session, &chat, &ReceiptId::new(receipt)?, status)
            .await?;
    }
    let work = store.work(&session).await?;
    assert_eq!(work.assignments.len(), 2);
    assert_eq!(work.assignments[0].status, ChatStatus::Failed);
    assert_eq!(work.assignments[1].status, ChatStatus::Shared);
    assert_eq!(
        store
            .assignment(&session, &TurnId::new("a")?)
            .await?
            .as_ref(),
        work.assignments.first()
    );
    assert!(!store.needs_web_proof(&session, &first).await?);
    assert_eq!(store.work(&session).await?.replies, [] as [TurnId; 0]);
    assert_eq!(
        store
            .load(project.workspace())
            .await?
            .unwrap()
            .last_displayed,
        Some(first.clone())
    );
    assert!(matches!(
        store.confirm_web(&session, &first).await,
        Err(Error::StaleRequest)
    ));
    let (same, request) = store.for_dispatch(true).record_intent(&project).await?;
    assert_eq!(same, session);
    let next = TurnId::new("next")?;
    store.acknowledge(&session, &request, &next).await?;
    assert!(matches!(
        store.confirm_web(&session, &next).await,
        Err(Error::StaleRequest)
    ));
    store.finish_displayed(&session, &request, &next).await?;
    assert!(store.needs_web_proof(&session, &next).await?);
    store.played(&session, &next).await?;
    let blocked = store.work(&session).await?;
    assert_eq!(blocked.issue, Some(Issue::Unverified));
    assert_eq!(blocked.replies, [] as [TurnId; 0]);
    store.confirm_web(&session, &next).await?;
    assert_eq!(
        store.work(&session).await?.replies,
        std::slice::from_ref(&next)
    );
    assert!(!store.needs_web_proof(&session, &next).await?);
    Ok(())
}

#[tokio::test]
async fn earlier_playback_and_recovery_cannot_move_a_newer_cursor() -> Result<(), Error> {
    let dir = tempdir()?;
    let data = dir.path().join("data");
    let store = SqliteStore::open(&data).await?;
    let project = Conversation::new(ThreadId::new("thread")?, dir.path().to_owned());
    let first = TurnId::new("first")?;
    let (session, request) = store.for_dispatch(false).record_intent(&project).await?;
    store.acknowledge(&session, &request, &first).await?;
    store.finish_displayed(&session, &request, &first).await?;

    for (name, completion, issue) in [
        (
            "interrupted",
            Completion::Interrupted,
            Some(Issue::Interrupted),
        ),
        ("failed", Completion::Failed, Some(Issue::Failed)),
        ("latest", Completion::Completed, None),
    ] {
        let turn = TurnId::new(name)?;
        let (_, id) = store.for_dispatch(false).record_intent(&project).await?;
        store.acknowledge(&session, &id, &turn).await?;
        store.finish(&session, &id, &turn, completion).await?;
        assert_eq!(store.work(&session).await?.issue, issue);
    }
    sqlx::query("UPDATE requests SET state='pending', outcome=NULL WHERE id = ?")
        .bind(request.as_str())
        .execute(&store.pool)
        .await?;
    store.pool.close().await;

    let store = SqliteStore::open(&data).await?;
    let latest = TurnId::new("latest")?;
    assert_eq!(
        store
            .finish(&session, &request, &first, Completion::Completed)
            .await?,
        latest
    );
    assert_eq!(
        store.work(&session).await?.replies,
        [first.clone(), latest.clone()]
    );
    store.played(&session, &first).await?;
    store.played(&session, &first).await?;
    assert_eq!(
        store.work(&session).await?.replies,
        std::slice::from_ref(&latest)
    );
    assert_eq!(
        store
            .load(project.workspace())
            .await?
            .unwrap()
            .last_displayed,
        Some(latest)
    );
    Ok(())
}

#[tokio::test]
async fn work_isolates_pending_replies_from_unverified_turns_and_tracked_delegations()
-> Result<(), Error> {
    use orbe_core::delegation::{CallId, DelegationStore, Target};

    let root = tempdir()?;
    let data = root.path().join("data");
    let workspace = root.path().join("project");
    fs::create_dir(&workspace).await?;
    let store = SqliteStore::open(&data).await?;
    let project = Conversation::new(ThreadId::new("thread-work-cap")?, workspace);

    // Record one genuinely playable direct voice reply early in the session.
    let (session, reply_req) = store.for_dispatch(false).record_intent(&project).await?;
    let reply_turn = TurnId::new("playable-first")?;
    store.acknowledge(&session, &reply_req, &reply_turn).await?;
    store
        .finish(&session, &reply_req, &reply_turn, Completion::Completed)
        .await?;

    // Add an unverified web turn that can never be marked played.
    let (_, web_req) = store.for_dispatch(true).record_intent(&project).await?;
    let web_turn = TurnId::new("unverified-web")?;
    store.acknowledge(&session, &web_req, &web_turn).await?;
    store
        .finish(&session, &web_req, &web_turn, Completion::Completed)
        .await?;

    // Add 260 tracked delegations (exceeding the 256-item delegation cap).
    for index in 0..260 {
        let (_, req) = store.record_intent(&project).await?;
        let turn = TurnId::new(format!("delegation-{index}"))?;
        store.acknowledge(&session, &req, &turn).await?;
        store
            .begin_delegation(
                &session,
                &req,
                &turn,
                &CallId::new(format!("call-{index}"))?,
                Target::New,
            )
            .await?;
        store
            .finish(&session, &req, &turn, Completion::Completed)
            .await?;
    }

    // Add one idle completed typed turn as the latest row.
    let (_, latest_req) = store.record_intent(&project).await?;
    let latest_turn = TurnId::new("idle-latest")?;
    store
        .acknowledge(&session, &latest_req, &latest_turn)
        .await?;
    store
        .finish(&session, &latest_req, &latest_turn, Completion::Completed)
        .await?;

    let snapshot = store.work(&session).await?;
    assert_eq!(snapshot.issue, None);
    assert_eq!(snapshot.replies, [reply_turn]);
    assert_eq!(snapshot.assignments.len(), 256);
    assert!(snapshot.truncated);
    Ok(())
}
