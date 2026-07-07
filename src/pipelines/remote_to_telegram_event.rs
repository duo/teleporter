use std::sync::Arc;

use crate::delivery::{DeliveryLaneError, DeliveryLaneManager, DeliveryLaneTicket};
use crate::domain::{
    BridgeDirection, BridgeEvent, DeliveryLaneKey, EventAction, EventResolveOutcome,
    EventResolvedStage, EventSkipReason, IngestedEvent, PipelineDiagnosticKind, PipelineEffects,
    RemoteChatId, RemoteResolvedMessageRef, ResolvedEventTarget, Sender, SenderIdentity,
    SkippedEvent, SourceMessageRef, TelegramChatRef, TelegramEventNotification, TelegramMessageRef,
    TelegramTextEntity, TelegramTextEntityKind,
};
use crate::store::{SqliteStore, StoreError};

use super::admission::NewChatAdmission;
use super::{PipelineEffectsExecutor, StoreCommandApplier, apply_store_commands};

#[derive(Clone)]
pub struct RemoteToTelegramEventPipeline<A = SqliteStore> {
    resolver: RemoteToTelegramEventResolver,
    store_commands: A,
    lanes: DeliveryLaneManager,
    effects_executor: Option<Arc<dyn PipelineEffectsExecutor>>,
}

impl RemoteToTelegramEventPipeline<SqliteStore> {
    pub fn new(store: SqliteStore) -> Self {
        Self::with_store_applier_and_lane_manager(store.clone(), store, DeliveryLaneManager::new())
    }
}

impl<A> RemoteToTelegramEventPipeline<A>
where
    A: StoreCommandApplier + Clone + 'static,
{
    pub fn with_store_applier(store: SqliteStore, store_commands: A) -> Self {
        Self::with_store_applier_and_lane_manager(store, store_commands, DeliveryLaneManager::new())
    }

    pub fn with_store_applier_and_lane_manager(
        store: SqliteStore,
        store_commands: A,
        lanes: DeliveryLaneManager,
    ) -> Self {
        Self {
            resolver: RemoteToTelegramEventResolver::new(store),
            store_commands,
            lanes,
            effects_executor: None,
        }
    }

    /// Inject the post-pipeline effects executor so notify/diagnostic effects run inside
    /// the lane job (on the session's serial worker), restoring per-session ordering.
    pub fn with_effects_executor(mut self, executor: Arc<dyn PipelineEffectsExecutor>) -> Self {
        self.effects_executor = Some(executor);
        self
    }

    /// Share the first-contact admission budget with the message pipeline — inject the SAME `Arc`
    /// here and there so message and recall traffic draw from one per-endpoint budget.
    pub fn with_new_chat_admission(mut self, admission: Arc<NewChatAdmission>) -> Self {
        self.resolver.set_new_chat_admission(admission);
        self
    }

    /// Enqueue the event job and return the lane ticket without awaiting it. See
    /// [`RemoteToTelegramPipeline::enqueue`](super::RemoteToTelegramPipeline::enqueue) for the
    /// rationale.
    pub async fn enqueue(
        &self,
        ingested: IngestedEvent,
    ) -> Result<
        DeliveryLaneTicket<
            Result<RemoteToTelegramEventOutcome, RemoteToTelegramEventPipelineError>,
        >,
        RemoteToTelegramEventPipelineError,
    > {
        let (lane_key, remote_chat_id) = self.resolver.source_lane_key(&ingested).await?;
        let resolver = self.resolver.clone();
        let store_commands = self.store_commands.clone();
        let effects_executor = self.effects_executor.clone();
        // Cloned before `ingested` moves into the lane job: the Err arm of the effects hand-off
        // needs the source ref to synthesize a `PipelineFailed` diagnostic (the error itself
        // carries no source context).
        let source = ingested.context.source().clone();
        let ticket = self
            .lanes
            .enqueue(lane_key, async move {
                let outcome =
                    run_ingested_event(resolver, store_commands, ingested, remote_chat_id).await;
                run_post_pipeline_effects(effects_executor.as_deref(), &source, &outcome).await;
                outcome
            })
            .await?;

        Ok(ticket)
    }

    pub async fn process(
        &self,
        ingested: IngestedEvent,
    ) -> Result<RemoteToTelegramEventOutcome, RemoteToTelegramEventPipelineError> {
        let ticket = self.enqueue(ingested).await?;
        let outcome = ticket.recv().await??;

        Ok(outcome)
    }
}

