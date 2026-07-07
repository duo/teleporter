//! Per-endpoint ordered, coalescing, bounded coordinator for OneBot endpoint lifecycle
//! notifications (connect / account-status / disconnect).
//!
//! # Why
//! The three notification kinds were previously three independent `BackgroundTasks::spawn` tasks
//! with no ordering: a slow connect notify could land AFTER a later disconnect, and a flap burst of
//! account-status transitions could strand the operator on a stale final state. This coordinator
//! serialises all three per endpoint so they land in wire order, coalesces flaps, drops a superseded
//! generation's unsent work, and bounds its state.
//!
//! # Design (see `.trellis/tasks/07-16-onebot-heartbeat-online-diagnostic/design.md` §4,
//! `research/codex-phase4-consult.md`, `research/codex-review-phase4a-round{1..5}.md`)
//!
//! ONE `Mutex<Shared>` is the whole admission structure; each method below documents its own contract.
//! Invariants (attacked across five adversarial `codex` review rounds):
//!
//! - **One admission order, one event at a time.** `try_submit` assigns a monotonic ordinal into a
//!   single `BTreeMap` (iterating in key order = per-endpoint admission order; cross-endpoint order is
//!   cosmetic). The worker pops the oldest event, `apply_one` commits its state, delivers it, then
//!   `commit_delivery` commits the outcome BEFORE the next event — so no later event mutates a domain
//!   before an earlier event's outcome commits, and the lock is never held across an unbounded batch.
//! - **Only a `Connected` creates a domain.** A status/disconnect for an untracked endpoint is dropped,
//!   so an evicted cleanly-closed domain is only recreated by a genuinely newer-generation connect.
//!   Production admits `Connected` inside the registry replacement critical section, with the
//!   registration id allocated under that same write lock; a delayed connect hook therefore cannot
//!   admit an older connect after a newer generation has closed. A durable tombstone would be
//!   unbounded state a rotating `X-Self-ID` could grow.
//! - **Generation fence at ADMISSION.** Any accepted event advances `Domain::highest_admitted` BEFORE
//!   any queue mutation; a strictly-older event is dropped at admission, so a stale barrier can never
//!   overwrite a newer queued barrier / erase a newer queued status. `current_generation` (at apply)
//!   additionally guards a parked/trailing status. A closed domain ignores statuses until a connect
//!   reopens it; a connect clears any parked/queued pre-connect status.
//! - **Bounded per endpoint WITHOUT dropping terminal state (≤ 2 queued entries).** One coalescible
//!   status (latest wins, gen-gated) + one coalescible barrier; a new barrier removes the endpoint's
//!   queued pre-barrier status and coalesces the queued barrier. An alternating storm cannot grow the
//!   queue, yet the FINAL status/barrier is never discarded. Distinct endpoints capped at `max_entries`.
//! - **Trailing-edge coalescing; best-effort delivery.** A within-cooldown status parks in one
//!   replaceable slot, flushed at the trailing edge; a newer status/generation/disconnect supersedes
//!   it. Delivery is best-effort (like connect/disconnect): a failed send is NOT re-attempted here —
//!   the Telegram sender already re-drives genuinely transient errors internally and surfaces only a
//!   definite `DeliveryFailed` (e.g. `PEER_ID_INVALID` — a resend would loop) or an ambiguous
//!   `DeliveryUnknown` (a resend could duplicate); a rare terminal miss is healed by the next transition.
//! - **Two-way fairness + TTL-scheduled, backlog-aware eviction.** When a due trailing AND queued work
//!   are both ready, `step` ALTERNATES between them, so neither a stream of due trailings nor a
//!   replenished queue can starve the other. `backlog` counts QUEUED **and IN-FLIGHT** work; a domain
//!   is evictable only when closed, quiescent, and `backlog == 0`; the park deadline includes the
//!   earliest evictable TTL expiry so eviction is on time. All config durations are clamped so
//!   `Instant::checked_add` cannot overflow; the worker yields on a work-budget so a replenished queue
//!   cannot monopolise the thread.
//! - **One worker (accepted tradeoff).** A single consumer awaits ≤1 send at a time — the ordering
//!   mechanism (an endpoint is never split across two consumers); the notifier bounds its own send.

