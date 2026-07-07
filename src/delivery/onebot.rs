use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use tokio::sync::Semaphore;

use crate::domain::{
    DeliveredMessageRef, DeliveryReceipt, DeliveryReport, DeliveryTarget, Endpoint, MediaSource,
    MessagePart, OneBotRenderMessage, PipelineDiagnosticKind, PipelineEffects,
    RemoteDeliveryTarget, RemoteResolvedMessageRef, RenderItem, RenderedMessage, SourceMessageRef,
};
use crate::services::PendingSelfSend;

#[derive(Clone)]
pub struct OneBotDeliverer<S> {
    sender: S,
    pending_self_send: Arc<PendingSelfSend>,
}

impl<S> OneBotDeliverer<S>
where
    S: OneBotSender,
{
    pub fn new(sender: S) -> Self {
        Self::with_pending_self_send(sender, Arc::new(PendingSelfSend::new()))
    }

    /// Build a deliverer sharing an existing self-send guard with the remote->telegram dedup, so the
    /// echo of every message relayed here is suppressed on that lane. The plain [`Self::new`] gets a
    /// private, never-shared guard (effectively inert), which is what tests want.
    pub fn with_pending_self_send(sender: S, pending_self_send: Arc<PendingSelfSend>) -> Self {
        Self {
            sender,
            pending_self_send,
        }
    }

    /// Point this deliverer at a shared self-send guard after construction (used by the pipeline
    /// builder so the same guard backs both directions).
    pub fn set_pending_self_send(&mut self, pending_self_send: Arc<PendingSelfSend>) {
        self.pending_self_send = pending_self_send;
    }

    /// The target endpoint's resident-byte budget, delegating to the
    /// underlying sender so the pipeline can reserve BEFORE downloading media. `None` when the sender
    /// is unbudgeted (tests / non-routing senders).
    pub async fn resident_byte_budget(&self, endpoint: &Endpoint) -> Option<ResidentByteBudget> {
        self.sender.resident_byte_budget(endpoint).await
    }

    pub async fn deliver(
        &self,
        rendered: RenderedMessage<OneBotRenderMessage>,
    ) -> Result<OneBotDeliveryOutcome, OneBotDeliverError> {
        let DeliveryTarget::Remote(target) = &rendered.resolved.context.stage.target else {
            return Err(OneBotDeliverError::NonRemoteTarget);
        };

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

        for item in &rendered.plan.items {
            for loss in &item.losses {
                report.record_diagnostic(PipelineDiagnosticKind::RenderLoss, loss.reason.clone());
            }

            match self.sender.send(target, item).await {
                Ok(message) => {
                    // Record this relay in the self-send guard the instant the send resolves, keyed by
                    // the remote-assigned msg id. WeChat echoes our own outgoing message back
                    // (`message_sent`) carrying the SAME id; that echo can reach the remote->telegram
                    // dedup READ before this relay's mapping WRITE commits (a different lane), so the
                    // mapping-based dedup (gate 2) misses it. Publishing the id here — in memory, with
                    // no DB-commit latency, before the echo finishes traversing normalize + lane
                    // enqueue + resolve — lets the echo lane suppress it by id, for ANY content type.
                    // See services::pending_self_send.
                    self.pending_self_send
                        .record(target.remote_chat_id, &message.msg_id);
                    // Send receipt: the remote assigned `remote_msg_id`, logged
                    // the instant the send resolves — BEFORE the mapping-write effect runs — so the
                    // send/echo race is reconstructable from logs alone. The echo's dedup line and
                    // any mapping-overwrite WARN print this SAME remote_msg_id, which is the natural
                    // correlation key across the two concurrent lanes.
                    if let SourceMessageRef::Telegram { msg_id, .. } =
                        &rendered.resolved.context.common.source
                    {
                        log::debug!(
                            "onebot send receipt: tg_msg_id={} -> remote_chat_id={} remote_msg_id={} item={}",
                            msg_id,
                            message.remote_chat_id.0,
                            message.msg_id,
                            item.item_id.as_str(),
                        );
                    }
                    report.push_receipt(DeliveryReceipt {
                        item_id: item.item_id.clone(),
                        target: DeliveredMessageRef::Remote(message),
                    })
                }
                Err(error) => report.record_diagnostic(error.kind, error.message),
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

        Ok(OneBotDeliveryOutcome { report, effects })
    }
}

pub trait OneBotSender: Send + Sync {
    fn send<'a>(
        &'a self,
        target: &'a RemoteDeliveryTarget,
        item: &'a RenderItem<OneBotRenderMessage>,
    ) -> Pin<
        Box<dyn Future<Output = Result<RemoteResolvedMessageRef, OneBotDeliveryError>> + Send + 'a>,
    >;

    /// The per-endpoint resident-byte budget: the pipeline acquires a
    /// reservation from it BEFORE downloading media, so the raw bytes are bounded per endpoint across
    /// concurrent lanes — not only the post-download encode window the sender stage could bound.
    /// `None` = unbudgeted (tests, non-routing senders). The routing registry returns the endpoint's
    /// shared budget paired with its capacity (so the caller can cap a single message's reservation
    /// at the pool size and the acquire always eventually succeeds).
    fn resident_byte_budget<'a>(
        &'a self,
        _endpoint: &'a Endpoint,
    ) -> Pin<Box<dyn Future<Output = Option<ResidentByteBudget>> + Send + 'a>> {
        Box::pin(async { None })
    }
}

