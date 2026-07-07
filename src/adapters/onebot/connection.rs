use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;

use crate::adapters::onebot::endpoint::OneBotWireSendError;
use crate::adapters::onebot::endpoint::{
    ConnectionCommand, EndpointBudgets, EndpointBudgetsWeak, OneBotEndpointClient,
    OneBotEndpointCore, OneBotOutboundWireBudget,
};
use crate::adapters::onebot::pipeline::OneBotPipelineIngress;
use crate::adapters::onebot::sender::{OneBotActionSender, OneBotSendMsgClient};
use crate::delivery::{OneBotDeliveryError, OneBotSender, ResidentByteBudget};
use crate::domain::{
    Endpoint, OneBotRenderMessage, RemoteDeliveryTarget, RemoteResolvedMessageRef, RenderItem,
};
use tokio::sync::{RwLock, mpsc};
use tokio_util::sync::CancellationToken;

#[derive(Clone)]
pub struct OneBotEndpointParts {
    endpoint_identity: Endpoint,
    endpoint: OneBotEndpointCore,
    ingress: OneBotPipelineIngress,
    client: OneBotEndpointClient,
}

/// Bounded capacity of the per-connection writer queue carrying outbound wire frames to the socket
/// writer task. Bounded (not unbounded) so a peer that stops reading while holding the TCP
/// connection open — which parks the writer task in `send().await` once the kernel send buffer
/// fills — cannot make the ConnectionActor accumulate frames without limit. On a full queue the
/// outbound `call` fast-fails (docs/actor-runtime.md §6.2: "writer_tx 满时该 call 快速失败") rather
/// than queuing a frame that may be flushed after its call has already timed out (which, combined
/// with a user retry, would double-deliver a side-effecting action such as `send_msg`). A healthy
/// socket drains this within a frame or two, so the bound is only reached on a wedged peer.
const ONEBOT_WRITER_CHANNEL_CAPACITY: usize = 256;

/// A wire frame queued to the writer task, carrying a shared cancel flag. When the caller's `call`
/// times out before the frame reaches the socket, the actor marks the frame (via
/// [`crate::adapters::onebot::PendingCalls::cancel`]) so the writer SKIPS it instead of flushing it
/// late once the connection recovers — which, combined with a user retry, would double-deliver a
/// side-effecting action such as `send_msg`. The irreducible window where the frame
/// is already inside the socket `send().await` is reported to the caller as `DeliveryUnknown`
/// (docs/actor-runtime.md §6.4), never as a definite failure.
#[derive(Debug, Clone)]
pub struct OneBotWireFrame {
    text: String,
    cancelled: Arc<AtomicBool>,
}

impl OneBotWireFrame {
    /// An uncancellable frame with a fresh cancel flag — only reachable from
    /// [`OneBotTextFrameSink::send`], a test/utility helper. The live `call` path builds frames via
    /// [`Self::with_cancel`] so it shares the caller's flag.
    #[cfg(test)]
    pub fn new(text: String) -> Self {
        Self::with_cancel(text, Arc::new(AtomicBool::new(false)))
    }

    /// Build a frame sharing an existing cancel flag — used by the actor so the SAME `Arc` the
    /// caller holds (and sets on timeout) controls whether the writer skips this frame.
    pub fn with_cancel(text: String, cancelled: Arc<AtomicBool>) -> Self {
        Self { text, cancelled }
    }

    /// The wire text to write to the socket.
    pub fn text(&self) -> &str {
        &self.text
    }

    /// Consume the frame, yielding its wire text for the socket write.
    pub fn into_text(self) -> String {
        self.text
    }

    /// Whether the frame's call was cancelled (caller timed out) before it reached the socket.
    pub fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::Acquire)
    }
}

#[derive(Debug, Clone)]
pub struct OneBotTextFrameSink {
    sender: mpsc::Sender<OneBotWireFrame>,
}

impl OneBotTextFrameSink {
    pub fn channel() -> (Self, mpsc::Receiver<OneBotWireFrame>) {
        let (sender, receiver) = mpsc::channel(ONEBOT_WRITER_CHANNEL_CAPACITY);
        (Self { sender }, receiver)
    }

    /// Hand a wire frame to the writer task. Non-blocking (`try_send`, never awaits) so the
    /// ConnectionActor never parks on the write path (docs/actor-runtime.md §6.1). Fails when the
    /// writer task is gone (socket dead) OR when the bounded queue is full (peer not draining) —
    /// both surface to the actor as a failed pending call, which fast-fails the outbound `call`
    /// (§6.2) instead of letting the queue grow without limit.
    pub fn enqueue(&self, frame: OneBotWireFrame) -> Result<(), OneBotWireSendError> {
        self.sender.try_send(frame).map_err(|error| match error {
            mpsc::error::TrySendError::Full(_) => OneBotWireSendError::new(
                "OneBot websocket writer queue is full (peer not draining); call rejected",
            ),
            mpsc::error::TrySendError::Closed(_) => {
                OneBotWireSendError::new("OneBot websocket writer is already closed")
            }
        })
    }

