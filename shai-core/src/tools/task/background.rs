// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: OVH SAS

//! Subagents that run in the background, and the limit on how many
//! subagents of one session run at the same time.
//!
//! `task` with `background: true` starts the subagent here and returns its
//! id at once. `task_wait` collects results, `task_cancel` stops tasks.
//! Every background task belongs to the turn that started it: when that turn
//! ends or is stopped, and when the session goes away, the tasks still
//! running are cancelled. Nothing outlives its session.

use crate::tools::types::ToolResult;
use std::collections::BTreeMap;
use std::future::Future;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;

/// Subagents a session runs at the same time unless configured otherwise.
pub const DEFAULT_MAX_RUNNING: usize = 4;

/// Highest accepted value for the limit.
pub const MAX_MAX_RUNNING: usize = 16;

/// How long `task_wait` waits when no timeout is given, in seconds.
pub const DEFAULT_WAIT_SECS: u64 = 600;

/// Longest accepted `task_wait` timeout, in seconds.
pub const MAX_WAIT_SECS: u64 = 3600;

/// Prefix of background task ids (`bg-1`, `bg-2`, ...).
const ID_PREFIX: &str = "bg-";

/// A background task, as listed to the model and the user.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaskInfo {
    pub id: String,
    pub agent: String,
    pub model: String,
}

/// How a background subagent ended. Kept apart from its result text, so
/// that cutting the text to a small output limit cannot change it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EndStatus {
    Finished,
    Failed,
    Cancelled,
}

/// The result of a background subagent and how it ended.
#[derive(Debug, Clone, PartialEq)]
pub struct Ended {
    pub result: ToolResult,
    pub status: EndStatus,
}

/// A plain result: finished when it is a success, failed otherwise.
impl From<ToolResult> for Ended {
    fn from(result: ToolResult) -> Self {
        let status = match &result {
            ToolResult::Success { .. } => EndStatus::Finished,
            _ => EndStatus::Failed,
        };
        Self { result, status }
    }
}

struct Entry {
    info: TaskInfo,
    cancel: CancellationToken,
    /// Set once the subagent has ended; taken by `task_wait`.
    outcome: Option<Ended>,
}

#[derive(Default)]
struct State {
    next: u64,
    tasks: BTreeMap<u64, Entry>,
}

/// The subagents of one session: the running count and the background
/// tasks.
pub struct Subagents {
    max_running: AtomicUsize,
    running: AtomicUsize,
    state: Mutex<State>,
    changed: Notify,
    /// Held from storing a finished result until its `on_end` has returned,
    /// and by `cancel_all` while it empties the registry: a turn cleanup
    /// either runs before the result is stored, and the end notice then
    /// finds it not kept, or waits until the notice is out, so a notice
    /// never offers a report that cleanup has already discarded. `on_end`
    /// runs under this lock, never under the registry lock.
    notices: Mutex<()>,
    /// Test only: when set, a new turn (new input, a trace, regenerate)
    /// stops between cancelling the tool step's token and sweeping the
    /// background subagents, so a test can try a launch of that step there.
    #[cfg(test)]
    pub(crate) pause_before_sweep: Mutex<Option<Arc<SweepPause>>>,
}

/// Test only: see the pause_before_sweep field of Subagents.
#[cfg(test)]
#[derive(Default)]
pub(crate) struct SweepPause {
    /// Notified when the new turn reaches the pause.
    pub(crate) reached: Notify,
    /// Notified by the test to let the new turn go on.
    pub(crate) resume: Notify,
}

#[cfg(test)]
impl Subagents {
    /// Wait at the test pause, if one is set.
    pub(crate) async fn wait_at_sweep_pause(&self) {
        let pause = self
            .pause_before_sweep
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone();
        if let Some(pause) = pause {
            pause.reached.notify_one();
            pause.resume.notified().await;
        }
    }
}

impl Default for Subagents {
    fn default() -> Self {
        Self::new(DEFAULT_MAX_RUNNING)
    }
}

impl std::fmt::Debug for Subagents {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Subagents")
            .field("max_running", &self.max_running())
            .field("running", &self.running())
            .finish_non_exhaustive()
    }
}

/// A place in the running count, given back when dropped.
pub(crate) struct Slot {
    owner: Weak<Subagents>,
}

impl Drop for Slot {
    fn drop(&mut self) {
        if let Some(owner) = self.owner.upgrade() {
            owner.running.fetch_sub(1, Ordering::SeqCst);
        }
    }
}

/// Why a subagent could not be started.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AtCapacity {
    pub max_running: usize,
}

impl std::fmt::Display for AtCapacity {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "subagent limit reached: {} subagents are already running in this session (the limit is {}). \
             Wait for one with task_wait, cancel one with task_cancel, or do this part yourself",
            self.max_running, self.max_running
        )
    }
}

/// What became of one id given to [`Subagents::wait`].
#[derive(Debug, Clone, PartialEq)]
pub enum Waited {
    /// It ended; this is its result, as a blocking `task` call would return,
    /// and how it ended.
    Finished(TaskInfo, Ended),
    /// Still running when the wait returned.
    Running(TaskInfo),
    /// No such task: never started, already collected, or cancelled.
    Unknown(String),
}

/// What became of one id given to [`Subagents::cancel`].
#[derive(Debug, Clone, PartialEq)]
pub enum Cancelled {
    /// It was running and has been told to stop.
    Stopped(TaskInfo),
    /// It had already ended; its result is still there for `task_wait`.
    AlreadyFinished(TaskInfo),
    Unknown(String),
}

