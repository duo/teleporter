use serde::Deserialize;
use serde_json::{Map, Value};

use super::action::{ApiAction, ApiRequest, Echo};
use super::serde_ext::{
    deserialize_null_default, deserialize_optional_string_id,
    deserialize_optional_string_id_lenient, deserialize_string_id,
};
use crate::domain::{RemoteGroupMemberProfile, RemoteGroupProfile, RemoteUserProfile};

#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct ApiResponseEnvelope {
    pub status: ApiStatus,
    pub retcode: i32,
    #[serde(default)]
    pub data: Value,
    #[serde(default)]
    pub echo: Option<Value>,
    #[serde(flatten, default)]
    pub extra: Map<String, Value>,
}

impl ApiResponseEnvelope {
    pub fn decode_for<A>(&self, request: &ApiRequest<A>) -> Result<A::Response, ApiCallError>
    where
        A: ApiAction,
    {
        self.ensure_echo_matches(request.echo())?;

        if self.status != ApiStatus::Ok || self.retcode != 0 {
            return Err(ApiCallError::ActionFailed {
                status: self.status.clone(),
                retcode: self.retcode,
                data: self.data.clone(),
            });
        }

        serde_json::from_value(self.data.clone()).map_err(|source| {
            ApiCallError::DataDecode(ResponseDecodeError {
                action: A::ACTION,
                source,
            })
        })
    }

