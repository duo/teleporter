//! End-to-end integration tests for the assembled OneBot `ConnectionActor` loop over a *real* axum
//! WebSocket + a real `tokio-tungstenite` client.
//!
//! The unit tests cover each arm of the five-arm `select!` in isolation (command application,
//! pending resolution, router draining, shutdown wiring). This suite exercises the whole loop
//! against a live socket — the end-to-end WebSocket interaction that the unit tests cannot cover
//! (docs/actor-runtime.md §6.1):
//!
//! * an inbound event flows read-loop -> classify -> router -> app without blocking the loop;
//! * an outbound API call's frame is written, and its response is demultiplexed back to the caller
//!   on the same connection actor without deadlock (the §6.1 invariant);
//! * runtime shutdown breaks a live, upgraded socket and closes it (the §4.6 path);
//! * the C1 same-connection media round trip (`c1_*` tests below): an inbound media event
//!   dispatched through a REAL `BridgeApp` makes the enricher issue `get_image` back on the very
//!   connection that delivered the event, and the demux loop resolves it while that pipeline job
//!   is parked — the same-connection deadlock topology, also exercised by the manual live test
//!   (LIVE-TEST.md §5/§7).

use std::convert::Infallible;
use std::future::Future;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use base64::Engine as _;
use base64::prelude::BASE64_STANDARD;
use futures_util::{SinkExt, StreamExt};
use tokio::net::TcpListener;
use tokio::sync::mpsc;
use tokio::time::timeout;
use tokio_tungstenite::tungstenite::Message as ClientMessage;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_util::sync::CancellationToken;

use crate::adapters::onebot::protocol::{SendMessageType, SendMsg};
use crate::adapters::onebot::{
    DEFAULT_ONEBOT_MEDIA_MAX_DOWNLOAD_BYTES, DEFAULT_ONEBOT_MEDIA_NOT_READY_MAX_WAIT,
    OneBotAxumState, OneBotEndpointClient, OneBotEndpointRegistry, OneBotHandshakeConfig,
    OneBotMediaDownloader, OneBotMessageEnricher, OneBotPipelineInput, OneBotSendMsgClient,
    OneBotWsLimits, onebot_ws_router,
};
use crate::adapters::telegram::{
    TelegramControlDeliveryError, TelegramControlSendClient, TelegramControlSendRequest,
};
use crate::app::{
    BridgeApp, BridgeAppComponents, BridgeTransportApp, IgnoreDiagnosticSink, IgnoreNotifySink,
    OneBotEndpointAcceptor, TelegramControlParser, TransportFuture,
};
use crate::delivery::{DeliveryLaneManager, TelegramDeliveryError, TelegramSender};
use crate::domain::{
    Endpoint, MediaSource, PeerType, RemoteChatKey, RemotePeerKey, RenderItem, TelegramChatRef,
    TelegramDeliveryTarget, TelegramMediaInput, TelegramMessageRef, TelegramRenderMessage,
    TelegramRenderTarget,
};
use crate::pipelines::{
    ArchiveTopicCreator, CreateArchiveTopicRequest, RemoteToTelegramResolveError,
};
use crate::services::{
    ChainedResolvedMessageEnricher, NoopResolvedMessageEnricher, NoopResolvedMessagePolicy,
    OneBotProfileLookupEnricher, ResolvedMessageEnricher, SsrfPolicy, UnavailableCustomEmojiPurger,
    UnavailableCustomEmojiSetVerifier, UnavailableEndpointProfileRefreshRunner,
};
use crate::store::SqliteStore;

/// The per-call timeout the acceptor stamps on every endpoint client it mints for a connection.
const OUTBOUND_CALL_TIMEOUT: Duration = Duration::from_secs(5);

/// A minimal [`BridgeTransportApp`] that records every dispatched OneBot input onto a channel so a
/// test can observe what reached the app from the live read loop.
#[derive(Clone)]
struct RecordingApp {
    dispatched: mpsc::UnboundedSender<OneBotPipelineInput>,
}

impl BridgeTransportApp for RecordingApp {
    type Outcome = ();
    type Error = Infallible;

    fn handle_onebot_input<'a>(
        &'a self,
        input: OneBotPipelineInput,
    ) -> TransportFuture<'a, Self::Outcome, Self::Error> {
        let dispatched = self.dispatched.clone();
        Box::pin(async move {
            let _ = dispatched.send(input);
            Ok(())
        })
    }

    fn handle_telegram_input<'a>(
        &'a self,
        _input: crate::adapters::telegram::TelegramPipelineInput,
    ) -> TransportFuture<'a, Self::Outcome, Self::Error> {
        Box::pin(async { Ok(()) })
    }

    fn dispatch_onebot_input<'a>(
        &'a self,
        input: OneBotPipelineInput,
    ) -> TransportFuture<'a, (), Self::Error> {
        let dispatched = self.dispatched.clone();
        Box::pin(async move {
            let _ = dispatched.send(input);
            Ok(())
        })
    }
}

struct TestServer {
    addr: SocketAddr,
    registry: OneBotEndpointRegistry<OneBotEndpointClient>,
    shutdown: CancellationToken,
    dispatched: mpsc::UnboundedReceiver<OneBotPipelineInput>,
    handle: tokio::task::JoinHandle<()>,
}

/// A served OneBot WS router for an arbitrary transport app (the app-agnostic core of
/// [`TestServer`], reused by the C1 suite to serve a real `BridgeApp`).
struct WsServer {
    addr: SocketAddr,
    registry: OneBotEndpointRegistry<OneBotEndpointClient>,
    shutdown: CancellationToken,
    handle: tokio::task::JoinHandle<()>,
}

