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
    online: Cell<bool>,
    complete: Cell<bool>,
    reads: Cell<usize>,
}

impl Worktrees for Source {
    type Error = &'static str;

    fn worktrees(&self) -> impl Future<Output = std::result::Result<Vec<Project>, Self::Error>> {
        ready(if self.online.get() {
            Ok(vec![self.project.clone()])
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

async fn accepted(home: &Path) -> Result<(Local, Source)> {
    let cwd = home.join(ASSISTANT);
    let path = home.join("Atlas");
    tokio::fs::create_dir_all(&cwd).await?;
    tokio::fs::create_dir(&path).await?;
    let project = Project::new(path.to_str().unwrap(), "instance")?;
    let main = Conversation::new(ThreadId::new("thread")?, cwd.clone());
    let data = home.join(".orbe");
    let store = SqliteStore::open(&data).await?;
    let chat = ChatId::new("chat")?;
    for name in ["first", "second"] {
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
    let (local, source) = accepted(&home).await?;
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