use std::collections::{BTreeMap, HashMap};
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::sync::{Notify, watch};
use tokio::time::Instant;

use crate::app::effects::{EffectSinkError, OneBotLifecycleSink};
use crate::background::BackgroundTasks;
use crate::domain::Endpoint;

/// A single endpoint lifecycle notification, delivered in wire order per endpoint.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EndpointLifecycleNotification {
    /// The WS transport for the endpoint connected.
    Connected,
    /// The WS transport for the endpoint disconnected, with the close reason.
    Disconnected { reason: String },
    /// A heartbeat observed a KNOWN account online-state TRANSITION (account↔platform liveness).
    AccountStatus {
        online: bool,
        observed_at: Option<i64>,
    },
}

impl EndpointLifecycleNotification {
    fn is_connect(&self) -> bool {
        matches!(self, Self::Connected)
    }
}

/// The async sink the coordinator worker calls to actually push a notification (in production, a
/// Telegram control-chat send). Decoupled from `OneBotLifecycleSink` so the coordinator is unit
/// testable with a fake notifier.
pub trait EndpointLifecycleNotifier: Send + Sync + 'static {
    fn deliver<'a>(
        &'a self,
        endpoint: &'a Endpoint,
        notification: &'a EndpointLifecycleNotification,
    ) -> Pin<Box<dyn Future<Output = Result<(), EffectSinkError>> + Send + 'a>>;
}

/// Adapts the transport-facing async lifecycle sink to the coordinator worker's notifier contract.
///
/// Crate-private because sessions submit [`EndpointLifecycleNotification`] to the coordinator; only
/// the worker should call the potentially network-bound [`OneBotLifecycleSink`] methods.
pub(crate) struct LifecycleSinkNotifier<L> {
    lifecycle: L,
}

impl<L> LifecycleSinkNotifier<L> {
    pub(crate) fn new(lifecycle: L) -> Self {
        Self { lifecycle }
    }
}

impl<L> EndpointLifecycleNotifier for LifecycleSinkNotifier<L>
where
    L: OneBotLifecycleSink + Send + Sync + 'static,
{
    fn deliver<'a>(
        &'a self,
        endpoint: &'a Endpoint,
        notification: &'a EndpointLifecycleNotification,
    ) -> Pin<Box<dyn Future<Output = Result<(), EffectSinkError>> + Send + 'a>> {
        match notification {
            EndpointLifecycleNotification::Connected => self.lifecycle.endpoint_connected(endpoint),
            EndpointLifecycleNotification::Disconnected { reason } => {
                self.lifecycle.endpoint_disconnected(endpoint, reason)
            }
            EndpointLifecycleNotification::AccountStatus {
                online,
                observed_at,
            } => self
                .lifecycle
                .endpoint_account_status(endpoint, *online, *observed_at),
        }
    }
}

/// An upper bound every configured duration is clamped to, so `Instant::checked_add` can never
/// overflow (an unrepresentable deadline would otherwise be mishandled). One day dwarfs any sane
/// cooldown / TTL.
const MAX_CONFIG_DURATION: Duration = Duration::from_secs(24 * 60 * 60);

/// Tunables for the coordinator. Defaults keep zero new config (PRD R9): the cooldown is a dedicated
/// constant, and the bounds are generous relative to the tiny lifecycle-event volume.
#[derive(Debug, Clone, Copy)]
pub struct CoordinatorConfig {
    /// Minimum interval between account-status sends for one endpoint (trailing-edge coalescing).
    pub status_cooldown: Duration,
    /// A quiescent, closed, backlog-free entry idle for at least this long is evicted.
    pub entry_ttl: Duration,
    /// Hard cap on tracked endpoints, so a rotating `X-Self-ID` cannot grow state unbounded (R7).
    pub max_entries: usize,
}

impl Default for CoordinatorConfig {
    fn default() -> Self {
        Self {
            status_cooldown: Duration::from_secs(60),
            entry_ttl: Duration::from_secs(30 * 60),
            max_entries: 1024,
        }
    }
}

