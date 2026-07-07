use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use crate::delivery::topic_recovery::{ArchiveTopicRecovery, ArchiveTopicRecoveryOutcome};
use crate::domain::{
    DeliveredMessageRef, DeliveryReceipt, DeliveryReport, DeliveryTarget, PipelineDiagnosticKind,
    PipelineEffects, RenderItem, RenderedMessage, TelegramDeliveryTarget, TelegramMessageRef,
    TelegramRenderMessage,
};

#[derive(Clone)]
pub struct TelegramDeliverer<S> {
    sender: S,
    /// Deleted-archive-topic recovery (`None` = the failure stays a plain delivery failure). See
    /// `Self::recover_deleted_topic`.
    recovery: Option<Arc<dyn ArchiveTopicRecovery>>,
}

/// A copy of `item` with the reply link removed, for the once-only reply-less resend after
/// Telegram definitively rejected the reply id.
fn strip_reply(item: &RenderItem<TelegramRenderMessage>) -> RenderItem<TelegramRenderMessage> {
    let mut stripped = item.clone();
    stripped.target.reply_to = None;
    stripped
}

/// Whether a definite send failure is attributable to the DELETION of the forum topic the send
/// was addressed to:
///   R1) Telegram named the topic itself (400 `TOPIC_DELETED`);
///   R2) the reply-id 400 family on an attempt that carried no reply — the topic id rides the
///       same reply field and was then the ONLY message id in the request (see the invariant in
///       `adapters/telegram/sender.rs::is_reply_rejection_rpc`), so the rejection can only mean
///       the topic is gone.
/// `TOPIC_CLOSED` never reaches here (no flag is set for it): a closed topic still exists, and
/// recreating it would fork the archive history.
fn indicates_deleted_topic(
    error: &TelegramDeliveryError,
    final_attempt_had_reply: bool,
    target: &TelegramDeliveryTarget,
) -> bool {
    if target.topic_id.is_none() {
        return false;
    }
    error.topic_deleted || (error.retry_without_reply && !final_attempt_had_reply)
}