/// How [`Subagents::wait`] ended.
#[derive(Debug, Clone, PartialEq)]
pub enum WaitEnd {
    /// Everything asked for (or, in any-mode, at least one) has ended.
    Done(Vec<Waited>),
    /// The timeout passed first; what had ended is in the list.
    TimedOut(Vec<Waited>),
    /// The wait itself was cancelled. Nothing was collected.
    Cancelled,
}

impl Subagents {
    pub fn new(max_running: usize) -> Self {
        Self {
            max_running: AtomicUsize::new(clamp_max(max_running)),
            running: AtomicUsize::new(0),
            state: Mutex::new(State::default()),
            changed: Notify::new(),
            notices: Mutex::new(()),
            #[cfg(test)]
            pause_before_sweep: Mutex::new(None),
        }
    }

    pub fn max_running(&self) -> usize {
        self.max_running.load(Ordering::SeqCst)
    }

    /// Change the limit (1 to [`MAX_MAX_RUNNING`]). Subagents already
    /// running are not affected.
    pub fn set_max_running(&self, max_running: usize) {
        self.max_running
            .store(clamp_max(max_running), Ordering::SeqCst);
    }

    /// Subagents running now, blocking and background.
    pub fn running(&self) -> usize {
        self.running.load(Ordering::SeqCst)
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// Take a place in the running count, or refuse when the limit is
    /// reached. Over the limit a spawn is refused, never queued.
    pub(crate) fn try_acquire(self: &Arc<Self>) -> Result<Slot, AtCapacity> {
        let max_running = self.max_running();
        let mut current = self.running.load(Ordering::SeqCst);
        loop {
            if current >= max_running {
                return Err(AtCapacity { max_running });
            }
            match self.running.compare_exchange(
                current,
                current + 1,
                Ordering::SeqCst,
                Ordering::SeqCst,
            ) {
                Ok(_) => {
                    return Ok(Slot {
                        owner: Arc::downgrade(self),
                    })
                }
                Err(actual) => current = actual,
            }
        }
    }

    /// Start `run` in the background under a new id. `run` gets the
    /// token that cancels it and must end soon after the token fires; that
    /// token is a child of `parent` (the call that started it), so stopping
    /// the call's turn stops the task even if it is registered after the
    /// turn's stop swept the others. Refused (`None`) when `parent` has
    /// been cancelled already. `slot` is held until it ends. `on_start` is
    /// called once the id exists and before the task can run, so that what
    /// it announces comes before anything the task does. `on_end` is called
    /// with the result once it has ended, and whether the result was kept
    /// for `task_wait` when the notice goes out: it is not when a cancel or
    /// the turn cleanup removed the task first. The notice goes out before
    /// turn cleanup can remove a kept result.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn spawn<F, Fut>(
        self: &Arc<Self>,
        agent: &str,
        model: &str,
        slot: Slot,
        parent: &CancellationToken,
        on_start: impl FnOnce(&TaskInfo),
        run: F,
        on_end: impl FnOnce(&TaskInfo, &Ended, bool) + Send + 'static,
    ) -> Option<TaskInfo>
    where
        F: FnOnce(CancellationToken) -> Fut,
        Fut: Future + Send + 'static,
        Fut::Output: Into<Ended>,
    {
        let cancel = parent.child_token();
        let (key, info) = {
            let mut state = self.lock();
            // Checked under the lock the stop sweep takes, after the token
            // is linked: either the sweep or the parent's cancel reaches it.
            if parent.is_cancelled() {
                return None;
            }
            state.next += 1;
            let key = state.next;
            let info = TaskInfo {
                id: format!("{ID_PREFIX}{key}"),
                agent: agent.to_string(),
                model: model.to_string(),
            };
            state.tasks.insert(
                key,
                Entry {
                    info: info.clone(),
                    cancel: cancel.clone(),
                    outcome: None,
                },
            );
            (key, info)
        };
        on_start(&info);
        // The task does not keep the session alive: when the session goes,
        // `Drop` below cancels it and its result has nowhere to go.
        let owner = Arc::downgrade(self);
        let notices_owner = Arc::downgrade(self);
        let future = run(cancel);
        let ended = info.clone();
        tokio::spawn(async move {
            let result: Ended = future.await.into();
            drop(slot);
            // Stored first: a cancel from now on finds it ended and leaves
            // it for `task_wait` instead of dropping it. A cancel that came
            // before has removed the task: the cancel won, and the result is
            // not kept (nor offered).
            //
            // Held through the end notice, so turn cleanup (`cancel_all`)
            // cannot discard a kept result between storing it and the
            // notice that offers it: cleanup that gets here first has
            // removed the task, and the result is not kept; cleanup that
            // comes later waits until the notice is out.
            let notices = notices_owner.upgrade();
            let _ordered = notices
                .as_ref()
                .map(|owner| owner.notices.lock().unwrap_or_else(|p| p.into_inner()));
            let retained = owner
                .upgrade()
                .is_some_and(|owner| owner.finish(key, result.clone()));
            on_end(&ended, &result, retained);
        });
        Some(info)
    }

    /// Store the result of task `key`. False when the task is gone
    /// (cancelled), and the result was dropped.
    fn finish(&self, key: u64, result: Ended) -> bool {
        let stored = {
            let mut state = self.lock();
            match state.tasks.get_mut(&key) {
                Some(entry) => {
                    entry.outcome = Some(result);
                    true
                }
                None => false,
            }
        };
        self.changed.notify_waiters();
        stored
    }

    /// Whether the task `id` has been told to stop; `None` if unknown.
    #[cfg(test)]
    pub(crate) fn stop_requested(&self, id: &str) -> Option<bool> {
        let key = parse_id(id)?;
        self.lock()
            .tasks
            .get(&key)
            .map(|entry| entry.cancel.is_cancelled())
    }

