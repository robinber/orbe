use std::cell::Cell;
use std::future::ready;

use super::*;
use crate::Result;
use crate::orca::Audit;
use crate::session::{ASSISTANT, Observation};
use orbe_core::delegation::{
    CallId, ChatId, DelegationStore, Progress, Project, ReceiptId, RunId, Target,
};
use orbe_core::storage::RequestId;
use orbe_core::{Conversation, ThreadId, TurnId};
use orbe_storage::SqliteStore;

struct Source {
    project: Project,
    other: Option<Project>,
    online: Cell<bool>,
    complete: Cell<bool>,
    reads: Cell<usize>,
}

impl Worktrees for Source {
    type Error = &'static str;

    fn worktrees(&self) -> impl Future<Output = std::result::Result<Vec<Project>, Self::Error>> {
        ready(if self.online.get() {
            Ok(std::iter::once(self.project.clone())
                .chain(self.other.clone())
                .collect())
        } else {
            Err("offline")
        })
    }
}

impl ReceiptObserver for Source {
    type Error = &'static str;

    fn observe(
        &self,
        chat: &ChatId,
        receipt: &ReceiptId,
        parent: Option<&RequestId>,
    ) -> impl Future<Output = std::result::Result<Observation<Self::Error>, Self::Error>> {
        assert_eq!(chat.as_str(), "chat");
        assert!(parent.is_some());
        self.reads.set(self.reads.get() + 1);
        let first = receipt.as_str() == "first";
        let ready_now = first && self.complete.get();
        let progress = Progress {
            run: RunId::new(if first {
                "run_000000000001"
            } else {
                "run_000000000002"
            })
            .unwrap(),
            total: 5,
            completed: if ready_now { 5 } else { 4 },
            blocked: u32::from(!first),
            failed: 0,
        };
        ready(Ok(Observation::Audit {
            status: ChatStatus::Shared,
            evidence: Ok(Audit {
                progress,
                finding: ready_now.then(|| "Private conclusion".to_owned()),
            }),
        }))
    }
}

async fn accepted(home: &Path, count: usize) -> Result<(Local, Source)> {
    let cwd = home.join(ASSISTANT);
    let path = home.join("Atlas");
    tokio::fs::create_dir_all(&cwd).await?;
    tokio::fs::create_dir(&path).await?;
    let project = Project::new(path.to_str().unwrap(), "instance")?;
    let main = Conversation::new(ThreadId::new("thread")?, cwd.clone());
    let data = home.join(".orbe");
    let store = SqliteStore::open(&data).await?;
    let chat = ChatId::new("chat")?;
    for name in ["first", "second"].into_iter().take(count) {
        let (id, parent) = store.record_intent(&main).await?;
        let turn = TurnId::new(name)?;
        let call = CallId::new(name)?;
        let target = if name == "first" {
            Target::New
        } else {
            Target::FollowUp(&chat)
        };
        store.acknowledge(&id, &parent, &turn).await?;
        store
            .begin_for_project(&id, &parent, &turn, &call, target, Some(&project))
            .await?;
        store.expect_report(&id, &call).await?;
        if name == "first" {
            store.record_chat(&id, &call, &chat).await?;
        }
        store
            .record_receipt(&id, &call, &chat, &ReceiptId::new(name)?)
            .await?;
        store.finish_displayed(&id, &parent, &turn).await?;
    }
    drop(store);
    let store = SqliteStore::open(&data).await?;
    let local = Local {
        assistant_home: Some(home.to_owned()),
        session: store.load(&cwd).await?,
        store,
        preview: None,
        incomplete: false,
        #[cfg(target_os = "macos")]
        verification: None,
    };
    Ok((
        local,
        Source {
            project,
            other: None,
            online: Cell::new(true),
            complete: Cell::new(false),
            reads: Cell::new(0),
        },
    ))
}

#[tokio::test]
async fn restart_and_wake_use_read_only_receipts_and_keep_independent_counts() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let home = dir.path().canonicalize()?;
    let (local, source) = accepted(&home, 2).await?;
    let port = Port::default();
    let cwd = home.join(ASSISTANT);
    let verify = async {
        port.follow.notify_one();
        loop {
            let work = local.work().await?;
            if work.assignments.iter().all(|a| a.progress_at.is_some()) {
                break;
            }
            tokio::task::yield_now().await;
        }
        assert_eq!(source.reads.get(), 2);
        source.online.set(false);
        let reader = local.inspection();
        let stale = reader.audits(None, &source).await.unwrap().report().text;
        assert!(stale.contains("Last observation") && stale.contains("1 blocked"));
        assert_eq!(source.reads.get(), 2);
        source.online.set(true);
        source.complete.set(true);
        port.follow.notify_one();
        loop {
            let work = local.work().await?;
            if work.assignments[0].report == Some(ReportState::Ready) && source.reads.get() == 4 {
                assert_eq!(work.assignments[1].report, Some(ReportState::Waiting));
                break;
            }
            tokio::task::yield_now().await;
        }
        let status = reader.audits(None, &source).await.unwrap().report().text;
        assert!(
            status.contains("5 of 5") && status.contains("4 of 5") && status.contains("1 blocked")
        );
        assert!(status.contains("same project"));
        assert!(!status.contains("Private") && !status.contains("run_"));
        Result::Ok(())
    };
    tokio::select! {
        () = local.follow(&cwd, &port, true, &source) => panic!("unexpected reader exit"),
        result = timeout(Duration::from_secs(3), verify) => result?,
    }
}

