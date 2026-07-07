use super::ids::{RemoteChatId, RemotePartId};
use super::message::{
    BridgeEvent, BridgeMessage, MessageStatus, SourceMessageRef, TelegramMessageRef,
};
use super::remote::{Endpoint, PeerType};
use super::render::{RenderItemId, RenderPlan, TelegramTextEntity};

/// Which side of the bridge originated the message.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum BridgeDirection {
    /// A remote IM (e.g. QQ) message heading toward Telegram.
    RemoteToTelegram,
    /// A Telegram message heading toward a remote IM.
    TelegramToRemote,
}

/// A message travelling through the pipeline, parameterized by its current stage.
#[derive(Debug, Clone, PartialEq)]
pub struct PipelineMessage<Stage> {
    /// The platform-agnostic bridge message payload.
    pub message: BridgeMessage,
    /// Stage-dependent context accumulated as the message progresses.
    pub context: PipelineContext<Stage>,
}

/// A message that has been ingested but not yet route-resolved.
pub type IngestedMessage = PipelineMessage<IngestedStage>;
/// A message whose route has been resolved and is ready for rendering.
pub type ResolvedMessage = PipelineMessage<ResolvedStage>;
/// An event (e.g. recall/delete) that has been ingested but not yet resolved.
pub type IngestedEvent = PipelineEvent<IngestedStage>;
/// An event whose target and actions have been resolved.
pub type ResolvedEvent = PipelineEvent<EventResolvedStage>;

impl PipelineMessage<IngestedStage> {
    /// Creates a freshly ingested message with an empty diagnostic list.
    pub fn new(direction: BridgeDirection, message: BridgeMessage) -> Self {
        let context = PipelineContext::ingested(direction, message.source.clone());
        Self { message, context }
    }

    /// Promotes this ingested message to resolved by attaching routing information.
    pub fn into_resolved(self, stage: ResolvedStage) -> ResolvedMessage {
        PipelineMessage {
            message: self.message,
            context: self.context.resolve(stage),
        }
    }
}

impl<Stage> PipelineMessage<Stage> {
    /// Terminates this message's pipeline run, recording why it was dropped.
    pub fn skip(self, reason: SkipReason) -> SkippedMessage {
        SkippedMessage {
            message: self.message,
            common: self.context.common,
            reason,
        }
    }
}

/// An event (recall, delete, etc.) travelling through the pipeline, parameterized by stage.
#[derive(Debug, Clone, PartialEq)]
pub struct PipelineEvent<Stage> {
    /// The platform-agnostic bridge event payload.
    pub event: BridgeEvent,
    /// Stage-dependent context accumulated as the event progresses.
    pub context: PipelineContext<Stage>,
}

impl PipelineEvent<IngestedStage> {
    /// Creates a freshly ingested event with an empty diagnostic list.
    pub fn new(direction: BridgeDirection, event: BridgeEvent) -> Self {
        let context = PipelineContext::ingested(direction, event.source_ref());
        Self { event, context }
    }

    /// Promotes this ingested event to resolved by attaching target and actions.
    pub fn into_resolved(self, stage: EventResolvedStage) -> ResolvedEvent {
        PipelineEvent {
            event: self.event,
            context: self.context.resolve_event(stage),
        }
    }
}

impl<Stage> PipelineEvent<Stage> {
    /// Terminates this event's pipeline run, recording why it was dropped.
    pub fn skip(self, reason: EventSkipReason) -> SkippedEvent {
        SkippedEvent {
            event: self.event,
            common: self.context.common,
            reason,
        }
    }
}

/// A resolved message paired with its platform-specific render plan, ready for delivery.
#[derive(Debug, Clone, PartialEq)]
pub struct RenderedMessage<TargetMessage> {
    /// The resolved message that was rendered.
    pub resolved: ResolvedMessage,
    /// The platform-specific send plan produced by the renderer.
    pub plan: RenderPlan<TargetMessage>,
}

/// The result of attempting to resolve an ingested message's route.
// `Resolved` is the hot path (every delivered message) and only ~216 bytes larger than `Skipped`;
// the outcome lives briefly on the stack and is matched immediately, so boxing the common variant
// would add a per-message allocation for no real benefit.
#[allow(clippy::large_enum_variant)]
#[derive(Debug, Clone, PartialEq)]
pub enum ResolveOutcome {
    /// Route found; the message can proceed to rendering.
    Resolved(ResolvedMessage),
    /// No viable route; the message was dropped with a reason.
    Skipped(SkippedMessage),
}

/// The result of attempting to resolve an ingested event's target.
#[derive(Debug, Clone, PartialEq)]
pub enum EventResolveOutcome {
    /// Target found; the event can proceed to effect execution.
    Resolved(ResolvedEvent),
    /// No viable target; the event was dropped with a reason.
    Skipped(SkippedEvent),
}

impl ResolveOutcome {
    /// Returns `true` if the message was successfully resolved.
    pub fn is_resolved(&self) -> bool {
        matches!(self, Self::Resolved(_))
    }

    /// Returns `true` if the message was skipped during resolution.
    pub fn is_skipped(&self) -> bool {
        matches!(self, Self::Skipped(_))
    }
}

/// A message that was dropped during resolution, preserving its payload for diagnostics.
#[derive(Debug, Clone, PartialEq)]
pub struct SkippedMessage {
    /// The original bridge message that was not delivered.
    pub message: BridgeMessage,
    /// Context accumulated before the message was dropped.
    pub common: CommonContext,
    /// Why the message was dropped.
    pub reason: SkipReason,
}

/// An event that was dropped during resolution, preserving its payload for diagnostics.
#[derive(Debug, Clone, PartialEq)]
pub struct SkippedEvent {
    /// The original bridge event that was not processed.
    pub event: BridgeEvent,
    /// Context accumulated before the event was dropped.
    pub common: CommonContext,
    /// Why the event was dropped.
    pub reason: EventSkipReason,
}

/// Why an ingested message was dropped before delivery.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SkipReason {
    /// Already processed (deduplication).
    Duplicate,
    /// No configured route exists for this source chat.
    NoRoute,
    /// Matched a user-configured filter rule.
    Filtered,
    /// The message type is not supported by the bridge.
    Unsupported,
}

/// Why an ingested event was dropped before execution.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum EventSkipReason {
    /// Already processed (deduplication).
    Duplicate,
    /// No message mapping exists for the event's target.
    NoMapping,
    /// Matched a user-configured filter rule.
    Filtered,
    /// The event type is not supported by the bridge.
    Unsupported,
}

/// Carries direction, source ref, diagnostics, and stage-specific data through the pipeline.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PipelineContext<Stage> {
    /// Stage-independent context shared across all pipeline phases.
    pub common: CommonContext,
    /// Stage-specific payload (ingested, resolved, etc.).
    pub stage: Stage,
}

impl PipelineContext<IngestedStage> {
    /// Creates an ingested-stage context with an empty diagnostic list.
    pub fn ingested(direction: BridgeDirection, source: SourceMessageRef) -> Self {
        Self {
            common: CommonContext::new(direction, source),
            stage: IngestedStage,
        }
    }