/// A submit handle to the coordinator worker. Cheap to clone (two `Arc`s); every session shares the
/// one worker via a clone. The worker lives until shutdown cancels it (it is spawned onto a tracked,
/// cancellable [`BackgroundTasks`]).
#[derive(Clone)]
pub struct EndpointLifecycleCoordinator {
    shared: Arc<Mutex<Shared>>,
    wake: Arc<Notify>,
}

/// One admitted lifecycle event; the ordinal (its `BTreeMap` key) records admission order.
#[derive(Clone)]
struct Admitted {
    endpoint: Endpoint,
    generation: u64,
    notification: EndpointLifecycleNotification,
}

/// A status transition parked for trailing-edge coalescing.
struct PendingStatus {
    online: bool,
    observed_at: Option<i64>,
    generation: u64,
}

/// Per-endpoint state, all under the single [`Shared`] mutex.
struct Domain {
    /// Highest generation ADMITTED (advanced on every accepted event, BEFORE any queue mutation). A
    /// strictly-older event is dropped at admission, so a stale barrier can never overwrite a newer
    /// queued barrier/status via coalescing. Distinct from [`Self::current_generation`], which tracks
    /// the highest APPLIED generation and lags admission.
    highest_admitted: u64,
    /// Highest generation APPLIED (advanced in `apply_one`, before the async delivery is attempted); a
    /// strictly-older event is dropped at apply, and it gates a parked/trailing status against a newer
    /// generation. Lags [`Self::highest_admitted`] (which advances at admission), never above it.
    current_generation: u64,
    /// Whether the endpoint's last APPLIED structural event was a `Disconnected`. A live (open) domain
    /// is not evictable; a closed domain ignores statuses.
    closed: bool,
    /// Count of this endpoint's events that are QUEUED or IN-FLIGHT (dispatched, outcome not yet
    /// committed). A domain with backlog is NOT evictable.
    backlog: usize,
    /// Ordinal of this endpoint's single coalescible QUEUED status entry, if any (in-place replaced by
    /// a later status; removed when a barrier supersedes it).
    queued_status: Option<u64>,
    /// Ordinal of this endpoint's single coalescible QUEUED barrier entry, if any (in-place replaced by
    /// a later barrier — the latest structural state wins).
    queued_barrier: Option<u64>,
    /// Instant of the last SUCCESSFUL account-status send (cooldown anchor, stamped on success only).
    last_successful_status_send: Option<Instant>,
    /// The single replaceable pending status awaiting the trailing edge.
    pending_status: Option<PendingStatus>,
    /// When the pending status should be flushed.
    trailing_deadline: Option<Instant>,
    /// Last time any event touched this entry (LRU + TTL eviction anchor).
    last_activity: Instant,
}

impl Domain {
    fn new(now: Instant) -> Self {
        Self {
            highest_admitted: 0,
            current_generation: 0,
            closed: false,
            backlog: 0,
            queued_status: None,
            queued_barrier: None,
            last_successful_status_send: None,
            pending_status: None,
            trailing_deadline: None,
            last_activity: now,
        }
    }

    fn is_quiescent(&self) -> bool {
        self.pending_status.is_none() && self.trailing_deadline.is_none()
    }

    /// Safe to evict: CLOSED, quiescent, and no queued-or-in-flight backlog.
    fn is_evictable(&self) -> bool {
        self.closed && self.is_quiescent() && self.backlog == 0
    }

    /// No queued event is waiting for this endpoint (so a due trailing status has nothing to be
    /// superseded by and may fire under the fairness rule).
    fn has_no_queued_work(&self) -> bool {
        self.queued_status.is_none() && self.queued_barrier.is_none()
    }
}

/// The next thing the worker should do, decided under the lock in [`Shared::step`].
enum Step {
    /// Deliver this (already state-committed) notification, then call [`Shared::commit_delivery`].
    Deliver(Admitted),
    /// A queued event was dropped or parked (no delivery); loop again immediately (no await).
    Progressed,
    /// Nothing ready; park until an admission or the given earliest deadline (trailing or TTL). The
    /// second field is the number of armed TRAILING deadlines (for the test probe — distinct from the
    /// TTL-eviction deadline, which also feeds the park but is not operator-visible "pending" work).
    Idle {
        deadline: Option<Instant>,
        armed_trailings: usize,
    },
}

