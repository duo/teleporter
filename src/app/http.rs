use std::future::Future;
use std::net::{Ipv4Addr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;

use axum::Json;
use axum::Router;
use axum::extract::State;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use tokio::net::TcpListener;

use crate::adapters::onebot::{
    DEFAULT_ONEBOT_MEDIA_MAX_DOWNLOAD_BYTES, DEFAULT_ONEBOT_MEDIA_NOT_READY_MAX_WAIT,
    OneBotAxumState, OneBotEndpointClient, OneBotEndpointRegistry, OneBotHandshakeConfig,
    OneBotOutboundWireBudget, OneBotWsLimits, OverloadCounters, onebot_ws_router_with_hooks,
    onebot_ws_router_with_lifecycle,
};
use crate::app::{BridgeTransportApp, OneBotConnectHook, OneBotLifecycleSink};

pub const HEALTH_PATH: &str = "/health";
/// Read-only endpoint exposing the server-wide [`OverloadCounters`] snapshot as JSON, so an
/// operator can scrape production overload (lane saturation vs dispatch errors, channel drops)
/// instead of grepping logs.
pub const STATUS_PATH: &str = "/status";
pub const DEFAULT_ONEBOT_CALL_TIMEOUT: Duration = Duration::from_secs(30);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BridgeHttpConfig {
    pub bind_addr: SocketAddr,
    pub onebot: OneBotHttpConfig,
}

impl BridgeHttpConfig {
    pub fn new(bind_addr: SocketAddr) -> Self {
        Self {
            bind_addr,
            onebot: OneBotHttpConfig::default(),
        }
    }

    pub fn localhost(port: u16) -> Self {
        Self::new(SocketAddr::from((Ipv4Addr::LOCALHOST, port)))
    }

    pub fn with_onebot_bearer_token(mut self, token: impl Into<String>) -> Self {
        self.onebot.bearer_token = Some(token.into());
        self
    }

    pub fn with_onebot_call_timeout(mut self, timeout: Duration) -> Self {
        self.onebot.call_timeout = timeout;
        self
    }

    pub fn with_onebot_ws_limits(mut self, ws_limits: OneBotWsLimits) -> Self {
        self.onebot.ws_limits = ws_limits;
        self
    }

    pub fn with_onebot_media_max_download_bytes(mut self, max_bytes: usize) -> Self {
        self.onebot.media_max_download_bytes = max_bytes;
        self
    }

    pub fn with_onebot_media_not_ready_max_wait(mut self, max_wait: Duration) -> Self {
        self.onebot.media_not_ready_max_wait = max_wait;
        self
    }

    pub fn with_onebot_outbound_wire_budget(mut self, budget: OneBotOutboundWireBudget) -> Self {
        self.onebot.outbound_wire_budget = budget;
        self
    }

    pub async fn bind_listener(&self) -> std::io::Result<TcpListener> {
        bind_bridge_http(self.bind_addr).await
    }

    pub fn onebot_state<A>(
        &self,
        registry: OneBotEndpointRegistry<OneBotEndpointClient>,
        app: A,
    ) -> OneBotAxumState<A> {
        OneBotAxumState::new(self.onebot.acceptor(), registry, app)
            .with_ws_limits(self.onebot.ws_limits)
    }

    pub fn onebot_state_with_lifecycle<A, L>(
        &self,
        registry: OneBotEndpointRegistry<OneBotEndpointClient>,
        app: A,
        lifecycle: L,
    ) -> OneBotAxumState<A, L>
    where
        L: OneBotLifecycleSink,
    {
        OneBotAxumState::with_lifecycle(self.onebot.acceptor(), registry, app, lifecycle)
            .with_ws_limits(self.onebot.ws_limits)
    }

    pub fn onebot_state_with_hooks<A, L, H>(
        &self,
        registry: OneBotEndpointRegistry<OneBotEndpointClient>,
        app: A,
        lifecycle: L,
        connect_hook: H,
    ) -> OneBotAxumState<A, L, H>
    where
        L: OneBotLifecycleSink,
        H: OneBotConnectHook<OneBotEndpointClient>,
    {
        OneBotAxumState::with_hooks(
            self.onebot.acceptor(),
            registry,
            app,
            lifecycle,
            connect_hook,
        )
        .with_ws_limits(self.onebot.ws_limits)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OneBotHttpConfig {
    pub bearer_token: Option<String>,
    pub call_timeout: Duration,
    /// Inbound WS frame/message size caps for accepted OneBot reverse-WS connections.
    pub ws_limits: OneBotWsLimits,
    /// Max DECODED bytes for an inbound (remote -> Telegram) OneBot media download.
    pub media_max_download_bytes: usize,
    /// Total wait budget for the media-not-ready retry loop (a get_* response still caching on the
    /// peer side); bounds the chat lane's worst-case stall on such a media.
    pub media_not_ready_max_wait: Duration,
    /// Outbound serialized JSON frame cap (Telegram→OneBot). Inline raw cap and the default
    /// Telegram download cap are derived from this.
    pub outbound_wire_budget: OneBotOutboundWireBudget,
}

impl OneBotHttpConfig {
    pub fn acceptor(&self) -> crate::app::OneBotEndpointAcceptor {
        let handshake = match &self.bearer_token {
            Some(token) => OneBotHandshakeConfig::with_bearer_token(token.clone()),
            None => OneBotHandshakeConfig::without_authorization(),
        };
        crate::app::OneBotEndpointAcceptor::new(handshake, self.call_timeout)
            .with_outbound_wire_budget(self.outbound_wire_budget)
    }
}

impl Default for OneBotHttpConfig {
    fn default() -> Self {
        Self {
            bearer_token: None,
            call_timeout: DEFAULT_ONEBOT_CALL_TIMEOUT,
            ws_limits: OneBotWsLimits::default(),
            media_max_download_bytes: DEFAULT_ONEBOT_MEDIA_MAX_DOWNLOAD_BYTES,
            media_not_ready_max_wait: DEFAULT_ONEBOT_MEDIA_NOT_READY_MAX_WAIT,
            outbound_wire_budget: OneBotOutboundWireBudget::default(),
        }
    }
}

pub fn bridge_http_router<A, L>(onebot: OneBotAxumState<A, L>) -> Router
where
    A: BridgeTransportApp + Clone + Send + Sync + 'static,
    A::Outcome: Send + 'static,
    A::Error: Send + 'static,
    L: OneBotLifecycleSink + Clone + Send + Sync + 'static,
{
    Router::new()
        .route(HEALTH_PATH, get(health))
        .merge(status_router(onebot.overload_counters()))
        .merge(onebot_ws_router_with_lifecycle::<A, L>().with_state(onebot))
}

pub fn bridge_http_router_with_hooks<A, L, H>(onebot: OneBotAxumState<A, L, H>) -> Router
where
    A: BridgeTransportApp + Clone + Send + Sync + 'static,
    A::Outcome: Send + 'static,
    A::Error: Send + 'static,
    L: OneBotLifecycleSink + Clone + Send + Sync + 'static,
    H: OneBotConnectHook<OneBotEndpointClient> + Clone + Send + Sync + 'static,
{
    Router::new()
        .route(HEALTH_PATH, get(health))
        .merge(status_router(onebot.overload_counters()))
        .merge(onebot_ws_router_with_hooks::<A, L, H>().with_state(onebot))
}

pub async fn health() -> Response {
    (StatusCode::OK, "ok").into_response()
}

/// A standalone sub-router (its own `Arc<OverloadCounters>` state, merged into the bridge router)
/// serving the read-only overload snapshot as JSON.
fn status_router(overload: Arc<OverloadCounters>) -> Router {
    Router::new()
        .route(STATUS_PATH, get(overload_status))
        .with_state(overload)
}

async fn overload_status(State(overload): State<Arc<OverloadCounters>>) -> Response {
    (StatusCode::OK, Json(overload.snapshot())).into_response()
}

pub async fn serve_bridge_http<S>(
    listener: TcpListener,
    router: Router,
    shutdown: S,
) -> std::io::Result<()>
where
    S: Future<Output = ()> + Send + 'static,
{
    axum::serve(listener, router)
        .with_graceful_shutdown(shutdown)
        .await
}

pub async fn bind_bridge_http(addr: SocketAddr) -> std::io::Result<TcpListener> {
    TcpListener::bind(addr).await
}

#[cfg(test)]
mod tests {
    use axum::body::Body;
    use axum::http::{Request, StatusCode};
    use axum::response::IntoResponse;
    use tower::ServiceExt;

    use super::{
        BridgeHttpConfig, DEFAULT_ONEBOT_CALL_TIMEOUT, HEALTH_PATH, bind_bridge_http,
        bridge_http_router, health, serve_bridge_http,
    };
    use crate::adapters::onebot::{
        ONEBOT_WS_PATH, OneBotAxumState, OneBotEndpointClient, OneBotEndpointRegistry,
        OneBotPipelineInput,
    };
    use crate::adapters::telegram::TelegramPipelineInput;
    use crate::app::{BridgeTransportApp, TransportFuture};

    #[derive(Clone)]
    struct FakeApp;

    impl BridgeTransportApp for FakeApp {
        type Outcome = ();
        type Error = std::convert::Infallible;

        fn handle_onebot_input<'a>(
            &'a self,
            _input: OneBotPipelineInput,
        ) -> TransportFuture<'a, Self::Outcome, Self::Error> {
            Box::pin(async { Ok(()) })
        }

        fn handle_telegram_input<'a>(
            &'a self,
            _input: TelegramPipelineInput,
        ) -> TransportFuture<'a, Self::Outcome, Self::Error> {
            Box::pin(async { Ok(()) })
        }

        fn dispatch_onebot_input<'a>(
            &'a self,
            input: OneBotPipelineInput,
        ) -> TransportFuture<'a, (), Self::Error> {
            Box::pin(async move { self.handle_onebot_input(input).await.map(|_| ()) })
        }
    }

    fn onebot_state() -> OneBotAxumState<FakeApp> {
        BridgeHttpConfig::localhost(0).onebot_state(
            OneBotEndpointRegistry::<OneBotEndpointClient>::new(),
            FakeApp,
        )
    }

    #[tokio::test]
    async fn health_returns_ok() {
        let response = health().await.into_response();

        assert_eq!(response.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn bridge_http_router_serves_health_without_binding_socket() {
        let request = Request::builder()
            .uri(HEALTH_PATH)
            .body(Body::empty())
            .unwrap();

        let response = bridge_http_router(onebot_state())
            .oneshot(request)
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn bridge_http_router_serves_overload_status_as_json() {
        use super::STATUS_PATH;

        let request = Request::builder()
            .uri(STATUS_PATH)
            .body(Body::empty())
            .unwrap();

        let response = bridge_http_router(onebot_state())
            .oneshot(request)
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let json: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        // Fresh server: every drop counter is present and zero.
        assert_eq!(json["event_channel_saturated"], 0);
        assert_eq!(json["event_channel_closed"], 0);
        assert_eq!(json["router_lane_saturated"], 0);
        assert_eq!(json["router_dispatch_error"], 0);
    }

    #[tokio::test]
    async fn bridge_http_router_exposes_onebot_ws_route_without_binding_socket() {
        let request = Request::builder()
            .uri(ONEBOT_WS_PATH)
            .body(Body::empty())
            .unwrap();

        let response = bridge_http_router(onebot_state())
            .oneshot(request)
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn http_config_builds_onebot_acceptor_and_keeps_registry_external() {
        let registry = OneBotEndpointRegistry::<OneBotEndpointClient>::new();
        let config = BridgeHttpConfig::localhost(7000)
            .with_onebot_bearer_token("secret")
            .with_onebot_call_timeout(std::time::Duration::from_secs(5));

        let state = config.onebot_state(registry.clone(), FakeApp);

        assert_eq!(config.bind_addr.to_string(), "127.0.0.1:7000");
        assert_eq!(
            config.onebot.call_timeout,
            std::time::Duration::from_secs(5)
        );
        assert_eq!(state.registry().len().await, registry.len().await);
        assert_eq!(
            state.acceptor().call_timeout(),
            std::time::Duration::from_secs(5)
        );
    }

    #[test]
    fn http_config_defaults_to_localhost_without_onebot_authorization() {
        let config = BridgeHttpConfig::localhost(0);

        assert_eq!(config.bind_addr.ip(), std::net::Ipv4Addr::LOCALHOST);
        assert_eq!(config.onebot.bearer_token, None);
        assert_eq!(config.onebot.call_timeout, DEFAULT_ONEBOT_CALL_TIMEOUT);
    }

    #[tokio::test]
    #[ignore = "requires binding a local TCP listener"]
    async fn serve_bridge_http_accepts_external_listener_and_shutdown() {
        let listener = bind_bridge_http(BridgeHttpConfig::localhost(0).bind_addr)
            .await
            .unwrap();

        serve_bridge_http(listener, bridge_http_router(onebot_state()), async {})
            .await
            .unwrap();
    }
}