impl<S> TelegramDeliverer<S>
where
    S: TelegramSender,
{
    pub fn new(sender: S) -> Self {
        Self {
            sender,
            recovery: None,
        }
    }

    /// Wire the deleted-archive-topic recovery service. Without it (tests, non-archive setups) a
    /// dead topic keeps failing deterministically, exactly as before.
    pub fn with_archive_topic_recovery(mut self, recovery: Arc<dyn ArchiveTopicRecovery>) -> Self {
        self.recovery = Some(recovery);
        self
    }

    pub async fn deliver(
        &self,
        rendered: RenderedMessage<TelegramRenderMessage>,
    ) -> Result<TelegramDeliveryOutcome, TelegramDeliverError> {
        let DeliveryTarget::Telegram(target) = &rendered.resolved.context.stage.target else {
            return Err(TelegramDeliverError::NonTelegramTarget);
        };
        // The target sends actually go to. Re-pointed at the fresh topic after a mid-delivery
        // archive-topic recreation, so the resend of the failed items AND every later item land
        // in the live topic; only `topic_id` ever changes. No re-render is needed: the topic id
        // exists solely in this target.
        let mut live_target = target.clone();
        // At most one recovery attempt (store lookup + possible createForumTopic) per deliver():
        // if it did not yield a usable topic, further failures are reported as-is and the NEXT
        // message retries — bounding the RPCs a poisoned delivery can emit.
        let mut recovery_attempted = false;

        let content_by_item_id = rendered
            .plan
            .items
            .iter()
            .map(|item| {
                (
                    item.item_id.as_str().to_owned(),
                    item.target.content.clone(),
                )
            })
            .collect::<HashMap<_, _>>();
        let mut report = DeliveryReport::new();

        let items = &rendered.plan.items;
        let mut index = 0;
        while index < items.len() {
            let item = &items[index];
            for loss in &item.losses {
                report.record_diagnostic(PipelineDiagnosticKind::RenderLoss, loss.reason.clone());
            }

            match item.album_group {
                // A run of consecutive items sharing one album group is delivered together as a
                // single Telegram media group; each returned sub-message keeps its own item_id, so
                // the downstream mapping/recall/reply contracts (one part id per sub-message) are
                // unchanged.
                Some(group) => {
                    let mut run = vec![item];
                    let mut next = index + 1;
                    while next < items.len() && items[next].album_group == Some(group) {
                        for loss in &items[next].losses {
                            report.record_diagnostic(
                                PipelineDiagnosticKind::RenderLoss,
                                loss.reason.clone(),
                            );
                        }
                        run.push(&items[next]);
                        next += 1;
                    }

                    let mut results = self.sender.send_album(&live_target, &run).await;
                    // A rejected reply id fails a WHOLE sendMultiMedia group (the sender maps the
                    // error onto its members). Degrade per docs/rendering-rules.md: resend the
                    // REJECTED members as an album with the reply stripped — once; the rejection
                    // was a definite 400, so the resend cannot duplicate. Only the flagged members
                    // are resent: a >10-item run is chunked into several RPCs by the sender, and
                    // later chunks (which never carried the reply) may already be delivered.
                    // The strip fires only when a REJECTED member itself carried the reply (it
                    // rides the run's first item only): if the reply-carrying chunk already
                    // succeeded — e.g. the topic died mid-delivery between two chunks — a later
                    // chunk's rejection cannot be the reply's fault, and the failure degrades
                    // straight to the deleted-topic attribution below instead of burning a
                    // pointless reply-less resend into the dead topic.
                    let reply_rejected = results.iter().enumerate().any(|(position, result)| {
                        matches!(result, Err(error) if error.retry_without_reply)
                            && run[position].target.reply_to.is_some()
                    });
                    if reply_rejected {
                        report.record_diagnostic(
                            PipelineDiagnosticKind::ReplyMappingMissing,
                            "telegram rejected the album's reply target; resent without the \
                             reply link",
                        );
                        let rejected_positions: Vec<usize> = results
                            .iter()
                            .enumerate()
                            .filter(|(_, result)| {
                                matches!(result, Err(error) if error.retry_without_reply)
                            })
                            .map(|(position, _)| position)
                            .collect();
                        let stripped: Vec<_> = rejected_positions
                            .iter()
                            .map(|&position| strip_reply(run[position]))
                            .collect();
                        let stripped_refs: Vec<_> = stripped.iter().collect();
                        let retried = self.sender.send_album(&live_target, &stripped_refs).await;
                        for (position, result) in rejected_positions.into_iter().zip(retried) {
                            results[position] = result;
                        }
                    }
                    // Attribute the remaining definite rejections to a deleted archive topic and —
                    // once per deliver() — recreate it and resend exactly the rejected members
                    // (mirrors the reply-strip retry above: the other members may already be
                    // delivered). A member's reply — if any — was either stripped above or points
                    // into the deleted topic, so the resend always goes reply-less.
                    let dead_topic_positions: Vec<usize> = results
                        .iter()
                        .enumerate()
                        .filter(|(position, result)| {
                            matches!(result, Err(error) if indicates_deleted_topic(
                                error,
                                run[*position].target.reply_to.is_some() && !reply_rejected,
                                &live_target,
                            ))
                        })
                        .map(|(position, _)| position)
                        .collect();
                    if !dead_topic_positions.is_empty()
                        && self
                            .recover_deleted_topic(
                                &mut live_target,
                                &mut recovery_attempted,
                                &mut report,
                            )
                            .await
                    {
                        let stripped: Vec<_> = dead_topic_positions
                            .iter()
                            .map(|&position| strip_reply(run[position]))
                            .collect();
                        let stripped_refs: Vec<_> = stripped.iter().collect();
                        let retried = self.sender.send_album(&live_target, &stripped_refs).await;
                        for (position, result) in dead_topic_positions.into_iter().zip(retried) {
                            results[position] = result;
                        }
                    }
                    for (member, result) in run.iter().zip(results) {
                        match result {
                            Ok(message) => report.push_receipt(DeliveryReceipt {
                                item_id: member.item_id.clone(),
                                target: DeliveredMessageRef::Telegram(message),
                            }),
                            Err(error) => report.record_diagnostic(error.kind, error.message),
                        }
                    }
                    index = next;
                }
                None => {
                    let mut result = self.sender.send(&live_target, item).await;
                    let mut reply_stripped = false;
                    if item.target.reply_to.is_some()
                        && matches!(&result, Err(error) if error.retry_without_reply)
                    {
                        report.record_diagnostic(
                            PipelineDiagnosticKind::ReplyMappingMissing,
                            "telegram rejected the reply target; resent without the reply link",
                        );
                        let stripped = strip_reply(item);
                        result = self.sender.send(&live_target, &stripped).await;
                        reply_stripped = true;
                    }
                    // Attribute a remaining definite rejection to a deleted archive topic and —
                    // once per deliver() — recreate it and resend. The reply — if any — was either
                    // stripped above or points into the deleted topic, so the resend goes
                    // reply-less.
                    if matches!(&result, Err(error) if indicates_deleted_topic(
                        error,
                        item.target.reply_to.is_some() && !reply_stripped,
                        &live_target,
                    )) && self
                        .recover_deleted_topic(
                            &mut live_target,
                            &mut recovery_attempted,
                            &mut report,
                        )
                        .await
                    {
                        let stripped = strip_reply(item);
                        result = self.sender.send(&live_target, &stripped).await;
                    }
                    match result {
                        Ok(message) => report.push_receipt(DeliveryReceipt {
                            item_id: item.item_id.clone(),
                            target: DeliveredMessageRef::Telegram(message),
                        }),
                        Err(error) => report.record_diagnostic(error.kind, error.message),
                    }
                    index += 1;
                }
            }
        }

        let effects = rendered
            .resolved
            .context
            .delivery_effects(report.clone(), |receipt| {
                content_by_item_id
                    .get(receipt.item_id.as_str())
                    .cloned()
                    .unwrap_or_default()
            });

        Ok(TelegramDeliveryOutcome { report, effects })
    }

    /// Run the once-per-deliver() archive-topic recovery after a failure was attributed to a
    /// deleted topic. Returns `true` when `live_target` now points at a fresh topic and the failed
    /// sends should be re-driven once (safe: the attribution only fires on definite 400s, so
    /// nothing was created). The recovery service holds guard G — only `archive_topic` rows are
    /// recreated, so a deleted management-chat topic never triggers a create.
    async fn recover_deleted_topic(
        &self,
        live_target: &mut TelegramDeliveryTarget,
        recovery_attempted: &mut bool,
        report: &mut DeliveryReport,
    ) -> bool {
        if *recovery_attempted {
            return false;
        }
        *recovery_attempted = true;
        let (Some(recovery), Some(topic_id)) = (self.recovery.as_deref(), live_target.topic_id)
        else {
            return false;
        };
        match recovery
            .recover_deleted_topic(live_target.chat_id, topic_id)
            .await
        {
            ArchiveTopicRecoveryOutcome::Recreated { new_topic_id } => {
                report.record_diagnostic(
                    PipelineDiagnosticKind::ArchiveTopicRecreated,
                    format!(
                        "archive topic {topic_id} in chat {} was deleted on Telegram; recreated \
                         as topic {new_topic_id} and resending there",
                        live_target.chat_id
                    ),
                );
                live_target.topic_id = Some(new_topic_id);
                true
            }
            ArchiveTopicRecoveryOutcome::NotArchiveTopic => false,
            ArchiveTopicRecoveryOutcome::Failed { message } => {
                // The service keeps the archive row on the dead topic, so the NEXT message
                // retries the recovery; this one fails as before.
                report.record_diagnostic(
                    PipelineDiagnosticKind::DeliveryFailed,
                    format!(
                        "archive topic {topic_id} in chat {} appears deleted on Telegram, and \
                         recreating it failed: {message}",
                        live_target.chat_id
                    ),
                );
                false
            }
        }
    }
}