/// A per-endpoint resident-byte budget handle: the shared semaphore plus its total capacity, so a
/// caller can cap a single message's reservation weight at the pool size.
#[derive(Clone, Debug)]
pub struct ResidentByteBudget {
    pub semaphore: Arc<Semaphore>,
    pub capacity: usize,
    /// Keeps the endpoint's OTHER budget members (call slots, inbound bytes) alive while the
    /// pipeline holds this handle. The registry's budget map holds only weak handles and re-shares
    /// budgets across reconnects only while EVERY member still has a strong holder; during a
    /// disconnect the in-flight reservation may be the sole holder left, and without this the
    /// reconnect would mint a fresh pool — momentarily doubling the per-endpoint byte cap. Empty
    /// for unbudgeted senders (tests). Opaque on purpose: the delivery layer never touches it.
    pub group_keepalive: Vec<Arc<Semaphore>>,
}

/// base64-encoded length of `raw_len` raw bytes — 4 output chars per 3 input bytes, padded up.
/// Same arithmetic as `onebot_base64_wire_len` in the adapter; kept here so the pre-download
/// reservation does not depend on the OneBot adapter layer.
fn base64_len(raw_len: usize) -> usize {
    raw_len.div_ceil(3).saturating_mul(4)
}

/// Resident-byte reservation weight for the inline media in a message.
/// For each media/sticker it sums the raw bytes plus the base64 it is encoded into.
///
/// `unknown_raw_cap` controls how a **size-unknown** `PlatformFile` (some photos, stickers — Telegram
/// did not report a size) is charged:
/// - `Some(cap)` (the **baseline**, before download): reserve the enricher's per-download cap
///   (`max_download_bytes`) so the media is gated against the endpoint budget BEFORE its bytes are
///   downloaded — this prevents a cross-lane pile-up of un-charged downloads. The pipeline shrinks
///   this to the actual size after download.
/// - `None` (the post-download **true-up**): a still-`PlatformFile` reference contributes 0 (not
///   resident); every downloaded media is now `Bytes` and counted by its actual length.
///
/// Render moves the raw bytes (does not clone them), so raw + base64 is the dominant resident
/// peak; the brief wire-serialization copy during a single in-flight send is an uncovered bounded
/// transient. Saturating; the caller caps the total at the endpoint budget capacity.
pub fn inline_media_reservation_bytes(
    parts: &[MessagePart],
    unknown_raw_cap: Option<usize>,
) -> usize {
    parts
        .iter()
        .map(|part| inline_part_reservation(part, unknown_raw_cap))
        .fold(0usize, usize::saturating_add)
}

fn inline_part_reservation(part: &MessagePart, unknown_raw_cap: Option<usize>) -> usize {
    match part {
        MessagePart::Media(media) => {
            inline_source_reservation(media.size, &media.source, unknown_raw_cap)
        }
        MessagePart::Sticker(sticker) => {
            inline_source_reservation(sticker.size, &sticker.source, unknown_raw_cap)
        }
        _ => 0,
    }
}

fn inline_source_reservation(
    size: Option<u64>,
    source: &MediaSource,
    unknown_raw_cap: Option<usize>,
) -> usize {
    let raw = match source {
        // `PlatformFile`: a known size hint counts now; an unknown size counts the enricher's download
        // cap at baseline (so it is gated BEFORE download) and 0 at the post-download true-up (it is
        // resident `Bytes` by then, or — if not downloaded — not resident).
        MediaSource::PlatformFile { .. } => {
            match size.and_then(|size| usize::try_from(size).ok()) {
                Some(raw) => raw,
                None => match unknown_raw_cap {
                    Some(cap) => cap,
                    None => return 0,
                },
            }
        }
        // Already-resident bytes (post-enrich, or an inline source): reserve their actual length.
        MediaSource::Bytes { bytes } => bytes.len(),
        // Not inlined as base64 by this path.
        MediaSource::Url(_) => return 0,
    };
    raw.saturating_add(base64_len(raw))
}

