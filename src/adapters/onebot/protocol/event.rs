use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use super::segment::Message;
use super::serde_ext::{deserialize_optional_string_id, deserialize_string_id};

#[derive(Debug, Clone, PartialEq)]
pub enum OneBotEvent {
    Message(MessageEvent),
    MessageSent(MessageEvent),
    Notice(NoticeEvent),
    Meta(UnknownEvent),
    Request(UnknownEvent),
    Unknown(UnknownEvent),
}

impl<'de> Deserialize<'de> for OneBotEvent {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let raw = Value::deserialize(deserializer)?;
        let post_type = raw
            .get("post_type")
            .and_then(Value::as_str)
            .map(ToOwned::to_owned);

        match post_type.as_deref() {
            Some("message") => decode_event(raw).map(Self::Message),
            Some("message_sent") => decode_event(raw).map(Self::MessageSent),
            Some("notice") => decode_event(raw).map(Self::Notice),
            Some("meta_event") => Ok(Self::Meta(UnknownEvent { post_type, raw })),
            Some("request") => Ok(Self::Request(UnknownEvent { post_type, raw })),
            _ => Ok(Self::Unknown(UnknownEvent { post_type, raw })),
        }
    }
}

fn decode_event<T, E>(raw: Value) -> Result<T, E>
where
    T: for<'de> Deserialize<'de>,
    E: serde::de::Error,
{
    serde_json::from_value(raw).map_err(E::custom)
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MessageEvent {
    pub time: i64,
    #[serde(deserialize_with = "deserialize_string_id")]
    pub self_id: String,
    pub message_type: String,
    pub sub_type: String,
    #[serde(deserialize_with = "deserialize_string_id")]
    pub message_id: String,
    #[serde(default, deserialize_with = "deserialize_optional_string_id")]
    pub group_id: Option<String>,
    #[serde(deserialize_with = "deserialize_string_id")]
    pub user_id: String,
    #[serde(default, deserialize_with = "deserialize_optional_string_id")]
    pub target_id: Option<String>,
    // Tolerates the legacy string (CQ-code) post-format and null; see `deserialize_message`.
    #[serde(deserialize_with = "super::segment::deserialize_message")]
    pub message: Message,
    #[serde(default)]
    pub raw_message: Option<String>,
    #[serde(default)]
    pub sender: Option<MessageSender>,
    #[serde(flatten, default, skip_serializing_if = "Map::is_empty")]
    pub extra: Map<String, Value>,
}

impl MessageEvent {
    pub fn remote_chat_id_hint(&self) -> Option<&str> {
        match self.message_type.as_str() {
            "private" => self.target_id.as_deref().or(Some(self.user_id.as_str())),
            "group" => self.group_id.as_deref(),
            _ => None,
        }
    }

    pub fn sender_display_name(&self) -> String {
        self.sender
            .as_ref()
            .map(MessageSender::display_name)
            .unwrap_or_else(|| self.user_id.clone())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MessageSender {
    #[serde(deserialize_with = "deserialize_string_id")]
    pub user_id: String,
    // `null_default`: peers spell an absent nickname both as a missing key and as an explicit
    // null; either way the display name falls back to card/user_id.
    #[serde(
        default,
        deserialize_with = "super::serde_ext::deserialize_null_default"
    )]
    pub nickname: String,
    #[serde(default)]
    pub card: Option<String>,
    #[serde(default)]
    pub role: Option<String>,
}

impl MessageSender {
    pub fn display_name(&self) -> String {
        self.card
            .as_ref()
            .filter(|card| !card.is_empty())
            .or_else(|| (!self.nickname.is_empty()).then_some(&self.nickname))
            .unwrap_or(&self.user_id)
            .clone()
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum NoticeEvent {
    FriendRecall(FriendRecallEvent),
    GroupRecall(GroupRecallEvent),
    Unknown(UnknownNoticeEvent),
}

impl<'de> Deserialize<'de> for NoticeEvent {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let raw = Value::deserialize(deserializer)?;
        let notice_type = raw
            .get("notice_type")
            .and_then(Value::as_str)
            .map(ToOwned::to_owned);

        match notice_type.as_deref() {
            Some("friend_recall") => decode_event(raw).map(Self::FriendRecall),
            Some("group_recall") => decode_event(raw).map(Self::GroupRecall),
            _ => Ok(Self::Unknown(UnknownNoticeEvent { notice_type, raw })),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FriendRecallEvent {
    pub time: i64,
    #[serde(deserialize_with = "deserialize_string_id")]
    pub self_id: String,
    #[serde(deserialize_with = "deserialize_string_id")]
    pub message_id: String,
    #[serde(deserialize_with = "deserialize_string_id")]
    pub user_id: String,
    #[serde(flatten, default, skip_serializing_if = "Map::is_empty")]
    pub extra: Map<String, Value>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GroupRecallEvent {
    pub time: i64,
    #[serde(deserialize_with = "deserialize_string_id")]
    pub self_id: String,
    #[serde(deserialize_with = "deserialize_string_id")]
    pub message_id: String,
    #[serde(deserialize_with = "deserialize_string_id")]
    pub user_id: String,
    #[serde(deserialize_with = "deserialize_string_id")]
    pub group_id: String,
    #[serde(deserialize_with = "deserialize_string_id")]
    pub operator_id: String,
    #[serde(flatten, default, skip_serializing_if = "Map::is_empty")]
    pub extra: Map<String, Value>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct UnknownEvent {
    pub post_type: Option<String>,
    pub raw: Value,
}

#[derive(Debug, Clone, PartialEq)]
pub struct UnknownNoticeEvent {
    pub notice_type: Option<String>,
    pub raw: Value,
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::{NoticeEvent, OneBotEvent};
    use crate::adapters::onebot::protocol::MessageSegment;

    #[test]
    fn deserializes_group_message_event() {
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
                { "type": "text", "data": { "text": "hello" } }
            ],
            "sender": {
                "user_id": 12345,
                "nickname": "Alice",
                "card": "Alice Card",
                "role": "member"
            }
        }))
        .unwrap();

        let OneBotEvent::Message(message) = event else {
            unreachable!();
        };
        assert_eq!(message.self_id, "10001");
        assert_eq!(message.message_id, "900");
        assert_eq!(message.group_id.as_deref(), Some("42"));
        assert_eq!(message.user_id, "12345");
        assert_eq!(message.sender_display_name(), "Alice Card");
        assert_eq!(message.message[0], MessageSegment::reply("899"));
    }

    #[test]
    fn tolerates_explicit_null_sender_fields() {
        // Some peers emit `"nickname": null` rather than omitting the key; #[serde(default)]
        // covers only a MISSING key, so without null tolerance one null field drops the entire
        // message event.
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
                { "type": "text", "data": { "text": "hello" } }
            ],
            "sender": {
                "user_id": 12345,
                "nickname": null,
                "card": null,
                "role": null
            }
        }))
        .unwrap();

        let OneBotEvent::Message(message) = event else {
            unreachable!();
        };
        // With no usable nickname/card the display name falls back to the user id.
        assert_eq!(message.sender_display_name(), "12345");
    }

    #[test]
    fn tolerates_string_format_message() {
        // A peer configured for the legacy string post-format (go-cqhttp's default) sends
        // `message` as ONE CQ-code STRING, not a segment array. It must decode as a single Text
        // segment preserving the (CQ-unescaped) raw text instead of dropping the whole event —
        // keeping message_id-keyed reply/recall/dedup working.
        let event: OneBotEvent = serde_json::from_value(json!({
            "post_type": "message",
            "time": 1710000000,
            "self_id": 10001,
            "message_type": "group",
            "sub_type": "normal",
            "message_id": 900,
            "group_id": 42,
            "user_id": 12345,
            "message": "hi &#91;ok&#93; &amp; bye [CQ:image,file=a.jpg]"
        }))
        .unwrap();

        let OneBotEvent::Message(message) = event else {
            unreachable!();
        };
        assert_eq!(message.message_id, "900");
        assert_eq!(message.group_id.as_deref(), Some("42"));
        assert_eq!(message.user_id, "12345");
        assert_eq!(message.message.len(), 1);
        assert_eq!(
            message.message[0],
            MessageSegment::text("hi [ok] & bye [CQ:image,file=a.jpg]")
        );
    }

    #[test]
    fn deserializes_group_recall_notice() {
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

        let OneBotEvent::Notice(NoticeEvent::GroupRecall(recall)) = event else {
            unreachable!();
        };
        assert_eq!(recall.message_id, "900");
        assert_eq!(recall.group_id, "42");
        assert_eq!(recall.operator_id, "999");
    }

    #[test]
    fn keeps_unknown_event_raw_json() {
        let event: OneBotEvent = serde_json::from_value(json!({
            "post_type": "notice",
            "notice_type": "poke",
            "time": 1710000000,
            "self_id": 10001,
            "user_id": 12345
        }))
        .unwrap();

        let OneBotEvent::Notice(NoticeEvent::Unknown(unknown)) = event else {
            unreachable!();
        };
        assert_eq!(unknown.notice_type.as_deref(), Some("poke"));
        assert_eq!(unknown.raw["user_id"], json!(12345));
    }
}
