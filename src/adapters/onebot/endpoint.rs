use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Weak};
use std::time::Duration;

use serde_json::Value;
use tokio::sync::{Semaphore, mpsc, oneshot};

use super::protocol::{
    ApiAction, ApiCallError, ApiRequest, ApiResponseEnvelope, Echo, IncomingPayload,
    IncomingRequest, OneBotEvent,
};

pub type PendingResult = Result<ApiResponseEnvelope, EndpointClosed>;

/// The per-connection in-flight API-call table, **owned by a single task** (the connection's
/// read loop / ConnectionActor) — no `Arc`, no `Mutex`. Register (outbound `call`), resolve
/// (inbound response) and cancel (caller timeout) all reach this table from that one task: the
/// register side arrives over the connection mailbox as a [`ConnectionCommand::Call`], the resolve
/// side from demuxed response frames, the cancel side as [`ConnectionCommand::Cancel`]. Because a
/// single task owns it, there is no shared mutable state to lock (docs/actor-runtime.md §6.2).
/// One in-flight outbound call: its reply channel plus a shared cancel flag for the wire frame
/// still queued to the writer. The flag is the SAME `Arc` carried by the frame in the writer
/// channel, so [`PendingCalls::cancel`] can mark a queued-but-unwritten frame for the writer to
/// skip.
#[derive(Debug)]
struct PendingEntry {
    reply: oneshot::Sender<PendingResult>,
    cancelled: Arc<AtomicBool>,
}

#[derive(Debug, Default)]
pub struct PendingCalls {
    pending: HashMap<String, PendingEntry>,
}

impl PendingCalls {
    pub fn new() -> Self {
        Self::default()
    }

    /// Record an outbound call's reply channel under its echo, with no writer-side cancel flag
    /// (the frame is not independently cancellable). Used by tests and non-`call` paths; the live
    /// actor uses [`register_cancellable`](Self::register_cancellable).
    pub fn register(&mut self, echo: String, reply: oneshot::Sender<PendingResult>) {
        self.register_cancellable(echo, reply, Arc::new(AtomicBool::new(false)));
    }

    /// Record an outbound call's reply channel under its echo together with the cancel handle of
    /// its queued wire frame. Called from the actor's mailbox arm after the frame is handed to the
    /// writer, so a later [`cancel`](Self::cancel) can stop the frame from being flushed late.
    pub fn register_cancellable(
        &mut self,
        echo: String,
        reply: oneshot::Sender<PendingResult>,
        cancelled: Arc<AtomicBool>,
    ) {
        self.pending.insert(echo, PendingEntry { reply, cancelled });
    }

    /// Drop a pending entry (caller-side timeout / cancel) and mark its still-queued wire frame so
    /// the writer skips it instead of flushing it after the call has already given up. A no-op for
    /// an unknown echo, so a `Cancel` racing a just-delivered response is
    /// harmless; setting the flag is harmless if the frame was already written (the response is
    /// then a [`EndpointIncoming::LateResponse`]) or already drained by the writer.
    pub fn cancel(&mut self, echo: &str) {
        if let Some(entry) = self.pending.remove(echo) {
            entry.cancelled.store(true, Ordering::Release);
        }
    }

    /// Remove every pending entry whose shared cancel flag is already set — the reliable, actor-side
    /// reclaim for a call abandoned by an external drop whose best-effort `Cancel` command was lost
    /// because the command mailbox was full. The flag is the SAME `Arc` the
    /// caller's `CancelOnDrop` guard sets, so a set flag means the caller has given up: dropping
    /// the entry's reply sender here is correct (nobody awaits it) and frees the table slot without
    /// waiting for connection teardown. Returns the count pruned (observability/tests). Safe on any
    /// cadence — a not-yet-cancelled entry is left intact, and an entry pruned just as its response
    /// arrives merely reclassifies that response as a [`EndpointIncoming::LateResponse`].
    pub fn prune_cancelled(&mut self) -> usize {
        let before = self.pending.len();
        self.pending
            .retain(|_, entry| !entry.cancelled.load(Ordering::Acquire));
        before - self.pending.len()
    }

    /// Resolve an inbound response against the table: deliver it to the matching waiter and report
    /// the classification for ingress mapping. An echo with no waiter (timed-out, cancelled, or
    /// never-ours) is a [`EndpointIncoming::LateResponse`].
    pub fn resolve(&mut self, response: ApiResponseEnvelope) -> EndpointIncoming {
        let Some(echo) = response
            .echo
            .as_ref()
            .and_then(Value::as_str)
            .map(str::to_owned)
        else {
            return EndpointIncoming::LateResponse(response);
        };
        let Some(entry) = self.pending.remove(echo.as_str()) else {
            return EndpointIncoming::LateResponse(response);
        };
        let _ = entry.reply.send(Ok(response));
        EndpointIncoming::MatchedResponse { echo }
    }

    /// Fail every in-flight call with [`EndpointClosed`] (connection teardown). Drains the table.
    /// Every entry here was registered *after* its wire frame was handed to the writer, so the
    /// frame may already have reached the socket: these failures are delivery-*unconfirmed*
    /// (`frame_handed_off: true`), not definitely-failed (docs/actor-runtime.md §6.4).
    ///
    /// Each entry's cancel flag is set first, so a frame still sitting in the writer queue at
    /// teardown is SKIPPED by the bounded writer drain rather than flushed — closing the teardown
    /// late-send window for an avoidable side effect. The irreducible mid-write race
    /// (a frame already inside the socket `send().await`) still surfaces to the caller as
    /// `DeliveryUnknown`.
    pub fn close(&mut self, reason: impl Into<String>) {
        let closed = EndpointClosed {
            reason: reason.into(),
            frame_handed_off: true,
        };
        for (_, entry) in self.pending.drain() {
            entry.cancelled.store(true, Ordering::Release);
            let _ = entry.reply.send(Err(closed.clone()));
        }
    }

    pub fn len(&self) -> usize {
        self.pending.len()
    }

    pub fn is_empty(&self) -> bool {
        self.pending.is_empty()
    }
}

/// A command delivered to a connection's ConnectionActor over its mailbox. Routing the outbound
/// `call` register through the mailbox is what makes [`PendingCalls`] single-task-owned (§6.2):
/// the actor is the only writer of the table.
#[derive(Debug)]
pub enum ConnectionCommand {
    /// Register a pending call and write its wire frame. `echo` is pre-assigned by the caller (a
    /// shared monotonic counter — id generation only, not shared mutable pending state) so the
    /// caller can decode the typed response itself. `cancelled` is created by the caller and shared
    /// with the queued [`crate::adapters::onebot::OneBotWireFrame`] + the pending entry: the caller
    /// sets it on timeout **directly** (mailbox-independent), so a saturated command mailbox can no
    /// longer lose the cancellation and let a timed-out frame flush late.
    Call {
        echo: String,
        wire_text: String,
        reply: oneshot::Sender<PendingResult>,
        cancelled: Arc<AtomicBool>,
    },
    /// Drop a pending entry whose caller has given up (timeout). Best-effort cleanup of the pending
    /// table; the late-send guard no longer depends on this arriving (the caller sets `cancelled`).
    Cancel { echo: String },
}