    /// Transitions to the resolved stage, preserving accumulated diagnostics.
    pub fn resolve(self, stage: ResolvedStage) -> PipelineContext<ResolvedStage> {
        PipelineContext {
            common: self.common,
            stage,
        }
    }

    /// Transitions to the event-resolved stage, preserving accumulated diagnostics.
    pub fn resolve_event(self, stage: EventResolvedStage) -> PipelineContext<EventResolvedStage> {
        PipelineContext {
            common: self.common,
            stage,
        }
    }
}

impl<Stage> PipelineContext<Stage> {
    /// Which side of the bridge originated this item.
    pub fn direction(&self) -> BridgeDirection {
        self.common.direction
    }

    /// The originating message/event reference used for dedup and mapping.
    pub fn source(&self) -> &SourceMessageRef {
        &self.common.source
    }

    /// Non-fatal warnings and informational notes collected during processing.
    pub fn diagnostics(&self) -> &[PipelineDiagnostic] {
        &self.common.diagnostics
    }

    /// Appends a single diagnostic to this context.
    pub fn record_diagnostic(&mut self, kind: PipelineDiagnosticKind, message: impl Into<String>) {
        self.common.record_diagnostic(kind, message);
    }

    /// Appends multiple diagnostics to this context in bulk.
    pub fn extend_diagnostics(
        &mut self,
        diagnostics: impl IntoIterator<Item = PipelineDiagnostic>,
    ) {
        self.common.extend_diagnostics(diagnostics);
    }
}

impl PipelineContext<ResolvedStage> {
    /// Derives the remote-side mapping key when the source is a remote message.
    /// Returns `None` for Telegram-originated messages.
    pub fn remote_mapping_key(&self) -> Option<RemoteResolvedMessageRef> {
        match &self.common.source {
            SourceMessageRef::Remote { msg_id, .. } => Some(RemoteResolvedMessageRef {
                remote_chat_id: self.stage.remote_chat_id,
                msg_id: msg_id.clone(),
            }),
            SourceMessageRef::Telegram { .. } => None,
        }
    }

    /// Builds a mapping draft from a delivery receipt, linking the source and delivered messages.
    /// Fails if the receipt's target does not match the resolved delivery target.
    pub fn sent_mapping_draft(
        &self,
        receipt: &DeliveryReceipt,
        content: impl Into<String>,
    ) -> Result<MessageMappingDraft, MappingDraftError> {
        if !self.stage.target.matches_delivered(&receipt.target) {
            return Err(MappingDraftError::TargetMismatch);
        }

        match (&self.common.source, &receipt.target) {
            (SourceMessageRef::Remote { msg_id, .. }, DeliveredMessageRef::Telegram(target)) => {
                Ok(MessageMappingDraft {
                    remote_chat_id: self.stage.remote_chat_id,
                    remote_msg_id: msg_id.clone(),
                    remote_part_id: RemotePartId::new(receipt.item_id.as_str()),
                    // Remote -> Telegram: the resolver captured the remote sender for reply-routing.
                    remote_sender_id: self.stage.remote_sender_id.clone(),
                    tg_chat_id: target.chat.chat_id,
                    tg_msg_id: target.msg_id,
                    content: content.into(),
                    status: MessageStatus::Sent,
                })
            }
            (SourceMessageRef::Telegram { chat, msg_id }, DeliveredMessageRef::Remote(target))
                if target.remote_chat_id == self.stage.remote_chat_id =>
            {
                Ok(MessageMappingDraft {
                    remote_chat_id: target.remote_chat_id,
                    remote_msg_id: target.msg_id.clone(),
                    remote_part_id: RemotePartId::primary(),
                    // Telegram -> remote: the sender is a Telegram user, not a remote one.
                    remote_sender_id: None,
                    tg_chat_id: chat.chat_id,
                    tg_msg_id: *msg_id,
                    content: content.into(),
                    status: MessageStatus::Sent,
                })
            }
            _ => Err(MappingDraftError::DirectionMismatch),
        }
    }

    /// Converts a full delivery report into mapping drafts, turning invariant violations
    /// into diagnostics instead of propagating errors.
    pub fn mapping_draft_report(
        &self,
        report: DeliveryReport,
        mut content_for: impl FnMut(&DeliveryReceipt) -> String,
    ) -> MappingDraftReport {
        let mut draft_report = MappingDraftReport {
            drafts: Vec::new(),
            diagnostics: report.diagnostics,
        };

        for receipt in report.receipts {
            match self.sent_mapping_draft(&receipt, content_for(&receipt)) {
                Ok(draft) => draft_report.drafts.push(draft),
                Err(error) => draft_report.diagnostics.push(PipelineDiagnostic {
                    kind: PipelineDiagnosticKind::InvariantViolation,
                    message: error.diagnostic_message().to_owned(),
                }),
            }
        }

        draft_report
    }

    /// Produces the final pipeline effects (store commands + diagnostics) from a delivery report.
    pub fn delivery_effects(
        &self,
        report: DeliveryReport,
        content_for: impl FnMut(&DeliveryReceipt) -> String,
    ) -> PipelineEffects {
        PipelineEffects::from_mapping_draft_report(
            self.common.clone(),
            self.mapping_draft_report(report, content_for),
        )
    }
}

impl PipelineEvent<EventResolvedStage> {
    /// Converts this resolved event into pipeline effects by splitting its actions
    /// into store commands and notification commands.
    pub fn into_effects(self) -> PipelineEffects {
        PipelineEffects::from_event_actions(self.context.common, self.context.stage.actions)
    }
}

/// Opaque RAII baggage for bytes resident inside this pipeline item — e.g. inline media decoded at
/// an adapter boundary charges an endpoint residency budget and parks the permit here. Carried
/// verbatim through every stage like the timer and dropped when the lane job finishes with the
/// message, releasing the budget exactly when the bytes stop being resident (event channel, lane
/// mailbox, and in-flight processing are all covered). Clones share the underlying guards, so a
/// fan-out keeps the reservation alive until its last copy drops. Always-equal `PartialEq`/`Eq`
/// keeps [`CommonContext`]'s derives intact (accounting is ignored for equality, like timing).
#[derive(Clone, Default)]
pub struct ResidentGuard {
    guards: Vec<std::sync::Arc<dyn std::any::Any + Send + Sync>>,
}

impl ResidentGuard {
    /// Parks a guard (typically an owned semaphore permit) to be released with this item.
    pub fn attach(&mut self, guard: impl std::any::Any + Send + Sync) {
        self.guards.push(std::sync::Arc::new(guard));
    }

    pub fn is_empty(&self) -> bool {
        self.guards.is_empty()
    }
}

impl PartialEq for ResidentGuard {
    fn eq(&self, _: &Self) -> bool {
        true
    }
}

impl Eq for ResidentGuard {}

impl std::fmt::Debug for ResidentGuard {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "ResidentGuard({} guards)", self.guards.len())
    }
}

