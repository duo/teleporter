use crate::domain::{
    BridgeDirection, DeliveryTarget, MessagePart, OneBotMessageType, OneBotRenderMessage,
    OneBotRenderPlan, RenderItem, RenderedMessage, ResolvedMessage, ResolvedReply,
};

#[derive(Debug, Clone, Copy, Default)]
pub struct OneBotRenderer;

impl OneBotRenderer {
    pub fn render(
        &self,
        mut resolved: ResolvedMessage,
    ) -> Result<RenderedMessage<OneBotRenderMessage>, OneBotRenderError> {
        if resolved.context.direction() != BridgeDirection::TelegramToRemote {
            return Err(OneBotRenderError::WrongDirection);
        }

        let DeliveryTarget::Remote(target) = &resolved.context.stage.target else {
            return Err(OneBotRenderError::NonRemoteTarget);
        };

        let reply_to = match &resolved.context.stage.reply_to {
            Some(ResolvedReply::Remote(reply)) => Some(reply.clone()),
            _ => None,
        };
        // MOVE the parts into the render message rather than cloning them:
        // for inline media this avoids a second resident copy of the raw bytes, so the pipeline's
        // pre-download reservation (raw + base64) covers the actual peak. Nothing reads
        // `resolved.message.parts` after render (deliver uses `plan.items` + `context.stage`).
        let message_type = OneBotMessageType::from_peer_type(target.peer_type);
        let mut message = OneBotRenderMessage::new(
            message_type,
            reply_to,
            std::mem::take(&mut resolved.message.parts),
        );
        message.content = content_preview(&message.parts);

        Ok(RenderedMessage {
            resolved,
            plan: OneBotRenderPlan {
                items: vec![RenderItem::primary(message)],
            },
        })
    }
}

#[derive(Debug, thiserror::Error, Clone, Copy, PartialEq, Eq)]
pub enum OneBotRenderError {
    #[error("OneBot renderer received a message from the wrong direction")]
    WrongDirection,

    #[error("OneBot renderer requires a remote delivery target")]
    NonRemoteTarget,
}

fn content_preview(parts: &[MessagePart]) -> String {
    let mut preview = String::new();

    for part in parts {
        match part {
            MessagePart::Text(text) => preview.push_str(&text.text),
            MessagePart::Media(media) => {
                preview.push_str(match media.kind {
                    crate::domain::MediaKind::Image => "[图片]",
                    crate::domain::MediaKind::Animation => "[动图]",
                    crate::domain::MediaKind::Video => "[视频]",
                    crate::domain::MediaKind::Voice => "[语音]",
                    crate::domain::MediaKind::Audio => "[音频]",
                    crate::domain::MediaKind::File => "[文件]",
                });
                preview.push_str(&crate::domain::TextPart::concat_plain(&media.caption));
            }
            MessagePart::Sticker(sticker) => {
                preview.push_str(sticker.alt.as_deref().unwrap_or("[表情]"));
            }
            MessagePart::Location(location) => {
                preview.push_str(location.title.as_deref().unwrap_or("[位置]"));
            }
            MessagePart::Card(card) => preview.push_str(&card.title),
            MessagePart::Contact(contact) => preview.push_str(&contact.display_name),
            MessagePart::Forward(forward) => {
                preview.push_str(forward.title.as_deref().unwrap_or("[转发消息]"));
            }
            MessagePart::Poll(poll) => {
                preview.push_str(&crate::domain::TextPart::concat_plain(&poll.question));
            }
            MessagePart::Unsupported(unsupported) => {
                preview.push_str(&crate::domain::TextPart::concat_plain(
                    &unsupported.fallback,
                ));
            }
        }
    }

    preview
}

#[cfg(test)]
mod tests {
    use super::OneBotRenderer;
    use crate::domain::{
        BridgeDirection, BridgeMessage, DeliveryTarget, DisplayContext, Endpoint, ImType,
        IngestedMessage, MediaKind, MediaPart, MediaSource, MessageFlags, MessagePart,
        OneBotMessageType, PeerType, RemoteChatId, RemoteDeliveryTarget, RemoteResolvedMessageRef,
        ResolvedReply, ResolvedStage, Sender, SenderIdentity, SourceChat, SourceMessageRef,
        TelegramChatRef, TextPart,
    };

    fn telegram_message(parts: Vec<MessagePart>) -> BridgeMessage {
        let chat = TelegramChatRef { chat_id: -100 };
        BridgeMessage {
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
        }
    }

