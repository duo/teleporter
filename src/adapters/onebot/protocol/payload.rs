use serde::Deserialize;
use serde_json::{Map, Value};

use super::{ApiResponseEnvelope, OneBotEvent};

#[derive(Debug, Clone, PartialEq)]
pub enum IncomingPayload {
    Event(Box<OneBotEvent>),
    Response(ApiResponseEnvelope),
    Request(IncomingRequest),
    Unknown(Value),
}

impl IncomingPayload {
    pub fn parse_text(text: &str) -> Result<Self, serde_json::Error> {
        serde_json::from_str(text)
    }
}

impl<'de> Deserialize<'de> for IncomingPayload {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let raw = Value::deserialize(deserializer)?;
        if raw.get("post_type").is_some() {
            return serde_json::from_value(raw)
                .map(Box::new)
                .map(Self::Event)
                .map_err(serde::de::Error::custom);
        }
        if raw.get("status").is_some() || raw.get("retcode").is_some() {
            return serde_json::from_value(raw)
                .map(Self::Response)
                .map_err(serde::de::Error::custom);
        }
        if raw.get("action").is_some() {
            return serde_json::from_value(raw)
                .map(Self::Request)
                .map_err(serde::de::Error::custom);
        }

        Ok(Self::Unknown(raw))
    }
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct IncomingRequest {
    pub action: String,
    #[serde(default)]
    pub params: Value,
    #[serde(default)]
    pub echo: Option<Value>,
    #[serde(flatten, default)]
    pub extra: Map<String, Value>,
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::{IncomingPayload, IncomingRequest};
    use crate::adapters::onebot::protocol::{ApiStatus, NoticeEvent, OneBotEvent};

    #[test]
    fn classifies_event_payload() {
        let payload = IncomingPayload::parse_text(
            r#"{
                "post_type": "notice",
                "notice_type": "group_recall",
                "time": 1,
                "self_id": 10001,
                "message_id": 900,
                "user_id": 12345,
                "group_id": 42,
                "operator_id": 999
            }"#,
        )
        .unwrap();

        let IncomingPayload::Event(event) = payload else {
            unreachable!();
        };
        let OneBotEvent::Notice(NoticeEvent::GroupRecall(recall)) = *event else {
            unreachable!();
        };
        assert_eq!(recall.group_id, "42");
    }

    #[test]
    fn classifies_response_payload_before_request_shape() {
        let payload = IncomingPayload::parse_text(
            r#"{
                "status": "ok",
                "retcode": 0,
                "data": { "message_id": 900 },
                "echo": "tp-1"
            }"#,
        )
        .unwrap();

        let IncomingPayload::Response(response) = payload else {
            unreachable!();
        };
        assert_eq!(response.status, ApiStatus::Ok);
        assert_eq!(response.echo, Some(json!("tp-1")));
    }

    #[test]
    fn classifies_unexpected_incoming_request_payload() {
        let payload = IncomingPayload::parse_text(
            r#"{
                "action": "send_msg",
                "params": { "message": [] },
                "echo": "remote-1"
            }"#,
        )
        .unwrap();

        let IncomingPayload::Request(IncomingRequest {
            action,
            params,
            echo,
            ..
        }) = payload
        else {
            unreachable!();
        };
        assert_eq!(action, "send_msg");
        assert_eq!(params["message"], json!([]));
        assert_eq!(echo, Some(json!("remote-1")));
    }

    #[test]
    fn keeps_unknown_payload_raw() {
        let payload = IncomingPayload::parse_text(r#"{ "hello": "world" }"#).unwrap();

        assert_eq!(
            payload,
            IncomingPayload::Unknown(json!({ "hello": "world" }))
        );
    }
}