/// Run the post-pipeline effects (notify + diagnostics) inside the lane job, after store
/// commands have already been applied. Applied events carry the recall notify command;
/// skipped events may still carry a diagnostic (e.g. no mapping); a hard `Err` synthesizes a
/// `PipelineFailed` diagnostic and runs effects so the failure reaches the operator-facing
/// sinks instead of only the dispatch log. See docs/actor-runtime.md §4.3.
async fn run_post_pipeline_effects(
    executor: Option<&dyn PipelineEffectsExecutor>,
    source: &SourceMessageRef,
    outcome: &Result<RemoteToTelegramEventOutcome, RemoteToTelegramEventPipelineError>,
) {
    let Some(executor) = executor else {
        return;
    };
    match outcome {
        Ok(RemoteToTelegramEventOutcome::Applied(effects)) => {
            executor.execute(effects).await;
        }
        Ok(RemoteToTelegramEventOutcome::Skipped(skipped)) => {
            let effects = PipelineEffects::new(skipped.common.clone());
            if !effects.is_empty() {
                executor.execute(&effects).await;
            }
        }
        Err(error) => {
            let mut effects = PipelineEffects {
                direction: BridgeDirection::RemoteToTelegram,
                source: source.clone(),
                store_commands: Vec::new(),
                notify_commands: Vec::new(),
                diagnostics: Vec::new(),
            };
            effects.record_diagnostic(PipelineDiagnosticKind::PipelineFailed, error.to_string());
            executor.execute(&effects).await;
        }
    }
}

async fn run_ingested_event<A>(
    resolver: RemoteToTelegramEventResolver,
    store_commands: A,
    ingested: IngestedEvent,
    remote_chat_id: RemoteChatId,
) -> Result<RemoteToTelegramEventOutcome, RemoteToTelegramEventPipelineError>
where
    A: StoreCommandApplier,
{
    let resolved = match resolver
        .resolve_known_remote_chat(ingested, remote_chat_id)
        .await?
    {
        EventResolveOutcome::Resolved(resolved) => resolved,
        EventResolveOutcome::Skipped(skipped) => {
            return Ok(RemoteToTelegramEventOutcome::Skipped(Box::new(skipped)));
        }
    };
    let mut effects = resolved.into_effects();
    apply_store_commands(&store_commands, &mut effects).await;

    Ok(RemoteToTelegramEventOutcome::Applied(effects))
}

#[derive(Debug, Clone, PartialEq)]
pub enum RemoteToTelegramEventOutcome {
    Skipped(Box<SkippedEvent>),
    Applied(PipelineEffects),
}

