use crate::adapters::onebot::{OneBotPipelineIgnored, OneBotPipelineInput};
use crate::adapters::telegram::{
    TelegramControlInput, TelegramPipelineIgnored, TelegramPipelineInput,
};
use crate::app::control::{
    TelegramControlIgnored, TelegramControlParser, TelegramControlPlan, TelegramControlPlanner,
    TelegramControlTarget,
};
use crate::delivery::{DeliveryLaneTicket, OneBotSender, TelegramSender};
#[cfg(test)]
use crate::domain::PipelineEffects;
use crate::pipelines::{
    ArchiveTopicCreator, RemoteToTelegramEventOutcome, RemoteToTelegramEventPipeline,
    RemoteToTelegramEventPipelineError, RemoteToTelegramPipeline, RemoteToTelegramPipelineError,
    RemoteToTelegramPipelineOutcome, StoreCommandApplier, TelegramToRemotePipeline,
    TelegramToRemotePipelineError, TelegramToRemotePipelineOutcome,
};
use crate::services::{NoopResolvedMessageEnricher, ResolvedMessageEnricher};
use crate::store::SqliteStore;

#[derive(Clone)]
pub struct BridgePipelineHub<
    C,
    TG,
    OB,
    SA = SqliteStore,
    RE = NoopResolvedMessageEnricher,
    TE = NoopResolvedMessageEnricher,
> {
    remote_to_telegram: RemoteToTelegramPipeline<C, TG, SA, RE>,
    telegram_to_remote: TelegramToRemotePipeline<OB, SA, TE>,
    remote_to_telegram_event: RemoteToTelegramEventPipeline<SA>,
    /// Fallback control parser for the hub's own dispatch totality over `TelegramPipelineInput`.
    /// This is the DEFAULT parser (NO configured bot_username) and is **not the live control path**:
    /// `BridgeApp::dispatch_telegram_input` intercepts control inputs and runs them through its own
    /// `TelegramControlDispatcher`, whose parser is configured with the real bot_username, before they
    /// ever reach the hub (see the note on [`Self::enqueue_telegram_input`]). It is exercised only by
    /// the bridge unit tests — do NOT rely on it for live `/cmd@bot` handling, and do not assume it
    /// shares configuration with the live dispatcher.
    telegram_control: TelegramControlParser,
    telegram_control_planner: TelegramControlPlanner,
}

impl<C, TG, OB>
    BridgePipelineHub<
        C,
        TG,
        OB,
        SqliteStore,
        NoopResolvedMessageEnricher,
        NoopResolvedMessageEnricher,
    >
where
    C: ArchiveTopicCreator + Clone + 'static,
    TG: TelegramSender + Clone + 'static,
    OB: OneBotSender + Clone + 'static,
{
    pub fn from_default_pipelines(
        remote_to_telegram: RemoteToTelegramPipeline<C, TG>,
        telegram_to_remote: TelegramToRemotePipeline<OB>,
        remote_to_telegram_event: RemoteToTelegramEventPipeline,
    ) -> Self {
        Self::new(
            remote_to_telegram,
            telegram_to_remote,
            remote_to_telegram_event,
        )
    }
}

