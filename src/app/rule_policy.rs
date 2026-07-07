use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use arc_swap::ArcSwap;

use crate::domain::{PeerType, RemotePeerKey, ResolvedMessage};
use crate::services::{
    RemoteSenderRule, RemoteSenderRuleSet, ResolvedMessagePolicy, ResolvedMessagePolicyOutcome,
};
use crate::store::{SqliteStore, StoreError, StoredSenderRule};

/// The atomically-swappable in-memory snapshot of all sender rules. The message hot path reads it
/// per message via [`StoreBackedSenderRulePolicy`]; the `/rule` command rebuilds it on each mutation
/// (a single `store`, no per-message DB read, no lock on the read side).
pub type SenderRuleSnapshot = Arc<ArcSwap<RemoteSenderRuleSet>>;

/// Wrap a rule set in a fresh snapshot handle.
pub fn sender_rule_snapshot(set: RemoteSenderRuleSet) -> SenderRuleSnapshot {
    Arc::new(ArcSwap::from_pointee(set))
}

/// An empty snapshot (no rules) — the default for test/component construction.
pub fn empty_sender_rule_snapshot() -> SenderRuleSnapshot {
    sender_rule_snapshot(RemoteSenderRuleSet::default())
}

/// A [`ResolvedMessagePolicy`] reading its rules from a swappable snapshot, so the set can be
/// replaced at runtime (by `/rule`) without disturbing the message hot path's read.
#[derive(Clone)]
pub struct StoreBackedSenderRulePolicy {
    snapshot: SenderRuleSnapshot,
}

impl StoreBackedSenderRulePolicy {
    pub fn new(snapshot: SenderRuleSnapshot) -> Self {
        Self { snapshot }
    }
}

impl ResolvedMessagePolicy for StoreBackedSenderRulePolicy {
    fn apply_resolved_message<'a>(
        &'a self,
        resolved: ResolvedMessage,
    ) -> Pin<Box<dyn Future<Output = ResolvedMessagePolicyOutcome> + Send + 'a>> {
        // Load the current snapshot as an owned `Arc` into the future, so the borrow outlives the
        // await regardless of a concurrent swap by `/rule`.
        let set = self.snapshot.load_full();
        Box::pin(async move { set.apply_resolved_message(resolved).await })
    }
}

/// Expand a stored per-sender rule (independent flags) into the engine's one-action-per-rule form:
/// a sender with filter + collapse + rename yields up to three [`RemoteSenderRule`]s, which the
/// engine applies additively. All global (`chat = None`); the sender is always a user.
fn stored_to_rules(stored: &StoredSenderRule) -> Vec<RemoteSenderRule> {
    let sender = RemotePeerKey::new(stored.im_type, PeerType::User, stored.remote_id.clone());
    let mut rules = Vec::new();
    if stored.filter {
        rules.push(RemoteSenderRule::filter(None, sender.clone()));
    }
    if stored.collapse {
        rules.push(RemoteSenderRule::collapse(None, sender.clone()));
    }
    if let Some(name) = &stored.rename_name {
        rules.push(RemoteSenderRule::rename(None, sender.clone(), name.clone()));
    }
    rules
}

/// Load all stored rules into a fresh [`RemoteSenderRuleSet`] (DB is now the only source — config
/// rules were removed in the `/rule` migration).
pub async fn load_sender_rule_set(store: &SqliteStore) -> Result<RemoteSenderRuleSet, StoreError> {
    let stored = store.list_remote_sender_rules().await?;
    let rules: Vec<RemoteSenderRule> = stored.iter().flat_map(stored_to_rules).collect();
    Ok(RemoteSenderRuleSet::new(rules))
}

/// Rebuild and atomically install the snapshot from the store (used by `/rule` after a mutation).
pub async fn rebuild_sender_rule_snapshot(
    snapshot: &ArcSwap<RemoteSenderRuleSet>,
    store: &SqliteStore,
) -> Result<(), StoreError> {
    let set = load_sender_rule_set(store).await?;
    snapshot.store(Arc::new(set));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::ImType;

    async fn migrated_store() -> SqliteStore {
        let store = SqliteStore::in_memory().await.unwrap();
        store.migrate().await.unwrap();
        store
    }

    #[tokio::test]
    async fn loads_independent_flags_as_additive_rules() {
        let store = migrated_store().await;
        // One sender with collapse + rename → two engine rules.
        store
            .upsert_remote_sender_rule(ImType::Qq, "u1", false, true, Some("X"))
            .await
            .unwrap();
        let set = load_sender_rule_set(&store).await.unwrap();
        assert_eq!(set.len(), 2);
    }

    #[tokio::test]
    async fn rebuild_swaps_the_snapshot() {
        let store = migrated_store().await;
        let snapshot = empty_sender_rule_snapshot();
        assert_eq!(snapshot.load().len(), 0);

        store
            .upsert_remote_sender_rule(ImType::Qq, "u1", true, false, None)
            .await
            .unwrap();
        rebuild_sender_rule_snapshot(&snapshot, &store)
            .await
            .unwrap();
        assert_eq!(snapshot.load().len(), 1);
    }
}