/// Serve the OneBot WS router on an ephemeral port with a no-auth handshake, registering
/// connections into the given (shared) registry and dispatching inputs to the given app.
async fn spawn_server_with_app<App>(
    registry: OneBotEndpointRegistry<OneBotEndpointClient>,
    app: App,
) -> WsServer
where
    App: BridgeTransportApp + Clone + Send + Sync + 'static,
    App::Outcome: Send + 'static,
    App::Error: Send + 'static,
{
    let acceptor = OneBotEndpointAcceptor::new(
        OneBotHandshakeConfig::without_authorization(),
        OUTBOUND_CALL_TIMEOUT,
    );
    let shutdown = CancellationToken::new();
    let state =
        OneBotAxumState::new(acceptor, registry.clone(), app).with_shutdown_token(shutdown.clone());
    let router = onebot_ws_router::<App>().with_state(state);

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server_shutdown = shutdown.clone();
    let handle = tokio::spawn(async move {
        axum::serve(listener, router)
            .with_graceful_shutdown(async move { server_shutdown.cancelled().await })
            .await
            .unwrap();
    });

    WsServer {
        addr,
        registry,
        shutdown,
        handle,
    }
}

/// Serve the OneBot WS router on an ephemeral port with a recording app and a no-auth handshake.
async fn spawn_server() -> TestServer {
    let (dispatched_tx, dispatched_rx) = mpsc::unbounded_channel();
    let app = RecordingApp {
        dispatched: dispatched_tx,
    };
    let server = spawn_server_with_app(OneBotEndpointRegistry::new(), app).await;

    TestServer {
        addr: server.addr,
        registry: server.registry,
        shutdown: server.shutdown,
        dispatched: dispatched_rx,
        handle: server.handle,
    }
}

type ClientStream =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

/// Open a real WebSocket client to the server's `/onebot/ws`, sending the handshake headers an
/// OneBot implementation would (`x-self-id` + a recognised `user-agent`).
async fn connect_client(addr: SocketAddr) -> ClientStream {
    let mut request = format!("ws://{addr}/onebot/ws")
        .into_client_request()
        .unwrap();
    request
        .headers_mut()
        .insert("x-self-id", "10001".parse().unwrap());
    request
        .headers_mut()
        .insert("user-agent", "LLOneBot/4.0.0".parse().unwrap());
    let (stream, _response) = tokio_tungstenite::connect_async(request).await.unwrap();
    stream
}