/// Stage-independent state carried through the entire pipeline: direction, source ref,
/// and accumulated diagnostics.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommonContext {
    /// Which side of the bridge this item originated from.
    pub direction: BridgeDirection,
    /// Reference to the originating message or event on its source platform.
    pub source: SourceMessageRef,
    /// Non-fatal warnings collected during processing.
    pub diagnostics: Vec<PipelineDiagnostic>,
    /// Per-message stage timer, carried verbatim through every stage and across the detached
    /// lane-job hand-off. A no-op unless `[telemetry].trace_timing` is enabled. Its always-equal
    /// `PartialEq/Eq` keeps this struct's derives intact (timing is ignored for equality).
    pub timer: crate::services::StageTimer,
    /// RAII baggage releasing byte-budget reservations when this item is done (see
    /// [`ResidentGuard`]). Empty for items that hold no budgeted resident bytes.
    pub resident_guard: ResidentGuard,
}

impl CommonContext {
    /// Creates a new context with an empty diagnostic list. Captures the timer's `ingress_at` off
    /// the lane (reads the global timing gate; a no-op + no allocation when disabled).
    pub fn new(direction: BridgeDirection, source: SourceMessageRef) -> Self {
        let timer = crate::services::StageTimer::new(direction, &source);
        Self {
            direction,
            source,
            diagnostics: Vec::new(),
            timer,
            resident_guard: ResidentGuard::default(),
        }
    }

    /// Appends a single diagnostic entry.
    pub fn record_diagnostic(&mut self, kind: PipelineDiagnosticKind, message: impl Into<String>) {
        self.diagnostics.push(PipelineDiagnostic {
            kind,
            message: message.into(),
        });
    }

    /// Appends multiple diagnostic entries in bulk.
    pub fn extend_diagnostics(
        &mut self,
        diagnostics: impl IntoIterator<Item = PipelineDiagnostic>,
    ) {
        self.diagnostics.extend(diagnostics);
    }
}

/// Marker for the ingested (pre-resolution) pipeline stage -- carries no extra data.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct IngestedStage;

/// Routing information produced by the resolver: where to deliver and how to display.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedStage {
    /// The database-assigned ID for the remote chat involved in this bridge pair.
    pub remote_chat_id: RemoteChatId,
    /// The remote message's sender id, carried into the persisted mapping so a `/rule` reply can
    /// resolve the exact sender. Set by the remote -> Telegram resolver (a remote user); `None` for
    /// the Telegram -> remote direction. See [`MessageMappingDraft::remote_sender_id`].
    pub remote_sender_id: Option<String>,
    /// Where the message should be delivered.
    pub target: DeliveryTarget,
    /// The resolved cross-platform reply reference, if this message is a reply.
    pub reply_to: Option<ResolvedReply>,
    /// Display hints for the renderer (sender name, badge, spoiler).
    pub display: DisplayContext,
}

/// Routing information produced by the event resolver: target and side-effects to execute.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EventResolvedStage {
    /// The cross-platform message reference that this event targets.
    pub target: ResolvedEventTarget,
    /// Side-effects to execute (store writes, notifications).
    pub actions: Vec<EventAction>,
}

/// Which platform-side message an event targets after cross-platform mapping lookup.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ResolvedEventTarget {
    /// The event targets a message on the remote IM side.
    Remote(RemoteResolvedMessageRef),
    /// The event targets a message on the Telegram side.
    Telegram(TelegramMessageRef),
}

/// A concrete side-effect that an event resolution produces.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EventAction {
    /// Persist a recall status for the given remote message in the store.
    MarkRemoteMessageRecalled(RemoteResolvedMessageRef),
    /// Send a human-readable notification to a Telegram chat.
    NotifyTelegram(TelegramEventNotification),
}

/// A text notification to be sent to a Telegram chat (e.g. "\[User\] recalled a message").
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TelegramEventNotification {
    /// The Telegram chat (and optional topic) to send to.
    pub target: TelegramDeliveryTarget,
    /// If set, the notification replies to this Telegram message.
    pub reply_to: Option<TelegramMessageRef>,
    /// Human-readable notification text.
    pub text: String,
    /// Formatting entities over [`Self::text`] (e.g. a strikethrough on the recall body).
    pub entities: Vec<TelegramTextEntity>,
}

/// Alias kept for backward compatibility.
pub type TelegramNotification = TelegramEventNotification;

/// The platform-specific destination for a resolved message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DeliveryTarget {
    /// Deliver to a Telegram chat (and optional topic).
    Telegram(TelegramDeliveryTarget),
    /// Deliver to a remote IM endpoint.
    Remote(RemoteDeliveryTarget),
}

impl DeliveryTarget {
    /// Returns the per-destination serial delivery lane key for ordering guarantees.
    pub fn lane_key(&self) -> DeliveryLaneKey {
        match self {
            Self::Telegram(target) => DeliveryLaneKey::Telegram {
                chat_id: target.chat_id,
                topic_id: target.topic_id,
            },
            Self::Remote(target) => DeliveryLaneKey::Remote {
                remote_chat_id: target.remote_chat_id,
            },
        }
    }

    /// Checks whether a delivery receipt's target belongs to this delivery target's chat.
    pub fn matches_delivered(&self, delivered: &DeliveredMessageRef) -> bool {
        match (self, delivered) {
            (Self::Telegram(target), DeliveredMessageRef::Telegram(delivered)) => {
                target.chat_id == delivered.chat.chat_id
            }
            (Self::Remote(target), DeliveredMessageRef::Remote(delivered)) => {
                target.remote_chat_id == delivered.remote_chat_id
            }
            _ => false,
        }
    }
}

/// Identifies a serial delivery lane so messages to the same destination are ordered.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum DeliveryLaneKey {
    /// Lane for a specific Telegram chat + optional topic.
    Telegram { chat_id: i64, topic_id: Option<i32> },
    /// Lane for a specific remote IM chat.
    Remote { remote_chat_id: RemoteChatId },
}

/// Telegram-side metadata captured at ingress, carried through the pipeline for routing
/// and message-mapping (packed chat type for PackedChat reconstruction, forum topic ID).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TelegramIngressMeta {
    pub tg_packed_type: i32,
    pub tg_topic_id: Option<i32>,
}

/// A Telegram chat (and optional forum topic) to deliver a message to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TelegramDeliveryTarget {
    /// Telegram chat ID (negative for groups/channels).
    pub chat_id: i64,
    /// Forum topic ID, if the chat uses topics.
    pub topic_id: Option<i32>,
}

/// A remote IM destination to deliver a message to, including the OneBot endpoint details.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteDeliveryTarget {
    /// The OneBot endpoint that owns this chat.
    pub endpoint: Endpoint,
    /// Database-assigned remote chat ID.
    pub remote_chat_id: RemoteChatId,
    /// Whether this is a group, private, or other peer type.
    pub peer_type: PeerType,
    /// Platform-native chat identifier (e.g. QQ group number).
    pub remote_id: String,
}