impl ConnectionCommand {
    /// Build a [`ConnectionCommand::Call`] together with the caller-held cancel handle. The caller
    /// stores the handle, sets it on timeout (mailbox-independent), and the actor
    /// reuses the SAME `Arc` for the queued wire frame and the pending entry, so cancelling it skips
    /// a still-queued frame regardless of whether a follow-up `Cancel` command can be enqueued.
    pub fn call(
        echo: String,
        wire_text: String,
        reply: oneshot::Sender<PendingResult>,
    ) -> (Self, Arc<AtomicBool>) {
        let cancelled = Arc::new(AtomicBool::new(false));
        (
            Self::Call {
                echo,
                wire_text,
                reply,
                cancelled: Arc::clone(&cancelled),
            },
            cancelled,
        )
    }
}

/// Stateless classifier for inbound OneBot frames. Parsing/classification carries no pending state
/// (that lives in [`PendingCalls`], owned by the actor); a [`IncomingPayload::Response`] is resolved
/// against the caller-supplied table.
#[derive(Debug, Clone, Copy, Default)]
pub struct OneBotEndpointCore;

impl OneBotEndpointCore {
    pub fn new() -> Self {
        Self
    }

    pub fn handle_text(
        &self,
        text: &str,
        pending: &mut PendingCalls,
    ) -> Result<EndpointIncoming, EndpointHandleError> {
        let payload = IncomingPayload::parse_text(text)?;
        Ok(self.handle_payload(payload, pending))
    }

    pub fn handle_payload(
        &self,
        payload: IncomingPayload,
        pending: &mut PendingCalls,
    ) -> EndpointIncoming {
        match payload {
            IncomingPayload::Event(event) => EndpointIncoming::Event(event),
            IncomingPayload::Response(response) => pending.resolve(response),
            IncomingPayload::Request(request) => EndpointIncoming::UnexpectedRequest(request),
            IncomingPayload::Unknown(raw) => EndpointIncoming::Unknown(raw),
        }
    }
}

/// Classify a frame with no pending table (callers that only ever see events — tests, the ingress
/// helpers exercised without an outbound call). Any response is reported as
/// [`EndpointIncoming::LateResponse`] since there is nothing to resolve it against.
pub fn classify_text(text: &str) -> Result<EndpointIncoming, EndpointHandleError> {
    OneBotEndpointCore::new().handle_text(text, &mut PendingCalls::new())
}

/// Upper bound on a single serialized OneBot wire frame (the JSON `ApiRequest`, including any inline
/// `base64://` media). Bounds the outbound memory and keeps the frame within a typical OneBot peer's
/// inbound WebSocket message limit. Enforced *after* serialization so it covers base64 expansion,
/// JSON overhead, AND multi-segment accumulation that a per-media raw cap alone would miss.
/// A per-media early guard lives in `sender.rs`.
///
/// This is the **root** of the Telegram→OneBot outbound size chain. Inline raw size, the default
/// Telegram download cap, and per-item resident reservation are derived from it (base64 is 4/3,
/// plus a small JSON slack so a max-size payload plus envelope still fits). Inbound OneBot WS
/// limits are a different direction and stay independent.
pub const ONEBOT_MAX_WIRE_FRAME_BYTES: usize = 64 * 1024 * 1024;

/// Bytes reserved inside [`ONEBOT_MAX_WIRE_FRAME_BYTES`] for JSON keys, `base64://`, filename and
/// other envelope — so a max-size media's base64 does not land *exactly* on the frame cap and then
/// fail the post-serialize check. The serialize-time [`wire_frame_within_budget`] check remains
/// authoritative.
pub const ONEBOT_WIRE_FRAME_JSON_SLACK_BYTES: usize = 64 * 1024;

/// base64-encoded length of `raw_len` raw bytes — 4 output chars per 3 input bytes, padded up.
pub const fn onebot_base64_wire_len(raw_len: usize) -> usize {
    raw_len.div_ceil(3).saturating_mul(4)
}

/// Largest raw length whose base64 encoding fits in `wire_budget` bytes (no JSON). `budget/4*3`
/// matches the encoder's 4 chars / 3 bytes grouping.
pub const fn onebot_max_raw_for_base64_budget(wire_budget: usize) -> usize {
    wire_budget / 4 * 3
}

/// Largest raw media that can be inlined in one outbound frame after base64, leaving
/// [`ONEBOT_WIRE_FRAME_JSON_SLACK_BYTES`] for the JSON envelope. ~48 MiB at the default 64 MiB frame.
pub const ONEBOT_MAX_INLINE_RAW_BYTES: usize = onebot_max_raw_for_base64_budget(
    ONEBOT_MAX_WIRE_FRAME_BYTES.saturating_sub(ONEBOT_WIRE_FRAME_JSON_SLACK_BYTES),
);

/// Resident bytes one inlined media charges: raw + its base64 (the pipeline's pre-download
/// reservation). ~7/3 of the raw size.
pub const fn onebot_inline_resident_bytes(raw_len: usize) -> usize {
    raw_len.saturating_add(onebot_base64_wire_len(raw_len))
}

/// Whether a serialized wire frame of `len` bytes is within [`ONEBOT_MAX_WIRE_FRAME_BYTES`].
pub fn wire_frame_within_budget(len: usize) -> bool {
    OneBotOutboundWireBudget::default().allows_wire_frame(len)
}

/// Process-wide outbound OneBot wire budget: the serialized JSON frame cap and the raw-inline
/// size derived from it. Default matches [`ONEBOT_MAX_WIRE_FRAME_BYTES`]; composition root may
/// override from `[http.onebot].outbound_max_wire_frame_bytes`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OneBotOutboundWireBudget {
    max_wire_frame_bytes: usize,
}

impl OneBotOutboundWireBudget {
    pub const DEFAULT: Self = Self {
        max_wire_frame_bytes: ONEBOT_MAX_WIRE_FRAME_BYTES,
    };