/// Wait until the connection has registered itself in the registry (its demux loop is running and
/// servicing the command mailbox) and return its endpoint.
async fn wait_for_registration(
    registry: &OneBotEndpointRegistry<OneBotEndpointClient>,
) -> Endpoint {
    for _ in 0..200 {
        if let Some(endpoint) = registry.list_endpoints().await.into_iter().next() {
            return endpoint;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("OneBot endpoint never registered");
}

/// Read the next text frame from the client, skipping ping/pong control frames.
async fn next_text(ws: &mut ClientStream) -> String {
    loop {
        match timeout(Duration::from_secs(2), ws.next())
            .await
            .expect("timed out waiting for a websocket frame")
        {
            Some(Ok(ClientMessage::Text(text))) => return text.to_string(),
            Some(Ok(ClientMessage::Ping(_))) | Some(Ok(ClientMessage::Pong(_))) => continue,
            other => panic!("expected a text frame, got {other:?}"),
        }
    }
}

fn group_send_msg() -> SendMsg {
    SendMsg {
        message_type: Some(SendMessageType::Group),
        user_id: None,
        group_id: Some("42".to_owned()),
        message: Vec::new(),
        auto_escape: false,
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn inbound_event_reaches_the_app_over_a_real_websocket() {
    let mut server = spawn_server().await;
    let mut ws = connect_client(server.addr).await;
    wait_for_registration(&server.registry).await;

    let event = serde_json::json!({
        "post_type": "message",
        "time": 1_710_000_000,
        "self_id": 10001,
        "message_type": "group",
        "sub_type": "normal",
        "message_id": 901,
        "group_id": 42,
        "user_id": 12345,
        "message": [{ "type": "text", "data": { "text": "hello" } }]
    })
    .to_string();
    ws.send(ClientMessage::Text(event.into())).await.unwrap();

    // The read loop classified the frame and the Router drained it to the app — off the loop, over a
    // real socket. We only assert that an input arrived (the path is unblocked); its exact shape is
    // covered by the classify/normalize unit tests.
    let dispatched = timeout(Duration::from_secs(2), server.dispatched.recv())
        .await
        .expect("an inbound event should reach the app")
        .expect("the dispatched channel should stay open");
    assert!(
        !matches!(dispatched, OneBotPipelineInput::Ignored(_)),
        "a well-formed group message must not be classified as Ignored",
    );

    server.shutdown.cancel();
    let _ = server.handle.await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn outbound_call_resolves_via_response_demux_over_a_real_websocket() {
    let server = spawn_server().await;
    let mut ws = connect_client(server.addr).await;
    let endpoint = wait_for_registration(&server.registry).await;

    // Issue an outbound API call on the registered connection. It parks awaiting its response, which
    // can only resolve if the demux loop reads the reply frame off the socket and matches the echo —
    // the §6.1 no-deadlock invariant, end to end.
    let client = server
        .registry
        .sender_for_endpoint(&endpoint)
        .await
        .expect("registered endpoint has a sender")
        .client()
        .clone();
    let call = tokio::spawn(async move { client.send_msg(group_send_msg()).await });

    // The actor wrote the action frame to the socket; read it and reply with a matching echo.
    let frame = next_text(&mut ws).await;
    let action: serde_json::Value = serde_json::from_str(&frame).unwrap();
    let echo = action["echo"]
        .as_str()
        .expect("an outbound action frame carries an echo")
        .to_owned();
    let response = serde_json::json!({
        "status": "ok",
        "retcode": 0,
        "data": { "message_id": 900 },
        "echo": echo,
    })
    .to_string();
    ws.send(ClientMessage::Text(response.into())).await.unwrap();

    let result = timeout(Duration::from_secs(2), call)
        .await
        .expect("the outbound call should resolve once its response is demultiplexed")
        .expect("the call task should not panic");
    assert!(
        result.is_ok(),
        "the demultiplexed OK response should resolve the call: {result:?}",
    );

    server.shutdown.cancel();
    let _ = server.handle.await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn command_and_inbound_events_both_make_progress() {
    // Regression for the demux fairness rotation: with an outbound call in the
    // command arm AND a stream of inbound events in the receiver arm both ready, neither starves —
    // the call resolves AND every event reaches the app.
    let mut server = spawn_server().await;
    let mut ws = connect_client(server.addr).await;
    let endpoint = wait_for_registration(&server.registry).await;

    // Flood the inbound arm with several events...
    for id in 0..3u32 {
        let event = serde_json::json!({
            "post_type": "message",
            "time": 1_710_000_000,
            "self_id": 10001,
            "message_type": "group",
            "sub_type": "normal",
            "message_id": 900 + id,
            "group_id": 42,
            "user_id": 12345,
            "message": [{ "type": "text", "data": { "text": "hi" } }]
        })
        .to_string();
        ws.send(ClientMessage::Text(event.into())).await.unwrap();
    }

    // ...while issuing an outbound call on the command arm.
    let client = server
        .registry
        .sender_for_endpoint(&endpoint)
        .await
        .expect("registered endpoint has a sender")
        .client()
        .clone();
    let call = tokio::spawn(async move { client.send_msg(group_send_msg()).await });

    // The command arm wrote the action frame even with inbound events streaming; reply to it.
    let frame = next_text(&mut ws).await;
    let action: serde_json::Value = serde_json::from_str(&frame).unwrap();
    let echo = action["echo"]
        .as_str()
        .expect("an outbound action frame carries an echo")
        .to_owned();
    let response = serde_json::json!({
        "status": "ok",
        "retcode": 0,
        "data": { "message_id": 900 },
        "echo": echo,
    })
    .to_string();
    ws.send(ClientMessage::Text(response.into())).await.unwrap();

    // The command made progress: the call resolves.
    let result = timeout(Duration::from_secs(2), call)
        .await
        .expect("the outbound call should resolve while inbound events stream")
        .expect("the call task should not panic");
    assert!(result.is_ok(), "the call should resolve: {result:?}");

    // The inbound arm also made progress: all three events reached the app (neither arm starved).
    let mut received = 0;
    for _ in 0..3 {
        let dispatched = timeout(Duration::from_secs(2), server.dispatched.recv())
            .await
            .expect("each inbound event should reach the app while a command is in flight")
            .expect("the dispatched channel should stay open");
        if !matches!(dispatched, OneBotPipelineInput::Ignored(_)) {
            received += 1;
        }
    }
    assert_eq!(
        received, 3,
        "all inbound events must be dispatched even with an outbound command in flight",
    );

    server.shutdown.cancel();
    let _ = server.handle.await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reconnect_retires_the_replaced_connection_actor() {
    // Regression: a second connection for the same endpoint replaces the first in
    // the registry, dropping the old connection's sole command_tx so its command_rx closes. The old
    // handler must observe Command(None) and exit promptly (close its socket) instead of busy-
    // spinning forever on the always-ready closed mailbox while the old peer stays silent.
    let server = spawn_server().await;
    let mut old = connect_client(server.addr).await;
    wait_for_registration(&server.registry).await;

    // A second connection with the same self-id replaces the first in the registry.
    let _new = connect_client(server.addr).await;

    // The old, silent connection's actor must retire promptly — its socket closes.
    let mut closed = false;
    for _ in 0..200 {
        match timeout(Duration::from_secs(2), old.next()).await.expect(
            "timed out waiting for the replaced socket to close — old actor likely spinning",
        ) {
            None | Some(Ok(ClientMessage::Close(_))) | Some(Err(_)) => {
                closed = true;
                break;
            }
            Some(Ok(_)) => continue,
        }
    }
    assert!(
        closed,
        "a reconnect-replaced connection's old actor must retire instead of busy-spinning",
    );

    server.shutdown.cancel();
    let _ = server.handle.await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reconnect_retires_actor_even_with_a_retained_client_clone() {
    // Regression: refcounting alone (`Command(None) -> break`) does NOT retire the
    // old actor when a client clone (e.g. a connect-hook's background refresh, or an in-flight
    // pipeline) outlives the reconnect. The explicit retire token must retire the superseded actor
    // regardless, AND a retained old clone's send_msg must not write any frame to the old socket.
    let server = spawn_server().await;
    let mut old = connect_client(server.addr).await;
    let endpoint = wait_for_registration(&server.registry).await;

    // Retain a clone of the OLD connection's client — keeps its command_tx alive past the reconnect.
    let old_client = server
        .registry
        .sender_for_endpoint(&endpoint)
        .await
        .expect("registered endpoint has a sender")
        .client()
        .clone();

    // Reconnect: a second connection for the same endpoint replaces the first, firing its retire
    // token even though `old_client` still holds a command_tx clone.
    let _new = connect_client(server.addr).await;

    // The old actor must retire (close its socket) despite the retained clone.
    let mut closed = false;
    for _ in 0..200 {
        match timeout(Duration::from_secs(2), old.next())
            .await
            .expect("timed out waiting for the retired old socket to close")
        {
            None | Some(Ok(ClientMessage::Close(_))) | Some(Err(_)) => {
                closed = true;
                break;
            }
            Some(Ok(_)) => continue,
        }
    }
    assert!(
        closed,
        "the old actor must retire on its explicit token even with a retained client clone",
    );

    // The retained old clone's send_msg must FAIL (no frame written to the retired old socket).
    let result = old_client.send_msg(group_send_msg()).await;
    assert!(
        result.is_err(),
        "send_msg via a retained clone of a retired connection must fail, not write the old socket: {result:?}",
    );

    server.shutdown.cancel();
    let _ = server.handle.await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn force_unregister_retires_actor_even_with_a_retained_client_clone() {
    // Regression: an explicit (admin) `unregister()` must cancel the entry's
    // retire token, so a stale actor kept alive by a retained client clone is fenced off — its
    // socket closes and the retained clone's send_msg fails (no write to the retired socket).
    let server = spawn_server().await;
    let mut ws = connect_client(server.addr).await;
    let endpoint = wait_for_registration(&server.registry).await;
    let retained = server
        .registry
        .sender_for_endpoint(&endpoint)
        .await
        .expect("registered endpoint has a sender")
        .client()
        .clone();

    // Force-unregister the endpoint (kick) while a client clone is still held.
    server.registry.unregister(&endpoint).await;

    let mut closed = false;
    for _ in 0..200 {
        match timeout(Duration::from_secs(2), ws.next())
            .await
            .expect("timed out waiting for the force-unregistered socket to close")
        {
            None | Some(Ok(ClientMessage::Close(_))) | Some(Err(_)) => {
                closed = true;
                break;
            }
            Some(Ok(_)) => continue,
        }
    }
    assert!(
        closed,
        "force-unregister must retire the actor (close its socket) despite a retained clone",
    );
    assert!(
        retained.send_msg(group_send_msg()).await.is_err(),
        "a retained clone of a force-unregistered connection must fail to send",
    );

    server.shutdown.cancel();
    let _ = server.handle.await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn runtime_shutdown_closes_a_live_websocket() {
    let server = spawn_server().await;
    let mut ws = connect_client(server.addr).await;
    wait_for_registration(&server.registry).await;

    // Cancelling the runtime shutdown token must break the upgraded read loop and close the socket
    // (axum's graceful shutdown only *waits* for an upgraded ws — the §4.6 token is what drives it
    // closed). The client should observe the connection ending promptly.
    server.shutdown.cancel();

    let mut closed = false;
    for _ in 0..200 {
        match timeout(Duration::from_secs(2), ws.next())
            .await
            .expect("timed out waiting for the socket to close")
        {
            None | Some(Ok(ClientMessage::Close(_))) | Some(Err(_)) => {
                closed = true;
                break;
            }
            Some(Ok(_)) => continue,
        }
    }
    assert!(closed, "shutdown must close the live websocket");

    let _ = server.handle.await;
}

// --- C1: the same-connection media round trip (LIVE-TEST.md §5/§7) ---
//
// The chain under test: the WS read loop classifies an inbound OneBot media event -> the REAL
// `BridgeApp` enqueues the remote→Telegram pipeline onto the source's lane -> the enricher issues
// `get_image` back on the SAME connection's endpoint client -> the connection's demux loop
// resolves that call while the lane job is parked on it -> the enriched message renders and
// reaches the Telegram sender. Every other suite stubs exactly one of these layers; these tests
// stub none of them (only the Telegram sender at the far end is a channel-backed fake).

/// Per-step timeout for the C1 tests (socket frames + pipeline deliveries). Deliberately BELOW
/// [`OUTBOUND_CALL_TIMEOUT`], so when a step times out the in-flight `get_image` call is still
/// parked — i.e. the timeout diagnoses a wedged round trip, not a call that already gave up.
const C1_STEP_TIMEOUT: Duration = Duration::from_secs(4);
/// Telegram chats the C1 test groups are direct-linked to (delivery targets to assert on).
const GROUP_A_TG_CHAT: i64 = -100;
const GROUP_B_TG_CHAT: i64 = -200;
/// `direct_link.tg_packed_type` for a group chat (mirrors `app/runtime.rs` `linked_store`).
const DIRECT_LINK_PACKED_TYPE: i32 = 2;
/// Management fallback target — no delivery should land here in these tests.
const MANAGEMENT_CHAT_ID: i64 = -999;
/// The `user_id` every C1 test event is sent by.
const SENDER_USER_ID: &str = "12345";

#[derive(Clone)]
struct FakeArchiveTopicCreator;

impl ArchiveTopicCreator for FakeArchiveTopicCreator {
    fn create_archive_topic(
        &self,
        _request: CreateArchiveTopicRequest,
    ) -> Pin<Box<dyn Future<Output = Result<i32, RemoteToTelegramResolveError>> + Send + '_>> {
        Box::pin(async { Ok(88) })
    }

    fn edit_archive_topic_title(
        &self,
        _archive_chat_id: i64,
        _topic_id: i32,
        _title: String,
    ) -> Pin<Box<dyn Future<Output = Result<(), RemoteToTelegramResolveError>> + Send + '_>> {
        Box::pin(async { Ok(()) })
    }
}

#[derive(Clone)]
struct IgnoreTelegramControlClient;

impl TelegramControlSendClient for IgnoreTelegramControlClient {
    fn send_control_request<'a>(
        &'a self,
        _request: TelegramControlSendRequest,
    ) -> Pin<Box<dyn Future<Output = Result<(), TelegramControlDeliveryError>> + Send + 'a>> {
        Box::pin(async { Ok(()) })
    }
}

/// One delivery captured by [`ChannelTelegramSender`]: the resolved Telegram chat plus the
/// rendered item the pipeline handed to the sender.
struct TelegramDelivery {
    chat_id: i64,
    item: RenderItem<TelegramRenderMessage>,
}

/// A [`TelegramSender`] that forwards every delivery onto a channel so a test can await the
/// pipeline's output without polling — the far end of the C1 chain.
#[derive(Clone)]
struct ChannelTelegramSender {
    deliveries: mpsc::UnboundedSender<TelegramDelivery>,
}

impl TelegramSender for ChannelTelegramSender {
    fn send<'a>(
        &'a self,
        target: &'a TelegramDeliveryTarget,
        item: &'a RenderItem<TelegramRenderMessage>,
    ) -> Pin<Box<dyn Future<Output = Result<TelegramMessageRef, TelegramDeliveryError>> + Send + 'a>>
    {
        let chat_id = target.chat_id;
        let delivery = TelegramDelivery {
            chat_id,
            item: item.clone(),
        };
        let deliveries = self.deliveries.clone();
        Box::pin(async move {
            let _ = deliveries.send(delivery);
            Ok(TelegramMessageRef {
                chat: TelegramChatRef { chat_id },
                msg_id: 900,
            })
        })
    }
}

/// A live WS server backed by a REAL `BridgeApp` (real pipelines, lanes, store) whose
/// remote-message enrichment chain issues its OneBot API calls through the SAME registry the
/// server's connections register into — the C1 topology.
struct C1Bridge {
    server: WsServer,
    store: SqliteStore,
    deliveries: mpsc::UnboundedReceiver<TelegramDelivery>,
}

async fn spawn_c1_bridge() -> C1Bridge {
    let store = SqliteStore::in_memory()
        .await
        .expect("in-memory sqlite should open");
    store.migrate().await.expect("migrations should apply");
    let registry = OneBotEndpointRegistry::new();
    let (deliveries_tx, deliveries) = mpsc::unbounded_channel();

    // The production enricher chain (app/server.rs `from_components`), wired to the same registry
    // the WS server registers connections into. `OneBotMediaDownloader` is what issues `get_image`
    // on the source connection's own endpoint client. Two deliberate divergences from production,
    // both off the C1 path: no `.with_refresh_trigger(..)` on the profile-lookup enricher (it only
    // fires store+HTTP-avatar work after an API lookup, which the seeded store prevents), and no
    // lifecycle/connect-hook background wiring on the axum state.
    let remote_enricher: Arc<dyn ResolvedMessageEnricher> =
        Arc::new(ChainedResolvedMessageEnricher::new(
            OneBotProfileLookupEnricher::new(store.clone(), registry.clone()),
            OneBotMessageEnricher::new(
                registry.clone(),
                OneBotMediaDownloader::new(
                    registry.clone(),
                    DEFAULT_ONEBOT_MEDIA_MAX_DOWNLOAD_BYTES,
                    OneBotWsLimits::default(),
                    SsrfPolicy::blocking_all(),
                    DEFAULT_ONEBOT_MEDIA_NOT_READY_MAX_WAIT,
                ),
            ),
        ));
    let app = BridgeApp::from_components_with_lane_manager_and_media_enrichers(
        BridgeAppComponents {
            store: store.clone(),
            management_target: TelegramDeliveryTarget {
                chat_id: MANAGEMENT_CHAT_ID,
                topic_id: None,
            },
            remote_message_policy: Arc::new(NoopResolvedMessagePolicy),
            sender_rule_snapshot: crate::app::rule_policy::empty_sender_rule_snapshot(),
            pending_rename_cache: crate::app::control::PendingRenameCache::default(),
            endpoint_refresh_runner: Arc::new(UnavailableEndpointProfileRefreshRunner),
            custom_emoji_purger: Arc::new(UnavailableCustomEmojiPurger),
            custom_emoji_verifier: Arc::new(UnavailableCustomEmojiSetVerifier),
            archive_topic_creator: FakeArchiveTopicCreator,
            telegram_sender: ChannelTelegramSender {
                deliveries: deliveries_tx,
            },
            onebot_sender: registry.clone(),
            telegram_control_client: IgnoreTelegramControlClient,
            notify_sink: IgnoreNotifySink,
            diagnostic_sink: IgnoreDiagnosticSink,
            telegram_control_parser: TelegramControlParser::default(),
        },
        DeliveryLaneManager::new(),
        remote_enricher,
        NoopResolvedMessageEnricher,
    );
    let server = spawn_server_with_app(registry, app).await;

    C1Bridge {
        server,
        store,
        deliveries,
    }
}

/// Direct-link a remote group to a Telegram chat so the resolve stage has a delivery target, and
/// give the group peer an avatar so the profile-lookup enricher is satisfied from the store (the
/// message's only same-connection API round trip is then the media download; a stray lookup is
/// still tolerated by [`read_media_request`]).
async fn link_group_to_telegram(
    store: &SqliteStore,
    endpoint: &Endpoint,
    group_id: &str,
    tg_chat_id: i64,
) {
    let chat_key = RemoteChatKey::new(endpoint.clone(), PeerType::Group, group_id);
    let remote_chat_id = store
        .upsert_remote_chat(&chat_key, Some("c1 group"))
        .await
        .expect("remote chat should upsert");
    store
        .upsert_direct_link(DIRECT_LINK_PACKED_TYPE, tg_chat_id, remote_chat_id)
        .await
        .expect("direct link should upsert");
    store
        .upsert_remote_peer(
            &chat_key.peer_key(),
            Some("c1 group"),
            Some("https://avatar.invalid/group.png"),
            None,
        )
        .await
        .expect("group peer should upsert");
}

/// Seed the sending user's profile (incl. avatar) so the sender-profile lookup is satisfied from
/// the store — see [`link_group_to_telegram`].
async fn seed_sender_peer(store: &SqliteStore, endpoint: &Endpoint) {
    store
        .upsert_remote_peer(
            &RemotePeerKey::new(endpoint.im_type, PeerType::User, SENDER_USER_ID),
            Some("Alice"),
            Some("https://avatar.invalid/alice.png"),
            None,
        )
        .await
        .expect("sender peer should upsert");
}

fn group_message_event(group_id: u32, message_id: u32, segments: serde_json::Value) -> String {
    serde_json::json!({
        "post_type": "message",
        "time": 1_710_000_000,
        "self_id": 10001,
        "message_type": "group",
        "sub_type": "normal",
        "message_id": message_id,
        "group_id": group_id,
        "user_id": SENDER_USER_ID.parse::<u64>().unwrap(),
        "message": segments,
        "sender": {
            "user_id": SENDER_USER_ID.parse::<u64>().unwrap(),
            "nickname": "Alice",
            "card": "",
            "role": "member"
        }
    })
    .to_string()
}

/// A group message whose image segment carries ONLY a cache `file` id (no url) — the form that
/// normalizes to `MediaSource::PlatformFile`, forcing the enricher's `download_via_api` path: a
/// `get_image` call keyed by the cache id on the source connection. (Url-bearing images are
/// fetched over HTTP instead, which this in-process WS harness cannot serve.)
fn image_event(group_id: u32, message_id: u32, file_id: &str) -> String {
    group_message_event(
        group_id,
        message_id,
        serde_json::json!([
            { "type": "text", "data": { "text": "look at this" } },
            { "type": "image", "data": { "file": file_id } },
        ]),
    )
}

fn text_event(group_id: u32, message_id: u32, text: &str) -> String {
    group_message_event(
        group_id,
        message_id,
        serde_json::json!([{ "type": "text", "data": { "text": text } }]),
    )
}

/// A group message carrying a video segment (cache id, no url) — normalizes to
/// `MediaSource::PlatformFile`, forcing a `get_file` call on the source connection.
fn video_event(group_id: u32, message_id: u32, file: &str) -> String {
    group_message_event(
        group_id,
        message_id,
        serde_json::json!([{ "type": "video", "data": { "file": file } }]),
    )
}

/// A tiny but real PNG, so the enricher's photo-limit probe sees a decodable image and the part
/// stays a Photo end to end.
fn tiny_png() -> Vec<u8> {
    use image::{DynamicImage, ImageFormat, RgbaImage};
    let mut buffer = std::io::Cursor::new(Vec::new());
    DynamicImage::ImageRgba8(RgbaImage::new(2, 2))
        .write_to(&mut buffer, ImageFormat::Png)
        .expect("encoding a 2x2 PNG should not fail");
    buffer.into_inner()
}

struct ActionFrame {
    action: String,
    echo: String,
    params: serde_json::Value,
}

/// Read the next outbound action frame from the client socket, skipping control frames.
async fn next_action_frame(ws: &mut ClientStream, waiting_for: &str) -> ActionFrame {
    loop {
        let frame = match timeout(C1_STEP_TIMEOUT, ws.next()).await {
            Ok(frame) => frame,
            Err(_) => panic!("timed out waiting for {waiting_for}"),
        };
        match frame {
            Some(Ok(ClientMessage::Text(text))) => {
                let value: serde_json::Value =
                    serde_json::from_str(text.as_str()).expect("action frames should be JSON");
                return ActionFrame {
                    action: value["action"]
                        .as_str()
                        .expect("an action frame names its action")
                        .to_owned(),
                    echo: value["echo"]
                        .as_str()
                        .expect("an outbound action frame carries an echo")
                        .to_owned(),
                    params: value["params"].clone(),
                };
            }
            Some(Ok(ClientMessage::Ping(_))) | Some(Ok(ClientMessage::Pong(_))) => continue,
            other => {
                panic!("expected an action frame while waiting for {waiting_for}, got {other:?}")
            }
        }
    }
}

/// Read action frames off the client socket until the enricher's media request (`get_image` /
/// `get_file`) arrives. Any other action (e.g. a profile lookup) gets a failed response so its
/// non-fatal enrichment step resolves immediately and the pipeline proceeds to the media download
/// instead of waiting out the call timeout.
async fn read_media_request(ws: &mut ClientStream) -> ActionFrame {
    const MAX_PRECEDING_FRAMES: usize = 8;
    for _ in 0..MAX_PRECEDING_FRAMES {
        let frame = next_action_frame(
            ws,
            "the enricher's get_image action frame on the source connection — if it never \
             arrives, the inbound media event never made it through dispatch to the enricher \
             (a read loop blocked on its own pipeline would cause exactly this)",
        )
        .await;
        if frame.action == "get_image" || frame.action == "get_file" {
            return frame;
        }
        let stub_failure = serde_json::json!({
            "status": "failed",
            "retcode": 1404,
            "data": null,
            "echo": frame.echo,
        })
        .to_string();
        ws.send(ClientMessage::Text(stub_failure.into()))
            .await
            .expect("the client socket should accept the stub failure reply");
    }
    panic!(
        "no get_image/get_file action frame arrived within {MAX_PRECEDING_FRAMES} action frames"
    );
}

/// The OK response to a `get_image` call, carrying the media as base64 — what a OneBot
/// implementation replies with on the same socket.
fn media_file_response(echo: &str, bytes: &[u8]) -> String {
    serde_json::json!({
        "status": "ok",
        "retcode": 0,
        "data": {
            "file": "/cache/c1.png",
            "file_name": "c1.png",
            "base64": BASE64_STANDARD.encode(bytes),
        },
        "echo": echo,
    })
    .to_string()
}

/// Await the next delivery the pipeline hands to the Telegram sender.
async fn next_delivery(
    deliveries: &mut mpsc::UnboundedReceiver<TelegramDelivery>,
    waiting_for: &str,
) -> TelegramDelivery {
    match timeout(C1_STEP_TIMEOUT, deliveries.recv()).await {
        Ok(Some(delivery)) => delivery,
        Ok(None) => panic!("the Telegram delivery channel closed while waiting for {waiting_for}"),
        Err(_) => panic!("timed out waiting for {waiting_for}"),
    }
}

/// Await a delivery carrying a media item and return its chat + resident bytes, skipping any
/// non-media items (a multi-part message may deliver its text first). A media item that arrives
/// WITHOUT downloaded bytes fails immediately — that means the `get_image` round trip did not
/// enrich the message (e.g. the call failed) rather than deadlocking.
async fn next_media_delivery(
    deliveries: &mut mpsc::UnboundedReceiver<TelegramDelivery>,
    waiting_for: &str,
) -> (i64, Vec<u8>) {
    let deadline = tokio::time::Instant::now() + C1_STEP_TIMEOUT;
    loop {
        let delivery = match tokio::time::timeout_at(deadline, deliveries.recv()).await {
            Ok(Some(delivery)) => delivery,
            Ok(None) => {
                panic!("the Telegram delivery channel closed while waiting for {waiting_for}")
            }
            Err(_) => panic!("timed out waiting for {waiting_for}"),
        };
        let media = match &delivery.item.target.target {
            TelegramRenderTarget::Photo { media, .. }
            | TelegramRenderTarget::Document { media, .. }
            | TelegramRenderTarget::Voice { media, .. }
            | TelegramRenderTarget::Video { media, .. }
            | TelegramRenderTarget::Sticker { media, .. } => media,
            TelegramRenderTarget::Text
            | TelegramRenderTarget::Html
            | TelegramRenderTarget::Location(_) => continue,
        };
        match media {
            TelegramMediaInput::Source(MediaSource::Bytes { bytes }) => {
                return (delivery.chat_id, bytes.clone());
            }
            other => panic!(
                "a media item was delivered WITHOUT downloaded bytes ({other:?}) — the \
                 get_image round trip did not enrich the message",
            ),
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn c1_inbound_image_event_round_trips_get_image_on_the_same_connection() {
    let mut bridge = spawn_c1_bridge().await;
    let mut ws = connect_client(bridge.server.addr).await;
    let endpoint = wait_for_registration(&bridge.server.registry).await;
    // The WS client above is the endpoint's ONLY connection: every action frame the enricher
    // issues, and every response that resolves it, can only travel over this one socket.
    assert_eq!(
        bridge.server.registry.list_endpoints().await.len(),
        1,
        "exactly one connection must be registered, or 'same connection' proves nothing",
    );
    link_group_to_telegram(&bridge.store, &endpoint, "42", GROUP_A_TG_CHAT).await;
    seed_sender_peer(&bridge.store, &endpoint).await;

    ws.send(ClientMessage::Text(
        image_event(42, 901, "C1-IMAGE-FILE").into(),
    ))
    .await
    .expect("the client socket should accept the image event");

    // Outbound half of the C1 chain: the read loop classified the event, the app enqueued the
    // pipeline onto the source's lane, and the enricher issued get_image back on the SAME socket.
    let request = read_media_request(&mut ws).await;
    assert_eq!(request.action, "get_image");
    assert_eq!(
        request.params["file"], "C1-IMAGE-FILE",
        "get_image must be keyed by the cache file id from the inbound event",
    );

    // Return half: reply on the same socket. Only this connection's demux loop can resolve the
    // pending call the lane job is parked on.
    let png = tiny_png();
    ws.send(ClientMessage::Text(
        media_file_response(&request.echo, &png).into(),
    ))
    .await
    .expect("the client socket should accept the get_image response");

    let (chat_id, bytes) = next_media_delivery(
        &mut bridge.deliveries,
        "the enriched media delivery — if the same-connection round trip deadlocked (the C1 \
         regression: the connection unable to demux the get_image reply its own pipeline is \
         parked on), the lane job never resumes and this delivery never arrives",
    )
    .await;
    assert_eq!(
        chat_id, GROUP_A_TG_CHAT,
        "the delivery must target the chat direct-linked to the source group",
    );
    assert_eq!(
        bytes, png,
        "the delivered media bytes must be exactly the bytes from the get_image reply — the \
         demuxed response is their only possible source",
    );

    bridge.server.shutdown.cancel();
    let _ = bridge.server.handle.await;
}

/// QQ video: NapCat's get_file returns the cover thumbnail (an image) until it has cached the
/// video, then the real bytes. The enricher must retry get_file on the thumbnail and deliver the
/// actual video, not the cover image.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn c1_inbound_video_retries_get_file_past_the_thumbnail_to_the_real_video() {
    let mut bridge = spawn_c1_bridge().await;
    let mut ws = connect_client(bridge.server.addr).await;
    let endpoint = wait_for_registration(&bridge.server.registry).await;
    link_group_to_telegram(&bridge.store, &endpoint, "42", GROUP_A_TG_CHAT).await;
    seed_sender_peer(&bridge.store, &endpoint).await;

    ws.send(ClientMessage::Text(video_event(42, 988, "v.mp4").into()))
        .await
        .expect("the client socket should accept the video event");

    // First get_file: NapCat hasn't finished caching the video — it returns the cover thumbnail.
    let first = read_media_request(&mut ws).await;
    assert_eq!(first.action, "get_file");
    let jpeg_thumbnail = vec![0xFF, 0xD8, 0xFF, 0xE0, 0, 0, 0, 0];
    ws.send(ClientMessage::Text(
        media_file_response(&first.echo, &jpeg_thumbnail).into(),
    ))
    .await
    .expect("the client socket should accept the thumbnail response");

    // The enricher sees an image for a video and retries get_file; now the real MP4 is ready.
    let second = read_media_request(&mut ws).await;
    assert_eq!(
        second.action, "get_file",
        "a thumbnail-only video must trigger a get_file retry",
    );
    // Must be STRUCTURALLY complete: the QQ-video gate refuses a bare ftyp fragment.
    let mp4 = crate::services::mp4::fixtures::flat_mp4(&[100; 8], 2);
    ws.send(ClientMessage::Text(
        media_file_response(&second.echo, &mp4).into(),
    ))
    .await
    .expect("the client socket should accept the video response");

    let (chat_id, bytes) = next_media_delivery(
        &mut bridge.deliveries,
        "the real video delivered after the get_file retry",
    )
    .await;
    assert_eq!(chat_id, GROUP_A_TG_CHAT);
    assert_eq!(
        bytes, mp4,
        "the delivered bytes must be the real video from the retried get_file, not the thumbnail",
    );

    bridge.server.shutdown.cancel();
    let _ = bridge.server.handle.await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn c1_concurrent_text_keeps_flowing_while_media_enrichment_is_in_flight() {
    // Mirrors LIVE-TEST.md §7: a slow get_image in one chat must stall neither the other chat's
    // lane nor the shared connection's read loop that carries both chats' events AND the
    // eventual get_image response.
    let mut bridge = spawn_c1_bridge().await;
    let mut ws = connect_client(bridge.server.addr).await;
    let endpoint = wait_for_registration(&bridge.server.registry).await;
    link_group_to_telegram(&bridge.store, &endpoint, "42", GROUP_A_TG_CHAT).await;
    link_group_to_telegram(&bridge.store, &endpoint, "43", GROUP_B_TG_CHAT).await;
    seed_sender_peer(&bridge.store, &endpoint).await;

    // Chat A: an image whose enrichment parks its lane on a get_image we deliberately never answer.
    ws.send(ClientMessage::Text(
        image_event(42, 901, "C1-SLOW-IMAGE").into(),
    ))
    .await
    .expect("the client socket should accept the image event");
    let request = read_media_request(&mut ws).await;

    // Chat B: plain text over the same connection while chat A's media call is in flight.
    ws.send(ClientMessage::Text(
        text_event(43, 902, "second chat keeps flowing").into(),
    ))
    .await
    .expect("the client socket should accept the text event");

    // Chat B's text must reach Telegram while chat A's get_image is STILL unanswered. Chat A
    // cannot deliver before the reply below (its media bytes do not exist yet), so a delivery
    // arriving now proves the read loop and the other lane kept moving.
    let first = next_delivery(
        &mut bridge.deliveries,
        "the second chat's text delivery while the first chat's get_image is still in flight — \
         if the in-flight media call wedged the shared connection or serialized the lanes, this \
         text never arrives (LIVE-TEST.md §7)",
    )
    .await;
    assert_eq!(
        first.chat_id, GROUP_B_TG_CHAT,
        "the only delivery possible before the get_image reply is the second chat's text",
    );
    assert!(
        first
            .item
            .target
            .content
            .contains("second chat keeps flowing"),
        "chat B's delivery should carry its text, got: {:?}",
        first.item.target.content,
    );

    // Release chat A: answer the delayed get_image; the parked lane resumes and delivers.
    let png = tiny_png();
    ws.send(ClientMessage::Text(
        media_file_response(&request.echo, &png).into(),
    ))
    .await
    .expect("the client socket should accept the get_image response");
    let (chat_id, bytes) = next_media_delivery(
        &mut bridge.deliveries,
        "the first chat's media delivery after its delayed get_image reply",
    )
    .await;
    assert_eq!(chat_id, GROUP_A_TG_CHAT);
    assert_eq!(bytes, png);

    bridge.server.shutdown.cancel();
    let _ = bridge.server.handle.await;
}
