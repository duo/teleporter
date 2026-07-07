//! Tests for the endpoint lifecycle coordinator (`super`). Kept in a sibling file so the production
//! module stays within the repo's per-file size guideline.

use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};

use tokio::sync::Semaphore;
use tokio::sync::mpsc;

use super::*;
use crate::domain::ImType;

fn endpoint(id: &str) -> Endpoint {
    Endpoint::new(ImType::Qq, id)
}

fn status(online: bool, observed_at: Option<i64>) -> EndpointLifecycleNotification {
    EndpointLifecycleNotification::AccountStatus {
        online,
        observed_at,
    }
}

fn disconnected(reason: &str) -> EndpointLifecycleNotification {
    EndpointLifecycleNotification::Disconnected {
        reason: reason.to_owned(),
    }
}

const CONNECTED: EndpointLifecycleNotification = EndpointLifecycleNotification::Connected;

fn test_config() -> CoordinatorConfig {
    CoordinatorConfig {
        status_cooldown: Duration::from_secs(60),
        entry_ttl: Duration::from_secs(30 * 60),
        max_entries: 1024,
    }
}

// ---- Gated test notifier: explicit entered/release handshakes (no yield-spinning) -----------

#[derive(Clone)]
struct GatedNotifier {
    inner: Arc<GatedInner>,
}

struct GatedInner {
    delivered: Mutex<Vec<(Endpoint, EndpointLifecycleNotification)>>,
    entered_tx: mpsc::UnboundedSender<(Endpoint, EndpointLifecycleNotification)>,
    entered_rx:
        tokio::sync::Mutex<mpsc::UnboundedReceiver<(Endpoint, EndpointLifecycleNotification)>>,
    release: Semaphore,
    /// While set, deliveries fail (best-effort: the coordinator does not retry).
    fail: AtomicBool,
}

impl GatedNotifier {
    fn new(initial_permits: usize) -> Self {
        let (entered_tx, entered_rx) = mpsc::unbounded_channel();
        Self {
            inner: Arc::new(GatedInner {
                delivered: Mutex::new(Vec::new()),
                entered_tx,
                entered_rx: tokio::sync::Mutex::new(entered_rx),
                release: Semaphore::new(initial_permits),
                fail: AtomicBool::new(false),
            }),
        }
    }

    fn release(&self, permits: usize) {
        self.inner.release.add_permits(permits);
    }

    fn set_failing(&self, fail: bool) {
        self.inner.fail.store(fail, Ordering::SeqCst);
    }

    async fn entered(&self) -> (Endpoint, EndpointLifecycleNotification) {
        let mut rx = self.inner.entered_rx.lock().await;
        rx.recv().await.expect("worker dropped the entered channel")
    }

    fn delivered(&self) -> Vec<(Endpoint, EndpointLifecycleNotification)> {
        self.inner.delivered.lock().unwrap().clone()
    }

    fn kinds(&self) -> Vec<EndpointLifecycleNotification> {
        self.delivered().into_iter().map(|(_, n)| n).collect()
    }
}

impl EndpointLifecycleNotifier for GatedNotifier {
    fn deliver<'a>(
        &'a self,
        endpoint: &'a Endpoint,
        notification: &'a EndpointLifecycleNotification,
    ) -> Pin<Box<dyn Future<Output = Result<(), EffectSinkError>> + Send + 'a>> {
        let inner = self.inner.clone();
        let endpoint = endpoint.clone();
        let notification = notification.clone();
        Box::pin(async move {
            let _ = inner
                .entered_tx
                .send((endpoint.clone(), notification.clone()));
            let permit = inner
                .release
                .acquire()
                .await
                .expect("release semaphore closed");
            permit.forget();
            if inner.fail.load(Ordering::SeqCst) {
                return Err(EffectSinkError::new("notify failed"));
            }
            inner
                .delivered
                .lock()
                .unwrap()
                .push((endpoint, notification));
            Ok(())
        })
    }
}

/// Test handle to the worker's resting snapshots `(revision, delivered, armed_trailings)`. The
/// monotonic `revision` makes waits robust: a test captures the current revision, acts, then waits
/// for a snapshot with a STRICTLY GREATER revision satisfying its predicate. `armed_trailings` is
/// the count of armed TRAILING deadlines only (not the TTL-eviction deadline).
struct Probe {
    rest_rx: watch::Receiver<RestSnapshot>,
}

impl Probe {
    fn revision(&self) -> u64 {
        self.rest_rx.borrow().0
    }

    async fn wait_for(&mut self, pred: impl Fn(RestSnapshot) -> bool) -> RestSnapshot {
        let snapshot = self
            .rest_rx
            .wait_for(|snapshot| pred(*snapshot))
            .await
            .expect("worker dropped the rest channel");
        *snapshot
    }

    /// Wait for a park AFTER `since` with `delivered` successful sends and NO armed trailing timer.
    async fn settled(&mut self, since: u64, delivered: usize) {
        self.wait_for(move |(rev, count, armed)| rev > since && count == delivered && armed == 0)
            .await;
    }

    /// Wait for a park AFTER `since` with `delivered` successful sends AND EXACTLY ONE armed
    /// trailing timer (an exact count so an over-counted `armed_trailings` would be detected).
    async fn armed(&mut self, since: u64, delivered: usize) {
        self.wait_for(move |(rev, count, armed)| rev > since && count == delivered && armed == 1)
            .await;
    }
}