impl RemoteDeliveryTarget {
    /// Constructs a remote delivery target from its constituent identifiers.
    pub fn new(
        endpoint: Endpoint,
        remote_chat_id: RemoteChatId,
        peer_type: PeerType,
        remote_id: impl Into<String>,
    ) -> Self {
        Self {
            endpoint,
            remote_chat_id,
            peer_type,
            remote_id: remote_id.into(),
        }
    }
}

/// A cross-platform reply reference after mapping lookup.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ResolvedReply {
    /// The replied-to message lives on Telegram.
    Telegram(TelegramMessageRef),
    /// The replied-to message lives on a remote IM.
    Remote(RemoteResolvedMessageRef),
}

/// A fully resolved reference to a specific message on a remote IM.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteResolvedMessageRef {
    /// Database-assigned remote chat ID.
    pub remote_chat_id: RemoteChatId,
    /// Platform-native message identifier.
    pub msg_id: String,
}

/// Proof that a single render item was successfully sent to the target platform.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeliveryReceipt {
    /// Which render item this receipt corresponds to.
    pub item_id: RenderItemId,
    /// The platform-specific reference to the delivered message.
    pub target: DeliveredMessageRef,
}

/// Aggregates delivery outcomes: successful receipts and any per-item diagnostics.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct DeliveryReport {
    /// One receipt per successfully delivered render item.
    pub receipts: Vec<DeliveryReceipt>,
    /// Non-fatal warnings or errors encountered during delivery.
    pub diagnostics: Vec<PipelineDiagnostic>,
}

impl DeliveryReport {
    /// Creates an empty delivery report.
    pub fn new() -> Self {
        Self::default()
    }

    /// Creates a report with a single successful delivery receipt.
    pub fn delivered(receipt: DeliveryReceipt) -> Self {
        Self {
            receipts: vec![receipt],
            diagnostics: Vec::new(),
        }
    }

    /// Creates a report representing a complete delivery failure with no receipts.
    pub fn failed(kind: PipelineDiagnosticKind, message: impl Into<String>) -> Self {
        Self {
            receipts: Vec::new(),
            diagnostics: vec![PipelineDiagnostic {
                kind,
                message: message.into(),
            }],
        }
    }

    /// Appends a successful delivery receipt.
    pub fn push_receipt(&mut self, receipt: DeliveryReceipt) {
        self.receipts.push(receipt);
    }

    /// Appends a diagnostic entry to this report.
    pub fn record_diagnostic(&mut self, kind: PipelineDiagnosticKind, message: impl Into<String>) {
        self.diagnostics.push(PipelineDiagnostic {
            kind,
            message: message.into(),
        });
    }

    /// Returns `true` if no items were delivered and at least one diagnostic exists.
    pub fn is_complete_failure(&self) -> bool {
        self.receipts.is_empty() && !self.diagnostics.is_empty()
    }

    /// Returns `true` if some items were delivered but diagnostics were also recorded.
    pub fn has_partial_failure(&self) -> bool {
        !self.receipts.is_empty() && !self.diagnostics.is_empty()
    }
}

/// A platform-specific reference to a message that was actually sent/delivered.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DeliveredMessageRef {
    /// The delivered message on Telegram.
    Telegram(TelegramMessageRef),
    /// The delivered message on a remote IM.
    Remote(RemoteResolvedMessageRef),
}

/// A draft row linking a remote message part to its Telegram counterpart, ready for store persistence.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MessageMappingDraft {
    /// Database-assigned remote chat ID.
    pub remote_chat_id: RemoteChatId,
    /// Platform-native message ID on the remote side.
    pub remote_msg_id: String,
    /// Which part of a multi-part remote message this mapping covers.
    pub remote_part_id: RemotePartId,
    /// The remote message's *sender* id, captured for `/rule` reply-routing: replying to a bridged
    /// message resolves this sender's panel even for a group member (whose id differs from the chat).
    /// Populated only for the remote -> Telegram direction (the sender is then a remote user); `None`
    /// for Telegram -> remote (the sender is a Telegram user) and for legacy rows.
    pub remote_sender_id: Option<String>,
    /// Telegram chat ID where the bridged message was sent.
    pub tg_chat_id: i64,
    /// Telegram message ID of the bridged message.
    pub tg_msg_id: i32,
    /// A content preview for diagnostics and reverse lookups.
    pub content: String,
    /// Current lifecycle status of the mapping (sent, recalled, etc.).
    pub status: MessageStatus,
}

/// Collects mapping drafts and any diagnostics produced while building them.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct MappingDraftReport {
    /// Successfully built mapping drafts ready for store persistence.
    pub drafts: Vec<MessageMappingDraft>,
    /// Diagnostics for receipts that could not be converted to drafts.
    pub diagnostics: Vec<PipelineDiagnostic>,
}

/// The terminal output of a pipeline run: store writes, notifications, and diagnostics
/// to be applied by the effects executor.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PipelineEffects {
    /// Which side of the bridge originated this pipeline run.
    pub direction: BridgeDirection,
    /// Reference to the originating message or event.
    pub source: SourceMessageRef,
    /// Ordered store mutations to persist (mappings, recall marks, etc.).
    pub store_commands: Vec<StoreCommand>,
    /// Outbound notifications (e.g. recall notices sent to Telegram).
    pub notify_commands: Vec<NotifyCommand>,
    /// Non-fatal diagnostics accumulated across the entire pipeline run.
    pub diagnostics: Vec<PipelineDiagnostic>,
}

impl PipelineEffects {
    /// Creates an empty effects container, carrying over the common context's diagnostics.
    pub fn new(common: CommonContext) -> Self {
        Self {
            direction: common.direction,
            source: common.source,
            store_commands: Vec::new(),
            notify_commands: Vec::new(),
            diagnostics: common.diagnostics,
        }
    }

    /// Builds effects from a mapping draft report, converting drafts into store commands. The
    /// remote->telegram echo render persists IF-ABSENT so it can never clobber the telegram->remote
    /// relay's authoritative mapping on a self-echo race; the relay direction keeps UPSERT semantics.
    pub fn from_mapping_draft_report(common: CommonContext, report: MappingDraftReport) -> Self {
        let to_command: fn(MessageMappingDraft) -> StoreCommand = match common.direction {
            BridgeDirection::RemoteToTelegram => StoreCommand::SaveMessageMappingIfAbsent,
            BridgeDirection::TelegramToRemote => StoreCommand::SaveMessageMapping,
        };
        let mut effects = Self::new(common);
        effects
            .store_commands
            .extend(report.drafts.into_iter().map(to_command));
        effects.diagnostics.extend(report.diagnostics);
        effects
    }

    /// Builds effects from resolved event actions, splitting them into store and notify commands.
    pub fn from_event_actions(
        common: CommonContext,
        actions: impl IntoIterator<Item = EventAction>,
    ) -> Self {
        let mut effects = Self::new(common);

        for action in actions {
            match action {
                EventAction::MarkRemoteMessageRecalled(target) => effects
                    .store_commands
                    .push(StoreCommand::MarkRemoteMessageRecalled(target)),
                EventAction::NotifyTelegram(notification) => effects
                    .notify_commands
                    .push(NotifyCommand::Telegram(notification)),
            }
        }

        effects
    }

