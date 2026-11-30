//! Tasks (extension `io.modelcontextprotocol/tasks`): long tool calls a
//! client polls instead of holding a request open.
//!
//! A purpose-built registry rather than rmcp's `TaskManager`, because the
//! requirements here are about *whose* task it is and *how many* there may
//! be, which the SDK's manager does not model:
//!
//! - **Bound to a user.** Every task belongs to the Steam user who started
//!   it. Another user asking for it gets exactly the answer an unknown id
//!   gets, so an id is not even confirmed to exist.
//! - **Unguessable.** Ids are 192 random bits from the operating system.
//! - **Bounded.** A user has at most [`TaskLimits::per_user`] tasks running
//!   and the server [`TaskLimits::total`]; asking for work that is already
//!   running returns the running task. Finished results are kept per user
//!   up to [`TaskLimits::retained_per_user`].
//! - **Expiring.** A task lives for [`TaskLimits::ttl`] from its creation,
//!   the lifetime `ttlMs` promises on the wire. After that its work is
//!   stopped if it is still running, and the entry with its result is
//!   freed by a sweeper, whether or not anyone asks again.
//! - **Cancellable.** `tasks/cancel` drops the future doing the work, which
//!   stops it at its next await.
//!
//! State is in process memory. A restart loses running tasks, and
//! `tasks/get` for a lost id answers like any unknown id (`-32602`); the
//! client then calls the tool again. Several instances behind a load
//! balancer would need sticky routing or a shared store; neither is
//! provided (see `docs/DESIGN.md`, section 11).
//!
//! Time is `tokio::time`, so tests drive expiry with a paused clock.

use std::collections::HashMap;
use std::future::Future;
use std::panic::AssertUnwindSafe;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, Weak};
use std::time::Duration;

use futures_util::FutureExt;
use rmcp::model::{CallToolResult, DetailedTask, JsonObject, Task, TaskPayload, TaskStatus};
use steam_mcp_core::SteamId;
use steam_mcp_core::advisor::ProgressSink;
use steam_mcp_core::model::UnixSeconds;
use steam_mcp_core::ports::Clock;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

/// Bounds of the task registry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TaskLimits {
    /// Tasks one user may have running at once.
    pub per_user: usize,
    /// Tasks that may be running on the whole server at once.
    pub total: usize,
    /// Finished tasks kept per user; the oldest is dropped beyond this.
    pub retained_per_user: usize,
    /// Lifetime of a task from its creation, running or finished.
    pub ttl: Duration,
    /// How often a client should poll.
    pub poll_interval: Duration,
}

impl Default for TaskLimits {
    fn default() -> Self {
        TaskLimits {
            per_user: 2,
            total: 16,
            retained_per_user: 4,
            ttl: Duration::from_secs(10 * 60),
            poll_interval: Duration::from_secs(2),
        }
    }
}

/// Why a task was not started.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Refused {
    /// The user already has this many tasks running.
    UserLimit(usize),
    /// The server as a whole is at its limit.
    ServerBusy,
    /// No task id could be generated; the caller should work inline.
    NoRandomness,
}

/// A task as `tools/call` reports it.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Started {
    pub(crate) task: Task,
    /// True when the request joined a task that was already running.
    pub(crate) joined: bool,
}

enum State {
    Working,
    /// The tool's result, as the JSON object `tasks/get` embeds.
    Completed(JsonObject),
    /// A JSON-RPC error object: the work broke, as opposed to a tool
    /// result that reports a problem.
    Failed(JsonObject),
    Cancelled,
}

impl State {
    fn is_working(&self) -> bool {
        matches!(self, State::Working)
    }
}

struct Entry {
    owner: SteamId,
    /// What the task computes; a second request for the same work by the
    /// same user joins it.
    work: &'static str,
    created_at: UnixSeconds,
    created: Instant,
    updated: Instant,
    state: State,
    message: String,
    /// Stops the work: on `tasks/cancel`, on expiry and on eviction.
    stop: CancellationToken,
}

#[derive(Default)]
struct Tasks {
    by_id: HashMap<String, Entry>,
    sweeping: bool,
}

