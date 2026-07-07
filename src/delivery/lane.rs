use std::collections::HashMap;
use std::future::Future;
use std::panic::AssertUnwindSafe;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use futures_util::FutureExt;
use tokio::sync::{Mutex, mpsc, oneshot};
use tokio_util::task::TaskTracker;

use crate::domain::DeliveryLaneKey;

type BoxedLaneJob = Pin<Box<dyn Future<Output = ()> + Send + 'static>>;

/// Bounded per-lane job mailbox capacity. A saturated lane (its source chat cannot
/// keep up — e.g. blocked on a slow remote API) drops new jobs via `try_send` rather
/// than growing without bound, consistent with the no-outbox stance. The bound is
/// applied with `try_send` (never an awaited send), so enqueuing never blocks the
/// caller and cannot reintroduce a head-of-line/deadlock hazard. See
/// docs/actor-runtime.md §6.3 / §7.
const DEFAULT_LANE_CAPACITY: usize = 256;

/// How long a per-lane worker stays alive with no work before it evicts itself, bounding the
/// lane map to roughly the set of *recently active* sessions instead of every session ever
/// seen (this fixes the lane leak). Idle time is measured as "no job for this long after the
/// previous one finished"; a continuously busy lane never evicts. Eviction is race-guarded
/// against a concurrent enqueue (see [`DeliveryLaneManager::evict_if_idle`]). See
/// docs/actor-runtime.md §7.
const DEFAULT_IDLE_LANE_TTL: Duration = Duration::from_secs(300);

/// Global ceiling on concurrently live lanes. Per-lane mailboxes are bounded and idle lanes
/// self-evict, but nothing else bounds how many DISTINCT keys can hold a worker at once — a
/// key-minting flood would otherwise fan out workers without limit. Far above any organic chat
/// count (prod sees a few dozen active lanes); purely a backstop behind the pipelines'
/// first-contact admission, hit only when something is already wrong.
const DEFAULT_MAX_ACTIVE_LANES: usize = 4096;

#[derive(Debug, Clone)]
pub struct DeliveryLaneManager {
    inner: Arc<DeliveryLaneManagerInner>,
}

impl DeliveryLaneManager {
    pub fn new() -> Self {
        Self::with_limits(DEFAULT_IDLE_LANE_TTL, DEFAULT_MAX_ACTIVE_LANES)
    }

    /// Build a manager whose idle lanes self-evict after `idle_ttl`. `new()` uses
    /// `DEFAULT_IDLE_LANE_TTL`; tests use a short TTL to exercise eviction quickly.
    pub fn with_idle_ttl(idle_ttl: Duration) -> Self {
        Self::with_limits(idle_ttl, DEFAULT_MAX_ACTIVE_LANES)
    }

    /// Explicit limits for tests that need to drive the lane ceiling deterministically.
    pub fn with_limits(idle_ttl: Duration, max_active_lanes: usize) -> Self {
        Self {
            inner: Arc::new(DeliveryLaneManagerInner {
                lanes: Mutex::new(HashMap::new()),
                shutting_down: AtomicBool::new(false),
                idle_ttl,
                max_active_lanes,
                tracker: TaskTracker::new(),
            }),
        }
    }

    pub async fn enqueue<F, T>(
        &self,
        key: DeliveryLaneKey,
        job: F,
    ) -> Result<DeliveryLaneTicket<T>, DeliveryLaneError>
    where
        F: Future<Output = T> + Send + 'static,
        T: Send + 'static,
    {
        if self.is_shutting_down() {
            return Err(DeliveryLaneError::ShuttingDown);
        }

        // Resolve (or spawn) the lane worker first. `sender_for` re-checks the shutdown flag
        // under the map lock, so a `shutdown()` that races between the check above and here is
        // not resurrected into a fresh lane; it also refuses a NEW lane past the global ceiling.
        let sender = self.sender_for(key).await?;

        let (result_tx, result_rx) = oneshot::channel();
        let boxed_job = Box::pin(async move {
            let result = job.await;
            let _ = result_tx.send(result);
        });

        sender.try_send(boxed_job).map_err(|error| match error {
            mpsc::error::TrySendError::Full(_) => DeliveryLaneError::LaneFull,
            mpsc::error::TrySendError::Closed(_) => DeliveryLaneError::WorkerStopped,
        })?;

        Ok(DeliveryLaneTicket {
            result_rx,
            manager: self.clone(),
        })
    }