#[tokio::test]
async fn a_spoken_finding_requires_the_right_registered_project_and_current_evidence() -> Result<()>
{
    let dir = tempfile::tempdir()?;
    let home = dir.path().canonicalize()?;
    let (local, mut source) = accepted(&home, 1).await?;
    let other = home.join("Blue");
    tokio::fs::create_dir(&other).await?;
    source.other = Some(Project::new(other.to_str().unwrap(), "other")?);
    source.complete.set(true);
    let read = local.inspection();
    let turn = TurnId::new("first")?;
    for (transcript, project) in [
        ("Audit Blue", None),
        ("Audit Vulcan", None),
        ("Atlas and Blue", Some("Atlas")),
        ("Atlas", Some("Blue")),
        ("Audit AtlasTwo", Some("Atlas")),
    ] {
        let (id, message) = read.finding(None, transcript, project, &source).await;
        assert!(id.is_none() && !message.contains("Private"));
    }
    assert_eq!(source.reads.get(), 0);
    for project in [None, Some("Projet Atlas"), Some("Atlas")] {
        let (id, message) = read
            .finding(None, "Audit du projet Atlas.", project, &source)
            .await;
        assert_eq!(id.as_ref(), Some(&turn));
        assert_eq!(message, "Audit du projet Atlas. Private conclusion");
    }
    assert_eq!(read.pending_count().await, 1);
    let counts = read.spoken_status("Atlas", None, false, &source).await?;
    assert!(
        matches!(counts, Some((_, crate::session::DelegationStatus::Counts(s)))
        if s.contains("5 tâches terminées sur 5") && !s.contains("Private"))
    );
    source.online.set(false);
    let (id, message) = read.finding(Some(&turn), "", None, &source).await;
    assert!(id.is_none() && !message.contains("Private"));
    assert_eq!(read.pending_count().await, 1);
    source.online.set(true);
    source.complete.set(false);
    let (id, message) = read.finding(Some(&turn), "", None, &source).await;
    assert!(id.is_none() && !message.contains("Private"));
    Ok(())
}

#[tokio::test]
async fn unavailable_audit_does_not_hide_later_direct_answers() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let home = dir.path().canonicalize()?;
    let (local, source) = accepted(&home, 1).await?;
    source.complete.set(true);
    let read = local.inspection();
    let audit = TurnId::new("first")?;
    read.finding(Some(&audit), "", None, &source).await;
    let main = Conversation::new(ThreadId::new("thread")?, home.join(ASSISTANT));
    let store = local.store.for_dispatch(false);
    for name in ["A", "B"] {
        let (id, parent) = store.record_intent(&main).await?;
        let turn = TurnId::new(name)?;
        store.acknowledge(&id, &parent, &turn).await?;
        store.finish_displayed(&id, &parent, &turn).await?;
    }
    assert_eq!(read.pending_count().await, 3);
    assert_eq!(
        read.next_result("next", None, None).await?,
        (audit.clone(), true)
    );
    assert!(read.next_result("Blue", Some("Blue"), None).await.is_err());
    for name in ["A", "B"] {
        let (id, delegated) = read.next_result("next", None, Some(&audit)).await?;
        assert!(!delegated);
        assert_eq!(id.as_str(), name);
        local.played(&id).await?;
    }
    assert_eq!(
        read.next_result("next", None, Some(&audit)).await?,
        (audit, true)
    );
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn checks_slow_down_until_the_evidence_changes_or_a_wake_arrives() -> Result<()> {
    let mut saved = Delegation {
        project: None,
        parent: RequestId::new("parent")?,
        turn: TurnId::new("turn")?,
        call: CallId::new("call")?,
        chat: None,
        receipt: None,
        report: Some(ReportState::Waiting),
        progress: None,
        progress_at: None,
        status: ChatStatus::Accepted,
        observed_at: 0,
    };
    let wake = Notify::new();
    let mut pace = Pace::new();
    let mut check = async |saved: &Delegation| {
        let start = tokio::time::Instant::now();
        pace.note(std::slice::from_ref(saved));
        pace.rest(&wake).await;
        start.elapsed().as_secs()
    };
    for expected in [5, 10, 20, 40, 60, 60] {
        assert_eq!(check(&saved).await, expected);
        saved.observed_at += 1;
        saved.progress_at = Some(saved.observed_at);
    }
    saved.progress = Some(Progress {
        run: RunId::new("run_000000000001")?,
        total: 2,
        completed: 0,
        failed: 0,
        blocked: 0,
    });
    assert_eq!(check(&saved).await, 5);
    assert_eq!(check(&saved).await, 10);
    if let Some(progress) = &mut saved.progress {
        progress.completed = 1;
    }
    assert_eq!(check(&saved).await, 5);
    assert_eq!(check(&saved).await, 10);
    saved.status = ChatStatus::Shared;
    assert_eq!(check(&saved).await, 5);
    assert_eq!(check(&saved).await, 10);
    wake.notify_one();
    assert_eq!(check(&saved).await, 0);
    assert_eq!(check(&saved).await, 5);
    assert_eq!(check(&saved).await, 10);
    Ok(())
}
