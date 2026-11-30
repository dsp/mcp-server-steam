//! How much one user may ask of the server at once.
//!
//! Steam and the store rate-limit this server as a whole, so what one
//! account does is felt by every other. Two budgets keep one account from
//! taking it all:
//!
//! - **Tool calls in flight.** A signed-in user has at most
//!   [`Limits::calls_per_user`] tool calls running. One more waits briefly
//!   for a free slot and is then refused with an error result that says to
//!   send fewer calls at once. A server that acts as one configured account
//!   (stdio, HTTP without sign-in) has nobody to protect and no such limit.
//! - **Full taste analyses.** The one heavy thing this server does. At most
//!   one runs per user and [`Limits::analyses`] on the whole server, and a
//!   user may start only [`Limits::analysis_starts_per_user`] within
//!   [`Limits::analysis_window`], however they are asked for: as a task, or
//!   inline, started and cancelled or left to finish. Every path to a full
//!   analysis goes through [`Limiter::analysis_slot`], so declaring the
//!   tasks extension neither buys more than a basic client gets nor less.
//!
//! State is in process memory and per process, like the task registry.

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use steam_mcp_core::SteamId;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use tokio::time::Instant;

/// The budgets of one server.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Limits {
    /// Tool calls a signed-in user may have in flight at once.
    pub calls_per_user: usize,
    /// How long a tool call waits for one of those slots before it is
    /// refused.
    pub call_wait: Duration,
    /// Full taste analyses that may run on the whole server at once.
    pub analyses: usize,
    /// Full taste analyses a user may start within `analysis_window`.
    pub analysis_starts_per_user: usize,
    pub analysis_window: Duration,
}

impl Default for Limits {
    fn default() -> Self {
        Limits {
            calls_per_user: 4,
            call_wait: Duration::from_secs(10),
            analyses: 4,
            analysis_starts_per_user: 6,
            analysis_window: Duration::from_secs(10 * 60),
        }
    }
}

/// Why a slot was not granted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Busy {
    /// The user has this many tool calls in flight and none finished in
    /// time.
    Calls(usize),
    /// A full analysis for this user is already running.
    OwnAnalysis,
    /// The server runs as many full analyses as it allows.
    Server,
    /// The user started this many full analyses within the window.
    Starts { limit: usize, window: Duration },
}

/// What a user did with full analyses lately.
struct AnalysisUse {
    /// One permit: the user's analysis that is running.
    running: Arc<Semaphore>,
    /// When the user's recent analyses started, oldest first.
    starts: VecDeque<Instant>,
}

/// The budgets and who is using them. Shared by every clone of a server.
pub(crate) struct Limiter {
    limits: Limits,
    calls: Mutex<HashMap<SteamId, Arc<Semaphore>>>,
    analyses: Arc<Semaphore>,
    analysis_use: Mutex<HashMap<SteamId, AnalysisUse>>,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    // Nothing panics while these maps are locked, and a map of semaphores
    // is usable whatever happened.
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// How many users' idle records are kept before they are cleared out.
const IDLE_RECORDS: usize = 256;

impl Limiter {
    pub(crate) fn new(limits: Limits) -> Arc<Self> {
        Arc::new(Limiter {
            limits,
            calls: Mutex::new(HashMap::new()),
            analyses: Arc::new(Semaphore::new(limits.analyses)),
            analysis_use: Mutex::new(HashMap::new()),
        })
    }

    /// A slot for one tool call of `user`, held until the returned value is
    /// dropped. Waits up to [`Limits::call_wait`] for one to become free.
    pub(crate) async fn call_slot(self: &Arc<Self>, user: SteamId) -> Result<CallSlot, Busy> {
        let semaphore = lock(&self.calls)
            .entry(user)
            .or_insert_with(|| Arc::new(Semaphore::new(self.limits.calls_per_user)))
            .clone();
        let mut slot = CallSlot {
            limiter: self.clone(),
            user,
            semaphore,
            permit: None,
        };
        let acquire = slot.semaphore.clone().acquire_owned();
        match tokio::time::timeout(self.limits.call_wait, acquire).await {
            Ok(Ok(permit)) => {
                slot.permit = Some(permit);
                Ok(slot)
            }
            // The semaphore is never closed; a timeout is the one way out.
            _ => Err(Busy::Calls(self.limits.calls_per_user)),
        }
    }

    /// The right to run one full analysis for `user`, held until the
    /// returned value is dropped. Waits up to `wait` for the user's running
    /// analysis to end and for a slot of the server.
    pub(crate) async fn analysis_slot(
        self: &Arc<Self>,
        user: SteamId,
        wait: Duration,
    ) -> Result<AnalysisSlot, Busy> {
        let deadline = Instant::now() + wait;
        // Checked before waiting, so a user over the limit learns at once,
        // and again when the slot is granted, which is when a start counts.
        let own = self.analysis_use(user, false)?;
        let Ok(Ok(own)) = tokio::time::timeout_at(deadline, own.acquire_owned()).await else {
            return Err(Busy::OwnAnalysis);
        };
        let shared = self.analyses.clone().acquire_owned();
        let Ok(Ok(shared)) = tokio::time::timeout_at(deadline, shared).await else {
            return Err(Busy::Server);
        };
        self.analysis_use(user, true)?;
        Ok(AnalysisSlot {
            _own: own,
            _shared: shared,
        })
    }

