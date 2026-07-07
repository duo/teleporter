//! Admission control for first-contact chat keys.
//!
//! Every remote event resolves its lane key by upserting the chat BEFORE any policy check, so a
//! chat key never seen before durably mints a `remote_peer` + `remote_chat` row pair AND a
//! delivery lane. Organic traffic creates new chats rarely (a new group, a first DM); an
//! authenticated-but-misbehaving OneBot peer can mint them at wire speed — permanent DB growth
//! and unbounded lane fan-out. New-key creation is therefore rate limited with a token bucket.
//! Chats already in the store are NEVER charged, so a restart (which clears no DB state) does not
//! eat into the budget, and a denied first contact only skips that chat's message — known chats
//! keep flowing.
//!
//! The bucket is deliberately GLOBAL, not per endpoint: endpoint identity comes from the
//! handshake's `X-Self-ID`, which the peer can rotate freely under the same bearer credential —
//! per-endpoint buckets would hand a fresh burst to every rotated identity (and grow a bucket map
//! without bound). One process-wide budget is unbypassable by identity rotation, and the handful
//! of legitimate endpoints share far more headroom than they need.

use std::collections::HashMap;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use crate::domain::RemoteChatKey;

/// Sustained rate: one brand-new chat key per two seconds, process-wide.
const NEW_CHAT_REFILL_PER_SECOND: f64 = 0.5;
/// Burst headroom: a first run against a fresh database may legitimately surface dozens of
/// unseen chats at once.
const NEW_CHAT_BURST: f64 = 60.0;

/// How long a charged key is remembered so overlapping resolutions of the SAME first contact
/// (e.g. the old and new routers racing during a reconnect) charge only one token. Entries expire
/// opportunistically on each admit; inserts happen at most at the bucket's own rate, so the map
/// stays bounded (~burst-sized) without a sweeper.
const RECENT_CHARGE_TTL: Duration = Duration::from_secs(60);

/// Outcome of a first-contact admission check.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NewChatDecision {
    Admitted,
    /// The process-wide bucket is empty — drop this first contact; retry arrives with refill.
    RateLimited,
}

/// Process-wide token bucket gating the creation of never-before-seen chat keys. One instance is
/// shared by the message and event pipelines so both draw from the same budget.
pub struct NewChatAdmission {
    /// Bucket state AND the recently-charged map under ONE lock: the dedup check, the token
    /// charge, and the recently-charged insert must be atomic, or two concurrent resolutions of
    /// the same first contact (reconnect churn) both miss the map and each burn a token.
    inner: Mutex<Inner>,
    /// Latched OFF the hot lock: the size gate runs for every key before the store probe, so it
    /// must not contend on `inner`.
    oversized_logged: AtomicBool,
    burst: f64,
    refill_per_second: f64,
}

struct Inner {
    tokens: f64,
    last_refill: Option<Instant>,
    /// One WARN per exhaustion episode: armed on the first denial, cleared by the next success.
    exhaustion_logged: bool,
    /// Recently charged keys (see [`RECENT_CHARGE_TTL`]).
    recently_charged: HashMap<RemoteChatKey, Instant>,
}

impl NewChatAdmission {
    pub fn new() -> Self {
        Self::with_limits(NEW_CHAT_BURST, NEW_CHAT_REFILL_PER_SECOND)
    }

    /// Explicit limits for tests that need to drive denial deterministically.
    pub fn with_limits(burst: f64, refill_per_second: f64) -> Self {
        Self {
            inner: Mutex::new(Inner {
                tokens: burst,
                last_refill: None,
                exhaustion_logged: false,
                recently_charged: HashMap::new(),
            }),
            oversized_logged: AtomicBool::new(false),
            burst,
            refill_per_second,
        }
    }

    /// Cheap pre-check the resolvers run on a store MISS, BEFORE charging a rate token, so a flood
    /// of oversized keys does not drain the bucket on doomed mints. This is an OPTIMIZATION and a
    /// telemetry signal only — the authoritative cap lives at the store write chokepoints
    /// ([`crate::domain::RemoteChatKey::within_persistable_size`]), which every writer (resolvers
    /// AND profile refresh) funnels through. Deliberately NOT run before the existence probe: a
    /// legacy chat stored before the cap must still resolve, so known keys are never re-gated.
    /// Returns `false` (reject) on violation.
    pub fn key_within_size_limit(&self, chat_key: &RemoteChatKey) -> bool {
        if chat_key.within_persistable_size() {
            return true;
        }
        if !self.oversized_logged.swap(true, Ordering::Relaxed) {
            log::warn!(
                "first-contact chat key rejected: a key component exceeds the persistence cap \
                 (endpoint id {}, remote id {} bytes) — a peer is sending fabricated or corrupted \
                 ids; further oversized keys are dropped silently",
                chat_key.endpoint.login_user_id.len(),
                chat_key.remote_id.len(),
            );
        }
        false
    }

    /// Charge one token for creating `chat_key`. Only call for keys the store does not know yet
    /// AND that already passed [`Self::key_within_size_limit`].
    pub fn admit(&self, chat_key: &RemoteChatKey) -> NewChatDecision {
        self.admit_at(chat_key, Instant::now())
    }