    /// Appends a diagnostic entry to this effects container.
    pub fn record_diagnostic(&mut self, kind: PipelineDiagnosticKind, message: impl Into<String>) {
        self.diagnostics.push(PipelineDiagnostic {
            kind,
            message: message.into(),
        });
    }

    /// Returns `true` if this effects container has no commands and no diagnostics.
    pub fn is_empty(&self) -> bool {
        self.store_commands.is_empty()
            && self.notify_commands.is_empty()
            && self.diagnostics.is_empty()
    }
}

/// A store mutation to be applied by the effects executor.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StoreCommand {
    /// Persist a cross-platform message mapping row, UPSERTING on key conflict. Used by the
    /// authoritative telegram->remote relay (it owns the mapping for the message it just sent).
    SaveMessageMapping(MessageMappingDraft),
    /// Persist a mapping row only if one does not already exist for its key (INSERT OR IGNORE). Used
    /// by the remote->telegram echo render so a self-echo that slipped past the dedup can never
    /// CLOBBER the relay's own mapping (which would silently break reply resolution to the original
    /// message). A genuine inbound message has no pre-existing row, so it still inserts normally.
    SaveMessageMappingIfAbsent(MessageMappingDraft),
    /// Mark an existing remote message as recalled in the store.
    MarkRemoteMessageRecalled(RemoteResolvedMessageRef),
}

/// An outbound notification to be sent by the effects executor.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NotifyCommand {
    /// Send a text notification to a Telegram chat.
    Telegram(TelegramNotification),
}

/// Errors that can occur when building a mapping draft from a delivery receipt.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum MappingDraftError {
    /// The receipt's chat does not match the resolved delivery target's chat.
    TargetMismatch,
    /// The receipt's platform side contradicts the source direction.
    DirectionMismatch,
}

impl MappingDraftError {
    /// Returns a human-readable diagnostic string describing this error.
    pub fn diagnostic_message(self) -> &'static str {
        match self {
            Self::TargetMismatch => {
                "mapping draft invariant violation: delivery receipt target does not match resolved target"
            }
            Self::DirectionMismatch => {
                "mapping draft invariant violation: source direction does not match delivered target"
            }
        }
    }
}

/// Display hints for the renderer: how to present the sender and message body.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct DisplayContext {
    /// Override display name for the sender (e.g. group nickname).
    pub sender_name: Option<String>,
    /// An optional badge (custom emoji) shown next to the sender name.
    pub sender_badge: Option<SenderBadge>,
    /// Whether the message body should be wrapped in a spoiler.
    pub body_spoiler: bool,
    /// When the message is delivered to the management chat (no direct link or archive topic), the
    /// header must identify the *source* chat. `None` for direct-link / archive-topic routes, which
    /// show just `sender:`. See [`ManagementHeader`].
    pub management_header: Option<ManagementHeader>,
    /// When a sender-rename rule overrode `sender_name`, the ORIGINAL display name, rendered after
    /// the new name as a parenthesized spoiler (`新名 (原名):`, the whole `(原名)` hidden until
    /// tapped) so the real identity stays one tap away. `None` when no rename applied.
    pub renamed_from: Option<String>,
}

/// A visual badge displayed alongside the sender name in bridged messages.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SenderBadge {
    /// A Telegram custom emoji used as the sender's avatar badge.
    CustomEmoji { custom_emoji_id: String },
}

/// Identifies the source chat in a message routed to the management chat: a group renders
/// `👥 [{title}] {sender}:`, a private chat renders `👤 {title}:`. `title` is the remote chat's
/// display name (group name / contact name); for a group it may be `None` if the name has not been
/// resolved yet, in which case the renderer falls back to the group `id` so the bracket — which
/// distinguishes the group from the sender — is always present. Private falls back to the sender.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ManagementHeader {
    /// A group/room source chat. `label` is the bracketed group identifier shown before the sender:
    /// the resolved group name, or the raw group id when the name is not yet available, so the group
    /// is always distinguishable from the sender. `badge` is the GROUP's own custom-emoji avatar,
    /// rendered inside the brackets right before the label (`👥 [🙂 label] sender:`) — the
    /// management header is the one surface where the chat itself (not a sender) is displayed.
    Group {
        label: String,
        badge: Option<SenderBadge>,
    },
    /// A private (1:1) source chat.
    Private { title: Option<String> },
}

/// A non-fatal warning or informational note collected during pipeline processing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PipelineDiagnostic {
    /// Categorizes the diagnostic for filtering and aggregation.
    pub kind: PipelineDiagnosticKind,
    /// Human-readable description of what happened.
    pub message: String,
}

/// Categories for pipeline diagnostics, used for filtering, metrics, and log severity.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PipelineDiagnosticKind {
    /// No route configured for the source chat.
    RouteMissing,
    /// The message/event was a duplicate of one already processed.
    Duplicate,
    /// A media attachment could not be downloaded or transcoded.
    MediaFailed,
    /// The enrichment phase (profile, avatar, media) partially failed.
    EnrichmentFailed,
    /// The renderer had to drop or simplify content (e.g. truncated caption).
    RenderLoss,
    /// The reply-to message mapping was not found in the store.
    ReplyMappingMissing,
    /// A recall event's target message has no mapping in the store, so the recall cannot be
    /// forwarded.
    RecallMappingMissing,
    /// One or more render items failed to deliver to the target platform.
    DeliveryFailed,
    /// A Telegram archive forum topic was found deleted mid-delivery and was recreated (the
    /// `archive_topic` row re-pointed at the fresh topic). Deliberately operator-actionable (see
    /// `is_operator_actionable`): the deleted topic's history is gone, so the operator should know
    /// the archive restarted in a new topic rather than silently continuing.
    ArchiveTopicRecreated,
    /// Delivery outcome is unknown (e.g. timeout with no confirmation).
    DeliveryUnknown,
    /// Persisting a message mapping to the store failed.
    MappingStoreFailed,
    /// An internal invariant was violated (indicates a bug).
    InvariantViolation,
    /// The pipeline hard-errored before producing an outcome (resolve/render/deliver/lane), so the
    /// message was never delivered. Synthesized on the pipelines' `Err` path so the failure reaches
    /// the operator-facing diagnostic sinks; the error's `Display` already carries a stage prefix
    /// (`resolve error:` / `render error:` / ...), so the kind does not split by stage.
    PipelineFailed,
}

impl PipelineDiagnosticKind {
    /// Whether this diagnostic is an operator-actionable problem (a real failure worth surfacing)
    /// versus benign degradation where the message still delivered. Drives BOTH log severity
    /// (actionable -> warn, benign -> debug) and notification (only actionable kinds are pushed to
    /// the management chat), so the two stay consistent.
    ///
    /// `RenderLoss` is the only benign kind: the content was delivered, just simplified (a forward
    /// rendered as text, an oversized image sent as a document, a truncated caption). The operator
    /// does not act on it, so it is debug-logged and never notified.
    pub fn is_operator_actionable(self) -> bool {
        !matches!(self, PipelineDiagnosticKind::RenderLoss)
    }
}