#[derive(Debug, thiserror::Error)]
pub enum RemoteToTelegramEventPipelineError {
    #[error("resolve event error: {0}")]
    Resolve(#[from] RemoteToTelegramEventResolveError),

    #[error("delivery lane error: {0}")]
    Lane(#[from] DeliveryLaneError),
}

#[derive(Clone)]
pub struct RemoteToTelegramEventResolver {
    store: SqliteStore,
    /// First-contact gate consulted before an event's chat key is durably minted — shared with
    /// the message pipeline in production (see [`crate::pipelines::NewChatAdmission`]).
    new_chat_admission: Arc<NewChatAdmission>,
}

impl RemoteToTelegramEventResolver {
    pub fn new(store: SqliteStore) -> Self {
        Self {
            store,
            new_chat_admission: Arc::new(NewChatAdmission::new()),
        }
    }

    pub fn set_new_chat_admission(&mut self, admission: Arc<NewChatAdmission>) {
        self.new_chat_admission = admission;
    }

    pub async fn resolve(
        &self,
        ingested: IngestedEvent,
    ) -> Result<EventResolveOutcome, RemoteToTelegramEventResolveError> {
        let (_, remote_chat_id) = self.source_lane_key(&ingested).await?;
        self.resolve_known_remote_chat(ingested, remote_chat_id)
            .await
    }

    pub async fn source_lane_key(
        &self,
        ingested: &IngestedEvent,
    ) -> Result<(DeliveryLaneKey, RemoteChatId), RemoteToTelegramEventResolveError> {
        if ingested.context.direction() != BridgeDirection::RemoteToTelegram {
            return Err(RemoteToTelegramEventResolveError::WrongDirection);
        }

        let (chat_key, _) = remote_event_target(ingested.context.source())?;
        // Existence probe first (mirroring the message pipeline): a known chat resolves regardless
        // of key size, so a legacy chat stored before the size gate keeps working.
        let remote_chat_id = match self.store.remote_chat_id_if_exists(chat_key).await? {
            Some(id) => id,
            None => {
                // A miss for an unknown chat (e.g. a recall we could never have a mapping for)
                // mints the chat: size-gate before the upsert, then rate-gate.
                if !self.new_chat_admission.key_within_size_limit(chat_key) {
                    return Err(RemoteToTelegramEventResolveError::OversizedChatKey);
                }
                match self.new_chat_admission.admit(chat_key) {
                    super::admission::NewChatDecision::Admitted => {
                        self.store.upsert_remote_chat(chat_key, None).await?
                    }
                    super::admission::NewChatDecision::RateLimited => {
                        return Err(RemoteToTelegramEventResolveError::NewChatRateLimited);
                    }
                }
            }
        };

        Ok((DeliveryLaneKey::Remote { remote_chat_id }, remote_chat_id))
    }

    pub async fn resolve_known_remote_chat(
        &self,
        mut ingested: IngestedEvent,
        remote_chat_id: RemoteChatId,
    ) -> Result<EventResolveOutcome, RemoteToTelegramEventResolveError> {
        if ingested.context.direction() != BridgeDirection::RemoteToTelegram {
            return Err(RemoteToTelegramEventResolveError::WrongDirection);
        }

        let (_, msg_id) = remote_event_target(ingested.context.source())?;

        match &ingested.event {
            BridgeEvent::MessageRecalled { actor, .. } => {
                let target = RemoteResolvedMessageRef {
                    remote_chat_id,
                    msg_id: msg_id.to_owned(),
                };
                let mappings = self
                    .store
                    .message_mappings_by_remote_message(remote_chat_id, msg_id)
                    .await?;
                let Some(mapping) = mappings.into_iter().next() else {
                    ingested.context.record_diagnostic(
                        PipelineDiagnosticKind::RecallMappingMissing,
                        "remote recall target has no Telegram mapping",
                    );
                    return Ok(EventResolveOutcome::Skipped(
                        ingested.skip(EventSkipReason::NoMapping),
                    ));
                };
                let reply_to = TelegramMessageRef {
                    chat: TelegramChatRef {
                        chat_id: mapping.tg_chat_id,
                    },
                    msg_id: mapping.tg_msg_id,
                };
                let actor_name = self.resolve_actor_name(actor.as_ref()).await;
                let (text, entities) = recall_notification(actor_name);
                let notification = TelegramEventNotification {
                    target: crate::domain::TelegramDeliveryTarget {
                        chat_id: mapping.tg_chat_id,
                        topic_id: None,
                    },
                    reply_to: Some(reply_to.clone()),
                    text,
                    entities,
                };

                Ok(EventResolveOutcome::Resolved(ingested.into_resolved(
                    EventResolvedStage {
                        target: ResolvedEventTarget::Remote(target.clone()),
                        actions: vec![
                            EventAction::MarkRemoteMessageRecalled(target),
                            EventAction::NotifyTelegram(notification),
                        ],
                    },
                )))
            }
            _ => Ok(EventResolveOutcome::Skipped(
                ingested.skip(EventSkipReason::Unsupported),
            )),
        }
    }

    /// Resolves the recall actor's display name to a stored nickname when available (mirrors the
    /// legacy bridge, which looked the member up by id), falling back to whatever the event carried
    /// (often the raw numeric id) and to `None` when there is no actor at all.
    async fn resolve_actor_name(&self, actor: Option<&Sender>) -> Option<String> {
        let actor = actor?;
        if let SenderIdentity::Remote(peer) = &actor.identity
            && let Ok(Some(stored)) = self.store.remote_peer_by_key(peer).await
            && let Some(name) = stored.profile_name.filter(|name| !name.is_empty())
        {
            return Some(name);
        }
        Some(actor.display_name.clone()).filter(|name| !name.is_empty())
    }
}

#[derive(Debug, thiserror::Error)]
pub enum RemoteToTelegramEventResolveError {
    #[error("remote_to_telegram_event received an event from the wrong direction")]
    WrongDirection,

    #[error("remote_to_telegram_event requires a remote event target")]
    NonRemoteSource,

    #[error("store error: {0}")]
    Store(#[from] StoreError),

    #[error(
        "first-contact chat dropped by new-chat admission (unseen keys minted too fast; known chats are unaffected)"
    )]
    NewChatRateLimited,

    #[error("first-contact chat key rejected: platform id exceeds the persistence size cap")]
    OversizedChatKey,
}

fn remote_event_target(
    source: &SourceMessageRef,
) -> Result<(&crate::domain::RemoteChatKey, &str), RemoteToTelegramEventResolveError> {
    match source {
        SourceMessageRef::Remote { chat, msg_id } => Ok((chat, msg_id)),
        SourceMessageRef::Telegram { .. } => {
            Err(RemoteToTelegramEventResolveError::NonRemoteSource)
        }
    }
}

const RECALL_BODY: &str = "Recalled this message";

/// Builds the recall notification text and its formatting entities, mirroring the legacy bridge's
/// `"<sender>:\n<del>Recalled this message</del>"`: the sender header on its own line, then a
/// struck-through body. With no known actor it is just the struck body.
fn recall_notification(actor_name: Option<String>) -> (String, Vec<TelegramTextEntity>) {
    let strike = |offset_utf16: usize| TelegramTextEntity {
        offset_utf16,
        length_utf16: RECALL_BODY.encode_utf16().count(),
        kind: TelegramTextEntityKind::Strikethrough,
    };
    match actor_name {
        Some(name) => {
            let header = format!("{name}:\n");
            let offset = header.encode_utf16().count();
            (format!("{header}{RECALL_BODY}"), vec![strike(offset)])
        }
        None => (RECALL_BODY.to_owned(), vec![strike(0)]),
    }
}

#[cfg(test)]
mod tests {
    use std::future::Future;
    use std::pin::Pin;
    use std::sync::{Arc, Mutex};