fn spawn_probed(
    notifier: &GatedNotifier,
    config: CoordinatorConfig,
    background: &BackgroundTasks,
) -> (EndpointLifecycleCoordinator, Probe) {
    let (rest_tx, rest_rx) = watch::channel((0u64, 0usize, 0usize));
    let coord = EndpointLifecycleCoordinator::assemble(
        Arc::new(notifier.clone()),
        config,
        background,
        Some(rest_tx),
    );
    (coord, Probe { rest_rx })
}

// =========================================================================================
// Ordering across a stalled send; admission stays prompt; completion observed via the probe.
// =========================================================================================

#[tokio::test]
async fn delivers_in_submit_order_while_admission_stays_nonblocking() {
    // A connect and a status are distinct (non-coalescing) queued entries; while the worker is
    // stalled on the connect send, both synchronous submits return immediately, and the two are
    // delivered in exact admission order. (A disconnect immediately after a queued status would
    // supersede it — covered by `a_failed_status_is_superseded_by_a_queued_disconnect`.)
    let notifier = GatedNotifier::new(0);
    let background = BackgroundTasks::new();
    let (coord, mut probe) = spawn_probed(&notifier, test_config(), &background);
    let ep = endpoint("10001");

    coord.try_submit(ep.clone(), 1, CONNECTED);
    coord.try_submit(ep.clone(), 1, status(false, Some(1710000000)));

    assert_eq!(notifier.entered().await.1, CONNECTED);
    assert!(notifier.delivered().is_empty());

    let rev = probe.revision();
    notifier.release(2);
    probe.settled(rev, 2).await;

    assert_eq!(
        notifier.kinds(),
        vec![CONNECTED, status(false, Some(1710000000))]
    );
}

// =========================================================================================
// Reconnect races a stale trailing send + capacity pressure (no stale status after the connect).
// =========================================================================================

#[tokio::test(start_paused = true)]
async fn reconnect_races_trailing_deadline_and_capacity_no_stale_status_lands() {
    let config = CoordinatorConfig {
        max_entries: 1,
        ..test_config()
    };
    let notifier = GatedNotifier::new(1024);
    let background = BackgroundTasks::new();
    let (coord, mut probe) = spawn_probed(&notifier, config, &background);
    let a = endpoint("aaaa");
    let b = endpoint("bbbb");

    let rev = probe.revision();
    coord.try_submit(a.clone(), 1, CONNECTED); // a status needs an established domain first
    coord.try_submit(a.clone(), 1, status(false, Some(1)));
    probe.settled(rev, 2).await;

    let rev = probe.revision();
    coord.try_submit(a.clone(), 1, status(true, Some(2))); // within cooldown -> parked
    probe.armed(rev, 2).await;

    let rev = probe.revision();
    coord.try_submit(a.clone(), 2, CONNECTED); // reopens; drops the parked gen-1 pending
    probe.settled(rev, 3).await;

    coord.try_submit(b.clone(), 1, CONNECTED); // rejected: A is a live gen-2 domain
    let rev = probe.revision();
    coord.try_submit(a.clone(), 2, disconnected("bye"));
    probe.settled(rev, 4).await;

    tokio::time::advance(Duration::from_secs(600)).await;
    let rev = probe.revision();
    coord.try_submit(a.clone(), 3, CONNECTED); // sentinel proving nothing stale interleaved
    probe.settled(rev, 5).await;

    assert_eq!(
        notifier.delivered(),
        vec![
            (a.clone(), CONNECTED),
            (a.clone(), status(false, Some(1))),
            (a.clone(), CONNECTED),
            (a.clone(), disconnected("bye")),
            (a.clone(), CONNECTED),
        ],
        "no gen-1 ONLINE ever lands, B is rejected, A is never split into two consumers"
    );
}

// =========================================================================================
// Trailing-edge coalescing (R4): a flap burst settles on its final state with one trailing send.
// =========================================================================================

#[tokio::test(start_paused = true)]
async fn coalesces_a_flap_burst_to_the_final_state_at_the_trailing_edge() {
    let notifier = GatedNotifier::new(1024);
    let background = BackgroundTasks::new();
    let (coord, mut probe) = spawn_probed(&notifier, test_config(), &background);
    let ep = endpoint("10001");

    let rev = probe.revision();
    coord.try_submit(ep.clone(), 1, CONNECTED);
    coord.try_submit(ep.clone(), 1, status(false, Some(1)));
    probe.settled(rev, 2).await;
    assert_eq!(notifier.kinds(), vec![CONNECTED, status(false, Some(1))]);

    let rev = probe.revision();
    coord.try_submit(ep.clone(), 1, status(true, Some(2)));
    coord.try_submit(ep.clone(), 1, status(false, Some(3)));
    coord.try_submit(ep.clone(), 1, status(true, Some(4)));
    probe.armed(rev, 2).await;
    assert_eq!(notifier.kinds(), vec![CONNECTED, status(false, Some(1))]);

    let rev = probe.revision();
    tokio::time::advance(Duration::from_secs(60)).await;
    probe.settled(rev, 3).await;
    assert_eq!(
        notifier.kinds(),
        vec![CONNECTED, status(false, Some(1)), status(true, Some(4))],
        "the trailing edge sends the final coalesced state once"
    );
}

