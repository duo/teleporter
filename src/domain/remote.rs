use std::fmt;
use std::str::FromStr;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ImType {
    Qq,
    WeChat,
}

impl ImType {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Qq => "qq",
            Self::WeChat => "wechat",
        }
    }
}

impl fmt::Display for ImType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for ImType {
    type Err = ParseImTypeError;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value {
            "qq" => Ok(Self::Qq),
            "wechat" => Ok(Self::WeChat),
            _ => Err(ParseImTypeError),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ParseImTypeError;

impl fmt::Display for ParseImTypeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("invalid IM type")
    }
}

impl std::error::Error for ParseImTypeError {}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PeerType {
    User,
    Group,
}

impl PeerType {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::User => "user",
            Self::Group => "group",
        }
    }
}

impl fmt::Display for PeerType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for PeerType {
    type Err = ParsePeerTypeError;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value {
            "user" => Ok(Self::User),
            "group" => Ok(Self::Group),
            _ => Err(ParsePeerTypeError),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ParsePeerTypeError;

impl fmt::Display for ParsePeerTypeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("invalid peer type")
    }
}

impl std::error::Error for ParsePeerTypeError {}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Endpoint {
    pub im_type: ImType,
    pub login_user_id: String,
}

impl Endpoint {
    pub fn new(im_type: ImType, login_user_id: impl Into<String>) -> Self {
        Self {
            im_type,
            login_user_id: login_user_id.into(),
        }
    }

    /// Whether the endpoint's `login_user_id` (from the handshake `X-Self-ID`, persisted in
    /// `remote_chat.endpoint`) is within the persistence size cap (see
    /// [`MAX_PERSISTABLE_KEY_COMPONENT_BYTES`]). An oversized endpoint dooms EVERY chat write for
    /// it, so callers check this once up front rather than per row.
    pub fn login_id_within_persistable_size(&self) -> bool {
        self.login_user_id.len() <= MAX_PERSISTABLE_KEY_COMPONENT_BYTES
    }
}

impl fmt::Display for Endpoint {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}:{}", self.im_type, self.login_user_id)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParseEndpointError;

impl fmt::Display for ParseEndpointError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("invalid endpoint")
    }
}

impl std::error::Error for ParseEndpointError {}

impl FromStr for Endpoint {
    type Err = ParseEndpointError;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        let (im_type, login_user_id) = value.split_once(':').ok_or(ParseEndpointError)?;
        Ok(Self::new(
            im_type.parse().map_err(|_| ParseEndpointError)?,
            login_user_id,
        ))
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct RemotePeerKey {
    pub im_type: ImType,
    pub peer_type: PeerType,
    pub remote_id: String,
}

/// Upper bound on each attacker-controlled, persisted key component (a peer's `remote_id`, a
/// chat's endpoint `login_user_id`). Real QQ ids are short digit strings and WeChat ids are
/// `wxid_*`/`*@chatroom` — well under 100 bytes; the raw values come from OneBot event fields and
/// the handshake `X-Self-ID`, so they are arbitrary text up to the WS frame size. Each persisted
/// key writes into a unique index, so this bounds what one write can commit. Enforced at the store
/// write chokepoints (every writer) and pre-checked by first-contact admission (to avoid spending
/// a rate token on a doomed key). NOT applied on reads, so a row written before this cap existed
/// still resolves.
pub const MAX_PERSISTABLE_KEY_COMPONENT_BYTES: usize = 256;

impl RemotePeerKey {
    pub fn new(im_type: ImType, peer_type: PeerType, remote_id: impl Into<String>) -> Self {
        Self {
            im_type,
            peer_type,
            remote_id: remote_id.into(),
        }
    }

    /// Whether this key's attacker-controlled component is within the persistence size cap (see
    /// [`MAX_PERSISTABLE_KEY_COMPONENT_BYTES`]).
    pub fn within_persistable_size(&self) -> bool {
        self.remote_id.len() <= MAX_PERSISTABLE_KEY_COMPONENT_BYTES
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct RemoteChatKey {
    pub endpoint: Endpoint,
    pub peer_type: PeerType,
    pub remote_id: String,
}

impl RemoteChatKey {
    pub fn new(endpoint: Endpoint, peer_type: PeerType, remote_id: impl Into<String>) -> Self {
        Self {
            endpoint,
            peer_type,
            remote_id: remote_id.into(),
        }
    }

    pub fn peer_key(&self) -> RemotePeerKey {
        RemotePeerKey::new(
            self.endpoint.im_type,
            self.peer_type,
            self.remote_id.clone(),
        )
    }

    /// Whether BOTH attacker-controlled components (the endpoint `login_user_id` from the
    /// handshake and this chat's `remote_id`) are within the persistence size cap (see
    /// [`MAX_PERSISTABLE_KEY_COMPONENT_BYTES`]).
    pub fn within_persistable_size(&self) -> bool {
        self.endpoint.login_user_id.len() <= MAX_PERSISTABLE_KEY_COMPONENT_BYTES
            && self.remote_id.len() <= MAX_PERSISTABLE_KEY_COMPONENT_BYTES
    }
}

// ---------------------------------------------------------------------------
// Domain profile types (services-layer boundary — no serde, no protocol extras)
// ---------------------------------------------------------------------------

/// A remote user profile as seen by the services layer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteUserProfile {
    pub user_id: String,
    pub nickname: String,
    pub remark: Option<String>,
    pub avatar: Option<String>,
}

impl RemoteUserProfile {
    /// Returns the best display name: `remark` if non-empty, else `nickname`.
    pub fn display_name(&self) -> String {
        self.remark
            .as_ref()
            .filter(|remark| !remark.is_empty())
            .unwrap_or(&self.nickname)
            .clone()
    }
}

/// A remote group profile as seen by the services layer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteGroupProfile {
    pub group_id: String,
    pub group_name: String,
    pub avatar: Option<String>,
}

/// A remote group-member profile as seen by the services layer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteGroupMemberProfile {
    pub group_id: String,
    pub user_id: String,
    pub nickname: String,
    pub card: Option<String>,
    pub avatar: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::{Endpoint, ImType, PeerType, RemoteChatKey, RemotePeerKey};

    #[test]
    fn parses_endpoint() {
        let endpoint: Endpoint = "qq:10001".parse().unwrap();

        assert_eq!(endpoint.im_type, ImType::Qq);
        assert_eq!(endpoint.login_user_id, "10001");
        assert_eq!(endpoint.to_string(), "qq:10001");
    }

    #[test]
    fn remote_chat_key_derives_platform_peer_key() {
        let chat_key = RemoteChatKey::new(
            Endpoint::new(ImType::WeChat, "self"),
            PeerType::Group,
            "room@chatroom",
        );

        assert_eq!(
            chat_key.peer_key(),
            RemotePeerKey::new(ImType::WeChat, PeerType::Group, "room@chatroom")
        );
    }
}