    fn admit_at(&self, chat_key: &RemoteChatKey, now: Instant) -> NewChatDecision {
        // One lock across dedup-check + charge + insert so overlapping resolutions of the same
        // first contact (reconnect churn: the draining old router and the fresh one both probe
        // before the winner's upsert commits) charge exactly one token between them.
        let mut inner = self.inner.lock().unwrap();
        inner
            .recently_charged
            .retain(|_, at| now.saturating_duration_since(*at) < RECENT_CHARGE_TTL);
        if inner.recently_charged.contains_key(chat_key) {
            return NewChatDecision::Admitted;
        }

        let elapsed = inner
            .last_refill
            .map(|at| now.saturating_duration_since(at).as_secs_f64())
            .unwrap_or(0.0);
        inner.tokens = (inner.tokens + elapsed * self.refill_per_second).min(self.burst);
        inner.last_refill = Some(now);
        if inner.tokens >= 1.0 {
            inner.tokens -= 1.0;
            inner.exhaustion_logged = false;
            inner.recently_charged.insert(chat_key.clone(), now);
            return NewChatDecision::Admitted;
        }
        if !inner.exhaustion_logged {
            inner.exhaustion_logged = true;
            log::warn!(
                "new-chat admission exhausted (last from endpoint {}): unseen chat keys are being \
                 minted faster than {}/s (burst {}); first-contact chats are dropped until the \
                 bucket refills (known chats are unaffected)",
                chat_key.endpoint,
                self.refill_per_second,
                self.burst,
            );
        }
        NewChatDecision::RateLimited
    }
}

impl Default for NewChatAdmission {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use super::{NewChatAdmission, NewChatDecision};
    use crate::domain::{Endpoint, ImType, PeerType, RemoteChatKey};

    fn key(endpoint_id: &str, remote_id: &str) -> RemoteChatKey {
        RemoteChatKey::new(
            Endpoint::new(ImType::Qq, endpoint_id),
            PeerType::Group,
            remote_id,
        )
    }

    #[test]
    fn burst_drains_then_denies_and_refills_over_time() {
        let admission = NewChatAdmission::with_limits(2.0, 1.0);
        let t0 = Instant::now();
        assert_eq!(
            admission.admit_at(&key("a", "1"), t0),
            NewChatDecision::Admitted
        );
        assert_eq!(
            admission.admit_at(&key("a", "2"), t0),
            NewChatDecision::Admitted
        );
        assert_eq!(
            admission.admit_at(&key("a", "3"), t0),
            NewChatDecision::RateLimited,
            "burst exhausted"
        );
        assert_eq!(
            admission.admit_at(&key("a", "3"), t0 + Duration::from_secs(1)),
            NewChatDecision::Admitted,
            "one token refills per second"
        );
    }

    #[test]
    fn bucket_is_global_so_identity_rotation_gains_nothing() {
        let admission = NewChatAdmission::with_limits(1.0, 0.0);
        let t0 = Instant::now();
        assert_eq!(
            admission.admit_at(&key("a", "1"), t0),
            NewChatDecision::Admitted
        );
        assert_eq!(
            admission.admit_at(&key("rotated-self-id", "2"), t0),
            NewChatDecision::RateLimited,
            "a fresh X-Self-ID must not mint a fresh bucket"
        );
    }

    #[test]
    fn overlapping_resolutions_of_one_key_charge_a_single_token() {
        let admission = NewChatAdmission::with_limits(1.0, 0.0);
        let t0 = Instant::now();
        assert_eq!(
            admission.admit_at(&key("a", "1"), t0),
            NewChatDecision::Admitted
        );
        // The same key racing through a second resolution is admitted without a charge...
        assert_eq!(
            admission.admit_at(&key("a", "1"), t0),
            NewChatDecision::Admitted
        );
        // ...while a different key still sees the empty bucket.
        assert_eq!(
            admission.admit_at(&key("a", "2"), t0),
            NewChatDecision::RateLimited
        );
    }

    #[test]
    fn size_gate_rejects_oversized_components_and_passes_normal_keys() {
        let admission = NewChatAdmission::with_limits(1.0, 0.0);
        // A normal key passes.
        assert!(admission.key_within_size_limit(&key("a", "1")));
        // An oversized remote id is rejected...
        assert!(!admission.key_within_size_limit(&key("a", &"x".repeat(300))));
        // ...and so is an oversized endpoint id (the rotating X-Self-ID is also persisted).
        assert!(!admission.key_within_size_limit(&key(&"e".repeat(300), "1")));
        // The gate never touches the token bucket.
        assert_eq!(
            admission.admit_at(&key("a", "1"), Instant::now()),
            NewChatDecision::Admitted
        );
    }

    #[test]
    fn refill_never_exceeds_burst() {
        let admission = NewChatAdmission::with_limits(2.0, 1.0);
        let t0 = Instant::now();
        let later = t0 + Duration::from_secs(3600);
        assert_eq!(
            admission.admit_at(&key("a", "1"), later),
            NewChatDecision::Admitted
        );
        assert_eq!(
            admission.admit_at(&key("a", "2"), later),
            NewChatDecision::Admitted
        );
        assert_eq!(
            admission.admit_at(&key("a", "3"), later),
            NewChatDecision::RateLimited
        );
    }
}
