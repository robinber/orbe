//! A single cancellable reader for already accepted local receipts.

use std::path::Path;
use std::time::Duration;

use orbe_core::delegation::{ChatStatus, Delegation, ReportState};
use orbe_core::storage::Storage;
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
            let mut delay = INTERVAL;
            let mut offset = 0;
            loop {
                port.follow.notified().await;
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
                    let mut available = true;
                    for _ in 0..assignments.len().min(4) {
                        let saved = assignments[offset % assignments.len()];
                        offset = (offset + 1) % assignments.len();
                        let result = timeout(
                            Duration::from_secs(12),
                            refresh(&store, &session.id, saved, home.as_deref(), None, source),
                        )
                        .await;
                        available &= matches!(result, Ok(Ok(_)));
                        #[cfg(target_os = "macos")]
                        if let Ok(work) = store.work(&session.id).await {
                            port.capsule.show_work(&work);
                        }
                    }
                    delay = if available {
                        INTERVAL
                    } else {
                        (delay * 2).min(BACKOFF)
                    };
                    tokio::select! {
                        () = port.follow.notified() => delay = INTERVAL,
                        () = sleep(delay) => {}
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests;