    pub async fn shutdown(&self) {
        self.inner.shutting_down.store(true, Ordering::SeqCst);
        self.inner.lanes.lock().await.clear();
    }

    /// Await every lane worker's exit after a [`Self::shutdown`] (which drops the lanes' senders,
    /// so idle workers return from `recv` and in-flight ones exit once their current job finishes).
    /// Callers MUST bound this with a timeout: a job stuck on a hung downstream would otherwise
    /// keep its worker — and thus this await — alive forever. Kept separate from `shutdown()`,
    /// which only stops accepting work and never blocks. See docs/actor-runtime.md §7.
    pub async fn drain(&self) {
        self.inner.tracker.close();
        self.inner.tracker.wait().await;
    }

    pub fn is_shutting_down(&self) -> bool {
        self.inner.shutting_down.load(Ordering::SeqCst)
    }

    pub async fn lane_count(&self) -> usize {
        self.inner.lanes.lock().await.len()
    }

    async fn sender_for(
        &self,
        key: DeliveryLaneKey,
    ) -> Result<mpsc::Sender<BoxedLaneJob>, DeliveryLaneError> {
        let mut lanes = self.inner.lanes.lock().await;
        if let Some(sender) = lanes.get(&key)
            && !sender.is_closed()
        {
            return Ok(sender.clone());
        }

        // Re-check the shutdown flag under the map lock before re-creating a lane. `shutdown()`
        // sets the flag and then clears the map while holding this same lock, so any enqueue that
        // takes the lock after a shutdown sees the flag set and refuses to resurrect a lane the
        // shutdown already reclaimed (closes the enqueue-vs-shutdown TOCTOU; §7).
        if self.is_shutting_down() {
            return Err(DeliveryLaneError::ShuttingDown);
        }

        // Global lane ceiling, checked only for a NEW key under the same lock: existing lanes keep
        // flowing, and idle eviction frees headroom. A backstop, not a scheduler — see
        // `DEFAULT_MAX_ACTIVE_LANES`.
        if lanes.len() >= self.inner.max_active_lanes {
            return Err(DeliveryLaneError::AtCapacity);
        }

        // No worker yet, or an idle worker evicted its own entry (so the key can be reused). The
        // `is_closed` guard above also recreates a worker if a sender's receiver was somehow
        // dropped. A panicking job no longer kills its worker (see `spawn_lane_worker`'s
        // catch_unwind), so the lane is never poisoned and its entry stays reclaimable by idle
        // eviction. See docs/actor-runtime.md §7.
        let (sender, receiver) = mpsc::channel(DEFAULT_LANE_CAPACITY);
        lanes.insert(key.clone(), sender.clone());
        spawn_lane_worker(key, receiver, self.clone());

        Ok(sender)
    }

    /// Evict an idle lane's entry from the map iff it is provably idle under the lock, returning
    /// `true` when the worker should exit. This is the race guard for the reclaim-vs-reuse hazard
    /// (§7): a lane is only removed when no `Sender` clone is outstanding beyond the map's own
    /// (`strong_count == 1`, i.e. no producer is mid-`enqueue` about to deliver a job) **and** the
    /// channel buffer is empty (`capacity == max_capacity`, i.e. no job slipped in during the
    /// timeout→lock window). Otherwise the worker is kept and looping back to `recv()` delivers the
    /// pending job. A concurrent `enqueue` that loses the race simply finds the entry gone in
    /// `sender_for` and spawns a fresh worker, so no job is dropped.
    async fn evict_if_idle(&self, key: &DeliveryLaneKey) -> bool {
        let mut lanes = self.inner.lanes.lock().await;
        let Some(sender) = lanes.get(key) else {
            return true;
        };
        if sender.strong_count() == 1 && sender.capacity() == sender.max_capacity() {
            lanes.remove(key);
            true
        } else {
            false
        }
    }
}