// =========================================================================================
// Delivery is BEST-EFFORT: a failed trailing flush is NOT re-attempted (the sender owns transient
// retries; a definite/unknown failure is not safely re-sendable here). The next transition heals it.
// =========================================================================================

#[tokio::test(start_paused = true)]
async fn a_failed_trailing_flush_is_best_effort_and_healed_by_the_next_transition() {
    let notifier = GatedNotifier::new(1024);
    let background = BackgroundTasks::new();
    let (coord, mut probe) = spawn_probed(&notifier, test_config(), &background);
    let ep = endpoint("10001");

    let rev = probe.revision();
    coord.try_submit(ep.clone(), 1, CONNECTED);
    coord.try_submit(ep.clone(), 1, status(false, Some(1)));
    probe.settled(rev, 2).await;
    let rev = probe.revision();
    coord.try_submit(ep.clone(), 1, status(true, Some(2)));
    probe.armed(rev, 2).await;

    // The trailing flush FAILS: it is NOT re-parked (no armed trailing after it) — best-effort.
    notifier.set_failing(true);
    let rev = probe.revision();
    tokio::time::advance(Duration::from_secs(60)).await;
    probe.settled(rev, 2).await; // settled (armed == 0): the failed flush was not retried
    assert_eq!(notifier.kinds(), vec![CONNECTED, status(false, Some(1))]);

    // A later transition still delivers (the failed send never stamped the cooldown, and it is well
    // past the last successful send), healing the transient miss.
    notifier.set_failing(false);
    tokio::time::advance(Duration::from_secs(60)).await;
    let rev = probe.revision();
    coord.try_submit(ep.clone(), 1, status(false, Some(3)));
    probe.settled(rev, 3).await;
    assert_eq!(
        notifier.kinds(),
        vec![CONNECTED, status(false, Some(1)), status(false, Some(3))],
        "the next transition delivers the current state; the failed flush was not retried"
    );
}

// =========================================================================================
// A failed status send followed by a DISCONNECT: the failed status must NOT land after it.
// =========================================================================================

#[tokio::test(start_paused = true)]
async fn a_failed_status_is_superseded_by_a_queued_disconnect_never_landing_after_it() {
    let notifier = GatedNotifier::new(0);
    let background = BackgroundTasks::new();
    let (coord, mut probe) = spawn_probed(&notifier, test_config(), &background);
    let ep = endpoint("10001");

    // Establish the domain.
    coord.try_submit(ep.clone(), 1, CONNECTED);
    assert_eq!(notifier.entered().await.1, CONNECTED);
    let rev = probe.revision();
    notifier.release(1);
    probe.settled(rev, 1).await;

    // The first status goes IN-FLIGHT (immediate); a disconnect is then queued behind it.
    coord.try_submit(ep.clone(), 1, status(false, Some(1)));
    assert_eq!(notifier.entered().await.1, status(false, Some(1)));
    coord.try_submit(ep.clone(), 1, disconnected("bye"));

    // The in-flight status FAILS (best-effort: not re-parked); the queued disconnect is processed
    // next. The failed status can never land after the disconnect.
    notifier.set_failing(true);
    notifier.release(1); // status fails (dropped, not retried)
    assert_eq!(notifier.entered().await.1, disconnected("bye")); // advanced past the failed status
    notifier.set_failing(false);
    let rev = probe.revision();
    notifier.release(1); // disconnect delivered
    probe.settled(rev, 2).await;
    assert_eq!(notifier.kinds(), vec![CONNECTED, disconnected("bye")]);

    // Advance far; the dropped status never resurfaces.
    let rev = probe.revision();
    tokio::time::advance(Duration::from_secs(600)).await;
    coord.try_submit(ep.clone(), 2, CONNECTED); // sentinel
    notifier.release(1);
    probe.settled(rev, 3).await;
    assert_eq!(
        notifier.kinds(),
        vec![CONNECTED, disconnected("bye"), CONNECTED]
    );
}

// =========================================================================================
// Generation fence advances on ANY event: a stale older status is dropped.
// =========================================================================================

#[test]
fn the_admission_fence_advances_on_any_event_and_drops_stale_events_before_queue_mutation() {
    let mut shared = Shared::new(test_config());
    let now = Instant::now();
    let ep = endpoint("10001");

    // A connect establishes gen 1; a STATUS advances the fence to gen 2 (any event advances it).
    assert!(shared.admit(ep.clone(), 1, CONNECTED, now));
    assert!(shared.admit(ep.clone(), 2, status(true, Some(2)), now));
    assert_eq!(shared.domains.get(&ep).unwrap().highest_admitted, 2);

    // A stale gen-1 status is dropped AT ADMISSION and does NOT erase the newer queued gen-2 status
    // (codex round-5 defect 1: a stale event must not mutate the queue).
    assert!(!shared.admit(ep.clone(), 1, status(false, Some(1)), now));
    let status_ord = shared
        .domains
        .get(&ep)
        .unwrap()
        .queued_status
        .expect("the gen-2 status is still queued");
    assert_eq!(
        shared.queue.get(&status_ord).unwrap().notification,
        status(true, Some(2))
    );

    // A newer gen-3 disconnect is queued (correctly removing the pre-barrier status); a STALE gen-1
    // connect must then NOT overwrite that newer queued barrier.
    assert!(shared.admit(ep.clone(), 3, disconnected("bye"), now));
    let barrier_ord = shared
        .domains
        .get(&ep)
        .unwrap()
        .queued_barrier
        .expect("the disconnect is queued");
    assert_eq!(
        shared.queue.get(&barrier_ord).unwrap().notification,
        disconnected("bye")
    );
    assert!(!shared.admit(ep.clone(), 1, CONNECTED, now)); // stale connect dropped
    assert_eq!(
        shared.queue.get(&barrier_ord).unwrap().notification,
        disconnected("bye"),
        "the stale gen-1 connect never overwrote the gen-3 disconnect"
    );
}