    /// `max_wire_frame_bytes` must leave at least 4 bytes after JSON slack so the derived
    /// inline raw cap is non-zero (`(frame − slack) / 4 * 3`), and one max-size media's
    /// raw+base64 must fit in `u32` (pipeline `acquire_many` is `u32`). The derived pool
    /// must also fit [`Semaphore::MAX_PERMITS`].
    pub fn new(max_wire_frame_bytes: usize) -> Option<Self> {
        let budget = Self {
            max_wire_frame_bytes,
        };
        (budget.max_inline_raw_bytes() > 0
            && budget.item_resident_bytes() <= u32::MAX as usize
            && budget.endpoint_byte_budget() <= Semaphore::MAX_PERMITS)
            .then_some(budget)
    }

    pub fn max_wire_frame_bytes(self) -> usize {
        self.max_wire_frame_bytes
    }

    pub fn max_inline_raw_bytes(self) -> usize {
        onebot_max_raw_for_base64_budget(
            self.max_wire_frame_bytes
                .saturating_sub(ONEBOT_WIRE_FRAME_JSON_SLACK_BYTES),
        )
    }

    pub fn allows_wire_frame(self, len: usize) -> bool {
        len <= self.max_wire_frame_bytes
    }

    pub fn allows_inline_raw(self, raw_len: usize) -> bool {
        raw_len <= self.max_inline_raw_bytes()
    }

    /// Resident bytes a max-size inlined media charges: raw + base64 of [`Self::max_inline_raw_bytes`].
    pub fn item_resident_bytes(self) -> usize {
        onebot_inline_resident_bytes(self.max_inline_raw_bytes())
    }

    /// Per-endpoint outbound resident pool: at least [`ONEBOT_ENDPOINT_BYTE_BUDGET`], otherwise
    /// enough for [`ONEBOT_ENDPOINT_MAX_SIZE_MEDIA_SLOTS`] concurrent max-size media.
    pub fn endpoint_byte_budget(self) -> usize {
        ONEBOT_ENDPOINT_BYTE_BUDGET.max(
            self.item_resident_bytes()
                .saturating_mul(ONEBOT_ENDPOINT_MAX_SIZE_MEDIA_SLOTS),
        )
    }
}

impl Default for OneBotOutboundWireBudget {
    fn default() -> Self {
        Self::DEFAULT
    }
}

/// Per-endpoint **resident-byte budget**, reserved by the pipeline (`telegram_to_remote`) BEFORE it
/// downloads media and held through delivery. It bounds the RAW
/// media bytes + their base64 resident per endpoint across all concurrent lanes — known-size media
/// are gated before download; size-unknown media are reserved at the enricher's per-download cap and
/// shrunk to actual after download (see `delivery::inline_media_reservation_bytes` and
/// `ResidentReservation`, docs/actor-runtime.md §6.6). The *authoritative* per-frame wire-size bound
/// stays the post-serialize [`wire_frame_within_budget`] check; this budget is the resident-bytes
/// cap. The pipeline reservation covers the whole lifetime, so the sender stage does not acquire it.
/// The semaphore is owned by the registry per endpoint identity and **shared across reconnect
/// generations**, so a flapping connection cannot mint a fresh budget and a
/// retained old-generation client clone draws from the same pool. Each reserved unit is raw + its
/// base64 (~7/3). At the default inline raw cap ([`ONEBOT_MAX_INLINE_RAW_BYTES`] ≈ 48 MiB) one
/// max-size media reserves ~112 MiB, so 256 MiB holds ≈2 concurrent default-max-size media — many
/// more for typical small media; size-unknown media briefly over-reserve at the cap until shrunk.
pub const ONEBOT_ENDPOINT_BYTE_BUDGET: usize = 256 * 1024 * 1024;

/// Concurrent max-size media the outbound resident pool is sized to hold when the wire frame
/// is raised above default.
pub const ONEBOT_ENDPOINT_MAX_SIZE_MEDIA_SLOTS: usize = 2;

/// Per-endpoint **inbound resident-byte budget**, the inbound mirror of
/// [`ONEBOT_ENDPOINT_BYTE_BUDGET`]: inline `base64://` media decoded at the normalizer charges it
/// (predicted from the encoded length BEFORE decode) and the permit rides the pipeline item's
/// `ResidentGuard` until its lane job completes — covering the event channel, the per-lane
/// mailbox, and in-flight processing. Without it the only inbound bound was item COUNTS
/// (1024-deep event channel × 256-deep lane mailboxes), which prices to tens of GiB of decoded
/// bytes behind a slow Telegram upload. Admission is non-blocking: an inline media that cannot
/// reserve degrades to the same placeholder as an over-cap download, and the message still flows.
/// Registry-owned per endpoint identity and shared across reconnect generations, like the others.
pub const ONEBOT_ENDPOINT_INBOUND_BYTE_BUDGET: usize = 256 * 1024 * 1024;

/// Per-endpoint cap on the number of **concurrently in-flight outbound calls** (awaiting a reply),
/// independent of their byte weight. A flood of zero-/small-weight calls (plain API calls with no
/// inline media, fallback text) charges ≈0 against [`ONEBOT_ENDPOINT_BYTE_BUDGET`], and
/// `acquire_many(0)` cannot bound a *count* — so the byte budget alone cannot limit how many calls
/// are outstanding. This slot budget is acquired in
/// [`OneBotEndpointClient::call`] — covering EVERY call path, not just `send_msg` — and held (RAII)
/// until the call resolves, so an abandoned call frees its slot on drop even when its cleanup
/// `Cancel` is lost. Like the byte budget it is registry-owned and shared across reconnect
/// generations. Overload (all slots busy) fails the call within its own timeout as a *definite*
/// non-delivery (the frame never left this process), never an unbounded queue.
pub const ONEBOT_ENDPOINT_MAX_IN_FLIGHT_CALLS: usize = 256;

/// The per-endpoint resource budgets, shared by every clone of an endpoint's client AND across
/// reconnect generations. Owned by the [`OneBotEndpointRegistry`](super::OneBotEndpointRegistry)
/// keyed by endpoint identity, so a reconnect reuses the SAME budgets rather than minting fresh
/// ones a flapping connection could multiply past the cap.
#[derive(Clone, Debug)]
pub struct EndpointBudgets {
    /// Resident raw-media + base64 bytes, reserved by the pipeline before download and held through
    /// delivery ([`OneBotOutboundWireBudget::endpoint_byte_budget`]).
    bytes: Arc<Semaphore>,
    /// In-flight call-count slots ([`ONEBOT_ENDPOINT_MAX_IN_FLIGHT_CALLS`]).
    slots: Arc<Semaphore>,
    /// Inbound resident bytes for inline media decoded at the normalizer
    /// ([`ONEBOT_ENDPOINT_INBOUND_BYTE_BUDGET`]).
    inbound_bytes: Arc<Semaphore>,
    /// Semaphore permit total for [`Self::bytes`] — the pipeline uses this as `ResidentByteBudget.capacity`.
    byte_capacity: usize,
}