#[cfg(test)]
mod tests {
    use super::{
        BridgeDirection, DeliveredMessageRef, DeliveryReceipt, DeliveryReport, DeliveryTarget,
        DisplayContext, EventAction, EventResolveOutcome, EventResolvedStage, EventSkipReason,
        IngestedEvent, IngestedMessage, MappingDraftError, NotifyCommand, PipelineDiagnosticKind,
        ResolveOutcome, ResolvedEventTarget, ResolvedStage, SkipReason, StoreCommand,
    };
    use crate::domain::{
        BridgeMessage, Endpoint, ImType, MessageFlags, PeerType, RemoteChatId, RemoteChatKey,
        RemoteDeliveryTarget, RemotePartId, RemotePeerKey, Sender, SourceChat, SourceMessageRef,
        TelegramChatRef, TelegramMessageRef,
    };
    use crate::domain::{MessageStatus, RenderItemId};

    fn remote_message() -> BridgeMessage {
        let chat = RemoteChatKey::new(Endpoint::new(ImType::Qq, "10001"), PeerType::Group, "42");
        BridgeMessage {
            source: SourceMessageRef::Remote {
                chat: chat.clone(),
                msg_id: "m1".to_owned(),
            },
            chat: SourceChat::Remote(chat.clone()),
            sender: Sender::remote(
                RemotePeerKey::new(ImType::Qq, PeerType::User, "u1"),
                "Alice",
            ),
            timestamp: 1,
            reply_to: None,
            thread: None,
            parts: Vec::new(),
            flags: MessageFlags::default(),
        }
    }

    fn telegram_message() -> BridgeMessage {
        let chat = TelegramChatRef { chat_id: -100 };
        BridgeMessage {
            source: SourceMessageRef::Telegram {
                chat: chat.clone(),
                msg_id: 42,
            },
            chat: SourceChat::Telegram(chat),
            sender: Sender {
                identity: crate::domain::SenderIdentity::Telegram { user_id: 100 },
                display_name: "Duo".to_owned(),
            },
            timestamp: 1,
            reply_to: None,
            thread: None,
            parts: Vec::new(),
            flags: MessageFlags::default(),
        }
    }

    fn remote_delivery_target() -> RemoteDeliveryTarget {
        RemoteDeliveryTarget::new(
            Endpoint::new(ImType::Qq, "10001"),
            RemoteChatId(7),
            PeerType::Group,
            "42",
        )
    }

    #[test]
    fn only_render_loss_is_non_actionable() {
        use PipelineDiagnosticKind::*;
        // RenderLoss is the sole benign kind (debug-logged, never notified).
        assert!(!RenderLoss.is_operator_actionable());
        // Everything else is an operator-actionable problem.
        for kind in [
            RouteMissing,
            Duplicate,
            MediaFailed,
            EnrichmentFailed,
            ReplyMappingMissing,
            RecallMappingMissing,
            DeliveryFailed,
            DeliveryUnknown,
            MappingStoreFailed,
            InvariantViolation,
            PipelineFailed,
        ] {
            assert!(
                kind.is_operator_actionable(),
                "{kind:?} should be actionable"
            );
        }
    }

    #[test]
    fn ingested_context_keeps_source_ref_without_db_id() {
        let message = remote_message();
        let ingested = IngestedMessage::new(BridgeDirection::RemoteToTelegram, message.clone());

        assert_eq!(
            ingested.context.direction(),
            BridgeDirection::RemoteToTelegram
        );
        assert_eq!(ingested.context.source(), &message.source);
    }

    #[test]
    fn resolved_context_derives_remote_mapping_key_from_source() {
        let mut ingested =
            IngestedMessage::new(BridgeDirection::RemoteToTelegram, remote_message());
        ingested
            .context
            .record_diagnostic(PipelineDiagnosticKind::RenderLoss, "caption truncated");

        let resolved_context = ingested.context.resolve(ResolvedStage {
            remote_chat_id: RemoteChatId(7),
            remote_sender_id: None,
            target: DeliveryTarget::Telegram(super::TelegramDeliveryTarget {
                chat_id: -100,
                topic_id: Some(5),
            }),
            reply_to: None,
            display: DisplayContext::default(),
        });

        let mapping_key = resolved_context.remote_mapping_key().unwrap();
        assert_eq!(mapping_key.remote_chat_id, RemoteChatId(7));
        assert_eq!(mapping_key.msg_id, "m1");
        assert_eq!(resolved_context.diagnostics().len(), 1);
    }

    #[test]
    fn ingested_message_can_be_resolved_or_skipped_without_option_context() {
        let mut ingested =
            IngestedMessage::new(BridgeDirection::RemoteToTelegram, remote_message());
        ingested
            .context
            .record_diagnostic(PipelineDiagnosticKind::RouteMissing, "no archive");

        let skipped = ingested.skip(SkipReason::NoRoute);
        let outcome = ResolveOutcome::Skipped(skipped);

        assert!(outcome.is_skipped());
        assert!(!outcome.is_resolved());
        let ResolveOutcome::Skipped(skipped) = outcome else {
            unreachable!();
        };
        assert_eq!(skipped.reason, SkipReason::NoRoute);
        assert_eq!(skipped.common.diagnostics.len(), 1);

        let resolved = IngestedMessage::new(BridgeDirection::RemoteToTelegram, remote_message())
            .into_resolved(ResolvedStage {
                remote_chat_id: RemoteChatId(7),
                remote_sender_id: None,
                target: DeliveryTarget::Telegram(super::TelegramDeliveryTarget {
                    chat_id: -100,
                    topic_id: None,
                }),
                reply_to: None,
                display: DisplayContext::default(),
            });
        assert_eq!(resolved.context.stage.remote_chat_id, RemoteChatId(7));
    }

    #[test]
    fn ingested_event_uses_event_target_as_pipeline_source() {
        let chat = RemoteChatKey::new(Endpoint::new(ImType::Qq, "10001"), PeerType::Group, "42");
        let target = SourceMessageRef::Remote {
            chat,
            msg_id: "m1".to_owned(),
        };
        let event = crate::domain::BridgeEvent::MessageRecalled {
            target: target.clone(),
            actor: None,
        };

        let ingested = IngestedEvent::new(BridgeDirection::RemoteToTelegram, event);

        assert_eq!(ingested.context.source(), &target);
    }