    /// Wait for the tasks named by `ids`: for all of them, or with `any`
    /// for the first one, at most `timeout`. Every task that has ended by
    /// then is collected (removed); the others keep running.
    pub async fn wait(
        &self,
        ids: &[String],
        any: bool,
        timeout: Duration,
        cancel: &CancellationToken,
    ) -> WaitEnd {
        self.wait_with(ids, any, timeout, cancel, |items, timed_out, _| {
            if timed_out {
                WaitEnd::TimedOut(items)
            } else {
                WaitEnd::Done(items)
            }
        })
        .await
        .unwrap_or(WaitEnd::Cancelled)
    }

    /// [`Subagents::wait`], with what is collected handed to `take` (with
    /// whether the wait timed out) while the registry is still locked.
    /// `take` may put a collected result back, uncollected, under its own
    /// id, through the function it is given (a `task_wait` result with no
    /// room for it): as all of this happens in one locked step, another
    /// wait never finds such a result missing. `None` when the wait was
    /// cancelled; nothing is collected then.
    pub(crate) async fn wait_with<T>(
        &self,
        ids: &[String],
        any: bool,
        timeout: Duration,
        cancel: &CancellationToken,
        take: impl FnOnce(Vec<Waited>, bool, &mut dyn FnMut(TaskInfo, Ended)) -> T,
    ) -> Option<T> {
        let ids = &dedup_ids(ids);
        let deadline = tokio::time::Instant::now() + timeout;
        let mut take = Some(take);
        // Collect, and let `take` look at it and put back what it does not
        // keep, without unlocking in between.
        let mut collect_with = |state: &mut State, timed_out: bool| {
            let items = collect(state, ids);
            let mut put_back = |info: TaskInfo, result: Ended| {
                if let Some(key) = parse_id(&info.id) {
                    state.tasks.insert(
                        key,
                        Entry {
                            info,
                            cancel: CancellationToken::new(),
                            outcome: Some(result),
                        },
                    );
                }
            };
            (take.take().expect("taken once"))(items, timed_out, &mut put_back)
        };
        loop {
            // Register before looking, so that a task that ends in between
            // still wakes this wait.
            let notified = self.changed.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();

            // Whether it is done, and the collection, in one locked step:
            // two waits on the same task cannot both see it ready and then
            // have one of them find it gone.
            {
                let mut state = self.lock();
                // A cancelled wait collects nothing, not even what is ready.
                if cancel.is_cancelled() {
                    return None;
                }
                let mut known = 0;
                let mut ended = 0;
                for id in ids {
                    if let Some(entry) = parse_id(id).and_then(|key| state.tasks.get(&key)) {
                        known += 1;
                        if entry.outcome.is_some() {
                            ended += 1;
                        }
                    }
                }
                if known == 0 || (any && ended > 0) || (!any && ended == known) {
                    return Some(collect_with(&mut state, false));
                }
            }
            tokio::select! {
                biased;
                _ = cancel.cancelled() => return None,
                _ = &mut notified => {}
                _ = tokio::time::sleep_until(deadline) => {
                    let mut state = self.lock();
                    if cancel.is_cancelled() {
                        return None;
                    }
                    return Some(collect_with(&mut state, true));
                }
            }
        }
    }

    /// Stop the running tasks named by `ids`. A stopped task is removed at
    /// once; its subagent ends soon after.
    pub fn cancel(&self, ids: &[String]) -> Vec<Cancelled> {
        let ids = dedup_ids(ids);
        let mut state = self.lock();
        let mut stopped_any = false;
        let outcome = ids
            .iter()
            .map(|id| {
                let Some(key) = parse_id(id) else {
                    return Cancelled::Unknown(id.clone());
                };
                match state.tasks.get(&key) {
                    None => Cancelled::Unknown(id.clone()),
                    Some(entry) if entry.outcome.is_some() => {
                        Cancelled::AlreadyFinished(entry.info.clone())
                    }
                    Some(_) => {
                        let entry = state.tasks.remove(&key).expect("present");
                        entry.cancel.cancel();
                        stopped_any = true;
                        Cancelled::Stopped(entry.info)
                    }
                }
            })
            .collect();
        drop(state);
        // A wait on a removed id must see at once that it is gone.
        if stopped_any {
            self.changed.notify_waiters();
        }
        outcome
    }

    /// Cancel every task still running and forget every result not
    /// collected. Returns the tasks that were still running.
    pub fn cancel_all(&self) -> Vec<TaskInfo> {
        // Ordered with storing a result and its end notice (see `notices`).
        let _ordered = self.notices.lock().unwrap_or_else(|p| p.into_inner());
        let tasks = {
            let mut state = self.lock();
            std::mem::take(&mut state.tasks)
        };
        let mut stopped = Vec::new();
        for entry in tasks.into_values() {
            entry.cancel.cancel();
            if entry.outcome.is_none() {
                stopped.push(entry.info);
            }
        }
        if !stopped.is_empty() {
            self.changed.notify_waiters();
        }
        stopped
    }

    /// Background tasks not yet collected.
    pub fn pending(&self) -> Vec<TaskInfo> {
        self.lock()
            .tasks
            .values()
            .map(|entry| entry.info.clone())
            .collect()
    }
}

impl Drop for Subagents {
    fn drop(&mut self) {
        let state = self.state.get_mut().unwrap_or_else(|p| p.into_inner());
        for entry in state.tasks.values() {
            entry.cancel.cancel();
        }
    }
}

fn clamp_max(max_running: usize) -> usize {
    max_running.clamp(1, MAX_MAX_RUNNING)
}