impl EndpointBudgets {
    pub fn new() -> Self {
        Self::from_outbound_wire_budget(OneBotOutboundWireBudget::default())
    }

    pub fn from_outbound_wire_budget(budget: OneBotOutboundWireBudget) -> Self {
        Self::with_capacities(
            budget.endpoint_byte_budget(),
            ONEBOT_ENDPOINT_MAX_IN_FLIGHT_CALLS,
            ONEBOT_ENDPOINT_INBOUND_BYTE_BUDGET,
        )
    }

    /// Build budgets with explicit capacities. Production uses [`Self::from_outbound_wire_budget`];
    /// this is for tests that need to drive a small cap deterministically.
    pub fn with_capacities(
        byte_budget: usize,
        slot_budget: usize,
        inbound_byte_budget: usize,
    ) -> Self {
        Self {
            bytes: Arc::new(Semaphore::new(byte_budget)),
            slots: Arc::new(Semaphore::new(slot_budget)),
            inbound_bytes: Arc::new(Semaphore::new(inbound_byte_budget)),
            byte_capacity: byte_budget,
        }
    }

    pub fn byte_capacity(&self) -> usize {
        self.byte_capacity
    }

    /// The resident raw-media + base64 byte budget (reserved by the pipeline before download).
    pub fn bytes(&self) -> &Arc<Semaphore> {
        &self.bytes
    }

    /// The in-flight call-count slot budget (one slot per [`OneBotEndpointClient::call`]).
    pub fn slots(&self) -> &Arc<Semaphore> {
        &self.slots
    }

    /// The inbound resident-byte budget charged by the normalizer for inline `base64://` media.
    pub fn inbound_bytes(&self) -> &Arc<Semaphore> {
        &self.inbound_bytes
    }

    /// Downgrade to a weak handle for the registry's budget map. The map holds only weak references,
    /// so it cannot keep budgets (and their `Semaphore` allocations) alive for endpoints with no live
    /// holder — a churn of distinct endpoint identities (e.g. rotating `x-self-id`) cannot grow it
    /// without bound. A reconnect upgrades the weak to re-share the SAME
    /// budgets while ANY holder (a current/old-generation client or an in-flight call) is still alive,
    /// preserving the cross-generation cap.
    pub fn downgrade(&self) -> EndpointBudgetsWeak {
        EndpointBudgetsWeak {
            bytes: Arc::downgrade(&self.bytes),
            slots: Arc::downgrade(&self.slots),
            inbound_bytes: Arc::downgrade(&self.inbound_bytes),
            byte_capacity: self.byte_capacity,
        }
    }
}

impl Default for EndpointBudgets {
    fn default() -> Self {
        Self::new()
    }
}

/// A weak handle to [`EndpointBudgets`] held by the registry's per-endpoint budget map.
/// It upgrades while any strong holder remains — re-sharing the budgets across a
/// reconnect — and once every holder has dropped it dangles and is pruned, so the map stays
/// bounded by the set of endpoints with a LIVE holder, not by every identity ever seen.
#[derive(Clone, Debug)]
pub struct EndpointBudgetsWeak {
    bytes: Weak<Semaphore>,
    slots: Weak<Semaphore>,
    inbound_bytes: Weak<Semaphore>,
    byte_capacity: usize,
}

impl EndpointBudgetsWeak {
    /// Re-share the live budgets if any strong holder remains; `None` once all have dropped.
    pub fn upgrade(&self) -> Option<EndpointBudgets> {
        Some(EndpointBudgets {
            bytes: self.bytes.upgrade()?,
            slots: self.slots.upgrade()?,
            inbound_bytes: self.inbound_bytes.upgrade()?,
            byte_capacity: self.byte_capacity,
        })
    }

    /// Whether a strong holder still exists (used to prune dangling entries from the budget map).
    pub fn is_live(&self) -> bool {
        self.bytes.strong_count() > 0 && self.slots.strong_count() > 0
    }
}

/// Arms a cancel flag for an in-flight call's queued wire frame. If the `call()` future is dropped
/// for ANY reason after the frame was handed off — caller timeout, connection closed, OR the caller
/// task being aborted / the future dropped by an upper `select!` — the flag is set so the writer
/// SKIPS the still-queued frame instead of flushing a side effect the caller has abandoned.
/// Disarmed only once a response actually arrives (the frame was then truly sent).
struct CancelOnDrop {
    cancelled: Arc<AtomicBool>,
    command_tx: mpsc::Sender<ConnectionCommand>,
    echo: String,
    armed: bool,
}

impl CancelOnDrop {
    fn armed(
        cancelled: Arc<AtomicBool>,
        command_tx: mpsc::Sender<ConnectionCommand>,
        echo: String,
    ) -> Self {
        Self {
            cancelled,
            command_tx,
            echo,
            armed: true,
        }
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        if self.armed {
            // Skip the still-queued frame (the writer checks this flag), AND best-effort clean the
            // pending table so an externally-dropped call doesn't leave an orphan entry that lingers
            // until teardown. The `Cancel` is dropped silently if the mailbox is full;
            // the actor's skip-cancelled-Call guard and teardown's `pending.close()` are the
            // backstops.
            self.cancelled.store(true, Ordering::Release);
            let _ = self.command_tx.try_send(ConnectionCommand::Cancel {
                echo: self.echo.clone(),
            });
        }
    }
}

/// A cloneable handle a [`crate::delivery::OneBotSender`]/enricher uses to issue outbound API calls.
///
/// It does not own the pending table: it assigns an echo from a shared counter, builds the wire
/// frame (so the typed decode stays on this side), and hands a [`ConnectionCommand::Call`] to the
/// connection's actor over a bounded mailbox. The actor registers the pending entry and writes the
/// frame, then resolves it when the response is demuxed (docs/actor-runtime.md §5.3 / §6.2).
#[derive(Debug, Clone)]
pub struct OneBotEndpointClient {
    command_tx: mpsc::Sender<ConnectionCommand>,
    next_echo: Arc<AtomicU64>,
    timeout: Duration,
    /// Per-endpoint resource budgets (resident raw-media + base64 bytes, reserved by the pipeline
    /// before download; + in-flight call count), shared across every clone of this client AND across
    /// reconnect generations (registry-owned).
    budgets: EndpointBudgets,
    outbound_wire_budget: OneBotOutboundWireBudget,
}

impl OneBotEndpointClient {
    pub fn new(
        command_tx: mpsc::Sender<ConnectionCommand>,
        next_echo: Arc<AtomicU64>,
        timeout: Duration,
        budgets: EndpointBudgets,
    ) -> Self {
        Self {
            command_tx,
            next_echo,
            timeout,
            budgets,
            outbound_wire_budget: OneBotOutboundWireBudget::default(),
        }
    }