/// The single mutex-guarded admission structure.
struct Shared {
    config: CoordinatorConfig,
    next_ordinal: u64,
    /// The single ordered event stream; iterated by ascending ordinal = admission order.
    queue: BTreeMap<u64, Admitted>,
    /// Per-endpoint delivery + capacity state.
    domains: HashMap<Endpoint, Domain>,
    /// Number of domains with an armed trailing deadline — a cheap guard so the fairness scan is
    /// skipped entirely when nothing is armed.
    armed_trailings: usize,
    /// Two-way fairness toggle: when a due trailing AND a queued event are both ready, alternate which
    /// one `step` serves, so neither source can starve the other.
    prefer_trailing: bool,
}

impl Shared {
    fn new(mut config: CoordinatorConfig) -> Self {
        // Clamp every configured duration to a representable upper bound so `Instant::checked_add`
        // cannot overflow (a hostile `Duration::MAX` would otherwise mis-schedule a deadline).
        config.status_cooldown = config.status_cooldown.min(MAX_CONFIG_DURATION);
        config.entry_ttl = config.entry_ttl.min(MAX_CONFIG_DURATION);
        Self {
            config,
            next_ordinal: 0,
            queue: BTreeMap::new(),
            domains: HashMap::new(),
            armed_trailings: 0,
            prefer_trailing: true,
        }
    }

    // ---- trailing-deadline bookkeeping (keeps `armed_trailings` exact) ------------------------

    fn arm_trailing(domain: &mut Domain, armed: &mut usize, deadline: Instant) {
        if domain.trailing_deadline.is_none() {
            *armed += 1;
        }
        domain.trailing_deadline = Some(deadline);
    }

    fn disarm_trailing(domain: &mut Domain, armed: &mut usize) {
        if domain.trailing_deadline.take().is_some() {
            *armed -= 1;
        }
    }

    /// Clear a domain's parked status + trailing timer (a barrier / newer immediate status supersedes).
    fn clear_pending(domain: &mut Domain, armed: &mut usize) {
        domain.pending_status = None;
        Self::disarm_trailing(domain, armed);
    }

    // ---- admission (called under the lock from `try_submit`) ---------------------------------

    /// Admit an event. Returns whether the worker should be woken.
    fn admit(
        &mut self,
        endpoint: Endpoint,
        generation: u64,
        notification: EndpointLifecycleNotification,
        now: Instant,
    ) -> bool {
        if !self.domains.contains_key(&endpoint) {
            // ONLY a Connected may create a domain. A status/disconnect for an untracked endpoint is
            // dropped, so an evicted (cleanly-closed) domain cannot be resurrected by a stale event.
            if !notification.is_connect() {
                return false;
            }
            if self.domains.len() >= self.config.max_entries && !self.evict_one_for_capacity() {
                log::warn!(
                    "endpoint lifecycle coordinator at capacity ({}); rejected new endpoint {}",
                    self.config.max_entries,
                    endpoint,
                );
                return false;
            }
            self.domains.insert(endpoint.clone(), Domain::new(now));
        }

        // Admission generation fence, applied BEFORE any queue mutation: drop a strictly-older event so
        // a stale barrier can never overwrite a newer queued barrier/status through coalescing. Any
        // accepted event advances the fence.
        {
            let domain = self
                .domains
                .get_mut(&endpoint)
                .expect("domain present above");
            if generation < domain.highest_admitted {
                return false;
            }
            domain.highest_admitted = generation;
        }

        match notification {
            EndpointLifecycleNotification::AccountStatus {
                online,
                observed_at,
            } => self.admit_status(endpoint, generation, online, observed_at),
            barrier => self.admit_barrier(endpoint, generation, barrier),
        }
    }

