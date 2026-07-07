use serde_json::Value;

use crate::adapters::onebot::endpoint::EndpointIncoming;
use crate::adapters::onebot::normalize::{
    NormalizedOneBotInput, OneBotNormalizeError, OneBotNormalizeIgnored, OneBotNormalizer,
};
use crate::adapters::onebot::protocol::AccountOnlineObservation;
use crate::domain::{Endpoint, IngestedEvent, IngestedMessage};

#[derive(Debug, Clone)]
pub struct OneBotPipelineIngress {
    normalizer: OneBotNormalizer,
}

impl OneBotPipelineIngress {
    pub fn new(endpoint: Endpoint) -> Self {
        Self {
            normalizer: OneBotNormalizer::new(endpoint),
        }
    }

    pub fn from_normalizer(normalizer: OneBotNormalizer) -> Self {
        Self { normalizer }
    }

    pub fn accept(
        &self,
        incoming: EndpointIncoming,
    ) -> Result<OneBotPipelineInput, OneBotPipelineIngressError> {
        match incoming {
            EndpointIncoming::Event(event) => self
                .normalizer
                .normalize_event(*event)
                .map(OneBotPipelineInput::from)
                .map_err(OneBotPipelineIngressError::from),
            EndpointIncoming::MatchedResponse { echo } => Ok(OneBotPipelineInput::Ignored(
                OneBotPipelineIgnored::MatchedResponse { echo },
            )),
            EndpointIncoming::LateResponse(response) => Ok(OneBotPipelineInput::Ignored(
                OneBotPipelineIgnored::LateResponse {
                    echo: optional_value_string(response.echo.as_ref()),
                },
            )),
            EndpointIncoming::UnexpectedRequest(request) => Ok(OneBotPipelineInput::Ignored(
                OneBotPipelineIgnored::UnexpectedRequest {
                    action: request.action,
                },
            )),
            EndpointIncoming::Unknown(_) => Ok(OneBotPipelineInput::Ignored(
                OneBotPipelineIgnored::UnknownPayload,
            )),
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum OneBotPipelineInput {
    Message(IngestedMessage),
    Event(IngestedEvent),
    /// A heartbeat reported a KNOWN account online state (with its wire observation time); the
    /// connection actor consumes it locally (it never dispatches into the bridge). See
    /// [`NormalizedOneBotInput::AccountOnline`].
    AccountOnline(AccountOnlineObservation),
    Ignored(OneBotPipelineIgnored),
}

impl OneBotPipelineInput {
    /// Stamp the instant the inbound frame was read off the wire (before classify/normalize) onto the
    /// carried message/event so the timing line can report `recv` (parse+normalize CPU). A no-op when
    /// timing is disabled or for ignored inputs.
    pub fn stamp_wire_recv(&self, at: std::time::Instant) {
        match self {
            Self::Message(message) => message.context.common.timer.set_wire_recv_at(at),
            Self::Event(event) => event.context.common.timer.set_wire_recv_at(at),
            Self::AccountOnline(_) | Self::Ignored(_) => {}
        }
    }
}

impl From<NormalizedOneBotInput> for OneBotPipelineInput {
    fn from(input: NormalizedOneBotInput) -> Self {
        match input {
            NormalizedOneBotInput::Message(message) => Self::Message(message),
            NormalizedOneBotInput::Event(event) => Self::Event(event),
            NormalizedOneBotInput::AccountOnline(observation) => Self::AccountOnline(observation),
            NormalizedOneBotInput::Ignored(reason) => {
                Self::Ignored(OneBotPipelineIgnored::Normalized(reason))
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OneBotPipelineIgnored {
    Normalized(OneBotNormalizeIgnored),
    MatchedResponse { echo: String },
    LateResponse { echo: Option<String> },
    UnexpectedRequest { action: String },
    UnknownPayload,
}

#[derive(Debug, thiserror::Error, Clone, PartialEq, Eq)]
pub enum OneBotPipelineIngressError {
    #[error("failed to normalize OneBot event for pipeline: {0}")]
    Normalize(#[from] OneBotNormalizeError),
}

fn optional_value_string(value: Option<&Value>) -> Option<String> {
    value.map(|value| {
        value
            .as_str()
            .map(ToOwned::to_owned)
            .unwrap_or_else(|| value.to_string())
    })
}

#[cfg(test)]
mod tests {
    use std::future::Future;
    use std::pin::Pin;
    use std::sync::atomic::AtomicU64;
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    use serde_json::{Value, json};
    use tokio::sync::mpsc;
    use tokio::task::JoinHandle;

    use super::{OneBotPipelineIgnored, OneBotPipelineIngress, OneBotPipelineInput};
    use crate::adapters::onebot::protocol::{ApiResponseEnvelope, IncomingPayload};
    use crate::adapters::onebot::{
        ConnectionCommand, OneBotActionSender, OneBotEndpointClient, PendingCalls, classify_text,
    };
    use crate::delivery::{TelegramDeliveryError, TelegramSender};
    use crate::domain::{
        BridgeDirection, BridgeMessage, Endpoint, ImType, IngestedMessage, MessageFlags,
        MessagePart, PeerType, RemoteChatId, RemoteChatKey, RemotePartId, RenderItem, Sender,
        SenderIdentity, SourceChat, SourceMessageRef, TelegramChatRef, TelegramDeliveryTarget,
        TelegramMessageRef, TelegramRenderMessage,
    };
    use crate::pipelines::{
        ArchiveTopicCreator, CreateArchiveTopicRequest, RemoteToTelegramPipeline,
        RemoteToTelegramPipelineOutcome, RemoteToTelegramResolveError, TelegramIngressMeta,
        TelegramToRemotePipeline, TelegramToRemotePipelineOutcome,
    };
    use crate::store::SqliteStore;

    #[derive(Clone)]
    struct FakeArchiveTopicCreator {
        topic_id: i32,
        requests: Arc<Mutex<Vec<CreateArchiveTopicRequest>>>,
    }

    impl FakeArchiveTopicCreator {
        fn new(topic_id: i32) -> Self {
            Self {
                topic_id,
                requests: Arc::new(Mutex::new(Vec::new())),
            }
        }
    }

    impl ArchiveTopicCreator for FakeArchiveTopicCreator {
        fn create_archive_topic(
            &self,
            request: CreateArchiveTopicRequest,
        ) -> Pin<Box<dyn Future<Output = Result<i32, RemoteToTelegramResolveError>> + Send + '_>>
        {
            self.requests.lock().unwrap().push(request);
            let topic_id = self.topic_id;
            Box::pin(async move { Ok(topic_id) })
        }

        fn edit_archive_topic_title(
            &self,
            _archive_chat_id: i64,
            _topic_id: i32,
            _title: String,
        ) -> Pin<Box<dyn Future<Output = Result<(), RemoteToTelegramResolveError>> + Send + '_>>
        {
            Box::pin(async { Ok(()) })
        }
    }

    #[derive(Clone)]
    struct FakeTelegramSender {
        sent: Arc<Mutex<Vec<SentTelegramItem>>>,
        next_msg_id: Arc<Mutex<i32>>,
    }

    #[derive(Debug, Clone, PartialEq, Eq)]
    struct SentTelegramItem {
        target: TelegramDeliveryTarget,
        content: String,
    }

    impl FakeTelegramSender {
        fn new(first_msg_id: i32) -> Self {
            Self {
                sent: Arc::new(Mutex::new(Vec::new())),
                next_msg_id: Arc::new(Mutex::new(first_msg_id)),
            }
        }

        fn sent(&self) -> Vec<SentTelegramItem> {
            self.sent.lock().unwrap().clone()
        }
    }

    impl TelegramSender for FakeTelegramSender {
        fn send<'a>(
            &'a self,
            target: &'a TelegramDeliveryTarget,
            item: &'a RenderItem<TelegramRenderMessage>,
        ) -> Pin<
            Box<dyn Future<Output = Result<TelegramMessageRef, TelegramDeliveryError>> + Send + 'a>,
        > {
            let this = self.clone();
            let target = target.clone();
            let content = item.target.content.clone();

            Box::pin(async move {
                this.sent.lock().unwrap().push(SentTelegramItem {
                    target: target.clone(),
                    content,
                });
                let msg_id = {
                    let mut next_msg_id = this.next_msg_id.lock().unwrap();
                    let msg_id = *next_msg_id;
                    *next_msg_id += 1;
                    msg_id
                };

                Ok(TelegramMessageRef {
                    chat: TelegramChatRef {
                        chat_id: target.chat_id,
                    },
                    msg_id,
                })
            })
        }
    }

    fn ok_response_envelope(echo: &str) -> ApiResponseEnvelope {
        let IncomingPayload::Response(envelope) = IncomingPayload::parse_text(
            &json!({ "status": "ok", "retcode": 0, "data": { "message_id": 900 }, "echo": echo })
                .to_string(),
        )
        .unwrap() else {
            panic!("expected response payload");
        };
        envelope
    }

    /// A stand-in ConnectionActor: drains the mailbox, resolving each call with an OK response, and
    /// records the wire frames it observed.
    fn spawn_echo_responder(
        mut rx: mpsc::Receiver<ConnectionCommand>,
        sent: Arc<Mutex<Vec<String>>>,
    ) -> JoinHandle<()> {
        tokio::spawn(async move {
            let mut pending = PendingCalls::new();
            while let Some(command) = rx.recv().await {
                match command {
                    ConnectionCommand::Call {
                        echo,
                        wire_text,
                        reply,
                        ..
                    } => {
                        sent.lock().unwrap().push(wire_text);
                        pending.register(echo.clone(), reply);
                        pending.resolve(ok_response_envelope(&echo));
                    }
                    ConnectionCommand::Cancel { echo } => pending.cancel(&echo),
                }
            }
        })
    }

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

    fn telegram_message(msg_id: i32, text: &str) -> BridgeMessage {
        let chat = TelegramChatRef { chat_id: -100 };
        BridgeMessage {
            source: SourceMessageRef::Telegram {
                chat: chat.clone(),
                msg_id,
            },
            chat: SourceChat::Telegram(chat),
            sender: Sender {
                identity: SenderIdentity::Telegram { user_id: 7 },
                display_name: "Duo".to_owned(),
            },
            timestamp: 1,
            reply_to: None,
            thread: None,
            parts: vec![MessagePart::text(text)],
            flags: MessageFlags::default(),
        }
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

    #[tokio::test]
    async fn onebot_event_enters_remote_to_telegram_pipeline() {
        let (store, remote_chat_id) = linked_store().await;
        let incoming = classify_text(
            &json!({
                "post_type": "message",
                "time": 1710000000,
                "self_id": 10001,
                "message_type": "group",
                "sub_type": "normal",
                "message_id": 901,
                "group_id": 42,
                "user_id": 12345,
                "message": [
                    { "type": "text", "data": { "text": "hello from onebot" } }
                ],
                "sender": {
                    "user_id": 12345,
                    "nickname": "Alice",
                    "card": "Alice Card",
                    "role": "member"
                }
            })
            .to_string(),
        )
        .unwrap();
        let ingress = OneBotPipelineIngress::new(endpoint());
        let OneBotPipelineInput::Message(message) = ingress.accept(incoming).unwrap() else {
            unreachable!();
        };
        let sender = FakeTelegramSender::new(900);
        let pipeline = RemoteToTelegramPipeline::new(
            store.clone(),
            TelegramDeliveryTarget {
                chat_id: -999,
                topic_id: None,
            },
            FakeArchiveTopicCreator::new(88),
            sender.clone(),
        );

        let outcome = pipeline.process(message).await.unwrap();

        let RemoteToTelegramPipelineOutcome::Delivered(delivered) = outcome else {
            unreachable!();
        };
        assert!(delivered.effects.diagnostics.is_empty());
        assert_eq!(sender.sent().len(), 1);
        assert_eq!(sender.sent()[0].target.chat_id, -100);
        assert_eq!(sender.sent()[0].content, "Alice Card:\nhello from onebot");

        let mapping = store
            .message_mapping_by_remote_part(remote_chat_id, "901", &RemotePartId::primary())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(mapping.tg_chat_id, -100);
        assert_eq!(mapping.tg_msg_id, 900);
    }

    #[tokio::test]
    async fn telegram_pipeline_sends_through_onebot_endpoint_client() {
        let (store, remote_chat_id) = linked_store().await;
        let (command_tx, command_rx) = mpsc::channel(8);
        let sent = Arc::new(Mutex::new(Vec::new()));
        let _responder = spawn_echo_responder(command_rx, sent.clone());
        let client = OneBotEndpointClient::new(
            command_tx,
            Arc::new(AtomicU64::new(1)),
            Duration::from_secs(1),
            crate::adapters::onebot::EndpointBudgets::new(),
        );
        let sender = OneBotActionSender::new(client);
        let pipeline = TelegramToRemotePipeline::new(store.clone(), sender);

        let outcome = pipeline
            .process(
                IngestedMessage::new(
                    BridgeDirection::TelegramToRemote,
                    telegram_message(42, "hello to onebot"),
                ),
                TelegramIngressMeta {
                    tg_packed_type: 2,
                    tg_topic_id: None,
                },
            )
            .await
            .unwrap();

        let TelegramToRemotePipelineOutcome::Delivered(delivered) = outcome else {
            unreachable!();
        };
        assert!(delivered.effects.diagnostics.is_empty());
        let sent = sent.lock().unwrap().clone();
        assert_eq!(sent.len(), 1);
        let wire: Value = serde_json::from_str(&sent[0]).unwrap();
        assert_eq!(wire["action"], "send_msg");
        assert_eq!(wire["params"]["group_id"], "42");
        assert_eq!(wire["params"]["message"][0]["type"], "text");
        assert_eq!(
            wire["params"]["message"][0]["data"]["text"],
            "hello to onebot"
        );

        let mapping = store
            .message_mapping_by_telegram(-100, 42)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(mapping.remote_chat_id, remote_chat_id);
        assert_eq!(mapping.remote_msg_id, "900");
        assert_eq!(mapping.remote_part_id, RemotePartId::primary());
    }

    #[test]
    fn non_event_endpoint_payloads_do_not_enter_pipeline() {
        let ingress = OneBotPipelineIngress::new(endpoint());
        let input = ingress
            .accept(crate::adapters::onebot::EndpointIncoming::MatchedResponse {
                echo: "tp-1".to_owned(),
            })
            .unwrap();

        assert_eq!(
            input,
            OneBotPipelineInput::Ignored(OneBotPipelineIgnored::MatchedResponse {
                echo: "tp-1".to_owned()
            })
        );
    }

    #[test]
    fn late_response_keeps_echo_for_diagnostics() {
        let ingress = OneBotPipelineIngress::new(endpoint());
        let response = serde_json::from_value(json!({
            "status": "ok",
            "retcode": 0,
            "data": {},
            "echo": "late-1"
        }))
        .unwrap();

        let input = ingress
            .accept(crate::adapters::onebot::EndpointIncoming::LateResponse(
                response,
            ))
            .unwrap();

        assert_eq!(
            input,
            OneBotPipelineInput::Ignored(OneBotPipelineIgnored::LateResponse {
                echo: Some("late-1".to_owned())
            })
        );
    }
}
