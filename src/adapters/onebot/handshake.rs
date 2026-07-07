use thiserror::Error;

use crate::domain::{Endpoint, ImType};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OneBotHandshakeConfig {
    bearer_token: Option<String>,
}

impl OneBotHandshakeConfig {
    pub fn without_authorization() -> Self {
        Self { bearer_token: None }
    }

    pub fn with_bearer_token(token: impl Into<String>) -> Self {
        Self {
            bearer_token: Some(token.into()),
        }
    }

    pub fn identify_endpoint(
        &self,
        headers: &OneBotHandshakeHeaders,
    ) -> Result<OneBotHandshakeIdentity, OneBotHandshakeError> {
        self.validate_authorization(headers.authorization.as_deref())?;
        let login_user_id = required_header(
            headers.x_self_id.as_deref(),
            OneBotHandshakeError::MissingSelfId,
            OneBotHandshakeError::EmptySelfId,
        )?;
        let user_agent = required_header(
            headers.user_agent.as_deref(),
            OneBotHandshakeError::MissingUserAgent,
            OneBotHandshakeError::EmptyUserAgent,
        )?;
        let im_type = infer_im_type(user_agent);

        Ok(OneBotHandshakeIdentity {
            endpoint: Endpoint::new(im_type, login_user_id),
            user_agent: user_agent.to_owned(),
        })
    }

    fn validate_authorization(&self, actual: Option<&str>) -> Result<(), OneBotHandshakeError> {
        let actual = actual.map(str::trim).filter(|value| !value.is_empty());
        let expected = self
            .bearer_token
            .as_deref()
            .map(|token| format!("Bearer {token}"));
        match (expected.as_deref(), actual) {
            (None, None) => Ok(()),
            (Some(expected), Some(actual)) if expected == actual => Ok(()),
            _ => Err(OneBotHandshakeError::Unauthorized),
        }
    }
}

impl Default for OneBotHandshakeConfig {
    fn default() -> Self {
        Self::without_authorization()
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct OneBotHandshakeHeaders {
    pub authorization: Option<String>,
    pub x_self_id: Option<String>,
    pub user_agent: Option<String>,
}

impl OneBotHandshakeHeaders {
    pub fn new(
        authorization: Option<String>,
        x_self_id: Option<String>,
        user_agent: Option<String>,
    ) -> Self {
        Self {
            authorization,
            x_self_id,
            user_agent,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OneBotHandshakeIdentity {
    pub endpoint: Endpoint,
    pub user_agent: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum OneBotHandshakeError {
    #[error("invalid OneBot authorization")]
    Unauthorized,
    #[error("missing OneBot X-Self-ID header")]
    MissingSelfId,
    #[error("empty OneBot X-Self-ID header")]
    EmptySelfId,
    #[error("missing OneBot User-Agent header")]
    MissingUserAgent,
    #[error("empty OneBot User-Agent header")]
    EmptyUserAgent,
}

fn required_header(
    value: Option<&str>,
    missing: OneBotHandshakeError,
    empty: OneBotHandshakeError,
) -> Result<&str, OneBotHandshakeError> {
    let Some(value) = value else {
        return Err(missing);
    };
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return Err(empty);
    }
    Ok(trimmed)
}

fn infer_im_type(user_agent: &str) -> ImType {
    if user_agent.starts_with("WeChat") {
        ImType::WeChat
    } else {
        ImType::Qq
    }
}

#[cfg(test)]
mod tests {
    use super::{
        OneBotHandshakeConfig, OneBotHandshakeError, OneBotHandshakeHeaders, infer_im_type,
    };
    use crate::domain::{Endpoint, ImType};

    fn headers(
        authorization: Option<&str>,
        x_self_id: Option<&str>,
        user_agent: Option<&str>,
    ) -> OneBotHandshakeHeaders {
        OneBotHandshakeHeaders::new(
            authorization.map(str::to_owned),
            x_self_id.map(str::to_owned),
            user_agent.map(str::to_owned),
        )
    }

    #[test]
    fn identifies_qq_endpoint_from_llonebot_user_agent() {
        let config = OneBotHandshakeConfig::with_bearer_token("secret");

        let identity = config
            .identify_endpoint(&headers(
                Some("Bearer secret"),
                Some("10001"),
                Some("LLOneBot/4.0.0"),
            ))
            .unwrap();

        assert_eq!(identity.endpoint, Endpoint::new(ImType::Qq, "10001"));
        assert_eq!(identity.user_agent, "LLOneBot/4.0.0");
    }

    #[test]
    fn identifies_wechat_endpoint_from_wechat_user_agent() {
        let config = OneBotHandshakeConfig::without_authorization();

        let identity = config
            .identify_endpoint(&headers(None, Some("wxid_self"), Some("WeChat/1.0")))
            .unwrap();

        assert_eq!(
            identity.endpoint,
            Endpoint::new(ImType::WeChat, "wxid_self")
        );
    }

    #[test]
    fn rejects_missing_or_wrong_authorization_when_token_is_configured() {
        let config = OneBotHandshakeConfig::with_bearer_token("secret");

        let missing = config
            .identify_endpoint(&headers(None, Some("10001"), Some("LLOneBot/4.0.0")))
            .unwrap_err();
        let wrong = config
            .identify_endpoint(&headers(
                Some("Bearer wrong"),
                Some("10001"),
                Some("LLOneBot/4.0.0"),
            ))
            .unwrap_err();

        assert_eq!(missing, OneBotHandshakeError::Unauthorized);
        assert_eq!(wrong, OneBotHandshakeError::Unauthorized);
    }

    #[test]
    fn rejects_unexpected_authorization_when_token_is_not_configured() {
        let config = OneBotHandshakeConfig::without_authorization();

        let error = config
            .identify_endpoint(&headers(
                Some("Bearer secret"),
                Some("10001"),
                Some("LLOneBot/4.0.0"),
            ))
            .unwrap_err();

        assert_eq!(error, OneBotHandshakeError::Unauthorized);
    }

    #[test]
    fn trims_required_header_values() {
        let config = OneBotHandshakeConfig::with_bearer_token("secret");

        let identity = config
            .identify_endpoint(&headers(
                Some("  Bearer secret  "),
                Some(" 10001 "),
                Some(" LLOneBot/4.0.0 "),
            ))
            .unwrap();

        assert_eq!(identity.endpoint, Endpoint::new(ImType::Qq, "10001"));
        assert_eq!(identity.user_agent, "LLOneBot/4.0.0");
    }

    #[test]
    fn rejects_missing_and_empty_identity_headers() {
        let config = OneBotHandshakeConfig::without_authorization();

        assert_eq!(
            config
                .identify_endpoint(&headers(None, None, Some("LLOneBot/4.0.0")))
                .unwrap_err(),
            OneBotHandshakeError::MissingSelfId
        );
        assert_eq!(
            config
                .identify_endpoint(&headers(None, Some(""), Some("LLOneBot/4.0.0")))
                .unwrap_err(),
            OneBotHandshakeError::EmptySelfId
        );
        assert_eq!(
            config
                .identify_endpoint(&headers(None, Some("10001"), None))
                .unwrap_err(),
            OneBotHandshakeError::MissingUserAgent
        );
        assert_eq!(
            config
                .identify_endpoint(&headers(None, Some("10001"), Some(" ")))
                .unwrap_err(),
            OneBotHandshakeError::EmptyUserAgent
        );
    }

    #[test]
    fn unknown_user_agent_defaults_to_qq_for_legacy_compatibility() {
        assert_eq!(infer_im_type("UnknownOneBot/1.0"), ImType::Qq);
    }
}