    fn resolved(
        parts: Vec<MessagePart>,
        reply_to: Option<ResolvedReply>,
    ) -> crate::domain::ResolvedMessage {
        IngestedMessage::new(BridgeDirection::TelegramToRemote, telegram_message(parts))
            .into_resolved(ResolvedStage {
                remote_chat_id: RemoteChatId(9),
                remote_sender_id: None,
                target: DeliveryTarget::Remote(RemoteDeliveryTarget::new(
                    Endpoint::new(ImType::Qq, "10001"),
                    RemoteChatId(9),
                    PeerType::Group,
                    "42",
                )),
                reply_to,
                display: DisplayContext::default(),
            })
    }

    #[test]
    fn renders_text_to_group_message() {
        let rendered = OneBotRenderer
            .render(resolved(vec![MessagePart::text("hello")], None))
            .unwrap();

        assert_eq!(rendered.plan.items.len(), 1);
        assert_eq!(
            rendered.plan.items[0].target.message_type,
            OneBotMessageType::Group
        );
        assert_eq!(rendered.plan.items[0].target.content, "hello");
    }

    #[test]
    fn keeps_resolved_remote_reply() {
        let reply = RemoteResolvedMessageRef {
            remote_chat_id: RemoteChatId(9),
            msg_id: "old".to_owned(),
        };
        let rendered = OneBotRenderer
            .render(resolved(
                vec![MessagePart::text("reply")],
                Some(ResolvedReply::Remote(reply.clone())),
            ))
            .unwrap();

        assert_eq!(rendered.plan.items[0].target.reply_to, Some(reply));
    }

    #[test]
    fn includes_media_caption_in_content_preview() {
        let rendered = OneBotRenderer
            .render(resolved(
                vec![MessagePart::Media(MediaPart {
                    kind: MediaKind::Image,
                    source: MediaSource::Bytes {
                        bytes: b"image".to_vec(),
                    },
                    filename: None,
                    mime: None,
                    caption: vec![TextPart::plain("caption")],
                    size: None,
                    duration_ms: None,
                    dimensions: None,
                })],
                None,
            ))
            .unwrap();

        assert_eq!(rendered.plan.items[0].target.content, "[图片]caption");
    }

    // ── Wrong direction / target errors ────────────────────────────────

    #[test]
    fn rejects_wrong_direction() {
        use crate::domain::{IngestedMessage, TelegramDeliveryTarget};

        let msg = telegram_message(vec![MessagePart::text("hello")]);
        // Build a RemoteToTelegram direction message with a Telegram target
        let ingested = IngestedMessage::new(BridgeDirection::RemoteToTelegram, msg);
        let resolved_msg = ingested.into_resolved(ResolvedStage {
            remote_chat_id: RemoteChatId(9),
            remote_sender_id: None,
            target: DeliveryTarget::Telegram(TelegramDeliveryTarget {
                chat_id: -100,
                topic_id: None,
            }),
            reply_to: None,
            display: DisplayContext::default(),
        });

        let err = OneBotRenderer.render(resolved_msg).unwrap_err();
        assert_eq!(err, super::OneBotRenderError::WrongDirection);
    }

    #[test]
    fn rejects_non_remote_target() {
        use crate::domain::{IngestedMessage, TelegramDeliveryTarget};

        let msg = telegram_message(vec![MessagePart::text("hello")]);
        let ingested = IngestedMessage::new(BridgeDirection::TelegramToRemote, msg);
        let resolved_msg = ingested.into_resolved(ResolvedStage {
            remote_chat_id: RemoteChatId(9),
            remote_sender_id: None,
            target: DeliveryTarget::Telegram(TelegramDeliveryTarget {
                chat_id: -100,
                topic_id: None,
            }),
            reply_to: None,
            display: DisplayContext::default(),
        });

        let err = OneBotRenderer.render(resolved_msg).unwrap_err();
        assert_eq!(err, super::OneBotRenderError::NonRemoteTarget);
    }

    // ── Private (user) target ──────────────────────────────────────────

    #[test]
    fn renders_text_to_private_message() {
        let private_resolved = {
            let msg = telegram_message(vec![MessagePart::text("dm")]);
            IngestedMessage::new(BridgeDirection::TelegramToRemote, msg).into_resolved(
                ResolvedStage {
                    remote_chat_id: RemoteChatId(9),
                    remote_sender_id: None,
                    target: DeliveryTarget::Remote(RemoteDeliveryTarget::new(
                        Endpoint::new(ImType::Qq, "10001"),
                        RemoteChatId(9),
                        PeerType::User,
                        "42",
                    )),
                    reply_to: None,
                    display: DisplayContext::default(),
                },
            )
        };
        let rendered = OneBotRenderer.render(private_resolved).unwrap();
        assert_eq!(
            rendered.plan.items[0].target.message_type,
            OneBotMessageType::Private
        );
        assert_eq!(rendered.plan.items[0].target.content, "dm");
    }

    // ── Reply filtering ────────────────────────────────────────────────