// =========================================================================================
// A late status after a disconnect is dropped; and an untracked-endpoint status is dropped
// (eviction tombstone — codex round-4 finding 1).
// =========================================================================================

#[tokio::test]
async fn a_status_after_disconnect_or_on_an_untracked_endpoint_is_dropped() {
    let notifier = GatedNotifier::new(1024);
    let background = BackgroundTasks::new();
    let (coord, mut probe) = spawn_probed(&notifier, test_config(), &background);
    let ep = endpoint("10001");
    let ghost = endpoint("99999");

    // A status for an endpoint we never saw a connect for: dropped (no domain is created).
    coord.try_submit(ghost.clone(), 7, status(true, Some(1)));

    // Establish, then close (sequenced so both are delivered, not coalesced).
    let rev = probe.revision();
    coord.try_submit(ep.clone(), 1, CONNECTED);
    probe.settled(rev, 1).await;
    let rev = probe.revision();
    coord.try_submit(ep.clone(), 1, disconnected("bye"));
    probe.settled(rev, 2).await;

    // A racing late heartbeat after the disconnect, submitted alone, is dropped by the closed
    // check when applied (no delivery).
    let rev = probe.revision();
    coord.try_submit(ep.clone(), 1, status(true, Some(9)));
    probe.settled(rev, 2).await; // count unchanged -> the post-disconnect status was dropped

    // A reconnect still reopens the domain.
    let rev = probe.revision();
    coord.try_submit(ep.clone(), 2, CONNECTED);
    probe.settled(rev, 3).await;

    assert_eq!(
        notifier.kinds(),
        vec![CONNECTED, disconnected("bye"), CONNECTED],
        "the untracked-endpoint status and the post-disconnect status were both dropped"
    );
}

// =========================================================================================
// Generation-aware coalescing: a stale lower generation never overwrites a newer queued status.
// =========================================================================================

#[tokio::test]
async fn admission_coalescing_never_lets_an_older_generation_overwrite_a_newer_queued_status() {
    let notifier = GatedNotifier::new(0);
    let background = BackgroundTasks::new();
    let (coord, mut probe) = spawn_probed(&notifier, test_config(), &background);
    let ep = endpoint("10001");

    coord.try_submit(ep.clone(), 2, CONNECTED); // establish + park the worker so statuses queue
    assert_eq!(notifier.entered().await.1, CONNECTED);

    coord.try_submit(ep.clone(), 2, status(true, Some(20))); // newer generation queued
    coord.try_submit(ep.clone(), 1, status(false, Some(10))); // STALE older gen -> must not win

    let rev = probe.revision();
    notifier.release(2);
    probe.settled(rev, 2).await;
    assert_eq!(
        notifier.kinds(),
        vec![CONNECTED, status(true, Some(20))],
        "the stale gen-1 OFFLINE never overwrote the gen-2 ONLINE"
    );
}

// =========================================================================================
// Capacity: a new endpoint is rejected while every domain is live; an evictable one is displaced.
// =========================================================================================

#[tokio::test]
async fn a_new_endpoint_is_rejected_when_every_domain_is_live() {
    let config = CoordinatorConfig {
        max_entries: 1,
        ..test_config()
    };
    let notifier = GatedNotifier::new(1024);
    let background = BackgroundTasks::new();
    let (coord, mut probe) = spawn_probed(&notifier, config, &background);
    let a = endpoint("aaaa");
    let b = endpoint("bbbb");

    let rev = probe.revision();
    coord.try_submit(a.clone(), 1, CONNECTED);
    probe.settled(rev, 1).await;

    coord.try_submit(b.clone(), 1, CONNECTED); // rejected: A is live
    let rev = probe.revision();
    coord.try_submit(a.clone(), 1, disconnected("bye"));
    probe.settled(rev, 2).await;

    assert_eq!(notifier.kinds(), vec![CONNECTED, disconnected("bye")]);
}

