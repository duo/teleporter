use base64::Engine;
use base64::prelude::BASE64_STANDARD;

use super::emoji;

use crate::adapters::onebot::protocol::{
    AccountOnlineObservation, ContactSegment, ForwardSegment, FriendRecallEvent, GroupRecallEvent,
    ImageSegment, JsonSegment, MFaceSegment, Message, MessageEvent, MessageSegment, MessageSender,
    MusicSegment, NoticeEvent, OneBotEvent, OnlineWire, PokeSegment, ShareSegment, UnknownEvent,
    XmlSegment, heartbeat_observed_at, recognize_heartbeat_online,
};
use crate::domain::{
    BridgeDirection, BridgeEvent, BridgeMessage, CardPart, ContactPart, Endpoint, ForwardPart,
    ImType, IngestedEvent, IngestedMessage, LocationPart, MediaKind, MediaPart, MediaSource,
    MentionTarget, MessageFlags, MessagePart, PeerType, PipelineDiagnosticKind, RemoteChatKey,
    RemotePeerKey, Sender, SenderIdentity, SourceChat, SourceMessageRef, StickerPart, TextPart,
    TextSemantic, UnsupportedPart,
};
use serde_json::Value;

#[derive(Debug, Clone)]
pub struct OneBotNormalizer {
    endpoint: Endpoint,
    /// Once-per-connection latch for the self_id tripwire (clones share it; the normalizer is
    /// built per connection). See [`Self::check_event_self_id`].
    self_id_mismatch_warned: std::sync::Arc<std::sync::atomic::AtomicBool>,
    /// Endpoint budget group whose inbound resident-byte semaphore is charged for inline
    /// `base64://` media (see [`Self::admit_inline_media`]). The WHOLE group rides along with the
    /// permits so an in-flight item keeps every member upgradeable across a reconnect — a permit
    /// that kept only the inbound semaphore alive would let the registry mint a fresh pool next
    /// to live permits, multiplying the cap. `None` (tests, bare constructions) admits everything.
    inbound_media_budget: Option<super::endpoint::EndpointBudgets>,
}

impl OneBotNormalizer {
    pub fn new(endpoint: Endpoint) -> Self {
        Self {
            endpoint,
            self_id_mismatch_warned: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
            inbound_media_budget: None,
        }
    }

    /// Charge inline `base64://` media against this endpoint's budget group; over-budget media
    /// degrade to placeholders instead of occupying queue residency (production wires the
    /// registry-owned per-endpoint budgets here; see `EndpointBudgets::inbound_bytes`).
    pub fn with_inbound_media_budget(mut self, budgets: super::endpoint::EndpointBudgets) -> Self {
        self.inbound_media_budget = Some(budgets);
        self
    }

    /// Tripwire: every event on this connection is attributed to the handshake's `X-Self-ID`
    /// endpoint, and the self-echo dedup compares senders against that same value — a payload
    /// `self_id` that disagrees means a misconfigured OneBot client is speaking as another
    /// endpoint, which silently misroutes messages and reopens the self-echo duplication race.
    /// This cannot stop a malicious client (it controls both values); it is a cheap
    /// misconfiguration alarm, raised once per connection so a chatty client cannot spam WARN.
    ///
    /// Returns `true` when the payload `self_id` is acceptable (empty or matching the handshake
    /// identity) and `false` on a mismatch. Message ingest ignores the return (messages stay
    /// attributed to the endpoint after warning), but heartbeat account-status uses it to SKIP the
    /// observation — reporting another account's online state against this endpoint is worse than
    /// dropping it.
    fn check_event_self_id(&self, event_self_id: &str) -> bool {
        let event_self_id = event_self_id.trim();
        if event_self_id.is_empty() || event_self_id == self.endpoint.login_user_id {
            return true;
        }
        if self
            .self_id_mismatch_warned
            .swap(true, std::sync::atomic::Ordering::Relaxed)
        {
            return false;
        }
        log::warn!(
            "OneBot event self_id {event_self_id} does not match the handshake X-Self-ID {} — \
             messages on this connection stay attributed to endpoint {} and a mismatched \
             heartbeat's account status is dropped; check the OneBot client configuration \
             (misattribution corrupts routing and self-echo dedup)",
            self.endpoint.login_user_id,
            self.endpoint.login_user_id,
        );
        false
    }

    /// Test-only view of the once-per-connection self_id tripwire latch, so tests can prove a
    /// mismatched heartbeat armed it even when it carried no observable online state.
    #[cfg(test)]
    fn self_id_mismatch_warned(&self) -> bool {
        self.self_id_mismatch_warned
            .load(std::sync::atomic::Ordering::Relaxed)
    }

    pub fn normalize_event(
        &self,
        event: OneBotEvent,
    ) -> Result<NormalizedOneBotInput, OneBotNormalizeError> {
        match event {
            // `message` = a normal inbound message; `message_sent` = the account's OWN outgoing
            // message echoed back (incl. ones WE relayed via telegram->remote). Both normalize the
            // same way, but tagging the kind here makes a self-echo traceable end-to-end in the log
            // stream — the `message_id` ties to the relay's send-receipt and the dedup decision.
            OneBotEvent::Message(message) => {
                log_message_ingest("message", &message);
                self.check_event_self_id(&message.self_id);
                self.normalize_message(message)
            }
            OneBotEvent::MessageSent(message) => {
                log_message_ingest("message_sent", &message);
                self.check_event_self_id(&message.self_id);
                self.normalize_message(message)
            }
            OneBotEvent::Notice(NoticeEvent::FriendRecall(recall)) => {
                self.check_event_self_id(&recall.self_id);
                Ok(NormalizedOneBotInput::Event(
                    self.normalize_friend_recall(recall),
                ))
            }
            OneBotEvent::Notice(NoticeEvent::GroupRecall(recall)) => {
                self.check_event_self_id(&recall.self_id);
                Ok(NormalizedOneBotInput::Event(
                    self.normalize_group_recall(recall),
                ))
            }
            OneBotEvent::Notice(NoticeEvent::Unknown(unknown)) => Ok(
                NormalizedOneBotInput::Ignored(OneBotNormalizeIgnored::UnsupportedNotice {
                    notice_type: unknown.notice_type,
                }),
            ),
            OneBotEvent::Meta(unknown) => Ok(self.normalize_meta(unknown)),
            OneBotEvent::Request(unknown) | OneBotEvent::Unknown(unknown) => Ok(
                NormalizedOneBotInput::Ignored(OneBotNormalizeIgnored::UnsupportedEvent {
                    post_type: unknown.post_type,
                }),
            ),
        }
    }

    /// Meta events are otherwise ignored, but an OneBot heartbeat carries `status.online` — the
    /// account's connectivity to the platform, which the WS transport connect/disconnect cannot see.
    /// Only a KNOWN boolean is an observation worth surfacing; `null`/absent/invalid (see
    /// [`OnlineWire`]) deliberately leave the caller's last-known state untouched (so a
    /// `true -> null -> false` sequence keeps the real offline transition). The value is read from
    /// the already-parsed event — no second parse of the frame.
    fn normalize_meta(&self, unknown: UnknownEvent) -> NormalizedOneBotInput {
        // Not a heartbeat -> ignored like any other meta event.
        let Some(wire) = recognize_heartbeat_online(&unknown.raw) else {
            return ignored_meta(unknown);
        };
        // R6: validate the heartbeat's `self_id` against the handshake identity for EVERY heartbeat,
        // BEFORE inspecting the online state — so a misconfigured client reporting as another
        // endpoint is caught (and its status dropped) even when it carries null/absent/invalid
        // online. Firing only for known-boolean heartbeats would leave the tripwire silent for the
        // rest.
        if !self.heartbeat_attributed(&unknown.raw) {
            return ignored_meta(unknown);
        }
        match wire {
            OnlineWire::Known(online) => {
                // Carry the heartbeat's wire `time` (when present) so the operator notification can be
                // timestamped; a missing/malformed `time` yields `None` and the stamp is simply omitted.
                let observed_at = heartbeat_observed_at(&unknown.raw);
                NormalizedOneBotInput::AccountOnline(AccountOnlineObservation {
                    online,
                    observed_at,
                })
            }
            // null (Unqueryable) / Absent / Invalid carry no observation; leave last-known untouched.
            OnlineWire::Unqueryable | OnlineWire::Absent | OnlineWire::Invalid => {
                ignored_meta(unknown)
            }
        }
    }

    /// Whether a heartbeat's account status may be attributed to THIS endpoint. An **absent**
    /// `self_id` is attributed to the connection's handshake identity (heartbeats may omit it); a
    /// numeric/string `self_id` is compared (a mismatch fires the once-per-connection tripwire and is
    /// rejected); a **malformed-present** `self_id` (null/bool/array/object) is rejected rather than
    /// silently treated as absent.
    fn heartbeat_attributed(&self, raw: &Value) -> bool {
        match raw.get("self_id") {
            None => true,
            // A present-but-blank string is malformed, not "absent" — reject it rather than let
            // `check_event_self_id`'s empty-string tolerance (a message-ingest allowance) attribute
            // an unidentified account's status to this endpoint.
            Some(Value::String(self_id)) if self_id.trim().is_empty() => false,
            Some(Value::String(self_id)) => self.check_event_self_id(self_id),
            Some(Value::Number(self_id)) => self.check_event_self_id(&self_id.to_string()),
            Some(_) => false,
        }
    }

    fn normalize_message(
        &self,
        message: MessageEvent,
    ) -> Result<NormalizedOneBotInput, OneBotNormalizeError> {
        let mut bridge_message = self.normalize_message_event(message)?;
        let admission = self.admit_inline_media(&mut bridge_message.parts);
        let mut ingested = IngestedMessage::new(BridgeDirection::RemoteToTelegram, bridge_message);
        admission.apply(&mut ingested.context.common);
        Ok(NormalizedOneBotInput::Message(ingested))
    }

