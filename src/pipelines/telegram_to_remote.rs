use std::sync::Arc;

use crate::delivery::{
    DeliveryLaneError, DeliveryLaneManager, DeliveryLaneTicket, OneBotDeliverError,
    OneBotDeliverer, OneBotSender, ResidentByteBudget, inline_media_reservation_bytes,
};
use crate::domain::{
    BridgeDirection, DeliveryLaneKey, DeliveryTarget, IngestedMessage, PipelineDiagnosticKind,
    PipelineEffects, RemoteResolvedMessageRef, ResolveOutcome, ResolvedReply, ResolvedStage,
    SkipReason, SkippedMessage, SourceMessageRef, TelegramChatRef, TelegramDeliveryTarget,
};
use crate::render::{OneBotRenderError, OneBotRenderer};
use crate::routing::{RoutingError, RoutingService};
use crate::services::{NoopResolvedMessageEnricher, PendingSelfSend, ResolvedMessageEnricher};
use crate::store::{SqliteStore, StoreError};

use super::{PipelineEffectsExecutor, StoreCommandApplier, apply_store_commands};

#[derive(Clone)]
pub struct TelegramToRemotePipeline<S, A = SqliteStore, E = NoopResolvedMessageEnricher> {
    resolver: TelegramToRemoteResolver,
    renderer: OneBotRenderer,
    deliverer: OneBotDeliverer<S>,
    store_commands: A,
    lanes: DeliveryLaneManager,
    enricher: E,
    effects_executor: Option<Arc<dyn PipelineEffectsExecutor>>,
}

impl<S> TelegramToRemotePipeline<S, SqliteStore, NoopResolvedMessageEnricher>
where
    S: OneBotSender + Clone + 'static,
{
    pub fn new(store: SqliteStore, sender: S) -> Self {
        Self::with_store_applier_and_lane_manager(
            store.clone(),
            sender,
            store,
            DeliveryLaneManager::new(),
        )
    }
}

impl<S, A> TelegramToRemotePipeline<S, A, NoopResolvedMessageEnricher>
where
    S: OneBotSender + Clone + 'static,
    A: StoreCommandApplier + Clone + 'static,
{
    pub fn with_store_applier(store: SqliteStore, sender: S, store_commands: A) -> Self {
        Self::with_store_applier_and_lane_manager(
            store,
            sender,
            store_commands,
            DeliveryLaneManager::new(),
        )
    }

    pub fn with_store_applier_and_lane_manager(
        store: SqliteStore,
        sender: S,
        store_commands: A,
        lanes: DeliveryLaneManager,
    ) -> Self {
        Self {
            resolver: TelegramToRemoteResolver::new(store),
            renderer: OneBotRenderer,
            deliverer: OneBotDeliverer::new(sender),
            store_commands,
            lanes,
            enricher: NoopResolvedMessageEnricher,
            effects_executor: None,
        }
    }
}

impl<S, A, E> TelegramToRemotePipeline<S, A, E>
where
    S: OneBotSender + Clone + 'static,
    A: StoreCommandApplier + Clone + 'static,
    E: ResolvedMessageEnricher + Clone + 'static,
{
    pub fn with_store_applier_lane_manager_and_enricher(
        store: SqliteStore,
        sender: S,
        store_commands: A,
        lanes: DeliveryLaneManager,
        enricher: E,
    ) -> Self {
        Self {
            resolver: TelegramToRemoteResolver::new(store),
            renderer: OneBotRenderer,
            deliverer: OneBotDeliverer::new(sender),
            store_commands,
            lanes,
            enricher,
            effects_executor: None,
        }
    }

    /// Inject the post-pipeline effects executor so notify/diagnostic effects run inside
    /// the lane job (on the session's serial worker), restoring per-session ordering.
    pub fn with_effects_executor(mut self, executor: Arc<dyn PipelineEffectsExecutor>) -> Self {
        self.effects_executor = Some(executor);
        self
    }

    /// Share the self-send guard with the remote->telegram dedup. The deliverer records every relay
    /// here BEFORE the wire frame leaves, so the platform echo of that relay is suppressed on the
    /// remote->telegram lane even before this relay's mapping write commits. Inject the SAME `Arc`
    /// on both pipelines.
    pub fn with_pending_self_send(mut self, pending_self_send: Arc<PendingSelfSend>) -> Self {
        self.deliverer.set_pending_self_send(pending_self_send);
        self
    }

    /// Resolve the source lane and enqueue the pipeline job, returning the lane ticket without
    /// awaiting the job. The live Telegram pump uses this for non-blocking, per-chat-concurrent
    /// dispatch (§4.5); `process` awaits the ticket for callers that want the outcome.
    pub async fn enqueue(
        &self,
        ingested: IngestedMessage,
        meta: TelegramIngressMeta,
    ) -> Result<
        DeliveryLaneTicket<Result<TelegramToRemotePipelineOutcome, TelegramToRemotePipelineError>>,
        TelegramToRemotePipelineError,
    > {
        let lane_key = self.resolver.source_lane_key(&ingested, meta)?;
        let resolver = self.resolver.clone();
        let renderer = self.renderer;
        let deliverer = self.deliverer.clone();
        let store_commands = self.store_commands.clone();
        let enricher = self.enricher.clone();
        let effects_executor = self.effects_executor.clone();
        // Cloned before `ingested` moves into the lane job: the Err arm of the effects hand-off
        // needs the source ref to synthesize a `PipelineFailed` diagnostic (the error itself
        // carries no source context).
        let source = ingested.context.common.source.clone();
        // The timer aliases the one in `ingested.context.common` (shared `Arc` inner), so stages
        // recorded inside `run_ingested_message` are visible here for the single end-of-job emit.
        let timer = ingested.context.common.timer.clone();
        let ticket = self
            .lanes
            .enqueue(lane_key, async move {
                // First line on the lane worker: lane_wait = job_start - ingress.
                timer.mark_job_start();
                let effects_timer = timer.clone();
                let run = async move {
                    let outcome = run_ingested_message(
                        resolver,
                        renderer,
                        deliverer,
                        store_commands,
                        enricher,
                        ingested,
                        meta,
                    )
                    .await;
                    let effects_span = effects_timer.span();
                    run_post_pipeline_effects(effects_executor.as_deref(), &source, &outcome).await;
                    effects_span.end_effects();
                    outcome
                };
                // Keep a flood-wait accumulator in scope for the whole run; `run_resolved_message`
                // reads it as a delta around the deliver span so only deliver-stage 420 sleeps land in
                // `deliver.flood_wait` (Telegram sends only happen remote->tg, so this is 0 here).
                // Skipped (no Arc alloc) when disabled.
                let outcome = if timer.is_enabled() {
                    crate::services::timing::with_flood_wait_scope(run).await
                } else {
                    run.await
                };
                timer.finish_and_log(telegram_to_remote_outcome_label(&outcome));
                outcome
            })
            .await?;

        Ok(ticket)
    }

    pub async fn process(
        &self,
        ingested: IngestedMessage,
        meta: TelegramIngressMeta,
    ) -> Result<TelegramToRemotePipelineOutcome, TelegramToRemotePipelineError> {
        let ticket = self.enqueue(ingested, meta).await?;
        let outcome = ticket.recv().await??;

        Ok(outcome)
    }
}