struct Inner {
    limits: TaskLimits,
    clock: Arc<dyn Clock>,
    tasks: Mutex<Tasks>,
}

impl Inner {
    fn lock(&self) -> MutexGuard<'_, Tasks> {
        // The map stays consistent under every panic that can happen while
        // it is locked, so a poisoned lock is still usable.
        self.tasks.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn snapshot(&self, id: &str, entry: &Entry) -> Task {
        let stamp = |at: Instant| {
            let elapsed = at.saturating_duration_since(entry.created).as_secs();
            rfc3339(
                entry
                    .created_at
                    .saturating_add(i64::try_from(elapsed).unwrap_or(i64::MAX)),
            )
        };
        let status = match entry.state {
            State::Working => TaskStatus::Working,
            State::Completed(_) => TaskStatus::Completed,
            State::Failed(_) => TaskStatus::Failed,
            State::Cancelled => TaskStatus::Cancelled,
        };
        Task::new(id, status, stamp(entry.created), stamp(entry.updated))
            .with_status_message(entry.message.clone())
            .with_ttl_ms(millis(self.limits.ttl))
            .with_poll_interval_ms(millis(self.limits.poll_interval))
    }

    /// Drops every task whose lifetime is over, stopping work still running.
    fn sweep(&self, tasks: &mut Tasks) {
        let now = Instant::now();
        tasks.by_id.retain(|_, entry| {
            let alive = now.saturating_duration_since(entry.created) < self.limits.ttl;
            if !alive {
                entry.stop.cancel();
            }
            alive
        });
    }

    /// Records how the work ended, unless the task was cancelled or has
    /// expired in the meantime: a terminal task stays as it is.
    fn settle(&self, id: &str, state: State, message: &str) {
        let mut tasks = self.lock();
        let Some(entry) = tasks.by_id.get_mut(id) else {
            return;
        };
        if !entry.state.is_working() {
            return;
        }
        entry.state = state;
        entry.message = message.to_owned();
        entry.updated = Instant::now();
        let owner = entry.owner;
        // Keep only the newest finished tasks of this user.
        let mut finished: Vec<(Instant, String)> = tasks
            .by_id
            .iter()
            .filter(|(_, entry)| entry.owner == owner && !entry.state.is_working())
            .map(|(id, entry)| (entry.updated, id.clone()))
            .collect();
        finished.sort();
        let excess = finished.len().saturating_sub(self.limits.retained_per_user);
        for (_, id) in finished.into_iter().take(excess) {
            tasks.by_id.remove(&id);
        }
    }
}

/// Where a running task reports what it is doing: the status message a
/// polling client sees. Cheap and non-blocking, as [`ProgressSink`] asks.
pub(crate) struct TaskProgress {
    inner: Weak<Inner>,
    id: String,
}

impl ProgressSink for TaskProgress {
    fn report(&self, done: u64, total: u64, message: &str) {
        let Some(inner) = self.inner.upgrade() else {
            return;
        };
        let mut tasks = inner.lock();
        if let Some(entry) = tasks.by_id.get_mut(&self.id)
            && entry.state.is_working()
        {
            entry.message = format!("{message} ({done} of {total})");
            entry.updated = Instant::now();
        }
    }
}

/// Every task of this process. Cheap to clone; clones share the tasks.
#[derive(Clone)]
pub(crate) struct TaskRegistry {
    inner: Arc<Inner>,
}

impl TaskRegistry {
    pub(crate) fn new(limits: TaskLimits, clock: Arc<dyn Clock>) -> Self {
        TaskRegistry {
            inner: Arc::new(Inner {
                limits,
                clock,
                tasks: Mutex::new(Tasks::default()),
            }),
        }
    }