    #[test]
    fn event_can_be_resolved_or_skipped_without_using_message_render() {
        let chat = RemoteChatKey::new(Endpoint::new(ImType::Qq, "10001"), PeerType::Group, "42");
        let event = crate::domain::BridgeEvent::MessageRecalled {
            target: SourceMessageRef::Remote {
                chat,
                msg_id: "m1".to_owned(),
            },
            actor: None,
        };
        let ingested = IngestedEvent::new(BridgeDirection::RemoteToTelegram, event);
        let remote_ref = super::RemoteResolvedMessageRef {
            remote_chat_id: RemoteChatId(7),
            msg_id: "m1".to_owned(),
        };
        let resolved = ingested.into_resolved(EventResolvedStage {
            target: ResolvedEventTarget::Remote(remote_ref.clone()),
            actions: vec![EventAction::MarkRemoteMessageRecalled(remote_ref.clone())],
        });
        let outcome = EventResolveOutcome::Resolved(resolved);

        let EventResolveOutcome::Resolved(resolved) = outcome else {
            unreachable!();
        };
        assert_eq!(
            resolved.context.stage.target,
            ResolvedEventTarget::Remote(remote_ref)
        );
        assert_eq!(resolved.context.stage.actions.len(), 1);

        let skipped = IngestedEvent::new(
            BridgeDirection::RemoteToTelegram,
            crate::domain::BridgeEvent::MessageDeleted {
                target: SourceMessageRef::Telegram {
                    chat: TelegramChatRef { chat_id: -100 },
                    msg_id: 7,
                },
            },
        )
        .skip(EventSkipReason::NoMapping);
        assert_eq!(skipped.reason, EventSkipReason::NoMapping);
    }

    #[test]
    fn remote_to_telegram_delivery_receipt_builds_mapping_draft() {
        let ingested = IngestedMessage::new(BridgeDirection::RemoteToTelegram, remote_message());
        let resolved_context = ingested.context.resolve(ResolvedStage {
            remote_chat_id: RemoteChatId(7),
            // The resolver captured the remote sender; the draft must carry it for reply-routing.
            remote_sender_id: Some("member_99".to_owned()),
            target: DeliveryTarget::Telegram(super::TelegramDeliveryTarget {
                chat_id: -100,
                topic_id: None,
            }),
            reply_to: None,
            display: DisplayContext::default(),
        });
        let receipt = DeliveryReceipt {
            item_id: RenderItemId::from_index(2),
            target: DeliveredMessageRef::Telegram(TelegramMessageRef {
                chat: TelegramChatRef { chat_id: -100 },
                msg_id: 900,
            }),
        };

        let draft = resolved_context
            .sent_mapping_draft(&receipt, "preview")
            .unwrap();

        assert_eq!(draft.remote_chat_id, RemoteChatId(7));
        assert_eq!(draft.remote_msg_id, "m1");
        assert_eq!(draft.remote_part_id, RemotePartId::new("2"));
        assert_eq!(draft.remote_sender_id.as_deref(), Some("member_99"));
        assert_eq!(draft.tg_chat_id, -100);
        assert_eq!(draft.tg_msg_id, 900);
        assert_eq!(draft.status, MessageStatus::Sent);
    }

    #[test]
    fn telegram_to_remote_delivery_receipt_builds_mapping_draft() {
        let ingested = IngestedMessage::new(BridgeDirection::TelegramToRemote, telegram_message());
        let resolved_context = ingested.context.resolve(ResolvedStage {
            remote_chat_id: RemoteChatId(7),
            remote_sender_id: None,
            target: DeliveryTarget::Remote(remote_delivery_target()),
            reply_to: None,
            display: DisplayContext::default(),
        });
        let receipt = DeliveryReceipt {
            item_id: RenderItemId::primary(),
            target: DeliveredMessageRef::Remote(super::RemoteResolvedMessageRef {
                remote_chat_id: RemoteChatId(7),
                msg_id: "r900".to_owned(),
            }),
        };

        let draft = resolved_context
            .sent_mapping_draft(&receipt, "preview")
            .unwrap();

        assert_eq!(draft.remote_chat_id, RemoteChatId(7));
        assert_eq!(draft.remote_msg_id, "r900");
        assert_eq!(draft.remote_part_id, RemotePartId::primary());
        // Telegram -> remote: the sender is a Telegram user, so no remote sender id is recorded.
        assert_eq!(draft.remote_sender_id, None);
        assert_eq!(draft.tg_chat_id, -100);
        assert_eq!(draft.tg_msg_id, 42);
        assert_eq!(draft.status, MessageStatus::Sent);
    }

    #[test]
    fn delivery_target_derives_lane_key_and_reports_target_mismatch() {
        let telegram_target = DeliveryTarget::Telegram(super::TelegramDeliveryTarget {
            chat_id: -100,
            topic_id: Some(5),
        });
        assert_eq!(
            telegram_target.lane_key(),
            super::DeliveryLaneKey::Telegram {
                chat_id: -100,
                topic_id: Some(5),
            }
        );

        let remote_target = DeliveryTarget::Remote(remote_delivery_target());
        assert_eq!(
            remote_target.lane_key(),
            super::DeliveryLaneKey::Remote {
                remote_chat_id: RemoteChatId(7),
            }
        );

        let ingested = IngestedMessage::new(BridgeDirection::RemoteToTelegram, remote_message());
        let resolved_context = ingested.context.resolve(ResolvedStage {
            remote_chat_id: RemoteChatId(7),
            remote_sender_id: None,
            target: telegram_target,
            reply_to: None,
            display: DisplayContext::default(),
        });
        let receipt = DeliveryReceipt {
            item_id: RenderItemId::primary(),
            target: DeliveredMessageRef::Telegram(TelegramMessageRef {
                chat: TelegramChatRef { chat_id: -200 },
                msg_id: 900,
            }),
        };

        assert_eq!(
            resolved_context.sent_mapping_draft(&receipt, "preview"),
            Err(MappingDraftError::TargetMismatch)
        );
    }

    #[test]
    fn mapping_draft_reports_direction_mismatch() {
        let ingested = IngestedMessage::new(BridgeDirection::RemoteToTelegram, remote_message());
        let resolved_context = ingested.context.resolve(ResolvedStage {
            remote_chat_id: RemoteChatId(7),
            remote_sender_id: None,
            target: DeliveryTarget::Remote(remote_delivery_target()),
            reply_to: None,
            display: DisplayContext::default(),
        });
        let receipt = DeliveryReceipt {
            item_id: RenderItemId::primary(),
            target: DeliveredMessageRef::Remote(super::RemoteResolvedMessageRef {
                remote_chat_id: RemoteChatId(7),
                msg_id: "r900".to_owned(),
            }),
        };

        assert_eq!(
            resolved_context.sent_mapping_draft(&receipt, "preview"),
            Err(MappingDraftError::DirectionMismatch)
        );
    }