    /// Test/utility convenience that enqueues an uncancellable frame. The live `call` path uses
    /// [`Self::enqueue`] with a caller-shared cancel flag, so this is not exercised in production.
    #[cfg(test)]
    pub fn send(&self, text: String) -> Result<(), OneBotWireSendError> {
        self.enqueue(OneBotWireFrame::new(text))
    }
}

impl OneBotEndpointParts {
    pub fn new(
        endpoint_identity: Endpoint,
        command_tx: mpsc::Sender<ConnectionCommand>,
        next_echo: Arc<AtomicU64>,
        timeout: Duration,
        budgets: EndpointBudgets,
    ) -> Self {
        // The endpoint's resource budgets come from the registry (keyed by endpoint identity, shared
        // across reconnect generations), NOT minted per connection: a flapping
        // connection must not be able to mint a fresh budget, and a retained old-generation client
        // clone must draw from the SAME pool as the new one. The normalizer charges the inbound
        // byte budget for inline base64 media it decodes (see `admit_inline_media`) and receives
        // the WHOLE group so in-flight permits keep every member upgradeable across a reconnect.
        let ingress = OneBotPipelineIngress::from_normalizer(
            crate::adapters::onebot::OneBotNormalizer::new(endpoint_identity.clone())
                .with_inbound_media_budget(budgets.clone()),
        );
        let client = OneBotEndpointClient::new(command_tx, next_echo, timeout, budgets);
        Self {
            endpoint_identity,
            endpoint: OneBotEndpointCore::new(),
            ingress,
            client,
        }
    }

    pub fn endpoint_identity(&self) -> Endpoint {
        self.endpoint_identity.clone()
    }

    pub fn endpoint(&self) -> OneBotEndpointCore {
        self.endpoint
    }

    pub fn ingress(&self) -> OneBotPipelineIngress {
        self.ingress.clone()
    }

    pub fn client(&self) -> OneBotEndpointClient {
        self.client.clone()
    }

    pub fn sender(&self) -> OneBotActionSender<OneBotEndpointClient> {
        let budget = self.client.outbound_wire_budget();
        OneBotActionSender::new(self.client()).with_outbound_wire_budget(budget)
    }

    pub fn with_outbound_wire_budget(mut self, budget: OneBotOutboundWireBudget) -> Self {
        self.client = self.client.with_outbound_wire_budget(budget);
        self
    }
}

#[derive(Clone)]
pub struct OneBotEndpointRegistry<C> {
    inner: Arc<OneBotEndpointRegistryInner<C>>,
}

struct OneBotEndpointRegistryInner<C> {
    next_registration_id: AtomicU64,
    outbound_wire_budget: OneBotOutboundWireBudget,
    senders: RwLock<HashMap<Endpoint, OneBotEndpointRegistryEntry<C>>>,
    /// Per-endpoint resource budgets, keyed by endpoint identity and shared across reconnect
    /// generations: a reconnect reuses the SAME budgets rather than minting
    /// fresh ones a flapping connection could multiply past the cap. Held as **weak** handles so the
    /// map cannot keep budgets alive for endpoints with no live holder — a churn of distinct
    /// identities (e.g. rotating `x-self-id`) cannot grow it without bound.
    /// While ANY holder (a current/old-generation client or an in-flight call) is alive the weak
    /// upgrades and the budgets are re-shared; once all drop, the entry dangles and is pruned on the
    /// next `budgets_for`. Bounded by the set of endpoints with a live holder.
    budgets: RwLock<HashMap<Endpoint, EndpointBudgetsWeak>>,
}

struct OneBotEndpointRegistryEntry<C> {
    registration_id: u64,
    sender: OneBotActionSender<C>,
    retire: CancellationToken,
}

#[derive(Clone)]
pub struct OneBotEndpointRegistration<C> {
    endpoint: Endpoint,
    registration_id: u64,
    retire: CancellationToken,
    registry: OneBotEndpointRegistry<C>,
}

impl<C> OneBotEndpointRegistration<C> {
    pub fn endpoint(&self) -> &Endpoint {
        &self.endpoint
    }

    /// Monotonic registry-commit epoch used to fence lifecycle work across reconnect generations.
    pub(crate) fn registration_id(&self) -> u64 {
        self.registration_id
    }