pub trait TelegramSender: Send + Sync {
    fn send<'a>(
        &'a self,
        target: &'a TelegramDeliveryTarget,
        item: &'a RenderItem<TelegramRenderMessage>,
    ) -> Pin<Box<dyn Future<Output = Result<TelegramMessageRef, TelegramDeliveryError>> + Send + 'a>>;

    /// Deliver a run of render items as a single Telegram album (media group). The returned vec is
    /// aligned 1:1 with `items`: `Ok(ref)` for a delivered sub-message, `Err` for one Telegram
    /// rejected (partial album failures are surfaced per item). The default implementation simply
    /// sends each item on its own, so fakes and non-album transports need no album support; the real
    /// Telegram sender overrides this to batch them into one `send_album` call.
    fn send_album<'a>(
        &'a self,
        target: &'a TelegramDeliveryTarget,
        items: &'a [&'a RenderItem<TelegramRenderMessage>],
    ) -> Pin<Box<dyn Future<Output = AlbumDeliveryResults> + Send + 'a>> {
        Box::pin(async move {
            let mut results = Vec::with_capacity(items.len());
            for item in items {
                results.push(self.send(target, item).await);
            }
            results
        })
    }
}

/// One delivery result per album member, aligned with the items passed to
/// [`TelegramSender::send_album`]: `Ok` for a delivered sub-message, `Err` for one Telegram rejected.
pub type AlbumDeliveryResults = Vec<Result<TelegramMessageRef, TelegramDeliveryError>>;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TelegramDeliveryError {
    pub kind: PipelineDiagnosticKind,
    pub message: String,
    /// Telegram DEFINITIVELY rejected the send because of its reply id (the replied-to message
    /// was deleted or never existed). The deliverer retries exactly once without the reply link —
    /// the docs/rendering-rules.md degrade — which cannot duplicate: a definite 400 rejection
    /// means the message was not created. Never set for ambiguous (timeout/transport) errors.
    pub retry_without_reply: bool,
    /// Telegram DEFINITIVELY rejected the send because the forum topic it was addressed to was
    /// deleted (400 `TOPIC_DELETED`). Feeds the deliverer's archive-topic recovery. `TOPIC_CLOSED`
    /// deliberately does NOT set this: a closed topic still exists, and recreating it would fork
    /// the archive history. Never set for ambiguous (timeout/transport) errors.
    pub topic_deleted: bool,
}

impl TelegramDeliveryError {
    pub fn failed(message: impl Into<String>) -> Self {
        Self {
            kind: PipelineDiagnosticKind::DeliveryFailed,
            message: message.into(),
            retry_without_reply: false,
            topic_deleted: false,
        }
    }

    /// Arrival is genuinely uncertain — e.g. a transient pre-creation server error
    /// (`INTERDC_CALL_ERROR`) survived the bounded send retry, so the message may or may not have
    /// been created. Surfaced as `DeliveryUnknown` so operators don't read it as "definitely not
    /// delivered" (mirrors the OneBot side's `DeliveryUnknown` usage in `delivery/onebot.rs`).
    pub fn unknown(message: impl Into<String>) -> Self {
        Self {
            kind: PipelineDiagnosticKind::DeliveryUnknown,
            message: message.into(),
            retry_without_reply: false,
            topic_deleted: false,
        }
    }

    /// Mark this (definite) rejection as caused by the reply id — see `retry_without_reply`.
    pub fn with_retry_without_reply(mut self) -> Self {
        self.retry_without_reply = true;
        self
    }