/// Run the post-pipeline effects (notify + diagnostics) inside the lane job, after store
/// commands have already been applied. A skipped Telegram→remote message still carries a
/// user-visible diagnostic (e.g. `RouteMissing` → "no remote route" reply), so non-empty
/// skipped effects run too; a hard `Err` (resolve, render, deliver) synthesizes a
/// `PipelineFailed` diagnostic and runs effects so the failure reaches the operator-facing
/// sinks instead of only the dispatch log. See docs/actor-runtime.md §4.3.
async fn run_post_pipeline_effects(
    executor: Option<&dyn PipelineEffectsExecutor>,
    source: &SourceMessageRef,
    outcome: &Result<TelegramToRemotePipelineOutcome, TelegramToRemotePipelineError>,
) {
    let Some(executor) = executor else {
        return;
    };
    match outcome {
        Ok(TelegramToRemotePipelineOutcome::Delivered(delivered)) => {
            executor.execute(&delivered.effects).await;
        }
        Ok(TelegramToRemotePipelineOutcome::Skipped(skipped)) => {
            let effects = PipelineEffects::new(skipped.common.clone());
            if !effects.is_empty() {
                executor.execute(&effects).await;
            }
        }
        Err(error) => {
            let mut effects = PipelineEffects {
                direction: BridgeDirection::TelegramToRemote,
                source: source.clone(),
                store_commands: Vec::new(),
                notify_commands: Vec::new(),
                diagnostics: Vec::new(),
            };
            effects.record_diagnostic(PipelineDiagnosticKind::PipelineFailed, error.to_string());
            executor.execute(&effects).await;
        }
    }
}

async fn run_ingested_message<S, A, E>(
    resolver: TelegramToRemoteResolver,
    renderer: OneBotRenderer,
    deliverer: OneBotDeliverer<S>,
    store_commands: A,
    enricher: E,
    ingested: IngestedMessage,
    meta: TelegramIngressMeta,
) -> Result<TelegramToRemotePipelineOutcome, TelegramToRemotePipelineError>
where
    S: OneBotSender,
    A: StoreCommandApplier,
    E: ResolvedMessageEnricher,
{
    let timer = ingested.context.common.timer.clone();
    let resolve_span = timer.span();
    let resolve_outcome = resolver.resolve(ingested, meta).await?;
    resolve_span.end("resolve");
    let resolved = match resolve_outcome {
        ResolveOutcome::Resolved(resolved) => resolved,
        ResolveOutcome::Skipped(skipped) => {
            return Ok(TelegramToRemotePipelineOutcome::Skipped(Box::new(skipped)));
        }
    };

    // Reserve-then-true-up: reserve the target endpoint's
    // resident-byte budget for ALL of the message's inline media BEFORE enrich downloads anything —
    // known sizes exactly, and size-unknown media (stickers, some photos) at the enricher's
    // per-download cap so they are gated against the budget too (NOT left to pile up
    // post-download) — then shrink/grow to the actual downloaded bytes after enrich, holding it across
    // render → deliver. This bounds the RAW download bytes per endpoint across concurrent lanes. Held
    // on the lane job task (never the demux loop), so blocking on it is safe (§6.1).
    let reserve_span = timer.span();
    let mut reservation = ResidentReservation::reserve_baseline(
        &deliverer,
        &resolved,
        enricher.inline_media_download_cap(),
    )
    .await;
    reserve_span.end("reserve");
    if reservation.is_oversized() {
        // The message's inline media already exceed the endpoint's whole resident budget (far above
        // the 64 MiB wire-frame cap, so it is undeliverable anyway): reject it BEFORE downloading the
        // raw bytes instead of downloading them only to reject at serialization. But
        // surface it as a user-visible, DIAGNOSABLE delivery failure through the normal effects path —
        // a `DeliveryFailed` diagnostic that replies to the Telegram source message — not a pipeline
        // `Err` the live dispatch only logs. This mirrors how a real delivery failure
        // surfaces (a failed `DeliveryReport` carrying a `DeliveryFailed` diagnostic, no receipt).
        let report = crate::domain::DeliveryReport::failed(
            PipelineDiagnosticKind::DeliveryFailed,
            "message media exceed the remote endpoint's resident-byte budget; not sent",
        );
        let effects = resolved
            .context
            .delivery_effects(report.clone(), |_receipt| String::new());
        return Ok(TelegramToRemotePipelineOutcome::Delivered(Box::new(
            TelegramToRemoteDelivered { report, effects },
        )));
    }

    let enrich_span = timer.span();
    let resolved = enricher.enrich_resolved_message(resolved).await;
    enrich_span.end("enrich");
    let trueup_span = timer.span();
    reservation.true_up(&resolved).await;
    trueup_span.end("true_up");

    // An inline media/sticker failed to download during enrich (the enricher records a `MediaFailed`
    // diagnostic per failed part). Do NOT relay the "[xx下载失败]" placeholder the enricher
    // substituted into the parts, and do NOT write a mapping for it — instead surface a user-visible
    // failure that REPLIES to the Telegram source message (driven by the `MediaFailed` diagnostic in
    // `telegram_user_visible_failure_notification`). This mirrors the oversized-media path above: an
    // empty `DeliveryReport` carries no receipts ⇒ no `SaveMessageMapping`, and the `MediaFailed`
    // diagnostic already rides in `resolved.context` (carried into `effects.diagnostics`). The notice
    // is terminal — bot-sent (grammers drops `outgoing()`), unmapped (cannot be quoted back to
    // remote) — exactly like a recall notification.
    if resolved
        .context
        .diagnostics()
        .iter()
        .any(|diagnostic| diagnostic.kind == PipelineDiagnosticKind::MediaFailed)
    {
        let report = crate::domain::DeliveryReport::new();
        let effects = resolved
            .context
            .delivery_effects(report.clone(), |_receipt| String::new());
        drop(reservation); // nothing was delivered; release the held media-byte reservation.
        return Ok(TelegramToRemotePipelineOutcome::Delivered(Box::new(
            TelegramToRemoteDelivered { report, effects },
        )));
    }

    let delivered = run_resolved_message(renderer, deliverer, store_commands, resolved).await?;
    drop(reservation); // released only after deliver — covers the media bytes' whole lifetime.

    Ok(TelegramToRemotePipelineOutcome::Delivered(Box::new(
        delivered,
    )))
}

/// The target endpoint's resident-byte reservation, held across a
/// lane job's enrich → render → deliver so the media bytes are bounded per endpoint across lanes.
///
/// `reserve_baseline` (before download) reserves known-size media exactly and **size-unknown media at
/// the enricher's per-download cap**, BLOCKING on the budget so EVERY inline media — not just
/// known-size ones — is gated against it before its bytes are downloaded. `true_up`
/// (after download) adjusts to the ACTUAL `Bytes`: it SHRINKS the conservative size-unknown
/// over-reservation back to the pool (so a tiny sticker doesn't hold the full cap for the rest of the
/// job). A known-size media that failed to download (now fallback text) shrinks away. The enricher
/// caps transcode output at the same download cap, so a size-unknown media's enriched
/// `Bytes` never exceed its baseline reservation — `true_up` only grows when a KNOWN size hint
/// under-counted the actual download; since those bytes are already resident, that grow is
/// **best-effort and non-blocking** (it never re-introduces a post-download wait window — it takes
/// what the pool can give immediately and tolerates a small transient over-subscription, the budget
/// being approximate backpressure not a hard cap). `None` budget (no remote target / unbudgeted test
/// sender) makes every step a no-op.
///
/// Holding the reservation across the download IS the intended backpressure — it is what bounds the
/// raw bytes resident per endpoint — so a slow endpoint's media lanes serialize against the budget. A
/// genuinely hung download cannot hold it forever: the WHOLE download is bounded by the configured
/// `[telegram.media].download_timeout_secs` (default 45s) via a single wall-clock deadline in the
/// Telegram client, after which enrich fails and the reservation drops.
struct ResidentReservation {
    budget: Option<ResidentByteBudget>,
    /// A single permit — merged on grow, split on shrink — so the true-up can RELEASE the conservative
    /// size-unknown over-reservation back to the pool after download, not only grow.
    permit: Option<tokio::sync::OwnedSemaphorePermit>,
    held: usize,
    oversized: bool,
}