    pub fn with_outbound_wire_budget(mut self, budget: OneBotOutboundWireBudget) -> Self {
        self.outbound_wire_budget = budget;
        self
    }

    pub fn outbound_wire_budget(&self) -> OneBotOutboundWireBudget {
        self.outbound_wire_budget
    }

    pub async fn call<A>(&self, action: A) -> Result<A::Response, EndpointClientError>
    where
        A: ApiAction,
    {
        // ONE absolute deadline bounds the in-flight-call-slot wait, the mailbox enqueue AND the
        // reply wait, so no single stage can make the call exceed its timeout. Computed first so the
        // slot acquisition below is bounded too. This runs on a ChatActor job task, never the demux
        // loop, so blocking here cannot recreate the §6.1 deadlock cycle (the actor keeps draining
        // its mailbox while reading frames).
        let deadline = tokio::time::Instant::now() + self.timeout;

        // Independent in-flight-call cap: bound the NUMBER of concurrent outbound
        // calls, not just their bytes — a flood of zero-weight calls would otherwise slip past the
        // byte budget (`acquire_many(0)` limits nothing). Acquired here so EVERY call path is
        // covered (not just `send_msg`), BEFORE encoding, and held (RAII) for the whole call so an
        // abandoned call frees its slot on drop even if its cleanup `Cancel` is later lost. A
        // saturated endpoint fails the call as a *definite* non-delivery within its own timeout.
        let _call_slot = match tokio::time::timeout_at(deadline, self.budgets.slots().acquire())
            .await
        {
            Ok(Ok(permit)) => permit,
            Ok(Err(_closed)) => {
                return Err(EndpointClientError::Send(OneBotWireSendError::new(
                    "OneBot endpoint is shutting down (call-slot budget closed)",
                )));
            }
            Err(_) => {
                return Err(EndpointClientError::Send(OneBotWireSendError::new(
                    "OneBot endpoint in-flight call limit reached; call timed out before a slot was free",
                )));
            }
        };

        let echo = Echo::new(format!(
            "tp-{}",
            self.next_echo.fetch_add(1, Ordering::Relaxed)
        ));
        let request = ApiRequest::new(echo.clone(), action);
        let wire_text = serde_json::to_string(&request.to_wire()?)?;
        // Opt-in raw-frame trace of the outbound action (`onebot_wire=debug`); no-op otherwise.
        super::log_wire_frame("send", &wire_text);
        // Authoritative wire-frame budget: catches base64 expansion + JSON overhead + multi-segment
        // accumulation before the frame is handed off (so it is a *definite* non-delivery).
        if !self.outbound_wire_budget.allows_wire_frame(wire_text.len()) {
            return Err(EndpointClientError::WireTooLarge {
                size: wire_text.len(),
                max: self.outbound_wire_budget.max_wire_frame_bytes(),
            });
        }
        let (reply_tx, reply_rx) = oneshot::channel();
        let (command, cancelled) =
            ConnectionCommand::call(echo.as_str().to_owned(), wire_text, reply_tx);

        // The absolute `deadline` (computed at the top, covering the slot wait too) also bounds BOTH
        // the mailbox enqueue AND the reply wait, so a full/wedged command mailbox can no longer make
        // the call exceed its timeout at the enqueue stage.
        //
        // A send error means the actor is gone; a send TIMEOUT means the mailbox stayed full. In both
        // cases the frame was never handed off — a definite non-delivery, so the caller may retry.
        match tokio::time::timeout_at(deadline, self.command_tx.send(command)).await {
            Ok(Ok(())) => {}
            Ok(Err(_)) => {
                return Err(EndpointClientError::Send(OneBotWireSendError::new(
                    "OneBot connection is no longer running",
                )));
            }
            Err(_) => {
                return Err(EndpointClientError::Send(OneBotWireSendError::new(
                    "OneBot command mailbox full; call timed out before the frame was enqueued",
                )));
            }
        }

        // Frame handed off: arm the drop guard so an abandoned call — caller timeout OR the future
        // being dropped externally (task abort / upper `select!` giving up) — cancels the still-
        // queued frame AND best-effort cleans the pending table. Disarmed
        // only when a response actually arrives.
        let mut cancel_guard =
            CancelOnDrop::armed(cancelled, self.command_tx.clone(), echo.as_str().to_owned());

        match tokio::time::timeout_at(deadline, reply_rx).await {
            Ok(Ok(Ok(response))) => {
                // A response arrived: the frame was written and acknowledged — keep it.
                cancel_guard.disarm();
                response
                    .decode_for(&request)
                    .map_err(|error| EndpointClientError::Call(EndpointCallError::Api(error)))
            }
            // Connection closed / reply dropped / timed out: the guard (still armed) cancels the
            // queued frame AND best-effort enqueues `Cancel` to clean the pending table when it
            // drops on return — so we no longer need an explicit `try_send(Cancel)` here.
            Ok(Ok(Err(closed))) => {
                Err(EndpointClientError::Call(EndpointCallError::Closed(closed)))
            }
            Ok(Err(_)) => Err(EndpointClientError::Call(
                EndpointCallError::ResponseChannelClosed,
            )),
            Err(_) => Err(EndpointClientError::Call(EndpointCallError::Timeout)),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OneBotWireSendError {
    pub message: String,
}

impl OneBotWireSendError {
    pub fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
        }
    }
}

impl std::fmt::Display for OneBotWireSendError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for OneBotWireSendError {}

#[derive(Debug, thiserror::Error)]
pub enum EndpointClientError {
    #[error("failed to serialize OneBot request: {0}")]
    Serialize(#[from] serde_json::Error),

    #[error("failed to send OneBot request: {0}")]
    Send(OneBotWireSendError),

    #[error("OneBot wire frame too large to send: {size} bytes exceeds the {max}-byte budget")]
    WireTooLarge { size: usize, max: usize },

    #[error("OneBot call failed: {0}")]
    Call(#[from] EndpointCallError),
}

#[derive(Debug, Clone, PartialEq)]
pub enum EndpointIncoming {
    Event(Box<OneBotEvent>),
    MatchedResponse { echo: String },
    LateResponse(ApiResponseEnvelope),
    UnexpectedRequest(IncomingRequest),
    Unknown(Value),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EndpointClosed {
    pub reason: String,
    /// `true` if the call's wire frame had already been handed to the writer before the channel
    /// closed — it may have reached the socket, so delivery is *unconfirmed* (→ `DeliveryUnknown`).
    /// `false` if the call was rejected before any write (writer queue full/dead, or still buffered
    /// at teardown) — the frame *definitely* never reached the socket (→ `DeliveryFailed`).
    /// See docs/actor-runtime.md §6.4.
    pub frame_handed_off: bool,
}

#[derive(Debug, thiserror::Error)]
pub enum EndpointHandleError {
    #[error("failed to parse OneBot payload: {0}")]
    Parse(#[from] serde_json::Error),
}

#[derive(Debug, thiserror::Error)]
pub enum EndpointCallError {
    #[error("OneBot call timed out")]
    Timeout,

    #[error("OneBot endpoint closed: {0:?}")]
    Closed(EndpointClosed),

    #[error("OneBot response channel closed before a response arrived")]
    ResponseChannelClosed,

    #[error("OneBot API error: {0}")]
    Api(#[from] ApiCallError),
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    use serde_json::{Value, json};
    use tokio::sync::{mpsc, oneshot};
    use tokio::task::JoinHandle;

    use super::{
        ConnectionCommand, EndpointBudgets, EndpointCallError, EndpointClientError, EndpointClosed,
        EndpointIncoming, OneBotEndpointClient, PendingCalls, classify_text,
    };
    use crate::adapters::onebot::protocol::{
        ApiResponseEnvelope, IncomingPayload, SendMessageType, SendMsg,
    };

    fn send_msg() -> SendMsg {
        SendMsg {
            message_type: Some(SendMessageType::Group),
            user_id: None,
            group_id: Some("42".to_owned()),
            message: Vec::new(),
            auto_escape: false,
        }
    }

    fn ok_response_envelope(echo: &str) -> ApiResponseEnvelope {
        let payload = IncomingPayload::parse_text(&format!(
            r#"{{
                "status": "ok",
                "retcode": 0,
                "data": {{ "message_id": 900 }},
                "echo": "{echo}"
            }}"#
        ))
        .unwrap();
        let IncomingPayload::Response(envelope) = payload else {
            panic!("expected response payload");
        };
        envelope
    }

    fn failed_response_envelope(echo: &str) -> ApiResponseEnvelope {
        let payload = IncomingPayload::parse_text(&format!(
            r#"{{
                "status": "failed",
                "retcode": 1404,
                "data": {{ "message": "unknown action" }},
                "echo": "{echo}"
            }}"#
        ))
        .unwrap();
        let IncomingPayload::Response(envelope) = payload else {
            panic!("expected response payload");
        };
        envelope
    }

    fn client(
        command_tx: mpsc::Sender<ConnectionCommand>,
        timeout: Duration,
    ) -> OneBotEndpointClient {
        OneBotEndpointClient::new(
            command_tx,
            Arc::new(AtomicU64::new(1)),
            timeout,
            EndpointBudgets::new(),
        )
    }

    /// A client whose call-slot budget is pre-shrunk to `slots`, so the in-flight call cap can be
    /// exercised deterministically.
    fn client_with_slots(
        command_tx: mpsc::Sender<ConnectionCommand>,
        timeout: Duration,
        budgets: EndpointBudgets,
    ) -> OneBotEndpointClient {
        OneBotEndpointClient::new(command_tx, Arc::new(AtomicU64::new(1)), timeout, budgets)
    }

    /// A stand-in ConnectionActor: drains the mailbox, registering then immediately resolving each
    /// call with an OK response — exercising the real client + PendingCalls + oneshot path without a
    /// socket. Returns the wire frames it observed.
    fn spawn_echo_responder(mut rx: mpsc::Receiver<ConnectionCommand>) -> JoinHandle<Vec<String>> {
        tokio::spawn(async move {
            let mut pending = PendingCalls::new();
            let mut sent = Vec::new();
            while let Some(command) = rx.recv().await {
                match command {
                    ConnectionCommand::Call {
                        echo,
                        wire_text,
                        reply,
                        ..
                    } => {
                        sent.push(wire_text);
                        pending.register(echo.clone(), reply);
                        pending.resolve(ok_response_envelope(&echo));
                    }
                    ConnectionCommand::Cancel { echo } => pending.cancel(&echo),
                }
            }
            sent
        })
    }

    #[test]
    fn pending_resolve_matches_registered_echo_and_drains() {
        let mut pending = PendingCalls::new();
        let (tx, mut rx) = oneshot::channel();
        pending.register("tp-1".to_owned(), tx);

        let incoming = pending.resolve(ok_response_envelope("tp-1"));

        assert_eq!(
            incoming,
            EndpointIncoming::MatchedResponse {
                echo: "tp-1".to_owned()
            }
        );
        assert_eq!(pending.len(), 0);
        assert!(matches!(rx.try_recv(), Ok(Ok(_))));
    }

    #[test]
    fn pending_resolve_without_waiter_is_late_response() {
        let mut pending = PendingCalls::new();
        assert!(matches!(
            pending.resolve(ok_response_envelope("missing")),
            EndpointIncoming::LateResponse(_)
        ));
    }

    #[test]
    fn pending_close_fails_all_waiters() {
        let mut pending = PendingCalls::new();
        let (tx, mut rx) = oneshot::channel();
        pending.register("tp-1".to_owned(), tx);

        pending.close("disconnect");

        assert_eq!(pending.len(), 0);
        assert!(matches!(rx.try_recv(), Ok(Err(EndpointClosed { .. }))));
    }

    #[test]
    fn pending_close_cancels_queued_frames_for_the_writer_drain() {
        // Teardown must mark each queued frame cancelled so the bounded writer drain skips it
        // rather than flushing an avoidable side effect after the call was failed with Closed.
        let mut pending = PendingCalls::new();
        let (tx, mut rx) = oneshot::channel();
        let cancelled = Arc::new(AtomicBool::new(false));
        pending.register_cancellable("tp-1".to_owned(), tx, Arc::clone(&cancelled));

        pending.close("server shutting down");

        assert!(
            cancelled.load(Ordering::Acquire),
            "teardown must cancel still-queued frames so the writer drain skips them",
        );
        assert!(matches!(
            rx.try_recv(),
            Ok(Err(EndpointClosed {
                frame_handed_off: true,
                ..
            }))
        ));
    }

    #[test]
    fn wire_frame_budget_rejects_oversized_total_frame() {
        // The authoritative total-frame guard: it checks the SERIALIZED wire length,
        // so it catches base64 expansion + JSON overhead AND multi-segment accumulation (many
        // individually-legal media segments summing past the budget) that a per-media cap misses.
        assert!(super::wire_frame_within_budget(
            super::ONEBOT_MAX_WIRE_FRAME_BYTES
        ));
        assert!(!super::wire_frame_within_budget(
            super::ONEBOT_MAX_WIRE_FRAME_BYTES + 1
        ));
        assert!(super::wire_frame_within_budget(1024));
    }

    #[test]
    fn outbound_raw_cap_is_derived_from_the_wire_frame() {
        // A max-size payload's base64 plus the JSON slack must still fit in the frame; one extra
        // raw byte must not.
        let cap = super::ONEBOT_MAX_INLINE_RAW_BYTES;
        let slack = super::ONEBOT_WIRE_FRAME_JSON_SLACK_BYTES;
        let frame = super::ONEBOT_MAX_WIRE_FRAME_BYTES;
        assert_eq!(cap, super::onebot_max_raw_for_base64_budget(frame - slack));
        assert!(super::onebot_base64_wire_len(cap).saturating_add(slack) <= frame);
        assert!(super::onebot_base64_wire_len(cap + 1).saturating_add(slack) > frame);
        assert_eq!(
            super::onebot_inline_resident_bytes(cap),
            cap + super::onebot_base64_wire_len(cap)
        );
        assert!(super::OneBotOutboundWireBudget::new(65537).is_none());
        assert!(super::OneBotOutboundWireBudget::new(frame).is_some());
        assert!(
            super::OneBotOutboundWireBudget::new(4 * 1024 * 1024 * 1024).is_none(),
            "a frame whose item resident exceeds u32 must be rejected",
        );
        let default = super::OneBotOutboundWireBudget::default();
        assert_eq!(
            default.endpoint_byte_budget(),
            super::ONEBOT_ENDPOINT_BYTE_BUDGET,
            "default frame: 2×item resident is below the 256 MiB floor",
        );
        let raised = super::OneBotOutboundWireBudget::new(256 * 1024 * 1024).unwrap();
        assert_eq!(
            raised.endpoint_byte_budget(),
            raised
                .item_resident_bytes()
                .saturating_mul(super::ONEBOT_ENDPOINT_MAX_SIZE_MEDIA_SLOTS),
        );
        assert!(raised.endpoint_byte_budget() > super::ONEBOT_ENDPOINT_BYTE_BUDGET);
        let budgets = super::EndpointBudgets::from_outbound_wire_budget(raised);
        let cap = budgets.byte_capacity();
        let upgraded = budgets.downgrade().upgrade().expect("strong holder live");
        assert_eq!(upgraded.byte_capacity(), cap);
    }

    #[test]
    fn pending_cancel_then_late_response_is_benign() {
        let mut pending = PendingCalls::new();
        let (tx, mut rx) = oneshot::channel();
        pending.register("tp-1".to_owned(), tx);

        pending.cancel("tp-1");
        // The waiter's receiver was dropped by cancel; a late response now has no match.
        assert!(matches!(
            pending.resolve(ok_response_envelope("tp-1")),
            EndpointIncoming::LateResponse(_)
        ));
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn classify_text_classifies_event_without_pending() {
        let incoming = classify_text(
            r#"{
                "post_type": "message",
                "time": 1710000000,
                "self_id": 10001,
                "message_type": "group",
                "sub_type": "normal",
                "message_id": 901,
                "group_id": 42,
                "user_id": 12345,
                "message": [ { "type": "text", "data": { "text": "hi" } } ],
                "sender": { "user_id": 12345, "nickname": "Alice", "card": "", "role": "member" }
            }"#,
        )
        .unwrap();
        assert!(matches!(incoming, EndpointIncoming::Event(_)));
    }

    // The failure surface of the string-format tolerance: before `message` accepted the CQ-code
    // string shape, this frame failed event decoding and the WHOLE event was dropped at this
    // boundary (classify_text returned Err), not merely degraded.
    #[test]
    fn classify_text_classifies_string_format_message_event() {
        let incoming = classify_text(
            r#"{
                "post_type": "message",
                "time": 1710000000,
                "self_id": 10001,
                "message_type": "group",
                "sub_type": "normal",
                "message_id": 902,
                "group_id": 42,
                "user_id": 12345,
                "message": "hi [CQ:image,file=a.jpg]",
                "sender": { "user_id": 12345, "nickname": "Alice", "card": "", "role": "member" }
            }"#,
        )
        .unwrap();
        assert!(matches!(incoming, EndpointIncoming::Event(_)));
    }