    use super::{
        RemoteToTelegramEventOutcome, RemoteToTelegramEventPipeline, RemoteToTelegramEventResolver,
    };
    use crate::domain::{
        BridgeDirection, BridgeEvent, Endpoint, EventResolveOutcome, EventSkipReason, ImType,
        IngestedEvent, MessageMappingDraft, MessageStatus, NotifyCommand, PeerType, RemoteChatId,
        RemoteChatKey, RemotePartId, RemotePeerKey, Sender, SourceMessageRef, StoreCommand,
    };
    use crate::pipelines::StoreCommandApplier;
    use crate::store::{SqliteStore, StoreError};

    #[derive(Clone)]
    struct FailingStoreApplier {
        applied: Arc<Mutex<Vec<StoreCommand>>>,
    }

    impl FailingStoreApplier {
        fn new() -> Self {
            Self {
                applied: Arc::new(Mutex::new(Vec::new())),
            }
        }
    }

    impl StoreCommandApplier for FailingStoreApplier {
        fn apply_store_command<'a>(
            &'a self,
            command: &'a StoreCommand,
        ) -> Pin<Box<dyn Future<Output = Result<(), StoreError>> + Send + 'a>> {
            self.applied.lock().unwrap().push(command.clone());
            Box::pin(async move { Err(StoreError::MissingAfterWrite) })
        }
    }

    #[derive(Clone, Default)]
    struct RecordingEffectsExecutor {
        executed: Arc<Mutex<Vec<crate::domain::PipelineEffects>>>,
    }

    impl RecordingEffectsExecutor {
        fn executed(&self) -> Vec<crate::domain::PipelineEffects> {
            self.executed.lock().unwrap().clone()
        }
    }

    impl crate::pipelines::PipelineEffectsExecutor for RecordingEffectsExecutor {
        fn execute<'a>(
            &'a self,
            effects: &'a crate::domain::PipelineEffects,
        ) -> Pin<Box<dyn Future<Output = ()> + Send + 'a>> {
            self.executed.lock().unwrap().push(effects.clone());
            Box::pin(async {})
        }
    }

    async fn migrated_store() -> SqliteStore {
        let store = SqliteStore::in_memory().await.unwrap();
        store.migrate().await.unwrap();
        store
    }

    fn remote_chat_key() -> RemoteChatKey {
        RemoteChatKey::new(Endpoint::new(ImType::Qq, "10001"), PeerType::Group, "42")
    }

    fn recall_event(msg_id: &str) -> BridgeEvent {
        let chat = remote_chat_key();
        BridgeEvent::MessageRecalled {
            target: SourceMessageRef::Remote {
                chat,
                msg_id: msg_id.to_owned(),
            },
            actor: Some(Sender::remote(
                RemotePeerKey::new(ImType::Qq, PeerType::User, "u1"),
                "Alice",
            )),
        }
    }

    async fn save_mapping(store: &SqliteStore, remote_chat_id: RemoteChatId) {
        store
            .save_message_mapping(&MessageMappingDraft {
                remote_chat_id,
                remote_sender_id: None,
                remote_msg_id: "m1".to_owned(),
                remote_part_id: RemotePartId::primary(),
                tg_chat_id: -100,
                tg_msg_id: 900,
                content: "Alice: hello".to_owned(),
                status: MessageStatus::Sent,
            })
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn resolves_remote_recall_to_store_and_telegram_notify_actions() {
        let store = migrated_store().await;
        let remote_chat_id = store
            .upsert_remote_chat(&remote_chat_key(), Some("group name"))
            .await
            .unwrap();
        save_mapping(&store, remote_chat_id).await;

        let resolver = RemoteToTelegramEventResolver::new(store);
        let outcome = resolver
            .resolve(IngestedEvent::new(
                BridgeDirection::RemoteToTelegram,
                recall_event("m1"),
            ))
            .await
            .unwrap();

        let EventResolveOutcome::Resolved(resolved) = outcome else {
            unreachable!();
        };
        assert_eq!(resolved.context.stage.actions.len(), 2);
        assert_eq!(
            resolved.context.stage.actions[0],
            crate::domain::EventAction::MarkRemoteMessageRecalled(
                crate::domain::RemoteResolvedMessageRef {
                    remote_chat_id,
                    msg_id: "m1".to_owned(),
                },
            )
        );
        assert_eq!(
            resolved.context.stage.actions[1],
            crate::domain::EventAction::NotifyTelegram(crate::domain::TelegramEventNotification {
                target: crate::domain::TelegramDeliveryTarget {
                    chat_id: -100,
                    topic_id: None,
                },
                reply_to: Some(crate::domain::TelegramMessageRef {
                    chat: crate::domain::TelegramChatRef { chat_id: -100 },
                    msg_id: 900,
                }),
                // The actor name (here from the event, since no stored profile) heads its own line,
                // and "Recalled this message" is struck through — mirroring the legacy bridge's
                // `<sender>:\n<del>Recalled this message</del>`.
                text: "Alice:\nRecalled this message".to_owned(),
                entities: vec![crate::domain::TelegramTextEntity {
                    offset_utf16: 7,
                    length_utf16: 21,
                    kind: crate::domain::TelegramTextEntityKind::Strikethrough,
                }],
            })
        );
    }

    #[tokio::test]
    async fn recall_resolves_actor_nickname_from_store_over_raw_id() {
        let store = migrated_store().await;
        let remote_chat_id = store
            .upsert_remote_chat(&remote_chat_key(), Some("group name"))
            .await
            .unwrap();
        save_mapping(&store, remote_chat_id).await;
        // The OneBot recall notice carries only the raw operator id; the store knows the nickname.
        let actor_key = RemotePeerKey::new(ImType::Qq, PeerType::User, "13151317");
        store
            .upsert_remote_peer(&actor_key, Some("小多"), None, None)
            .await
            .unwrap();
        let recall = BridgeEvent::MessageRecalled {
            target: SourceMessageRef::Remote {
                chat: remote_chat_key(),
                msg_id: "m1".to_owned(),
            },
            actor: Some(Sender::remote(actor_key, "13151317")),
        };

        let resolver = RemoteToTelegramEventResolver::new(store);
        let outcome = resolver
            .resolve(IngestedEvent::new(
                BridgeDirection::RemoteToTelegram,
                recall,
            ))
            .await
            .unwrap();

        let EventResolveOutcome::Resolved(resolved) = outcome else {
            unreachable!();
        };
        let crate::domain::EventAction::NotifyTelegram(notification) =
            &resolved.context.stage.actions[1]
        else {
            unreachable!();
        };
        assert_eq!(notification.text, "小多:\nRecalled this message");
        assert_eq!(notification.entities.len(), 1);
        assert_eq!(
            notification.entities[0].kind,
            crate::domain::TelegramTextEntityKind::Strikethrough
        );
    }

    #[tokio::test]
    async fn skips_remote_recall_when_mapping_is_missing() {
        let store = migrated_store().await;
        let resolver = RemoteToTelegramEventResolver::new(store);
        let outcome = resolver
            .resolve(IngestedEvent::new(
                BridgeDirection::RemoteToTelegram,
                recall_event("missing"),
            ))
            .await
            .unwrap();

        let EventResolveOutcome::Skipped(skipped) = outcome else {
            unreachable!();
        };
        assert_eq!(skipped.reason, EventSkipReason::NoMapping);
        assert_eq!(skipped.common.diagnostics.len(), 1);
        // A recall whose target was never bridged is a RECALL mapping gap, not a reply one — the
        // kind is what the operator greps/filters by.
        assert_eq!(
            skipped.common.diagnostics[0].kind,
            crate::domain::PipelineDiagnosticKind::RecallMappingMissing
        );
    }

    #[tokio::test]
    async fn pipeline_marks_mapping_recalled_and_keeps_notify_command() {
        let store = migrated_store().await;
        let remote_chat_id = store
            .upsert_remote_chat(&remote_chat_key(), Some("group name"))
            .await
            .unwrap();
        save_mapping(&store, remote_chat_id).await;
        let pipeline = RemoteToTelegramEventPipeline::new(store.clone());

        let outcome = pipeline
            .process(IngestedEvent::new(
                BridgeDirection::RemoteToTelegram,
                recall_event("m1"),
            ))
            .await
            .unwrap();

        let RemoteToTelegramEventOutcome::Applied(effects) = outcome else {
            unreachable!();
        };
        assert_eq!(effects.store_commands.len(), 1);
        assert_eq!(effects.notify_commands.len(), 1);
        assert!(effects.diagnostics.is_empty());
        assert!(matches!(
            &effects.notify_commands[0],
            NotifyCommand::Telegram(notification)
                if notification.text == "Alice:\nRecalled this message"
        ));
        assert_eq!(
            store
                .message_mappings_by_remote_message(remote_chat_id, "m1")
                .await
                .unwrap()[0]
                .status,
            MessageStatus::Recalled,
        );
    }

    #[tokio::test]
    async fn pipeline_records_diagnostic_when_store_apply_fails() {
        let store = migrated_store().await;
        let remote_chat_id = store
            .upsert_remote_chat(&remote_chat_key(), Some("group name"))
            .await
            .unwrap();
        save_mapping(&store, remote_chat_id).await;
        let failing = FailingStoreApplier::new();
        let pipeline = RemoteToTelegramEventPipeline::with_store_applier(store, failing);

        let outcome = pipeline
            .process(IngestedEvent::new(
                BridgeDirection::RemoteToTelegram,
                recall_event("m1"),
            ))
            .await
            .unwrap();

        let RemoteToTelegramEventOutcome::Applied(effects) = outcome else {
            unreachable!();
        };
        assert!(effects.diagnostics.iter().any(|diagnostic| diagnostic.kind
            == crate::domain::PipelineDiagnosticKind::MappingStoreFailed));
    }

    #[tokio::test]
    async fn post_pipeline_effects_synthesize_pipeline_failed_on_err() {
        let recorder = RecordingEffectsExecutor::default();
        let source = SourceMessageRef::Remote {
            chat: remote_chat_key(),
            msg_id: "m1".to_owned(),
        };

        // A hard pipeline error (here a resolve-stage store failure) must synthesize a
        // PipelineFailed diagnostic so the operator-facing sinks see it.
        let outcome: Result<RemoteToTelegramEventOutcome, _> =
            Err(super::RemoteToTelegramEventPipelineError::Resolve(
                super::RemoteToTelegramEventResolveError::Store(StoreError::MissingAfterWrite),
            ));
        super::run_post_pipeline_effects(Some(&recorder), &source, &outcome).await;

        let executed = recorder.executed();
        assert_eq!(executed.len(), 1);
        assert_eq!(executed[0].direction, BridgeDirection::RemoteToTelegram);
        assert_eq!(executed[0].source, source);
        assert!(executed[0].store_commands.is_empty());
        assert!(executed[0].notify_commands.is_empty());
        assert_eq!(executed[0].diagnostics.len(), 1);
        assert_eq!(
            executed[0].diagnostics[0].kind,
            crate::domain::PipelineDiagnosticKind::PipelineFailed
        );
        assert!(
            executed[0].diagnostics[0]
                .message
                .contains("resolve event error")
        );

        // A skipped outcome with no accumulated diagnostics stays silent (no empty effects run).
        let skipped = IngestedEvent::new(BridgeDirection::RemoteToTelegram, recall_event("m2"))
            .skip(EventSkipReason::Unsupported);
        let outcome = Ok(RemoteToTelegramEventOutcome::Skipped(Box::new(skipped)));
        super::run_post_pipeline_effects(Some(&recorder), &source, &outcome).await;
        assert_eq!(recorder.executed().len(), 1);
    }
}