    #[test]
    fn ignores_telegram_reply_ref() {
        use crate::domain::TelegramMessageRef;

        let tg_reply = ResolvedReply::Telegram(TelegramMessageRef {
            chat: TelegramChatRef { chat_id: -100 },
            msg_id: 99,
        });
        let rendered = OneBotRenderer
            .render(resolved(
                vec![MessagePart::text("with tg reply")],
                Some(tg_reply),
            ))
            .unwrap();

        // Telegram reply references are irrelevant to the OneBot side
        assert_eq!(rendered.plan.items[0].target.reply_to, None);
    }

    // ── Media kind previews ────────────────────────────────────────────

    fn media_part(kind: MediaKind) -> MessagePart {
        MessagePart::Media(MediaPart {
            kind,
            source: MediaSource::Bytes {
                bytes: b"data".to_vec(),
            },
            filename: None,
            mime: None,
            caption: Vec::new(),
            size: None,
            duration_ms: None,
            dimensions: None,
        })
    }

    #[test]
    fn preview_video() {
        let rendered = OneBotRenderer
            .render(resolved(vec![media_part(MediaKind::Video)], None))
            .unwrap();
        assert_eq!(rendered.plan.items[0].target.content, "[视频]");
    }

    #[test]
    fn preview_voice() {
        let rendered = OneBotRenderer
            .render(resolved(vec![media_part(MediaKind::Voice)], None))
            .unwrap();
        assert_eq!(rendered.plan.items[0].target.content, "[语音]");
    }

    #[test]
    fn preview_audio() {
        let rendered = OneBotRenderer
            .render(resolved(vec![media_part(MediaKind::Audio)], None))
            .unwrap();
        assert_eq!(rendered.plan.items[0].target.content, "[音频]");
    }

    #[test]
    fn preview_file() {
        let rendered = OneBotRenderer
            .render(resolved(vec![media_part(MediaKind::File)], None))
            .unwrap();
        assert_eq!(rendered.plan.items[0].target.content, "[文件]");
    }

    // ── Mixed parts ────────────────────────────────────────────────────

    #[test]
    fn mixed_text_and_image_preview() {
        let rendered = OneBotRenderer
            .render(resolved(
                vec![
                    MessagePart::text("look: "),
                    MessagePart::Media(MediaPart {
                        kind: MediaKind::Image,
                        source: MediaSource::Bytes {
                            bytes: b"img".to_vec(),
                        },
                        filename: None,
                        mime: None,
                        caption: vec![TextPart::plain("sunset")],
                        size: None,
                        duration_ms: None,
                        dimensions: None,
                    }),
                ],
                None,
            ))
            .unwrap();

        assert_eq!(rendered.plan.items[0].target.content, "look: [图片]sunset");
    }

    #[test]
    fn multiple_text_parts_concatenated() {
        let rendered = OneBotRenderer
            .render(resolved(
                vec![MessagePart::text("hello "), MessagePart::text("world")],
                None,
            ))
            .unwrap();

        assert_eq!(rendered.plan.items[0].target.content, "hello world");
    }

    // ── Sticker ────────────────────────────────────────────────────────

    #[test]
    fn preview_sticker_with_alt() {
        use crate::domain::StickerPart;

        let rendered = OneBotRenderer
            .render(resolved(
                vec![MessagePart::Sticker(StickerPart {
                    source: MediaSource::Bytes {
                        bytes: b"stk".to_vec(),
                    },
                    alt: Some("thumbs up".to_owned()),
                    mime: None,
                    platform_id: None,
                    size: None,
                })],
                None,
            ))
            .unwrap();

        assert_eq!(rendered.plan.items[0].target.content, "thumbs up");
    }

    #[test]
    fn preview_sticker_without_alt() {
        use crate::domain::StickerPart;

        let rendered = OneBotRenderer
            .render(resolved(
                vec![MessagePart::Sticker(StickerPart {
                    source: MediaSource::Bytes {
                        bytes: b"stk".to_vec(),
                    },
                    alt: None,
                    mime: None,
                    platform_id: None,
                    size: None,
                })],
                None,
            ))
            .unwrap();

        assert_eq!(rendered.plan.items[0].target.content, "[表情]");
    }

    // ── Location ───────────────────────────────────────────────────────

    #[test]
    fn preview_location_with_title() {
        use crate::domain::LocationPart;

        let rendered = OneBotRenderer
            .render(resolved(
                vec![MessagePart::Location(LocationPart {
                    latitude: 39.9,
                    longitude: 116.4,
                    title: Some("Beijing".to_owned()),
                    address: None,
                })],
                None,
            ))
            .unwrap();

        assert_eq!(rendered.plan.items[0].target.content, "Beijing");
    }