    #[test]
    fn classify_text_treats_response_as_late_without_pending() {
        let incoming =
            classify_text(r#"{ "status": "ok", "retcode": 0, "data": {}, "echo": "x" }"#).unwrap();
        assert!(matches!(incoming, EndpointIncoming::LateResponse(_)));
    }

    #[tokio::test]
    async fn client_sends_wire_and_waits_for_typed_response() {
        let (tx, rx) = mpsc::channel(8);
        let client = client(tx, Duration::from_secs(1));
        let responder = spawn_echo_responder(rx);

        let response = client.call(send_msg()).await.unwrap();

        assert_eq!(response.message_id, "900");
        drop(client);
        let sent = responder.await.unwrap();
        assert_eq!(sent.len(), 1);
        let request: Value = serde_json::from_str(&sent[0]).unwrap();
        assert_eq!(request["action"], json!("send_msg"));
        assert_eq!(request["params"]["group_id"], json!("42"));
    }

    #[tokio::test]
    async fn client_timeout_sends_cancel_and_returns_timeout() {
        let (tx, mut rx) = mpsc::channel(8);
        let client = client(tx, Duration::from_millis(20));
        let log = Arc::new(Mutex::new(Vec::new()));
        let log_in_task = log.clone();
        // A consumer that registers but never resolves, so the call times out.
        let consumer = tokio::spawn(async move {
            let mut pending = PendingCalls::new();
            while let Some(command) = rx.recv().await {
                match command {
                    ConnectionCommand::Call { echo, reply, .. } => {
                        pending.register(echo.clone(), reply);
                        log_in_task.lock().unwrap().push(format!("call:{echo}"));
                    }
                    ConnectionCommand::Cancel { echo } => {
                        pending.cancel(&echo);
                        log_in_task.lock().unwrap().push(format!("cancel:{echo}"));
                    }
                }
            }
        });

        let error = client.call(send_msg()).await.unwrap_err();

        assert!(matches!(
            error,
            EndpointClientError::Call(EndpointCallError::Timeout)
        ));
        drop(client);
        consumer.await.unwrap();
        let log = log.lock().unwrap().clone();
        assert_eq!(
            log.len(),
            2,
            "a call then a cancel must be observed: {log:?}"
        );
        assert!(log[0].starts_with("call:"));
        assert!(log[1].starts_with("cancel:"));
    }

    #[tokio::test]
    async fn client_send_failure_when_connection_actor_is_gone() {
        let (tx, rx) = mpsc::channel(8);
        drop(rx);
        let client = client(tx, Duration::from_secs(1));

        let error = client.call(send_msg()).await.unwrap_err();

        assert!(matches!(error, EndpointClientError::Send(_)));
    }

    #[tokio::test]
    async fn client_times_out_at_enqueue_when_command_mailbox_is_full() {
        // The absolute deadline covers the mailbox send, so a full mailbox (receiver alive but
        // not draining) makes the call fail within call_timeout instead of waiting forever to enqueue.
        let (tx, _rx) = mpsc::channel(1);
        // Fill the single buffer slot; the receiver is kept so the next send blocks (Full, not Closed).
        tx.try_send(ConnectionCommand::Cancel {
            echo: "filler".to_owned(),
        })
        .unwrap();
        let client = client(tx, Duration::from_millis(50));

        let error = client.call(send_msg()).await.unwrap_err();

        // Never enqueued -> a definite non-delivery (Send), bounded by the call timeout.
        assert!(
            matches!(error, EndpointClientError::Send(_)),
            "a full command mailbox must time out at enqueue: {error:?}",
        );
    }

    #[tokio::test]
    async fn dropping_the_call_future_cancels_the_queued_frame_and_cleans_pending() {
        // If the call() future is dropped externally (the caller task is aborted) AFTER
        // hand-off, the RAII guard (a) sets the cancel flag so the writer skips the abandoned frame
        // AND (b) best-effort enqueues `Cancel` so the actor's pending table doesn't keep an orphan.
        let (tx, mut rx) = mpsc::channel(8);
        let client = client(tx, Duration::from_secs(30));
        let captured: Arc<Mutex<Option<Arc<AtomicBool>>>> = Arc::new(Mutex::new(None));
        let captured_in_task = captured.clone();
        let pending_len = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let pending_len_in_task = pending_len.clone();
        // A stand-in actor that registers the call (capturing its cancel flag) and never resolves it,
        // but DOES honour `Cancel` (like the real actor) and publishes its pending length.
        let actor = tokio::spawn(async move {
            let mut pending = PendingCalls::new();
            while let Some(command) = rx.recv().await {
                match command {
                    ConnectionCommand::Call {
                        echo,
                        reply,
                        cancelled,
                        ..
                    } => {
                        *captured_in_task.lock().unwrap() = Some(cancelled.clone());
                        pending.register_cancellable(echo, reply, cancelled);
                    }
                    ConnectionCommand::Cancel { echo } => pending.cancel(&echo),
                }
                pending_len_in_task.store(pending.len(), Ordering::Release);
            }
        });

        let call = tokio::spawn(async move { client.call(send_msg()).await });

        // Wait until the frame has been handed off (its cancel flag captured), still un-cancelled.
        let flag = loop {
            if let Some(flag) = captured.lock().unwrap().clone() {
                break flag;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        };
        assert!(!flag.load(Ordering::Acquire));

        // Abort the caller task — the call() future is dropped without reaching any branch.
        call.abort();
        let _ = call.await;

        // The drop guard must have (a) set the flag and (b) enqueued Cancel so pending drains to 0.
        let mut ok = false;
        for _ in 0..200 {
            if flag.load(Ordering::Acquire) && pending_len.load(Ordering::Acquire) == 0 {
                ok = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert!(
            ok,
            "dropping the call future must cancel its queued frame AND clean the pending entry",
        );
        actor.abort();
    }

    #[tokio::test]
    async fn client_returns_api_error_for_failed_response() {
        let (tx, mut rx) = mpsc::channel(8);
        let client = client(tx, Duration::from_secs(1));
        // A responder that resolves the call with a status="failed" envelope.
        let responder = tokio::spawn(async move {
            let mut pending = PendingCalls::new();
            while let Some(command) = rx.recv().await {
                if let ConnectionCommand::Call { echo, reply, .. } = command {
                    pending.register(echo.clone(), reply);
                    pending.resolve(failed_response_envelope(&echo));
                }
            }
        });

        let error = client.call(send_msg()).await.unwrap_err();

        assert!(matches!(
            error,
            EndpointClientError::Call(EndpointCallError::Api(_))
        ));
        drop(client);
        responder.await.unwrap();
    }

    #[test]
    fn prune_cancelled_reclaims_abandoned_pending_entries() {
        // When an external drop's best-effort `Cancel` is lost (full mailbox), the
        // actor's periodic prune must still reclaim the pending entry — it keys off the SAME shared
        // cancel flag the drop guard sets, not the lost command.
        let mut pending = PendingCalls::new();
        let (tx_live, mut rx_live) = oneshot::channel();
        let live = Arc::new(AtomicBool::new(false));
        pending.register_cancellable("live".to_owned(), tx_live, Arc::clone(&live));
        let (tx_dead, mut rx_dead) = oneshot::channel();
        let dead = Arc::new(AtomicBool::new(false));
        pending.register_cancellable("dead".to_owned(), tx_dead, Arc::clone(&dead));
        assert_eq!(pending.len(), 2);

        // The drop guard set the flag but its `Cancel` was lost (full mailbox): prune still reclaims.
        dead.store(true, Ordering::Release);
        assert_eq!(pending.prune_cancelled(), 1);
        assert_eq!(pending.len(), 1);

        // The abandoned waiter's reply sender was dropped; the live one is untouched and resolves.
        assert!(rx_dead.try_recv().is_err());
        assert!(matches!(
            pending.resolve(ok_response_envelope("live")),
            EndpointIncoming::MatchedResponse { .. }
        ));
        assert!(matches!(rx_live.try_recv(), Ok(Ok(_))));
    }

    #[tokio::test]
    async fn call_fails_when_in_flight_slot_budget_is_exhausted() {
        // The independent in-flight slot cap — NOT the byte budget — bounds the
        // number of concurrent calls. With every slot held, a further call fails as a definite
        // non-delivery within its own timeout, never queuing unbounded or slipping through at weight 0.
        let (tx, _rx) = mpsc::channel(8);
        let budgets = EndpointBudgets::with_capacities(
            super::ONEBOT_ENDPOINT_BYTE_BUDGET,
            1,
            super::ONEBOT_ENDPOINT_INBOUND_BYTE_BUDGET,
        );
        // Hold the only in-flight slot, standing in for one call already in flight.
        let _held = budgets
            .slots()
            .clone()
            .acquire_owned()
            .await
            .expect("slot budget is open");
        let client = client_with_slots(tx, Duration::from_millis(50), budgets);

        let error = client.call(send_msg()).await.unwrap_err();

        assert!(
            matches!(error, EndpointClientError::Send(_)),
            "an exhausted in-flight slot budget must fail the call within its timeout: {error:?}",
        );
    }
}