    /// Byte-weighted admission for inline media, run BEFORE the message enters any queue. Decoded
    /// `base64://` bytes are the one inbound payload bounded by nothing but item counts (a
    /// 1024-deep event channel and 256-deep lane mailboxes price to tens of GiB of decoded bytes
    /// behind a slow Telegram upload); each inline source is charged against the per-endpoint
    /// inbound budget and the permit rides the item's `ResidentGuard` until its lane job
    /// completes. Over-budget media degrade to the SAME placeholder parts the enricher uses for
    /// over-cap downloads — the message still flows, only the bytes are refused. Non-blocking by
    /// design: the WS read loop must never park on a semaphore. The transient decode itself stays
    /// unbudgeted (serial per connection, bounded by `ws_max_message_bytes`); this bounds
    /// RESIDENCY, which is where the amplification lives. `pub(super)`: the enricher runs the
    /// SAME sweep on lazily-expanded forward items (the one path that materializes inline bytes
    /// after ingest admission).
    pub(super) fn admit_inline_media(&self, parts: &mut [MessagePart]) -> InlineMediaAdmission {
        let mut admission = InlineMediaAdmission {
            group_keepalive: self.inbound_media_budget.clone(),
            ..InlineMediaAdmission::default()
        };
        self.admit_parts(parts, &mut admission);
        admission
    }

    fn admit_parts(&self, parts: &mut [MessagePart], admission: &mut InlineMediaAdmission) {
        for part in parts.iter_mut() {
            match part {
                MessagePart::Media(media) => match &media.source {
                    // Empty Bytes = the invalid-inline marker from `resolve_media_source` (also
                    // catches a base64:// that decodes to nothing).
                    MediaSource::Bytes { bytes } if bytes.is_empty() => {
                        admission.degraded.push(
                            "media skipped: inline base64 payload was empty or failed to decode"
                                .into(),
                        );
                        *part = super::enrich::media_download_failure_part(media.kind);
                    }
                    MediaSource::Bytes { bytes }
                        if !self.admit_bytes(bytes.len(), "media", admission) =>
                    {
                        *part = super::enrich::media_download_failure_part(media.kind);
                    }
                    _ => {}
                },
                MessagePart::Sticker(sticker) => match &sticker.source {
                    MediaSource::Bytes { bytes } if bytes.is_empty() => {
                        admission.degraded.push(
                            "sticker skipped: inline base64 payload was empty or failed to decode"
                                .into(),
                        );
                        *part = super::enrich::download_failure_part("[表情下载失败]");
                    }
                    MediaSource::Bytes { bytes }
                        if !self.admit_bytes(bytes.len(), "sticker", admission) =>
                    {
                        *part = super::enrich::download_failure_part("[表情下载失败]");
                    }
                    _ => {}
                },
                // Id-less merged forwards normalize their nested messages inline — those can
                // carry inline media of their own, so the sweep must recurse.
                MessagePart::Forward(forward) => {
                    for item in &mut forward.items {
                        self.admit_parts(&mut item.parts, admission);
                    }
                }
                _ => {}
            }
        }
    }

    fn admit_bytes(&self, len: usize, label: &str, admission: &mut InlineMediaAdmission) -> bool {
        let Some(budgets) = &self.inbound_media_budget else {
            return true;
        };
        let admitted = u32::try_from(len).ok().and_then(|weight| {
            budgets
                .inbound_bytes()
                .clone()
                .try_acquire_many_owned(weight)
                .ok()
        });
        match admitted {
            Some(permit) => {
                admission.permits.push(permit);
                true
            }
            None => {
                admission.degraded.push(format!(
                    "{label} skipped: inline size {len} exceeds the endpoint inbound residency budget"
                ));
                false
            }
        }
    }

    pub fn normalize_message_event(
        &self,
        message: MessageEvent,
    ) -> Result<BridgeMessage, OneBotNormalizeError> {
        let peer_type = message_peer_type(&message)?;
        let remote_id = message
            .remote_chat_id_hint()
            .ok_or(OneBotNormalizeError::MissingRemoteChatId)?
            .to_owned();
        let chat_key = RemoteChatKey::new(self.endpoint.clone(), peer_type, remote_id);
        // Standard OneBot v11 group message events carry no group name (only `group_id`), so the
        // bridge resolves names via `get_group_info`/`get_group_list`. Some non-standard bridges
        // (notably WeChat) attach extra event fields that may include the group name; those land in
        // `MessageEvent::extra`. Surface their keys here so a missing-name case can be diagnosed and,
        // if a name field exists, read at ingest instead of via a separate API call.
        if chat_key.peer_type == PeerType::Group && !message.extra.is_empty() {
            log::debug!(
                "OneBot group message {} in {} carries non-standard event fields {:?}",
                message.message_id,
                chat_key.remote_id,
                message.extra.keys().collect::<Vec<_>>(),
            );
        }
        let source = SourceMessageRef::Remote {
            chat: chat_key.clone(),
            msg_id: message.message_id.clone(),
        };
        let sender = self.sender_from_message(&message);
        let mut reply_to = None;
        let mut parts = Vec::new();

        for segment in message.message {
            match segment {
                MessageSegment::Reply(reply) if reply_to.is_none() => {
                    reply_to = Some(SourceMessageRef::Remote {
                        chat: chat_key.clone(),
                        msg_id: reply.id,
                    });
                }
                MessageSegment::Reply(reply) => {
                    parts.push(unsupported_part("reply", format!("[reply:{}]", reply.id)))
                }
                // An id-less merged forward has no get_forward_msg to expand it later: its INLINE
                // nodes (`content`) are the only source of the forwarded messages, so they are
                // normalized into items right here (needs `self`/chat context the shared
                // segment-to-part fn does not have). Id-bearing forwards keep the lazy path.
                MessageSegment::Forward(forward) if forward.id.is_none() => {
                    parts.push(self.id_less_forward_part(&chat_key, message.time, forward));
                }
                other => parts.push(message_part_from_segment(self.endpoint.im_type, other)),
            }
        }

        let bridge = BridgeMessage {
            source,
            chat: SourceChat::Remote(chat_key),
            sender,
            timestamp: message.time,
            reply_to,
            thread: None,
            parts,
            flags: MessageFlags::default(),
        };

        Ok(bridge)
    }

    fn normalize_friend_recall(&self, recall: FriendRecallEvent) -> IngestedEvent {
        let chat_key = RemoteChatKey::new(
            self.endpoint.clone(),
            PeerType::User,
            recall.user_id.clone(),
        );
        let target = SourceMessageRef::Remote {
            chat: chat_key,
            msg_id: recall.message_id,
        };
        let actor = Some(Sender::remote(
            RemotePeerKey::new(
                self.endpoint.im_type,
                PeerType::User,
                recall.user_id.clone(),
            ),
            recall.user_id,
        ));

        IngestedEvent::new(
            BridgeDirection::RemoteToTelegram,
            BridgeEvent::MessageRecalled { target, actor },
        )
    }

    fn normalize_group_recall(&self, recall: GroupRecallEvent) -> IngestedEvent {
        let chat_key = RemoteChatKey::new(
            self.endpoint.clone(),
            PeerType::Group,
            recall.group_id.clone(),
        );
        let target = SourceMessageRef::Remote {
            chat: chat_key,
            msg_id: recall.message_id,
        };
        let actor = Some(Sender::remote(
            RemotePeerKey::new(
                self.endpoint.im_type,
                PeerType::User,
                recall.operator_id.clone(),
            ),
            recall.operator_id,
        ));

        IngestedEvent::new(
            BridgeDirection::RemoteToTelegram,
            BridgeEvent::MessageRecalled { target, actor },
        )
    }

    fn sender_from_message(&self, message: &MessageEvent) -> Sender {
        Sender::remote(
            RemotePeerKey::new(
                self.endpoint.im_type,
                PeerType::User,
                message.user_id.clone(),
            ),
            message.sender_display_name(),
        )
    }

    /// ForwardPart for an id-less merged forward: parse whatever inline nodes are usable into
    /// items and drop the rest. A forward that ends up with NO items is flagged by the enricher
    /// (`MissingSourceId`), so the drop is never silent.
    fn id_less_forward_part(
        &self,
        chat_key: &RemoteChatKey,
        parent_time: i64,
        forward: ForwardSegment,
    ) -> MessagePart {
        let items = forward
            .content
            .as_deref()
            .map(|nodes| {
                nodes
                    .iter()
                    .enumerate()
                    .filter_map(|(index, node)| {
                        self.forward_item_from_inline_node(chat_key, parent_time, index, node)
                    })
                    .collect()
            })
            .unwrap_or_default();
        MessagePart::Forward(ForwardPart {
            source_id: None,
            title: Some("合并消息".to_owned()),
            items,
        })
    }

    /// One inline forward node -> a forward item. NapCat embeds either of two shapes: a `node`
    /// SEGMENT envelope (`{type:"node", data:{user_id, nickname, content}}`) or a
    /// message-event-like object (`{sender, message, time}`). Anything else — or a node with no
    /// message content — is unusable and skipped.
    fn forward_item_from_inline_node(
        &self,
        chat_key: &RemoteChatKey,
        parent_time: i64,
        index: usize,
        node: &Value,
    ) -> Option<BridgeMessage> {
        // Shape 1: a `node` segment envelope (its decode is envelope-tolerant, so a non-node
        // shape falls through to shape 2 instead of erroring).
        if let Ok(MessageSegment::Node(node)) =
            serde_json::from_value::<MessageSegment>(node.clone())
        {
            let segments = node.content?;
            let msg_id = node.id.unwrap_or_else(|| format!("inline-{index}"));
            return Some(self.inline_forward_item(
                chat_key,
                msg_id,
                node.user_id,
                node.nickname,
                segments,
                parent_time,
            ));
        }

        // Shape 2: a message-event-like object. Only `message` is required — without segments
        // there is nothing to render.
        #[derive(serde::Deserialize)]
        struct InlineEventNode {
            #[serde(default)]
            sender: Option<MessageSender>,
            message: Message,
            #[serde(default)]
            time: Option<i64>,
        }
        let event = serde_json::from_value::<InlineEventNode>(node.clone()).ok()?;
        let (user_id, display_name) = match event.sender {
            Some(sender) => (Some(sender.user_id.clone()), Some(sender.display_name())),
            None => (None, None),
        };
        Some(self.inline_forward_item(
            chat_key,
            format!("inline-{index}"),
            user_id,
            display_name,
            event.message,
            event.time.unwrap_or(parent_time),
        ))
    }