    /// Admit a status: coalesce in place with the endpoint's queued status (latest wins, gen-gated) —
    /// never grows the queue past one status entry.
    fn admit_status(
        &mut self,
        endpoint: Endpoint,
        generation: u64,
        online: bool,
        observed_at: Option<i64>,
    ) -> bool {
        if let Some(ordinal) = self.domains.get(&endpoint).and_then(|d| d.queued_status) {
            match self.queue.get_mut(&ordinal) {
                Some(existing) if generation >= existing.generation => {
                    existing.generation = generation;
                    existing.notification = EndpointLifecycleNotification::AccountStatus {
                        online,
                        observed_at,
                    };
                    return true;
                }
                Some(_) => return false, // stale: incoming generation < queued status — drop.
                None => {
                    if let Some(domain) = self.domains.get_mut(&endpoint) {
                        domain.queued_status = None; // dangling anchor — fall through to a fresh insert.
                    }
                }
            }
        }
        let ordinal = self.push(
            endpoint.clone(),
            generation,
            EndpointLifecycleNotification::AccountStatus {
                online,
                observed_at,
            },
        );
        if let Some(domain) = self.domains.get_mut(&endpoint) {
            domain.queued_status = Some(ordinal);
            domain.backlog += 1;
        }
        true
    }

    /// Admit a barrier: it invalidates the endpoint's queued (pre-barrier) status, and coalesces with
    /// any queued barrier (keeping the latest structural state) — so per endpoint at most one barrier
    /// entry and one (post-barrier) status entry are ever queued.
    fn admit_barrier(
        &mut self,
        endpoint: Endpoint,
        generation: u64,
        barrier: EndpointLifecycleNotification,
    ) -> bool {
        // Remove the queued pre-barrier status (a connect/disconnect supersedes an unsent status).
        if let Some(ordinal) = self.domains.get(&endpoint).and_then(|d| d.queued_status) {
            self.queue.remove(&ordinal);
            if let Some(domain) = self.domains.get_mut(&endpoint) {
                domain.queued_status = None;
                domain.backlog = domain.backlog.saturating_sub(1);
            }
        }
        // Coalesce with a queued barrier (latest structural state wins).
        if let Some(ordinal) = self.domains.get(&endpoint).and_then(|d| d.queued_barrier)
            && let Some(existing) = self.queue.get_mut(&ordinal)
        {
            existing.generation = generation;
            existing.notification = barrier;
            return true;
        }
        let ordinal = self.push(endpoint.clone(), generation, barrier);
        if let Some(domain) = self.domains.get_mut(&endpoint) {
            domain.queued_barrier = Some(ordinal);
            domain.backlog += 1;
        }
        true
    }

    fn push(
        &mut self,
        endpoint: Endpoint,
        generation: u64,
        notification: EndpointLifecycleNotification,
    ) -> u64 {
        let ordinal = self.next_ordinal;
        self.next_ordinal += 1;
        self.queue.insert(
            ordinal,
            Admitted {
                endpoint,
                generation,
                notification,
            },
        );
        ordinal
    }

    // ---- worker step machine (called under the lock from `run`) ------------------------------

    fn step(&mut self, now: Instant) -> Step {
        // TTL eviction is serviced BEFORE queue work, so an idle closed domain is evicted on time even
        // while another endpoint's queue is continuously replenished (never reaching the empty branch).
        self.evict_expired(now);

        // Two-way fairness between due trailing statuses and the global queue. When BOTH are
        // ready, alternate (a `prefer_trailing` toggle) so neither source can starve the other — a
        // stream of due retries cannot monopolise the worker any more than a replenished queue can.
        // (`armed_trailings` guards the O(domains) trailing scan so it is O(1) when nothing is armed.)
        let trailing_endpoint = (self.armed_trailings > 0)
            .then(|| self.find_due_trailing_endpoint(now))
            .flatten();
        let queue_ready = !self.queue.is_empty();
        let serve_trailing = match (&trailing_endpoint, queue_ready) {
            (Some(_), true) => {
                let take_it = self.prefer_trailing;
                self.prefer_trailing = !self.prefer_trailing;
                take_it
            }
            (Some(_), false) => true,
            (None, _) => false,
        };

        if serve_trailing
            && let Some(endpoint) = trailing_endpoint
            && let Some(delivery) = self.take_trailing(endpoint, now)
        {
            return Step::Deliver(delivery);
        }
        if let Some((ordinal, event)) = self.queue.pop_first() {
            self.clear_anchor(&event.endpoint, ordinal);
            match self.apply_one(event, now) {
                Some(delivery) => Step::Deliver(delivery),
                None => Step::Progressed,
            }
        } else {
            Step::Idle {
                deadline: self.next_wakeup(),
                armed_trailings: self.armed_trailings,
            }
        }
    }