/// How a reservation acquires the permits for a GROW (raising `held` toward a larger target).
#[derive(Clone, Copy)]
enum GrowMode {
    /// Block until the budget frees enough permits. The pre-download baseline uses this: it IS the
    /// gate that bounds raw bytes per endpoint before anything is downloaded.
    Block,
    /// Take whatever the pool can give right now without waiting. The post-download true-up uses this:
    /// the bytes are already resident, so blocking would recreate a post-download wait window;
    /// a brief over-subscription for an under-counted size hint is preferred.
    BestEffort,
}

impl ResidentReservation {
    async fn reserve_baseline<S>(
        deliverer: &OneBotDeliverer<S>,
        resolved: &crate::domain::ResolvedMessage,
        download_cap: Option<usize>,
    ) -> Self
    where
        S: OneBotSender,
    {
        let budget = match &resolved.context.stage.target {
            DeliveryTarget::Remote(target) => {
                deliverer.resident_byte_budget(&target.endpoint).await
            }
            _ => None,
        };
        let mut reservation = Self {
            budget,
            permit: None,
            held: 0,
            oversized: false,
        };
        // Baseline charges size-unknown media at the download cap, so they are gated before download.
        let baseline = inline_media_reservation_bytes(&resolved.message.parts, download_cap);
        if let Some(budget) = &reservation.budget
            && baseline > budget.capacity
        {
            // Even the baseline exceeds the whole endpoint pool → undeliverable; don't acquire/download.
            reservation.oversized = true;
            return reservation;
        }
        // BLOCK on the baseline: this is the gate that bounds raw bytes per endpoint before download.
        reservation.reserve_to(baseline, GrowMode::Block).await;
        reservation
    }

    fn is_oversized(&self) -> bool {
        self.oversized
    }

    /// After enrich, every downloaded media is resident `Bytes`: true up to the ACTUAL bytes — size
    /// unknown now contributes 0 if it never downloaded, or its real length if it did. This SHRINKS
    /// the conservative baseline back to the actual peak. It only grows when a known size hint
    /// under-counted the actual download (transcode output is capped at the download cap, so a
    /// size-unknown media's enriched bytes never exceed its baseline); since those bytes are already
    /// resident, that grow is BEST-EFFORT — it never blocks waiting for budget.
    async fn true_up(&mut self, resolved: &crate::domain::ResolvedMessage) {
        self.reserve_to(
            inline_media_reservation_bytes(&resolved.message.parts, None),
            GrowMode::BestEffort,
        )
        .await;
    }

    async fn reserve_to(&mut self, target_weight: usize, grow: GrowMode) {
        let Some(budget) = &self.budget else {
            return;
        };
        let target = target_weight.min(budget.capacity);
        if target > self.held {
            // Grow: acquire the delta and merge it into the held permit. `capacity` is far below
            // `u32::MAX`, but saturate the cast defensively. `acquire_many_owned` is all-or-nothing,
            // so `held` only advances when the FULL delta was acquired — keeping `held` exactly in
            // step with the permit count the shrink path's `split` relies on. A closed pool (shutdown)
            // or, for `BestEffort`, a contended pool yields nothing and `held` stays put (the
            // under-counted delta is a bounded transient over-subscription, never a wait).
            let delta = u32::try_from(target - self.held).unwrap_or(u32::MAX);
            let permit = match grow {
                GrowMode::Block => budget
                    .semaphore
                    .clone()
                    .acquire_many_owned(delta)
                    .await
                    .ok(),
                GrowMode::BestEffort => budget.semaphore.clone().try_acquire_many_owned(delta).ok(),
            };
            if let Some(permit) = permit {
                match &mut self.permit {
                    Some(existing) => existing.merge(permit),
                    None => self.permit = Some(permit),
                }
                self.held = target;
            }
        } else if target < self.held {
            // Shrink: split off the excess permits and drop them, returning them to the pool.
            let release = self.held - target;
            if let Some(permit) = &mut self.permit
                && let Some(excess) = permit.split(release)
            {
                drop(excess);
                self.held = target;
            }
        }
    }
}

async fn run_resolved_message<S, A>(
    renderer: OneBotRenderer,
    deliverer: OneBotDeliverer<S>,
    store_commands: A,
    resolved: crate::domain::ResolvedMessage,
) -> Result<TelegramToRemoteDelivered, TelegramToRemotePipelineError>
where
    S: OneBotSender,
    A: StoreCommandApplier,
{
    let timer = resolved.context.common.timer.clone();
    let render_span = timer.span();
    let rendered = renderer.render(resolved)?;
    render_span.end("render");
    let flood_before = crate::services::timing::current_flood_wait();
    let deliver_span = timer.span();
    let delivery = deliverer.deliver(rendered).await?;
    deliver_span.end("deliver");
    let flood_after = crate::services::timing::current_flood_wait();
    timer.record_flood_wait(
        std::time::Duration::from_millis(flood_after.0.saturating_sub(flood_before.0)),
        flood_after.1.saturating_sub(flood_before.1),
    );
    timer.set_deliver_items(delivery.report.receipts.len());
    let mut effects = delivery.effects;
    let store_span = timer.span();
    apply_store_commands(&store_commands, &mut effects).await;
    store_span.end("store");

    Ok(TelegramToRemoteDelivered {
        report: delivery.report,
        effects,
    })
}

/// Terminal-outcome label for the timing line (`outcome=...`).
fn telegram_to_remote_outcome_label(
    outcome: &Result<TelegramToRemotePipelineOutcome, TelegramToRemotePipelineError>,
) -> &'static str {
    match outcome {
        Ok(TelegramToRemotePipelineOutcome::Delivered(_)) => "delivered",
        Ok(TelegramToRemotePipelineOutcome::Skipped(_)) => "skipped",
        Err(_) => "error",
    }
}

pub use crate::domain::TelegramIngressMeta;