#[tokio::test]
async fn a_closed_domain_is_evicted_to_admit_a_new_endpoint_at_capacity() {
    let config = CoordinatorConfig {
        max_entries: 1,
        ..test_config()
    };
    let notifier = GatedNotifier::new(1024);
    let background = BackgroundTasks::new();
    let (coord, mut probe) = spawn_probed(&notifier, config, &background);
    let a = endpoint("aaaa");
    let b = endpoint("bbbb");

    let rev = probe.revision();
    coord.try_submit(a.clone(), 1, CONNECTED);
    probe.settled(rev, 1).await;
    let rev = probe.revision();
    coord.try_submit(a.clone(), 1, disconnected("bye")); // A now closed + quiescent + backlog 0
    probe.settled(rev, 2).await;

    let rev = probe.revision();
    coord.try_submit(b.clone(), 1, CONNECTED); // displaces the evictable A
    probe.settled(rev, 3).await;

    assert_eq!(
        notifier.delivered(),
        vec![
            (a.clone(), CONNECTED),
            (a, disconnected("bye")),
            (b, CONNECTED),
        ]
    );
}

// =========================================================================================
// In-flight/queued work blocks eviction (codex round-3 finding 2): a domain whose connect is
// in-flight (and disconnect still queued) is NOT evicted to admit a new endpoint.
// =========================================================================================

#[tokio::test]
async fn a_domain_with_in_flight_and_queued_work_is_not_evicted_under_capacity_pressure() {
    let config = CoordinatorConfig {
        max_entries: 1,
        ..test_config()
    };
    let notifier = GatedNotifier::new(0);
    let background = BackgroundTasks::new();
    let (coord, mut probe) = spawn_probed(&notifier, config, &background);
    let a = endpoint("aaaa");
    let b = endpoint("bbbb");

    // A's connect goes IN-FLIGHT first (so it is not coalesced by the later disconnect), then the
    // disconnect is QUEUED behind it.
    coord.try_submit(a.clone(), 1, CONNECTED);
    assert_eq!(notifier.entered().await.1, CONNECTED);
    coord.try_submit(a.clone(), 1, disconnected("bye"));

    coord.try_submit(b.clone(), 1, CONNECTED); // A has in-flight + queued work -> B rejected

    let rev = probe.revision();
    notifier.release(8);
    probe.settled(rev, 2).await;
    assert_eq!(
        notifier.delivered(),
        vec![(a.clone(), CONNECTED), (a, disconnected("bye"))],
        "B was rejected while A had in-flight/queued work"
    );
}

// =========================================================================================
// The eviction tombstone (codex round-4 finding 1): after A is evicted, a stale status cannot
// recreate it. Exercised at the `Shared` level for determinism.
// =========================================================================================

#[tokio::test(start_paused = true)]
async fn an_evicted_domain_is_not_recreated_by_a_stale_status() {
    let mut shared = Shared::new(CoordinatorConfig {
        max_entries: 1,
        ..test_config()
    });
    let now = Instant::now();

    // A connects at gen 2 then disconnects at gen 2 (closed, quiescent, backlog 0 once drained).
    shared.admit(endpoint("aaaa"), 2, CONNECTED, now);
    // Drain A's two events so backlog returns to 0.
    for _ in 0..4 {
        match shared.step(now) {
            Step::Deliver(d) => shared.commit_delivery(&d, true, now),
            Step::Progressed => {}
            Step::Idle { .. } => break,
        }
    }
    shared.admit(endpoint("aaaa"), 2, disconnected("bye"), now);
    for _ in 0..4 {
        match shared.step(now) {
            Step::Deliver(d) => shared.commit_delivery(&d, true, now),
            Step::Progressed => {}
            Step::Idle { .. } => break,
        }
    }
    assert!(
        shared
            .domains
            .get(&endpoint("aaaa"))
            .unwrap()
            .is_evictable()
    );

    // B connects, displacing the evictable A.
    assert!(shared.admit(endpoint("bbbb"), 1, CONNECTED, now));
    assert!(!shared.domains.contains_key(&endpoint("aaaa")), "A evicted");

    // A stale gen-1 status for the (now absent) A must be DROPPED, never recreating A.
    assert!(!shared.admit(endpoint("aaaa"), 1, status(true, Some(1)), now));
    assert!(
        !shared.domains.contains_key(&endpoint("aaaa")),
        "a stale status must not resurrect an evicted, cleanly-closed domain"
    );
}

// =========================================================================================
// Terminal state is never lost under structural saturation (codex round-4 findings 2 & 3): the
// FINAL barrier and FINAL status survive an alternating storm; the queue stays bounded (≤ 2/ep).
// =========================================================================================

#[tokio::test]
async fn structural_saturation_preserves_the_terminal_barrier_and_status_and_stays_bounded() {
    let notifier = GatedNotifier::new(0); // stall so the storm accumulates while the worker parks
    let background = BackgroundTasks::new();
    let (coord, mut probe) = spawn_probed(&notifier, test_config(), &background);
    let ep = endpoint("10001");

    // Establish + stall the worker on the first connect.
    coord.try_submit(ep.clone(), 1, CONNECTED);
    assert_eq!(notifier.entered().await.1, CONNECTED);

    // An alternating connect/disconnect/status storm while the worker is parked.
    for i in 0..500 {
        match i % 3 {
            0 => coord.try_submit(ep.clone(), 1, disconnected("d")),
            1 => coord.try_submit(ep.clone(), 1, CONNECTED),
            _ => coord.try_submit(ep.clone(), 1, status(i % 2 == 0, Some(i))),
        }
    }
    // Submit a definitive terminal state last: connect, then a final status.
    coord.try_submit(ep.clone(), 1, CONNECTED);
    coord.try_submit(ep.clone(), 1, status(true, Some(9999)));

    // The per-endpoint queue is bounded to ≤ 2 (one barrier + one post-barrier status), not 500+.
    let queue_len = coord.shared.lock().unwrap().queue.len();
    assert!(
        queue_len <= 2,
        "queue must stay bounded to ≤2 per endpoint, not grow with the storm (was {queue_len})"
    );

    // Release everything and wait for the worker to fully drain (settle to idle, nothing armed).
    let rev = probe.revision();
    notifier.release(1024);
    probe
        .wait_for(move |(r, _, armed)| r > rev && armed == 0)
        .await;

    // The FINAL status is delivered and is the terminal state; the FINAL barrier (a connect)
    // survived the storm and precedes it.
    let kinds = notifier.kinds();
    assert_eq!(
        kinds.last(),
        Some(&status(true, Some(9999))),
        "the final status is delivered and is the terminal state, never discarded by bounding"
    );
    assert!(
        kinds.iter().rev().skip(1).any(|k| k == &CONNECTED),
        "the final connect barrier survived the storm and precedes the final status"
    );
}

