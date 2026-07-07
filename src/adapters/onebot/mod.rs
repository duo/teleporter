pub mod axum;
pub mod connection;
mod emoji;
pub mod endpoint;
pub mod enrich;
pub mod handshake;
pub mod normalize;
pub mod overload;
pub mod pipeline;
pub mod protocol;
pub mod sender;

#[cfg(test)]
mod ws_integration_tests;

pub use axum::{
    DEFAULT_WS_MAX_FRAME_BYTES, DEFAULT_WS_MAX_MESSAGE_BYTES, ONEBOT_WS_PATH, OneBotAxumRejection,
    OneBotAxumState, OneBotWsLimits, axum_message_to_onebot,
    onebot_handshake_headers_from_header_map, onebot_ws_handler, onebot_ws_handler_with_hooks,
    onebot_ws_handler_with_lifecycle, onebot_ws_router, onebot_ws_router_with_hooks,
    onebot_ws_router_with_lifecycle, run_onebot_websocket, run_onebot_websocket_with_hooks,
    run_onebot_websocket_with_lifecycle,
};
pub use connection::{
    OneBotEndpointParts, OneBotEndpointRegistration, OneBotEndpointRegistry, OneBotTextFrameSink,
    OneBotWireFrame,
};
pub use endpoint::{
    ConnectionCommand, EndpointBudgets, EndpointCallError, EndpointClientError, EndpointClosed,
    EndpointHandleError, EndpointIncoming, ONEBOT_MAX_INLINE_RAW_BYTES,
    ONEBOT_MAX_WIRE_FRAME_BYTES, OneBotEndpointClient, OneBotEndpointCore,
    OneBotOutboundWireBudget, OneBotWireSendError, PendingCalls, PendingResult, classify_text,
};
pub use enrich::{
    DEFAULT_ONEBOT_MEDIA_MAX_DOWNLOAD_BYTES, DEFAULT_ONEBOT_MEDIA_NOT_READY_MAX_WAIT,
    NoOpMediaClient, OneBotForwardClient, OneBotForwardClientError, OneBotForwardMsgClient,
    OneBotGroupMemberClient, OneBotGroupMemberClientError, OneBotGroupMemberInfoClient,
    OneBotMediaClient, OneBotMediaClientError, OneBotMediaDownloader, OneBotMediaFileClient,
    OneBotMessageEnricher,
};
pub use handshake::{
    OneBotHandshakeConfig, OneBotHandshakeError, OneBotHandshakeHeaders, OneBotHandshakeIdentity,
};
pub use normalize::{
    NormalizedOneBotInput, OneBotNormalizeError, OneBotNormalizeIgnored, OneBotNormalizer,
};
pub use overload::{OverloadCounters, OverloadCountersSnapshot, RouterDropReason};
pub use pipeline::{
    OneBotPipelineIgnored, OneBotPipelineIngress, OneBotPipelineIngressError, OneBotPipelineInput,
};
pub use sender::{
    OneBotActionSender, OneBotSendActionBuilder, OneBotSendBuildError, OneBotSendError,
    OneBotSendFailurePhase, OneBotSendMsgClient,
};

/// Dedicated log target for the OPTIONAL raw-frame trace of the OneBot WebSocket wire (both
/// directions). Kept separate from `teleporter=debug` (which stays CONTENT-FREE by design — see
/// `normalize::log_message_ingest`) so raw payloads are strictly opt-in. Enable by adding
/// `onebot_wire=debug` to the `[logging] level` string, e.g.
/// `level = "info, teleporter=debug, onebot_wire=debug"`.
pub(crate) const WIRE_LOG_TARGET: &str = "onebot_wire";

/// Max characters of a single wire frame written to [`WIRE_LOG_TARGET`]. Inbound frames can be
/// hundreds of MB (inline `base64://` media), so the log is bounded to keep lines sane.
const WIRE_LOG_MAX_CHARS: usize = 4096;

/// Trace one raw OneBot wire frame (`direction` = `"recv"` or `"send"`) at [`WIRE_LOG_TARGET`].
///
/// WARNING: logs full message CONTENT (text + inline media up to the frame cap), so it is OFF by
/// default and each frame is truncated to [`WIRE_LOG_MAX_CHARS`]. The `log_enabled!` guard makes it
/// zero-cost when the target is disabled — important because the inbound side sits on the hot demux
/// path (every frame).
pub(crate) fn log_wire_frame(direction: &str, raw: &str) {
    if !log::log_enabled!(target: WIRE_LOG_TARGET, log::Level::Debug) {
        return;
    }
    match truncate_for_wire_log(raw) {
        (shown, true) => log::debug!(
            target: WIRE_LOG_TARGET,
            "onebot wire {direction} ({} bytes, truncated to {} chars): {shown}",
            raw.len(),
            WIRE_LOG_MAX_CHARS,
        ),
        (shown, false) => log::debug!(target: WIRE_LOG_TARGET, "onebot wire {direction}: {shown}"),
    }
}

/// The first [`WIRE_LOG_MAX_CHARS`] characters of `raw` at a UTF-8 boundary, plus whether it was
/// truncated. O(WIRE_LOG_MAX_CHARS), not O(len) — it never scans a whole multi-hundred-MB frame.
fn truncate_for_wire_log(raw: &str) -> (&str, bool) {
    match raw.char_indices().nth(WIRE_LOG_MAX_CHARS) {
        Some((byte_idx, _)) => (&raw[..byte_idx], true),
        None => (raw, false),
    }
}

#[cfg(test)]
mod wire_log_tests {
    use super::{WIRE_LOG_MAX_CHARS, truncate_for_wire_log};

    #[test]
    fn short_frame_is_not_truncated() {
        let raw = r#"{"post_type":"message","message":"hi"}"#;
        assert_eq!(truncate_for_wire_log(raw), (raw, false));
    }

    #[test]
    fn long_frame_is_truncated_at_a_char_boundary() {
        // A multi-byte char sitting right at the cap must not be split mid-byte.
        let raw = "中".repeat(WIRE_LOG_MAX_CHARS + 100);
        let (shown, truncated) = truncate_for_wire_log(&raw);
        assert!(truncated);
        assert_eq!(shown.chars().count(), WIRE_LOG_MAX_CHARS);
        assert!(raw.starts_with(shown));
    }
}