    /// Starts `work` in the background as a task of `owner`, or returns the
    /// task already doing the same work for them.
    ///
    /// `make` is called at most once, with the sink for progress; the tool
    /// result its future yields becomes the task's result. A panic in the
    /// future fails the task instead of taking anything else down.
    pub(crate) fn start<F, Fut>(
        &self,
        owner: SteamId,
        work: &'static str,
        make: F,
    ) -> Result<Started, Refused>
    where
        F: FnOnce(TaskProgress) -> Fut,
        Fut: Future<Output = CallToolResult> + Send + 'static,
    {
        let inner = &self.inner;
        let (id, stop, task) = {
            let mut tasks = inner.lock();
            inner.sweep(&mut tasks);

            let running = |entry: &&Entry| entry.state.is_working();
            let mut mine = 0;
            for (id, entry) in &tasks.by_id {
                if entry.owner != owner || !entry.state.is_working() {
                    continue;
                }
                if entry.work == work {
                    return Ok(Started {
                        task: inner.snapshot(id, entry),
                        joined: true,
                    });
                }
                mine += 1;
            }
            if mine >= inner.limits.per_user {
                return Err(Refused::UserLimit(inner.limits.per_user));
            }
            if tasks.by_id.values().filter(running).count() >= inner.limits.total {
                return Err(Refused::ServerBusy);
            }

            let id = new_task_id().ok_or(Refused::NoRandomness)?;
            let now = Instant::now();
            let entry = Entry {
                owner,
                work,
                created_at: inner.clock.now(),
                created: now,
                updated: now,
                state: State::Working,
                message: "Starting".to_owned(),
                stop: CancellationToken::new(),
            };
            let stop = entry.stop.clone();
            let task = inner.snapshot(&id, &entry);
            tasks.by_id.insert(id.clone(), entry);
            if !tasks.sweeping {
                tasks.sweeping = true;
                tokio::spawn(sweep_until_empty(Arc::downgrade(inner)));
            }
            (id, stop, task)
        };

        let future = make(TaskProgress {
            inner: Arc::downgrade(inner),
            id: id.clone(),
        });
        tokio::spawn(run(Arc::downgrade(inner), id, stop, future));
        Ok(Started {
            task,
            joined: false,
        })
    }

    /// The task `id` of `owner`, with its result once it has one. `None`
    /// for an id that does not exist, has expired, or belongs to someone
    /// else: the three are indistinguishable on purpose.
    pub(crate) fn get(&self, owner: SteamId, id: &str) -> Option<DetailedTask> {
        let mut tasks = self.inner.lock();
        self.inner.sweep(&mut tasks);
        let entry = tasks.by_id.get(id).filter(|entry| entry.owner == owner)?;
        let payload = match &entry.state {
            State::Working => TaskPayload::Working,
            State::Completed(result) => TaskPayload::Completed {
                result: result.clone(),
            },
            State::Failed(error) => TaskPayload::Failed {
                error: error.clone(),
            },
            State::Cancelled => TaskPayload::Cancelled,
        };
        Some(DetailedTask::new(self.inner.snapshot(id, entry), payload))
    }

    /// Cancels the task `id` of `owner` and stops its work. Returns whether
    /// the task exists for that user; cancelling a finished task changes
    /// nothing.
    pub(crate) fn cancel(&self, owner: SteamId, id: &str) -> bool {
        let mut tasks = self.inner.lock();
        self.inner.sweep(&mut tasks);
        let Some(entry) = tasks.by_id.get_mut(id).filter(|entry| entry.owner == owner) else {
            return false;
        };
        if entry.state.is_working() {
            entry.state = State::Cancelled;
            entry.message = "Cancelled by the client".to_owned();
            entry.updated = Instant::now();
            entry.stop.cancel();
        }
        true
    }

    /// Whether `owner` has a task with this id.
    pub(crate) fn exists(&self, owner: SteamId, id: &str) -> bool {
        let mut tasks = self.inner.lock();
        self.inner.sweep(&mut tasks);
        tasks
            .by_id
            .get(id)
            .is_some_and(|entry| entry.owner == owner)
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.inner.lock().by_id.len()
    }
}

