use std::future::Future;

use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;

use crate::background::BackgroundTasks;

/// Owns the runtime's cooperative-shutdown machinery: a [`CancellationToken`] that every
/// long-running task observes as its graceful-shutdown signal, and a [`TaskTracker`] that lets
/// shutdown await those tasks' graceful drain.
///
/// This replaces `main.rs`'s old `broadcast::channel(1)` + `tokio::select!` orchestration, whose
/// `select!` cancelled (dropped) the losing branch the moment the first one finished — cutting
/// axum's in-flight connection drain and potentially skipping the Telegram pump's
/// `sync_update_state`. Here, when any supervised task finishes (gracefully or by error) shutdown
/// is triggered for its siblings too, but the siblings get to *finish* rather than being dropped
/// mid-poll. See docs/actor-runtime.md §4.6.
#[derive(Clone, Default)]
pub struct RuntimeSupervisor {
    token: CancellationToken,
    tracker: TaskTracker,
}

impl RuntimeSupervisor {
    pub fn new() -> Self {
        Self::default()
    }

    /// A future that resolves once shutdown is triggered. Pass it as the graceful-shutdown signal
    /// to long-running tasks (axum's `with_graceful_shutdown`, the pump's `run_until_shutdown`).
    /// It is owned (`'static`), so it can be moved into a spawned task.
    pub fn shutdown_signal(&self) -> impl Future<Output = ()> + Send + 'static {
        let token = self.token.clone();
        async move { token.cancelled().await }
    }

    /// Request shutdown: every observer's [`Self::shutdown_signal`] resolves. Idempotent.
    pub fn trigger_shutdown(&self) {
        self.token.cancel();
    }

    pub fn is_shutdown_triggered(&self) -> bool {
        self.token.is_cancelled()
    }

    /// Spawn a supervised task tracked for graceful drain. When it finishes (gracefully OR by
    /// error/return) it triggers shutdown, so sibling supervised tasks also begin draining — this
    /// is the non-dropping replacement for the old `select!`'s "first branch wins, others are
    /// cancelled" behaviour.
    pub fn supervise<F>(&self, task: F) -> JoinHandle<F::Output>
    where
        F: Future + Send + 'static,
        F::Output: Send + 'static,
    {
        // A DropGuard cancels the token when this task exits — on a normal return OR a panic
        // unwind. Using a guard (rather than a `token.cancel()` statement after the await) is
        // essential: a panicking supervised task must still trigger shutdown, otherwise siblings
        // (in particular the main-task pump, whose only other exit is an OS signal) would park
        // forever and the process would hang half-dead.
        let cancel_on_exit = self.token.clone().drop_guard();
        self.tracker.spawn(async move {
            let _cancel_on_exit = cancel_on_exit;
            task.await
        })
    }

    /// A [`BackgroundTasks`] handle sharing this supervisor's cancellation token and task tracker.
    ///
    /// Fire-and-forget background jobs spawned through it (§8 profile/avatar refresh) are therefore
    /// cancelled and drained by the same [`Self::shutdown`]. Unlike [`Self::supervise`], such a task
    /// finishing does NOT trigger shutdown — it is the right handle for work that completes
    /// routinely. See `docs/actor-runtime.md` §8.
    pub fn background_tasks(&self) -> BackgroundTasks {
        BackgroundTasks::from_parts(self.token.clone(), self.tracker.clone())
    }

    /// Trigger shutdown (idempotent) and await every supervised task's graceful drain. Background
    /// tasks spawned via [`Self::background_tasks`] share the tracker, so they are drained here too
    /// (cancelled first, so an in-flight refresh is abandoned rather than awaited to completion).
    pub async fn shutdown(&self) {
        self.token.cancel();
        self.tracker.close();
        self.tracker.wait().await;
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};

    use super::RuntimeSupervisor;

    #[tokio::test]
    async fn supervised_task_completion_triggers_shutdown() {
        let supervisor = RuntimeSupervisor::new();
        assert!(!supervisor.is_shutdown_triggered());

        let handle = supervisor.supervise(async { 7 });
        assert_eq!(handle.await.unwrap(), 7);

        // A finished supervised task triggers shutdown so siblings drain too.
        assert!(supervisor.is_shutdown_triggered());
    }

    #[tokio::test]
    async fn shutdown_drains_a_task_waiting_on_the_shutdown_signal() {
        let supervisor = RuntimeSupervisor::new();
        let drained = Arc::new(AtomicBool::new(false));

        let signal = supervisor.shutdown_signal();
        let drained_in_task = drained.clone();
        supervisor.supervise(async move {
            // Stands in for a long-running server: only returns once shutdown is signalled.
            signal.await;
            drained_in_task.store(true, Ordering::SeqCst);
        });

        assert!(!supervisor.is_shutdown_triggered());

        // shutdown() triggers the token (the task's signal resolves) and awaits its drain.
        supervisor.shutdown().await;

        assert!(supervisor.is_shutdown_triggered());
        assert!(
            drained.load(Ordering::SeqCst),
            "the supervised task should observe the shutdown signal and run to completion before \
             shutdown() returns",
        );
    }

    #[tokio::test]
    async fn panicking_supervised_task_still_triggers_shutdown() {
        let supervisor = RuntimeSupervisor::new();

        let handle = supervisor.supervise(async {
            panic!("boom");
        });

        // The task panics (its JoinHandle reports the panic) but the DropGuard must still cancel
        // the token on unwind — otherwise a sibling parked on the shutdown signal (the main-task
        // pump) would hang forever.
        assert!(handle.await.is_err());
        assert!(supervisor.is_shutdown_triggered());
    }

    #[tokio::test]
    async fn finished_background_task_does_not_trigger_shutdown() {
        let supervisor = RuntimeSupervisor::new();
        let background = supervisor.background_tasks();

        // A background refresh completes routinely (once per connect/enrich); unlike a *supervised*
        // task it must NOT cancel the runtime when it finishes.
        let (tx, rx) = tokio::sync::oneshot::channel();
        background.spawn(async move {
            let _ = tx.send(());
        });
        rx.await.unwrap();

        assert!(
            !supervisor.is_shutdown_triggered(),
            "a finished background task must not trigger shutdown (that is supervise()'s job)",
        );
    }

    #[tokio::test]
    async fn shutdown_abandons_an_in_flight_background_task_without_hanging() {
        let supervisor = RuntimeSupervisor::new();
        let background = supervisor.background_tasks();

        // A background task that would run forever if not cancelled — a slow refresh in flight at
        // shutdown. It races the shared token, so shutdown must cancel + drain it promptly.
        background.spawn(async {
            std::future::pending::<()>().await;
        });

        tokio::time::timeout(std::time::Duration::from_secs(5), supervisor.shutdown())
            .await
            .expect("shutdown must not hang on a fire-and-forget background task");
        assert!(supervisor.is_shutdown_triggered());
    }

    #[tokio::test]
    async fn one_task_finishing_makes_a_sibling_drain() {
        let supervisor = RuntimeSupervisor::new();
        let sibling_drained = Arc::new(AtomicBool::new(false));

        // A long-running sibling that only ends once shutdown is signalled.
        let signal = supervisor.shutdown_signal();
        let sibling_flag = sibling_drained.clone();
        supervisor.supervise(async move {
            signal.await;
            sibling_flag.store(true, Ordering::SeqCst);
        });

        // A task that finishes on its own; its completion must trigger shutdown for the sibling
        // (mirrors the Telegram pump returning on a stream error → the HTTP server then drains).
        supervisor.supervise(async {});

        // No explicit trigger here: the finished task already requested shutdown. Draining must
        // therefore complete, with the sibling having observed the signal.
        supervisor.shutdown().await;

        assert!(sibling_drained.load(Ordering::SeqCst));
    }
}