// =========================================================================================
// Fairness (codex round-4 finding 5): a DUE trailing status on an endpoint with no queued work is
// serviced BEFORE unrelated global queue work, so another endpoint's continuously-replenished
// queue cannot starve it. Tested at the `Shared::step` level for determinism.
// =========================================================================================

#[tokio::test(start_paused = true)]
async fn step_services_a_due_trailing_before_another_endpoints_queued_work() {
    let mut shared = Shared::new(test_config());
    let t0 = Instant::now();
    let a = endpoint("aaaa");
    let b = endpoint("bbbb");

    // A: a DUE trailing status, no queued work.
    let mut domain = Domain::new(t0);
    domain.current_generation = 1;
    domain.last_successful_status_send = Some(t0);
    domain.pending_status = Some(PendingStatus {
        online: true,
        observed_at: Some(2),
        generation: 1,
    });
    domain.trailing_deadline = Some(t0);
    shared.domains.insert(a.clone(), domain);
    shared.armed_trailings = 1;

    // B: queued structural work (would be `pop_first` before A if fairness did not intervene).
    shared.admit(b.clone(), 1, CONNECTED, t0);
    assert!(!shared.queue.is_empty());

    // `step` must service A's due trailing first, not B's queued connect.
    match shared.step(t0 + Duration::from_secs(1)) {
        Step::Deliver(delivery) => {
            assert_eq!(delivery.endpoint, a, "A's due trailing was serviced first");
            assert_eq!(delivery.notification, status(true, Some(2)));
        }
        _ => panic!("expected A's due trailing to be delivered before B's queued connect"),
    }
    // B's connect is still queued (not starved either — it is serviced next).
    assert!(!shared.queue.is_empty());
}

// =========================================================================================
// Cooldown is stamped on SUCCESS only (D3): a failed send does not consume the window.
// =========================================================================================

#[tokio::test]
async fn a_failed_send_does_not_consume_the_cooldown_window() {
    let notifier = GatedNotifier::new(1024);
    notifier.set_failing(true);
    let background = BackgroundTasks::new();
    let (coord, mut probe) = spawn_probed(&notifier, test_config(), &background);
    let ep = endpoint("10001");

    coord.try_submit(ep.clone(), 1, CONNECTED);
    coord.try_submit(ep.clone(), 1, status(false, Some(1)));
    // The connect delivery also "fails" (best-effort, not recorded) while failing=true; flip it
    // off after observing the status attempt.
    notifier.entered().await; // connect entered
    notifier.entered().await; // status entered (fails)
    assert!(notifier.delivered().is_empty());

    notifier.set_failing(false);
    let rev = probe.revision();
    coord.try_submit(ep.clone(), 1, status(true, Some(2)));
    probe.settled(rev, 1).await; // only the ONLINE is recorded (connect + OFFLINE failed)
    assert_eq!(notifier.kinds(), vec![status(true, Some(2))]);
}

// ---- Focused synchronous unit tests ------------------------------------------------------

#[tokio::test(start_paused = true)]
async fn commit_delivery_stamps_the_cooldown_on_success_and_does_not_retry_a_failure() {
    let mut shared = Shared::new(test_config());
    let now = Instant::now();
    let ep = endpoint("10001");
    let mut domain = Domain::new(now);
    domain.current_generation = 1;
    domain.backlog = 2;
    shared.domains.insert(ep.clone(), domain);
    let delivery = Admitted {
        endpoint: ep.clone(),
        generation: 1,
        notification: status(false, Some(3)),
    };

    // A FAILED status send: best-effort — backlog decremented, but NOT re-parked and no cooldown.
    shared.commit_delivery(&delivery, false, now);
    let d = shared.domains.get(&ep).unwrap();
    assert_eq!(d.backlog, 1);
    assert!(d.pending_status.is_none(), "a failed send is not re-parked");
    assert_eq!(shared.armed_trailings, 0);
    assert!(
        d.last_successful_status_send.is_none(),
        "no cooldown on failure"
    );

    // A SUCCESSFUL status send stamps the cooldown.
    shared.commit_delivery(&delivery, true, now);
    let d = shared.domains.get(&ep).unwrap();
    assert_eq!(d.backlog, 0);
    assert!(d.last_successful_status_send.is_some());
}

