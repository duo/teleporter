use crate::domain::{
    BridgeDirection, BridgeMessage, ContactPart, Dimensions, ImType, IngestedMessage, LocationPart,
    MediaKind, MediaPart, MediaSource, MessageFlags, MessagePart, Sender, SenderIdentity,
    SourceChat, SourceMessageRef, StickerPart, TelegramChatRef, TelegramIngressMeta, TextPart,
    ThreadRef, UnsupportedPart,
};

#[derive(Debug, Clone, Copy, Default)]
pub struct TelegramPipelineIngress;

impl TelegramPipelineIngress {
    pub fn accept(&self, incoming: TelegramIncomingUpdate) -> TelegramPipelineInput {
        match incoming {
            TelegramIncomingUpdate::Message(message) => self.message(message),
            TelegramIncomingUpdate::Control(control) => TelegramPipelineInput::Control(control),
            TelegramIncomingUpdate::Service { label } => {
                TelegramPipelineInput::Ignored(TelegramPipelineIgnored::Service { label })
            }
        }
    }

    fn message(&self, message: TelegramIncomingMessage) -> TelegramPipelineInput {
        let parts = message
            .parts
            .into_iter()
            .map(MessagePart::from)
            .collect::<Vec<_>>();
        if parts.is_empty() {
            return TelegramPipelineInput::Ignored(TelegramPipelineIgnored::EmptyMessage {
                chat_id: message.chat.chat_id,
                message_id: message.message_id,
            });
        }

        let chat = TelegramChatRef {
            chat_id: message.chat.chat_id,
        };
        let reply_to = message
            .reply_to_message_id
            .map(|msg_id| SourceMessageRef::Telegram {
                chat: chat.clone(),
                msg_id,
            });
        let bridge = BridgeMessage {
            source: SourceMessageRef::Telegram {
                chat: chat.clone(),
                msg_id: message.message_id,
            },
            chat: SourceChat::Telegram(chat),
            sender: Sender {
                identity: SenderIdentity::Telegram {
                    user_id: message.sender.user_id,
                },
                display_name: message.sender.display_name,
            },
            timestamp: message.timestamp,
            reply_to,
            thread: message.topic_id.map(|id| ThreadRef {
                id: id.to_string(),
                title: None,
            }),
            parts,
            flags: MessageFlags {
                forwarded: message.forwarded,
                ephemeral: false,
            },
        };
        let meta = TelegramIngressMeta {
            tg_packed_type: message.chat.packed_type,
            tg_topic_id: message.topic_id,
        };

        TelegramPipelineInput::Message {
            message: Box::new(IngestedMessage::new(
                BridgeDirection::TelegramToRemote,
                bridge,
            )),
            meta,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum TelegramIncomingUpdate {
    Message(TelegramIncomingMessage),
    Control(TelegramControlInput),
    Service { label: String },
}

#[derive(Debug, Clone, PartialEq)]
pub struct TelegramIncomingMessage {
    pub chat: TelegramIncomingChat,
    pub message_id: i32,
    pub topic_id: Option<i32>,
    pub sender: TelegramIncomingSender,
    pub timestamp: i64,
    pub reply_to_message_id: Option<i32>,
    pub forwarded: bool,
    pub parts: Vec<TelegramIncomingPart>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TelegramIncomingChat {
    pub chat_id: i64,
    pub packed_type: i32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TelegramIncomingSender {
    pub user_id: i64,
    pub display_name: String,
}

#[derive(Debug, Clone, PartialEq)]
pub enum TelegramIncomingPart {
    Text {
        text: String,
    },
    Photo {
        file_id: String,
        filename: Option<String>,
        mime: Option<String>,
        caption: Option<String>,
        size: Option<u64>,
        dimensions: Option<Dimensions>,
    },
    Document {
        file_id: String,
        filename: Option<String>,
        mime: Option<String>,
        caption: Option<String>,
        size: Option<u64>,
    },
    Voice {
        file_id: String,
        filename: Option<String>,
        mime: Option<String>,
        caption: Option<String>,
        size: Option<u64>,
        duration_ms: Option<u64>,
    },
    Video {
        file_id: String,
        filename: Option<String>,
        mime: Option<String>,
        caption: Option<String>,
        size: Option<u64>,
        duration_ms: Option<u64>,
        dimensions: Option<Dimensions>,
    },
    Sticker {
        file_id: String,
        emoji: Option<String>,
        mime: Option<String>,
    },
    Location(LocationPart),
    Contact(ContactPart),
    Unsupported {
        label: String,
        fallback: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TelegramControlInput {
    Command(TelegramCommandInput),
    Callback(TelegramCallbackInput),
    /// A captured `/rule` rename: the admin's next plain-text message while a rename was pending for
    /// the chat. Synthesized at the grammers ingress (so the name never enters relay) and carries the
    /// already-resolved sender from the pending-rename cache.
    RenameSubmit(TelegramRenameSubmitInput),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TelegramCommandInput {
    pub chat_id: i64,
    pub packed_type: i32,
    pub message_id: Option<i32>,
    pub topic_id: Option<i32>,
    /// The message this command replies to, if any. Lets `/rule` (sent as a reply to a bridged
    /// message) open that message's sender panel directly. `None` for a standalone command.
    pub reply_to_message_id: Option<i32>,
    pub command: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TelegramCallbackInput {
    pub chat_id: i64,
    pub packed_type: i32,
    pub message_id: Option<i32>,
    pub topic_id: Option<i32>,
    pub data: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TelegramRenameSubmitInput {
    pub chat_id: i64,
    pub packed_type: i32,
    pub message_id: Option<i32>,
    pub topic_id: Option<i32>,
    /// The sender being renamed (always a user), resolved from the pending-rename cache at capture.
    pub im_type: ImType,
    pub remote_id: String,
    /// The raw admin-typed text; the control service trims and length-validates it.
    pub text: String,
    /// The rule panel's render context, carried from the pending-rename cache so the capture edits
    /// the panel back in place (no extra confirmation message). `panel_message_id` is `None` only for
    /// a legacy/edge pending with no recorded panel, in which case a fresh reply is sent instead.
    pub panel_message_id: Option<i32>,
    pub page: u64,
    pub keyword: Option<String>,
    pub from_list: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub enum TelegramPipelineInput {
    Message {
        message: Box<IngestedMessage>,
        meta: TelegramIngressMeta,
    },
    Control(TelegramControlInput),
    Ignored(TelegramPipelineIgnored),
}

impl TelegramPipelineInput {
    /// Stamp the instant the inbound update was read off the wire (before parse/normalize) onto the
    /// carried message so the timing line can report `recv`. A no-op when timing is disabled or for
    /// control/ignored inputs (which carry no pipeline timer).
    pub fn stamp_wire_recv(&self, at: std::time::Instant) {
        if let Self::Message { message, .. } = self {
            message.context.common.timer.set_wire_recv_at(at);
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TelegramPipelineIgnored {
    Service { label: String },
    EmptyMessage { chat_id: i64, message_id: i32 },
}

impl From<TelegramIncomingPart> for MessagePart {
    fn from(part: TelegramIncomingPart) -> Self {
        match part {
            TelegramIncomingPart::Text { text } => MessagePart::Text(TextPart::plain(text)),
            TelegramIncomingPart::Photo {
                file_id,
                filename,
                mime,
                caption,
                size,
                dimensions,
            } => media_part(TelegramMediaPartInput {
                kind: MediaKind::Image,
                file_id,
                filename,
                mime,
                caption,
                size,
                duration_ms: None,
                dimensions,
            }),
            TelegramIncomingPart::Document {
                file_id,
                filename,
                mime,
                caption,
                size,
            } => media_part(TelegramMediaPartInput {
                kind: MediaKind::File,
                file_id,
                filename,
                mime,
                caption,
                size,
                duration_ms: None,
                dimensions: None,
            }),
            TelegramIncomingPart::Voice {
                file_id,
                filename,
                mime,
                caption,
                size,
                duration_ms,
            } => media_part(TelegramMediaPartInput {
                kind: MediaKind::Voice,
                file_id,
                filename,
                mime,
                caption,
                size,
                duration_ms,
                dimensions: None,
            }),
            TelegramIncomingPart::Video {
                file_id,
                filename,
                mime,
                caption,
                size,
                duration_ms,
                dimensions,
            } => media_part(TelegramMediaPartInput {
                kind: MediaKind::Video,
                file_id,
                filename,
                mime,
                caption,
                size,
                duration_ms,
                dimensions,
            }),
            TelegramIncomingPart::Sticker {
                file_id,
                emoji,
                mime,
            } => MessagePart::Sticker(StickerPart {
                source: MediaSource::PlatformFile {
                    id: file_id.clone(),
                },
                alt: emoji,
                mime,
                platform_id: Some(file_id),
                // Telegram's incoming sticker part does not surface a size; the enricher's
                // post-download resident-length cap still applies.
                size: None,
            }),
            TelegramIncomingPart::Location(location) => MessagePart::Location(location),
            TelegramIncomingPart::Contact(contact) => MessagePart::Contact(contact),
            TelegramIncomingPart::Unsupported { label, fallback } => {
                MessagePart::Unsupported(UnsupportedPart {
                    label,
                    fallback: vec![TextPart::plain(fallback)],
                })
            }
        }
    }
}

struct TelegramMediaPartInput {
    kind: MediaKind,
    file_id: String,
    filename: Option<String>,
    mime: Option<String>,
    caption: Option<String>,
    size: Option<u64>,
    duration_ms: Option<u64>,
    dimensions: Option<Dimensions>,
}

fn media_part(input: TelegramMediaPartInput) -> MessagePart {
    MessagePart::Media(MediaPart {
        kind: input.kind,
        source: MediaSource::PlatformFile { id: input.file_id },
        filename: input.filename,
        mime: input.mime,
        caption: caption_text(input.caption),
        size: input.size,
        duration_ms: input.duration_ms,
        dimensions: input.dimensions,
    })
}

fn caption_text(caption: Option<String>) -> Vec<TextPart> {
    caption
        .filter(|caption| !caption.is_empty())
        .map(TextPart::plain)
        .into_iter()
        .collect()
}

#[cfg(test)]
mod tests {
    use std::future::Future;
    use std::pin::Pin;
    use std::sync::{Arc, Mutex};

    use super::{
        TelegramCallbackInput, TelegramCommandInput, TelegramControlInput, TelegramIncomingChat,
        TelegramIncomingMessage, TelegramIncomingPart, TelegramIncomingSender,
        TelegramIncomingUpdate, TelegramPipelineIgnored, TelegramPipelineIngress,
        TelegramPipelineInput,
    };
    use crate::delivery::{OneBotDeliveryError, OneBotSender};
    use crate::domain::{
        Dimensions, Endpoint, ImType, LocationPart, MediaKind, MediaSource, MessagePart, PeerType,
        RemoteChatId, RemoteChatKey, RemoteDeliveryTarget, RemoteResolvedMessageRef, RenderItem,
        SenderIdentity, SourceChat, SourceMessageRef, TelegramChatRef,
    };
    use crate::pipelines::{TelegramToRemotePipeline, TelegramToRemotePipelineOutcome};
    use crate::store::SqliteStore;

    #[derive(Clone, Default)]
    struct FakeOneBotSender {
        sent: Arc<Mutex<Vec<String>>>,
    }

    impl FakeOneBotSender {
        fn sent(&self) -> Vec<String> {
            self.sent.lock().unwrap().clone()
        }
    }

    impl OneBotSender for FakeOneBotSender {
        fn send<'a>(
            &'a self,
            target: &'a RemoteDeliveryTarget,
            item: &'a RenderItem<crate::domain::OneBotRenderMessage>,
        ) -> Pin<
            Box<
                dyn Future<Output = Result<RemoteResolvedMessageRef, OneBotDeliveryError>>
                    + Send
                    + 'a,
            >,
        > {
            let this = self.clone();
            let content = item.target.content.clone();
            let remote_chat_id = target.remote_chat_id;
            Box::pin(async move {
                this.sent.lock().unwrap().push(content);
                Ok(RemoteResolvedMessageRef {
                    remote_chat_id,
                    msg_id: "r900".to_owned(),
                })
            })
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

    fn message(parts: Vec<TelegramIncomingPart>) -> TelegramIncomingMessage {
        TelegramIncomingMessage {
            chat: TelegramIncomingChat {
                chat_id: -100,
                packed_type: 2,
            },
            message_id: 42,
            topic_id: Some(88),
            sender: TelegramIncomingSender {
                user_id: 7,
                display_name: "Duo".to_owned(),
            },
            timestamp: 1710000000,
            reply_to_message_id: Some(41),
            forwarded: true,
            parts,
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

    #[test]
    fn normalizes_telegram_text_message_for_pipeline() {
        let ingress = TelegramPipelineIngress;

        let input = ingress.accept(TelegramIncomingUpdate::Message(message(vec![
            TelegramIncomingPart::Text {
                text: "hello".to_owned(),
            },
        ])));

        let TelegramPipelineInput::Message { message, meta } = input else {
            unreachable!();
        };
        assert_eq!(meta.tg_packed_type, 2);
        assert_eq!(meta.tg_topic_id, Some(88));
        assert_eq!(
            message.message.source,
            SourceMessageRef::Telegram {
                chat: TelegramChatRef { chat_id: -100 },
                msg_id: 42,
            }
        );
        assert_eq!(
            message.message.reply_to,
            Some(SourceMessageRef::Telegram {
                chat: TelegramChatRef { chat_id: -100 },
                msg_id: 41,
            })
        );
        assert_eq!(message.message.thread.unwrap().id, "88");
        assert!(message.message.flags.forwarded);
        assert_eq!(
            message.message.sender.identity,
            SenderIdentity::Telegram { user_id: 7 }
        );
        assert_eq!(message.message.sender.display_name, "Duo");
        assert_eq!(
            message.message.chat,
            SourceChat::Telegram(TelegramChatRef { chat_id: -100 })
        );
        assert_eq!(message.message.parts, vec![MessagePart::text("hello")]);
    }

    #[test]
    fn maps_telegram_media_and_location_parts() {
        let ingress = TelegramPipelineIngress;

        let input = ingress.accept(TelegramIncomingUpdate::Message(message(vec![
            TelegramIncomingPart::Photo {
                file_id: "photo-1".to_owned(),
                filename: Some("raw.jpg".to_owned()),
                mime: Some("image/jpeg".to_owned()),
                caption: Some("caption".to_owned()),
                size: Some(4096),
                dimensions: Some(Dimensions {
                    width: 100,
                    height: 80,
                }),
            },
            TelegramIncomingPart::Voice {
                file_id: "voice-1".to_owned(),
                filename: Some("voice.oga".to_owned()),
                mime: Some("audio/ogg".to_owned()),
                caption: None,
                size: Some(2048),
                duration_ms: Some(1200),
            },
            TelegramIncomingPart::Sticker {
                file_id: "sticker-1".to_owned(),
                emoji: Some("🙂".to_owned()),
                mime: Some("application/x-tgsticker".to_owned()),
            },
            TelegramIncomingPart::Location(LocationPart {
                latitude: 1.0,
                longitude: 2.0,
                title: Some("there".to_owned()),
                address: None,
            }),
        ])));

        let TelegramPipelineInput::Message { message, .. } = input else {
            unreachable!();
        };
        let MessagePart::Media(photo) = &message.message.parts[0] else {
            unreachable!();
        };
        assert_eq!(photo.kind, MediaKind::Image);
        assert_eq!(
            photo.source,
            MediaSource::PlatformFile {
                id: "photo-1".to_owned()
            }
        );
        assert_eq!(photo.caption[0].text, "caption");
        assert_eq!(photo.filename.as_deref(), Some("raw.jpg"));
        assert_eq!(photo.mime.as_deref(), Some("image/jpeg"));
        assert_eq!(photo.size, Some(4096));
        assert_eq!(
            photo.dimensions,
            Some(Dimensions {
                width: 100,
                height: 80
            })
        );
        let MessagePart::Media(voice) = &message.message.parts[1] else {
            unreachable!();
        };
        assert_eq!(voice.kind, MediaKind::Voice);
        assert_eq!(voice.filename.as_deref(), Some("voice.oga"));
        assert_eq!(voice.mime.as_deref(), Some("audio/ogg"));
        assert_eq!(voice.size, Some(2048));
        assert_eq!(voice.duration_ms, Some(1200));
        let MessagePart::Sticker(sticker) = &message.message.parts[2] else {
            unreachable!();
        };
        assert_eq!(sticker.alt.as_deref(), Some("🙂"));
        assert_eq!(sticker.mime.as_deref(), Some("application/x-tgsticker"));
        assert!(matches!(message.message.parts[3], MessagePart::Location(_)));
    }

    #[test]
    fn control_messages_enter_control_path_and_empty_messages_are_ignored() {
        let ingress = TelegramPipelineIngress;

        let control = ingress.accept(TelegramIncomingUpdate::Control(
            TelegramControlInput::Command(TelegramCommandInput {
                chat_id: -100,
                packed_type: 2,
                message_id: Some(42),
                topic_id: None,
                reply_to_message_id: None,
                command: "/link".to_owned(),
            }),
        ));
        assert_eq!(
            control,
            TelegramPipelineInput::Control(TelegramControlInput::Command(TelegramCommandInput {
                chat_id: -100,
                packed_type: 2,
                message_id: Some(42),
                topic_id: None,
                reply_to_message_id: None,
                command: "/link".to_owned()
            }))
        );

        let callback = ingress.accept(TelegramIncomingUpdate::Control(
            TelegramControlInput::Callback(TelegramCallbackInput {
                chat_id: -100,
                packed_type: 2,
                message_id: Some(43),
                topic_id: None,
                data: "tc1".to_owned(),
            }),
        ));
        assert_eq!(
            callback,
            TelegramPipelineInput::Control(TelegramControlInput::Callback(TelegramCallbackInput {
                chat_id: -100,
                packed_type: 2,
                message_id: Some(43),
                topic_id: None,
                data: "tc1".to_owned(),
            }))
        );

        let empty = ingress.accept(TelegramIncomingUpdate::Message(message(Vec::new())));
        assert_eq!(
            empty,
            TelegramPipelineInput::Ignored(TelegramPipelineIgnored::EmptyMessage {
                chat_id: -100,
                message_id: 42
            })
        );
    }

    #[tokio::test]
    async fn telegram_ingress_enters_telegram_to_remote_pipeline() {
        let (store, remote_chat_id) = linked_store().await;
        let sender = FakeOneBotSender::default();
        let pipeline = TelegramToRemotePipeline::new(store.clone(), sender.clone());
        let mut incoming = message(vec![TelegramIncomingPart::Text {
            text: "hello to remote".to_owned(),
        }]);
        incoming.reply_to_message_id = None;
        let input = TelegramPipelineIngress.accept(TelegramIncomingUpdate::Message(incoming));
        let TelegramPipelineInput::Message { message, meta } = input else {
            unreachable!();
        };

        let outcome = pipeline.process(*message, meta).await.unwrap();

        let TelegramToRemotePipelineOutcome::Delivered(delivered) = outcome else {
            unreachable!();
        };
        assert!(delivered.effects.diagnostics.is_empty());
        assert_eq!(sender.sent(), vec!["hello to remote".to_owned()]);
        let mapping = store
            .message_mapping_by_telegram(-100, 42)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(mapping.remote_chat_id, remote_chat_id);
        assert_eq!(mapping.remote_msg_id, "r900");
    }
}