    /// Mark this (definite) rejection as caused by the addressed topic's deletion — see
    /// `topic_deleted`.
    pub fn with_topic_deleted(mut self) -> Self {
        self.topic_deleted = true;
        self
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TelegramDeliveryOutcome {
    pub report: DeliveryReport,
    pub effects: PipelineEffects,
}

#[derive(Debug, thiserror::Error, Clone, Copy, PartialEq, Eq)]
pub enum TelegramDeliverError {
    #[error("Telegram deliverer requires a Telegram delivery target")]
    NonTelegramTarget,
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;
    use std::sync::{Arc, Mutex};

    use super::{AlbumDeliveryResults, TelegramDeliverer, TelegramDeliveryError, TelegramSender};
    use crate::domain::{
        BridgeDirection, BridgeMessage, DeliveryTarget, DisplayContext, Endpoint, ImType,
        IngestedMessage, MediaKind, MediaPart, MediaSource, MessageFlags, MessagePart, PeerType,
        RemoteChatId, RemoteChatKey, RemotePeerKey, ResolvedStage, Sender, SourceChat,
        SourceMessageRef, StoreCommand, TelegramChatRef, TelegramDeliveryTarget,
        TelegramMessageRef,
    };
    use crate::render::TelegramRenderer;

    #[derive(Clone)]
    struct FakeTelegramSender {
        outcomes: Arc<Mutex<VecDeque<Result<TelegramMessageRef, TelegramDeliveryError>>>>,
        sent: Arc<Mutex<Vec<SentItem>>>,
    }

    #[derive(Debug, Clone, PartialEq, Eq)]
    struct SentItem {
        target: TelegramDeliveryTarget,
        item_id: String,
        content: String,
        reply_to_msg: Option<i32>,
    }

    impl FakeTelegramSender {
        fn new(outcomes: Vec<Result<TelegramMessageRef, TelegramDeliveryError>>) -> Self {
            Self {
                outcomes: Arc::new(Mutex::new(VecDeque::from(outcomes))),
                sent: Arc::new(Mutex::new(Vec::new())),
            }
        }

        fn sent(&self) -> Vec<SentItem> {
            self.sent.lock().unwrap().clone()
        }
    }

    impl TelegramSender for FakeTelegramSender {
        fn send<'a>(
            &'a self,
            target: &'a TelegramDeliveryTarget,
            item: &'a crate::domain::RenderItem<crate::domain::TelegramRenderMessage>,
        ) -> std::pin::Pin<
            Box<
                dyn std::future::Future<Output = Result<TelegramMessageRef, TelegramDeliveryError>>
                    + Send
                    + 'a,
            >,
        > {
            let target = target.clone();
            let item_id = item.item_id.as_str().to_owned();
            let content = item.target.content.clone();
            let reply_to_msg = item.target.reply_to.as_ref().map(|reply| reply.msg_id);
            let this = self.clone();

            Box::pin(async move {
                this.sent.lock().unwrap().push(SentItem {
                    target,
                    item_id,
                    content,
                    reply_to_msg,
                });
                this.outcomes
                    .lock()
                    .unwrap()
                    .pop_front()
                    .expect("fake sender outcome")
            })
        }
    }

    fn telegram_ref(msg_id: i32) -> TelegramMessageRef {
        TelegramMessageRef {
            chat: TelegramChatRef { chat_id: -100 },
            msg_id,
        }
    }

    fn remote_chat_key() -> RemoteChatKey {
        RemoteChatKey::new(Endpoint::new(ImType::Qq, "10001"), PeerType::Group, "42")
    }

    fn resolved(parts: Vec<MessagePart>) -> crate::domain::ResolvedMessage {
        let chat = remote_chat_key();
        let message = BridgeMessage {
            source: SourceMessageRef::Remote {
                chat: chat.clone(),
                msg_id: "m1".to_owned(),
            },
            chat: SourceChat::Remote(chat),
            sender: Sender::remote(
                RemotePeerKey::new(ImType::Qq, PeerType::User, "u1"),
                "Alice",
            ),
            timestamp: 1,
            reply_to: None,
            thread: None,
            parts,
            flags: MessageFlags::default(),
        };

        IngestedMessage::new(BridgeDirection::RemoteToTelegram, message).into_resolved(
            ResolvedStage {
                remote_chat_id: RemoteChatId(7),
                remote_sender_id: None,
                target: DeliveryTarget::Telegram(TelegramDeliveryTarget {
                    chat_id: -100,
                    topic_id: Some(88),
                }),
                reply_to: None,
                display: DisplayContext {
                    sender_name: Some("Alice".to_owned()),
                    sender_badge: None,
                    body_spoiler: false,
                    management_header: None,
                    renamed_from: None,
                },
            },
        )
    }

    fn image(url: &str) -> MessagePart {
        MessagePart::Media(MediaPart {
            kind: MediaKind::Image,
            source: MediaSource::Url(url.to_owned()),
            filename: None,
            mime: None,
            caption: Vec::new(),
            size: None,
            duration_ms: None,
            dimensions: None,
        })
    }

    #[tokio::test]
    async fn delivers_render_items_in_order_and_builds_mapping_effects() {
        let rendered = TelegramRenderer
            .render(resolved(vec![
                MessagePart::text("album text"),
                image("https://example.com/a.png"),
                image("https://example.com/b.png"),
            ]))
            .unwrap();
        let sender = FakeTelegramSender::new(vec![Ok(telegram_ref(900)), Ok(telegram_ref(901))]);
        let deliverer = TelegramDeliverer::new(sender.clone());

        let outcome = deliverer.deliver(rendered).await.unwrap();

        assert_eq!(
            sender
                .sent()
                .iter()
                .map(|sent| sent.item_id.as_str())
                .collect::<Vec<_>>(),
            vec!["0", "1"]
        );
        assert!(
            sender
                .sent()
                .iter()
                .all(|sent| sent.target.topic_id == Some(88))
        );
        assert_eq!(outcome.report.receipts.len(), 2);
        assert!(outcome.report.diagnostics.is_empty());
        assert_eq!(outcome.effects.store_commands.len(), 2);

        // Remote->telegram renders persist IF-ABSENT (so a self-echo can't clobber a relay mapping).
        let StoreCommand::SaveMessageMappingIfAbsent(first) = &outcome.effects.store_commands[0]
        else {
            unreachable!();
        };
        let StoreCommand::SaveMessageMappingIfAbsent(second) = &outcome.effects.store_commands[1]
        else {
            unreachable!();
        };
        assert_eq!(first.remote_msg_id, "m1");
        assert_eq!(first.remote_part_id.as_str(), "0");
        assert_eq!(first.tg_msg_id, 900);
        assert_eq!(first.content, "Alice:\nalbum text[图片][图片]");
        assert_eq!(second.remote_part_id.as_str(), "1");
        assert_eq!(second.tg_msg_id, 901);
    }

    #[tokio::test]
    async fn keeps_successful_receipts_when_later_item_fails() {
        let rendered = TelegramRenderer
            .render(resolved(vec![
                MessagePart::text("album text"),
                image("https://example.com/a.png"),
                image("https://example.com/b.png"),
            ]))
            .unwrap();
        let sender = FakeTelegramSender::new(vec![
            Ok(telegram_ref(900)),
            Err(TelegramDeliveryError::failed("second item rejected")),
        ]);
        let deliverer = TelegramDeliverer::new(sender);

        let outcome = deliverer.deliver(rendered).await.unwrap();

        assert_eq!(outcome.report.receipts.len(), 1);
        assert_eq!(outcome.report.diagnostics.len(), 1);
        assert_eq!(
            outcome.report.diagnostics[0].kind,
            crate::domain::PipelineDiagnosticKind::DeliveryFailed
        );
        assert_eq!(outcome.effects.store_commands.len(), 1);
        assert_eq!(outcome.effects.diagnostics.len(), 1);
    }

    #[tokio::test]
    async fn resends_without_reply_when_telegram_rejects_the_reply_target() {
        // docs/rendering-rules.md: a send that fails BECAUSE OF the reply target (deleted /
        // never-bridged replied-to message) degrades to a reply-less resend rather than losing
        // the whole message. The rejection is a definite 400 (message not created), so the
        // resend cannot duplicate.
        let mut resolved = resolved(vec![MessagePart::text("hello")]);
        resolved.context.stage.reply_to =
            Some(crate::domain::ResolvedReply::Telegram(telegram_ref(555)));
        let rendered = TelegramRenderer.render(resolved).unwrap();
        let sender = FakeTelegramSender::new(vec![
            Err(
                TelegramDeliveryError::failed("rpc error 400: REPLY_MESSAGE_ID_INVALID")
                    .with_retry_without_reply(),
            ),
            Ok(telegram_ref(900)),
        ]);
        let deliverer = TelegramDeliverer::new(sender.clone());

        let outcome = deliverer.deliver(rendered).await.unwrap();

        let sent = sender.sent();
        assert_eq!(sent.len(), 2, "one rejected attempt, one reply-less resend");
        assert_eq!(sent[0].reply_to_msg, Some(555));
        assert_eq!(sent[1].reply_to_msg, None);
        assert_eq!(outcome.report.receipts.len(), 1, "the resend delivered");
        assert_eq!(
            outcome.report.diagnostics[0].kind,
            crate::domain::PipelineDiagnosticKind::ReplyMappingMissing,
            "the degraded reply is surfaced to the operator"
        );
    }

    #[tokio::test]
    async fn does_not_resend_when_the_failure_is_not_reply_related() {
        let mut resolved = resolved(vec![MessagePart::text("hello")]);
        resolved.context.stage.reply_to =
            Some(crate::domain::ResolvedReply::Telegram(telegram_ref(555)));
        let rendered = TelegramRenderer.render(resolved).unwrap();
        let sender = FakeTelegramSender::new(vec![Err(TelegramDeliveryError::failed(
            "rpc error 400: PEER_ID_INVALID",
        ))]);
        let deliverer = TelegramDeliverer::new(sender.clone());

        let outcome = deliverer.deliver(rendered).await.unwrap();

        assert_eq!(
            sender.sent().len(),
            1,
            "no blind resend on unrelated errors"
        );
        assert!(outcome.report.receipts.is_empty());
    }

    #[tokio::test]
    async fn resends_whole_album_without_reply_when_telegram_rejects_the_reply_target() {
        // sendMultiMedia fails the WHOLE group when the (first item's) reply id is rejected, and
        // the sender maps that error onto every member. The degrade must resend the album AS AN
        // ALBUM — stripping the reply — not rescue only the first photo.
        let mut resolved = resolved(vec![
            image("https://example.com/a.png"),
            image("https://example.com/b.png"),
        ]);
        resolved.context.stage.reply_to =
            Some(crate::domain::ResolvedReply::Telegram(telegram_ref(555)));
        let rendered = TelegramRenderer.render(resolved).unwrap();
        // The fake's default send_album loops per-item `send`, so script both members failing
        // flagged (mirroring the real whole-group failure), then both succeeding on the resend.
        let reply_rejected = || {
            Err(
                TelegramDeliveryError::failed("rpc error 400: REPLY_MESSAGE_ID_INVALID")
                    .with_retry_without_reply(),
            )
        };
        let sender = FakeTelegramSender::new(vec![
            reply_rejected(),
            reply_rejected(),
            Ok(telegram_ref(900)),
            Ok(telegram_ref(901)),
        ]);
        let deliverer = TelegramDeliverer::new(sender.clone());

        let outcome = deliverer.deliver(rendered).await.unwrap();

        let sent = sender.sent();
        assert_eq!(sent.len(), 4, "two album attempts of two members each");
        assert_eq!(sent[0].reply_to_msg, Some(555));
        assert_eq!(sent[2].reply_to_msg, None);
        assert_eq!(sent[3].reply_to_msg, None);
        assert_eq!(
            outcome.report.receipts.len(),
            2,
            "the whole album delivered on the reply-less resend"
        );
        assert!(
            outcome
                .report
                .diagnostics
                .iter()
                .any(|diagnostic| diagnostic.kind
                    == crate::domain::PipelineDiagnosticKind::ReplyMappingMissing)
        );
    }

    #[tokio::test]
    async fn album_reply_retry_resends_only_the_rejected_members() {
        // A >10-item album is chunked into several RPCs by the real sender: a later chunk (which
        // never carried the reply) can already be DELIVERED when the first chunk's reply id is
        // rejected. The degrade must resend only the rejected members — blindly resending the
        // whole run would duplicate the delivered ones.
        let mut resolved = resolved(vec![
            image("https://example.com/a.png"),
            image("https://example.com/b.png"),
            image("https://example.com/c.png"),
        ]);
        resolved.context.stage.reply_to =
            Some(crate::domain::ResolvedReply::Telegram(telegram_ref(555)));
        let rendered = TelegramRenderer.render(resolved).unwrap();
        let reply_rejected = || {
            Err(
                TelegramDeliveryError::failed("rpc error 400: REPLY_MESSAGE_ID_INVALID")
                    .with_retry_without_reply(),
            )
        };
        // First attempt: members 1+2 rejected (the reply chunk), member 3 already delivered.
        // Retry must cover exactly the two rejected members.
        let sender = FakeTelegramSender::new(vec![
            reply_rejected(),
            reply_rejected(),
            Ok(telegram_ref(902)),
            Ok(telegram_ref(900)),
            Ok(telegram_ref(901)),
        ]);
        let deliverer = TelegramDeliverer::new(sender.clone());

        let outcome = deliverer.deliver(rendered).await.unwrap();

        assert_eq!(
            sender.sent().len(),
            5,
            "3 first-attempt sends + 2 retried members; the delivered member is NOT resent"
        );
        assert_eq!(outcome.report.receipts.len(), 3);
    }

    #[tokio::test]
    async fn converts_render_losses_to_diagnostics() {
        let rendered = TelegramRenderer
            .render(resolved(vec![MessagePart::Unsupported(
                crate::domain::UnsupportedPart {
                    label: "json card".to_owned(),
                    fallback: vec![crate::domain::TextPart::plain("[不支持的卡片消息]")],
                },
            )]))
            .unwrap();
        let sender = FakeTelegramSender::new(vec![Ok(telegram_ref(900))]);
        let deliverer = TelegramDeliverer::new(sender);

        let outcome = deliverer.deliver(rendered).await.unwrap();

        assert_eq!(outcome.report.receipts.len(), 1);
        assert_eq!(outcome.report.diagnostics.len(), 1);
        assert_eq!(
            outcome.report.diagnostics[0].kind,
            crate::domain::PipelineDiagnosticKind::RenderLoss
        );
        assert_eq!(outcome.effects.store_commands.len(), 1);
        assert_eq!(outcome.effects.diagnostics.len(), 1);
    }

    /// A sender that records whether items arrived through the batched `send_album` path or the
    /// per-item `send` path, and lets a test script the per-member album results.
    #[derive(Clone, Default)]
    struct AlbumRecordingSender {
        album_calls: Arc<Mutex<Vec<Vec<String>>>>,
        single_sends: Arc<Mutex<Vec<String>>>,
        album_results: Arc<Mutex<VecDeque<AlbumDeliveryResults>>>,
    }

    impl TelegramSender for AlbumRecordingSender {
        fn send<'a>(
            &'a self,
            _target: &'a TelegramDeliveryTarget,
            item: &'a crate::domain::RenderItem<crate::domain::TelegramRenderMessage>,
        ) -> std::pin::Pin<
            Box<
                dyn std::future::Future<Output = Result<TelegramMessageRef, TelegramDeliveryError>>
                    + Send
                    + 'a,
            >,
        > {
            let id = item.item_id.as_str().to_owned();
            let this = self.clone();
            Box::pin(async move {
                this.single_sends.lock().unwrap().push(id);
                Ok(telegram_ref(1))
            })
        }

        fn send_album<'a>(
            &'a self,
            _target: &'a TelegramDeliveryTarget,
            items: &'a [&'a crate::domain::RenderItem<crate::domain::TelegramRenderMessage>],
        ) -> std::pin::Pin<Box<dyn std::future::Future<Output = AlbumDeliveryResults> + Send + 'a>>
        {
            let ids = items
                .iter()
                .map(|item| item.item_id.as_str().to_owned())
                .collect::<Vec<_>>();
            let this = self.clone();
            Box::pin(async move {
                this.album_calls.lock().unwrap().push(ids);
                this.album_results
                    .lock()
                    .unwrap()
                    .pop_front()
                    .expect("scripted album result")
            })
        }
    }

    #[tokio::test]
    async fn batches_consecutive_images_into_one_send_album_call() {
        let rendered = TelegramRenderer
            .render(resolved(vec![
                MessagePart::text("album text"),
                image("https://example.com/a.png"),
                image("https://example.com/b.png"),
                image("https://example.com/c.png"),
            ]))
            .unwrap();

        let sender = AlbumRecordingSender::default();
        // The middle image is rejected by Telegram; the other two are delivered.
        sender.album_results.lock().unwrap().push_back(vec![
            Ok(telegram_ref(900)),
            Err(TelegramDeliveryError::failed("rejected")),
            Ok(telegram_ref(902)),
        ]);
        let deliverer = TelegramDeliverer::new(sender.clone());

        let outcome = deliverer.deliver(rendered).await.unwrap();

        // All three images go out through exactly one batched album call, in order, and nothing
        // takes the per-item path.
        assert_eq!(
            sender.album_calls.lock().unwrap().clone(),
            vec![vec!["0".to_owned(), "1".to_owned(), "2".to_owned()]]
        );
        assert!(sender.single_sends.lock().unwrap().is_empty());

        // The delivered members keep their own item_ids (→ part ids) for mapping/recall/reply; the
        // rejected member becomes one diagnostic.
        assert_eq!(outcome.report.receipts.len(), 2);
        assert_eq!(outcome.report.receipts[0].item_id.as_str(), "0");
        assert_eq!(outcome.report.receipts[1].item_id.as_str(), "2");
        assert_eq!(outcome.report.diagnostics.len(), 1);
        assert_eq!(
            outcome.report.diagnostics[0].kind,
            crate::domain::PipelineDiagnosticKind::DeliveryFailed
        );
        assert_eq!(outcome.effects.store_commands.len(), 2);
    }

    use crate::delivery::topic_recovery::{ArchiveTopicRecovery, ArchiveTopicRecoveryOutcome};

    #[derive(Clone)]
    struct FakeRecovery {
        outcome: ArchiveTopicRecoveryOutcome,
        calls: Arc<Mutex<Vec<(i64, i32)>>>,
    }

    impl FakeRecovery {
        fn new(outcome: ArchiveTopicRecoveryOutcome) -> Self {
            Self {
                outcome,
                calls: Arc::new(Mutex::new(Vec::new())),
            }
        }

        fn calls(&self) -> Vec<(i64, i32)> {
            self.calls.lock().unwrap().clone()
        }
    }

    impl ArchiveTopicRecovery for FakeRecovery {
        fn recover_deleted_topic<'a>(
            &'a self,
            tg_chat_id: i64,
            tg_topic_id: i32,
        ) -> std::pin::Pin<
            Box<dyn std::future::Future<Output = ArchiveTopicRecoveryOutcome> + Send + 'a>,
        > {
            self.calls.lock().unwrap().push((tg_chat_id, tg_topic_id));
            let outcome = self.outcome.clone();
            Box::pin(async move { outcome })
        }
    }

    /// The rejection a dead topic actually produces on a reply-less send: the reply-id 400 family,
    /// where the only message id in the request was the topic id (attribution rule R2).
    fn dead_topic_rejection() -> TelegramDeliveryError {
        TelegramDeliveryError::failed("rpc error 400: MSG_ID_INVALID").with_retry_without_reply()
    }

    fn video(url: &str) -> MessagePart {
        MessagePart::Media(MediaPart {
            kind: MediaKind::Video,
            source: MediaSource::Url(url.to_owned()),
            filename: None,
            mime: None,
            caption: Vec::new(),
            size: None,
            duration_ms: None,
            dimensions: None,
        })
    }

    fn recreated_diagnostics(outcome: &super::TelegramDeliveryOutcome) -> usize {
        outcome
            .report
            .diagnostics
            .iter()
            .filter(|diagnostic| {
                diagnostic.kind == crate::domain::PipelineDiagnosticKind::ArchiveTopicRecreated
            })
            .count()
    }

    #[tokio::test]
    async fn recreates_a_deleted_archive_topic_and_resends() {
        let rendered = TelegramRenderer
            .render(resolved(vec![MessagePart::text("hello")]))
            .unwrap();
        let sender =
            FakeTelegramSender::new(vec![Err(dead_topic_rejection()), Ok(telegram_ref(900))]);
        let recovery =
            FakeRecovery::new(ArchiveTopicRecoveryOutcome::Recreated { new_topic_id: 99 });
        let deliverer = TelegramDeliverer::new(sender.clone())
            .with_archive_topic_recovery(Arc::new(recovery.clone()));

        let outcome = deliverer.deliver(rendered).await.unwrap();

        assert_eq!(recovery.calls(), vec![(-100, 88)]);
        let sent = sender.sent();
        assert_eq!(sent.len(), 2, "one rejected attempt, one resend");
        assert_eq!(sent[0].target.topic_id, Some(88));
        assert_eq!(sent[1].target.topic_id, Some(99), "resent to the new topic");
        assert_eq!(outcome.report.receipts.len(), 1, "the resend delivered");
        assert_eq!(outcome.effects.store_commands.len(), 1);
        assert_eq!(recreated_diagnostics(&outcome), 1);
    }

    #[tokio::test]
    async fn reply_strip_precedes_topic_recovery_when_the_item_has_a_reply() {
        // With a user reply riding the same field as the topic id, the 400 is ambiguous: first the
        // existing strip-reply degrade runs; only when the stripped resend fails identically (the
        // topic id was the culprit) does the recovery kick in.
        let mut resolved = resolved(vec![MessagePart::text("hello")]);
        resolved.context.stage.reply_to =
            Some(crate::domain::ResolvedReply::Telegram(telegram_ref(555)));
        let rendered = TelegramRenderer.render(resolved).unwrap();
        let sender = FakeTelegramSender::new(vec![
            Err(dead_topic_rejection()),
            Err(dead_topic_rejection()),
            Ok(telegram_ref(900)),
        ]);
        let recovery =
            FakeRecovery::new(ArchiveTopicRecoveryOutcome::Recreated { new_topic_id: 99 });
        let deliverer = TelegramDeliverer::new(sender.clone())
            .with_archive_topic_recovery(Arc::new(recovery.clone()));

        let outcome = deliverer.deliver(rendered).await.unwrap();

        let sent = sender.sent();
        assert_eq!(sent.len(), 3);
        assert_eq!(sent[0].reply_to_msg, Some(555));
        assert_eq!(sent[0].target.topic_id, Some(88));
        assert_eq!(sent[1].reply_to_msg, None, "reply stripped first");
        assert_eq!(sent[1].target.topic_id, Some(88));
        assert_eq!(sent[2].reply_to_msg, None);
        assert_eq!(sent[2].target.topic_id, Some(99));
        assert_eq!(recovery.calls(), vec![(-100, 88)]);
        assert_eq!(outcome.report.receipts.len(), 1);
        assert!(
            outcome
                .report
                .diagnostics
                .iter()
                .any(|diagnostic| diagnostic.kind
                    == crate::domain::PipelineDiagnosticKind::ReplyMappingMissing)
        );
        assert_eq!(recreated_diagnostics(&outcome), 1);
    }

    #[tokio::test]
    async fn topic_closed_is_a_plain_failure_without_recovery() {
        // TOPIC_CLOSED means the topic still exists — recreating it would fork the archive
        // history — so it must stay an ordinary deterministic failure.
        let rendered = TelegramRenderer
            .render(resolved(vec![MessagePart::text("hello")]))
            .unwrap();
        let sender = FakeTelegramSender::new(vec![Err(TelegramDeliveryError::failed(
            "rpc error 400: TOPIC_CLOSED",
        ))]);
        let recovery =
            FakeRecovery::new(ArchiveTopicRecoveryOutcome::Recreated { new_topic_id: 99 });
        let deliverer = TelegramDeliverer::new(sender.clone())
            .with_archive_topic_recovery(Arc::new(recovery.clone()));

        let outcome = deliverer.deliver(rendered).await.unwrap();

        assert!(recovery.calls().is_empty(), "no recovery attempt");
        assert_eq!(sender.sent().len(), 1, "no resend");
        assert!(outcome.report.receipts.is_empty());
        assert_eq!(
            outcome.report.diagnostics[0].kind,
            crate::domain::PipelineDiagnosticKind::DeliveryFailed
        );
        assert_eq!(recreated_diagnostics(&outcome), 0);
    }

    #[tokio::test]
    async fn does_not_recreate_when_the_topic_is_not_an_archive_topic() {
        // Guard G: the dead topic has no archive_topic row (e.g. an operator-created topic in the
        // management chat was deleted) — recovery declines and the failure stays plain.
        let rendered = TelegramRenderer
            .render(resolved(vec![MessagePart::text("hello")]))
            .unwrap();
        let sender = FakeTelegramSender::new(vec![Err(dead_topic_rejection())]);
        let recovery = FakeRecovery::new(ArchiveTopicRecoveryOutcome::NotArchiveTopic);
        let deliverer = TelegramDeliverer::new(sender.clone())
            .with_archive_topic_recovery(Arc::new(recovery.clone()));

        let outcome = deliverer.deliver(rendered).await.unwrap();

        assert_eq!(recovery.calls(), vec![(-100, 88)]);
        assert_eq!(sender.sent().len(), 1, "no resend without a recreation");
        assert!(outcome.report.receipts.is_empty());
        assert_eq!(
            outcome.report.diagnostics[0].kind,
            crate::domain::PipelineDiagnosticKind::DeliveryFailed
        );
        assert_eq!(recreated_diagnostics(&outcome), 0);
    }

    #[tokio::test]
    async fn keeps_the_failure_when_recreation_fails() {
        let rendered = TelegramRenderer
            .render(resolved(vec![MessagePart::text("hello")]))
            .unwrap();
        let sender = FakeTelegramSender::new(vec![Err(dead_topic_rejection())]);
        let recovery = FakeRecovery::new(ArchiveTopicRecoveryOutcome::Failed {
            message: "rpc error 420: FLOOD_WAIT".to_owned(),
        });
        let deliverer = TelegramDeliverer::new(sender.clone())
            .with_archive_topic_recovery(Arc::new(recovery.clone()));

        let outcome = deliverer.deliver(rendered).await.unwrap();

        assert_eq!(sender.sent().len(), 1, "no resend when recreation failed");
        assert!(outcome.report.receipts.is_empty());
        // Both the recreation failure and the item's own failure are surfaced; the next message
        // retries the recovery (the archive row is kept by the service).
        assert!(
            outcome
                .report
                .diagnostics
                .iter()
                .all(|diagnostic| diagnostic.kind
                    == crate::domain::PipelineDiagnosticKind::DeliveryFailed)
        );
        assert!(outcome.report.diagnostics.len() >= 2);
        assert_eq!(recreated_diagnostics(&outcome), 0);
    }

    #[tokio::test]
    async fn album_members_rejected_by_a_dead_topic_are_resent_to_the_new_topic() {
        // Mirrors the reply-strip retry: only the REJECTED members are resent — other members may
        // already be delivered (a >10-item run is chunked into several RPCs).
        let rendered = TelegramRenderer
            .render(resolved(vec![
                image("https://example.com/a.png"),
                image("https://example.com/b.png"),
            ]))
            .unwrap();
        let sender = FakeTelegramSender::new(vec![
            Ok(telegram_ref(900)),
            Err(dead_topic_rejection()),
            Ok(telegram_ref(901)),
        ]);
        let recovery =
            FakeRecovery::new(ArchiveTopicRecoveryOutcome::Recreated { new_topic_id: 99 });
        let deliverer = TelegramDeliverer::new(sender.clone())
            .with_archive_topic_recovery(Arc::new(recovery.clone()));

        let outcome = deliverer.deliver(rendered).await.unwrap();

        let sent = sender.sent();
        assert_eq!(
            sent.len(),
            3,
            "two first-attempt members + one resent member"
        );
        assert_eq!(sent[2].item_id, "1", "only the rejected member is resent");
        assert_eq!(sent[2].target.topic_id, Some(99));
        assert_eq!(outcome.report.receipts.len(), 2);
        assert_eq!(recovery.calls(), vec![(-100, 88)]);
        assert_eq!(recreated_diagnostics(&outcome), 1);
    }

    #[tokio::test]
    async fn mid_delivery_topic_death_skips_the_reply_strip_when_the_reply_member_succeeded() {
        // The topic dies BETWEEN two chunks of a reply-carrying album: the reply member (the run's
        // first item) is already delivered when the later members hit the dead topic. The reply
        // cannot be the rejection's fault, so the degrade must skip the reply-strip resend (which
        // would burn one more send into the dead topic) and its ReplyMappingMissing diagnostic,
        // attributing the failure straight to the deleted topic.
        let mut resolved = resolved(vec![
            image("https://example.com/a.png"),
            image("https://example.com/b.png"),
            image("https://example.com/c.png"),
        ]);
        resolved.context.stage.reply_to =
            Some(crate::domain::ResolvedReply::Telegram(telegram_ref(555)));
        let rendered = TelegramRenderer.render(resolved).unwrap();
        let sender = FakeTelegramSender::new(vec![
            Ok(telegram_ref(900)),
            Err(dead_topic_rejection()),
            Err(dead_topic_rejection()),
            Ok(telegram_ref(901)),
            Ok(telegram_ref(902)),
        ]);
        let recovery =
            FakeRecovery::new(ArchiveTopicRecoveryOutcome::Recreated { new_topic_id: 99 });
        let deliverer = TelegramDeliverer::new(sender.clone())
            .with_archive_topic_recovery(Arc::new(recovery.clone()));

        let outcome = deliverer.deliver(rendered).await.unwrap();

        let sent = sender.sent();
        assert_eq!(
            sent.len(),
            5,
            "three first-attempt members + two resent members — no reply-strip attempt in between"
        );
        assert_eq!(sent[3].target.topic_id, Some(99));
        assert_eq!(sent[4].target.topic_id, Some(99));
        assert!(
            !outcome.report.diagnostics.iter().any(|diagnostic| {
                diagnostic.kind == crate::domain::PipelineDiagnosticKind::ReplyMappingMissing
            }),
            "a rejection the reply member did not share must not be blamed on the reply"
        );
        assert_eq!(outcome.report.receipts.len(), 3);
        assert_eq!(recovery.calls(), vec![(-100, 88)]);
        assert_eq!(recreated_diagnostics(&outcome), 1);
    }

    #[tokio::test]
    async fn recreates_at_most_once_per_delivery() {
        // Two independent (non-album) items both hitting the dead-topic signature: the recreation
        // runs once; the second item just follows the already-updated live target and its failure
        // is reported normally.
        let rendered = TelegramRenderer
            .render(resolved(vec![
                video("https://example.com/a.mp4"),
                video("https://example.com/b.mp4"),
            ]))
            .unwrap();
        let sender = FakeTelegramSender::new(vec![
            Err(dead_topic_rejection()),
            Err(dead_topic_rejection()),
            Err(dead_topic_rejection()),
        ]);
        let recovery =
            FakeRecovery::new(ArchiveTopicRecoveryOutcome::Recreated { new_topic_id: 99 });
        let deliverer = TelegramDeliverer::new(sender.clone())
            .with_archive_topic_recovery(Arc::new(recovery.clone()));

        let outcome = deliverer.deliver(rendered).await.unwrap();

        assert_eq!(recovery.calls().len(), 1, "one recreation per deliver()");
        let sent = sender.sent();
        assert_eq!(sent.len(), 3, "item0, item0 resend, item1 — no second loop");
        assert_eq!(sent[1].target.topic_id, Some(99));
        assert_eq!(
            sent[2].target.topic_id,
            Some(99),
            "later items follow the live target"
        );
        assert!(outcome.report.receipts.is_empty());
        assert_eq!(recreated_diagnostics(&outcome), 1);
    }
}