#[tokio::test(start_paused = true)]
async fn an_immediate_status_supersedes_a_due_pending_status() {
    let mut shared = Shared::new(test_config());
    let t0 = Instant::now();
    let ep = endpoint("10001");
    let mut domain = Domain::new(t0);
    domain.current_generation = 1;
    domain.backlog = 1;
    domain.last_successful_status_send = Some(t0);
    domain.pending_status = Some(PendingStatus {
        online: true,
        observed_at: Some(2),
        generation: 1,
    });
    domain.trailing_deadline = Some(t0);
    shared.domains.insert(ep.clone(), domain);
    shared.armed_trailings = 1;

    let now = t0 + Duration::from_secs(120);
    let delivery = shared.apply_one(
        Admitted {
            endpoint: ep.clone(),
            generation: 1,
            notification: status(false, Some(3)),
        },
        now,
    );

    assert_eq!(
        delivery.map(|d| d.notification),
        Some(status(false, Some(3)))
    );
    let domain = shared.domains.get(&ep).unwrap();
    assert!(domain.pending_status.is_none());
    assert!(domain.trailing_deadline.is_none());
    assert_eq!(
        shared.armed_trailings, 0,
        "the superseded trailing is disarmed"
    );
}

#[tokio::test(start_paused = true)]
async fn evict_expired_removes_only_closed_quiescent_backlog_free_idle_entries() {
    let mut shared = Shared::new(CoordinatorConfig {
        entry_ttl: Duration::from_secs(60),
        ..test_config()
    });
    let t0 = Instant::now();

    let mut idle = Domain::new(t0);
    idle.closed = true;
    shared.domains.insert(endpoint("idle"), idle);

    shared.domains.insert(endpoint("open"), Domain::new(t0));

    let mut pending = Domain::new(t0);
    pending.closed = true;
    pending.pending_status = Some(PendingStatus {
        online: true,
        observed_at: None,
        generation: 1,
    });
    pending.trailing_deadline = Some(t0 + Duration::from_secs(60));
    shared.domains.insert(endpoint("pending"), pending);

    let mut backlogged = Domain::new(t0);
    backlogged.closed = true;
    backlogged.backlog = 1;
    shared.domains.insert(endpoint("backlogged"), backlogged);

    tokio::time::advance(Duration::from_secs(120)).await;
    let now = Instant::now();
    let mut fresh = Domain::new(now);
    fresh.closed = true;
    shared.domains.insert(endpoint("fresh"), fresh);

    shared.evict_expired(now);

    assert!(!shared.domains.contains_key(&endpoint("idle")));
    assert!(shared.domains.contains_key(&endpoint("open")));
    assert!(shared.domains.contains_key(&endpoint("pending")));
    assert!(shared.domains.contains_key(&endpoint("backlogged")));
    assert!(shared.domains.contains_key(&endpoint("fresh")));
}

#[tokio::test(start_paused = true)]
async fn next_wakeup_schedules_ttl_eviction_so_an_idle_closed_domain_is_evicted_on_time() {
    // Round-4 finding 6: TTL eviction is scheduled (the park deadline includes the earliest
    // evictable domain's TTL expiry), driven through the real worker.
    let config = CoordinatorConfig {
        entry_ttl: Duration::from_secs(120),
        ..test_config()
    };
    let notifier = GatedNotifier::new(1024);
    let background = BackgroundTasks::new();
    let (coord, mut probe) = spawn_probed(&notifier, config, &background);
    let a = endpoint("aaaa");

    let rev = probe.revision();
    coord.try_submit(a.clone(), 1, CONNECTED);
    probe.settled(rev, 1).await;
    let rev = probe.revision();
    coord.try_submit(a.clone(), 1, disconnected("bye")); // A closed + quiescent + backlog 0
    probe.settled(rev, 2).await;
    assert!(coord.shared.lock().unwrap().domains.contains_key(&a));

    // The worker parked with a TTL-expiry deadline; advancing past the TTL wakes it and evicts A
    // WITHOUT any unrelated activity. Capture the revision BEFORE advancing (advance itself yields,
    // so the eviction park could otherwise publish before the capture).
    let rev = probe.revision();
    tokio::time::advance(Duration::from_secs(121)).await;
    probe.settled(rev, 2).await; // the TTL wakeup produced a fresh idle park
    assert!(
        !coord.shared.lock().unwrap().domains.contains_key(&a),
        "the idle closed domain was TTL-evicted on time, without unrelated activity"
    );
}

#[test]
fn step_evicts_an_expired_domain_before_unrelated_queued_work_so_ttl_is_never_starved() {
    // Round-5 defect 2: TTL eviction runs at the top of `step`, before popping the global queue, so
    // an expired domain is evicted even while another endpoint's queue is continuously replenished.
    let mut shared = Shared::new(CoordinatorConfig {
        entry_ttl: Duration::from_secs(60),
        ..test_config()
    });
    let t0 = Instant::now();
    let a = endpoint("aaaa");
    let b = endpoint("bbbb");

    // A: closed, quiescent, backlog 0, idle past its TTL.
    let mut domain = Domain::new(t0);
    domain.closed = true;
    shared.domains.insert(a.clone(), domain);
    // B: unrelated queued work.
    shared.admit(b.clone(), 1, CONNECTED, t0);
    assert!(!shared.queue.is_empty());

    // A single `step`, even with B's queue non-empty, evicts the expired A first.
    let _ = shared.step(t0 + Duration::from_secs(61));
    assert!(
        !shared.domains.contains_key(&a),
        "A was TTL-evicted despite B's queued work being available"
    );
}