    /// The retirement token for this registration. It fires when a later connection for the same
    /// endpoint replaces this one in the registry (a reconnect), so the superseded ConnectionActor
    /// can retire promptly — independently of whether any client clone still holds its `command_tx`
    /// (refcount alone left a stale, still-writable actor alive).
    pub fn retire_token(&self) -> CancellationToken {
        self.retire.clone()
    }
}

impl<C> OneBotEndpointRegistration<C>
where
    C: OneBotSendMsgClient + Clone + Send + Sync,
{
    pub async fn is_current(&self) -> bool {
        self.registry
            .is_registration_current(&self.endpoint, self.registration_id)
            .await
    }

    pub async fn unregister(self) -> Option<OneBotActionSender<C>> {
        self.registry
            .unregister_registration(&self.endpoint, self.registration_id)
            .await
    }
}

impl<C> OneBotEndpointRegistry<C>
where
    C: OneBotSendMsgClient + Clone + Send + Sync,
{
    pub fn new() -> Self {
        Self::with_outbound_wire_budget(OneBotOutboundWireBudget::default())
    }

    pub fn with_outbound_wire_budget(budget: OneBotOutboundWireBudget) -> Self {
        Self {
            inner: Arc::new(OneBotEndpointRegistryInner {
                next_registration_id: AtomicU64::new(1),
                outbound_wire_budget: budget,
                senders: RwLock::new(HashMap::new()),
                budgets: RwLock::new(HashMap::new()),
            }),
        }
    }

    /// Get-or-create the per-endpoint resource budgets, shared across reconnect generations.
    /// Called when building a connection's client BEFORE registration, so the new
    /// generation and any retained old-generation clone draw from the SAME byte + slot pools — a
    /// flapping connection can no longer mint a fresh budget and evade the cap.
    ///
    /// The map holds only WEAK handles: while any holder is still alive the
    /// weak upgrades and the budgets are re-shared; once every holder has dropped the entry dangles.
    /// A fresh allocation prunes the dangling entries first, so a churn of distinct endpoint
    /// identities cannot grow the map without bound.
    pub async fn budgets_for(&self, endpoint: &Endpoint) -> EndpointBudgets {
        let mut budgets = self.inner.budgets.write().await;
        // Re-share the live budgets if any holder (a current/old-generation client or an in-flight
        // call) still references them — this is what keeps the cap shared across generations.
        if let Some(existing) = budgets.get(endpoint).and_then(EndpointBudgetsWeak::upgrade) {
            return existing;
        }
        // No live holder: mint fresh and drop dangling weak entries so the map stays bounded by the
        // set of endpoints with a live holder, not every identity ever seen.
        let fresh = EndpointBudgets::from_outbound_wire_budget(self.inner.outbound_wire_budget);
        budgets.retain(|_, weak| weak.is_live());
        budgets.insert(endpoint.clone(), fresh.downgrade());
        fresh
    }

    /// Test-only: the number of entries currently in the per-endpoint budget map (to assert it does
    /// not accumulate dangling weak handles).
    #[cfg(test)]
    pub async fn budget_map_len(&self) -> usize {
        self.inner.budgets.read().await.len()
    }

    pub async fn register_client(
        &self,
        endpoint: Endpoint,
        client: C,
    ) -> OneBotEndpointRegistration<C> {
        self.register_sender(endpoint, OneBotActionSender::new(client))
            .await
    }

    pub async fn register_sender(
        &self,
        endpoint: Endpoint,
        sender: OneBotActionSender<C>,
    ) -> OneBotEndpointRegistration<C> {
        self.register_sender_with_commit(endpoint, sender, |_endpoint, _registration_id| {})
            .await
    }

    /// Register a generation and invoke `on_commit` after the new entry is visible but before the
    /// registry write lock is released. Allocating the epoch and running the callback in this one
    /// critical section makes their order identical to registry replacement order.
    async fn register_sender_with_commit<F>(
        &self,
        endpoint: Endpoint,
        sender: OneBotActionSender<C>,
        on_commit: F,
    ) -> OneBotEndpointRegistration<C>
    where
        F: FnOnce(&Endpoint, u64) + Send,
    {
        let retire = CancellationToken::new();
        let mut senders = self.inner.senders.write().await;
        let registration_id = self
            .inner
            .next_registration_id
            .fetch_add(1, Ordering::Relaxed);
        // Cancel the displaced generation BEFORE the new entry becomes visible to readers — both
        // under the write lock — so no reader can observe the new entry while the old one is still
        // un-retired. A reconnect for the same endpoint thus retires the old
        // ConnectionActor explicitly, not by waiting for every client clone of its command_tx to
        // drop (an in-flight pipeline or a connect-hook's background refresh can keep a clone alive).
        if let Some(old) = senders.get(&endpoint) {
            old.retire.cancel();
        }
        senders.insert(
            endpoint.clone(),
            OneBotEndpointRegistryEntry {
                registration_id,
                sender,
                retire: retire.clone(),
            },
        );
        on_commit(&endpoint, registration_id);
        drop(senders);
        OneBotEndpointRegistration {
            endpoint,
            registration_id,
            retire,
            registry: self.clone(),
        }
    }

    pub async fn unregister(&self, endpoint: &Endpoint) -> Option<OneBotActionSender<C>> {
        // Force-unregister (e.g. an admin kick): retire the entry's generation too, so a stale actor
        // kept alive by a retained client clone is fenced off, not merely removed.
        self.inner
            .senders
            .write()
            .await
            .remove(endpoint)
            .map(|entry| {
                entry.retire.cancel();
                entry.sender
            })
    }

    async fn unregister_registration(
        &self,
        endpoint: &Endpoint,
        registration_id: u64,
    ) -> Option<OneBotActionSender<C>> {
        let mut senders = self.inner.senders.write().await;
        if senders
            .get(endpoint)
            .is_some_and(|entry| entry.registration_id == registration_id)
        {
            senders.remove(endpoint).map(|entry| {
                entry.retire.cancel();
                entry.sender
            })
        } else {
            None
        }
    }

    async fn is_registration_current(&self, endpoint: &Endpoint, registration_id: u64) -> bool {
        self.inner
            .senders
            .read()
            .await
            .get(endpoint)
            .is_some_and(|entry| entry.registration_id == registration_id)
    }

    pub async fn contains_endpoint(&self, endpoint: &Endpoint) -> bool {
        self.inner.senders.read().await.contains_key(endpoint)
    }

    pub async fn sender_for_endpoint(&self, endpoint: &Endpoint) -> Option<OneBotActionSender<C>> {
        self.inner
            .senders
            .read()
            .await
            .get(endpoint)
            .map(|entry| entry.sender.clone())
    }

    pub async fn list_endpoints(&self) -> Vec<Endpoint> {
        let mut endpoints = self
            .inner
            .senders
            .read()
            .await
            .keys()
            .cloned()
            .collect::<Vec<_>>();
        endpoints.sort_by_key(ToString::to_string);
        endpoints
    }

    pub async fn list_senders(&self) -> Vec<(Endpoint, OneBotActionSender<C>)> {
        let mut senders = self
            .inner
            .senders
            .read()
            .await
            .iter()
            .map(|(endpoint, entry)| (endpoint.clone(), entry.sender.clone()))
            .collect::<Vec<_>>();
        senders.sort_by_key(|(endpoint, _)| endpoint.to_string());
        senders
    }

    pub async fn len(&self) -> usize {
        self.inner.senders.read().await.len()
    }

    pub async fn is_empty(&self) -> bool {
        self.len().await == 0
    }
}

