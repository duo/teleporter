use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use crate::domain::{
    RemoteChatKey, RemotePeerKey, ResolvedMessage, SenderIdentity, SkipReason, SkippedMessage,
    SourceChat,
};

pub trait ResolvedMessagePolicy: Send + Sync {
    fn apply_resolved_message<'a>(
        &'a self,
        resolved: ResolvedMessage,
    ) -> Pin<Box<dyn Future<Output = ResolvedMessagePolicyOutcome> + Send + 'a>>;
}

impl<T> ResolvedMessagePolicy for Arc<T>
where
    T: ResolvedMessagePolicy + ?Sized,
{
    fn apply_resolved_message<'a>(
        &'a self,
        resolved: ResolvedMessage,
    ) -> Pin<Box<dyn Future<Output = ResolvedMessagePolicyOutcome> + Send + 'a>> {
        self.as_ref().apply_resolved_message(resolved)
    }
}

#[derive(Debug, Clone, Copy, Default)]
pub struct NoopResolvedMessagePolicy;

impl ResolvedMessagePolicy for NoopResolvedMessagePolicy {
    fn apply_resolved_message<'a>(
        &'a self,
        resolved: ResolvedMessage,
    ) -> Pin<Box<dyn Future<Output = ResolvedMessagePolicyOutcome> + Send + 'a>> {
        Box::pin(async move { ResolvedMessagePolicyOutcome::Continue(resolved) })
    }
}

// `Continue` is the hot path and only ~216 bytes larger than `Skip`; the outcome is matched
// immediately on the stack, so boxing the common variant would add a per-message allocation.
#[allow(clippy::large_enum_variant)]
#[derive(Debug, Clone, PartialEq)]
pub enum ResolvedMessagePolicyOutcome {
    Continue(ResolvedMessage),
    Skip(SkippedMessage),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteSenderRule {
    pub chat: Option<RemoteChatKey>,
    pub sender: RemotePeerKey,
    pub action: RemoteSenderRuleAction,
}

impl RemoteSenderRule {
    pub fn rename(
        chat: Option<RemoteChatKey>,
        sender: RemotePeerKey,
        display_name: impl Into<String>,
    ) -> Self {
        Self {
            chat,
            sender,
            action: RemoteSenderRuleAction::Rename {
                display_name: display_name.into(),
            },
        }
    }

    pub fn filter(chat: Option<RemoteChatKey>, sender: RemotePeerKey) -> Self {
        Self {
            chat,
            sender,
            action: RemoteSenderRuleAction::Filter,
        }
    }

    pub fn collapse(chat: Option<RemoteChatKey>, sender: RemotePeerKey) -> Self {
        Self {
            chat,
            sender,
            action: RemoteSenderRuleAction::Collapse,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RemoteSenderRuleAction {
    Rename { display_name: String },
    Collapse,
    Filter,
}

#[derive(Debug, Clone, Default)]
pub struct RemoteSenderRuleSet {
    rules: Vec<RemoteSenderRule>,
}

impl RemoteSenderRuleSet {
    pub fn new(rules: Vec<RemoteSenderRule>) -> Self {
        Self { rules }
    }

    /// Number of (one-action) rules in the set.
    pub fn len(&self) -> usize {
        self.rules.len()
    }

    /// Whether the set has no rules.
    pub fn is_empty(&self) -> bool {
        self.rules.is_empty()
    }
}

impl ResolvedMessagePolicy for RemoteSenderRuleSet {
    fn apply_resolved_message<'a>(
        &'a self,
        mut resolved: ResolvedMessage,
    ) -> Pin<Box<dyn Future<Output = ResolvedMessagePolicyOutcome> + Send + 'a>> {
        Box::pin(async move {
            for rule in &self.rules {
                if !remote_sender_rule_matches(rule, &resolved) {
                    continue;
                }

                match &rule.action {
                    RemoteSenderRuleAction::Rename { display_name } => {
                        // Preserve the pre-rename name as the spoiler original, so the renderer shows
                        // `新名 (原名):`. Computed before the override; first rename wins if several
                        // rules match the same sender.
                        if resolved.context.stage.display.renamed_from.is_none() {
                            let original = resolved
                                .context
                                .stage
                                .display
                                .sender_name
                                .clone()
                                .unwrap_or_else(|| resolved.message.sender.display_name.clone());
                            resolved.context.stage.display.renamed_from = Some(original);
                        }
                        resolved.context.stage.display.sender_name = Some(display_name.clone());
                    }
                    RemoteSenderRuleAction::Collapse => {
                        resolved.context.stage.display.body_spoiler = true;
                    }
                    RemoteSenderRuleAction::Filter => {
                        return ResolvedMessagePolicyOutcome::Skip(
                            resolved.skip(SkipReason::Filtered),
                        );
                    }
                }
            }

            ResolvedMessagePolicyOutcome::Continue(resolved)
        })
    }
}

fn remote_sender_rule_matches(rule: &RemoteSenderRule, resolved: &ResolvedMessage) -> bool {
    let SourceChat::Remote(chat) = &resolved.message.chat else {
        return false;
    };
    let SenderIdentity::Remote(sender) = &resolved.message.sender.identity else {
        return false;
    };

    rule.sender == *sender && rule.chat.as_ref().is_none_or(|rule_chat| rule_chat == chat)
}

#[cfg(test)]
mod tests {
    use super::{
        NoopResolvedMessagePolicy, RemoteSenderRule, RemoteSenderRuleSet, ResolvedMessagePolicy,
        ResolvedMessagePolicyOutcome,
    };
    use crate::domain::{
        BridgeDirection, BridgeMessage, DeliveryTarget, DisplayContext, Endpoint, ImType,
        IngestedMessage, MessageFlags, PeerType, RemoteChatId, RemoteChatKey, RemotePeerKey,
        ResolvedStage, Sender, SourceChat, SourceMessageRef, TelegramDeliveryTarget,
    };