/// Runs the work of one task until it ends or is told to stop.
async fn run<Fut>(inner: Weak<Inner>, id: String, stop: CancellationToken, future: Fut)
where
    Fut: Future<Output = CallToolResult>,
{
    let outcome = tokio::select! {
        biased;
        // Dropping `future` here is what stops the work.
        () = stop.cancelled() => return,
        outcome = AssertUnwindSafe(future).catch_unwind() => outcome,
    };
    let Some(inner) = inner.upgrade() else {
        return;
    };
    match outcome.map(|result| embedded_result(&result)) {
        Ok(Some(result)) => inner.settle(&id, State::Completed(result), "Finished"),
        Ok(None) => {
            tracing::error!("a task result could not be encoded");
            inner.settle(&id, State::Failed(internal_error()), "Failed");
        }
        Err(_panic) => {
            tracing::error!("the work of a task panicked");
            inner.settle(&id, State::Failed(internal_error()), "Failed");
        }
    }
}

/// Frees expired tasks on time even when nobody asks for them. One sweeper
/// per registry, alive only while there are tasks.
async fn sweep_until_empty(inner: Weak<Inner>) {
    loop {
        let wake = {
            let Some(inner) = inner.upgrade() else {
                return;
            };
            let mut tasks = inner.lock();
            inner.sweep(&mut tasks);
            let Some(oldest) = tasks.by_id.values().map(|entry| entry.created).min() else {
                tasks.sweeping = false;
                return;
            };
            oldest + inner.limits.ttl
        };
        tokio::time::sleep_until(wake).await;
    }
}

/// A tool result as `tasks/get` embeds it. The embedded object must carry
/// its own `resultType`: clients validate it as a complete result of the
/// original request and reject the task otherwise.
fn embedded_result(result: &CallToolResult) -> Option<JsonObject> {
    let serde_json::Value::Object(mut object) = serde_json::to_value(result).ok()? else {
        return None;
    };
    object.insert("resultType".to_owned(), "complete".into());
    Some(object)
}

fn internal_error() -> JsonObject {
    let mut error = JsonObject::new();
    error.insert("code".to_owned(), (-32603).into());
    error.insert(
        "message".to_owned(),
        "The analysis failed inside the server. Call the tool again.".into(),
    );
    error
}

/// 24 bytes from the operating system as 48 hex digits: 192 random bits,
/// safe in a header (`Mcp-Name` carries the id over HTTP).
fn new_task_id() -> Option<String> {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut random = [0u8; 24];
    getrandom::fill(&mut random).ok()?;
    let mut id = String::with_capacity(random.len() * 2);
    for byte in random {
        id.push(char::from(HEX[usize::from(byte >> 4)]));
        id.push(char::from(HEX[usize::from(byte & 0x0f)]));
    }
    Some(id)
}

fn millis(duration: Duration) -> u64 {
    u64::try_from(duration.as_millis()).unwrap_or(u64::MAX)
}