    fn inline_forward_item(
        &self,
        chat_key: &RemoteChatKey,
        msg_id: String,
        user_id: Option<String>,
        display_name: Option<String>,
        segments: Vec<MessageSegment>,
        timestamp: i64,
    ) -> BridgeMessage {
        let display_name = display_name.filter(|name| !name.is_empty());
        let sender = match user_id.filter(|id| !id.is_empty()) {
            Some(user_id) => {
                let display = display_name.unwrap_or_else(|| user_id.clone());
                Sender::remote(
                    RemotePeerKey::new(self.endpoint.im_type, PeerType::User, user_id),
                    display,
                )
            }
            // No usable id: a System sender renders as just the name, with no remote-id suffix.
            None => Sender {
                identity: SenderIdentity::System,
                display_name: display_name.unwrap_or_else(|| "未知发送者".to_owned()),
            },
        };
        let parts = segments
            .into_iter()
            .map(|segment| message_part_from_segment(self.endpoint.im_type, segment))
            .collect();
        BridgeMessage {
            source: SourceMessageRef::Remote {
                chat: chat_key.clone(),
                msg_id,
            },
            chat: SourceChat::Remote(chat_key.clone()),
            sender,
            timestamp,
            reply_to: None,
            thread: None,
            parts,
            flags: MessageFlags::default(),
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum NormalizedOneBotInput {
    Message(IngestedMessage),
    Event(IngestedEvent),
    /// A heartbeat reported a KNOWN account online state (`status.online: true|false`), with the wire
    /// `time` it was observed at. Carried as a local signal the connection actor consumes
    /// synchronously (compare against its per-session last-known state, log/notify on a transition) —
    /// it never enters the bridge pipeline.
    AccountOnline(AccountOnlineObservation),
    Ignored(OneBotNormalizeIgnored),
}

/// Ignore a meta event, preserving its `post_type` for the log stream — the shared
/// not-a-heartbeat / no-observation outcome of [`OneBotNormalizer::normalize_meta`].
fn ignored_meta(unknown: UnknownEvent) -> NormalizedOneBotInput {
    NormalizedOneBotInput::Ignored(OneBotNormalizeIgnored::UnsupportedEvent {
        post_type: unknown.post_type,
    })
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OneBotNormalizeIgnored {
    UnsupportedEvent { post_type: Option<String> },
    UnsupportedNotice { notice_type: Option<String> },
}

#[derive(Debug, thiserror::Error, Clone, PartialEq, Eq)]
pub enum OneBotNormalizeError {
    #[error("unsupported OneBot message_type: {0}")]
    UnsupportedMessageType(String),

    #[error("OneBot message has no remote chat id")]
    MissingRemoteChatId,
}

/// Tag an inbound OneBot message in the log stream by ingest kind (`message` vs the self-echo
/// `message_sent`), keyed by `message_id` so it can be tied to the relay's send-receipt and the
/// downstream dedup decision. No message CONTENT is logged.
fn log_message_ingest(kind: &str, message: &MessageEvent) {
    log::debug!(
        "onebot ingest: kind={} message_type={} self_id={} user_id={} message_id={}",
        kind,
        message.message_type,
        message.self_id,
        message.user_id,
        message.message_id,
    );
}

fn message_peer_type(message: &MessageEvent) -> Result<PeerType, OneBotNormalizeError> {
    match message.message_type.as_str() {
        "private" => Ok(PeerType::User),
        "group" => Ok(PeerType::Group),
        other => Err(OneBotNormalizeError::UnsupportedMessageType(
            other.to_owned(),
        )),
    }
}

fn message_part_from_segment(im_type: ImType, segment: MessageSegment) -> MessagePart {
    match segment {
        MessageSegment::Text(text) => {
            MessagePart::Text(TextPart::plain(text_part_text(im_type, text.text)))
        }
        MessageSegment::Face(face) => MessagePart::Text(TextPart {
            text: face_text(im_type, &face.id),
            marks: Vec::new(),
            semantic: Some(TextSemantic::Emoji {
                shortcode: face.id.clone(),
                platform_id: Some(face.id),
            }),
        }),
        MessageSegment::MFace(face) => mface_part(face),
        MessageSegment::Image(image) => image_part(image),
        MessageSegment::Record(record) => {
            let cache_ref = segment_file_id(&record.extra).unwrap_or_else(|| record.file.clone());
            let size = segment_file_size(&record.extra);
            media_part_from_segment_source(
                MediaKind::Voice,
                &cache_ref,
                record.url.as_deref(),
                record.name,
                size,
            )
        }
        MessageSegment::Video(video) => {
            let cache_ref = segment_file_id(&video.extra).unwrap_or_else(|| video.file.clone());
            let size = segment_file_size(&video.extra);
            media_part_from_segment_source(
                MediaKind::Video,
                &cache_ref,
                video.url.as_deref(),
                video.name,
                size,
            )
        }
        MessageSegment::File(file) => {
            // NapCat puts the display name in `file` and the canonical id in `extra.file_id`;
            // fetch by file_id but keep `file` as the document filename (segment `name` is often
            // absent for files).
            let cache_ref = segment_file_id(&file.extra).unwrap_or_else(|| file.file.clone());
            let size = segment_file_size(&file.extra);
            let filename = file.name.or_else(|| Some(file.file.clone()));
            media_part_from_segment_source(
                MediaKind::File,
                &cache_ref,
                file.url.as_deref(),
                filename,
                size,
            )
        }
        MessageSegment::At(at) if at.user_id == "all" => {
            // `@all` (at-everyone) is not a resolvable member — emit plain text with no Mention
            // semantic so the enricher does not fire a doomed get_group_member_info lookup for a
            // non-existent member id (which only produced an EnrichmentFailed diagnostic and an
            // extra OneBot RPC per @everyone message).
            MessagePart::Text(TextPart {
                text: "@全体成员".to_owned(),
                marks: Vec::new(),
                semantic: None,
            })
        }
        MessageSegment::At(at) => MessagePart::Text(TextPart {
            text: format!("@{}", at.user_id),
            marks: Vec::new(),
            semantic: Some(TextSemantic::Mention {
                target: MentionTarget {
                    peer_type: PeerType::User,
                    remote_id: at.user_id,
                    display_name: None,
                },
            }),
        }),
        MessageSegment::Rps(_) => unsupported_part("rps", "[猜拳]"),
        MessageSegment::Dice(_) => unsupported_part("dice", "[掷骰子]"),
        MessageSegment::Shake(_) => unsupported_part("shake", "[窗口抖动]"),
        MessageSegment::Poke(poke) => poke_part(poke),
        MessageSegment::Anonymous(_) => unsupported_part("anonymous", "[匿名]"),
        MessageSegment::Json(json) => json_part(json),
        MessageSegment::Share(share) => share_part(share),
        MessageSegment::Contact(contact) => contact_part(contact),
        MessageSegment::Location(location) => MessagePart::Location(LocationPart {
            latitude: location.lat,
            longitude: location.lon,
            title: location.title,
            address: location.content,
        }),
        MessageSegment::Music(music) => music_part(music),
        MessageSegment::Forward(forward) => MessagePart::Forward(ForwardPart {
            // `source_id` drives get_forward_msg expansion; the internal forward id stays here and
            // is never surfaced to users (the title below is the only visible label).
            source_id: forward.id.clone(),
            title: Some("合并消息".to_owned()),
            items: Vec::new(),
        }),
        MessageSegment::Node(_) => unsupported_part("node", "[合并转发节点]"),
        MessageSegment::Xml(xml) => xml_part(xml),
        MessageSegment::Unknown(unknown) => unsupported_part(
            unknown.segment_type.clone(),
            format!("[unsupported onebot segment:{}]", unknown.segment_type),
        ),
        MessageSegment::Reply(reply) => unsupported_part("reply", format!("[reply:{}]", reply.id)),
    }
}

fn text_part_text(im_type: ImType, text: String) -> String {
    if im_type == ImType::WeChat {
        emoji::replace_wechat_emoji(&text)
    } else {
        text
    }
}

fn face_text(im_type: ImType, id: &str) -> String {
    if im_type == ImType::Qq {
        return emoji::qq_face_text(id);
    }
    // Non-QQ `face` segment fallback — a readable `/[FaceN]` placeholder.
    format!("/[Face{id}]")
}

fn image_part(image: ImageSegment) -> MessagePart {
    // Prefer the canonical `file_id` over the bare `file` for the get_image fallback (only used
    // when the segment carries no http url; url-bearing images still download over HTTP).
    let cache_ref = segment_file_id(&image.extra).unwrap_or_else(|| image.file.clone());
    let size = segment_file_size(&image.extra);
    // QQ delivers some stickers as `image` segments: an `emoji_id` (a marketplace/animated sticker)
    // or a `summary` of "[动画表情]" marks them. Route those to a Sticker part so they render as a
    // Telegram sticker rather than a plain photo.
    if image.emoji_id.is_some() || image.summary.as_deref() == Some("[动画表情]") {
        return MessagePart::Sticker(StickerPart {
            source: resolve_media_source(&cache_ref, image.url.as_deref()),
            alt: image.summary,
            mime: None,
            platform_id: image.emoji_id,
            size,
        });
    }
    media_part_from_segment_source(
        MediaKind::Image,
        &cache_ref,
        image.url.as_deref(),
        image.name,
        size,
    )
}

fn mface_part(face: MFaceSegment) -> MessagePart {
    let source = match face.url.as_deref() {
        Some(url) => resolve_media_source(url, None),
        None => return unsupported_part("sticker", "[表情无法同步]"),
    };

    MessagePart::Sticker(StickerPart {
        source,
        alt: face.summary,
        mime: None,
        platform_id: Some(face.emoji_id),
        size: segment_file_size(&face.extra),
    })
}

fn poke_part(poke: PokeSegment) -> MessagePart {
    let text = poke
        .name
        .filter(|name| !name.is_empty())
        .unwrap_or_else(|| format!("{}:{}", poke.poke_type, poke.id));
    unsupported_part("poke", format!("[戳一戳:{text}]"))
}

fn json_part(json: JsonSegment) -> MessagePart {
    let (value, raw) = match json.data {
        Value::String(raw) => {
            let Ok(value) = serde_json::from_str::<Value>(&raw) else {
                return unsupported_part("json", raw);
            };
            (value, raw)
        }
        value @ Value::Object(_) => {
            let raw = value.to_string();
            (value, raw)
        }
        _ => return unsupported_part("json", "[json]"),
    };

    if value.get("view").and_then(Value::as_str) == Some("LocationShare")
        && let Some(location) = json_location_part(&value)
    {
        return location;
    }

    if let Some(card) = json_card_part(&value) {
        return card;
    }

    MessagePart::Unsupported(UnsupportedPart {
        label: "json".to_owned(),
        fallback: vec![TextPart::plain(raw)],
    })
}

fn json_location_part(value: &Value) -> Option<MessagePart> {
    let meta = first_meta_object(value)?;
    Some(MessagePart::Location(LocationPart {
        latitude: json_f64_field(meta, "lat")?,
        longitude: json_f64_field(meta, "lng")?,
        title: json_string_field(meta, "name").map(ToOwned::to_owned),
        address: json_string_field(meta, "address").map(ToOwned::to_owned),
    }))
}

fn json_card_part(value: &Value) -> Option<MessagePart> {
    let meta = first_meta_object(value)?;
    let title = value.get("prompt")?.as_str()?.to_owned();
    let (url, source) = match (
        json_string_field(meta, "qqdocurl"),
        json_string_field(meta, "jumpUrl"),
    ) {
        (Some(url), _) => (url.to_owned(), json_string_field(meta, "title")),
        (None, Some(url)) => (url.to_owned(), json_string_field(meta, "tag")),
        (None, None) => return None,
    };
    // Keep `description` as the bare desc and carry the "via" source separately — the renderer
    // composes the `via <source>` line (with `source` as the link text). Baking "via {source}"
    // into the description here caused a doubled "via" once the renderer added its own.
    Some(MessagePart::Card(CardPart {
        url: Some(url),
        title,
        description: json_string_field(meta, "desc").map(ToOwned::to_owned),
        source: source.map(ToOwned::to_owned),
        image: json_string_field(meta, "preview")
            .or_else(|| json_string_field(meta, "picUrl"))
            .or_else(|| json_string_field(meta, "icon"))
            .map(|url| MediaSource::Url(url.to_owned())),
    }))
}

fn first_meta_object(value: &Value) -> Option<&serde_json::Map<String, Value>> {
    value
        .get("meta")?
        .as_object()?
        .values()
        .find_map(Value::as_object)
}

fn json_string_field<'a>(object: &'a serde_json::Map<String, Value>, key: &str) -> Option<&'a str> {
    object.get(key)?.as_str().filter(|value| !value.is_empty())
}

fn json_f64_field(object: &serde_json::Map<String, Value>, key: &str) -> Option<f64> {
    match object.get(key)? {
        // serde_json::Number cannot represent NaN/inf, so no finiteness guard is needed here.
        Value::Number(number) => number.as_f64(),
        // "nan"/"inf"/"1e999" all parse Ok via str::parse::<f64>; reject non-finite values so an
        // ark-card coordinate cannot reach the Telegram geo-point send path. Trim + finiteness
        // mirror serde_ext::deserialize_f64_number_or_string, the location-segment counterpart.
        Value::String(value) => value
            .trim()
            .parse::<f64>()
            .ok()
            .filter(|value| value.is_finite()),
        _ => None,
    }
}

fn share_part(share: ShareSegment) -> MessagePart {
    MessagePart::Card(CardPart {
        url: Some(share.url),
        title: share.title,
        description: share.content,
        // No distinct source — the renderer falls back to the title as the `via` link text.
        source: None,
        image: share.image.map(MediaSource::Url),
    })
}

fn contact_part(contact: ContactSegment) -> MessagePart {
    MessagePart::Contact(ContactPart {
        display_name: format!("[推荐:{}:{}]", contact.contact_type, contact.id),
        phones: Vec::new(),
    })
}

fn music_part(music: MusicSegment) -> MessagePart {
    if let Some(url) = music.url.or(music.audio) {
        return MessagePart::Card(CardPart {
            url: Some(url),
            title: music.title.unwrap_or_else(|| "[音乐]".to_owned()),
            description: music.content,
            source: None,
            image: music.image.map(MediaSource::Url),
        });
    }

    unsupported_part(
        "music",
        music
            .title
            .map(|title| format!("[音乐:{title}]"))
            .unwrap_or_else(|| "[音乐]".to_owned()),
    )
}

fn xml_part(xml: XmlSegment) -> MessagePart {
    let fallback = if xml.data.is_empty() {
        "[XML]".to_owned()
    } else {
        xml.data
    };
    unsupported_part("xml", fallback)
}

fn media_part(
    kind: MediaKind,
    source: MediaSource,
    filename: Option<String>,
    mime: Option<String>,
    size: Option<u64>,
) -> MessagePart {
    MessagePart::Media(MediaPart {
        kind,
        source,
        filename,
        mime,
        caption: Vec::new(),
        size,
        duration_ms: None,
        dimensions: None,
    })
}

fn media_part_from_segment_source(
    kind: MediaKind,
    file: &str,
    url: Option<&str>,
    name: Option<String>,
    size: Option<u64>,
) -> MessagePart {
    let source = resolve_media_source(file, url);
    media_part(kind, source, name, None, size)
}

/// The declared media size (bytes) a OneBot segment reports as `file_size` — NapCat sends it as a
/// string, some peers as a number. Lets the enricher skip a download whose size already exceeds the
/// cap (so it never issues a get_file whose oversized inline response would tear down the WS). `None`
/// when absent/unparseable (e.g. WeChat/mandible, which currently reports no size).
fn segment_file_size(extra: &serde_json::Map<String, Value>) -> Option<u64> {
    match extra.get("file_size")? {
        Value::String(size) => size.trim().parse::<u64>().ok(),
        Value::Number(size) => size.as_u64(),
        _ => None,
    }
}

/// The OneBot `file_id` (when present in a segment's extra fields) — the canonical id the
/// get_image/get_record/get_file APIs resolve. NapCat returns a re-downloaded local path with no
/// base64 when queried by the bare `file` name, but the real bytes (base64) when queried by this
/// `file_id`.
fn segment_file_id(extra: &serde_json::Map<String, Value>) -> Option<String> {
    match extra.get("file_id")? {
        Value::String(id) if !id.is_empty() => Some(id.clone()),
        Value::Number(id) => Some(id.to_string()),
        _ => None,
    }
}

fn resolve_media_source(file: &str, url: Option<&str>) -> MediaSource {
    match decode_base64_source(file) {
        Base64Source::Decoded(bytes) => return MediaSource::Bytes { bytes },
        // Malformed base64:// payload: never fall through to PlatformFile with the whole encoded
        // text as the id — that would queue megabytes past the byte budget (and a string sentinel
        // could collide with a legitimate arbitrary file id). A usable `url` still rescues the
        // media; otherwise empty Bytes marks it for the admission sweep to degrade — no real
        // media is zero bytes, and a base64:// that decodes to nothing is equally garbage.
        Base64Source::Invalid => {
            return match url.filter(|u| is_http_url(u)) {
                Some(u) => MediaSource::Url(u.to_owned()),
                None => MediaSource::Bytes { bytes: Vec::new() },
            };
        }
        Base64Source::NotBase64 => {}
    }
    // Prefer the CDN `url`, which the enricher fetches over HTTP. NapCat does not reliably inline
    // media as base64 in its get_image/get_file responses — it often returns only a local file
    // path that the bridge (a separate process/container) cannot read. The directly-fetchable CDN
    // url is the robust source; the `file` cache id (resolved via get_image/get_record/get_file,
    // with that response's url as a further fallback) is used only when a segment carries no url.
    if let Some(u) = url.filter(|u| is_http_url(u)) {
        return MediaSource::Url(u.to_owned());
    }
    if is_http_url(file) {
        return MediaSource::Url(file.to_owned());
    }
    MediaSource::PlatformFile {
        id: file.to_owned(),
    }
}

fn is_http_url(value: &str) -> bool {
    value.starts_with("http://") || value.starts_with("https://")
}

enum Base64Source {
    /// Not a `base64://` source at all.
    NotBase64,
    /// Carries the prefix but the payload does not decode (alphabet/padding/truncation).
    Invalid,
    Decoded(Vec<u8>),
}

fn decode_base64_source(value: &str) -> Base64Source {
    let Some(data) = value.strip_prefix("base64://") else {
        return Base64Source::NotBase64;
    };
    match BASE64_STANDARD.decode(data) {
        Ok(bytes) => Base64Source::Decoded(bytes),
        Err(_) => Base64Source::Invalid,
    }
}

/// Collected result of one message's inline-media admission sweep: the acquired budget permits
/// (to be parked on the item's `ResidentGuard`) and human-readable notes for each degraded part.
#[derive(Default)]
pub(super) struct InlineMediaAdmission {
    permits: Vec<tokio::sync::OwnedSemaphorePermit>,
    degraded: Vec<String>,
    /// The whole budget group, attached alongside the permits so an in-flight item keeps every
    /// group member upgradeable across a reconnect (see `OneBotNormalizer::inbound_media_budget`).
    group_keepalive: Option<super::endpoint::EndpointBudgets>,
}

impl InlineMediaAdmission {
    /// Fold another sweep's results in (used by forward expansion, which sweeps per nested item).
    pub(super) fn merge(&mut self, other: InlineMediaAdmission) {
        self.permits.extend(other.permits);
        self.degraded.extend(other.degraded);
        if self.group_keepalive.is_none() {
            self.group_keepalive = other.group_keepalive;
        }
    }

    /// Park the acquired permits (plus the budget-group keepalive) on the item and record one
    /// `MediaFailed` diagnostic per degraded part. Works on any stage's context.
    pub(super) fn apply(self, common: &mut crate::domain::CommonContext) {
        let has_permits = !self.permits.is_empty();
        for permit in self.permits {
            common.resident_guard.attach(permit);
        }
        if has_permits && let Some(budgets) = self.group_keepalive {
            common.resident_guard.attach(budgets);
        }
        for note in self.degraded {
            log::warn!("inline media degraded at admission: {note}");
            common.record_diagnostic(PipelineDiagnosticKind::MediaFailed, note);
        }
    }
}

fn unsupported_part(label: impl Into<String>, fallback: impl Into<String>) -> MessagePart {
    MessagePart::Unsupported(UnsupportedPart {
        label: label.into(),
        fallback: vec![TextPart::plain(fallback)],
    })
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::{NormalizedOneBotInput, OneBotNormalizer};
    use crate::adapters::onebot::protocol::{AccountOnlineObservation, NoticeEvent, OneBotEvent};
    use crate::domain::{
        BridgeDirection, BridgeEvent, Endpoint, ImType, MediaKind, MediaSource, MessagePart,
        PeerType, RemoteChatKey, SenderIdentity, SourceChat, SourceMessageRef, TextSemantic,
    };

    fn normalizer() -> OneBotNormalizer {
        OneBotNormalizer::new(Endpoint::new(ImType::Qq, "10001"))
    }

    fn heartbeat_event(self_id: i64, status: serde_json::Value) -> OneBotEvent {
        heartbeat_event_with_self_id(json!(self_id), status)
    }

    fn heartbeat_event_with_self_id(
        self_id: serde_json::Value,
        status: serde_json::Value,
    ) -> OneBotEvent {
        serde_json::from_value(json!({
            "post_type": "meta_event",
            "meta_event_type": "heartbeat",
            "time": 1710000000,
            "self_id": self_id,
            "status": status,
            "interval": 15000
        }))
        .unwrap()
    }

    #[test]
    fn heartbeat_known_online_normalizes_to_account_online() {
        for (online, expected) in [(json!(true), true), (json!(false), false)] {
            let input = normalizer()
                .normalize_event(heartbeat_event(10001, json!({ "online": online })))
                .unwrap();
            // The fixture stamps `time: 1710000000`; the observation carries it up for the notification.
            assert_eq!(
                input,
                NormalizedOneBotInput::AccountOnline(AccountOnlineObservation {
                    online: expected,
                    observed_at: Some(1710000000),
                })
            );
        }
    }

    #[test]
    fn heartbeat_carries_the_observation_time() {
        // A distinct `time` value threads through unchanged...
        let event: OneBotEvent = serde_json::from_value(json!({
            "post_type": "meta_event",
            "meta_event_type": "heartbeat",
            "time": 1720999999,
            "self_id": 10001,
            "status": { "online": true },
            "interval": 15000
        }))
        .unwrap();
        assert_eq!(
            normalizer().normalize_event(event).unwrap(),
            NormalizedOneBotInput::AccountOnline(AccountOnlineObservation {
                online: true,
                observed_at: Some(1720999999),
            })
        );

        // ...and a heartbeat with no usable `time` still surfaces the state, with `observed_at: None`.
        let no_time: OneBotEvent = serde_json::from_value(json!({
            "post_type": "meta_event",
            "meta_event_type": "heartbeat",
            "self_id": 10001,
            "status": { "online": false },
            "interval": 15000
        }))
        .unwrap();
        assert_eq!(
            normalizer().normalize_event(no_time).unwrap(),
            NormalizedOneBotInput::AccountOnline(AccountOnlineObservation {
                online: false,
                observed_at: None,
            })
        );
    }

    #[test]
    fn heartbeat_without_a_known_online_state_is_ignored() {
        // null / missing / non-boolean carry no observation and must not fabricate one.
        for status in [
            json!({ "online": null }),
            json!({ "good": true }),
            json!({ "online": 1 }),
            json!("not-an-object"),
        ] {
            let input = normalizer()
                .normalize_event(heartbeat_event(10001, status.clone()))
                .unwrap();
            assert!(
                matches!(input, NormalizedOneBotInput::Ignored(_)),
                "status={status:?} must be Ignored, got {input:?}"
            );
        }
    }

    #[test]
    fn heartbeat_with_mismatched_self_id_is_ignored() {
        // The handshake endpoint is 10001; a heartbeat claiming 99999 must be dropped rather than
        // attribute another account's status to this endpoint.
        let input = normalizer()
            .normalize_event(heartbeat_event(99999, json!({ "online": false })))
            .unwrap();
        assert!(matches!(input, NormalizedOneBotInput::Ignored(_)));
    }

    #[test]
    fn heartbeat_self_id_is_validated_even_without_a_known_online_state() {
        // R6 applies to EVERY heartbeat: a mismatched self_id must arm the identity tripwire even
        // when the heartbeat carries no observable online state (here `null`), not only when it
        // carries a known boolean.
        let normalizer = normalizer();
        assert!(!normalizer.self_id_mismatch_warned());

        let input = normalizer
            .normalize_event(heartbeat_event(99999, json!({ "online": null })))
            .unwrap();

        assert!(matches!(input, NormalizedOneBotInput::Ignored(_)));
        assert!(
            normalizer.self_id_mismatch_warned(),
            "a mismatched heartbeat must arm the self_id tripwire regardless of its online state"
        );
    }

    #[test]
    fn heartbeat_with_malformed_self_id_is_not_attributed() {
        // A present-but-malformed self_id is a schema violation; it must be rejected rather than
        // silently treated as absent and attributed to this endpoint. This includes a present-but-
        // blank string, which `check_event_self_id`'s empty-string tolerance would otherwise accept.
        for self_id in [json!([10001]), json!(null), json!(""), json!("   ")] {
            let input = normalizer()
                .normalize_event(heartbeat_event_with_self_id(
                    self_id.clone(),
                    json!({ "online": true }),
                ))
                .unwrap();
            assert!(
                matches!(input, NormalizedOneBotInput::Ignored(_)),
                "self_id={self_id:?} must not be attributed to this endpoint"
            );
        }
    }

    #[test]
    fn heartbeat_without_self_id_is_attributed_to_this_endpoint() {
        let event: OneBotEvent = serde_json::from_value(json!({
            "post_type": "meta_event",
            "meta_event_type": "heartbeat",
            "time": 1710000000,
            "status": { "online": true },
            "interval": 15000
        }))
        .unwrap();
        let input = normalizer().normalize_event(event).unwrap();
        assert_eq!(
            input,
            NormalizedOneBotInput::AccountOnline(AccountOnlineObservation {
                online: true,
                observed_at: Some(1710000000),
            })
        );
    }

    #[test]
    fn non_heartbeat_meta_event_is_ignored() {
        let lifecycle: OneBotEvent = serde_json::from_value(json!({
            "post_type": "meta_event",
            "meta_event_type": "lifecycle",
            "sub_type": "connect",
            "self_id": 10001,
            "status": { "online": true }
        }))
        .unwrap();
        let input = normalizer().normalize_event(lifecycle).unwrap();
        assert!(matches!(input, NormalizedOneBotInput::Ignored(_)));
    }

    fn group_message_with_segment(segment: serde_json::Value) -> OneBotEvent {
        serde_json::from_value(json!({
            "post_type": "message",
            "time": 1710000000,
            "self_id": 10001,
            "message_type": "group",
            "sub_type": "normal",
            "message_id": 900,
            "group_id": 42,
            "user_id": 12345,
            "message": [segment],
            "sender": {
                "user_id": 12345,
                "nickname": "Alice"
            }
        }))
        .unwrap()
    }

    fn group_text_message_with_self_id(self_id: u64) -> OneBotEvent {
        serde_json::from_value(json!({
            "post_type": "message",
            "time": 1710000000,
            "self_id": self_id,
            "message_type": "group",
            "sub_type": "normal",
            "message_id": 901,
            "group_id": 42,
            "user_id": 12345,
            "message": [{ "type": "text", "data": { "text": "hi" } }],
            "sender": { "user_id": 12345, "nickname": "Alice" }
        }))
        .unwrap()
    }

    #[test]
    fn self_id_tripwire_arms_on_mismatch_and_is_shared_across_clones() {
        let normalizer = normalizer(); // handshake endpoint login_user_id = "10001"
        let clone = normalizer.clone();
        let armed = |n: &OneBotNormalizer| {
            n.self_id_mismatch_warned
                .load(std::sync::atomic::Ordering::Relaxed)
        };

        normalizer
            .normalize_event(group_text_message_with_self_id(10001))
            .unwrap();
        assert!(
            !armed(&normalizer),
            "matching self_id must not arm the tripwire"
        );

        normalizer
            .normalize_event(group_text_message_with_self_id(99999))
            .unwrap();
        assert!(
            armed(&normalizer),
            "mismatching self_id must arm the tripwire"
        );
        assert!(armed(&clone), "clones of one connection share the latch");
    }

    fn inline_budget(inbound_bytes: usize) -> crate::adapters::onebot::endpoint::EndpointBudgets {
        crate::adapters::onebot::endpoint::EndpointBudgets::with_capacities(1, 1, inbound_bytes)
    }

    #[test]
    fn inline_media_admission_charges_budget_and_releases_when_the_item_drops() {
        let budgets = inline_budget(8);
        let budget = budgets.inbound_bytes().clone();
        let normalizer = OneBotNormalizer::new(Endpoint::new(ImType::Qq, "10001"))
            .with_inbound_media_budget(budgets);

        // "base64://AQID" decodes to 3 bytes → admitted, 3 permits held by the item.
        let input = normalizer
            .normalize_event(group_message_with_segment(serde_json::json!(
                { "type": "image", "data": { "file": "base64://AQID", "name": "a.jpg" } }
            )))
            .unwrap();
        assert_eq!(
            budget.available_permits(),
            5,
            "3 bytes charged while resident"
        );
        let NormalizedOneBotInput::Message(message) = input else {
            panic!("expected a message");
        };
        assert!(
            !message.context.common.resident_guard.is_empty(),
            "the permit must ride the item"
        );
        drop(message);
        assert_eq!(
            budget.available_permits(),
            8,
            "dropping the item releases the reservation"
        );
    }

    #[test]
    fn inline_media_over_budget_degrades_to_placeholder_without_charging() {
        let budgets = inline_budget(8);
        let budget = budgets.inbound_bytes().clone();
        let normalizer = OneBotNormalizer::new(Endpoint::new(ImType::Qq, "10001"))
            .with_inbound_media_budget(budgets);

        // "base64://AQIDBAUGBwgJ" decodes to 9 bytes — over the 8-byte budget.
        let input = normalizer
            .normalize_event(group_message_with_segment(serde_json::json!(
                { "type": "image", "data": { "file": "base64://AQIDBAUGBwgJ", "name": "a.jpg" } }
            )))
            .unwrap();
        let NormalizedOneBotInput::Message(message) = input else {
            panic!("expected a message");
        };
        assert_eq!(
            budget.available_permits(),
            8,
            "a refused media charges nothing"
        );
        assert!(
            message.context.common.resident_guard.is_empty(),
            "no permit rides a degraded item"
        );
        assert!(
            message
                .message
                .parts
                .iter()
                .any(|part| matches!(part, MessagePart::Unsupported(u) if u.fallback[0].text.contains("下载失败"))),
            "the media part degrades to the enricher's placeholder, parts: {:?}",
            message.message.parts
        );
        assert!(
            message
                .context
                .common
                .diagnostics
                .iter()
                .any(|d| d.message.contains("inbound residency budget")),
            "a MediaFailed diagnostic records the degrade"
        );
    }

    #[test]
    fn invalid_inline_base64_degrades_without_queueing_the_encoded_text() {
        let normalizer = OneBotNormalizer::new(Endpoint::new(ImType::Qq, "10001"))
            .with_inbound_media_budget(inline_budget(1024));

        // "!!!" is not valid base64: the malformed multi-byte text must not ride along as a
        // PlatformFile id (bypassing the byte budget); the part degrades to the placeholder.
        let input = normalizer
            .normalize_event(group_message_with_segment(serde_json::json!(
                { "type": "image", "data": { "file": "base64://!!!", "name": "a.jpg" } }
            )))
            .unwrap();
        let NormalizedOneBotInput::Message(message) = input else {
            panic!("expected a message");
        };
        assert!(
            message
                .message
                .parts
                .iter()
                .any(|part| matches!(part, MessagePart::Unsupported(u) if u.fallback[0].text.contains("下载失败"))),
            "parts: {:?}",
            message.message.parts
        );
        assert!(
            message
                .context
                .common
                .diagnostics
                .iter()
                .any(|d| d.message.contains("empty or failed to decode")),
            "diagnostics: {:?}",
            message.context.common.diagnostics
        );
    }

    #[test]
    fn normalizes_group_message_with_reply_and_media() {
        let event: OneBotEvent = serde_json::from_value(json!({
            "post_type": "message",
            "time": 1710000000,
            "self_id": 10001,
            "message_type": "group",
            "sub_type": "normal",
            "message_id": 900,
            "group_id": 42,
            "user_id": 12345,
            "message": [
                { "type": "reply", "data": { "id": 899 } },
                { "type": "text", "data": { "text": "hello" } },
                { "type": "image", "data": { "file": "base64://AQID", "name": "a.jpg" } }
            ],
            "sender": {
                "user_id": 12345,
                "nickname": "Alice",
                "card": "Alice Card",
                "role": "member"
            }
        }))
        .unwrap();

        let input = normalizer().normalize_event(event).unwrap();

        let NormalizedOneBotInput::Message(message) = input else {
            unreachable!();
        };
        let chat = RemoteChatKey::new(Endpoint::new(ImType::Qq, "10001"), PeerType::Group, "42");
        assert_eq!(
            message.context.direction(),
            BridgeDirection::RemoteToTelegram
        );
        assert_eq!(
            message.message.source,
            SourceMessageRef::Remote {
                chat: chat.clone(),
                msg_id: "900".to_owned(),
            }
        );
        assert_eq!(message.message.chat, SourceChat::Remote(chat.clone()));
        assert_eq!(
            message.message.reply_to,
            Some(SourceMessageRef::Remote {
                chat,
                msg_id: "899".to_owned(),
            })
        );
        assert_eq!(message.message.sender.display_name, "Alice Card");
        assert!(matches!(
            message.message.sender.identity,
            SenderIdentity::Remote(_)
        ));
        assert_eq!(message.message.parts[0], MessagePart::text("hello"));
        let MessagePart::Media(media) = &message.message.parts[1] else {
            unreachable!();
        };
        assert_eq!(media.kind, MediaKind::Image);
        assert_eq!(
            media.source,
            MediaSource::Bytes {
                bytes: vec![1, 2, 3]
            }
        );
    }

    #[test]
    fn image_segment_with_cache_id_and_url_prefers_url() {
        // Regression: NapCat image segments carry BOTH a cache `file` id and a CDN `url`. The url
        // is preferred so the enricher fetches it over HTTP — NapCat does not reliably inline
        // base64 in get_image responses (it may return only an unreadable local path), so the
        // directly-fetchable CDN url is the robust source.
        let input = normalizer()
            .normalize_event(group_message_with_segment(json!({
                "type": "image",
                "data": {
                    "file": "321FD317C6E2FAFD2F0E1CC1B070461F.jpg",
                    "url": "https://multimedia.nt.qq.com.cn/download?fileid=xyz&rkey=abc",
                    "file_size": "12345"
                }
            })))
            .unwrap();

        let NormalizedOneBotInput::Message(message) = input else {
            unreachable!();
        };
        let MessagePart::Media(media) = &message.message.parts[0] else {
            unreachable!();
        };
        assert_eq!(media.kind, MediaKind::Image);
        assert_eq!(
            media.source,
            MediaSource::Url(
                "https://multimedia.nt.qq.com.cn/download?fileid=xyz&rkey=abc".to_owned()
            )
        );
        // The segment's `file_size` (NapCat sends it as a string) is parsed onto the media part so
        // the enricher can skip a download whose declared size exceeds the cap.
        assert_eq!(media.size, Some(12345));
    }

    #[test]
    fn image_segment_with_only_cache_id_uses_platform_file() {
        // No url — the cache `file` id is the only source, retrieved via get_image (which the
        // enricher will fall back to fetching its response url over HTTP if NapCat returns no
        // base64).
        let input = normalizer()
            .normalize_event(group_message_with_segment(json!({
                "type": "image",
                "data": { "file": "ABCDEF0123456789.image" }
            })))
            .unwrap();

        let NormalizedOneBotInput::Message(message) = input else {
            unreachable!();
        };
        let MessagePart::Media(media) = &message.message.parts[0] else {
            unreachable!();
        };
        assert_eq!(
            media.source,
            MediaSource::PlatformFile {
                id: "ABCDEF0123456789.image".to_owned()
            }
        );
    }

    #[test]
    fn image_segment_without_cache_id_falls_back_to_url() {
        // No usable cache id (empty `file`) — the CDN url is the only retrievable form.
        let input = normalizer()
            .normalize_event(group_message_with_segment(json!({
                "type": "image",
                "data": {
                    "file": "",
                    "url": "https://gchat.qpic.cn/only-url.jpg"
                }
            })))
            .unwrap();

        let NormalizedOneBotInput::Message(message) = input else {
            unreachable!();
        };
        let MessagePart::Media(media) = &message.message.parts[0] else {
            unreachable!();
        };
        assert_eq!(
            media.source,
            MediaSource::Url("https://gchat.qpic.cn/only-url.jpg".to_owned())
        );
    }

    #[test]
    fn image_segment_with_url_in_file_field_is_a_url() {
        // Some bridges put the URL directly in `file` (e.g. market-face). With no separate cache
        // id, treat it as a URL rather than a get_image cache lookup.
        let input = normalizer()
            .normalize_event(group_message_with_segment(json!({
                "type": "image",
                "data": { "file": "https://gchat.qpic.cn/in-file.jpg" }
            })))
            .unwrap();

        let NormalizedOneBotInput::Message(message) = input else {
            unreachable!();
        };
        let MessagePart::Media(media) = &message.message.parts[0] else {
            unreachable!();
        };
        assert_eq!(
            media.source,
            MediaSource::Url("https://gchat.qpic.cn/in-file.jpg".to_owned())
        );
    }

    #[test]
    fn image_segment_with_emoji_id_becomes_a_sticker() {
        // QQ marketplace/animated stickers arrive as `image` segments carrying an `emoji_id`. They
        // must render as Telegram stickers, not photos.
        let input = normalizer()
            .normalize_event(group_message_with_segment(json!({
                "type": "image",
                "data": {
                    "file": "STICKER.jpg",
                    "url": "https://gchat.qpic.cn/sticker.gif",
                    "emoji_id": "abc123",
                    "summary": "[动画表情]"
                }
            })))
            .unwrap();

        let NormalizedOneBotInput::Message(message) = input else {
            unreachable!();
        };
        let MessagePart::Sticker(sticker) = &message.message.parts[0] else {
            unreachable!("image with emoji_id should be a sticker");
        };
        assert_eq!(
            sticker.source,
            MediaSource::Url("https://gchat.qpic.cn/sticker.gif".to_owned())
        );
        assert_eq!(sticker.platform_id.as_deref(), Some("abc123"));
    }

    #[test]
    fn sticker_image_segment_carries_declared_file_size() {
        // The sticker route must keep the segment's declared `file_size` (NapCat sends it as a
        // string), so the enricher can skip a download whose declared size exceeds the cap —
        // the same pre-check media parts get.
        let input = normalizer()
            .normalize_event(group_message_with_segment(json!({
                "type": "image",
                "data": {
                    "file": "STICKER.jpg",
                    "emoji_id": "abc123",
                    "file_size": "12345"
                }
            })))
            .unwrap();

        let NormalizedOneBotInput::Message(message) = input else {
            unreachable!();
        };
        let MessagePart::Sticker(sticker) = &message.message.parts[0] else {
            unreachable!("image with emoji_id should be a sticker");
        };
        assert_eq!(sticker.size, Some(12345));
    }

    #[test]
    fn image_segment_with_animated_summary_becomes_a_sticker() {
        // No emoji_id, but the "[动画表情]" summary still marks an animated sticker.
        let input = normalizer()
            .normalize_event(group_message_with_segment(json!({
                "type": "image",
                "data": {
                    "file": "ANIM.jpg",
                    "url": "https://gchat.qpic.cn/anim.gif",
                    "summary": "[动画表情]"
                }
            })))
            .unwrap();

        let NormalizedOneBotInput::Message(message) = input else {
            unreachable!();
        };
        assert!(
            matches!(&message.message.parts[0], MessagePart::Sticker(_)),
            "image with [动画表情] summary should be a sticker",
        );
    }

    #[test]
    fn plain_image_segment_stays_a_photo() {
        // A normal photo (no emoji_id, ordinary summary) must remain Media(Image), not a sticker.
        let input = normalizer()
            .normalize_event(group_message_with_segment(json!({
                "type": "image",
                "data": {
                    "file": "PHOTO.jpg",
                    "url": "https://gchat.qpic.cn/photo.jpg"
                }
            })))
            .unwrap();

        let NormalizedOneBotInput::Message(message) = input else {
            unreachable!();
        };
        let MessagePart::Media(media) = &message.message.parts[0] else {
            unreachable!("a plain image must be Media, not a sticker");
        };
        assert_eq!(media.kind, MediaKind::Image);
    }

    #[test]
    fn file_segment_fetches_by_file_id_and_keeps_name() {
        // Regression: NapCat puts the display name in `file` and the canonical id in `file_id`.
        // get_file resolves by file_id (returns the bytes); querying by the bare name yields a
        // re-downloaded local path with no base64. Fetch by file_id, keep `file` as the filename.
        let input = normalizer()
            .normalize_event(group_message_with_segment(json!({
                "type": "file",
                "data": {
                    "file": "fixVersion (1).py",
                    "file_id": "abc-file-id-token",
                    "file_size": "123"
                }
            })))
            .unwrap();

        let NormalizedOneBotInput::Message(message) = input else {
            unreachable!();
        };
        let MessagePart::Media(media) = &message.message.parts[0] else {
            unreachable!("a file must be a Media part");
        };
        assert_eq!(media.kind, MediaKind::File);
        assert_eq!(
            media.source,
            MediaSource::PlatformFile {
                id: "abc-file-id-token".to_owned()
            }
        );
        assert_eq!(media.filename.as_deref(), Some("fixVersion (1).py"));
    }

    #[test]
    fn normalizes_at_all_to_plain_text_without_mention() {
        let input = normalizer()
            .normalize_event(group_message_with_segment(
                json!({ "type": "at", "data": { "qq": "all" } }),
            ))
            .unwrap();

        let NormalizedOneBotInput::Message(message) = input else {
            unreachable!();
        };
        let MessagePart::Text(at) = &message.message.parts[0] else {
            unreachable!("@all should be a plain text part");
        };
        assert_eq!(at.text, "@全体成员");
        // No Mention semantic: the enricher must NOT try to resolve "all" as a group member id.
        assert!(at.semantic.is_none());
    }

    #[test]
    fn normalizes_at_user_to_mention() {
        let input = normalizer()
            .normalize_event(group_message_with_segment(
                json!({ "type": "at", "data": { "qq": "12345" } }),
            ))
            .unwrap();

        let NormalizedOneBotInput::Message(message) = input else {
            unreachable!();
        };
        let MessagePart::Text(at) = &message.message.parts[0] else {
            unreachable!();
        };
        assert_eq!(at.text, "@12345");
        assert!(matches!(at.semantic, Some(TextSemantic::Mention { .. })));
    }

    #[test]
    fn normalizes_qq_face_to_readable_name() {
        let event: OneBotEvent = serde_json::from_value(json!({
            "post_type": "message",
            "time": 1710000000,
            "self_id": 10001,
            "message_type": "group",
            "sub_type": "normal",
            "message_id": 900,
            "group_id": 42,
            "user_id": 12345,
            "message": [
                { "type": "face", "data": { "id": 14 } },
                { "type": "face", "data": { "id": 9999 } }
            ],
            "sender": {
                "user_id": 12345,
                "nickname": "Alice"
            }
        }))
        .unwrap();

        let input = normalizer().normalize_event(event).unwrap();

        let NormalizedOneBotInput::Message(message) = input else {
            unreachable!();
        };
        let MessagePart::Text(face) = &message.message.parts[0] else {
            unreachable!();
        };
        assert_eq!(face.text, "/微笑");
        assert!(matches!(face.semantic, Some(TextSemantic::Emoji { .. })));
        let MessagePart::Text(unknown_face) = &message.message.parts[1] else {
            unreachable!();
        };
        assert_eq!(unknown_face.text, "/[Face9999]");
        assert!(matches!(
            unknown_face.semantic,
            Some(TextSemantic::Emoji { .. })
        ));
    }

    #[test]
    fn normalizes_wechat_bracket_emoji_in_text() {
        let normalizer = OneBotNormalizer::new(Endpoint::new(ImType::WeChat, "wx-bot"));
        let event: OneBotEvent = serde_json::from_value(json!({
            "post_type": "message",
            "time": 1710000000,
            "self_id": "wx-bot",
            "message_type": "private",
            "sub_type": "friend",
            "message_id": "wx-msg-1",
            "user_id": "wxid_alice",
            "message": [
                { "type": "text", "data": { "text": "hi [Smile][Heart]" } }
            ],
            "sender": {
                "user_id": "wxid_alice",
                "nickname": "Alice"
            }
        }))
        .unwrap();

        let input = normalizer.normalize_event(event).unwrap();

        let NormalizedOneBotInput::Message(message) = input else {
            unreachable!();
        };
        assert_eq!(message.message.parts[0], MessagePart::text("hi 😃❤️"));
    }

    #[test]
    fn normalizes_mface_to_sticker() {
        let event: OneBotEvent = serde_json::from_value(json!({
            "post_type": "message",
            "time": 1710000000,
            "self_id": "wx_self",
            "message_type": "private",
            "sub_type": "friend",
            "message_id": "wx-msg-1",
            "user_id": "wxid_alice",
            "message": [
                { "type": "mface", "data": { "emoji_id": "e1", "url": "base64://AQID", "summary": "[ok]" } }
            ],
            "sender": {
                "user_id": "wxid_alice",
                "nickname": "Alice"
            }
        }))
        .unwrap();
        let normalizer = OneBotNormalizer::new(Endpoint::new(ImType::WeChat, "wx_self"));

        let input = normalizer.normalize_event(event).unwrap();

        let NormalizedOneBotInput::Message(message) = input else {
            unreachable!();
        };
        let SourceMessageRef::Remote { chat, msg_id } = &message.message.source else {
            unreachable!();
        };
        assert_eq!(chat.peer_type, PeerType::User);
        assert_eq!(chat.remote_id, "wxid_alice");
        assert_eq!(msg_id, "wx-msg-1");
        let MessagePart::Sticker(sticker) = &message.message.parts[0] else {
            unreachable!();
        };
        assert_eq!(
            sticker.source,
            MediaSource::Bytes {
                bytes: vec![1, 2, 3]
            }
        );
        assert_eq!(sticker.alt.as_deref(), Some("[ok]"));
        assert_eq!(sticker.platform_id.as_deref(), Some("e1"));
    }

    #[test]
    fn normalizes_json_location_share_to_location() {
        let payload = json!({
            "view": "LocationShare",
            "meta": {
                "Location.Search": {
                    "name": "Cafe",
                    "address": "Road 1",
                    "lat": "31.2304",
                    "lng": "121.4737"
                }
            }
        })
        .to_string();
        let event = group_message_with_segment(json!({
            "type": "json",
            "data": { "data": payload }
        }));

        let input = normalizer().normalize_event(event).unwrap();

        let NormalizedOneBotInput::Message(message) = input else {
            unreachable!();
        };
        let MessagePart::Location(location) = &message.message.parts[0] else {
            unreachable!();
        };
        assert_eq!(location.title.as_deref(), Some("Cafe"));
        assert_eq!(location.address.as_deref(), Some("Road 1"));
        assert_eq!(location.latitude, 31.2304);
        assert_eq!(location.longitude, 121.4737);
    }

    #[test]
    fn normalizes_object_json_location_share_to_location() {
        let event = group_message_with_segment(json!({
            "type": "json",
            "data": {
                "data": {
                    "view": "LocationShare",
                    "meta": {
                        "Location.Search": {
                            "name": "Cafe",
                            "address": "Road 1",
                            "lat": "31.2304",
                            "lng": "121.4737"
                        }
                    }
                }
            }
        }));

        let input = normalizer().normalize_event(event).unwrap();

        let NormalizedOneBotInput::Message(message) = input else {
            unreachable!();
        };
        let MessagePart::Location(location) = &message.message.parts[0] else {
            unreachable!();
        };
        assert_eq!(location.title.as_deref(), Some("Cafe"));
        assert_eq!(location.latitude, 31.2304);
        assert_eq!(location.longitude, 121.4737);
    }

    #[test]
    fn normalizes_json_location_share_with_number_coordinates() {
        let payload = json!({
            "view": "LocationShare",
            "meta": {
                "Location.Search": {
                    "name": "Cafe",
                    "lat": 39.9042,
                    "lng": 116.4074
                }
            }
        })
        .to_string();
        let event = group_message_with_segment(json!({
            "type": "json",
            "data": { "data": payload }
        }));

        let input = normalizer().normalize_event(event).unwrap();

        let NormalizedOneBotInput::Message(message) = input else {
            unreachable!();
        };
        let MessagePart::Location(location) = &message.message.parts[0] else {
            unreachable!();
        };
        assert_eq!(location.latitude, 39.9042);
        assert_eq!(location.longitude, 116.4074);
    }

    #[test]
    fn normalizes_json_location_share_with_padded_string_coordinates() {
        let payload = json!({
            "view": "LocationShare",
            "meta": {
                "Location.Search": {
                    "name": "Cafe",
                    "lat": " 39.9042 ",
                    "lng": "116.4074"
                }
            }
        })
        .to_string();
        let event = group_message_with_segment(json!({
            "type": "json",
            "data": { "data": payload }
        }));

        let input = normalizer().normalize_event(event).unwrap();

        let NormalizedOneBotInput::Message(message) = input else {
            unreachable!();
        };
        let MessagePart::Location(location) = &message.message.parts[0] else {
            unreachable!();
        };
        assert_eq!(location.latitude, 39.9042);
        assert_eq!(location.longitude, 116.4074);
    }

    #[test]
    fn json_location_share_with_nan_coordinate_degrades_to_unsupported() {
        let payload = json!({
            "view": "LocationShare",
            "meta": {
                "Location.Search": {
                    "name": "Cafe",
                    "lat": "nan",
                    "lng": "121.4737"
                }
            }
        })
        .to_string();
        let event = group_message_with_segment(json!({
            "type": "json",
            "data": { "data": payload }
        }));

        let input = normalizer().normalize_event(event).unwrap();

        let NormalizedOneBotInput::Message(message) = input else {
            unreachable!();
        };
        let MessagePart::Unsupported(part) = &message.message.parts[0] else {
            panic!("non-finite coordinate must not produce a LocationPart");
        };
        assert_eq!(part.label, "json");
    }

    #[test]
    fn json_location_share_with_overflowing_coordinate_degrades_to_unsupported() {
        // "1e999" overflows f64 and parses to +inf via str::parse.
        let payload = json!({
            "view": "LocationShare",
            "meta": {
                "Location.Search": {
                    "name": "Cafe",
                    "lat": "1e999",
                    "lng": "121.4737"
                }
            }
        })
        .to_string();
        let event = group_message_with_segment(json!({
            "type": "json",
            "data": { "data": payload }
        }));

        let input = normalizer().normalize_event(event).unwrap();

        let NormalizedOneBotInput::Message(message) = input else {
            unreachable!();
        };
        let MessagePart::Unsupported(part) = &message.message.parts[0] else {
            panic!("non-finite coordinate must not produce a LocationPart");
        };
        assert_eq!(part.label, "json");
    }

    #[test]
    fn normalizes_json_share_to_card() {
        let payload = json!({
            "prompt": "Shared Title",
            "meta": {
                "news": {
                    "jumpUrl": "https://example.com/story",
                    "tag": "Example",
                    "desc": "Description",
                    "preview": "https://example.com/cover.png"
                }
            }
        })
        .to_string();
        let event = group_message_with_segment(json!({
            "type": "json",
            "data": { "data": payload }
        }));

        let input = normalizer().normalize_event(event).unwrap();

        let NormalizedOneBotInput::Message(message) = input else {
            unreachable!();
        };
        let MessagePart::Card(card) = &message.message.parts[0] else {
            unreachable!();
        };
        assert_eq!(card.title, "Shared Title");
        assert_eq!(card.url.as_deref(), Some("https://example.com/story"));
        // The desc stays bare; the "via" source (tag) is carried separately so the renderer can
        // emit a single `via <source>` line (no doubled via).
        assert_eq!(card.description.as_deref(), Some("Description"));
        assert_eq!(card.source.as_deref(), Some("Example"));
        assert_eq!(
            card.image,
            Some(MediaSource::Url("https://example.com/cover.png".to_owned()))
        );
    }

    #[test]
    fn normalizes_forward_segment_to_forward_part() {
        let event = group_message_with_segment(json!({
            "type": "forward",
            "data": { "id": "fwd-1" }
        }));

        let input = normalizer().normalize_event(event).unwrap();

        let NormalizedOneBotInput::Message(message) = input else {
            unreachable!();
        };
        let MessagePart::Forward(forward) = &message.message.parts[0] else {
            unreachable!();
        };
        assert_eq!(forward.source_id.as_deref(), Some("fwd-1"));
        assert_eq!(forward.title.as_deref(), Some("合并消息"));
        assert!(forward.items.is_empty());
    }

    #[test]
    fn normalizes_id_less_forward_inline_nodes_into_items() {
        // Some NapCat builds send merged forwards with NO id and the forwarded messages INLINE
        // (`content`). Those nodes are the only source of content — they must become items, not
        // be silently dropped. Both observed node shapes are covered: the `node` segment envelope
        // and the message-event-like `{sender, message, time}` object.
        let event = group_message_with_segment(json!({
            "type": "forward",
            "data": {
                "content": [
                    { "type": "node", "data": {
                        "user_id": 777,
                        "nickname": "Bob",
                        "content": [ { "type": "text", "data": { "text": "inline hello" } } ]
                    } },
                    { "sender": { "user_id": 888, "nickname": "Carol" },
                      "time": 1710000001,
                      "message": [ { "type": "text", "data": { "text": "event-shaped" } } ] }
                ]
            }
        }));

        let input = normalizer().normalize_event(event).unwrap();

        let NormalizedOneBotInput::Message(message) = input else {
            unreachable!();
        };
        let MessagePart::Forward(forward) = &message.message.parts[0] else {
            unreachable!();
        };
        assert_eq!(forward.source_id, None);
        assert_eq!(forward.items.len(), 2);
        assert_eq!(forward.items[0].sender.display_name, "Bob");
        assert!(
            matches!(&forward.items[0].parts[0], MessagePart::Text(text) if text.text == "inline hello")
        );
        assert_eq!(forward.items[1].sender.display_name, "Carol");
        assert_eq!(forward.items[1].timestamp, 1710000001);
        assert!(
            matches!(&forward.items[1].parts[0], MessagePart::Text(text) if text.text == "event-shaped")
        );
    }

    #[test]
    fn normalizes_legacy_known_segments_to_visible_parts() {
        let event: OneBotEvent = serde_json::from_value(json!({
            "post_type": "message",
            "time": 1710000000,
            "self_id": 10001,
            "message_type": "group",
            "sub_type": "normal",
            "message_id": 900,
            "group_id": 42,
            "user_id": 12345,
            "message": [
                { "type": "dice", "data": {} },
                { "type": "poke", "data": { "type": "poke", "id": 1, "name": "戳" } },
                { "type": "contact", "data": { "type": "qq", "id": 10001 } },
                { "type": "music", "data": { "type": "custom", "url": "https://example.com/song", "title": "Song" } },
                { "type": "xml", "data": { "data": "<msg />" } }
            ],
            "sender": {
                "user_id": 12345,
                "nickname": "Alice"
            }
        }))
        .unwrap();

        let input = normalizer().normalize_event(event).unwrap();

        let NormalizedOneBotInput::Message(message) = input else {
            unreachable!();
        };
        assert!(matches!(
            message.message.parts[0],
            MessagePart::Unsupported(_)
        ));
        assert!(matches!(
            message.message.parts[1],
            MessagePart::Unsupported(_)
        ));
        let MessagePart::Contact(contact) = &message.message.parts[2] else {
            unreachable!();
        };
        assert_eq!(contact.display_name, "[推荐:qq:10001]");
        let MessagePart::Card(card) = &message.message.parts[3] else {
            unreachable!();
        };
        assert_eq!(card.title, "Song");
        let MessagePart::Unsupported(xml) = &message.message.parts[4] else {
            unreachable!();
        };
        assert_eq!(xml.fallback[0].text, "<msg />");
    }

    #[test]
    fn normalizes_group_recall_to_bridge_event() {
        let event: OneBotEvent = serde_json::from_value(json!({
            "post_type": "notice",
            "notice_type": "group_recall",
            "time": 1710000000,
            "self_id": 10001,
            "message_id": 900,
            "user_id": 12345,
            "group_id": 42,
            "operator_id": 999
        }))
        .unwrap();

        let input = normalizer().normalize_event(event).unwrap();

        let NormalizedOneBotInput::Event(event) = input else {
            unreachable!();
        };
        let BridgeEvent::MessageRecalled { target, actor } = event.event else {
            unreachable!();
        };
        assert_eq!(
            target,
            SourceMessageRef::Remote {
                chat: RemoteChatKey::new(Endpoint::new(ImType::Qq, "10001"), PeerType::Group, "42",),
                msg_id: "900".to_owned(),
            }
        );
        assert_eq!(actor.unwrap().display_name, "999");
    }

    #[test]
    fn ignores_unknown_notice() {
        let event = OneBotEvent::Notice(NoticeEvent::Unknown(
            crate::adapters::onebot::protocol::UnknownNoticeEvent {
                notice_type: Some("poke".to_owned()),
                raw: json!({ "notice_type": "poke" }),
            },
        ));

        let input = normalizer().normalize_event(event).unwrap();

        assert!(matches!(input, NormalizedOneBotInput::Ignored(_)));
    }
}