impl Default for DeliveryLaneManager {
    fn default() -> Self {
        Self::new()
    }
}

#[derive(Debug)]
struct DeliveryLaneManagerInner {
    lanes: Mutex<HashMap<DeliveryLaneKey, mpsc::Sender<BoxedLaneJob>>>,
    shutting_down: AtomicBool,
    idle_ttl: Duration,
    /// Ceiling on concurrently live lanes ([`DEFAULT_MAX_ACTIVE_LANES`]).
    max_active_lanes: usize,
    /// Tracks the spawned lane workers so shutdown can await their drain (see [`DeliveryLaneManager::drain`]).
    tracker: TaskTracker,
}

#[derive(Debug)]
pub struct DeliveryLaneTicket<T> {
    result_rx: oneshot::Receiver<T>,
    manager: DeliveryLaneManager,
}

impl<T> DeliveryLaneTicket<T> {
    pub async fn recv(self) -> Result<T, DeliveryLaneError> {
        self.result_rx.await.map_err(|_| {
            if self.manager.is_shutting_down() {
                DeliveryLaneError::ShuttingDown
            } else {
                DeliveryLaneError::ResultDropped
            }
        })
    }
}

#[derive(Debug, thiserror::Error, Clone, Copy, PartialEq, Eq)]
pub enum DeliveryLaneError {
    #[error("delivery lane manager is shutting down")]
    ShuttingDown,

    #[error("delivery lane worker stopped before accepting the job")]
    WorkerStopped,

    #[error("delivery lane mailbox is full")]
    LaneFull,

    #[error("delivery lane manager is at its global lane ceiling; refusing a new lane")]
    AtCapacity,

    #[error("delivery lane job result was dropped")]
    ResultDropped,
}

