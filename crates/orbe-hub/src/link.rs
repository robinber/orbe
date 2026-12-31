//! What a running worker shares with its task.

use std::sync::Arc;

use orbe_codex::{Approval, Decision};
use tokio::sync::mpsc::{self, UnboundedReceiver, UnboundedSender};
use tokio::sync::{Notify, watch};

/// Sent to a worker while it runs. Each one comes from an action of the user.
pub(crate) enum Order {
    Stop,
    Steer(String),
    Decide(String, Decision),
}

/// The worker's end.
pub(crate) struct Link {
    pub(crate) orders: UnboundedReceiver<Order>,
    pub(crate) report: Report,
    /// The agent may not have taken one of the user's corrections.
    pub(crate) missed: bool,
}

impl Link {
    /// Apply what arrived before the first send. Returns false if the user stopped the task.
    pub(crate) fn revise(&mut self, request: &mut String) -> bool {
        while let Ok(order) = self.orders.try_recv() {
            match order {
                Order::Stop => return false,
                Order::Steer(text) => {
                    request.push_str("\n\n");
                    request.push_str(&text);
                }
                Order::Decide(..) => {}
            }
        }
        true
    }

    /// Refuse new orders and say whether a correction was missed. Nothing sends it
    /// again, since the user may have stopped the task or changed their mind.
    pub(crate) fn close(mut self) -> bool {
        self.orders.close();
        while let Ok(order) = self.orders.try_recv() {
            self.missed |= matches!(order, Order::Steer(_));
        }
        self.missed
    }
}

pub(crate) struct Report {
    progress: watch::Sender<Option<String>>,
    approval: watch::Sender<Option<Approval>>,
    changed: Arc<Notify>,
}

/// The task's end.
pub(crate) struct Handle {
    pub(crate) orders: UnboundedSender<Order>,
    pub(crate) progress: watch::Receiver<Option<String>>,
    pub(crate) approval: watch::Receiver<Option<Approval>>,
}

pub(crate) fn link(changed: Arc<Notify>) -> (Link, Handle) {
    let (order, orders) = mpsc::unbounded_channel();
    let (progress, latest) = watch::channel(None);
    let (approval, pending) = watch::channel(None);
    (
        Link {
            orders,
            report: Report {
                progress,
                approval,
                changed,
            },
            missed: false,
        },
        Handle {
            orders: order,
            progress: latest,
            approval: pending,
        },
    )
}

impl Report {
    pub(crate) fn progress(&self, text: String) {
        self.progress.send_replace(Some(text));
    }

    pub(crate) fn latest(&self) -> Option<String> {
        self.progress.borrow().clone()
    }

    pub(crate) fn review(&self, approval: Option<&Approval>) {
        let changed = self.approval.send_if_modified(|shown| {
            let changed = shown.as_ref().map(|old| &old.id) != approval.map(|new| &new.id);
            if changed {
                *shown = approval.cloned();
            }
            changed
        });
        if changed {
            self.changed.notify_one();
        }
    }
}

impl Drop for Report {
    fn drop(&mut self) {
        // A worker that ended can no longer receive a decision.
        self.review(None);
    }
}

/// Wait for a stop order. Nothing else applies to this worker.
pub(crate) async fn stopped(orders: &mut UnboundedReceiver<Order>) {
    while let Some(order) = orders.recv().await {
        if matches!(order, Order::Stop) {
            return;
        }
    }
    std::future::pending::<()>().await;
}
