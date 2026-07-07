use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::{Map, Value};

use super::event::{MessageEvent, MessageSender};
use super::response::{FileInfo, FriendInfo, GroupInfo, GroupMemberInfo, UserInfo};
use super::segment::Message;
use super::serde_ext::{deserialize_optional_string_id, deserialize_string_id};

pub trait ApiAction: Serialize {
    const ACTION: &'static str;
    type Response: DeserializeOwned;
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, serde::Deserialize)]
#[serde(transparent)]
pub struct Echo(String);

impl Echo {
    pub fn new(value: impl Into<String>) -> Self {
        Self(value.into())
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    pub fn as_json_value(&self) -> Value {
        Value::String(self.0.clone())
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct ApiRequest<A>
where
    A: ApiAction,
{
    echo: Echo,
    params: A,
}

impl<A> ApiRequest<A>
where
    A: ApiAction,
{
    pub fn new(echo: Echo, params: A) -> Self {
        Self { echo, params }
    }

    pub fn echo(&self) -> &Echo {
        &self.echo
    }

    pub fn params(&self) -> &A {
        &self.params
    }

    pub fn to_wire(&self) -> Result<WireApiRequest, serde_json::Error> {
        let mut params = serde_json::to_value(&self.params)?;
        if params.is_null() {
            params = Value::Object(Map::new());
        }
        Ok(WireApiRequest {
            action: A::ACTION,
            params,
            echo: self.echo.clone(),
        })
    }

    pub fn into_wire(self) -> Result<WireApiRequest, serde_json::Error> {
        self.to_wire()
    }
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct WireApiRequest {
    pub action: &'static str,
    pub params: Value,
    pub echo: Echo,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SendMessageType {
    Private,
    Group,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, serde::Deserialize)]
pub struct GetLoginInfo;

impl ApiAction for GetLoginInfo {
    const ACTION: &'static str = "get_login_info";
    type Response = UserInfo;
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, serde::Deserialize)]
pub struct GetStrangerInfo {
    #[serde(deserialize_with = "deserialize_string_id")]
    pub user_id: String,
    pub no_cache: bool,
}

impl ApiAction for GetStrangerInfo {
    const ACTION: &'static str = "get_stranger_info";
    type Response = UserInfo;
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, serde::Deserialize)]
pub struct GetGroupInfo {
    #[serde(deserialize_with = "deserialize_string_id")]
    pub group_id: String,
    pub no_cache: bool,
}

impl ApiAction for GetGroupInfo {
    const ACTION: &'static str = "get_group_info";
    type Response = GroupInfo;
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, serde::Deserialize)]
pub struct GetGroupMemberInfo {
    #[serde(deserialize_with = "deserialize_string_id")]
    pub group_id: String,
    #[serde(deserialize_with = "deserialize_string_id")]
    pub user_id: String,
    pub no_cache: bool,
}

impl ApiAction for GetGroupMemberInfo {
    const ACTION: &'static str = "get_group_member_info";
    type Response = GroupMemberInfo;
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, serde::Deserialize)]
pub struct GetRecord {
    pub file: String,
    pub out_format: String,
}

impl ApiAction for GetRecord {
    const ACTION: &'static str = "get_record";
    type Response = FileInfo;
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, serde::Deserialize)]
pub struct GetImage {
    pub file: String,
    pub file_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub emoji_id: Option<String>,
}

impl ApiAction for GetImage {
    const ACTION: &'static str = "get_image";
    type Response = FileInfo;
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, serde::Deserialize)]
pub struct GetFile {
    pub file: String,
    pub file_id: String,
}

impl ApiAction for GetFile {
    const ACTION: &'static str = "get_file";
    type Response = FileInfo;
}

#[derive(Debug, Clone, PartialEq, Serialize, serde::Deserialize)]
pub struct SendMsg {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message_type: Option<SendMessageType>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub user_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub group_id: Option<String>,
    pub message: Message,
    #[serde(default, skip_serializing_if = "is_false")]
    pub auto_escape: bool,
}

impl ApiAction for SendMsg {
    const ACTION: &'static str = "send_msg";
    type Response = SendMsgResponse;
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, serde::Deserialize)]
pub struct SendMsgResponse {
    #[serde(deserialize_with = "deserialize_string_id")]
    pub message_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, serde::Deserialize)]
pub struct DeleteMsg {
    #[serde(deserialize_with = "deserialize_string_id")]
    pub message_id: String,
}

impl ApiAction for DeleteMsg {
    const ACTION: &'static str = "delete_msg";
    type Response = DeleteMsgResponse;
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, serde::Deserialize)]
pub struct DeleteMsgResponse;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, serde::Deserialize)]
pub struct GetMsg {
    #[serde(deserialize_with = "deserialize_string_id")]
    pub message_id: String,
}

impl ApiAction for GetMsg {
    const ACTION: &'static str = "get_msg";
    type Response = GetMsgResponse;
}

#[derive(Debug, Clone, PartialEq, Serialize, serde::Deserialize)]
pub struct GetMsgResponse {
    pub time: i64,
    pub message_type: SendMessageType,
    #[serde(deserialize_with = "deserialize_string_id")]
    pub message_id: String,
    #[serde(default, deserialize_with = "deserialize_optional_string_id")]
    pub real_id: Option<String>,
    pub sender: MessageSender,
    // Tolerates the legacy string (CQ-code) post-format: a string-format peer echoes `message`
    // as a CQ string in get_msg responses too. See `deserialize_message`.
    #[serde(deserialize_with = "super::segment::deserialize_message")]
    pub message: Message,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, serde::Deserialize)]