impl<C> Default for OneBotEndpointRegistry<C>
where
    C: OneBotSendMsgClient + Clone + Send + Sync,
{
    fn default() -> Self {
        Self::new()
    }
}

impl OneBotEndpointRegistry<OneBotEndpointClient> {
    pub async fn register_parts(
        &self,
        parts: &OneBotEndpointParts,
    ) -> OneBotEndpointRegistration<OneBotEndpointClient> {
        self.register_sender(parts.endpoint_identity(), parts.sender())
            .await
    }

    /// Register endpoint parts and synchronously run `on_commit` inside the registry replacement
    /// critical section. Used by the live transport to linearise `Connected` admission with the
    /// generation becoming routable.
    pub(crate) async fn register_parts_with_commit<F>(
        &self,
        parts: &OneBotEndpointParts,
        on_commit: F,
    ) -> OneBotEndpointRegistration<OneBotEndpointClient>
    where
        F: FnOnce(&Endpoint, u64) + Send,
    {
        self.register_sender_with_commit(parts.endpoint_identity(), parts.sender(), on_commit)
            .await
    }
}

impl<C> OneBotSender for OneBotEndpointRegistry<C>
where
    C: OneBotSendMsgClient + Clone + Send + Sync,
{
    fn send<'a>(
        &'a self,
        target: &'a RemoteDeliveryTarget,
        item: &'a RenderItem<OneBotRenderMessage>,
    ) -> Pin<
        Box<dyn Future<Output = Result<RemoteResolvedMessageRef, OneBotDeliveryError>> + Send + 'a>,
    > {
        Box::pin(async move {
            let sender = self.sender_for_endpoint(&target.endpoint).await;
            let Some(sender) = sender else {
                return Err(OneBotDeliveryError::failed(format!(
                    "OneBot endpoint {} is not connected",
                    target.endpoint
                )));
            };

            sender.send(target, item).await
        })
    }

    fn resident_byte_budget<'a>(
        &'a self,
        endpoint: &'a crate::domain::Endpoint,
    ) -> Pin<Box<dyn Future<Output = Option<ResidentByteBudget>> + Send + 'a>> {
        Box::pin(async move {
            // The endpoint's registry-owned, cross-generation byte budget, now
            // reserved by the pipeline BEFORE download instead of acquired at the
            // sender stage. Paired with its capacity so the caller can cap one message's reservation
            // at the pool size. `budgets_for` get-or-creates, so a budget always exists.
            let budget = self.budgets_for(endpoint).await;
            Some(ResidentByteBudget {
                semaphore: budget.bytes().clone(),
                capacity: budget.byte_capacity(),
                // Keep the whole group upgradeable while the pipeline holds this handle — see the
                // field's doc: an in-flight reservation may be the endpoint's last strong holder
                // across a reconnect. Every non-bytes member belongs here; a member missing from
                // this list dangles its weak and the next reconnect mints a fresh pool.
                group_keepalive: vec![budget.slots().clone(), budget.inbound_bytes().clone()],
            })
        })
    }
}