fn rfc3339(at: UnixSeconds) -> String {
    jiff::Timestamp::from_second(at)
        .unwrap_or(jiff::Timestamp::UNIX_EPOCH)
        .to_string()
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use rmcp::model::ContentBlock;

    use super::*;
    use crate::testing::{self, FixedNow};

    const TTL: Duration = Duration::from_secs(600);

    fn registry(limits: TaskLimits) -> TaskRegistry {
        TaskRegistry::new(limits, Arc::new(FixedNow(testing::now())))
    }

    fn done(text: &str) -> CallToolResult {
        CallToolResult::success(vec![ContentBlock::text(text)])
    }

    /// Work that finishes after `seconds` and counts when it was dropped
    /// before that.
    fn slow(
        seconds: u64,
        dropped: &Arc<AtomicUsize>,
    ) -> impl FnOnce(TaskProgress) -> std::pin::Pin<Box<dyn Future<Output = CallToolResult> + Send>>
    {
        struct CountDrop(Arc<AtomicUsize>, bool);
        impl Drop for CountDrop {
            fn drop(&mut self) {
                if !self.1 {
                    self.0.fetch_add(1, Ordering::SeqCst);
                }
            }
        }
        let dropped = dropped.clone();
        move |progress| {
            Box::pin(async move {
                let mut guard = CountDrop(dropped, false);
                progress.report(1, 2, "Half way");
                tokio::time::sleep(Duration::from_secs(seconds)).await;
                guard.1 = true;
                done("ok")
            })
        }
    }

    async fn settle() {
        for _ in 0..10 {
            tokio::task::yield_now().await;
        }
    }

    #[test]
    fn ids_are_long_random_and_header_safe() {
        let ids: HashSet<String> = (0..500).filter_map(|_| new_task_id()).collect();
        assert_eq!(ids.len(), 500);
        for id in &ids {
            assert_eq!(id.len(), 48, "192 bits as hex");
            assert!(id.bytes().all(|b| b.is_ascii_hexdigit()));
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_task_works_reports_and_completes() {
        let registry = registry(TaskLimits::default());
        let dropped = Arc::new(AtomicUsize::new(0));
        let started = registry
            .start(testing::user(), "analysis", slow(30, &dropped))
            .expect("started");
        assert!(!started.joined);
        assert_eq!(started.task.status, TaskStatus::Working);
        assert_eq!(started.task.ttl_ms, Some(600_000));
        assert_eq!(started.task.poll_interval_ms, Some(2_000));
        assert_eq!(started.task.created_at, "2026-11-29T00:00:00Z");
        let id = started.task.task_id;

        settle().await;
        let working = registry.get(testing::user(), &id).expect("known");
        assert_eq!(working.payload, TaskPayload::Working);
        assert_eq!(
            working.task.status_message.as_deref(),
            Some("Half way (1 of 2)")
        );

        tokio::time::sleep(Duration::from_secs(31)).await;
        let finished = registry.get(testing::user(), &id).expect("known");
        assert_eq!(finished.task.status, TaskStatus::Completed);
        assert_eq!(finished.task.last_updated_at, "2026-11-29T00:00:30Z");
        let TaskPayload::Completed { result } = finished.payload else {
            panic!("a completed task carries its result");
        };
        assert_eq!(result["resultType"], "complete");
        assert_eq!(result["content"][0]["text"], "ok");
        assert_eq!(dropped.load(Ordering::SeqCst), 0);
    }

    #[tokio::test(start_paused = true)]
    async fn tasks_are_invisible_to_other_users() {
        let registry = registry(TaskLimits::default());
        let dropped = Arc::new(AtomicUsize::new(0));
        let id = registry
            .start(testing::user(), "analysis", slow(30, &dropped))
            .expect("started")
            .task
            .task_id;
        assert!(registry.get(testing::other_user(), &id).is_none());
        assert!(!registry.exists(testing::other_user(), &id));
        assert!(!registry.cancel(testing::other_user(), &id));
        settle().await;
        // The stranger's cancel did nothing.
        let mine = registry.get(testing::user(), &id).expect("still mine");
        assert_eq!(mine.task.status, TaskStatus::Working);
        assert_eq!(dropped.load(Ordering::SeqCst), 0);
    }

    #[tokio::test(start_paused = true)]
    async fn cancelling_stops_the_work_and_is_final() {
        let registry = registry(TaskLimits::default());
        let dropped = Arc::new(AtomicUsize::new(0));
        let id = registry
            .start(testing::user(), "analysis", slow(30, &dropped))
            .expect("started")
            .task
            .task_id;
        settle().await;
        assert!(registry.cancel(testing::user(), &id));
        settle().await;
        assert_eq!(dropped.load(Ordering::SeqCst), 1, "the future was dropped");
        tokio::time::sleep(Duration::from_secs(60)).await;
        let cancelled = registry.get(testing::user(), &id).expect("known");
        assert_eq!(cancelled.payload, TaskPayload::Cancelled);
        // Cancelling again, or cancelling a finished task, changes nothing.
        assert!(registry.cancel(testing::user(), &id));
        assert!(!registry.cancel(testing::user(), "0000"));

        let other = registry
            .start(testing::user(), "analysis", |_| async { done("ok") })
            .expect("a cancelled task does not block a new one");
        settle().await;
        assert!(registry.cancel(testing::user(), &other.task.task_id));
        let finished = registry
            .get(testing::user(), &other.task.task_id)
            .expect("known");
        assert_eq!(finished.task.status, TaskStatus::Completed);
    }

    #[tokio::test(start_paused = true)]
    async fn the_same_work_joins_and_other_work_is_limited() {
        let limits = TaskLimits {
            per_user: 2,
            total: 3,
            ..TaskLimits::default()
        };
        let registry = registry(limits);
        let dropped = Arc::new(AtomicUsize::new(0));
        let first = registry
            .start(testing::user(), "a", slow(30, &dropped))
            .expect("first");
        let again = registry
            .start(testing::user(), "a", |_| async {
                panic!("joined work is never started")
            })
            .expect("joined");
        assert!(again.joined);
        assert_eq!(again.task.task_id, first.task.task_id);

        registry
            .start(testing::user(), "b", slow(30, &dropped))
            .expect("second kind of work");
        assert_eq!(
            registry
                .start(testing::user(), "c", slow(30, &dropped))
                .expect_err("third"),
            Refused::UserLimit(2)
        );
        // Another user is not affected by that, only by the server total.
        registry
            .start(testing::other_user(), "a", slow(30, &dropped))
            .expect("other user");
        assert_eq!(
            registry
                .start(testing::other_user(), "b", slow(30, &dropped))
                .expect_err("server total"),
            Refused::ServerBusy
        );

        // Finished work frees its slot.
        tokio::time::sleep(Duration::from_secs(31)).await;
        registry
            .start(testing::user(), "c", slow(30, &dropped))
            .expect("room again");
    }

    #[tokio::test(start_paused = true)]
    async fn tasks_expire_and_their_results_are_freed() {
        let registry = registry(TaskLimits::default());
        let dropped = Arc::new(AtomicUsize::new(0));
        let quick = registry
            .start(testing::user(), "quick", slow(1, &dropped))
            .expect("started")
            .task
            .task_id;
        let endless = registry
            .start(testing::user(), "endless", slow(100_000, &dropped))
            .expect("started")
            .task
            .task_id;

        tokio::time::sleep(TTL - Duration::from_secs(1)).await;
        assert!(registry.get(testing::user(), &quick).is_some());
        assert!(registry.get(testing::user(), &endless).is_some());

        // Nobody asks: the sweeper alone frees both and stops the work.
        tokio::time::sleep(Duration::from_secs(2)).await;
        settle().await;
        assert_eq!(registry.len(), 0);
        assert_eq!(dropped.load(Ordering::SeqCst), 1, "endless work stopped");
        assert!(registry.get(testing::user(), &quick).is_none());
        assert!(!registry.cancel(testing::user(), &endless));

        // The sweeper restarts with the next task.
        registry
            .start(testing::user(), "quick", slow(1, &dropped))
            .expect("started");
        tokio::time::sleep(TTL + Duration::from_secs(1)).await;
        settle().await;
        assert_eq!(registry.len(), 0);
    }

    #[tokio::test(start_paused = true)]
    async fn only_the_newest_finished_tasks_are_kept() {
        let limits = TaskLimits {
            retained_per_user: 2,
            ..TaskLimits::default()
        };
        let registry = registry(limits);
        let mut ids = Vec::new();
        for _ in 0..4 {
            let started = registry
                .start(testing::user(), "analysis", |_| async { done("ok") })
                .expect("started");
            ids.push(started.task.task_id);
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
        assert_eq!(registry.len(), 2);
        assert!(registry.get(testing::user(), &ids[0]).is_none());
        assert!(registry.get(testing::user(), &ids[3]).is_some());
    }

    #[tokio::test(start_paused = true)]
    async fn a_panic_fails_the_task_and_nothing_else() {
        let registry = registry(TaskLimits::default());
        let id = registry
            .start(testing::user(), "analysis", |_| async {
                panic!("boom: /secret/path")
            })
            .expect("started")
            .task
            .task_id;
        settle().await;
        let failed = registry.get(testing::user(), &id).expect("known");
        let TaskPayload::Failed { error } = failed.payload else {
            panic!("a panic fails the task");
        };
        assert_eq!(error["code"], -32603);
        assert!(!error["message"].to_string().contains("secret"));
        registry
            .start(testing::user(), "analysis", |_| async { done("ok") })
            .expect("the registry still works");
    }
}
