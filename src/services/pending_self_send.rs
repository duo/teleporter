use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use crate::domain::RemoteChatId;

/// How long a recorded self-send stays eligible to suppress its echo. The platform echo of a
/// relayed message (WeChat `message_sent`) normally returns within a second or two even over the
/// high-latency proxy link, so the entry only needs to outlive one send->echo round trip. Kept
/// short so that, in the rare case the echo never arrives (e.g. a non-echoing endpoint or a dropped
/// `DeliveryUnknown` send), the entry just expires harmlessly and is reclaimed by the sweep a later
/// `record` runs while it holds the lock.
const DEFAULT_TTL: Duration = Duration::from_secs(20);

/// In-memory guard that suppresses the platform ECHO of a message THIS bridge just relayed
/// (telegram -> remote), keyed by the remote-assigned message id.
///
/// Why this exists — and why an id, not a content fingerprint: WeChat reports the account's own
/// outgoing messages (including ones we posted via telegram -> remote) as a `message_sent` event,
/// normalized identically to an inbound message. The durable dedup in `remote_to_telegram` checks
/// whether a `message_mapping` row already exists for the echo's remote message id; that mapping is
/// the RIGHT key, but it is written only AFTER `send_msg` returns and the pipeline effects run, on a
/// DIFFERENT lane from the echo. The echo's dedup READ can execute before that cross-lane WRITE
/// commits (`mapping_found=false`), so the echo slips through as a DUPLICATE.
///
/// This guard fixes the ORDERING, not the key: the relay publishes the remote msg id here the instant
/// `send_msg` resolves — synchronously, in memory, with no DB-commit latency — so it is visible to the
/// echo lane regardless of database commit ordering. The echo, which reaches its dedup check only
/// after traversing normalize + lane enqueue + resolve, observes the published id and is suppressed.
/// This makes the suppression timing reliable in memory rather than depending on a DB write landing
/// before the echo's read. Keyed by `(remote_chat_id, remote_msg_id)` and consume-on-hit, so it only
/// ever suppresses the single echo of a message we actually sent: a genuine remote-typed message
/// carries an id we never relayed and is mirrored to Telegram unchanged.
#[derive(Debug, Default)]
pub struct PendingSelfSend {
    // key = (remote_chat_id, remote_msg_id) -> stack of entry expiries.
    // A Vec (not a single timestamp) so a retried/re-recorded id suppresses exactly that many echoes.
    inner: Mutex<HashMap<(i64, String), Vec<Instant>>>,
}

impl PendingSelfSend {
    pub fn new() -> Self {
        Self::default()
    }

    /// Record the remote-assigned `msg_id` of a relay to `chat`, the instant the send resolves. The
    /// entry expires after `DEFAULT_TTL`.
    pub fn record(&self, chat: RemoteChatId, msg_id: &str) {
        self.record_with_ttl(chat, msg_id, DEFAULT_TTL);
    }

    fn record_with_ttl(&self, chat: RemoteChatId, msg_id: &str, ttl: Duration) {
        let now = Instant::now();
        let expiry = now + ttl;
        let mut map = self.inner.lock().unwrap();
        // Sweep expired entries across ALL keys while the lock is held anyway. try_consume evicts
        // only the key it probes, and a non-echoing endpoint (QQ) never probes at all — without
        // this sweep every tg -> remote relay to such an endpoint would leak its entry for the
        // process lifetime. The live set is bounded by the sends of the last TTL window (20s), so
        // the sweep stays O(recent sends).
        map.retain(|_, entries| {
            entries.retain(|entry| *entry > now);
            !entries.is_empty()
        });
        map.entry((chat.0, msg_id.to_owned()))
            .or_default()
            .push(expiry);
    }

    /// Test-only: the number of live keys (to assert expired entries are swept, not leaked).
    #[cfg(test)]
    fn entry_count(&self) -> usize {
        self.inner.lock().unwrap().len()
    }

    /// Consume one non-expired entry for `(chat, msg_id)`, returning `true` when one was found — i.e.
    /// this is the echo of our own send and should be suppressed. Expired entries for the key are
    /// evicted in passing.
    pub fn try_consume(&self, chat: RemoteChatId, msg_id: &str) -> bool {
        let now = Instant::now();
        let mut map = self.inner.lock().unwrap();
        let key = (chat.0, msg_id.to_owned());
        let Some(entries) = map.get_mut(&key) else {
            return false;
        };
        entries.retain(|expiry| *expiry > now);
        let hit = entries.pop().is_some();
        if entries.is_empty() {
            map.remove(&key);
        }
        hit
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn record_then_consume_hits_once() {
        let guard = PendingSelfSend::new();
        let chat = RemoteChatId(257);

        guard.record(chat, "1125813376375992769");
        assert!(
            guard.try_consume(chat, "1125813376375992769"),
            "the echo of our own send is suppressed by its remote msg id"
        );
        assert!(
            !guard.try_consume(chat, "1125813376375992769"),
            "consume-on-hit: a second echo (or a later genuine message reusing the id) is NOT suppressed"
        );
    }

    #[test]
    fn miss_for_unrecorded_chat_or_id() {
        let guard = PendingSelfSend::new();
        guard.record(RemoteChatId(221), "m1");

        // Genuine remote-typed message: different chat, or different id => never suppressed.
        assert!(!guard.try_consume(RemoteChatId(222), "m1"));
        assert!(!guard.try_consume(RemoteChatId(221), "m2"));
    }

    #[test]
    fn expired_entry_is_not_consumed() {
        let guard = PendingSelfSend::new();
        let chat = RemoteChatId(221);
        guard.record_with_ttl(chat, "m1", Duration::from_millis(0));
        std::thread::sleep(Duration::from_millis(5));
        assert!(
            !guard.try_consume(chat, "m1"),
            "an expired self-send no longer suppresses"
        );
    }

    #[test]
    fn record_sweeps_expired_entries_of_other_keys() {
        // A non-echoing endpoint (QQ) never probes its keys via try_consume, so expired entries
        // must be reclaimed by later records — otherwise every tg->remote relay to such an
        // endpoint leaks its entry for the process lifetime.
        let guard = PendingSelfSend::new();
        guard.record_with_ttl(RemoteChatId(1), "m1", Duration::from_millis(0));
        guard.record_with_ttl(RemoteChatId(2), "m2", Duration::from_millis(0));
        std::thread::sleep(Duration::from_millis(5));
        guard.record(RemoteChatId(3), "m3");
        assert_eq!(
            guard.entry_count(),
            1,
            "expired keys are swept when a new record takes the lock"
        );
    }

    #[test]
    fn duplicate_inflight_sends_suppress_that_many_echoes() {
        let guard = PendingSelfSend::new();
        let chat = RemoteChatId(7);
        guard.record(chat, "m1");
        guard.record(chat, "m1");
        assert!(guard.try_consume(chat, "m1"));
        assert!(guard.try_consume(chat, "m1"));
        assert!(
            !guard.try_consume(chat, "m1"),
            "only as many echoes as sends are suppressed"
        );
    }
}