#[cfg(test)]
mod tests {
    use std::future::Future;
    use std::pin::Pin;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    use tokio::sync::mpsc;
    use tokio::task::JoinHandle;

    use super::{
        ONEBOT_WRITER_CHANNEL_CAPACITY, OneBotEndpointParts, OneBotEndpointRegistry,
        OneBotTextFrameSink,
    };
    use crate::adapters::onebot::endpoint::{
        ConnectionCommand, EndpointBudgets, OneBotEndpointClient, OneBotOutboundWireBudget,
        PendingCalls,
    };
    use crate::adapters::onebot::protocol::{
        ApiResponseEnvelope, IncomingPayload, SendMessageType, SendMsg, SendMsgResponse,
    };
    use crate::adapters::onebot::sender::{OneBotSendError, OneBotSendMsgClient};
    use crate::delivery::OneBotSender;
    use crate::domain::{
        Endpoint, ImType, MessagePart, OneBotMessageType, OneBotRenderMessage, PeerType,
        RemoteChatId, RemoteDeliveryTarget, RenderItem,
    };

    fn ok_response_envelope(echo: &str) -> ApiResponseEnvelope {
        let IncomingPayload::Response(envelope) = IncomingPayload::parse_text(&format!(
            r#"{{ "status": "ok", "retcode": 0, "data": {{ "message_id": 900 }}, "echo": "{echo}" }}"#
        ))
        .unwrap() else {
            panic!("expected response payload");
        };
        envelope
    }

    /// A stand-in ConnectionActor: drains the mailbox, resolving each call with an OK response, and
    /// records the wire frames it observed.
    fn spawn_echo_responder(
        mut rx: mpsc::Receiver<ConnectionCommand>,
        sent: Arc<Mutex<Vec<String>>>,
    ) -> JoinHandle<()> {
        tokio::spawn(async move {
            let mut pending = PendingCalls::new();
            while let Some(command) = rx.recv().await {
                match command {
                    ConnectionCommand::Call {
                        echo,
                        wire_text,
                        reply,
                        ..
                    } => {
                        sent.lock().unwrap().push(wire_text);
                        pending.register(echo.clone(), reply);
                        pending.resolve(ok_response_envelope(&echo));
                    }
                    ConnectionCommand::Cancel { echo } => pending.cancel(&echo),
                }
            }
        })
    }

    fn make_parts(command_tx: mpsc::Sender<ConnectionCommand>) -> OneBotEndpointParts {
        OneBotEndpointParts::new(
            endpoint_identity(),
            command_tx,
            Arc::new(AtomicU64::new(1)),
            Duration::from_secs(1),
            EndpointBudgets::new(),
        )
    }

    #[tokio::test]
    async fn register_parts_preserves_configured_outbound_wire_budget() {
        let (tx, _rx) = mpsc::channel(8);
        let budget = OneBotOutboundWireBudget::new(134217728).unwrap();
        let parts = make_parts(tx).with_outbound_wire_budget(budget);
        let registry = OneBotEndpointRegistry::new();
        let _reg = registry.register_parts(&parts).await;
        let sender = registry
            .sender_for_endpoint(&endpoint_identity())
            .await
            .expect("registered");
        assert_eq!(sender.outbound_wire_budget(), budget);
        assert_eq!(parts.client().outbound_wire_budget(), budget);
    }