#[derive(Debug, Clone, PartialEq)]
pub enum TelegramToRemotePipelineOutcome {
    Skipped(Box<SkippedMessage>),
    Delivered(Box<TelegramToRemoteDelivered>),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TelegramToRemoteDelivered {
    pub report: crate::domain::DeliveryReport,
    pub effects: PipelineEffects,
}

#[derive(Debug, thiserror::Error)]
pub enum TelegramToRemotePipelineError {
    #[error("resolve error: {0}")]
    Resolve(#[from] TelegramToRemoteResolveError),

    #[error("render error: {0}")]
    Render(#[from] OneBotRenderError),

    #[error("deliver error: {0}")]
    Deliver(#[from] OneBotDeliverError),

    #[error("delivery lane error: {0}")]
    Lane(#[from] DeliveryLaneError),
}

#[derive(Clone)]
pub struct TelegramToRemoteResolver {
    store: SqliteStore,
    routing: RoutingService,
}

impl TelegramToRemoteResolver {
    pub fn new(store: SqliteStore) -> Self {
        Self {
            store: store.clone(),
            routing: RoutingService::new(
                store,
                TelegramDeliveryTarget {
                    chat_id: 0,
                    topic_id: None,
                },
            ),
        }
    }

    pub async fn resolve(
        &self,
        mut ingested: IngestedMessage,
        meta: TelegramIngressMeta,
    ) -> Result<ResolveOutcome, TelegramToRemoteResolveError> {
        if ingested.context.direction() != BridgeDirection::TelegramToRemote {
            return Err(TelegramToRemoteResolveError::WrongDirection);
        }

        let (chat, msg_id) = telegram_source(ingested.context.source())?;
        if self
            .store
            .message_mapping_by_telegram(chat.chat_id, *msg_id)
            .await?
            .is_some()
        {
            return Ok(ResolveOutcome::Skipped(
                ingested.skip(SkipReason::Duplicate),
            ));
        }

        let route = self
            .routing
            .telegram_to_remote(meta.tg_packed_type, chat.chat_id, meta.tg_topic_id)
            .await?;
        // Resolve the reply mapping once and reuse it for BOTH the route fallback (a reply can route
        // a message that has no direct link / archive topic) and the reply_to itself, instead of
        // issuing the identical message_mapping_by_telegram query twice on the fallback path.
        let reply_mapping = self.reply_mapping(&ingested).await?;
        let remote_chat_id = match route {
            Some(route) => route.remote_chat_id,
            None => match &reply_mapping {
                Some(reply) => reply.remote_chat_id,
                None => {
                    ingested.context.record_diagnostic(
                        PipelineDiagnosticKind::RouteMissing,
                        "telegram message has no direct link, archive topic, or reply mapping route",
                    );
                    return Ok(ResolveOutcome::Skipped(ingested.skip(SkipReason::NoRoute)));
                }
            },
        };
        let target = self.store.remote_delivery_target(remote_chat_id).await?;
        let reply_to = match reply_mapping {
            // The replied-to message was bridged for ANOTHER remote chat (the route changed
            // since — e.g. this Telegram chat was re-linked). Its remote msg_id means nothing in
            // the routed chat, so drop the reply link rather than quote an unrelated message.
            // Unreachable on the reply-routed fallback path, where the mapping IS the route.
            Some(reply) if reply.remote_chat_id != remote_chat_id => {
                ingested.context.record_diagnostic(
                    PipelineDiagnosticKind::ReplyMappingMissing,
                    "telegram reply target is mapped in a different remote chat than the \
                     delivery target (the route changed since it was bridged) — sending without \
                     the reply link",
                );
                None
            }
            Some(reply) => Some(ResolvedReply::Remote(reply)),
            None => {
                if has_telegram_reply(&ingested) {
                    ingested.context.record_diagnostic(
                        PipelineDiagnosticKind::ReplyMappingMissing,
                        "telegram reply target has no remote mapping",
                    );
                }
                None
            }
        };

        Ok(ResolveOutcome::Resolved(ingested.into_resolved(
            ResolvedStage {
                remote_chat_id,
                // Telegram -> remote: the sender is a Telegram user, so there is no remote sender id.
                remote_sender_id: None,
                target: DeliveryTarget::Remote(target),
                reply_to,
                display: Default::default(),
            },
        )))
    }

    pub fn source_lane_key(
        &self,
        ingested: &IngestedMessage,
        meta: TelegramIngressMeta,
    ) -> Result<DeliveryLaneKey, TelegramToRemoteResolveError> {
        if ingested.context.direction() != BridgeDirection::TelegramToRemote {
            return Err(TelegramToRemoteResolveError::WrongDirection);
        }

        let (chat, _) = telegram_source(ingested.context.source())?;
        Ok(DeliveryLaneKey::Telegram {
            chat_id: chat.chat_id,
            topic_id: meta.tg_topic_id,
        })
    }

    async fn reply_mapping(
        &self,
        ingested: &IngestedMessage,
    ) -> Result<Option<RemoteResolvedMessageRef>, TelegramToRemoteResolveError> {
        let Some(SourceMessageRef::Telegram { chat, msg_id }) = &ingested.message.reply_to else {
            return Ok(None);
        };

        let Some(mapping) = self
            .store
            .message_mapping_by_telegram(chat.chat_id, *msg_id)
            .await?
        else {
            return Ok(None);
        };

        Ok(Some(RemoteResolvedMessageRef {
            remote_chat_id: mapping.remote_chat_id,
            msg_id: mapping.remote_msg_id,
        }))
    }
}

#[derive(Debug, thiserror::Error)]
pub enum TelegramToRemoteResolveError {
    #[error("telegram_to_remote received a message from the wrong direction")]
    WrongDirection,

    #[error("telegram_to_remote requires a Telegram source message")]
    NonTelegramSource,

    #[error("store error: {0}")]
    Store(#[from] StoreError),

    #[error("routing error: {0}")]
    Routing(#[from] RoutingError),
}

fn telegram_source(
    source: &SourceMessageRef,
) -> Result<(&TelegramChatRef, &i32), TelegramToRemoteResolveError> {
    match source {
        SourceMessageRef::Telegram { chat, msg_id } => Ok((chat, msg_id)),
        SourceMessageRef::Remote { .. } => Err(TelegramToRemoteResolveError::NonTelegramSource),
    }
}

fn has_telegram_reply(ingested: &IngestedMessage) -> bool {
    matches!(
        &ingested.message.reply_to,
        Some(SourceMessageRef::Telegram { .. })
    )
}

#[cfg(test)]
mod tests {
    use std::future::Future;
    use std::pin::Pin;
    use std::sync::{Arc, Mutex};

    use super::{
        TelegramIngressMeta, TelegramToRemotePipeline, TelegramToRemotePipelineOutcome,
        TelegramToRemoteResolver,
    };
    use crate::delivery::{
        DeliveryLaneManager, OneBotDeliverer, OneBotDeliveryError, OneBotSender,
    };
    use crate::domain::{
        BridgeDirection, BridgeMessage, Endpoint, ImType, IngestedMessage, MessageFlags,
        MessageMappingDraft, MessagePart, MessageStatus, PeerType, RemoteChatId, RemoteChatKey,
        RemoteDeliveryTarget, RemotePartId, RemoteResolvedMessageRef, RenderItem, ResolveOutcome,
        ResolvedMessage, ResolvedReply, Sender, SenderIdentity, SourceChat, SourceMessageRef,
        TelegramChatRef,
    };
    use crate::domain::{MediaKind, MediaPart, MediaSource};
    use crate::services::ResolvedMessageEnricher;
    use crate::store::SqliteStore;

    #[derive(Clone)]
    struct FakeOneBotSender {
        sent: Arc<Mutex<Vec<SentItem>>>,
        next_id: Arc<Mutex<i32>>,
    }

    #[derive(Debug, Clone, PartialEq)]
    struct SentItem {
        target: RemoteDeliveryTarget,
        content: String,
        reply_msg_id: Option<String>,
        parts: Vec<MessagePart>,
    }

    impl FakeOneBotSender {
        fn new() -> Self {
            Self {
                sent: Arc::new(Mutex::new(Vec::new())),
                next_id: Arc::new(Mutex::new(900)),
            }
        }

        fn sent(&self) -> Vec<SentItem> {
            self.sent.lock().unwrap().clone()
        }
    }

    impl OneBotSender for FakeOneBotSender {
        fn send<'a>(
            &'a self,
            target: &'a RemoteDeliveryTarget,
            item: &'a RenderItem<crate::domain::OneBotRenderMessage>,
        ) -> Pin<
            Box<
                dyn Future<Output = Result<RemoteResolvedMessageRef, OneBotDeliveryError>>
                    + Send
                    + 'a,
            >,
        > {
            let target = target.clone();
            let content = item.target.content.clone();
            let parts = item.target.parts.clone();
            let reply_msg_id = item
                .target
                .reply_to
                .as_ref()
                .map(|reply| reply.msg_id.clone());
            let this = self.clone();

            Box::pin(async move {
                this.sent.lock().unwrap().push(SentItem {
                    target: target.clone(),
                    content,
                    reply_msg_id,
                    parts,
                });
                let msg_id = {
                    let mut next_id = this.next_id.lock().unwrap();
                    let msg_id = *next_id;
                    *next_id += 1;
                    msg_id
                };
                Ok(RemoteResolvedMessageRef {
                    remote_chat_id: target.remote_chat_id,
                    msg_id: format!("r{msg_id}"),
                })
            })
        }
    }

    async fn migrated_store() -> SqliteStore {
        let store = SqliteStore::in_memory().await.unwrap();
        store.migrate().await.unwrap();
        store
    }

    fn remote_chat_key() -> RemoteChatKey {
        RemoteChatKey::new(Endpoint::new(ImType::Qq, "10001"), PeerType::Group, "42")
    }

    fn telegram_message(msg_id: i32, text: &str) -> BridgeMessage {
        let chat = TelegramChatRef { chat_id: -100 };
        BridgeMessage {
            source: SourceMessageRef::Telegram {
                chat: chat.clone(),
                msg_id,
            },
            chat: SourceChat::Telegram(chat),
            sender: Sender {
                identity: SenderIdentity::Telegram { user_id: 7 },
                display_name: "Duo".to_owned(),
            },
            timestamp: 1,
            reply_to: None,
            thread: None,
            parts: vec![MessagePart::text(text)],
            flags: MessageFlags::default(),
        }
    }

    fn telegram_image_message(msg_id: i32, file_id: &str) -> BridgeMessage {
        let mut message = telegram_message(msg_id, "");
        message.parts = vec![MessagePart::Media(MediaPart {
            kind: MediaKind::Image,
            source: MediaSource::PlatformFile {
                id: file_id.to_owned(),
            },
            filename: None,
            mime: None,
            caption: Vec::new(),
            size: None,
            duration_ms: None,
            dimensions: None,
        })];
        message
    }

    #[derive(Clone, Copy)]
    struct BytesMediaEnricher;

    impl ResolvedMessageEnricher for BytesMediaEnricher {
        fn enrich_resolved_message<'a>(
            &'a self,
            mut resolved: ResolvedMessage,
        ) -> Pin<Box<dyn Future<Output = ResolvedMessage> + Send + 'a>> {
            Box::pin(async move {
                for part in &mut resolved.message.parts {
                    if let MessagePart::Media(media) = part
                        && matches!(media.source, MediaSource::PlatformFile { .. })
                    {
                        media.source = MediaSource::Bytes {
                            bytes: vec![1, 2, 3],
                        };
                    }
                }
                resolved
            })
        }
    }

    /// Mimics the real enricher's download-failure behavior: records a `MediaFailed` diagnostic and
    /// substitutes a placeholder text part (which must NOT reach remote — the pipeline short-circuits).
    #[derive(Clone, Copy)]
    struct MediaFailingEnricher;

    impl ResolvedMessageEnricher for MediaFailingEnricher {
        fn enrich_resolved_message<'a>(
            &'a self,
            mut resolved: ResolvedMessage,
        ) -> Pin<Box<dyn Future<Output = ResolvedMessage> + Send + 'a>> {
            Box::pin(async move {
                resolved.context.record_diagnostic(
                    crate::domain::PipelineDiagnosticKind::MediaFailed,
                    "failed to download Telegram sticker \"x\": Telegram media download exceeded the 45s deadline",
                );
                resolved.message.parts =
                    vec![MessagePart::Unsupported(crate::domain::UnsupportedPart {
                        label: "sticker".to_owned(),
                        fallback: vec![crate::domain::TextPart::plain("[表情下载失败]")],
                    })];
                resolved
            })
        }
    }

    fn meta() -> TelegramIngressMeta {
        TelegramIngressMeta {
            tg_packed_type: 2,
            tg_topic_id: None,
        }
    }

    #[derive(Clone, Default)]
    struct RecordingEffectsExecutor {
        executed: Arc<Mutex<Vec<crate::domain::PipelineEffects>>>,
    }

    impl RecordingEffectsExecutor {
        fn executed(&self) -> Vec<crate::domain::PipelineEffects> {
            self.executed.lock().unwrap().clone()
        }
    }

    impl crate::pipelines::PipelineEffectsExecutor for RecordingEffectsExecutor {
        fn execute<'a>(
            &'a self,
            effects: &'a crate::domain::PipelineEffects,
        ) -> Pin<Box<dyn Future<Output = ()> + Send + 'a>> {
            self.executed.lock().unwrap().push(effects.clone());
            Box::pin(async {})
        }
    }