impl<C, TG, OB, SA, RE, TE> BridgePipelineHub<C, TG, OB, SA, RE, TE>
where
    C: ArchiveTopicCreator + Clone + 'static,
    TG: TelegramSender + Clone + 'static,
    OB: OneBotSender + Clone + 'static,
    SA: StoreCommandApplier + Clone + 'static,
    RE: ResolvedMessageEnricher + Clone + 'static,
    TE: ResolvedMessageEnricher + Clone + 'static,
{
    pub fn new(
        remote_to_telegram: RemoteToTelegramPipeline<C, TG, SA, RE>,
        telegram_to_remote: TelegramToRemotePipeline<OB, SA, TE>,
        remote_to_telegram_event: RemoteToTelegramEventPipeline<SA>,
    ) -> Self {
        Self {
            remote_to_telegram,
            telegram_to_remote,
            remote_to_telegram_event,
            telegram_control: TelegramControlParser::default(),
            telegram_control_planner: TelegramControlPlanner,
        }
    }

    pub fn with_telegram_control_parser(mut self, parser: TelegramControlParser) -> Self {
        self.telegram_control = parser;
        self
    }

    pub async fn handle_onebot_input(
        &self,
        input: OneBotPipelineInput,
    ) -> Result<BridgeDispatchOutcome, BridgeDispatchError> {
        match input {
            OneBotPipelineInput::Message(message) => {
                let outcome = self.remote_to_telegram.process(message).await?;
                Ok(BridgeDispatchOutcome::RemoteToTelegram(Box::new(outcome)))
            }
            OneBotPipelineInput::Event(event) => {
                let outcome = self.remote_to_telegram_event.process(event).await?;
                Ok(BridgeDispatchOutcome::RemoteToTelegramEvent(Box::new(
                    outcome,
                )))
            }
            // Heartbeat account-online signals are consumed by the connection actor (transport
            // `dispatch_text`/`handle_text`) and never dispatched into the bridge; handle the
            // variant defensively so a wiring regression degrades to an ignored input, not a panic.
            OneBotPipelineInput::AccountOnline(_) => Ok(BridgeDispatchOutcome::Ignored(
                BridgeIgnoredInput::OneBot(OneBotPipelineIgnored::UnknownPayload),
            )),
            OneBotPipelineInput::Ignored(reason) => Ok(BridgeDispatchOutcome::Ignored(
                BridgeIgnoredInput::OneBot(reason),
            )),
        }
    }

    /// Resolve the source lane and enqueue the OneBot input without awaiting the
    /// pipeline result. Returns a [`BridgeDispatchPending`] the caller can resolve on
    /// a detached task, so the transport read loop is never blocked on the pipeline
    /// (this is what keeps the OneBot connection free to demux API responses).
    pub async fn enqueue_onebot_input(
        &self,
        input: OneBotPipelineInput,
    ) -> Result<BridgeDispatchPending, BridgeDispatchError> {
        match input {
            OneBotPipelineInput::Message(message) => {
                let ticket = self.remote_to_telegram.enqueue(message).await?;
                Ok(BridgeDispatchPending::RemoteToTelegram(ticket))
            }
            OneBotPipelineInput::Event(event) => {
                let ticket = self.remote_to_telegram_event.enqueue(event).await?;
                Ok(BridgeDispatchPending::RemoteToTelegramEvent(ticket))
            }
            // See `handle_onebot_input`: account-online is intercepted upstream and never enqueued.
            OneBotPipelineInput::AccountOnline(_) => Ok(BridgeDispatchPending::Immediate(
                BridgeDispatchOutcome::Ignored(BridgeIgnoredInput::OneBot(
                    OneBotPipelineIgnored::UnknownPayload,
                )),
            )),
            OneBotPipelineInput::Ignored(reason) => Ok(BridgeDispatchPending::Immediate(
                BridgeDispatchOutcome::Ignored(BridgeIgnoredInput::OneBot(reason)),
            )),
        }
    }

    pub async fn handle_telegram_input(
        &self,
        input: TelegramPipelineInput,
    ) -> Result<BridgeDispatchOutcome, BridgeDispatchError> {
        match input {
            TelegramPipelineInput::Message { message, meta } => {
                let outcome = self.telegram_to_remote.process(*message, meta).await?;
                Ok(BridgeDispatchOutcome::TelegramToRemote(Box::new(outcome)))
            }
            TelegramPipelineInput::Control(control) => Ok(BridgeDispatchOutcome::TelegramControl(
                self.handle_telegram_control_input(control),
            )),
            TelegramPipelineInput::Ignored(reason) => Ok(BridgeDispatchOutcome::Ignored(
                BridgeIgnoredInput::Telegram(reason),
            )),
        }
    }

    /// Resolve the source lane and enqueue a Telegram message without awaiting the pipeline
    /// result (mirrors [`Self::enqueue_onebot_input`]). Control inputs carry no pipeline job, so
    /// they resolve immediately to their parsed plan; the live dispatch path in
    /// `BridgeApp::dispatch_telegram_input` intercepts and executes control before reaching here.
    pub async fn enqueue_telegram_input(
        &self,
        input: TelegramPipelineInput,
    ) -> Result<TelegramDispatchPending, BridgeDispatchError> {
        match input {
            TelegramPipelineInput::Message { message, meta } => {
                let ticket = self.telegram_to_remote.enqueue(*message, meta).await?;
                Ok(TelegramDispatchPending::TelegramToRemote(ticket))
            }
            TelegramPipelineInput::Control(control) => Ok(TelegramDispatchPending::Immediate(
                BridgeDispatchOutcome::TelegramControl(self.handle_telegram_control_input(control)),
            )),
            TelegramPipelineInput::Ignored(reason) => Ok(TelegramDispatchPending::Immediate(
                BridgeDispatchOutcome::Ignored(BridgeIgnoredInput::Telegram(reason)),
            )),
        }
    }

    fn handle_telegram_control_input(&self, input: TelegramControlInput) -> TelegramControlPlan {
        match input {
            TelegramControlInput::Command(command) => {
                let outcome = self.telegram_control.parse(command);
                self.telegram_control_planner.plan(outcome)
            }
            TelegramControlInput::Callback(callback) => {
                TelegramControlPlan::Ignored(TelegramControlIgnored::CallbackNeedsRunner {
                    target: TelegramControlTarget::from_callback(&callback),
                    data: callback.data,
                })
            }
            // RenameSubmit is synthesized at the grammers ingress and only the full runner
            // (`submit_rename`) can apply it; the thin hub planner defers it, exactly like a callback.
            TelegramControlInput::RenameSubmit(submit) => {
                TelegramControlPlan::Ignored(TelegramControlIgnored::CallbackNeedsRunner {
                    target: TelegramControlTarget {
                        chat_id: submit.chat_id,
                        packed_type: submit.packed_type,
                        message_id: submit.message_id,
                        topic_id: submit.topic_id,
                    },
                    data: format!("rename-submit:{}:{}", submit.im_type, submit.remote_id),
                })
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum BridgeDispatchOutcome {
    RemoteToTelegram(Box<RemoteToTelegramPipelineOutcome>),
    TelegramToRemote(Box<TelegramToRemotePipelineOutcome>),
    RemoteToTelegramEvent(Box<RemoteToTelegramEventOutcome>),
    TelegramControl(TelegramControlPlan),
    Ignored(BridgeIgnoredInput),
}

/// Inspection helpers used by the dispatch tests to assert on a dispatch's pipeline effects. The
/// live dispatch path resolves effects through the pipeline outcomes directly, not via these.
#[cfg(test)]
impl BridgeDispatchOutcome {
    pub fn effects(&self) -> Option<&PipelineEffects> {
        match self {
            Self::RemoteToTelegram(outcome) => match outcome.as_ref() {
                RemoteToTelegramPipelineOutcome::Delivered(delivered) => Some(&delivered.effects),
                RemoteToTelegramPipelineOutcome::Skipped(_) => None,
            },
            Self::TelegramToRemote(outcome) => match outcome.as_ref() {
                TelegramToRemotePipelineOutcome::Delivered(delivered) => Some(&delivered.effects),
                TelegramToRemotePipelineOutcome::Skipped(_) => None,
            },
            Self::RemoteToTelegramEvent(outcome) => match outcome.as_ref() {
                RemoteToTelegramEventOutcome::Applied(effects) => Some(effects),
                RemoteToTelegramEventOutcome::Skipped(_) => None,
            },
            Self::TelegramControl(_) => None,
            Self::Ignored(_) => None,
        }
    }

    pub fn pipeline_effects(&self) -> Option<PipelineEffects> {
        let effects = match self {
            Self::RemoteToTelegram(outcome) => match outcome.as_ref() {
                RemoteToTelegramPipelineOutcome::Delivered(delivered) => delivered.effects.clone(),
                RemoteToTelegramPipelineOutcome::Skipped(skipped) => {
                    PipelineEffects::new(skipped.common.clone())
                }
            },
            Self::TelegramToRemote(outcome) => match outcome.as_ref() {
                TelegramToRemotePipelineOutcome::Delivered(delivered) => delivered.effects.clone(),
                TelegramToRemotePipelineOutcome::Skipped(skipped) => {
                    PipelineEffects::new(skipped.common.clone())
                }
            },
            Self::RemoteToTelegramEvent(outcome) => match outcome.as_ref() {
                RemoteToTelegramEventOutcome::Applied(effects) => effects.clone(),
                RemoteToTelegramEventOutcome::Skipped(skipped) => {
                    PipelineEffects::new(skipped.common.clone())
                }
            },
            Self::TelegramControl(_) | Self::Ignored(_) => return None,
        };

        (!effects.is_empty()).then_some(effects)
    }
}

/// An enqueued-but-not-yet-completed OneBot dispatch. Holds the lane ticket(s) so the
/// caller can resolve the pipeline outcome on a detached task. The lane key was already
/// resolved and the job already enqueued by the time this exists, so per-source ordering
/// is fixed; resolving it concurrently across sources is safe.
pub enum BridgeDispatchPending {
    RemoteToTelegram(
        DeliveryLaneTicket<Result<RemoteToTelegramPipelineOutcome, RemoteToTelegramPipelineError>>,
    ),
    RemoteToTelegramEvent(
        DeliveryLaneTicket<
            Result<RemoteToTelegramEventOutcome, RemoteToTelegramEventPipelineError>,
        >,
    ),
    Immediate(BridgeDispatchOutcome),
}

impl BridgeDispatchPending {
    pub async fn resolve(self) -> Result<BridgeDispatchOutcome, BridgeDispatchError> {
        match self {
            Self::RemoteToTelegram(ticket) => {
                let outcome = ticket
                    .recv()
                    .await
                    .map_err(RemoteToTelegramPipelineError::from)??;
                Ok(BridgeDispatchOutcome::RemoteToTelegram(Box::new(outcome)))
            }
            Self::RemoteToTelegramEvent(ticket) => {
                let outcome = ticket
                    .recv()
                    .await
                    .map_err(RemoteToTelegramEventPipelineError::from)??;
                Ok(BridgeDispatchOutcome::RemoteToTelegramEvent(Box::new(
                    outcome,
                )))
            }
            Self::Immediate(outcome) => Ok(outcome),
        }
    }
}

/// An enqueued-but-not-yet-completed Telegram dispatch (mirrors [`BridgeDispatchPending`]).
/// Holds the lane ticket so the caller can resolve the pipeline outcome on a detached task;
/// control/ignored inputs resolve immediately.
pub enum TelegramDispatchPending {
    TelegramToRemote(
        DeliveryLaneTicket<Result<TelegramToRemotePipelineOutcome, TelegramToRemotePipelineError>>,
    ),
    Immediate(BridgeDispatchOutcome),
}

impl TelegramDispatchPending {
    pub async fn resolve(self) -> Result<BridgeDispatchOutcome, BridgeDispatchError> {
        match self {
            Self::TelegramToRemote(ticket) => {
                let outcome = ticket
                    .recv()
                    .await
                    .map_err(TelegramToRemotePipelineError::from)??;
                Ok(BridgeDispatchOutcome::TelegramToRemote(Box::new(outcome)))
            }
            Self::Immediate(outcome) => Ok(outcome),
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum BridgeIgnoredInput {
    OneBot(OneBotPipelineIgnored),
    Telegram(TelegramPipelineIgnored),
}

#[derive(Debug, thiserror::Error)]
pub enum BridgeDispatchError {
    #[error("remote_to_telegram pipeline failed: {0}")]
    RemoteToTelegram(#[from] RemoteToTelegramPipelineError),

    #[error("telegram_to_remote pipeline failed: {0}")]
    TelegramToRemote(#[from] TelegramToRemotePipelineError),

    #[error("remote_to_telegram event pipeline failed: {0}")]
    RemoteToTelegramEvent(#[from] RemoteToTelegramEventPipelineError),
}

#[cfg(test)]
mod tests {
    use super::{BridgeDispatchOutcome, BridgeIgnoredInput, BridgePipelineHub};
    use crate::adapters::onebot::{
        OneBotPipelineIgnored, OneBotPipelineIngress, OneBotPipelineInput,
    };
    use crate::adapters::telegram::{
        TelegramCommandInput, TelegramControlInput, TelegramIncomingChat, TelegramIncomingMessage,
        TelegramIncomingPart, TelegramIncomingSender, TelegramIncomingUpdate,
        TelegramPipelineIgnored, TelegramPipelineIngress,
    };
    use crate::app::control::{
        TelegramControlPlan, TelegramControlServiceRequest, TelegramControlTarget,
    };
    use crate::domain::{
        Endpoint, ImType, MessageMappingDraft, MessageStatus, PeerType, PipelineDiagnosticKind,
        RemoteChatId, RemoteChatKey, RemotePartId, SkipReason, TelegramDeliveryTarget,
    };
    use crate::pipelines::{
        RemoteToTelegramEventPipeline, RemoteToTelegramPipeline, RemoteToTelegramPipelineOutcome,
        TelegramToRemotePipeline, TelegramToRemotePipelineOutcome,
    };
    use crate::store::SqliteStore;

    use crate::app::test_support::{FakeArchiveTopicCreator, FakeOneBotSender, FakeTelegramSender};

    async fn migrated_store() -> SqliteStore {
        let store = SqliteStore::in_memory().await.unwrap();
        store.migrate().await.unwrap();
        store
    }

    fn endpoint() -> Endpoint {
        Endpoint::new(ImType::Qq, "10001")
    }

    fn remote_chat_key() -> RemoteChatKey {
        RemoteChatKey::new(endpoint(), PeerType::Group, "42")
    }

    async fn linked_store() -> (SqliteStore, RemoteChatId) {
        let store = migrated_store().await;
        let remote_chat_id = store
            .upsert_remote_chat(&remote_chat_key(), Some("group name"))
            .await
            .unwrap();
        store
            .upsert_direct_link(2, -100, remote_chat_id)
            .await
            .unwrap();
        (store, remote_chat_id)
    }

    fn hub(
        store: SqliteStore,
        telegram: FakeTelegramSender,
        onebot: FakeOneBotSender,
    ) -> BridgePipelineHub<FakeArchiveTopicCreator, FakeTelegramSender, FakeOneBotSender> {
        BridgePipelineHub::from_default_pipelines(
            RemoteToTelegramPipeline::new(
                store.clone(),
                TelegramDeliveryTarget {
                    chat_id: -999,
                    topic_id: None,
                },
                FakeArchiveTopicCreator,
                telegram,
            ),
            TelegramToRemotePipeline::new(store.clone(), onebot),
            RemoteToTelegramEventPipeline::new(store),
        )
    }

    fn telegram_update(text: &str) -> crate::adapters::telegram::TelegramPipelineInput {
        TelegramPipelineIngress.accept(TelegramIncomingUpdate::Message(TelegramIncomingMessage {
            chat: TelegramIncomingChat {
                chat_id: -100,
                packed_type: 2,
            },
            message_id: 42,
            topic_id: None,
            sender: TelegramIncomingSender {
                user_id: 7,
                display_name: "Duo".to_owned(),
            },
            timestamp: 1,
            reply_to_message_id: None,
            forwarded: false,
            parts: vec![TelegramIncomingPart::Text {
                text: text.to_owned(),
            }],
        }))
    }

    async fn onebot_message(text: &str) -> OneBotPipelineInput {
        let incoming = crate::adapters::onebot::classify_text(
            &serde_json::json!({
                "post_type": "message",
                "time": 1710000000,
                "self_id": 10001,
                "message_type": "group",
                "sub_type": "normal",
                "message_id": 901,
                "group_id": 42,
                "user_id": 12345,
                "message": [
                    { "type": "text", "data": { "text": text } }
                ],
                "sender": {
                    "user_id": 12345,
                    "nickname": "Alice",
                    "card": "",
                    "role": "member"
                }
            })
            .to_string(),
        )
        .unwrap();
        OneBotPipelineIngress::new(endpoint())
            .accept(incoming)
            .unwrap()
    }

    #[tokio::test]
    async fn dispatches_onebot_message_to_remote_to_telegram_pipeline() {
        let (store, remote_chat_id) = linked_store().await;
        let telegram = FakeTelegramSender::default();
        let app = hub(store.clone(), telegram.clone(), FakeOneBotSender::default());

        let outcome = app
            .handle_onebot_input(onebot_message("hello").await)
            .await
            .unwrap();
        assert!(outcome.effects().is_some());

        let BridgeDispatchOutcome::RemoteToTelegram(delivered) = outcome else {
            unreachable!();
        };
        let RemoteToTelegramPipelineOutcome::Delivered(delivered) = *delivered else {
            unreachable!();
        };
        assert!(delivered.effects.diagnostics.is_empty());
        let mapping = store
            .message_mapping_by_remote_part(remote_chat_id, "901", &RemotePartId::primary())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(mapping.tg_msg_id, 900);
        assert_eq!(
            telegram.sent.lock().unwrap().as_slice(),
            &["Alice:\nhello".to_owned()]
        );
    }

    #[tokio::test]
    async fn dispatches_telegram_message_to_telegram_to_remote_pipeline() {
        let (store, remote_chat_id) = linked_store().await;
        let onebot = FakeOneBotSender::default();
        let app = hub(store.clone(), FakeTelegramSender::default(), onebot.clone());

        let outcome = app
            .handle_telegram_input(telegram_update("hello remote"))
            .await
            .unwrap();
        assert!(outcome.effects().is_some());

        let BridgeDispatchOutcome::TelegramToRemote(delivered) = outcome else {
            unreachable!();
        };
        let TelegramToRemotePipelineOutcome::Delivered(delivered) = *delivered else {
            unreachable!();
        };
        assert!(delivered.effects.diagnostics.is_empty());
        let mapping = store
            .message_mapping_by_telegram(-100, 42)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(mapping.remote_chat_id, remote_chat_id);
        assert_eq!(mapping.remote_msg_id, "r900");
        assert_eq!(
            onebot.sent.lock().unwrap().as_slice(),
            &["hello remote".to_owned()]
        );
    }

    #[tokio::test]
    async fn skipped_pipeline_diagnostics_are_exposed_as_effects() {
        let store = migrated_store().await;
        let app = hub(
            store,
            FakeTelegramSender::default(),
            FakeOneBotSender::default(),
        );

        let outcome = app
            .handle_telegram_input(telegram_update("nowhere"))
            .await
            .unwrap();

        let BridgeDispatchOutcome::TelegramToRemote(skipped) = &outcome else {
            unreachable!();
        };
        let TelegramToRemotePipelineOutcome::Skipped(skipped) = skipped.as_ref() else {
            unreachable!();
        };
        assert_eq!(skipped.reason, SkipReason::NoRoute);

        let effects = outcome.pipeline_effects().unwrap();
        assert!(effects.store_commands.is_empty());
        assert!(effects.notify_commands.is_empty());
        assert_eq!(effects.diagnostics.len(), 1);
        assert_eq!(
            effects.diagnostics[0].kind,
            PipelineDiagnosticKind::RouteMissing
        );
    }

    #[tokio::test]
    async fn dispatches_telegram_control_to_control_parser() {
        let (store, _) = linked_store().await;
        let app = hub(
            store,
            FakeTelegramSender::default(),
            FakeOneBotSender::default(),
        );

        let telegram_control = app
            .handle_telegram_input(
                TelegramPipelineIngress.accept(TelegramIncomingUpdate::Control(
                    TelegramControlInput::Command(TelegramCommandInput {
                        chat_id: -100,
                        packed_type: 2,
                        message_id: Some(42),
                        topic_id: None,
                        reply_to_message_id: None,
                        command: "/link".to_owned(),
                    }),
                )),
            )
            .await
            .unwrap();
        assert_eq!(
            telegram_control,
            BridgeDispatchOutcome::TelegramControl(TelegramControlPlan::Service(
                TelegramControlServiceRequest::ShowLinkList {
                    target: TelegramControlTarget {
                        chat_id: -100,
                        packed_type: 2,
                        message_id: Some(42),
                        topic_id: None,
                    },
                    keyword: None,
                    page: 0,
                }
            ))
        );
        assert!(telegram_control.effects().is_none());

        let onebot_ignored = app
            .handle_onebot_input(OneBotPipelineInput::Ignored(
                OneBotPipelineIgnored::UnknownPayload,
            ))
            .await
            .unwrap();
        assert_eq!(
            onebot_ignored,
            BridgeDispatchOutcome::Ignored(BridgeIgnoredInput::OneBot(
                OneBotPipelineIgnored::UnknownPayload
            ))
        );
        assert!(onebot_ignored.effects().is_none());
    }

    #[tokio::test]
    async fn dispatches_ignored_inputs_without_touching_pipelines() {
        let (store, _) = linked_store().await;
        let app = hub(
            store,
            FakeTelegramSender::default(),
            FakeOneBotSender::default(),
        );

        let telegram_ignored = app
            .handle_telegram_input(TelegramPipelineIngress.accept(
                TelegramIncomingUpdate::Service {
                    label: "pinned message".to_owned(),
                },
            ))
            .await
            .unwrap();
        assert_eq!(
            telegram_ignored,
            BridgeDispatchOutcome::Ignored(BridgeIgnoredInput::Telegram(
                TelegramPipelineIgnored::Service {
                    label: "pinned message".to_owned()
                }
            ))
        );
        assert!(telegram_ignored.effects().is_none());

        let onebot_ignored = app
            .handle_onebot_input(OneBotPipelineInput::Ignored(
                OneBotPipelineIgnored::UnknownPayload,
            ))
            .await
            .unwrap();
        assert_eq!(
            onebot_ignored,
            BridgeDispatchOutcome::Ignored(BridgeIgnoredInput::OneBot(
                OneBotPipelineIgnored::UnknownPayload
            ))
        );
        assert!(onebot_ignored.effects().is_none());
    }

    #[tokio::test]
    async fn dispatches_onebot_recall_event_to_event_pipeline() {
        let (store, remote_chat_id) = linked_store().await;
        store
            .save_message_mapping(&MessageMappingDraft {
                remote_chat_id,
                remote_sender_id: None,
                remote_msg_id: "901".to_owned(),
                remote_part_id: RemotePartId::primary(),
                tg_chat_id: -100,
                tg_msg_id: 900,
                content: "old".to_owned(),
                status: MessageStatus::Sent,
            })
            .await
            .unwrap();
        let recall_incoming = crate::adapters::onebot::classify_text(
            &serde_json::json!({
                "post_type": "notice",
                "notice_type": "group_recall",
                "time": 1710000001,
                "self_id": 10001,
                "message_id": 901,
                "user_id": 12345,
                "group_id": 42,
                "operator_id": 12345
            })
            .to_string(),
        )
        .unwrap();
        let OneBotPipelineInput::Event(event) = OneBotPipelineIngress::new(endpoint())
            .accept(recall_incoming)
            .unwrap()
        else {
            unreachable!();
        };
        let app = hub(
            store.clone(),
            FakeTelegramSender::default(),
            FakeOneBotSender::default(),
        );

        let outcome = app
            .handle_onebot_input(OneBotPipelineInput::Event(event))
            .await
            .unwrap();
        assert!(outcome.effects().is_some());

        let BridgeDispatchOutcome::RemoteToTelegramEvent(event_outcome) = outcome else {
            unreachable!();
        };
        let crate::pipelines::RemoteToTelegramEventOutcome::Applied(effects) = *event_outcome
        else {
            unreachable!();
        };
        assert_eq!(effects.notify_commands.len(), 1);
        let mapping = store
            .message_mapping_by_remote_part(remote_chat_id, "901", &RemotePartId::primary())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(mapping.status, MessageStatus::Recalled);
    }
}