    fn clear_anchor(&mut self, endpoint: &Endpoint, ordinal: u64) {
        if let Some(domain) = self.domains.get_mut(endpoint) {
            if domain.queued_status == Some(ordinal) {
                domain.queued_status = None;
            }
            if domain.queued_barrier == Some(ordinal) {
                domain.queued_barrier = None;
            }
        }
    }

    /// Apply one popped event. Returns `Some(delivery)` to send now (backlog kept as in-flight), or
    /// `None` when dropped or parked (backlog decremented here).
    fn apply_one(&mut self, event: Admitted, now: Instant) -> Option<Admitted> {
        let cooldown = self.config.status_cooldown;
        let armed = &mut self.armed_trailings;
        let Admitted {
            endpoint,
            generation,
            notification,
        } = event;
        // Defensive: admission created the domain and it is not evicted while backlog > 0.
        let domain = self.domains.get_mut(&endpoint)?;

        if generation < domain.current_generation {
            domain.backlog = domain.backlog.saturating_sub(1);
            return None;
        }
        domain.current_generation = generation;
        domain.last_activity = now;

        match notification {
            EndpointLifecycleNotification::Connected => {
                domain.closed = false;
                Self::clear_pending(domain, armed); // a (re)connect resets the account baseline.
                Some(Admitted {
                    endpoint,
                    generation,
                    notification: EndpointLifecycleNotification::Connected,
                })
            }
            EndpointLifecycleNotification::Disconnected { reason } => {
                domain.closed = true;
                Self::clear_pending(domain, armed);
                Some(Admitted {
                    endpoint,
                    generation,
                    notification: EndpointLifecycleNotification::Disconnected { reason },
                })
            }
            EndpointLifecycleNotification::AccountStatus {
                online,
                observed_at,
            } => {
                if domain.closed {
                    domain.backlog = domain.backlog.saturating_sub(1);
                    return None; // ignore a racing late heartbeat after the disconnect.
                }
                let within_cooldown = domain
                    .last_successful_status_send
                    .is_some_and(|last| now.duration_since(last) < cooldown);
                if within_cooldown {
                    domain.pending_status = Some(PendingStatus {
                        online,
                        observed_at,
                        generation,
                    });
                    let deadline = domain
                        .last_successful_status_send
                        .and_then(|last| last.checked_add(cooldown))
                        .unwrap_or(now);
                    Self::arm_trailing(domain, armed, deadline);
                    domain.backlog = domain.backlog.saturating_sub(1);
                    None
                } else {
                    Self::clear_pending(domain, armed); // immediate supersedes any parked status.
                    Some(Admitted {
                        endpoint,
                        generation,
                        notification: EndpointLifecycleNotification::AccountStatus {
                            online,
                            observed_at,
                        },
                    })
                }
            }
        }
    }

    /// Take the earliest DUE, open, non-stale trailing status whose endpoint has NO queued work, as an
    /// in-flight delivery. The no-queued-work condition means no same-endpoint barrier is pending to
    /// supersede it, so it is safe to fire ahead of unrelated queue work.
    fn find_due_trailing_endpoint(&self, now: Instant) -> Option<Endpoint> {
        self.domains
            .iter()
            .filter(|(_, domain)| {
                !domain.closed
                    && domain.has_no_queued_work()
                    && domain.pending_status.is_some()
                    && domain
                        .trailing_deadline
                        .is_some_and(|deadline| deadline <= now)
            })
            .min_by_key(|(_, domain)| domain.trailing_deadline.expect("filtered to Some"))
            .map(|(endpoint, _)| endpoint.clone())
    }

    /// Take `endpoint`'s due trailing status as an in-flight delivery (see [`Self::find_due_trailing_endpoint`]).
    fn take_trailing(&mut self, endpoint: Endpoint, now: Instant) -> Option<Admitted> {
        let armed = &mut self.armed_trailings;
        let domain = self.domains.get_mut(&endpoint)?;
        Self::disarm_trailing(domain, armed);
        let pending = domain.pending_status.take()?;
        if pending.generation < domain.current_generation {
            return None; // stale — dropped.
        }
        domain.backlog += 1; // in-flight until committed.
        domain.last_activity = now;
        Some(Admitted {
            endpoint,
            generation: pending.generation,
            notification: EndpointLifecycleNotification::AccountStatus {
                online: pending.online,
                observed_at: pending.observed_at,
            },
        })
    }