    async fn linked_store() -> (SqliteStore, RemoteChatId) {
        let store = migrated_store().await;
        let remote_chat_id = store
            .upsert_remote_chat(&remote_chat_key(), Some("group name"))
            .await
            .unwrap();
        store
            .upsert_direct_link(2, -100, remote_chat_id)
            .await
            .unwrap();
        (store, remote_chat_id)
    }

    fn mapping_draft(
        remote_chat_id: RemoteChatId,
        remote_msg_id: &str,
        tg_msg_id: i32,
    ) -> MessageMappingDraft {
        MessageMappingDraft {
            remote_chat_id,
            remote_sender_id: None,
            remote_msg_id: remote_msg_id.to_owned(),
            remote_part_id: RemotePartId::primary(),
            tg_chat_id: -100,
            tg_msg_id,
            content: "old".to_owned(),
            status: MessageStatus::Sent,
        }
    }

    #[tokio::test]
    async fn resolves_direct_link_target() {
        let (store, remote_chat_id) = linked_store().await;
        let resolver = TelegramToRemoteResolver::new(store);

        let outcome = resolver
            .resolve(
                IngestedMessage::new(
                    BridgeDirection::TelegramToRemote,
                    telegram_message(42, "hello"),
                ),
                meta(),
            )
            .await
            .unwrap();

        let ResolveOutcome::Resolved(resolved) = outcome else {
            unreachable!();
        };
        assert_eq!(resolved.context.stage.remote_chat_id, remote_chat_id);
        let crate::domain::DeliveryTarget::Remote(target) = resolved.context.stage.target else {
            unreachable!();
        };
        assert_eq!(target.remote_id, "42");
        assert_eq!(target.peer_type, PeerType::Group);
    }

    #[tokio::test]
    async fn resolves_reply_mapping_and_uses_it_as_route_fallback() {
        let store = migrated_store().await;
        let remote_chat_id = store
            .upsert_remote_chat(&remote_chat_key(), Some("group name"))
            .await
            .unwrap();
        store
            .save_message_mapping(&mapping_draft(remote_chat_id, "old", 10))
            .await
            .unwrap();
        let mut message = telegram_message(42, "reply");
        message.reply_to = Some(SourceMessageRef::Telegram {
            chat: TelegramChatRef { chat_id: -100 },
            msg_id: 10,
        });
        let resolver = TelegramToRemoteResolver::new(store);

        let outcome = resolver
            .resolve(
                IngestedMessage::new(BridgeDirection::TelegramToRemote, message),
                meta(),
            )
            .await
            .unwrap();

        let ResolveOutcome::Resolved(resolved) = outcome else {
            unreachable!();
        };
        assert_eq!(resolved.context.stage.remote_chat_id, remote_chat_id);
        assert_eq!(
            resolved.context.stage.reply_to,
            Some(ResolvedReply::Remote(RemoteResolvedMessageRef {
                remote_chat_id,
                msg_id: "old".to_owned(),
            }))
        );
    }