    #[test]
    fn delivery_report_builds_mapping_draft_report_and_keeps_diagnostics() {
        let ingested = IngestedMessage::new(BridgeDirection::RemoteToTelegram, remote_message());
        let resolved_context = ingested.context.resolve(ResolvedStage {
            remote_chat_id: RemoteChatId(7),
            remote_sender_id: None,
            target: DeliveryTarget::Telegram(super::TelegramDeliveryTarget {
                chat_id: -100,
                topic_id: None,
            }),
            reply_to: None,
            display: DisplayContext::default(),
        });

        let mut report = DeliveryReport::new();
        report.push_receipt(DeliveryReceipt {
            item_id: RenderItemId::from_index(0),
            target: DeliveredMessageRef::Telegram(TelegramMessageRef {
                chat: TelegramChatRef { chat_id: -100 },
                msg_id: 900,
            }),
        });
        report.push_receipt(DeliveryReceipt {
            item_id: RenderItemId::from_index(1),
            target: DeliveredMessageRef::Telegram(TelegramMessageRef {
                chat: TelegramChatRef { chat_id: -100 },
                msg_id: 901,
            }),
        });
        report.record_diagnostic(PipelineDiagnosticKind::DeliveryFailed, "third item failed");

        let draft_report = resolved_context
            .mapping_draft_report(report, |receipt| format!("part {}", receipt.item_id));

        assert_eq!(draft_report.drafts.len(), 2);
        assert_eq!(
            draft_report.drafts[0].remote_part_id,
            RemotePartId::new("0")
        );
        assert_eq!(
            draft_report.drafts[1].remote_part_id,
            RemotePartId::new("1")
        );
        assert_eq!(draft_report.diagnostics.len(), 1);
        assert_eq!(
            draft_report.diagnostics[0].kind,
            PipelineDiagnosticKind::DeliveryFailed
        );
    }

    #[test]
    fn mapping_draft_report_turns_invariant_errors_into_diagnostics() {
        let ingested = IngestedMessage::new(BridgeDirection::RemoteToTelegram, remote_message());
        let resolved_context = ingested.context.resolve(ResolvedStage {
            remote_chat_id: RemoteChatId(7),
            remote_sender_id: None,
            target: DeliveryTarget::Telegram(super::TelegramDeliveryTarget {
                chat_id: -100,
                topic_id: None,
            }),
            reply_to: None,
            display: DisplayContext::default(),
        });

        let report = DeliveryReport::delivered(DeliveryReceipt {
            item_id: RenderItemId::primary(),
            target: DeliveredMessageRef::Telegram(TelegramMessageRef {
                chat: TelegramChatRef { chat_id: -200 },
                msg_id: 900,
            }),
        });

        let draft_report = resolved_context.mapping_draft_report(report, |_| "preview".to_owned());

        assert!(draft_report.drafts.is_empty());
        assert_eq!(draft_report.diagnostics.len(), 1);
        assert_eq!(
            draft_report.diagnostics[0].kind,
            PipelineDiagnosticKind::InvariantViolation
        );
    }

    #[test]
    fn delivery_report_distinguishes_complete_and_partial_failure() {
        let complete = DeliveryReport::failed(PipelineDiagnosticKind::DeliveryFailed, "timeout");
        assert!(complete.is_complete_failure());
        assert!(!complete.has_partial_failure());

        let mut partial = DeliveryReport::delivered(DeliveryReceipt {
            item_id: RenderItemId::primary(),
            target: DeliveredMessageRef::Telegram(TelegramMessageRef {
                chat: TelegramChatRef { chat_id: -100 },
                msg_id: 900,
            }),
        });
        partial.record_diagnostic(PipelineDiagnosticKind::DeliveryFailed, "second item failed");

        assert!(!partial.is_complete_failure());
        assert!(partial.has_partial_failure());
    }

    #[test]
    fn delivery_effects_convert_mapping_drafts_to_store_commands() {
        let mut ingested =
            IngestedMessage::new(BridgeDirection::RemoteToTelegram, remote_message());
        ingested
            .context
            .record_diagnostic(PipelineDiagnosticKind::RenderLoss, "used fallback text");
        let resolved_context = ingested.context.resolve(ResolvedStage {
            remote_chat_id: RemoteChatId(7),
            remote_sender_id: None,
            target: DeliveryTarget::Telegram(super::TelegramDeliveryTarget {
                chat_id: -100,
                topic_id: None,
            }),
            reply_to: None,
            display: DisplayContext::default(),
        });

        let mut report = DeliveryReport::delivered(DeliveryReceipt {
            item_id: RenderItemId::primary(),
            target: DeliveredMessageRef::Telegram(TelegramMessageRef {
                chat: TelegramChatRef { chat_id: -100 },
                msg_id: 900,
            }),
        });
        report.record_diagnostic(
            PipelineDiagnosticKind::MappingStoreFailed,
            "store unavailable",
        );

        let effects = resolved_context.delivery_effects(report, |_| "preview".to_owned());

        assert_eq!(effects.direction, BridgeDirection::RemoteToTelegram);
        assert_eq!(effects.source, remote_message().source);
        assert_eq!(effects.store_commands.len(), 1);
        // Remote->telegram persists IF-ABSENT so a self-echo can never clobber the relay's mapping.
        let StoreCommand::SaveMessageMappingIfAbsent(draft) = &effects.store_commands[0] else {
            unreachable!();
        };
        assert_eq!(draft.remote_chat_id, RemoteChatId(7));
        assert_eq!(draft.tg_msg_id, 900);
        assert!(effects.notify_commands.is_empty());
        assert_eq!(effects.diagnostics.len(), 2);
        assert_eq!(
            effects.diagnostics[0].kind,
            PipelineDiagnosticKind::RenderLoss
        );
        assert_eq!(
            effects.diagnostics[1].kind,
            PipelineDiagnosticKind::MappingStoreFailed
        );
    }

    #[test]
    fn resolved_event_effects_split_store_and_notify_commands() {
        let chat = RemoteChatKey::new(Endpoint::new(ImType::Qq, "10001"), PeerType::Group, "42");
        let event = crate::domain::BridgeEvent::MessageRecalled {
            target: SourceMessageRef::Remote {
                chat,
                msg_id: "m1".to_owned(),
            },
            actor: None,
        };
        let mut ingested = IngestedEvent::new(BridgeDirection::RemoteToTelegram, event);
        ingested.context.record_diagnostic(
            PipelineDiagnosticKind::Duplicate,
            "dedupe kept recall event",
        );
        let remote_ref = super::RemoteResolvedMessageRef {
            remote_chat_id: RemoteChatId(7),
            msg_id: "m1".to_owned(),
        };
        let notification = super::TelegramEventNotification {
            target: super::TelegramDeliveryTarget {
                chat_id: -100,
                topic_id: Some(5),
            },
            reply_to: Some(TelegramMessageRef {
                chat: TelegramChatRef { chat_id: -100 },
                msg_id: 900,
            }),
            text: "Recalled this message".to_owned(),
            entities: Vec::new(),
        };
        let resolved = ingested.into_resolved(EventResolvedStage {
            target: ResolvedEventTarget::Remote(remote_ref.clone()),
            actions: vec![
                EventAction::MarkRemoteMessageRecalled(remote_ref.clone()),
                EventAction::NotifyTelegram(notification.clone()),
            ],
        });

        let effects = resolved.into_effects();

        assert_eq!(effects.store_commands.len(), 1);
        assert_eq!(
            effects.store_commands[0],
            StoreCommand::MarkRemoteMessageRecalled(remote_ref)
        );
        assert_eq!(effects.notify_commands.len(), 1);
        assert_eq!(
            effects.notify_commands[0],
            NotifyCommand::Telegram(notification)
        );
        assert_eq!(effects.diagnostics.len(), 1);
        assert_eq!(
            effects.diagnostics[0].kind,
            PipelineDiagnosticKind::Duplicate
        );
    }
}