    #[tokio::test]
    async fn register_parts_with_commit_preserves_configured_outbound_wire_budget() {
        let (tx, _rx) = mpsc::channel(8);
        let budget = OneBotOutboundWireBudget::new(134217728).unwrap();
        let parts = make_parts(tx).with_outbound_wire_budget(budget);
        let registry = OneBotEndpointRegistry::new();
        let _reg = registry
            .register_parts_with_commit(&parts, |_endpoint, _id| {})
            .await;
        let sender = registry
            .sender_for_endpoint(&endpoint_identity())
            .await
            .expect("registered");
        assert_eq!(sender.outbound_wire_budget(), budget);
    }

    #[tokio::test]
    async fn budgets_for_uses_derived_resident_pool_from_wire_frame() {
        let budget = OneBotOutboundWireBudget::new(134217728).unwrap();
        let registry =
            OneBotEndpointRegistry::<OneBotEndpointClient>::with_outbound_wire_budget(budget);
        let minted = registry.budgets_for(&endpoint_identity()).await;
        assert_eq!(minted.byte_capacity(), budget.endpoint_byte_budget());
        assert!(minted.byte_capacity() > 256 * 1024 * 1024);
    }

    #[derive(Clone)]
    struct RecordingClient {
        endpoint: Endpoint,
        calls: Arc<Mutex<Vec<(Endpoint, SendMsg)>>>,
    }

    impl RecordingClient {
        fn new(endpoint: Endpoint) -> Self {
            Self {
                endpoint,
                calls: Arc::new(Mutex::new(Vec::new())),
            }
        }

        fn calls(&self) -> Vec<(Endpoint, SendMsg)> {
            self.calls.lock().unwrap().clone()
        }
    }