#[test]
fn config_durations_are_normalised_so_deadlines_never_overflow() {
    // Round-5 defect 3: `Duration::MAX` config must be clamped (no `checked_add` overflow → no
    // spin / no throttle bypass).
    let shared = Shared::new(CoordinatorConfig {
        status_cooldown: Duration::MAX,
        entry_ttl: Duration::MAX,
        ..test_config()
    });
    assert!(shared.config.status_cooldown <= MAX_CONFIG_DURATION);
    assert!(shared.config.entry_ttl <= MAX_CONFIG_DURATION);
    // A representable TTL/cooldown means a schedulable (non-overflowing) deadline.
    let now = Instant::now();
    assert!(now.checked_add(shared.config.entry_ttl).is_some());
    assert!(now.checked_add(shared.config.status_cooldown).is_some());
}

#[test]
fn a_barrier_removes_the_queued_status_and_coalesces_the_tail_barrier() {
    let mut shared = Shared::new(test_config());
    let now = Instant::now();
    let ep = endpoint("10001");

    shared.admit(ep.clone(), 1, CONNECTED, now); // establish (queued barrier)
    shared.admit(ep.clone(), 1, status(false, Some(1)), now); // queued status
    shared.admit(ep.clone(), 1, disconnected("d"), now); // removes the status, coalesces the barrier
    shared.admit(ep.clone(), 1, CONNECTED, now); // coalesces the barrier again (latest wins)

    // The worker has not run: all four admissions coalesced into ONE queued barrier entry (the
    // latest, Connected) — the pre-barrier status was removed, the barriers coalesced in place.
    let notifs: Vec<_> = shared
        .queue
        .values()
        .map(|a| a.notification.clone())
        .collect();
    assert_eq!(notifs, vec![CONNECTED]);
    let domain = shared.domains.get(&ep).unwrap();
    assert_eq!(domain.backlog, 1);
    assert!(domain.queued_status.is_none());
}

#[test]
fn consecutive_statuses_coalesce_in_place_to_one_queued_entry() {
    let mut shared = Shared::new(test_config());
    let now = Instant::now();
    let ep = endpoint("10001");

    shared.admit(ep.clone(), 1, CONNECTED, now);
    shared.admit(ep.clone(), 1, status(false, Some(1)), now);
    shared.admit(ep.clone(), 1, status(true, Some(2)), now);
    shared.admit(ep.clone(), 1, status(false, Some(3)), now);

    // connect + one coalesced status entry.
    assert_eq!(shared.queue.len(), 2);
    let last = shared.queue.values().next_back().unwrap();
    assert_eq!(last.notification, status(false, Some(3)));
    assert_eq!(shared.domains.get(&ep).unwrap().backlog, 2);
}

// =========================================================================================
// Two-way fairness (codex round-6 defect 2): continuously-due trailing work cannot starve queued
// lifecycle work (nor the reverse) — `step` ALTERNATES between the two sources when both are ready.
// =========================================================================================

#[tokio::test(start_paused = true)]
async fn step_alternates_between_due_trailings_and_queued_work_so_neither_starves() {
    let mut shared = Shared::new(test_config());
    let t0 = Instant::now();
    let a = endpoint("aaaa");
    let b = endpoint("bbbb");
    let c = endpoint("cccc");

    // A reachable state: A and B each parked a status within their cooldown and its trailing deadline
    // has come due, and neither has queued work of its own.
    for (ep, observed_at) in [(&a, 1), (&b, 2)] {
        let mut domain = Domain::new(t0);
        domain.current_generation = 1;
        domain.pending_status = Some(PendingStatus {
            online: true,
            observed_at: Some(observed_at),
            generation: 1,
        });
        domain.trailing_deadline = Some(t0);
        shared.domains.insert(ep.clone(), domain);
    }
    shared.armed_trailings = 2;
    // C has queued structural work.
    shared.admit(c.clone(), 1, CONNECTED, t0);

    let now = t0 + Duration::from_secs(1);

    // step 1: a due trailing is served (the toggle starts on trailings).
    let first = match shared.step(now) {
        Step::Deliver(d) => d.endpoint,
        _ => panic!("expected a due trailing"),
    };
    assert!(first == a || first == b);

    // step 2: the toggle now prefers the queue — C's connect is served EVEN THOUGH another trailing is
    // still due, so a stream of due trailings cannot starve queued work.
    match shared.step(now) {
        Step::Deliver(d) => assert_eq!(d.endpoint, c, "C's queued connect is served, not starved"),
        _ => panic!("expected C's queued connect"),
    }

    // step 3: the remaining due trailing is served — the queue does not starve trailings either.
    match shared.step(now) {
        Step::Deliver(d) => assert!(
            d.endpoint == a || d.endpoint == b,
            "the remaining due trailing follows"
        ),
        _ => panic!("expected the remaining due trailing"),
    }
}