    /// The user's record, refusing when they started too many analyses
    /// lately; `start` records one more.
    fn analysis_use(&self, user: SteamId, start: bool) -> Result<Arc<Semaphore>, Busy> {
        let now = Instant::now();
        let window = self.limits.analysis_window;
        let recent = |at: &Instant| now.saturating_duration_since(*at) < window;
        let mut records = lock(&self.analysis_use);
        if records.len() > IDLE_RECORDS {
            // Whoever neither runs nor recently started an analysis has
            // nothing worth remembering.
            records.retain(|_, record| {
                Arc::strong_count(&record.running) > 1 || record.starts.back().is_some_and(recent)
            });
        }
        let record = records.entry(user).or_insert_with(|| AnalysisUse {
            running: Arc::new(Semaphore::new(1)),
            starts: VecDeque::new(),
        });
        while record.starts.front().is_some_and(|at| !recent(at)) {
            record.starts.pop_front();
        }
        if record.starts.len() >= self.limits.analysis_starts_per_user {
            return Err(Busy::Starts {
                limit: self.limits.analysis_starts_per_user,
                window,
            });
        }
        if start {
            record.starts.push_back(now);
        }
        Ok(record.running.clone())
    }

    #[cfg(test)]
    fn users_with_calls(&self) -> usize {
        lock(&self.calls).len()
    }
}

/// One tool call's place among its user's calls in flight.
pub(crate) struct CallSlot {
    limiter: Arc<Limiter>,
    user: SteamId,
    semaphore: Arc<Semaphore>,
    permit: Option<OwnedSemaphorePermit>,
}

impl Drop for CallSlot {
    fn drop(&mut self) {
        drop(self.permit.take());
        let mut calls = lock(&self.limiter.calls);
        // References are handed out under this lock only. Two left, the
        // map's and this one, means nobody else holds or awaits a slot of
        // this user, so the record can go.
        if Arc::strong_count(&self.semaphore) == 2 {
            calls.remove(&self.user);
        }
    }
}

/// The right to run one full analysis.
pub(crate) struct AnalysisSlot {
    _own: OwnedSemaphorePermit,
    _shared: OwnedSemaphorePermit,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing;

    const SHORT: Duration = Duration::from_secs(1);

    #[tokio::test(start_paused = true)]
    async fn a_user_has_a_bounded_number_of_calls_in_flight() {
        let limiter = Limiter::new(Limits {
            calls_per_user: 2,
            call_wait: Duration::from_secs(5),
            ..Limits::default()
        });
        let first = limiter.call_slot(testing::user()).await.expect("first");
        let _second = limiter.call_slot(testing::user()).await.expect("second");
        let started = Instant::now();
        assert_eq!(
            limiter.call_slot(testing::user()).await.err(),
            Some(Busy::Calls(2))
        );
        assert_eq!(started.elapsed(), Duration::from_secs(5), "it waited");
        // Another user is not affected.
        let _theirs = limiter
            .call_slot(testing::other_user())
            .await
            .expect("other user");

        // A call that waits gets the slot a finished call frees.
        let waiting = tokio::spawn({
            let limiter = limiter.clone();
            async move { limiter.call_slot(testing::user()).await.is_ok() }
        });
        tokio::time::sleep(SHORT).await;
        drop(first);
        assert!(waiting.await.expect("joined"));
    }

    #[tokio::test(start_paused = true)]
    async fn nothing_is_remembered_about_a_user_without_calls() {
        let limiter = Limiter::new(Limits::default());
        let first = limiter.call_slot(testing::user()).await.expect("first");
        let second = limiter.call_slot(testing::user()).await.expect("second");
        assert_eq!(limiter.users_with_calls(), 1);
        drop(first);
        assert_eq!(limiter.users_with_calls(), 1, "one call is still running");
        drop(second);
        assert_eq!(limiter.users_with_calls(), 0);
    }

    #[tokio::test(start_paused = true)]
    async fn one_analysis_per_user_and_a_few_on_the_server() {
        let limiter = Limiter::new(Limits {
            analyses: 1,
            ..Limits::default()
        });
        let mine = limiter
            .analysis_slot(testing::user(), SHORT)
            .await
            .expect("first");
        assert_eq!(
            limiter.analysis_slot(testing::user(), SHORT).await.err(),
            Some(Busy::OwnAnalysis)
        );
        assert_eq!(
            limiter
                .analysis_slot(testing::other_user(), SHORT)
                .await
                .err(),
            Some(Busy::Server)
        );
        // Whoever waits long enough gets the slot when it is free.
        let waiting = tokio::spawn({
            let limiter = limiter.clone();
            async move {
                limiter
                    .analysis_slot(testing::other_user(), Duration::from_secs(60))
                    .await
                    .is_ok()
            }
        });
        tokio::time::sleep(SHORT).await;
        drop(mine);
        assert!(waiting.await.expect("joined"));
    }

    #[tokio::test(start_paused = true)]
    async fn a_user_starts_only_so_many_analyses_in_a_while() {
        let limiter = Limiter::new(Limits {
            analysis_starts_per_user: 3,
            analysis_window: Duration::from_secs(600),
            ..Limits::default()
        });
        for _ in 0..3 {
            // Started and dropped at once, as start-then-cancel does.
            limiter
                .analysis_slot(testing::user(), SHORT)
                .await
                .expect("within the limit");
            tokio::time::sleep(SHORT).await;
        }
        let started = Instant::now();
        assert_eq!(
            limiter.analysis_slot(testing::user(), SHORT).await.err(),
            Some(Busy::Starts {
                limit: 3,
                window: Duration::from_secs(600)
            })
        );
        assert_eq!(started.elapsed(), Duration::ZERO, "refused without waiting");
        limiter
            .analysis_slot(testing::other_user(), SHORT)
            .await
            .expect("another user has their own count");
        // The window moves on.
        tokio::time::sleep(Duration::from_secs(598)).await;
        limiter
            .analysis_slot(testing::user(), SHORT)
            .await
            .expect("the oldest start left the window");
    }
}