    impl OneBotSendMsgClient for RecordingClient {
        fn send_msg<'a>(
            &'a self,
            action: SendMsg,
        ) -> Pin<Box<dyn Future<Output = Result<SendMsgResponse, OneBotSendError>> + Send + 'a>>
        {
            Box::pin(async move {
                self.calls
                    .lock()
                    .unwrap()
                    .push((self.endpoint.clone(), action));
                Ok(SendMsgResponse {
                    message_id: format!("{}-900", self.endpoint.login_user_id),
                })
            })
        }
    }

    fn endpoint_identity() -> Endpoint {
        Endpoint::new(ImType::Qq, "10001")
    }

    fn other_endpoint_identity() -> Endpoint {
        Endpoint::new(ImType::Qq, "20002")
    }

    fn send_msg() -> SendMsg {
        SendMsg {
            message_type: Some(SendMessageType::Group),
            user_id: None,
            group_id: Some("42".to_owned()),
            message: Vec::new(),
            auto_escape: false,
        }
    }

    fn target(endpoint: Endpoint) -> RemoteDeliveryTarget {
        RemoteDeliveryTarget::new(endpoint, RemoteChatId(9), PeerType::Group, "42")
    }

    fn item() -> RenderItem<OneBotRenderMessage> {
        RenderItem::primary(OneBotRenderMessage {
            message_type: OneBotMessageType::Group,
            reply_to: None,
            parts: vec![MessagePart::text("hello")],
            content: "hello".to_owned(),
        })
    }

    #[tokio::test]
    async fn endpoint_parts_client_calls_through_connection_mailbox() {
        let (tx, rx) = mpsc::channel(8);
        let sent = Arc::new(Mutex::new(Vec::new()));
        let responder = spawn_echo_responder(rx, sent.clone());
        let parts = make_parts(tx);

        let response = parts.client().call(send_msg()).await.unwrap();

        assert_eq!(response.message_id, "900");
        drop(parts);
        responder.await.unwrap();
        let request: serde_json::Value = serde_json::from_str(&sent.lock().unwrap()[0]).unwrap();
        assert_eq!(request["action"], "send_msg");
    }

    #[tokio::test]
    async fn endpoint_parts_create_ingress_for_endpoint_identity() {
        let (tx, _rx) = mpsc::channel(8);
        let parts = make_parts(tx);

        let incoming = parts
            .endpoint()
            .handle_text(
                r#"{
                    "post_type": "message",
                    "time": 1710000000,
                    "self_id": 10001,
                    "message_type": "group",
                    "sub_type": "normal",
                    "message_id": 901,
                    "group_id": 42,
                    "user_id": 12345,
                    "message": [
                        { "type": "text", "data": { "text": "hello" } }
                    ],
                    "sender": {
                        "user_id": 12345,
                        "nickname": "Alice",
                        "card": "",
                        "role": "member"
                    }
                }"#,
                &mut PendingCalls::new(),
            )
            .unwrap();
        let input = parts.ingress().accept(incoming).unwrap();

        let crate::adapters::onebot::OneBotPipelineInput::Message(message) = input else {
            unreachable!();
        };
        assert_eq!(message.message.sender.display_name, "Alice");
    }

    #[tokio::test]
    async fn endpoint_parts_keep_endpoint_identity_for_registry_registration() {
        let (tx, _rx) = mpsc::channel(8);
        let parts = make_parts(tx);

        assert_eq!(parts.endpoint_identity(), endpoint_identity());
    }

    #[test]
    fn text_frame_sink_forwards_wire_text_to_writer_channel() {
        let (sink, mut receiver) = OneBotTextFrameSink::channel();

        sink.send("hello".to_owned()).unwrap();

        assert_eq!(receiver.try_recv().unwrap().text(), "hello");
    }

    #[test]
    fn text_frame_sink_reports_closed_writer_channel() {
        let (sink, receiver) = OneBotTextFrameSink::channel();
        drop(receiver);

        let error = sink.send("hello".to_owned()).unwrap_err();

        assert!(error.message.contains("writer is already closed"));
    }

    #[test]
    fn text_frame_sink_fast_fails_when_writer_queue_is_full() {
        // A peer that stops reading (receiver alive but never drained) fills the bounded queue. The
        // next push must fast-fail with the overloaded reason rather than grow without limit
        // (docs/actor-runtime.md §6.2). The receiver is held so the failure is Full, not Closed.
        let (sink, _receiver) = OneBotTextFrameSink::channel();
        for _ in 0..ONEBOT_WRITER_CHANNEL_CAPACITY {
            sink.send("frame".to_owned())
                .expect("queue has capacity until the bound is reached");
        }

        let error = sink.send("overflow".to_owned()).unwrap_err();

        assert!(error.message.contains("full"), "got: {}", error.message);
    }

    #[tokio::test]
    async fn endpoint_registry_routes_send_by_delivery_target_endpoint() {
        let registry = OneBotEndpointRegistry::new();
        let first = RecordingClient::new(endpoint_identity());
        let second = RecordingClient::new(other_endpoint_identity());
        registry
            .register_client(endpoint_identity(), first.clone())
            .await;
        registry
            .register_client(other_endpoint_identity(), second.clone())
            .await;

        let receipt = registry
            .send(&target(other_endpoint_identity()), &item())
            .await
            .unwrap();

        assert_eq!(receipt.remote_chat_id, RemoteChatId(9));
        assert_eq!(receipt.msg_id, "20002-900");
        assert!(first.calls().is_empty());
        assert_eq!(second.calls().len(), 1);
        assert_eq!(second.calls()[0].1.group_id.as_deref(), Some("42"));
    }

    #[tokio::test]
    async fn endpoint_registry_reports_missing_endpoint() {
        let registry = OneBotEndpointRegistry::<RecordingClient>::new();

        let error = registry
            .send(&target(endpoint_identity()), &item())
            .await
            .unwrap_err();

        assert!(error.message.contains("qq:10001"));
    }

    #[tokio::test]
    async fn endpoint_registry_lists_connected_endpoints_in_stable_order() {
        let registry = OneBotEndpointRegistry::new();
        registry
            .register_client(
                other_endpoint_identity(),
                RecordingClient::new(other_endpoint_identity()),
            )
            .await;
        registry
            .register_client(
                endpoint_identity(),
                RecordingClient::new(endpoint_identity()),
            )
            .await;

        let endpoints = registry.list_endpoints().await;

        assert_eq!(
            endpoints,
            vec![endpoint_identity(), other_endpoint_identity()]
        );
    }

    #[tokio::test]
    async fn endpoint_registration_unregisters_sender_for_closed_connection() {
        let registry = OneBotEndpointRegistry::new();
        let registration = registry
            .register_client(
                endpoint_identity(),
                RecordingClient::new(endpoint_identity()),
            )
            .await;

        assert_eq!(registration.endpoint(), &endpoint_identity());
        assert!(registry.contains_endpoint(&endpoint_identity()).await);

        let removed = registration.unregister().await;

        assert!(removed.is_some());
        assert!(!registry.contains_endpoint(&endpoint_identity()).await);
        let error = registry
            .send(&target(endpoint_identity()), &item())
            .await
            .unwrap_err();
        assert!(error.message.contains("not connected"));
    }

    #[tokio::test]
    async fn registration_commit_callback_runs_under_write_lock_with_matching_epoch() {
        let registry = OneBotEndpointRegistry::new();
        let registry_in_commit = registry.clone();
        let committed_id = Arc::new(AtomicU64::new(0));
        let committed_id_in_callback = committed_id.clone();
        let (tx, _rx) = mpsc::channel(8);
        let parts = make_parts(tx);

        let registration = registry
            .register_parts_with_commit(&parts, move |_endpoint, registration_id| {
                assert!(
                    registry_in_commit.inner.senders.try_read().is_err(),
                    "commit callback must run before the registry write lock is released",
                );
                committed_id_in_callback.store(registration_id, Ordering::SeqCst);
            })
            .await;

        assert_eq!(
            committed_id.load(Ordering::SeqCst),
            registration.registration_id(),
        );
    }

    #[tokio::test]
    async fn stale_endpoint_registration_does_not_remove_reconnected_sender() {
        let registry = OneBotEndpointRegistry::new();
        let stale_client = RecordingClient::new(endpoint_identity());
        let current_client = RecordingClient::new(endpoint_identity());
        let stale_registration = registry
            .register_client(endpoint_identity(), stale_client.clone())
            .await;
        assert!(stale_registration.is_current().await);
        registry
            .register_client(endpoint_identity(), current_client.clone())
            .await;
        assert!(!stale_registration.is_current().await);

        let removed = stale_registration.unregister().await;

        assert!(removed.is_none());
        assert!(registry.contains_endpoint(&endpoint_identity()).await);
        registry
            .send(&target(endpoint_identity()), &item())
            .await
            .unwrap();
        assert!(stale_client.calls().is_empty());
        assert_eq!(current_client.calls().len(), 1);
    }

    #[tokio::test]
    async fn budgets_are_shared_across_reconnect_generations() {
        // The per-endpoint byte + slot budgets must be registry-owned and reused
        // across reconnects — a flapping connection must not mint a fresh budget that evades the cap,
        // and a retained old-generation clone must draw from the SAME pool as the new generation.
        let registry = OneBotEndpointRegistry::<RecordingClient>::new();

        let first = registry.budgets_for(&endpoint_identity()).await;
        let second = registry.budgets_for(&endpoint_identity()).await;

        // Same endpoint → the SAME underlying semaphores (Arc identity), not freshly minted ones.
        assert!(Arc::ptr_eq(first.bytes(), second.bytes()));
        assert!(Arc::ptr_eq(first.slots(), second.slots()));
        assert!(Arc::ptr_eq(first.inbound_bytes(), second.inbound_bytes()));

        // A different endpoint gets its own independent budgets.
        let other = registry.budgets_for(&other_endpoint_identity()).await;
        assert!(!Arc::ptr_eq(first.bytes(), other.bytes()));
        assert!(!Arc::ptr_eq(first.slots(), other.slots()));
        assert!(!Arc::ptr_eq(first.inbound_bytes(), other.inbound_bytes()));
    }

    #[tokio::test]
    async fn in_flight_pipeline_budget_handle_keeps_the_group_alive_across_reconnect() {
        // A disconnect drops the registry client (the long-lived strong holder) while a
        // tg -> remote download may still hold only the PIPELINE's budget handle. That handle must
        // keep the WHOLE group (bytes + slots) upgradeable — the weak-map upgrade requires every
        // member strong — or the reconnect's budgets_for mints a fresh pool and the
        // cross-generation byte cap momentarily doubles.
        use crate::delivery::OneBotSender as _;

        let registry = OneBotEndpointRegistry::<RecordingClient>::new();
        let handle = registry
            .resident_byte_budget(&endpoint_identity())
            .await
            .expect("registry senders are budgeted");

        // No EndpointBudgets strong handle remains anywhere — only the pipeline's.
        let reconnected = registry.budgets_for(&endpoint_identity()).await;
        assert!(
            Arc::ptr_eq(reconnected.bytes(), &handle.semaphore),
            "a reconnect during an in-flight reservation must re-share the same byte pool"
        );
    }

    #[tokio::test]
    async fn budget_map_prunes_dangling_entries_and_stays_bounded() {
        // The budget map holds only weak handles, so endpoints whose every holder
        // has dropped do not keep entries (nor their `Semaphore` allocations) alive — a churn of
        // distinct identities (e.g. rotating x-self-id) cannot grow it without bound.
        let registry = OneBotEndpointRegistry::<RecordingClient>::new();

        // Acquire then immediately drop budgets for many distinct endpoints (no holder retained).
        for i in 0..50 {
            let ep = Endpoint::new(ImType::Qq, format!("bot-{i}"));
            drop(registry.budgets_for(&ep).await);
        }

        // The next acquire prunes the now-dangling entries; only the live one it returns remains.
        let ep = Endpoint::new(ImType::Qq, "kept");
        let _held = registry.budgets_for(&ep).await;
        let len = registry.budget_map_len().await;
        assert!(
            len <= 2,
            "dangling weak budget entries must be pruned, not accumulated (got {len})",
        );
    }
}