    /// Commit a delivery's outcome: decrement its in-flight backlog, and stamp the cooldown on a
    /// SUCCESSFUL status send. Delivery is best-effort: a failed send is NOT re-attempted here. The
    /// Telegram sender already re-drives genuinely transient errors internally and surfaces only a
    /// DEFINITE non-delivery (`DeliveryFailed`, e.g. `PEER_ID_INVALID`) or an AMBIGUOUS one
    /// (`DeliveryUnknown`, which may already have been delivered) — neither is safe to blindly re-send
    /// at this layer (a permanent error would loop, an unknown one could duplicate). A rare terminal
    /// miss is healed by the next transition, exactly like the best-effort connect/disconnect notifies.
    fn commit_delivery(&mut self, delivery: &Admitted, sent_ok: bool, now: Instant) {
        let Some(domain) = self.domains.get_mut(&delivery.endpoint) else {
            return;
        };
        domain.backlog = domain.backlog.saturating_sub(1);

        if sent_ok
            && matches!(
                delivery.notification,
                EndpointLifecycleNotification::AccountStatus { .. }
            )
        {
            domain.last_successful_status_send = Some(now);
            domain.last_activity = now;
        }
    }

    // ---- eviction ----------------------------------------------------------------------------

    fn evict_expired(&mut self, now: Instant) {
        let ttl = self.config.entry_ttl;
        self.domains.retain(|_, domain| {
            !(domain.is_evictable() && now.duration_since(domain.last_activity) >= ttl)
        });
    }

    fn evict_one_for_capacity(&mut self) -> bool {
        let victim = self
            .domains
            .iter()
            .filter(|(_, domain)| domain.is_evictable())
            .min_by_key(|(_, domain)| domain.last_activity)
            .map(|(endpoint, _)| endpoint.clone());
        match victim {
            Some(endpoint) => {
                self.domains.remove(&endpoint);
                true
            }
            None => false,
        }
    }

    /// The worker's next park deadline: the earliest of any armed trailing deadline and the earliest
    /// evictable domain's TTL expiry (so an idle closed domain is evicted on time).
    fn next_wakeup(&self) -> Option<Instant> {
        let ttl = self.config.entry_ttl;
        self.domains
            .values()
            .filter_map(|domain| {
                let trailing = domain.trailing_deadline;
                // An unrepresentable TTL expiry (impossible after config clamping) yields NO deadline —
                // never `now`, which would spin the worker sleeping until an already-due instant.
                let ttl_expiry = if domain.is_evictable() {
                    domain.last_activity.checked_add(ttl)
                } else {
                    None
                };
                match (trailing, ttl_expiry) {
                    (Some(a), Some(b)) => Some(a.min(b)),
                    (Some(a), None) => Some(a),
                    (None, Some(b)) => Some(b),
                    (None, None) => None,
                }
            })
            .min()
    }
}

impl EndpointLifecycleCoordinator {
    /// Spawn the coordinator worker onto `background` (so shutdown cancels it) and return a submit
    /// handle. The worker runs until shutdown cancels it.
    pub fn spawn<N>(
        notifier: Arc<N>,
        config: CoordinatorConfig,
        background: &BackgroundTasks,
    ) -> Self
    where
        N: EndpointLifecycleNotifier,
    {
        Self::assemble(notifier, config, background, None)
    }

    fn assemble<N>(
        notifier: Arc<N>,
        config: CoordinatorConfig,
        background: &BackgroundTasks,
        rest_tx: Option<watch::Sender<RestSnapshot>>,
    ) -> Self
    where
        N: EndpointLifecycleNotifier,
    {
        let shared = Arc::new(Mutex::new(Shared::new(config)));
        let wake = Arc::new(Notify::new());
        let worker = Worker {
            notifier,
            shared: shared.clone(),
            wake: wake.clone(),
            rest_tx,
        };
        background.spawn(worker.run());
        Self { shared, wake }
    }

