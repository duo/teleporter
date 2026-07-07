use std::future::Future;
use std::panic::AssertUnwindSafe;

use futures_util::FutureExt;
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;

/// A cloneable handle for spawning *fire-and-forget* background tasks that are nonetheless part of
/// the runtime's supervision tree.
///
/// This is the home for the §8 background refresh jobs — `EndpointProfileRefreshConnectHook`
/// (fires on every OneBot endpoint connect) and `SpawnRemotePeerRefreshTrigger` (fires while
/// enriching inbound messages). They are idempotent profile/avatar refreshes that must:
///
/// * keep **spawn semantics** — the producer (a connect hook, a message enricher) never awaits the
///   refresh, so a slow `get_friend_list` round-trip can never stall the read/enrich path; and
/// * be **tracked** — [`RuntimeSupervisor::shutdown`] drains them via the shared [`TaskTracker`],
///   so a refresh in flight at shutdown is part of the drain rather than a silently leaked task.
///
/// Two things distinguish this from [`RuntimeSupervisor::supervise`]:
///
/// 1. A background task finishing does **not** trigger shutdown. These complete routinely (once per
///    connect, once per enrich); a supervised task's completion, by contrast, cancels its siblings.
/// 2. Because losing an in-flight refresh is harmless — it re-runs on the next connect/enrich —
///    each task *races the shutdown token*: on shutdown the refresh is abandoned at its next await
///    point rather than holding the drain hostage behind a network round-trip. The refresh jobs
///    borrow the store one statement at a time with no surrounding transaction, so a task dropped
///    mid-flight leaves a partial-but-consistent refresh, exactly the idempotent re-run contract.
///
/// See `docs/actor-runtime.md` §8.
///
/// [`RuntimeSupervisor::shutdown`]: crate::app::RuntimeSupervisor::shutdown
/// [`RuntimeSupervisor::supervise`]: crate::app::RuntimeSupervisor::supervise
#[derive(Clone, Default)]
pub struct BackgroundTasks {
    token: CancellationToken,
    tracker: TaskTracker,
}

impl BackgroundTasks {
    /// A standalone handle with its own token + tracker. Tasks spawned on it are tracked only by
    /// *this* handle's tracker and cancelled only by *this* handle's token — use
    /// [`RuntimeSupervisor::background_tasks`] to obtain one wired to the runtime's shutdown
    /// instead. Suitable as the default for tests and for code paths without a supervisor.
    ///
    /// [`RuntimeSupervisor::background_tasks`]: crate::app::RuntimeSupervisor::background_tasks
    pub fn new() -> Self {
        Self::default()
    }

    /// Build a handle that shares an existing cancellation token + task tracker (the runtime
    /// supervisor's), so its background tasks are cancelled and drained by the same shutdown.
    ///
    /// Crate-internal: the only intended caller is [`RuntimeSupervisor::background_tasks`]. External
    /// code wires background tasks through that, or uses [`Self::new`] for a standalone handle —
    /// sharing a supervisor's token/tracker by hand would be a footgun (tasks tracked but easy to
    /// leave out of the supervisor's view).
    ///
    /// [`RuntimeSupervisor::background_tasks`]: crate::app::RuntimeSupervisor::background_tasks
    pub(crate) fn from_parts(token: CancellationToken, tracker: TaskTracker) -> Self {
        Self { token, tracker }
    }

    /// Spawn a tracked, fire-and-forget background task.
    ///
    /// The task is added to the tracker (so shutdown can drain it) and raced against the shutdown
    /// token (so shutdown abandons it promptly instead of awaiting a network round-trip). Its
    /// completion does not trigger shutdown. This returns nothing by design: the caller must not
    /// await the task — keeping spawn semantics is the whole point (§6.1, §8).
    ///
    /// Spawning *after* the tracker has been closed (e.g. a connect hook firing inside the shutdown
    /// drain window) is safe: tokio-util's [`TaskTracker::spawn`] is just
    /// `tokio::spawn(track_future(..))` with no closed-check — it never panics — so the task is
    /// still tracked, the (by-then cancelled) token's biased arm abandons it immediately, and
    /// `wait()` is ABA-resistant, so an in-progress drain still accounts for it.
    pub fn spawn<F>(&self, task: F)
    where
        F: Future<Output = ()> + Send + 'static,
    {
        let token = self.token.clone();
        self.tracker.spawn(async move {
            tokio::select! {
                // Prefer the cancel arm so a task already past its first poll at shutdown still
                // observes cancellation rather than racing one more await of its own work.
                biased;
                () = token.cancelled() => {}
                () = task => {}
            }
        });
    }

    /// Request cancellation of every background task (and any other observer of the shared token).
    pub fn cancel(&self) {
        self.token.cancel();
    }