/// `ids` without repeats, in their first order: the same task named twice
/// is reported once (ids that do not parse are compared as written).
fn dedup_ids(ids: &[String]) -> Vec<String> {
    let mut seen_keys = std::collections::HashSet::new();
    let mut seen_text = std::collections::HashSet::new();
    ids.iter()
        .filter(|id| match parse_id(id) {
            Some(key) => seen_keys.insert(key),
            None => seen_text.insert(id.as_str()),
        })
        .cloned()
        .collect()
}

/// The state of each id (without repeats); ended ones are removed.
fn collect(state: &mut State, ids: &[String]) -> Vec<Waited> {
    ids.iter()
        .map(|id| {
            let Some(key) = parse_id(id) else {
                return Waited::Unknown(id.clone());
            };
            match state.tasks.get(&key) {
                None => Waited::Unknown(id.clone()),
                Some(entry) if entry.outcome.is_none() => Waited::Running(entry.info.clone()),
                Some(_) => {
                    let entry = state.tasks.remove(&key).expect("present");
                    Waited::Finished(entry.info, entry.outcome.expect("ended"))
                }
            }
        })
        .collect()
}

/// `bg-<n>` to `n`, for an id exactly as this registry writes it: no
/// spaces, sign or leading zeros (`bg-01` is not `bg-1`).
fn parse_id(id: &str) -> Option<u64> {
    let key: u64 = id.strip_prefix(ID_PREFIX)?.parse().ok()?;
    (format!("{ID_PREFIX}{key}") == id).then_some(key)
}