    /// Admit a lifecycle notification for `endpoint` at `generation`. SYNCHRONOUS and non-blocking: a
    /// short mutex section, safe to call from the demux/read task (§6.1). Never awaits.
    pub fn try_submit(
        &self,
        endpoint: Endpoint,
        generation: u64,
        notification: EndpointLifecycleNotification,
    ) {
        let should_wake = {
            let mut shared = self.shared.lock().expect("coordinator mutex poisoned");
            shared.admit(endpoint, generation, notification, Instant::now())
        };
        if should_wake {
            self.wake.notify_one();
        }
    }

    #[cfg(test)]
    pub(crate) fn shares_worker_with(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.shared, &other.shared) && Arc::ptr_eq(&self.wake, &other.wake)
    }
}

/// The single consumer. Owns the async delivery loop; all synchronous state lives behind
/// [`Worker::shared`].
struct Worker<N> {
    notifier: Arc<N>,
    shared: Arc<Mutex<Shared>>,
    wake: Arc<Notify>,
    /// Test-only handshake: `(park revision, cumulative successful deliveries, earliest deadline)`,
    /// republished each time the worker parks. The monotonic revision lets a test wait for a park that
    /// happened AFTER its action. `None` in production.
    rest_tx: Option<watch::Sender<RestSnapshot>>,
}

impl<N> Worker<N>
where
    N: EndpointLifecycleNotifier,
{
    async fn run(self) {
        let mut delivered_total: usize = 0;
        let mut revision: u64 = 0;
        // Cooperative work budget: after this many consecutive non-idle iterations without a
        // guaranteed suspension, yield so the runtime can poll other tasks (incl. the cancellation
        // future) — a `Deliver` whose send resolves immediately and a `Progressed` do not suspend, so a
        // continuously-replenished queue could otherwise monopolise the thread.
        const WORK_BUDGET: u32 = 128;
        let mut budget = WORK_BUDGET;
        loop {
            let step = {
                let mut shared = self.shared.lock().expect("coordinator mutex poisoned");
                shared.step(Instant::now())
            };
            match step {
                Step::Deliver(delivery) => {
                    let sent_ok = self
                        .deliver(&delivery.endpoint, &delivery.notification)
                        .await;
                    {
                        let mut shared = self.shared.lock().expect("coordinator mutex poisoned");
                        shared.commit_delivery(&delivery, sent_ok, Instant::now());
                    }
                    if sent_ok {
                        delivered_total += 1;
                    }
                    budget -= 1;
                }
                Step::Progressed => {
                    budget -= 1;
                }
                Step::Idle {
                    deadline,
                    armed_trailings,
                } => {
                    revision += 1;
                    if let Some(rest_tx) = &self.rest_tx {
                        let _ = rest_tx.send((revision, delivered_total, armed_trailings));
                    }
                    budget = WORK_BUDGET; // parking is a guaranteed suspension; reset the budget.
                    tokio::select! {
                        () = self.wake.notified() => {}
                        () = sleep_until_opt(deadline) => {}
                    }
                }
            }
            if budget == 0 {
                budget = WORK_BUDGET;
                tokio::task::yield_now().await;
            }
        }
    }

    async fn deliver(
        &self,
        endpoint: &Endpoint,
        notification: &EndpointLifecycleNotification,
    ) -> bool {
        match self.notifier.deliver(endpoint, notification).await {
            Ok(()) => true,
            Err(error) => {
                log::warn!(
                    "endpoint lifecycle notify failed for {endpoint}: {}",
                    error.message
                );
                false
            }
        }
    }
}

/// The worker's resting snapshot published to the test probe: `(park revision, cumulative successful
/// deliveries, armed trailing-deadline count)`. A tuple so the unused-in-production fields raise no
/// dead-code lint.
type RestSnapshot = (u64, usize, usize);

/// Sleep until `deadline`, or never when there is no deadline.
async fn sleep_until_opt(deadline: Option<Instant>) {
    match deadline {
        Some(deadline) => tokio::time::sleep_until(deadline).await,
        None => std::future::pending::<()>().await,
    }
}

#[cfg(test)]
#[path = "endpoint_lifecycle_coordinator_tests.rs"]
mod tests;