    /// Stop accepting drain-relevant work and await every tracked task's completion. On its own
    /// this awaits tasks to their natural end; pair it with [`Self::cancel`] (or rely on the
    /// supervisor's `shutdown`, which cancels first) to bound the wait by abandoning in-flight work.
    pub async fn drain(&self) {
        self.tracker.close();
        self.tracker.wait().await;
    }
}

/// Run one pass of a periodic background loop, surviving a panic in place (the same catch_unwind
/// stance as the delivery lane workers, docs/actor-runtime.md §7). Without this, a single panic
/// (image decode, an sqlx internal assertion, a downstream library bug) bypasses the loop's
/// Result-based error handling and kills the task forever, with no log-framework signal at all.
///
/// The panicking pass's work is lost; the caller's loop continues — a pass interrupted mid-flight
/// leaves the same idempotent, re-runnable partial state as a shutdown abandoning it at an await
/// point (§8), and the interval sleep is the natural backoff for a deterministically panicking
/// pass. `AssertUnwindSafe` rests on the same reasoning as the lane workers: the shared state these
/// passes touch (store, registry) is a subset of what lane jobs already assert unwind-safe.
pub async fn run_isolated_pass<F: Future<Output = ()>>(job_name: &str, pass: F) {
    if AssertUnwindSafe(pass).catch_unwind().await.is_err() {
        log::error!("{job_name}: pass panicked; retrying at the next interval");
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::Duration;

    use super::BackgroundTasks;

    #[tokio::test]
    async fn drain_awaits_a_tracked_task_that_finishes_on_its_own() {
        let tasks = BackgroundTasks::new();
        let done = Arc::new(AtomicBool::new(false));
        let done_in_task = done.clone();
        tasks.spawn(async move {
            tokio::task::yield_now().await;
            done_in_task.store(true, Ordering::SeqCst);
        });

        // No cancel: drain (close + wait) must await the task to its natural completion.
        tasks.drain().await;

        assert!(
            done.load(Ordering::SeqCst),
            "drain must await a tracked background task that is not cancelled",
        );
    }

    #[tokio::test]
    async fn cancel_then_drain_abandons_an_in_flight_task_without_hanging() {
        let tasks = BackgroundTasks::new();
        let started = Arc::new(AtomicBool::new(false));
        let finished = Arc::new(AtomicBool::new(false));
        let started_in_task = started.clone();
        let finished_in_task = finished.clone();
        tasks.spawn(async move {
            // No suspension point sits between this store and the `pending().await` below, and a
            // task is never preempted mid-poll — so once `started` is observable, the task's first
            // poll has run straight through to `pending().await` and is parked there. Observing
            // `started` therefore proves the task is *at the await point*, not merely begun.
            started_in_task.store(true, Ordering::SeqCst);
            // Stands in for a network round-trip that never resolves before shutdown.
            std::future::pending::<()>().await;
            finished_in_task.store(true, Ordering::SeqCst);
        });

        // Spin-wait as an explicit barrier: cancel() cannot fire until the task is parked at the
        // await above, so this genuinely exercises "abandon an in-flight await", not "cancel before
        // the task ran".
        while !started.load(Ordering::SeqCst) {
            tokio::task::yield_now().await;
        }

        tasks.cancel();
        tokio::time::timeout(Duration::from_secs(5), tasks.drain())
            .await
            .expect("drain must not hang on an in-flight task once cancelled");

        assert!(
            !finished.load(Ordering::SeqCst),
            "the in-flight task should have been abandoned at its await point, not run to completion",
        );
    }

    #[tokio::test]
    async fn run_isolated_pass_survives_a_panicking_pass() {
        // A panicking pass must be caught in place: this call returning at all (instead of
        // unwinding through the caller's loop) is the assertion.
        super::run_isolated_pass("test job", async { panic!("boom") }).await;

        // And a normal pass still runs to completion.
        let ran = Arc::new(AtomicBool::new(false));
        let ran_in_pass = ran.clone();
        super::run_isolated_pass("test job", async move {
            ran_in_pass.store(true, Ordering::SeqCst);
        })
        .await;

        assert!(
            ran.load(Ordering::SeqCst),
            "a non-panicking pass must run to completion",
        );
    }

    #[tokio::test]
    async fn a_task_spawned_after_cancel_does_not_run_its_body() {
        let tasks = BackgroundTasks::new();
        tasks.cancel();
        let ran = Arc::new(AtomicBool::new(false));
        let ran_in_task = ran.clone();
        tasks.spawn(async move {
            ran_in_task.store(true, Ordering::SeqCst);
        });

        // Even spawned after cancellation the task is tracked, so drain still terminates; the
        // biased cancel arm wins, so its body never runs. (Models a connect hook firing during
        // shutdown.)
        tokio::time::timeout(Duration::from_secs(5), tasks.drain())
            .await
            .expect("drain must terminate even for tasks spawned after cancel");

        assert!(
            !ran.load(Ordering::SeqCst),
            "a task spawned after cancel must lose to the biased cancel arm",
        );
    }
}
