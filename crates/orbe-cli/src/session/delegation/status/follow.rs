//! A single cancellable reader for already accepted local receipts.

use std::path::Path;
use std::time::Duration;

use orbe_core::delegation::{ChatStatus, Delegation, Progress, ReportState};
use orbe_core::storage::Storage;
use tokio::sync::Notify;
use tokio::time::{sleep, timeout};

use super::{Local, ReceiptObserver, Worktrees, refresh};
use crate::voice::Port;

const INTERVAL: Duration = Duration::from_secs(5);
const BACKOFF: Duration = Duration::from_secs(60);

fn active(saved: &Delegation) -> bool {
    matches!(saved.status, ChatStatus::Accepted | ChatStatus::TimedOut)
        || (saved.report == Some(ReportState::Waiting)
            && matches!(saved.status, ChatStatus::Replied | ChatStatus::Shared))
}

/// Checks less and less often while the saved evidence stays the same.
struct Pace {
    delay: Duration,
    seen: Vec<(ChatStatus, Option<ReportState>, Option<Progress>)>,
}

impl Pace {
    fn new() -> Self {
        Self {
            delay: INTERVAL,
            seen: Vec::new(),
        }
    }

    fn note(&mut self, assignments: &[Delegation]) {
        let seen = assignments
            .iter()
            .map(|saved| (saved.status, saved.report, saved.progress.clone()))
            .collect();
        if self.seen != seen {
            self.seen = seen;
            self.delay = INTERVAL;
        }
    }

    async fn rest(&mut self, wake: &Notify) {
        tokio::select! {
            () = wake.notified() => self.delay = INTERVAL,
            () = sleep(self.delay) => self.delay = (self.delay * 2).min(BACKOFF),
        }
    }
}

impl Local {
    // Capture only the pool and workspace. The foreground owns all permissions,
    // the current Codex conversation and any pending approval.
    pub(crate) fn follow<'a, S: Worktrees + ReceiptObserver>(
        &self,
        workspace: &'a Path,
        port: &'a Port,
        finder: bool,
        source: &'a S,
    ) -> impl Future<Output = ()> + use<'a, S> {
        let store = self.store.clone();
        let home = self.assistant_home.clone();
        async move {
            let mut offset = 0;
            loop {
                port.follow.notified().await;
                let mut pace = Pace::new();
                // The project CLI already performs its immediate status check.
                if !finder {
                    sleep(INTERVAL).await;
                }
                loop {
                    let Ok(Some(session)) = store.load(workspace).await else {
                        break;
                    };
                    let Ok(work) = store.work(&session.id).await else {
                        break;
                    };
                    let assignments: Vec<_> = work
                        .assignments
                        .iter()
                        .filter(|saved| active(saved))
                        .collect();
                    if assignments.is_empty() {
                        break;
                    }
                    // Rotate through bounded batches so a large history cannot starve later receipts.
                    for _ in 0..assignments.len().min(4) {
                        let saved = assignments[offset % assignments.len()];
                        offset = (offset + 1) % assignments.len();
                        let _ = timeout(
                            Duration::from_secs(12),
                            refresh(&store, &session.id, saved, home.as_deref(), None, source),
                        )
                        .await;
                        if let Ok(work) = store.work(&session.id).await {
                            pace.note(&work.assignments);
                            #[cfg(target_os = "macos")]
                            port.capsule.show_work(&work);
                        }
                    }
                    pace.rest(&port.follow).await;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests;