    #[test]
    fn preview_location_without_title() {
        use crate::domain::LocationPart;

        let rendered = OneBotRenderer
            .render(resolved(
                vec![MessagePart::Location(LocationPart {
                    latitude: 39.9,
                    longitude: 116.4,
                    title: None,
                    address: None,
                })],
                None,
            ))
            .unwrap();

        assert_eq!(rendered.plan.items[0].target.content, "[位置]");
    }

    // ── Card ───────────────────────────────────────────────────────────

    #[test]
    fn preview_card() {
        use crate::domain::CardPart;

        let rendered = OneBotRenderer
            .render(resolved(
                vec![MessagePart::Card(CardPart {
                    url: Some("https://example.com".to_owned()),
                    title: "Example".to_owned(),
                    description: None,
                    source: None,
                    image: None,
                })],
                None,
            ))
            .unwrap();

        assert_eq!(rendered.plan.items[0].target.content, "Example");
    }

    // ── Contact ────────────────────────────────────────────────────────

    #[test]
    fn preview_contact() {
        use crate::domain::ContactPart;

        let rendered = OneBotRenderer
            .render(resolved(
                vec![MessagePart::Contact(ContactPart {
                    display_name: "Alice".to_owned(),
                    phones: vec!["+1234567890".to_owned()],
                })],
                None,
            ))
            .unwrap();

        assert_eq!(rendered.plan.items[0].target.content, "Alice");
    }

    // ── Forward ────────────────────────────────────────────────────────

    #[test]
    fn preview_forward_with_title() {
        use crate::domain::ForwardPart;

        let rendered = OneBotRenderer
            .render(resolved(
                vec![MessagePart::Forward(ForwardPart {
                    source_id: None,
                    title: Some("Chat History".to_owned()),
                    items: Vec::new(),
                })],
                None,
            ))
            .unwrap();

        assert_eq!(rendered.plan.items[0].target.content, "Chat History");
    }

    #[test]
    fn preview_forward_without_title() {
        use crate::domain::ForwardPart;

        let rendered = OneBotRenderer
            .render(resolved(
                vec![MessagePart::Forward(ForwardPart {
                    source_id: None,
                    title: None,
                    items: Vec::new(),
                })],
                None,
            ))
            .unwrap();

        assert_eq!(rendered.plan.items[0].target.content, "[转发消息]");
    }

    // ── Poll ───────────────────────────────────────────────────────────

    #[test]
    fn preview_poll() {
        use crate::domain::PollPart;

        let rendered = OneBotRenderer
            .render(resolved(
                vec![MessagePart::Poll(PollPart {
                    question: vec![TextPart::plain("Favorite color?")],
                    options: vec![vec![TextPart::plain("Red")], vec![TextPart::plain("Blue")]],
                    multiple_choice: false,
                })],
                None,
            ))
            .unwrap();

        assert_eq!(rendered.plan.items[0].target.content, "Favorite color?");
    }

    // ── Unsupported ────────────────────────────────────────────────────

    #[test]
    fn preview_unsupported_with_fallback() {
        use crate::domain::UnsupportedPart;

        let rendered = OneBotRenderer
            .render(resolved(
                vec![MessagePart::Unsupported(UnsupportedPart {
                    label: "dice".to_owned(),
                    fallback: vec![TextPart::plain("[dice roll]")],
                })],
                None,
            ))
            .unwrap();

        assert_eq!(rendered.plan.items[0].target.content, "[dice roll]");
    }

    // ── Parts are moved, not cloned ────────────────────────────────────

    #[test]
    fn render_moves_parts_from_resolved() {
        let msg = resolved(vec![MessagePart::text("moved")], None);
        let original_parts_len = msg.message.parts.len();
        assert_eq!(original_parts_len, 1);

        let rendered = OneBotRenderer.render(msg).unwrap();
        // After render, parts should be in the render message
        assert_eq!(rendered.plan.items[0].target.parts.len(), 1);
        // The resolved message's parts were mem::take'd (emptied)
        assert!(rendered.resolved.message.parts.is_empty());
    }

    // ── Media without caption shows only tag ───────────────────────────

    #[test]
    fn image_without_caption_shows_tag_only() {
        let rendered = OneBotRenderer
            .render(resolved(vec![media_part(MediaKind::Image)], None))
            .unwrap();
        assert_eq!(rendered.plan.items[0].target.content, "[图片]");
    }

    // ── Empty message ──────────────────────────────────────────────────

    #[test]
    fn empty_parts_yields_empty_content() {
        let rendered = OneBotRenderer.render(resolved(Vec::new(), None)).unwrap();
        assert_eq!(rendered.plan.items[0].target.content, "");
        assert!(rendered.plan.items[0].target.parts.is_empty());
    }
}