/// The `task_wait` timeout for a requested number of seconds.
pub fn wait_timeout(requested: Option<u64>) -> Duration {
    Duration::from_secs(requested.unwrap_or(DEFAULT_WAIT_SECS).min(MAX_WAIT_SECS))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ok(text: &str) -> ToolResult {
        ToolResult::success(text.to_string())
    }

    #[tokio::test]
    async fn the_limit_refuses_over_capacity_and_frees_on_drop() {
        let subagents = Arc::new(Subagents::new(2));
        let a = subagents.try_acquire().unwrap();
        let _b = subagents.try_acquire().unwrap();
        assert_eq!(
            subagents.try_acquire().err(),
            Some(AtCapacity { max_running: 2 })
        );
        drop(a);
        assert!(subagents.try_acquire().is_ok());
    }

    #[test]
    fn the_limit_is_clamped() {
        assert_eq!(Subagents::new(0).max_running(), 1);
        assert_eq!(Subagents::new(1000).max_running(), MAX_MAX_RUNNING);
        assert_eq!(Subagents::default().max_running(), DEFAULT_MAX_RUNNING);
    }

    #[test]
    fn wait_timeout_defaults_and_caps() {
        assert_eq!(wait_timeout(None), Duration::from_secs(DEFAULT_WAIT_SECS));
        assert_eq!(wait_timeout(Some(5)), Duration::from_secs(5));
        assert_eq!(
            wait_timeout(Some(1_000_000)),
            Duration::from_secs(MAX_WAIT_SECS)
        );
    }

    fn spawn_after(subagents: &Arc<Subagents>, millis: u64, text: &'static str) -> TaskInfo {
        let slot = subagents.try_acquire().unwrap();
        subagents
            .spawn(
                "a",
                "m",
                slot,
                &CancellationToken::new(),
                |_| {},
                move |cancel| async move {
                    tokio::select! {
                        _ = tokio::time::sleep(Duration::from_millis(millis)) => ok(text),
                        _ = cancel.cancelled() => ToolResult::error("cancelled".to_string()),
                    }
                },
                |_, _, _| {},
            )
            .unwrap()
    }

    #[tokio::test]
    async fn wait_all_any_and_timeout() {
        let subagents = Arc::new(Subagents::new(4));
        let fast = spawn_after(&subagents, 10, "fast");
        // The slow one ends only when released, so a slow executor cannot
        // let it finish before the timeout checks below.
        let (release, released) = tokio::sync::oneshot::channel::<()>();
        let slow = subagents
            .spawn(
                "a",
                "m",
                subagents.try_acquire().unwrap(),
                &CancellationToken::new(),
                |_| {},
                move |_| async move {
                    let _ = released.await;
                    ok("slow")
                },
                |_, _, _| {},
            )
            .unwrap();
        assert_eq!(fast.id, "bg-1");
        let ids = vec![fast.id.clone(), slow.id.clone()];
        let never = CancellationToken::new();

        // Any-mode returns with the fast one and leaves the slow one running.
        let WaitEnd::Done(first) = subagents
            .wait(&ids, true, Duration::from_secs(5), &never)
            .await
        else {
            panic!("any-mode did not finish");
        };
        assert_eq!(first[0], Waited::Finished(fast.clone(), ok("fast").into()));
        assert_eq!(first[1], Waited::Running(slow.clone()));

        // A short timeout returns the slow one as still running.
        let WaitEnd::TimedOut(late) = subagents
            .wait(&ids, false, Duration::from_millis(20), &never)
            .await
        else {
            panic!("expected a timeout");
        };
        assert_eq!(late[0], Waited::Unknown(fast.id.clone()));
        assert_eq!(late[1], Waited::Running(slow.clone()));

        // Wait-all gets it once released; the running count is back to zero.
        release.send(()).unwrap();
        let WaitEnd::Done(all) = subagents
            .wait(
                std::slice::from_ref(&slow.id),
                false,
                Duration::from_secs(5),
                &never,
            )
            .await
        else {
            panic!("wait-all did not finish");
        };
        assert_eq!(all[0], Waited::Finished(slow, ok("slow").into()));
        assert_eq!(subagents.running(), 0);
        assert!(subagents.pending().is_empty());
    }

    #[tokio::test]
    async fn cancel_and_cancel_all_stop_running_tasks() {
        let subagents = Arc::new(Subagents::new(4));
        let a = spawn_after(&subagents, 60_000, "a");
        let b = spawn_after(&subagents, 60_000, "b");
        // `c` ends at once; its end callback runs once its result is
        // stored, so the cancel below finds it ended, however slow the
        // executor.
        let (stored, is_stored) = tokio::sync::oneshot::channel::<()>();
        let c = subagents
            .spawn(
                "a",
                "m",
                subagents.try_acquire().unwrap(),
                &CancellationToken::new(),
                |_| {},
                |_| async { ok("c") },
                move |_, _, _| {
                    let _ = stored.send(());
                },
            )
            .unwrap();
        is_stored.await.unwrap();
        let out = subagents.cancel(&[a.id.clone(), c.id.clone(), "bg-99".into(), "x".into()]);
        assert_eq!(out[0], Cancelled::Stopped(a.clone()));
        assert_eq!(out[1], Cancelled::AlreadyFinished(c.clone()));
        assert_eq!(out[2], Cancelled::Unknown("bg-99".into()));
        assert_eq!(out[3], Cancelled::Unknown("x".into()));
        assert_eq!(subagents.cancel_all(), vec![b]);
        assert!(subagents.pending().is_empty());
        for _ in 0..100 {
            if subagents.running() == 0 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(subagents.running(), 0, "cancelled tasks must end");
    }

    #[tokio::test]
    async fn dropping_the_session_cancels_its_tasks() {
        let subagents = Arc::new(Subagents::new(4));
        let ended = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let flag = ended.clone();
        let slot = subagents.try_acquire().unwrap();
        subagents.spawn(
            "a",
            "m",
            slot,
            &CancellationToken::new(),
            |_| {},
            |cancel| async move {
                cancel.cancelled().await;
                ToolResult::error("cancelled".to_string())
            },
            move |_, _, _| flag.store(true, Ordering::SeqCst),
        );
        drop(subagents);
        for _ in 0..100 {
            if ended.load(Ordering::SeqCst) {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("the task kept running after its session was dropped");
    }

    #[tokio::test]
    async fn a_cancelled_wait_collects_nothing() {
        let subagents = Arc::new(Subagents::new(4));
        let a = spawn_after(&subagents, 60_000, "a");
        let cancel = CancellationToken::new();
        cancel.cancel();
        assert_eq!(
            subagents
                .wait(
                    std::slice::from_ref(&a.id),
                    false,
                    Duration::from_secs(5),
                    &cancel
                )
                .await,
            WaitEnd::Cancelled
        );
        assert_eq!(subagents.pending(), vec![a]);
        subagents.cancel_all();
    }

    #[tokio::test]
    async fn a_cancelled_wait_leaves_a_finished_task_collectable() {
        let subagents = Arc::new(Subagents::new(4));
        let a = spawn_after(&subagents, 1, "a");
        while subagents.running() > 0 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        let cancel = CancellationToken::new();
        cancel.cancel();
        let ids = std::slice::from_ref(&a.id);
        assert_eq!(
            subagents
                .wait(ids, false, Duration::from_secs(5), &cancel)
                .await,
            WaitEnd::Cancelled
        );
        // Still there for the next wait.
        let never = CancellationToken::new();
        assert_eq!(
            subagents
                .wait(ids, false, Duration::from_secs(5), &never)
                .await,
            WaitEnd::Done(vec![Waited::Finished(a, ok("a").into())])
        );
    }

    #[tokio::test]
    async fn a_cancel_wakes_a_waiting_wait() {
        let subagents = Arc::new(Subagents::new(4));
        let slot = subagents.try_acquire().unwrap();
        // A task that takes a while to stop once told to.
        let a = subagents
            .spawn(
                "a",
                "m",
                slot,
                &CancellationToken::new(),
                |_| {},
                |cancel| async move {
                    cancel.cancelled().await;
                    tokio::time::sleep(Duration::from_secs(5)).await;
                    ToolResult::error("cancelled".to_string())
                },
                |_, _, _| {},
            )
            .unwrap();
        let waiter = {
            let subagents = subagents.clone();
            let id = a.id.clone();
            tokio::spawn(async move {
                subagents
                    .wait(
                        &[id],
                        false,
                        Duration::from_secs(30),
                        &CancellationToken::new(),
                    )
                    .await
            })
        };
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(
            subagents.cancel(std::slice::from_ref(&a.id)),
            vec![Cancelled::Stopped(a.clone())]
        );
        let end = tokio::time::timeout(Duration::from_secs(1), waiter)
            .await
            .expect("the wait was not woken by the cancel")
            .unwrap();
        assert_eq!(end, WaitEnd::Done(vec![Waited::Unknown(a.id)]));
        subagents.cancel_all();
    }

    #[tokio::test]
    async fn a_cancel_during_the_end_keeps_the_result() {
        let subagents = Arc::new(Subagents::new(4));
        let slot = subagents.try_acquire().unwrap();
        let seen = Arc::new(Mutex::new(Vec::new()));
        let (sub, log) = (subagents.clone(), seen.clone());
        // The cancel lands while the end callback runs, after the subagent
        // returned: the report must survive it.
        let a = subagents
            .spawn(
                "a",
                "m",
                slot,
                &CancellationToken::new(),
                |_| {},
                |_| async { ok("report") },
                move |info, _, _| {
                    log.lock()
                        .unwrap()
                        .extend(sub.cancel(std::slice::from_ref(&info.id)));
                },
            )
            .unwrap();
        let never = CancellationToken::new();
        let end = subagents
            .wait(
                std::slice::from_ref(&a.id),
                false,
                Duration::from_secs(5),
                &never,
            )
            .await;
        for _ in 0..200 {
            if !seen.lock().unwrap().is_empty() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert_eq!(
            *seen.lock().unwrap(),
            vec![Cancelled::AlreadyFinished(a.clone())]
        );
        assert_eq!(
            end,
            WaitEnd::Done(vec![Waited::Finished(a, ok("report").into())])
        );
    }

    #[tokio::test]
    async fn repeated_ids_are_reported_once() {
        let subagents = Arc::new(Subagents::new(4));
        let a = spawn_after(&subagents, 1, "a");
        let never = CancellationToken::new();
        let ids = vec![
            a.id.clone(),
            a.id.clone(),
            " bg-1".to_string(),
            "x".into(),
            "x".into(),
        ];
        assert_eq!(
            subagents
                .wait(&ids, false, Duration::from_secs(5), &never)
                .await,
            WaitEnd::Done(vec![
                Waited::Finished(a.clone(), ok("a").into()),
                // Not this registry's spelling of `bg-1`: not `bg-1`.
                Waited::Unknown(" bg-1".into()),
                Waited::Unknown("x".into())
            ])
        );
        let b = spawn_after(&subagents, 60_000, "b");
        assert_eq!(
            subagents.cancel(&[b.id.clone(), b.id.clone()]),
            vec![Cancelled::Stopped(b)]
        );
    }

    #[tokio::test]
    async fn the_start_is_announced_before_the_task_can_run() {
        let subagents = Arc::new(Subagents::new(4));
        let order = Arc::new(Mutex::new(Vec::new()));
        let (start, run, end) = (order.clone(), order.clone(), order.clone());
        let slot = subagents.try_acquire().unwrap();
        let a = subagents
            .spawn(
                "a",
                "m",
                slot,
                &CancellationToken::new(),
                move |info| start.lock().unwrap().push(format!("start {}", info.id)),
                move |_| {
                    run.lock().unwrap().push("run".to_string());
                    async { ok("a") }
                },
                move |_, _, _| end.lock().unwrap().push("end".to_string()),
            )
            .unwrap();
        let never = CancellationToken::new();
        subagents
            .wait(
                std::slice::from_ref(&a.id),
                false,
                Duration::from_secs(5),
                &never,
            )
            .await;
        for _ in 0..200 {
            if order.lock().unwrap().len() >= 3 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert_eq!(*order.lock().unwrap(), vec!["start bg-1", "run", "end"]);
    }

    #[tokio::test]
    async fn a_task_belongs_to_the_call_that_started_it() {
        let subagents = Arc::new(Subagents::new(4));
        // Started after the call was stopped: refused, slot given back.
        let stopped = CancellationToken::new();
        stopped.cancel();
        let slot = subagents.try_acquire().unwrap();
        let started = subagents.spawn(
            "a",
            "m",
            slot,
            &stopped,
            |_| panic!("announced"),
            |_| async { ok("never") },
            |_, _, _| {},
        );
        assert!(started.is_none());
        assert_eq!(subagents.running(), 0);
        assert!(subagents.pending().is_empty());

        // Stopping the call later stops the task too.
        let call = CancellationToken::new();
        let slot = subagents.try_acquire().unwrap();
        let a = subagents
            .spawn(
                "a",
                "m",
                slot,
                &call,
                |_| {},
                |cancel| async move {
                    cancel.cancelled().await;
                    ToolResult::error("cancelled".to_string())
                },
                |_, _, _| {},
            )
            .unwrap();
        call.cancel();
        let never = CancellationToken::new();
        assert_eq!(
            subagents
                .wait(
                    std::slice::from_ref(&a.id),
                    false,
                    Duration::from_secs(5),
                    &never
                )
                .await,
            WaitEnd::Done(vec![Waited::Finished(
                a,
                ToolResult::error("cancelled".to_string()).into()
            )])
        );
    }

    #[tokio::test]
    async fn a_cancel_before_the_result_is_stored_wins_and_nothing_is_offered() {
        let subagents = Arc::new(Subagents::new(4));
        let slot = subagents.try_acquire().unwrap();
        let kept = Arc::new(Mutex::new(None));
        let (sub, flag) = (subagents.clone(), kept.clone());
        // The subagent has its result, and a cancel removes the task before
        // it is stored (the window between the subagent returning and the
        // result being stored).
        let a = subagents
            .spawn(
                "a",
                "m",
                slot,
                &CancellationToken::new(),
                |_| {},
                move |_| async move {
                    tokio::task::yield_now().await;
                    sub.cancel(&["bg-1".to_string()]);
                    ok("late")
                },
                move |_, _, retained| *flag.lock().unwrap() = Some(retained),
            )
            .unwrap();
        for _ in 0..200 {
            if kept.lock().unwrap().is_some() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert_eq!(
            *kept.lock().unwrap(),
            Some(false),
            "the end must not offer it"
        );
        assert_eq!(
            subagents
                .wait(
                    std::slice::from_ref(&a.id),
                    false,
                    Duration::from_secs(1),
                    &CancellationToken::new()
                )
                .await,
            WaitEnd::Done(vec![Waited::Unknown(a.id.clone())])
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_report_put_back_is_never_missing_for_another_wait() {
        // Wait A collects two reports and puts the second back (no room for
        // it). Wait B, on the second, runs while A is deciding: it must find
        // the report there (and take it), never "unknown".
        let subagents = Arc::new(Subagents::new(4));
        let a = spawn_after(&subagents, 1, "a");
        let b = spawn_after(&subagents, 1, "b");
        for _ in 0..200 {
            if subagents.running() == 0 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        let never = CancellationToken::new();
        let (deciding, decided) = std::sync::mpsc::channel::<()>();
        let other = {
            let (sub, id) = (subagents.clone(), b.id.clone());
            tokio::spawn(async move {
                // Starts once A has collected and is deciding.
                tokio::task::spawn_blocking(move || decided.recv())
                    .await
                    .unwrap()
                    .unwrap();
                sub.wait(
                    &[id],
                    false,
                    Duration::from_secs(5),
                    &CancellationToken::new(),
                )
                .await
            })
        };
        let kept = subagents
            .wait_with(
                &[a.id.clone(), b.id.clone()],
                false,
                Duration::from_secs(5),
                &never,
                |items, _, put_back| {
                    deciding.send(()).unwrap();
                    // Give the other wait every chance to look meanwhile.
                    std::thread::sleep(Duration::from_millis(100));
                    let mut kept = Vec::new();
                    for item in items {
                        match item {
                            Waited::Finished(info, ended) if info.id == "bg-2" => {
                                put_back(info, ended)
                            }
                            other => kept.push(other),
                        }
                    }
                    kept
                },
            )
            .await
            .expect("not cancelled");
        assert_eq!(kept, vec![Waited::Finished(a, ok("a").into())]);
        let end = tokio::time::timeout(Duration::from_secs(5), other)
            .await
            .expect("the other wait is stuck")
            .unwrap();
        assert_eq!(
            end,
            WaitEnd::Done(vec![Waited::Finished(b, ok("b").into())])
        );
        assert!(subagents.pending().is_empty());
    }

    #[tokio::test]
    async fn a_report_put_back_stays_collectable_and_goes_with_the_turn() {
        let subagents = Arc::new(Subagents::new(4));
        let a = spawn_after(&subagents, 1, "a");
        let never = CancellationToken::new();
        let put = subagents
            .wait_with(
                std::slice::from_ref(&a.id),
                false,
                Duration::from_secs(5),
                &never,
                |items, _, put_back| {
                    for item in items {
                        if let Waited::Finished(info, ended) = item {
                            put_back(info, ended);
                        }
                    }
                },
            )
            .await;
        assert_eq!(put, Some(()));
        assert_eq!(subagents.pending(), vec![a.clone()]);
        // The end of the turn takes it with the rest.
        subagents.cancel_all();
        assert!(subagents.pending().is_empty());
    }

    #[tokio::test]
    async fn only_canonical_ids_name_a_task() {
        let subagents = Arc::new(Subagents::new(4));
        let a = spawn_after(&subagents, 60_000, "a");
        assert_eq!(a.id, "bg-1");
        let odd: Vec<String> = ["bg-01", " bg-1", "bg-1 ", "bg-+1", "BG-1", "bg-1.0"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        assert_eq!(
            subagents.cancel(&odd),
            odd.iter()
                .map(|id| Cancelled::Unknown(id.clone()))
                .collect::<Vec<_>>()
        );
        assert_eq!(subagents.stop_requested("bg-1"), Some(false));
        let end = subagents
            .wait(
                &odd,
                false,
                Duration::from_millis(10),
                &CancellationToken::new(),
            )
            .await;
        assert_eq!(
            end,
            WaitEnd::Done(odd.iter().map(|id| Waited::Unknown(id.clone())).collect())
        );
        assert_eq!(subagents.running(), 1);
    }

    /// A subagent's output whose conversion into [`Ended`] runs `hook`.
    /// The registry converts the output after the subagent has returned and
    /// before it stores the result, so `hook` runs in exactly that window.
    struct EndedAfter {
        result: ToolResult,
        hook: Box<dyn FnOnce() + Send>,
    }

    impl From<EndedAfter> for Ended {
        fn from(end: EndedAfter) -> Self {
            (end.hook)();
            end.result.into()
        }
    }

    #[tokio::test]
    async fn a_cancel_between_the_return_and_the_store_wins_cleanly() {
        let subagents = Arc::new(Subagents::new(4));
        let slot = subagents.try_acquire().unwrap();
        let ends = Arc::new(Mutex::new(Vec::new()));
        let (log, hooked) = (ends.clone(), subagents.clone());
        let (go, gone) = tokio::sync::oneshot::channel::<()>();
        let a = subagents
            .spawn(
                "a",
                "m",
                slot,
                &CancellationToken::new(),
                |_| {},
                move |_| async move {
                    let _ = gone.await;
                    EndedAfter {
                        result: ok("late"),
                        // The subagent has returned; this runs before the
                        // result is stored.
                        hook: Box::new(move || {
                            let cancelled = hooked.cancel(&["bg-1".to_string()]);
                            assert!(
                                matches!(cancelled.as_slice(), [Cancelled::Stopped(_)]),
                                "{cancelled:?}"
                            );
                        }),
                    }
                },
                move |_, _, retained| log.lock().unwrap().push(retained),
            )
            .unwrap();
        // A wait on the task is pending when the cancel lands.
        let waiter = {
            let (sub, id) = (subagents.clone(), a.id.clone());
            tokio::spawn(async move {
                sub.wait(
                    &[id],
                    false,
                    Duration::from_secs(30),
                    &CancellationToken::new(),
                )
                .await
            })
        };
        for _ in 0..5 {
            tokio::task::yield_now().await;
        }
        assert!(!waiter.is_finished(), "the wait must be pending");
        assert_eq!(subagents.running(), 1);
        go.send(()).unwrap();
        // The wait ends at once (it does not run to its timeout) and finds
        // the task gone.
        let end = tokio::time::timeout(Duration::from_secs(5), waiter)
            .await
            .expect("the wait is stuck")
            .unwrap();
        assert_eq!(end, WaitEnd::Done(vec![Waited::Unknown(a.id.clone())]));
        for _ in 0..200 {
            if !ends.lock().unwrap().is_empty() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        // Ended once, not kept, no slot held, nothing left behind (the late
        // result was not stored under the removed id).
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(*ends.lock().unwrap(), vec![false], "ended exactly once");
        assert_eq!(subagents.running(), 0);
        assert!(subagents.pending().is_empty(), "{:?}", subagents.pending());
        assert_eq!(
            subagents.cancel(std::slice::from_ref(&a.id)),
            vec![Cancelled::Unknown(a.id.clone())]
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn two_waits_never_both_take_the_same_report() {
        // Two any-mode waits on the same pair while one task ends: one of
        // them collects it; the other must not return "done" with it
        // unknown and the other still running.
        for _ in 0..50 {
            let subagents = Arc::new(Subagents::new(4));
            let a = spawn_after(&subagents, 2, "a");
            let b = spawn_after(&subagents, 60_000, "b");
            let ids = vec![a.id.clone(), b.id.clone()];
            let never = CancellationToken::new();
            let timed = |end: WaitEnd, started: tokio::time::Instant| (end, started.elapsed());
            let (first, second) = tokio::join!(
                async {
                    let started = tokio::time::Instant::now();
                    timed(
                        subagents
                            .wait(&ids, true, Duration::from_millis(200), &never)
                            .await,
                        started,
                    )
                },
                async {
                    let started = tokio::time::Instant::now();
                    timed(
                        subagents
                            .wait(&ids, true, Duration::from_millis(200), &never)
                            .await,
                        started,
                    )
                }
            );
            let done = [&first.0, &second.0]
                .iter()
                .filter(|end| matches!(end, WaitEnd::Done(_)))
                .count();
            assert_eq!(done, 1, "{first:?} / {second:?}");
            // The other wait lost the report and is still pending: it keeps
            // waiting for `b` until its timeout, and says what it found.
            let (loser, waited) = if matches!(first.0, WaitEnd::Done(_)) {
                &second
            } else {
                &first
            };
            let WaitEnd::TimedOut(items) = loser else {
                panic!("the losing wait must still be waiting: {first:?} / {second:?}")
            };
            assert!(items.contains(&Waited::Running(b.clone())), "{items:?}");
            assert!(
                *waited >= Duration::from_millis(150),
                "the losing wait returned early: {waited:?}"
            );
            subagents.cancel_all();
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn turn_cleanup_waits_until_the_end_notice_is_out() {
        // The result is stored, and its end notice is held back until the
        // test lets it go. Turn cleanup meanwhile must not discard the
        // report before the notice that offers it is out.
        let subagents = Arc::new(Subagents::new(4));
        let slot = subagents.try_acquire().unwrap();
        let seen = Arc::new(Mutex::new(None));
        let (reached_tx, reached_rx) = std::sync::mpsc::channel::<()>();
        let (resume_tx, resume_rx) = std::sync::mpsc::channel::<()>();
        let resume_rx = Mutex::new(resume_rx);
        let log = seen.clone();
        subagents
            .spawn(
                "a",
                "m",
                slot,
                &CancellationToken::new(),
                |_| {},
                |_| async move { ok("done") },
                move |_, _, retained| {
                    *log.lock().unwrap() = Some(retained);
                    reached_tx.send(()).unwrap();
                    let _ = resume_rx.lock().unwrap().recv();
                },
            )
            .unwrap();
        tokio::task::spawn_blocking(move || reached_rx.recv_timeout(Duration::from_secs(10)))
            .await
            .unwrap()
            .expect("the end notice was not reached");
        let cleanup = {
            let subagents = subagents.clone();
            tokio::task::spawn_blocking(move || subagents.cancel_all())
        };
        // Cleanup cannot get past the notice: the report is still there.
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert!(
            !cleanup.is_finished(),
            "turn cleanup ran while the end notice was held back"
        );
        assert_eq!(subagents.pending().len(), 1, "the report was discarded");
        resume_tx.send(()).unwrap();
        let stopped = tokio::time::timeout(Duration::from_secs(5), cleanup)
            .await
            .expect("turn cleanup did not finish after the notice")
            .unwrap();
        // It had ended already, so cleanup reports nothing stopped, and the
        // uncollected report goes with the turn.
        assert!(stopped.is_empty(), "{stopped:?}");
        assert!(subagents.pending().is_empty());
        assert_eq!(*seen.lock().unwrap(), Some(true), "the notice offers it");
    }

    #[tokio::test]
    async fn turn_cleanup_before_the_result_is_stored_leaves_nothing_to_offer() {
        let subagents = Arc::new(Subagents::new(4));
        let slot = subagents.try_acquire().unwrap();
        let ends = Arc::new(Mutex::new(Vec::new()));
        let (log, hooked) = (ends.clone(), subagents.clone());
        let (go, gone) = tokio::sync::oneshot::channel::<()>();
        subagents
            .spawn(
                "a",
                "m",
                slot,
                &CancellationToken::new(),
                |_| {},
                move |_| async move {
                    let _ = gone.await;
                    EndedAfter {
                        result: ok("late"),
                        // Turn cleanup runs after the subagent has returned
                        // and before its result is stored.
                        hook: Box::new(move || {
                            hooked.cancel_all();
                        }),
                    }
                },
                move |_, _, retained| log.lock().unwrap().push(retained),
            )
            .unwrap();
        go.send(()).unwrap();
        for _ in 0..200 {
            if !ends.lock().unwrap().is_empty() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert_eq!(
            *ends.lock().unwrap(),
            vec![false],
            "the notice offers nothing"
        );
        assert!(subagents.pending().is_empty());
        assert_eq!(subagents.running(), 0);
    }
}