    #[tokio::test]
    async fn drops_reply_whose_mapping_lives_in_a_different_remote_chat() {
        let (store, _remote_chat_id) = linked_store().await;
        // The replied-to Telegram message was bridged for ANOTHER remote chat (e.g. this Telegram
        // chat was re-linked since): quoting its remote msg_id in the routed chat would reference
        // an unrelated message, so the reply link must be dropped.
        let other_chat_id = store
            .upsert_remote_chat(
                &RemoteChatKey::new(
                    Endpoint::new(ImType::Qq, "10001"),
                    PeerType::Group,
                    "888888",
                ),
                Some("other group"),
            )
            .await
            .unwrap();
        store
            .save_message_mapping(&MessageMappingDraft {
                remote_chat_id: other_chat_id,
                remote_sender_id: None,
                remote_msg_id: "old".to_owned(),
                remote_part_id: RemotePartId::primary(),
                tg_chat_id: -100,
                tg_msg_id: 10,
                content: "old".to_owned(),
                status: MessageStatus::Sent,
            })
            .await
            .unwrap();
        let mut message = telegram_message(42, "reply");
        message.reply_to = Some(SourceMessageRef::Telegram {
            chat: TelegramChatRef { chat_id: -100 },
            msg_id: 10,
        });
        let resolver = TelegramToRemoteResolver::new(store);

        let outcome = resolver
            .resolve(
                IngestedMessage::new(BridgeDirection::TelegramToRemote, message),
                meta(),
            )
            .await
            .unwrap();

        let ResolveOutcome::Resolved(resolved) = outcome else {
            unreachable!();
        };
        assert_eq!(resolved.context.stage.reply_to, None);
        assert_eq!(resolved.context.diagnostics().len(), 1);
        assert_eq!(
            resolved.context.diagnostics()[0].kind,
            crate::domain::PipelineDiagnosticKind::ReplyMappingMissing
        );
        assert!(
            resolved.context.diagnostics()[0]
                .message
                .contains("different remote chat"),
            "diagnostic should say the mapping is in another chat, got: {}",
            resolved.context.diagnostics()[0].message
        );
    }

    #[tokio::test]
    async fn skips_when_no_route_exists() {
        let store = migrated_store().await;
        let resolver = TelegramToRemoteResolver::new(store);

        let outcome = resolver
            .resolve(
                IngestedMessage::new(
                    BridgeDirection::TelegramToRemote,
                    telegram_message(42, "hello"),
                ),
                meta(),
            )
            .await
            .unwrap();

        let ResolveOutcome::Skipped(skipped) = outcome else {
            unreachable!();
        };
        assert_eq!(skipped.reason, crate::domain::SkipReason::NoRoute);
        assert_eq!(
            skipped.common.diagnostics[0].kind,
            crate::domain::PipelineDiagnosticKind::RouteMissing
        );
    }

    #[tokio::test]
    async fn pipeline_delivers_and_persists_mapping_effects() {
        let (store, remote_chat_id) = linked_store().await;
        let sender = FakeOneBotSender::new();
        let pipeline = TelegramToRemotePipeline::new(store.clone(), sender.clone());

        let outcome = pipeline
            .process(
                IngestedMessage::new(
                    BridgeDirection::TelegramToRemote,
                    telegram_message(42, "hello"),
                ),
                meta(),
            )
            .await
            .unwrap();

        let TelegramToRemotePipelineOutcome::Delivered(delivered) = outcome else {
            unreachable!();
        };
        assert!(delivered.effects.diagnostics.is_empty());
        assert_eq!(sender.sent().len(), 1);
        assert_eq!(sender.sent()[0].content, "hello");
        assert_eq!(sender.sent()[0].target.remote_id, "42");

        let mapping = store
            .message_mapping_by_telegram(-100, 42)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(mapping.remote_chat_id, remote_chat_id);
        assert_eq!(mapping.remote_msg_id, "r900");
        assert_eq!(mapping.remote_part_id, RemotePartId::primary());
    }

    #[tokio::test]
    async fn pipeline_runs_media_enricher_after_resolve_and_before_render() {
        let (store, _) = linked_store().await;
        let sender = FakeOneBotSender::new();
        let pipeline = TelegramToRemotePipeline::with_store_applier_lane_manager_and_enricher(
            store.clone(),
            sender.clone(),
            store,
            DeliveryLaneManager::new(),
            BytesMediaEnricher,
        );

        let outcome = pipeline
            .process(
                IngestedMessage::new(
                    BridgeDirection::TelegramToRemote,
                    telegram_image_message(42, "tg-photo-1"),
                ),
                meta(),
            )
            .await
            .unwrap();

        let TelegramToRemotePipelineOutcome::Delivered(delivered) = outcome else {
            unreachable!();
        };
        assert!(delivered.effects.diagnostics.is_empty());
        let MessagePart::Media(media) = &sender.sent()[0].parts[0] else {
            unreachable!();
        };
        assert_eq!(
            media.source,
            MediaSource::Bytes {
                bytes: vec![1, 2, 3]
            }
        );
    }

    #[tokio::test]
    async fn media_download_failure_does_not_relay_placeholder_or_write_mapping() {
        let (store, _) = linked_store().await;
        let sender = FakeOneBotSender::new();
        let pipeline = TelegramToRemotePipeline::with_store_applier_lane_manager_and_enricher(
            store.clone(),
            sender.clone(),
            store,
            DeliveryLaneManager::new(),
            MediaFailingEnricher,
        );

        let outcome = pipeline
            .process(
                IngestedMessage::new(
                    BridgeDirection::TelegramToRemote,
                    telegram_image_message(42, "tg-photo-1"),
                ),
                meta(),
            )
            .await
            .unwrap();

        let TelegramToRemotePipelineOutcome::Delivered(delivered) = outcome else {
            unreachable!();
        };
        // Nothing reaches the remote — the "[表情下载失败]" placeholder is NOT relayed.
        assert!(
            sender.sent().is_empty(),
            "media-failed message must not be delivered to remote"
        );
        // No mapping is written, so the failure can never be quoted back from remote->telegram.
        assert!(
            !delivered
                .effects
                .store_commands
                .iter()
                .any(|command| matches!(
                    command,
                    crate::domain::StoreCommand::SaveMessageMapping(_)
                )),
            "no SaveMessageMapping for a media-failed message"
        );
        // The MediaFailed diagnostic rides in the effects, which drives the Telegram-side notice.
        assert!(
            delivered
                .effects
                .diagnostics
                .iter()
                .any(|d| d.kind == crate::domain::PipelineDiagnosticKind::MediaFailed),
            "MediaFailed diagnostic must surface in effects"
        );
        assert!(delivered.report.receipts.is_empty());
    }

    #[tokio::test]
    async fn skips_duplicate_telegram_message_after_mapping_is_saved() {
        let (store, remote_chat_id) = linked_store().await;
        store
            .save_message_mapping(&mapping_draft(remote_chat_id, "existing", 42))
            .await
            .unwrap();
        let sender = FakeOneBotSender::new();
        let pipeline = TelegramToRemotePipeline::new(store, sender.clone());

        let outcome = pipeline
            .process(
                IngestedMessage::new(
                    BridgeDirection::TelegramToRemote,
                    telegram_message(42, "duplicate"),
                ),
                meta(),
            )
            .await
            .unwrap();

        let TelegramToRemotePipelineOutcome::Skipped(skipped) = outcome else {
            unreachable!();
        };
        assert_eq!(skipped.reason, crate::domain::SkipReason::Duplicate);
        assert!(sender.sent().is_empty());
    }

    // ---- pre-download resident reservation ----

    /// A `FakeOneBotSender` that also exposes a per-endpoint resident-byte budget, so the pipeline's
    /// pre-download reservation can be exercised deterministically.
    #[derive(Clone)]
    struct BudgetedFakeSender {
        inner: FakeOneBotSender,
        budget: Arc<tokio::sync::Semaphore>,
        capacity: usize,
    }