    fn ensure_echo_matches(&self, expected: &Echo) -> Result<(), ApiCallError> {
        let expected_value = expected.as_json_value();
        match &self.echo {
            Some(actual) if actual == &expected_value => Ok(()),
            actual => Err(ApiCallError::EchoMismatch {
                expected: expected_value,
                actual: actual.clone(),
            }),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ApiStatus {
    Ok,
    Async,
    Failed,
    Other(String),
}

impl<'de> Deserialize<'de> for ApiStatus {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let value = String::deserialize(deserializer)?;
        Ok(match value.as_str() {
            "ok" => Self::Ok,
            "async" => Self::Async,
            "failed" => Self::Failed,
            _ => Self::Other(value),
        })
    }
}

#[derive(Debug, thiserror::Error)]
pub enum ApiCallError {
    #[error("OneBot response echo mismatch: expected {expected:?}, got {actual:?}")]
    EchoMismatch {
        expected: Value,
        actual: Option<Value>,
    },

    #[error("OneBot action failed: status={status:?}, retcode={retcode}, data={data:?}")]
    ActionFailed {
        status: ApiStatus,
        retcode: i32,
        data: Value,
    },

    #[error("failed to decode OneBot response data: {0}")]
    DataDecode(#[from] ResponseDecodeError),
}

#[derive(Debug, thiserror::Error)]
#[error("action {action} data decode failed: {source}")]
pub struct ResponseDecodeError {
    pub action: &'static str,
    pub source: serde_json::Error,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct FriendInfo {
    #[serde(deserialize_with = "deserialize_string_id")]
    pub user_id: String,
    pub nickname: String,
    #[serde(default)]
    pub remark: Option<String>,
    #[serde(default)]
    pub avatar: Option<String>,
    #[serde(flatten, default)]
    pub extra: Map<String, Value>,
}

pub type UserInfo = FriendInfo;

impl FriendInfo {
    pub fn display_name(&self) -> String {
        self.remark
            .as_ref()
            .filter(|remark| !remark.is_empty())
            .unwrap_or(&self.nickname)
            .clone()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct GroupInfo {
    #[serde(deserialize_with = "deserialize_string_id")]
    pub group_id: String,
    pub group_name: String,
    #[serde(default)]
    pub member_count: Option<i32>,
    #[serde(default)]
    pub max_member_count: Option<i32>,
    #[serde(default)]
    pub avatar: Option<String>,
    #[serde(flatten, default)]
    pub extra: Map<String, Value>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct GroupMemberInfo {
    #[serde(deserialize_with = "deserialize_string_id")]
    pub group_id: String,
    #[serde(deserialize_with = "deserialize_string_id")]
    pub user_id: String,
    pub nickname: String,
    #[serde(default)]
    pub card: Option<String>,
    #[serde(default)]
    pub role: Option<String>,
    #[serde(default)]
    pub avatar: Option<String>,
    #[serde(default, deserialize_with = "deserialize_optional_string_id")]
    pub title_expire_time: Option<String>,
    #[serde(flatten, default)]
    pub extra: Map<String, Value>,
}

impl GroupMemberInfo {
    pub fn display_name(&self) -> String {
        self.card
            .as_ref()
            .filter(|card| !card.is_empty())
            .unwrap_or(&self.nickname)
            .clone()
    }
}

// ---------------------------------------------------------------------------
// From protocol types → domain profile types
// ---------------------------------------------------------------------------

impl From<FriendInfo> for RemoteUserProfile {
    fn from(info: FriendInfo) -> Self {
        Self {
            user_id: info.user_id,
            nickname: info.nickname,
            remark: info.remark,
            avatar: info.avatar,
        }
    }
}

impl From<GroupInfo> for RemoteGroupProfile {
    fn from(info: GroupInfo) -> Self {
        Self {
            group_id: info.group_id,
            group_name: info.group_name,
            avatar: info.avatar,
        }
    }
}

impl From<GroupMemberInfo> for RemoteGroupMemberProfile {
    fn from(info: GroupMemberInfo) -> Self {
        Self {
            group_id: info.group_id,
            user_id: info.user_id,
            nickname: info.nickname,
            card: info.card,
            avatar: info.avatar,
        }
    }
}

// get_file/get_image/get_record response. NapCat's own return schema marks all five fields
// Optional and sends file_size as a STRING; other peers send numbers, or omit fields the enricher
// never reads (only base64/url/file are consumed). Decoding is all-or-nothing, so it must not
// drop the whole response — and with it the media — over one unused or differently-typed field.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct FileInfo {
    #[serde(default, deserialize_with = "deserialize_null_default")]
    pub file: String,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    pub file_name: String,
    #[serde(default, deserialize_with = "deserialize_optional_string_id_lenient")]
    pub file_size: Option<String>,
    #[serde(default)]
    pub url: Option<String>,
    #[serde(default)]
    pub base64: Option<String>,
    #[serde(flatten, default)]
    pub extra: Map<String, Value>,
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::{ApiCallError, ApiResponseEnvelope, FileInfo};
    use crate::adapters::onebot::protocol::{
        ApiRequest, Echo, MessageSegment, SendMessageType, SendMsg,
    };

    fn send_msg_request() -> ApiRequest<SendMsg> {
        ApiRequest::new(
            Echo::new("tp-1"),
            SendMsg {
                message_type: Some(SendMessageType::Group),
                user_id: None,
                group_id: Some("42".to_owned()),
                message: vec![MessageSegment::text("hello")],
                auto_escape: false,
            },
        )
    }

    #[test]
    fn decodes_typed_response_when_echo_matches() {
        let response: ApiResponseEnvelope = serde_json::from_value(json!({
            "status": "ok",
            "retcode": 0,
            "data": { "message_id": 900 },
            "echo": "tp-1"
        }))
        .unwrap();

        let data = response.decode_for(&send_msg_request()).unwrap();

        assert_eq!(data.message_id, "900");
    }

    #[test]
    fn rejects_response_for_wrong_echo() {
        let response: ApiResponseEnvelope = serde_json::from_value(json!({
            "status": "ok",
            "retcode": 0,
            "data": { "message_id": 900 },
            "echo": "tp-2"
        }))
        .unwrap();

        let error = response.decode_for(&send_msg_request()).unwrap_err();

        assert!(matches!(error, ApiCallError::EchoMismatch { .. }));
    }

    #[test]
    fn keeps_failed_response_data() {
        let response: ApiResponseEnvelope = serde_json::from_value(json!({
            "status": "failed",
            "retcode": 1404,
            "data": { "message": "unknown action" },
            "echo": "tp-1"
        }))
        .unwrap();

        let error = response.decode_for(&send_msg_request()).unwrap_err();

        assert!(matches!(
            error,
            ApiCallError::ActionFailed { retcode: 1404, .. }
        ));
    }

    #[test]
    fn fileinfo_tolerates_numeric_file_size() {
        // A peer sending file_size as a NUMBER (NapCat sends a string) must not fail the whole
        // response decode — the enricher only consumes base64/url/file anyway.
        let info: FileInfo = serde_json::from_value(json!({
            "file": "/cache/x.jpg",
            "file_size": 1024,
            "url": "https://example.com/x.jpg"
        }))
        .unwrap();

        assert_eq!(info.file, "/cache/x.jpg");
        assert_eq!(info.file_size.as_deref(), Some("1024"));
        assert_eq!(info.file_name, "");
        assert_eq!(info.url.as_deref(), Some("https://example.com/x.jpg"));
    }

    #[test]
    fn fileinfo_tolerates_null_and_absent_fields() {
        // NapCat's own return schema marks every field Optional, and Go peers marshal nil values
        // as explicit null — both spellings of "absent" must decode, keeping the usable base64.
        let info: FileInfo = serde_json::from_value(json!({
            "base64": "aGk=",
            "file": null,
            "file_name": null,
            "file_size": null
        }))
        .unwrap();

        assert_eq!(info.file, "");
        assert_eq!(info.file_name, "");
        assert_eq!(info.file_size, None);
        assert_eq!(info.base64.as_deref(), Some("aGk="));
        assert_eq!(info.url, None);
    }

    #[test]
    fn fileinfo_decodes_napcat_string_shape() {
        // Golden sample of the shape NapCat actually sends (all strings): tolerance must not
        // change how the well-formed response decodes.
        let info: FileInfo = serde_json::from_value(json!({
            "file": "/cache/voice.amr",
            "file_name": "voice.amr",
            "file_size": "2048",
            "url": "https://example.com/voice.amr",
            "base64": "aGk="
        }))
        .unwrap();

        assert_eq!(info.file, "/cache/voice.amr");
        assert_eq!(info.file_name, "voice.amr");
        assert_eq!(info.file_size.as_deref(), Some("2048"));
        assert_eq!(info.url.as_deref(), Some("https://example.com/voice.amr"));
        assert_eq!(info.base64.as_deref(), Some("aGk="));
        assert!(info.extra.is_empty());
    }
}
