//! Forwards domain progress to the client as `notifications/progress`.
//!
//! The domain reports progress through the synchronous, must-not-block
//! [`ProgressSink`]; sending an MCP notification is async. A `watch` channel
//! bridges the two: `report` overwrites the latest value and returns at
//! once, and a forwarding task sends whatever is newest. A slow client
//! therefore sees fewer updates, never a backlog of stale ones.
//!
//! Progress is opt-in per request: without a `progressToken` in the
//! request's `_meta` nothing is sent and no task is spawned.

use rmcp::RoleServer;
use rmcp::model::{ProgressNotificationParam, ProgressToken};
use rmcp::service::{Peer, RequestContext};
use steam_mcp_core::advisor::{NoProgress, ProgressSink};
use tokio::sync::watch;
use tokio::task::JoinHandle;

#[derive(Debug, Clone, PartialEq)]
struct Update {
    done: u64,
    total: u64,
    message: String,
}

struct WatchSink(watch::Sender<Option<Update>>);

impl ProgressSink for WatchSink {
    fn report(&self, done: u64, total: u64, message: &str) {
        self.0.send_replace(Some(Update {
            done,
            total,
            message: message.to_owned(),
        }));
    }
}

/// Progress reporting for one request.
pub(crate) struct ProgressRelay {
    active: Option<(WatchSink, JoinHandle<()>)>,
}

impl ProgressRelay {
    /// Starts forwarding if the request asked for progress.
    pub(crate) fn start(context: &RequestContext<RoleServer>) -> Self {
        let active = context.meta.get_progress_token().map(|token| {
            let (sender, receiver) = watch::channel(None);
            let forwarder = tokio::spawn(forward(context.peer.clone(), token, receiver));
            (WatchSink(sender), forwarder)
        });
        ProgressRelay { active }
    }

    /// The sink to hand to the domain.
    pub(crate) fn sink(&self) -> &dyn ProgressSink {
        match &self.active {
            Some((sink, _)) => sink,
            None => &NoProgress,
        }
    }

    /// Flushes the last update. Awaiting this before returning the result
    /// keeps notifications ahead of the response on the wire.
    pub(crate) async fn finish(self) {
        if let Some((sink, forwarder)) = self.active {
            drop(sink);
            if let Err(error) = forwarder.await {
                tracing::debug!(%error, "progress forwarder ended abnormally");
            }
        }
    }
}

async fn forward(
    peer: Peer<RoleServer>,
    token: ProgressToken,
    mut updates: watch::Receiver<Option<Update>>,
) {
    // The spec requires progress to increase with every notification, so an
    // update that does not move forward is skipped rather than sent.
    let mut last_done = None;
    // `changed` still yields the final value after the sender is dropped,
    // then errors, which ends the loop.
    while updates.changed().await.is_ok() {
        let Some(update) = updates.borrow_and_update().clone() else {
            continue;
        };
        if last_done.is_some_and(|last| update.done <= last) {
            continue;
        }
        last_done = Some(update.done);
        let notification = ProgressNotificationParam::new(token.clone(), update.done as f64)
            .with_total(update.total as f64)
            .with_message(update.message);
        if let Err(error) = peer.notify_progress(notification).await {
            // The client went away; the request itself will be cancelled.
            tracing::debug!(%error, "could not deliver a progress notification");
            return;
        }
    }
}