pub struct GetForwardMsg {
    #[serde(deserialize_with = "deserialize_string_id")]
    pub message_id: String,
}

impl ApiAction for GetForwardMsg {
    const ACTION: &'static str = "get_forward_msg";
    type Response = GetForwardMsgResponse;
}

#[derive(Debug, Clone, PartialEq, serde::Deserialize)]
pub struct GetForwardMsgResponse {
    pub messages: Vec<MessageEvent>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, serde::Deserialize)]
pub struct GetFriendList;

impl ApiAction for GetFriendList {
    const ACTION: &'static str = "get_friend_list";
    type Response = Vec<FriendInfo>;
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, serde::Deserialize)]
pub struct GetGroupList;

impl ApiAction for GetGroupList {
    const ACTION: &'static str = "get_group_list";
    type Response = Vec<GroupInfo>;
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, serde::Deserialize)]
pub struct GetGroupMemberList {
    #[serde(deserialize_with = "deserialize_string_id")]
    pub group_id: String,
    pub no_cache: bool,
}

impl ApiAction for GetGroupMemberList {
    const ACTION: &'static str = "get_group_member_list";
    type Response = GetGroupMemberListResponse;
}

pub type GetGroupMemberListResponse = Vec<GroupMemberInfo>;

fn is_false(value: &bool) -> bool {
    !*value
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::{
        ApiRequest, Echo, GetGroupMemberList, GetImage, GetLoginInfo, GetStrangerInfo,
        SendMessageType, SendMsg,
    };
    use crate::adapters::onebot::protocol::MessageSegment;

    #[test]
    fn serializes_typed_api_request_with_echo() {
        let request = ApiRequest::new(
            Echo::new("tp-1"),
            SendMsg {
                message_type: Some(SendMessageType::Group),
                user_id: None,
                group_id: Some("42".to_owned()),
                message: vec![MessageSegment::text("hello")],
                auto_escape: false,
            },
        )
        .into_wire()
        .unwrap();

        assert_eq!(
            serde_json::to_value(request).unwrap(),
            json!({
                "action": "send_msg",
                "params": {
                    "message_type": "group",
                    "group_id": "42",
                    "message": [
                        { "type": "text", "data": { "text": "hello" } }
                    ]
                },
                "echo": "tp-1"
            })
        );
    }

    #[test]
    fn serializes_get_forward_msg_request() {
        let request = ApiRequest::new(
            Echo::new("tp-2"),
            super::GetForwardMsg {
                message_id: "fwd-1".to_owned(),
            },
        )
        .into_wire()
        .unwrap();

        assert_eq!(
            serde_json::to_value(request).unwrap(),
            json!({
                "action": "get_forward_msg",
                "params": {
                    "message_id": "fwd-1"
                },
                "echo": "tp-2"
            })
        );
    }

    #[test]
    fn serializes_profile_and_file_actions() {
        let profile = ApiRequest::new(
            Echo::new("tp-3"),
            GetStrangerInfo {
                user_id: "10001".to_owned(),
                no_cache: true,
            },
        )
        .into_wire()
        .unwrap();
        let image = ApiRequest::new(
            Echo::new("tp-4"),
            GetImage {
                file: "abc".to_owned(),
                file_id: "abc".to_owned(),
                emoji_id: Some("emoji-1".to_owned()),
            },
        )
        .into_wire()
        .unwrap();
        let group_members = ApiRequest::new(
            Echo::new("tp-5"),
            GetGroupMemberList {
                group_id: "42".to_owned(),
                no_cache: true,
            },
        )
        .into_wire()
        .unwrap();

        assert_eq!(profile.action, "get_stranger_info");
        assert_eq!(profile.params["user_id"], json!("10001"));
        assert_eq!(profile.params["no_cache"], json!(true));
        assert_eq!(image.action, "get_image");
        assert_eq!(image.params["emoji_id"], json!("emoji-1"));
        assert_eq!(group_members.action, "get_group_member_list");
        assert_eq!(group_members.params["group_id"], json!("42"));
        assert_eq!(group_members.params["no_cache"], json!(true));
    }

    #[test]
    fn get_msg_response_tolerates_string_format_message() {
        // A string-post-format peer returns `message` as a CQ string in get_msg responses too;
        // it must decode as a single Text segment instead of failing the response.
        let response: super::GetMsgResponse = serde_json::from_value(json!({
            "time": 1710000000,
            "message_type": "group",
            "message_id": 900,
            "sender": { "user_id": 12345, "nickname": "Alice" },
            "message": "hello"
        }))
        .unwrap();

        assert_eq!(response.message_id, "900");
        assert_eq!(response.message, vec![MessageSegment::text("hello")]);
    }

    #[test]
    fn serializes_no_param_actions_as_empty_params() {
        let request = ApiRequest::new(Echo::new("tp-6"), GetLoginInfo)
            .into_wire()
            .unwrap();

        assert_eq!(request.action, "get_login_info");
        assert_eq!(request.params, json!({}));
    }
}