    impl BudgetedFakeSender {
        fn new(capacity: usize) -> Self {
            Self {
                inner: FakeOneBotSender::new(),
                budget: Arc::new(tokio::sync::Semaphore::new(capacity)),
                capacity,
            }
        }
    }

    impl OneBotSender for BudgetedFakeSender {
        fn send<'a>(
            &'a self,
            target: &'a RemoteDeliveryTarget,
            item: &'a RenderItem<crate::domain::OneBotRenderMessage>,
        ) -> Pin<
            Box<
                dyn Future<Output = Result<RemoteResolvedMessageRef, OneBotDeliveryError>>
                    + Send
                    + 'a,
            >,
        > {
            self.inner.send(target, item)
        }

        fn resident_byte_budget<'a>(
            &'a self,
            _endpoint: &'a Endpoint,
        ) -> Pin<Box<dyn Future<Output = Option<crate::delivery::ResidentByteBudget>> + Send + 'a>>
        {
            let budget = crate::delivery::ResidentByteBudget {
                semaphore: self.budget.clone(),
                capacity: self.capacity,
                group_keepalive: Vec::new(),
            };
            Box::pin(async move { Some(budget) })
        }
    }

    fn resolved_remote_message(parts: Vec<MessagePart>) -> ResolvedMessage {
        use crate::domain::{DeliveryTarget, DisplayContext, ResolvedStage};
        let chat = TelegramChatRef { chat_id: -100 };
        let mut message = telegram_message(42, "");
        message.parts = parts;
        message.chat = SourceChat::Telegram(chat);
        IngestedMessage::new(BridgeDirection::TelegramToRemote, message).into_resolved(
            ResolvedStage {
                remote_chat_id: RemoteChatId(9),
                remote_sender_id: None,
                target: DeliveryTarget::Remote(RemoteDeliveryTarget::new(
                    Endpoint::new(ImType::Qq, "10001"),
                    RemoteChatId(9),
                    PeerType::Group,
                    "42",
                )),
                reply_to: None,
                display: DisplayContext::default(),
            },
        )
    }

    fn known_size_image(size: u64) -> MessagePart {
        MessagePart::Media(MediaPart {
            kind: MediaKind::Image,
            source: MediaSource::PlatformFile {
                id: "file-1".to_owned(),
            },
            filename: None,
            mime: None,
            caption: Vec::new(),
            size: Some(size),
            duration_ms: None,
            dimensions: None,
        })
    }

    fn unknown_size_image() -> MessagePart {
        MessagePart::Media(MediaPart {
            kind: MediaKind::Image,
            source: MediaSource::PlatformFile {
                id: "file-unknown".to_owned(),
            },
            filename: None,
            mime: None,
            caption: Vec::new(),
            size: None,
            duration_ms: None,
            dimensions: None,
        })
    }

    fn bytes_image(bytes: Vec<u8>) -> MessagePart {
        MessagePart::Media(MediaPart {
            kind: MediaKind::Image,
            source: MediaSource::Bytes { bytes },
            filename: None,
            mime: None,
            caption: Vec::new(),
            size: None,
            duration_ms: None,
            dimensions: None,
        })
    }

    #[tokio::test]
    async fn baseline_reservation_blocks_a_known_size_media_to_a_saturated_endpoint() {
        // The pipeline reserves a known-size media's bytes BEFORE enrich
        // downloads them. With the budget saturated, the BASELINE reservation must PARK (the message
        // never reaches download) until the budget frees — bounding raw bytes across concurrent lanes.
        let capacity = 4096;
        let sender = BudgetedFakeSender::new(capacity);
        let budget = sender.budget.clone();
        let deliverer = OneBotDeliverer::new(sender);
        // weight = 900 + base64(900) = 2100 (<= capacity), so it fits but needs free permits.
        let resolved = resolved_remote_message(vec![known_size_image(900)]);

        let hog = budget
            .clone()
            .acquire_many_owned(capacity as u32)
            .await
            .unwrap();
        let blocked = tokio::time::timeout(
            std::time::Duration::from_millis(100),
            super::ResidentReservation::reserve_baseline(&deliverer, &resolved, None),
        )
        .await;
        assert!(
            blocked.is_err(),
            "a known-size media must park at the baseline reservation when the budget is saturated",
        );

        drop(hog);
        let reserved = tokio::time::timeout(
            std::time::Duration::from_secs(1),
            super::ResidentReservation::reserve_baseline(&deliverer, &resolved, None),
        )
        .await;
        assert!(
            reserved.is_ok(),
            "the baseline reservation must succeed once the budget frees",
        );
        assert_eq!(budget.available_permits(), capacity - 2100);
    }

    #[tokio::test]
    async fn size_unknown_media_is_gated_at_the_cap_before_download_then_shrinks() {
        // A SIZE-UNKNOWN media must be reserved at the enricher's download cap BEFORE
        // download (so it can't pile up post-download across lanes), then shrink to its ACTUAL size
        // after download.
        let capacity = 8192;
        let cap = 1500; // download cap → unknown baseline = 1500 + base64(1500) = 1500 + 2000 = 3500.
        let sender = BudgetedFakeSender::new(capacity);
        let budget = sender.budget.clone();
        let deliverer = OneBotDeliverer::new(sender);
        let pre = resolved_remote_message(vec![unknown_size_image()]);

        // GATE: with the budget saturated, the baseline (charging the cap) must PARK before download.
        let hog = budget
            .clone()
            .acquire_many_owned(capacity as u32)
            .await
            .unwrap();
        let blocked = tokio::time::timeout(
            std::time::Duration::from_millis(100),
            super::ResidentReservation::reserve_baseline(&deliverer, &pre, Some(cap)),
        )
        .await;
        assert!(
            blocked.is_err(),
            "a size-unknown media must be gated at the download cap BEFORE download",
        );
        drop(hog);

        // Freed: the baseline reserves the conservative cap (3500), gating the media before download.
        let mut reservation =
            super::ResidentReservation::reserve_baseline(&deliverer, &pre, Some(cap)).await;
        assert_eq!(
            budget.available_permits(),
            capacity - 3500,
            "the size-unknown baseline must reserve the download cap",
        );

        // After download (actual 900 bytes → 2100), the true-up SHRINKS the over-reservation back.
        let post = resolved_remote_message(vec![bytes_image(vec![0u8; 900])]);
        reservation.true_up(&post).await;
        assert_eq!(
            budget.available_permits(),
            capacity - 2100,
            "the true-up must shrink the conservative reservation to the actual downloaded bytes",
        );
    }

    #[tokio::test]
    async fn oversized_message_is_rejected_before_download() {
        // A message whose inline media already exceed the endpoint's whole resident
        // budget is rejected BEFORE download (not capped-and-run), and reserves nothing.
        let capacity = 4096; // a 4000-byte known media → 4000 + base64(4000) = 9336 > capacity.
        let sender = BudgetedFakeSender::new(capacity);
        let budget = sender.budget.clone();
        let deliverer = OneBotDeliverer::new(sender);
        let resolved = resolved_remote_message(vec![known_size_image(4000)]);

        let reservation =
            super::ResidentReservation::reserve_baseline(&deliverer, &resolved, None).await;

        assert!(
            reservation.is_oversized(),
            "a message exceeding the endpoint resident budget must be flagged oversized",
        );
        assert_eq!(
            budget.available_permits(),
            capacity,
            "an oversized message must reserve nothing (rejected before download)",
        );
    }

    #[tokio::test]
    async fn text_only_message_reserves_nothing_and_is_never_gated() {
        // A message with no inline media reserves 0, so it never blocks even on a saturated budget.
        let capacity = 4096;
        let sender = BudgetedFakeSender::new(capacity);
        let budget = sender.budget.clone();
        let deliverer = OneBotDeliverer::new(sender);
        let resolved = resolved_remote_message(vec![MessagePart::text("hello")]);

        let _hog = budget
            .clone()
            .acquire_many_owned(capacity as u32)
            .await
            .unwrap();

        // reserve_baseline returns immediately (weight 0) even though the budget is fully held.
        let _reservation = tokio::time::timeout(
            std::time::Duration::from_millis(100),
            super::ResidentReservation::reserve_baseline(&deliverer, &resolved, None),
        )
        .await
        .expect("a text-only message must not block on the reservation");
    }

    #[tokio::test]
    async fn oversized_message_surfaces_a_delivery_failed_diagnostic_through_effects() {
        // An oversized message must NOT fail as a silent pipeline error (the live
        // dispatch only logs that). It must surface a user-visible DeliveryFailed diagnostic through
        // the normal effects path (→ reply to the Telegram source, the same as a real delivery
        // failure), while still reserving and downloading nothing.
        let (store, _) = linked_store().await;
        let capacity = 4096; // a 4000-byte known image → 4000 + base64(4000) = 9336 > capacity.
        let sender = BudgetedFakeSender::new(capacity);
        let budget = sender.budget.clone();
        let pipeline = TelegramToRemotePipeline::new(store, sender.clone());

        let mut message = telegram_message(77, "");
        message.parts = vec![known_size_image(4000)];
        let outcome = pipeline
            .process(
                IngestedMessage::new(BridgeDirection::TelegramToRemote, message),
                meta(),
            )
            .await
            .unwrap();

        let TelegramToRemotePipelineOutcome::Delivered(delivered) = outcome else {
            unreachable!();
        };
        assert!(
            delivered.report.is_complete_failure(),
            "an oversized message must produce a complete-failure delivery report",
        );
        assert!(
            delivered
                .effects
                .diagnostics
                .iter()
                .any(|d| d.kind == crate::domain::PipelineDiagnosticKind::DeliveryFailed),
            "the failure must surface a user-visible DeliveryFailed diagnostic (→ reply to source)",
        );
        assert!(
            sender.inner.sent().is_empty(),
            "an oversized message must not be delivered",
        );
        assert_eq!(
            budget.available_permits(),
            capacity,
            "an oversized message must reserve nothing (rejected before download)",
        );
    }

    #[tokio::test]
    async fn post_download_true_up_grow_is_best_effort_and_never_blocks() {
        // When a known size hint UNDER-counted the actual download, the post-download
        // true-up must NOT block waiting for budget — the bytes are already resident, so blocking
        // would recreate a post-download wait window. It takes what the pool can give immediately.
        let capacity = 8192;
        let sender = BudgetedFakeSender::new(capacity);
        let budget = sender.budget.clone();
        let deliverer = OneBotDeliverer::new(sender);

        // Baseline: a known-size 900-byte image reserves 2100 before download.
        let pre = resolved_remote_message(vec![known_size_image(900)]);
        let mut reservation =
            super::ResidentReservation::reserve_baseline(&deliverer, &pre, None).await;
        assert_eq!(budget.available_permits(), capacity - 2100);

        // Saturate the rest of the pool so a BLOCKING grow would park indefinitely.
        let hog = budget
            .clone()
            .acquire_many_owned((capacity - 2100) as u32)
            .await
            .unwrap();

        // The media turned out larger than its hint (3000 bytes → 7000 weight). The grow must return
        // promptly (best-effort) rather than block; held stays at the baseline (no permits were free).
        let post = resolved_remote_message(vec![bytes_image(vec![0u8; 3000])]);
        let grew = tokio::time::timeout(
            std::time::Duration::from_millis(100),
            reservation.true_up(&post),
        )
        .await;
        assert!(
            grew.is_ok(),
            "the post-download true-up grow must not block when the bytes are already resident",
        );
        assert_eq!(
            budget.available_permits(),
            0,
            "a contended best-effort grow acquires nothing (the pool is fully held)",
        );

        drop(hog);
        // With the pool free again, a best-effort grow DOES acquire (accurate accounting in the common
        // under-count case): held rises to the actual 7000-byte weight.
        reservation.true_up(&post).await;
        assert_eq!(budget.available_permits(), capacity - 7000);
    }

    #[tokio::test]
    async fn post_pipeline_effects_synthesize_pipeline_failed_on_err() {
        let recorder = RecordingEffectsExecutor::default();
        let source = SourceMessageRef::Telegram {
            chat: TelegramChatRef { chat_id: -100 },
            msg_id: 42,
        };

        // A hard pipeline error (here a resolve-stage store failure) must synthesize a
        // PipelineFailed diagnostic so the operator-facing sinks see it.
        let outcome: Result<TelegramToRemotePipelineOutcome, _> =
            Err(super::TelegramToRemotePipelineError::Resolve(
                super::TelegramToRemoteResolveError::Store(
                    crate::store::StoreError::MissingAfterWrite,
                ),
            ));
        super::run_post_pipeline_effects(Some(&recorder), &source, &outcome).await;

        let executed = recorder.executed();
        assert_eq!(executed.len(), 1);
        assert_eq!(executed[0].direction, BridgeDirection::TelegramToRemote);
        assert_eq!(executed[0].source, source);
        assert!(executed[0].store_commands.is_empty());
        assert!(executed[0].notify_commands.is_empty());
        assert_eq!(executed[0].diagnostics.len(), 1);
        assert_eq!(
            executed[0].diagnostics[0].kind,
            crate::domain::PipelineDiagnosticKind::PipelineFailed
        );
        assert!(executed[0].diagnostics[0].message.contains("resolve error"));

        // A skipped outcome with no accumulated diagnostics stays silent (no empty effects run).
        let skipped = IngestedMessage::new(
            BridgeDirection::TelegramToRemote,
            telegram_message(43, "hello"),
        )
        .skip(crate::domain::SkipReason::Duplicate);
        let outcome = Ok(TelegramToRemotePipelineOutcome::Skipped(Box::new(skipped)));
        super::run_post_pipeline_effects(Some(&recorder), &source, &outcome).await;
        assert_eq!(recorder.executed().len(), 1);
    }

    #[tokio::test]
    async fn pipeline_err_reaches_effects_executor_through_the_lane_job() {
        // An UNMIGRATED store makes resolve's first mapping query fail with a StoreError, so the
        // lane job errors before producing an outcome — proving the enqueue → lane job → Err arm
        // wiring hands a PipelineFailed diagnostic to the injected executor.
        let store = SqliteStore::in_memory().await.unwrap();
        let recorder = RecordingEffectsExecutor::default();
        let pipeline = TelegramToRemotePipeline::new(store, FakeOneBotSender::new())
            .with_effects_executor(Arc::new(recorder.clone()));

        let result = pipeline
            .process(
                IngestedMessage::new(
                    BridgeDirection::TelegramToRemote,
                    telegram_message(42, "hello"),
                ),
                meta(),
            )
            .await;

        assert!(result.is_err(), "an unmigrated store must fail resolve");
        let executed = recorder.executed();
        assert_eq!(executed.len(), 1);
        assert_eq!(executed[0].direction, BridgeDirection::TelegramToRemote);
        assert_eq!(
            executed[0].source,
            SourceMessageRef::Telegram {
                chat: TelegramChatRef { chat_id: -100 },
                msg_id: 42,
            }
        );
        assert_eq!(executed[0].diagnostics.len(), 1);
        assert_eq!(
            executed[0].diagnostics[0].kind,
            crate::domain::PipelineDiagnosticKind::PipelineFailed
        );
        assert!(executed[0].diagnostics[0].message.contains("resolve error"));
    }
}