    #[tokio::test]
    async fn noop_policy_keeps_message() {
        let policy = NoopResolvedMessagePolicy;
        let message = resolved_message("u1", "Alice", chat_key("42"));

        let outcome = policy.apply_resolved_message(message).await;

        assert!(matches!(outcome, ResolvedMessagePolicyOutcome::Continue(_)));
    }

    #[tokio::test]
    async fn remote_sender_rule_renames_matching_sender() {
        let policy = RemoteSenderRuleSet::new(vec![RemoteSenderRule::rename(
            Some(chat_key("42")),
            RemotePeerKey::new(ImType::Qq, PeerType::User, "u1"),
            "Quiet Alice",
        )]);

        let outcome = policy
            .apply_resolved_message(resolved_message("u1", "Alice", chat_key("42")))
            .await;

        let ResolvedMessagePolicyOutcome::Continue(resolved) = outcome else {
            unreachable!();
        };
        assert_eq!(
            resolved.context.stage.display.sender_name.as_deref(),
            Some("Quiet Alice")
        );
        // The pre-rename name is preserved for the trailing spoiler render (`新名 (原名):`).
        assert_eq!(
            resolved.context.stage.display.renamed_from.as_deref(),
            Some("Alice")
        );
    }

    #[tokio::test]
    async fn remote_sender_rule_filters_matching_sender() {
        let policy = RemoteSenderRuleSet::new(vec![RemoteSenderRule::filter(
            None,
            RemotePeerKey::new(ImType::Qq, PeerType::User, "u1"),
        )]);

        let outcome = policy
            .apply_resolved_message(resolved_message("u1", "Alice", chat_key("42")))
            .await;

        let ResolvedMessagePolicyOutcome::Skip(skipped) = outcome else {
            unreachable!();
        };
        assert_eq!(skipped.reason, crate::domain::SkipReason::Filtered);
    }

    #[tokio::test]
    async fn remote_sender_rule_collapses_matching_sender_body() {
        let policy = RemoteSenderRuleSet::new(vec![RemoteSenderRule::collapse(
            None,
            RemotePeerKey::new(ImType::Qq, PeerType::User, "u1"),
        )]);

        let outcome = policy
            .apply_resolved_message(resolved_message("u1", "Alice", chat_key("42")))
            .await;

        let ResolvedMessagePolicyOutcome::Continue(resolved) = outcome else {
            unreachable!();
        };
        assert!(resolved.context.stage.display.body_spoiler);
    }

    #[tokio::test]
    async fn remote_sender_rule_ignores_other_chat() {
        let policy = RemoteSenderRuleSet::new(vec![RemoteSenderRule::rename(
            Some(chat_key("100")),
            RemotePeerKey::new(ImType::Qq, PeerType::User, "u1"),
            "Quiet Alice",
        )]);

        let outcome = policy
            .apply_resolved_message(resolved_message("u1", "Alice", chat_key("42")))
            .await;

        let ResolvedMessagePolicyOutcome::Continue(resolved) = outcome else {
            unreachable!();
        };
        assert_eq!(
            resolved.context.stage.display.sender_name.as_deref(),
            Some("Alice")
        );
    }

    fn chat_key(group_id: &str) -> RemoteChatKey {
        RemoteChatKey::new(
            Endpoint::new(ImType::Qq, "10001"),
            PeerType::Group,
            group_id,
        )
    }

    fn resolved_message(
        sender_id: &str,
        sender_name: &str,
        chat: RemoteChatKey,
    ) -> crate::domain::ResolvedMessage {
        let message = BridgeMessage {
            source: SourceMessageRef::Remote {
                chat: chat.clone(),
                msg_id: "m1".to_owned(),
            },
            chat: SourceChat::Remote(chat),
            sender: Sender::remote(
                RemotePeerKey::new(ImType::Qq, PeerType::User, sender_id),
                sender_name,
            ),
            timestamp: 1,
            reply_to: None,
            thread: None,
            parts: Vec::new(),
            flags: MessageFlags::default(),
        };
        IngestedMessage::new(BridgeDirection::RemoteToTelegram, message).into_resolved(
            ResolvedStage {
                remote_chat_id: RemoteChatId(1),
                remote_sender_id: None,
                target: DeliveryTarget::Telegram(TelegramDeliveryTarget {
                    chat_id: -100,
                    topic_id: None,
                }),
                reply_to: None,
                display: DisplayContext {
                    sender_name: Some(sender_name.to_owned()),
                    sender_badge: None,
                    body_spoiler: false,
                    management_header: None,
                    renamed_from: None,
                },
            },
        )
    }
}