fn spawn_lane_worker(
    key: DeliveryLaneKey,
    mut receiver: mpsc::Receiver<BoxedLaneJob>,
    manager: DeliveryLaneManager,
) {
    let idle_ttl = manager.inner.idle_ttl;
    let tracker = manager.inner.tracker.clone();
    tracker.spawn(async move {
        loop {
            match tokio::time::timeout(idle_ttl, receiver.recv()).await {
                Ok(Some(job)) => {
                    if manager.is_shutting_down() {
                        break;
                    }
                    // Survive a panicking job: it loses its own result (the ticket resolves to
                    // `ResultDropped` as the job's `result_tx` drops during unwind) but must NOT
                    // kill the worker — a dead worker would orphan the lane's map entry, which idle
                    // eviction (driven by this very worker) could then never reclaim. See §7.
                    if AssertUnwindSafe(job).catch_unwind().await.is_err() {
                        log::warn!(
                            "delivery lane job panicked; the lane is kept alive and the job result is dropped"
                        );
                    }
                }
                // All senders dropped (shutdown cleared the map, or this lane was evicted).
                Ok(None) => break,
                // Idle for the TTL: evict this lane to bound the map, but only if it is
                // genuinely idle under the lock (race guard, see `evict_if_idle`).
                Err(_elapsed) => {
                    if manager.evict_if_idle(&key).await {
                        break;
                    }
                }
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    use tokio::sync::{Mutex, oneshot};

    use super::{DeliveryLaneError, DeliveryLaneManager};
    use crate::domain::{DeliveryLaneKey, RemoteChatId};

    fn remote_lane(id: i64) -> DeliveryLaneKey {
        DeliveryLaneKey::Remote {
            remote_chat_id: RemoteChatId(id),
        }
    }

    fn telegram_lane(chat_id: i64) -> DeliveryLaneKey {
        DeliveryLaneKey::Telegram {
            chat_id,
            topic_id: None,
        }
    }

    #[tokio::test]
    async fn same_lane_runs_jobs_in_enqueue_order() {
        let manager = DeliveryLaneManager::new();
        let events = Arc::new(Mutex::new(Vec::new()));

        let first = manager
            .enqueue(remote_lane(1), record_job(events.clone(), 1))
            .await
            .unwrap();
        let second = manager
            .enqueue(remote_lane(1), record_job(events.clone(), 2))
            .await
            .unwrap();
        let third = manager
            .enqueue(remote_lane(1), record_job(events.clone(), 3))
            .await
            .unwrap();

        assert_eq!(first.recv().await.unwrap(), 1);
        assert_eq!(second.recv().await.unwrap(), 2);
        assert_eq!(third.recv().await.unwrap(), 3);
        assert_eq!(*events.lock().await, vec![1, 2, 3]);
    }

    #[tokio::test]
    async fn different_lanes_can_run_concurrently() {
        let manager = DeliveryLaneManager::new();
        let active = Arc::new(AtomicUsize::new(0));
        let max_active = Arc::new(AtomicUsize::new(0));
        let first = manager
            .enqueue(
                remote_lane(1),
                counted_job(
                    active.clone(),
                    max_active.clone(),
                    Duration::from_millis(30),
                ),
            )
            .await
            .unwrap();
        let second = manager
            .enqueue(
                telegram_lane(-100),
                counted_job(active, max_active.clone(), Duration::from_millis(30)),
            )
            .await
            .unwrap();

        first.recv().await.unwrap();
        second.recv().await.unwrap();

        assert_eq!(max_active.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn failed_job_does_not_block_later_jobs_in_same_lane() {
        let manager = DeliveryLaneManager::new();
        let first = manager
            .enqueue(remote_lane(1), async { Err::<(), _>("send failed") })
            .await
            .unwrap();
        let second = manager
            .enqueue(remote_lane(1), async { Ok::<_, &str>("next") })
            .await
            .unwrap();

        assert_eq!(first.recv().await.unwrap(), Err("send failed"));
        assert_eq!(second.recv().await.unwrap(), Ok("next"));
    }

    #[tokio::test]
    async fn shutdown_rejects_new_jobs_and_discards_queued_jobs() {
        let manager = DeliveryLaneManager::new();
        let (started_tx, started_rx) = oneshot::channel::<()>();
        let (release_current, current_rx) = oneshot::channel::<()>();
        let current = manager
            .enqueue(remote_lane(1), async move {
                let _ = started_tx.send(());
                let _ = current_rx.await;
                "current"
            })
            .await
            .unwrap();
        let queued = manager
            .enqueue(remote_lane(1), async { "queued" })
            .await
            .unwrap();

        started_rx.await.unwrap();
        manager.shutdown().await;
        let rejected = manager.enqueue(remote_lane(1), async { "late" }).await;
        release_current.send(()).unwrap();

        assert_eq!(rejected.unwrap_err(), DeliveryLaneError::ShuttingDown);
        assert_eq!(current.recv().await.unwrap(), "current");
        assert_eq!(
            queued.recv().await.unwrap_err(),
            DeliveryLaneError::ShuttingDown
        );
    }

    #[tokio::test]
    async fn full_lane_mailbox_drops_new_jobs_with_lane_full() {
        let manager = DeliveryLaneManager::new();
        let (release_tx, release_rx) = oneshot::channel::<()>();
        let (started_tx, started_rx) = oneshot::channel::<()>();
        // First job occupies the worker and blocks, so the mailbox buffer fills up.
        let _blocking = manager
            .enqueue(remote_lane(1), async move {
                let _ = started_tx.send(());
                let _ = release_rx.await;
            })
            .await
            .unwrap();
        started_rx.await.unwrap(); // worker has pulled the blocking job; buffer is empty

        let mut accepted = 0usize;
        let mut hit_full = false;
        for _ in 0..(super::DEFAULT_LANE_CAPACITY + 8) {
            match manager.enqueue(remote_lane(1), async {}).await {
                Ok(_) => accepted += 1,
                Err(DeliveryLaneError::LaneFull) => {
                    hit_full = true;
                    break;
                }
                Err(other) => panic!("unexpected lane error: {other:?}"),
            }
        }
        assert!(hit_full, "a saturated lane must eventually return LaneFull");
        assert!(accepted >= 1, "some jobs should buffer before the bound");
        assert!(
            accepted <= super::DEFAULT_LANE_CAPACITY,
            "must not accept beyond the bounded capacity ({accepted} > {})",
            super::DEFAULT_LANE_CAPACITY,
        );
        let _ = release_tx.send(());
    }

    #[tokio::test]
    async fn panicking_job_does_not_permanently_poison_the_lane() {
        let manager = DeliveryLaneManager::new();
        let panicked = manager
            .enqueue(remote_lane(1), async { panic!("boom") })
            .await
            .unwrap();
        // The panicking job drops its result channel as the worker task dies.
        assert_eq!(
            panicked.recv().await.unwrap_err(),
            DeliveryLaneError::ResultDropped,
        );
        // A later job on the same lane must still run: the worker is recreated.
        let next = manager.enqueue(remote_lane(1), async { 7 }).await.unwrap();
        assert_eq!(next.recv().await.unwrap(), 7);
    }

    #[tokio::test]
    async fn idle_lane_is_evicted_after_ttl() {
        let manager = DeliveryLaneManager::with_idle_ttl(Duration::from_millis(50));
        let ticket = manager.enqueue(remote_lane(1), async { 7 }).await.unwrap();
        assert_eq!(ticket.recv().await.unwrap(), 7);

        // Once the lane goes idle for the TTL, its worker evicts its own map entry and exits.
        assert!(
            wait_for_lane_count(&manager, 0, Duration::from_secs(5)).await,
            "an idle lane should be evicted after its TTL elapses",
        );
    }

    #[tokio::test]
    async fn evicted_lane_key_can_be_reused() {
        let manager = DeliveryLaneManager::with_idle_ttl(Duration::from_millis(50));
        let first = manager.enqueue(remote_lane(1), async { 1 }).await.unwrap();
        assert_eq!(first.recv().await.unwrap(), 1);
        assert!(wait_for_lane_count(&manager, 0, Duration::from_secs(5)).await);

        // Re-enqueueing on the just-evicted key spawns a fresh worker and runs the job, rather
        // than rejecting it (the reclaim-vs-reuse race must never drop a job).
        let second = manager.enqueue(remote_lane(1), async { 2 }).await.unwrap();
        assert_eq!(second.recv().await.unwrap(), 2);
    }

    #[tokio::test]
    async fn running_job_longer_than_ttl_is_not_interrupted_by_eviction() {
        let manager = DeliveryLaneManager::with_idle_ttl(Duration::from_millis(30));
        let ticket = manager
            .enqueue(remote_lane(1), async {
                tokio::time::sleep(Duration::from_millis(90)).await;
                "done"
            })
            .await
            .unwrap();

        // The job outlives the idle TTL but still runs to completion: eviction only fires while
        // the worker is idle in `recv()`, never mid-job.
        assert_eq!(ticket.recv().await.unwrap(), "done");
    }

    #[tokio::test]
    async fn sender_for_does_not_resurrect_a_lane_after_shutdown() {
        let manager = DeliveryLaneManager::new();
        manager.shutdown().await;

        // Simulates the enqueue-vs-shutdown race: a producer that already passed enqueue's
        // top-level is_shutting_down() check reaches sender_for after shutdown cleared the map.
        // The under-lock re-check must refuse to re-create the lane rather than resurrect an
        // entry the shutdown already reclaimed.
        assert!(matches!(
            manager.sender_for(remote_lane(1)).await,
            Err(DeliveryLaneError::ShuttingDown)
        ));
        assert_eq!(manager.lane_count().await, 0);
    }

    /// The global lane ceiling refuses a NEW key once the map is full, while existing lanes keep
    /// accepting jobs — a backstop against key-minting fan-out, not a scheduler.
    #[tokio::test]
    async fn lane_ceiling_refuses_new_keys_but_keeps_existing_lanes_flowing() {
        let manager = DeliveryLaneManager::with_limits(Duration::from_secs(300), 2);

        let first = manager.enqueue(remote_lane(1), async {}).await.unwrap();
        let second = manager.enqueue(remote_lane(2), async {}).await.unwrap();
        assert!(matches!(
            manager.enqueue(remote_lane(3), async {}).await,
            Err(DeliveryLaneError::AtCapacity)
        ));
        // An already-live lane is unaffected by the ceiling.
        let repeat = manager.enqueue(remote_lane(1), async {}).await.unwrap();

        first.recv().await.unwrap();
        second.recv().await.unwrap();
        repeat.recv().await.unwrap();
    }

    #[tokio::test]
    async fn panicked_lane_worker_survives_and_evicts_when_idle() {
        let manager = DeliveryLaneManager::with_idle_ttl(Duration::from_millis(50));
        let panicked = manager
            .enqueue(remote_lane(1), async { panic!("boom") })
            .await
            .unwrap();
        assert_eq!(
            panicked.recv().await.unwrap_err(),
            DeliveryLaneError::ResultDropped,
        );

        // The worker survives the panic (catch_unwind) and, finding the lane idle, evicts it —
        // so a panicked lane that is never re-enqueued does not leak a permanent map entry.
        assert!(
            wait_for_lane_count(&manager, 0, Duration::from_secs(5)).await,
            "a panicked-then-idle lane should still be reclaimed by idle eviction",
        );
    }

    #[tokio::test]
    async fn drain_awaits_in_flight_lane_job_after_shutdown() {
        let manager = DeliveryLaneManager::new();
        let done = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let (release_tx, release_rx) = oneshot::channel::<()>();
        let (started_tx, started_rx) = oneshot::channel::<()>();
        let done_in_job = done.clone();
        let _ticket = manager
            .enqueue(remote_lane(1), async move {
                let _ = started_tx.send(());
                let _ = release_rx.await;
                done_in_job.store(true, Ordering::SeqCst);
            })
            .await
            .unwrap();
        started_rx.await.unwrap(); // the job is running

        // shutdown() stops accepting and drops the lanes' senders, but the in-flight job keeps
        // running; releasing it lets the worker finish and exit.
        manager.shutdown().await;
        let _ = release_tx.send(());

        tokio::time::timeout(Duration::from_secs(5), manager.drain())
            .await
            .expect("drain should complete once the in-flight job finishes and the worker exits");
        assert!(done.load(Ordering::SeqCst));
    }

    #[tokio::test]
    async fn drain_does_not_hang_forever_on_a_stuck_job() {
        let manager = DeliveryLaneManager::new();
        let (_release_tx, release_rx) = oneshot::channel::<()>();
        let (started_tx, started_rx) = oneshot::channel::<()>();
        let _ticket = manager
            .enqueue(remote_lane(1), async move {
                let _ = started_tx.send(());
                let _ = release_rx.await; // never released → the worker stays alive
            })
            .await
            .unwrap();
        started_rx.await.unwrap();

        manager.shutdown().await;
        // A stuck job keeps its worker alive, so drain() cannot complete — this is why callers must
        // bound it with a timeout so process shutdown is never held hostage by a hung downstream.
        assert!(
            tokio::time::timeout(Duration::from_millis(100), manager.drain())
                .await
                .is_err()
        );
    }

    async fn wait_for_lane_count(
        manager: &DeliveryLaneManager,
        target: usize,
        limit: Duration,
    ) -> bool {
        tokio::time::timeout(limit, async {
            while manager.lane_count().await != target {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .is_ok()
    }

    async fn record_job(events: Arc<Mutex<Vec<i32>>>, value: i32) -> i32 {
        events.lock().await.push(value);
        value
    }

    async fn counted_job(active: Arc<AtomicUsize>, max_active: Arc<AtomicUsize>, delay: Duration) {
        let now_active = active.fetch_add(1, Ordering::SeqCst) + 1;
        max_active.fetch_max(now_active, Ordering::SeqCst);
        tokio::time::sleep(delay).await;
        active.fetch_sub(1, Ordering::SeqCst);
    }
}