/// The resident-byte reservation a single **size-unknown** inline media charges against the endpoint
/// budget at baseline, given the enricher's per-download cap. Every Telegram photo reports no size
/// (`size == None`), so it reserves this much BEFORE download; if it exceeds the endpoint's whole
/// resident-byte budget the message is oversized and rejected pre-download. Startup config
/// validation uses this to reject a `max_download_bytes` that would make every photo undeliverable.
/// Mirrors [`inline_media_reservation_bytes`] for a one-size-unknown-media message.
pub fn size_unknown_media_baseline_reservation(download_cap: usize) -> usize {
    download_cap.saturating_add(base64_len(download_cap))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OneBotDeliveryError {
    pub kind: PipelineDiagnosticKind,
    pub message: String,
}

impl OneBotDeliveryError {
    pub fn failed(message: impl Into<String>) -> Self {
        Self {
            kind: PipelineDiagnosticKind::DeliveryFailed,
            message: message.into(),
        }
    }

    pub fn unknown(message: impl Into<String>) -> Self {
        Self {
            kind: PipelineDiagnosticKind::DeliveryUnknown,
            message: message.into(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OneBotDeliveryOutcome {
    pub report: DeliveryReport,
    pub effects: PipelineEffects,
}

#[derive(Debug, thiserror::Error, Clone, Copy, PartialEq, Eq)]
pub enum OneBotDeliverError {
    #[error("OneBot deliverer requires a remote delivery target")]
    NonRemoteTarget,
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;
    use std::future::Future;
    use std::pin::Pin;
    use std::sync::{Arc, Mutex};

    use super::{OneBotDeliverer, OneBotSender};
    use crate::domain::{
        BridgeDirection, BridgeMessage, DeliveryTarget, DisplayContext, Endpoint, ImType,
        IngestedMessage, MediaKind, MediaPart, MediaSource, MessageFlags, MessagePart,
        OneBotRenderMessage, PeerType, RemoteChatId, RemoteDeliveryTarget,
        RemoteResolvedMessageRef, RenderItem, ResolvedStage, Sender, SenderIdentity, SourceChat,
        SourceMessageRef, StoreCommand, TelegramChatRef,
    };
    use crate::render::OneBotRenderer;
    use crate::services::PendingSelfSend;

    #[derive(Clone)]
    struct FakeOneBotSender {
        outcomes:
            Arc<Mutex<VecDeque<Result<RemoteResolvedMessageRef, super::OneBotDeliveryError>>>>,
        sent: Arc<Mutex<Vec<SentItem>>>,
    }

    #[derive(Debug, Clone, PartialEq, Eq)]
    struct SentItem {
        target: RemoteDeliveryTarget,
        content: String,
        reply_msg_id: Option<String>,
    }

    impl FakeOneBotSender {
        fn new(
            outcomes: Vec<Result<RemoteResolvedMessageRef, super::OneBotDeliveryError>>,
        ) -> Self {
            Self {
                outcomes: Arc::new(Mutex::new(VecDeque::from(outcomes))),
                sent: Arc::new(Mutex::new(Vec::new())),
            }
        }

        fn sent(&self) -> Vec<SentItem> {
            self.sent.lock().unwrap().clone()
        }
    }

    impl OneBotSender for FakeOneBotSender {
        fn send<'a>(
            &'a self,
            target: &'a RemoteDeliveryTarget,
            item: &'a RenderItem<OneBotRenderMessage>,
        ) -> Pin<
            Box<
                dyn Future<Output = Result<RemoteResolvedMessageRef, super::OneBotDeliveryError>>
                    + Send
                    + 'a,
            >,
        > {
            let target = target.clone();
            let content = item.target.content.clone();
            let reply_msg_id = item
                .target
                .reply_to
                .as_ref()
                .map(|reply| reply.msg_id.clone());
            let this = self.clone();

            Box::pin(async move {
                this.sent.lock().unwrap().push(SentItem {
                    target,
                    content,
                    reply_msg_id,
                });
                this.outcomes
                    .lock()
                    .unwrap()
                    .pop_front()
                    .expect("fake sender outcome")
            })
        }
    }

    fn resolved(parts: Vec<MessagePart>) -> crate::domain::ResolvedMessage {
        let chat = TelegramChatRef { chat_id: -100 };
        let message = BridgeMessage {
            source: SourceMessageRef::Telegram {
                chat: chat.clone(),
                msg_id: 42,
            },
            chat: SourceChat::Telegram(chat),
            sender: Sender {
                identity: SenderIdentity::Telegram { user_id: 7 },
                display_name: "Duo".to_owned(),
            },
            timestamp: 1,
            reply_to: None,
            thread: None,
            parts,
            flags: MessageFlags::default(),
        };

        IngestedMessage::new(BridgeDirection::TelegramToRemote, message).into_resolved(
            ResolvedStage {
                remote_chat_id: RemoteChatId(9),
                remote_sender_id: None,
                target: DeliveryTarget::Remote(RemoteDeliveryTarget::new(
                    Endpoint::new(ImType::Qq, "10001"),
                    RemoteChatId(9),
                    PeerType::Group,
                    "42",
                )),
                reply_to: None,
                display: DisplayContext::default(),
            },
        )
    }

    #[tokio::test]
    async fn delivers_onebot_plan_and_builds_mapping_effects() {
        let rendered = OneBotRenderer
            .render(resolved(vec![MessagePart::text("hello")]))
            .unwrap();
        let sender = FakeOneBotSender::new(vec![Ok(RemoteResolvedMessageRef {
            remote_chat_id: RemoteChatId(9),
            msg_id: "r900".to_owned(),
        })]);
        let deliverer = OneBotDeliverer::new(sender.clone());

        let outcome = deliverer.deliver(rendered).await.unwrap();

        assert_eq!(sender.sent().len(), 1);
        assert_eq!(sender.sent()[0].target.remote_id, "42");
        assert_eq!(sender.sent()[0].content, "hello");
        assert_eq!(outcome.effects.store_commands.len(), 1);

        let StoreCommand::SaveMessageMapping(draft) = &outcome.effects.store_commands[0] else {
            unreachable!();
        };
        assert_eq!(draft.remote_chat_id, RemoteChatId(9));
        assert_eq!(draft.remote_msg_id, "r900");
        assert_eq!(draft.tg_msg_id, 42);
    }

    fn image_part() -> MessagePart {
        MessagePart::Media(MediaPart {
            kind: MediaKind::Image,
            source: MediaSource::PlatformFile {
                id: "file-1".to_owned(),
            },
            filename: None,
            mime: None,
            caption: Vec::new(),
            size: None,
            duration_ms: None,
            dimensions: None,
        })
    }

    #[tokio::test]
    async fn caption_less_media_relay_records_remote_msg_id_in_shared_guard() {
        // The send side of the 13:27 fix: relaying a caption-less image (no text to key on) must record
        // the remote-assigned msg id in the SHARED guard, so the remote->telegram lane can suppress its
        // `message_sent` echo by id before the cross-lane mapping write commits.
        let rendered = OneBotRenderer.render(resolved(vec![image_part()])).unwrap();
        let sender = FakeOneBotSender::new(vec![Ok(RemoteResolvedMessageRef {
            remote_chat_id: RemoteChatId(9),
            msg_id: "r900".to_owned(),
        })]);
        let guard = Arc::new(PendingSelfSend::new());
        let deliverer = OneBotDeliverer::with_pending_self_send(sender, guard.clone());

        deliverer.deliver(rendered).await.unwrap();

        // The echo lane, consuming by the SAME id, finds the entry → suppresses the dup.
        assert!(
            guard.try_consume(RemoteChatId(9), "r900"),
            "a caption-less media relay records its remote msg id for the echo lane"
        );
    }

    #[tokio::test]
    async fn text_relay_records_its_remote_msg_id_uniformly() {
        // Text takes the SAME content-agnostic path: it records the remote msg id (not a content
        // fingerprint). A different id is never matched, so a genuine remote message is not suppressed.
        let rendered = OneBotRenderer
            .render(resolved(vec![MessagePart::text("hello")]))
            .unwrap();
        let sender = FakeOneBotSender::new(vec![Ok(RemoteResolvedMessageRef {
            remote_chat_id: RemoteChatId(9),
            msg_id: "r900".to_owned(),
        })]);
        let guard = Arc::new(PendingSelfSend::new());
        let deliverer = OneBotDeliverer::with_pending_self_send(sender, guard.clone());

        deliverer.deliver(rendered).await.unwrap();

        assert!(
            !guard.try_consume(RemoteChatId(9), "other-id"),
            "an unrelated id is never suppressed"
        );
        assert!(
            guard.try_consume(RemoteChatId(9), "r900"),
            "a text relay records its remote msg id, just like media"
        );
    }

    #[tokio::test]
    async fn failed_send_records_delivery_failed_diagnostic_and_no_receipt() {
        // OneBot renders a whole message into ONE primary item (unlike Telegram's per-album-item
        // plan), so the failure case to cover is a single item whose send fails: the report keeps no
        // receipt, saves no mapping, and surfaces a DeliveryFailed diagnostic through the effects —
        // mirroring how a real OneBot delivery failure replies back to the Telegram source.
        let rendered = OneBotRenderer
            .render(resolved(vec![MessagePart::text("hello")]))
            .unwrap();
        let sender = FakeOneBotSender::new(vec![Err(super::OneBotDeliveryError::failed(
            "endpoint rejected the message",
        ))]);
        let deliverer = OneBotDeliverer::new(sender.clone());

        let outcome = deliverer.deliver(rendered).await.unwrap();

        assert_eq!(sender.sent().len(), 1);
        assert!(outcome.report.receipts.is_empty());
        assert_eq!(outcome.report.diagnostics.len(), 1);
        assert_eq!(
            outcome.report.diagnostics[0].kind,
            crate::domain::PipelineDiagnosticKind::DeliveryFailed
        );
        assert!(outcome.effects.store_commands.is_empty());
        assert_eq!(outcome.effects.diagnostics.len(), 1);
    }

    #[tokio::test]
    async fn render_losses_are_recorded_as_diagnostics_alongside_a_receipt() {
        // A render loss on the (successfully delivered) item must still surface as a RenderLoss
        // diagnostic. The OneBot renderer folds unsupported parts into fallback text without
        // recording a loss, so inject one onto the rendered item to exercise the deliver loop's
        // loss → diagnostic branch directly.
        let mut rendered = OneBotRenderer
            .render(resolved(vec![MessagePart::text("hello")]))
            .unwrap();
        rendered.plan.items[0]
            .losses
            .push(crate::domain::RenderLoss {
                source_part: None,
                reason: "card rendered as fallback text".to_owned(),
                fallback: Vec::new(),
            });
        let sender = FakeOneBotSender::new(vec![Ok(RemoteResolvedMessageRef {
            remote_chat_id: RemoteChatId(9),
            msg_id: "r901".to_owned(),
        })]);
        let deliverer = OneBotDeliverer::new(sender);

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

    #[test]
    fn inline_media_reservation_counts_known_bytes_and_defers_unknown_to_topup() {
        use crate::domain::{MediaKind, MediaPart, MediaSource};

        fn media(source: MediaSource, size: Option<u64>) -> MessagePart {
            MessagePart::Media(MediaPart {
                kind: MediaKind::Image,
                source,
                filename: None,
                mime: None,
                caption: Vec::new(),
                size,
                duration_ms: None,
                dimensions: None,
            })
        }

        // Known size hint: weight = size + base64(size). base64(900) = ceil(900/3)*4 = 1200 → 2100.
        // (The unknown-cap argument is irrelevant for a known-size media.)
        let known = media(MediaSource::PlatformFile { id: "f".to_owned() }, Some(900));
        assert_eq!(super::inline_media_reservation_bytes(&[known], None), 2100);

        // Already-resident Bytes (post-enrich): weight = len + base64(len). base64(30) = 40 → 70.
        let bytes = media(
            MediaSource::Bytes {
                bytes: vec![0u8; 30],
            },
            None,
        );
        assert_eq!(super::inline_media_reservation_bytes(&[bytes], None), 70);

        // Size-UNKNOWN PlatformFile: at the BASELINE (Some(cap)) it is gated at the download cap so it
        // is bounded before download; at the post-download TRUE-UP (None) it contributes 0 (not yet
        // resident, or already replaced by `Bytes`). base64(600)=800 → 1400 for cap=600.
        let unknown = media(MediaSource::PlatformFile { id: "f".to_owned() }, None);
        assert_eq!(
            super::inline_media_reservation_bytes(std::slice::from_ref(&unknown), Some(600)),
            1400
        );
        assert_eq!(super::inline_media_reservation_bytes(&[unknown], None), 0);

        // URL media and non-media parts reserve nothing; weights sum.
        let url = media(MediaSource::Url("http://x/y".to_owned()), Some(1 << 20));
        let text = MessagePart::text("hello");
        let known2 = media(MediaSource::PlatformFile { id: "g".to_owned() }, Some(900));
        assert_eq!(
            super::inline_media_reservation_bytes(&[url, text, known2], None),
            2100
        );
    }
}
