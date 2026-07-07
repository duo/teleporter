use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::Duration;

// tokio's Instant (a thin std wrapper in production) so the title-edit backoff TTL runs on
// virtual time under `start_paused` tests — std::time::Instant cannot be advanced by the paused
// clock.
use tokio::time::Instant;

use crate::delivery::{
    ArchiveTopicRecovery, ArchiveTopicRecoveryService, DeliveryLaneError, DeliveryLaneManager,
    DeliveryLaneTicket, TelegramDeliverError, TelegramDeliverer, TelegramSender,
};
use crate::domain::{
    BridgeDirection, DeliveryLaneKey, DeliveryTarget, DisplayContext, IngestedMessage,
    ManagementHeader, PeerType, PipelineDiagnosticKind, PipelineEffects, RemoteChatId,
    RemoteChatKey, ResolveOutcome, ResolvedReply, ResolvedStage, SenderBadge, SenderIdentity,
    SkipReason, SkippedMessage, SourceMessageRef, TelegramDeliveryTarget, TelegramMessageRef,
};
use crate::render::{TelegramRenderError, TelegramRenderer};
use crate::routing::{RemoteToTelegramRoute, RoutingError, RoutingService, TelegramRouteSource};
use crate::services::{
    NoopResolvedMessageEnricher, NoopResolvedMessagePolicy, PendingSelfSend,
    ResolvedMessageEnricher, ResolvedMessagePolicy, ResolvedMessagePolicyOutcome,
};
use crate::store::{SqliteStore, StoreError};

use super::admission::NewChatAdmission;
use super::{PipelineEffectsExecutor, StoreCommandApplier, apply_store_commands};

#[derive(Clone)]
pub struct RemoteToTelegramPipeline<C, S, A = SqliteStore, E = NoopResolvedMessageEnricher> {
    resolver: RemoteToTelegramResolver<C>,
    policy: Arc<dyn ResolvedMessagePolicy>,
    enricher: E,
    renderer: TelegramRenderer,
    deliverer: TelegramDeliverer<S>,
    store_commands: A,
    lanes: DeliveryLaneManager,
    effects_executor: Option<Arc<dyn PipelineEffectsExecutor>>,
}

impl<C, S> RemoteToTelegramPipeline<C, S, SqliteStore, NoopResolvedMessageEnricher>
where
    C: ArchiveTopicCreator + Clone + 'static,
    S: TelegramSender + Clone + 'static,
{
    pub fn new(
        store: SqliteStore,
        management_target: TelegramDeliveryTarget,
        archive_topics: C,
        sender: S,
    ) -> Self {
        Self::with_store_applier_lane_manager_and_enricher(
            store.clone(),
            management_target,
            archive_topics,
            sender,
            store,
            DeliveryLaneManager::new(),
            NoopResolvedMessageEnricher,
        )
    }
}

impl<C, S, A> RemoteToTelegramPipeline<C, S, A, NoopResolvedMessageEnricher>
where
    C: ArchiveTopicCreator + Clone + 'static,
    S: TelegramSender + Clone + 'static,
    A: StoreCommandApplier + Clone + 'static,
{
    pub fn with_store_applier(
        store: SqliteStore,
        management_target: TelegramDeliveryTarget,
        archive_topics: C,
        sender: S,
        store_commands: A,
    ) -> Self {
        Self::with_store_applier_lane_manager_and_enricher(
            store,
            management_target,
            archive_topics,
            sender,
            store_commands,
            DeliveryLaneManager::new(),
            NoopResolvedMessageEnricher,
        )
    }

    pub fn with_store_applier_and_lane_manager(
        store: SqliteStore,
        management_target: TelegramDeliveryTarget,
        archive_topics: C,
        sender: S,
        store_commands: A,
        lanes: DeliveryLaneManager,
    ) -> Self {
        Self::with_store_applier_lane_manager_and_enricher(
            store,
            management_target,
            archive_topics,
            sender,
            store_commands,
            lanes,
            NoopResolvedMessageEnricher,
        )
    }
}

impl<C, S, A, E> RemoteToTelegramPipeline<C, S, A, E>
where
    C: ArchiveTopicCreator + Clone + 'static,
    S: TelegramSender + Clone + 'static,
    A: StoreCommandApplier + Clone + 'static,
    E: ResolvedMessageEnricher + Clone + 'static,
{
    pub fn with_store_applier_lane_manager_and_enricher(
        store: SqliteStore,
        management_target: TelegramDeliveryTarget,
        archive_topics: C,
        sender: S,
        store_commands: A,
        lanes: DeliveryLaneManager,
        enricher: E,
    ) -> Self {
        // Deleted-archive-topic recovery shares the resolver's creator, so a recreated topic goes
        // through the same flood/retry policy and title semantics as a first-contact one.
        let recovery: Arc<dyn ArchiveTopicRecovery> = Arc::new(ArchiveTopicRecoveryService::new(
            store.clone(),
            archive_topics.clone(),
        ));
        Self {
            resolver: RemoteToTelegramResolver::new(store, management_target, archive_topics),
            policy: Arc::new(NoopResolvedMessagePolicy),
            enricher,
            renderer: TelegramRenderer,
            deliverer: TelegramDeliverer::new(sender).with_archive_topic_recovery(recovery),
            store_commands,
            lanes,
            effects_executor: None,
        }
    }

    pub fn with_resolved_message_policy(mut self, policy: Arc<dyn ResolvedMessagePolicy>) -> Self {
        self.policy = policy;
        self
    }

    /// Share the self-send guard with the OneBot deliverer (which records every relay) so this
    /// pipeline's dedup can suppress the platform echo of a just-relayed message before its mapping
    /// write commits. Inject the SAME `Arc` here and on the telegram->remote pipeline.
    pub fn with_pending_self_send(mut self, pending_self_send: Arc<PendingSelfSend>) -> Self {
        self.resolver.set_pending_self_send(pending_self_send);
        self
    }

    /// Share the first-contact admission budget with the event pipeline — inject the SAME `Arc`
    /// here and there so message and recall traffic draw from one per-endpoint budget.
    pub fn with_new_chat_admission(mut self, admission: Arc<NewChatAdmission>) -> Self {
        self.resolver.set_new_chat_admission(admission);
        self
    }

    /// Inject the post-pipeline effects executor so notify/diagnostic effects run inside
    /// the lane job (on the session's serial worker), restoring per-session ordering.
    pub fn with_effects_executor(mut self, executor: Arc<dyn PipelineEffectsExecutor>) -> Self {
        self.effects_executor = Some(executor);
        self
    }

    /// Resolve the source lane and enqueue the pipeline job, returning the lane
    /// ticket without awaiting the job. The caller decides whether to block on the
    /// result (`process`) or hand the ticket to a detached completion (`BridgeApp::
    /// dispatch_onebot_input`). The ordered, fast part (lane-key resolution + enqueue)
    /// happens here; the slow part (resolve/enrich/render/deliver, incl. API round-trips)
    /// runs concurrently in the lane worker.
    pub async fn enqueue(
        &self,
        ingested: IngestedMessage,
    ) -> Result<
        DeliveryLaneTicket<Result<RemoteToTelegramPipelineOutcome, RemoteToTelegramPipelineError>>,
        RemoteToTelegramPipelineError,
    > {
        let (lane_key, remote_chat_id) = self.resolver.source_lane_key(&ingested).await?;
        let resolver = self.resolver.clone();
        let policy = self.policy.clone();
        let enricher = self.enricher.clone();
        let renderer = self.renderer;
        let deliverer = self.deliverer.clone();
        let store_commands = self.store_commands.clone();
        let runner = RemoteToTelegramRunContext {
            resolver,
            policy,
            enricher,
            renderer,
            deliverer,
            store_commands,
        };
        let effects_executor = self.effects_executor.clone();
        // Cloned before `ingested` moves into the lane job: the Err arm of the effects hand-off
        // needs the source ref to synthesize a `PipelineFailed` diagnostic (the error itself
        // carries no source context).
        let source = ingested.context.common.source.clone();
        // Aliases the timer in `ingested.context.common`; stages recorded inside the run are visible
        // here for the single end-of-job emit. (The pre-lane `source_lane_key` upsert above runs
        // before `mark_job_start`, so its time is folded into `lane_wait`.)
        let timer = ingested.context.common.timer.clone();
        let ticket = self
            .lanes
            .enqueue(lane_key, async move {
                timer.mark_job_start();
                let effects_timer = timer.clone();
                let run = async move {
                    let outcome = run_ingested_message(runner, ingested, remote_chat_id).await;
                    let effects_span = effects_timer.span();
                    run_post_pipeline_effects(effects_executor.as_deref(), &source, &outcome).await;
                    effects_span.end_effects();
                    outcome
                };
                // Keep a flood-wait accumulator in scope for the whole run; `run_resolved_message`
                // reads it as a delta around deliver so a 420 during resolve (`create_forum_topic`) or
                // effects (a notification send) stays in those stages' wall-clock, and only
                // deliver-stage sleeps land in `deliver.flood_wait`. Skipped (no alloc) when disabled.
                let outcome = if timer.is_enabled() {
                    crate::services::timing::with_flood_wait_scope(run).await
                } else {
                    run.await
                };
                timer.finish_and_log(remote_to_telegram_outcome_label(&outcome));
                outcome
            })
            .await?;

        Ok(ticket)
    }

    pub async fn process(
        &self,
        ingested: IngestedMessage,
    ) -> Result<RemoteToTelegramPipelineOutcome, RemoteToTelegramPipelineError> {
        let ticket = self.enqueue(ingested).await?;
        let outcome = ticket.recv().await??;

        Ok(outcome)
    }
}

/// Run the post-pipeline effects (notify + diagnostics) inside the lane job, after store
/// commands have already been applied by the pipeline. Skipped outcomes can still carry
/// diagnostics recorded before the skip (e.g. a `ReplyMappingMissing` note from resolve, kept by
/// a later policy skip), so they run effects too when non-empty; a hard `Err` (resolve, render,
/// deliver) synthesizes a `PipelineFailed` diagnostic and runs effects so the failure reaches
/// the operator-facing sinks instead of only the dispatch log. See docs/actor-runtime.md §4.3.
async fn run_post_pipeline_effects(
    executor: Option<&dyn PipelineEffectsExecutor>,
    source: &SourceMessageRef,
    outcome: &Result<RemoteToTelegramPipelineOutcome, RemoteToTelegramPipelineError>,
) {
    let Some(executor) = executor else {
        return;
    };
    match outcome {
        Ok(RemoteToTelegramPipelineOutcome::Delivered(delivered)) => {
            executor.execute(&delivered.effects).await;
        }
        Ok(RemoteToTelegramPipelineOutcome::Skipped(skipped)) => {
            let effects = PipelineEffects::new(skipped.common.clone());
            if !effects.is_empty() {
                executor.execute(&effects).await;
            }
        }
        Err(error) => {
            let mut effects = PipelineEffects {
                direction: BridgeDirection::RemoteToTelegram,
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

struct RemoteToTelegramRunContext<C, E, S, A> {
    resolver: RemoteToTelegramResolver<C>,
    policy: Arc<dyn ResolvedMessagePolicy>,
    enricher: E,
    renderer: TelegramRenderer,
    deliverer: TelegramDeliverer<S>,
    store_commands: A,
}

async fn run_ingested_message<C, E, S, A>(
    runner: RemoteToTelegramRunContext<C, E, S, A>,
    ingested: IngestedMessage,
    remote_chat_id: RemoteChatId,
) -> Result<RemoteToTelegramPipelineOutcome, RemoteToTelegramPipelineError>
where
    C: ArchiveTopicCreator,
    E: ResolvedMessageEnricher,
    S: TelegramSender,
    A: StoreCommandApplier,
{
    let timer = ingested.context.common.timer.clone();
    let resolve_span = timer.span();
    let resolve_outcome = runner
        .resolver
        .resolve_known_remote_chat(ingested, remote_chat_id)
        .await?;
    resolve_span.end("resolve");
    let resolved = match resolve_outcome {
        ResolveOutcome::Resolved(resolved) => resolved,
        ResolveOutcome::Skipped(skipped) => {
            return Ok(RemoteToTelegramPipelineOutcome::Skipped(Box::new(skipped)));
        }
    };
    let policy_span = timer.span();
    let policy_outcome = runner.policy.apply_resolved_message(resolved).await;
    policy_span.end("policy");
    let resolved = match policy_outcome {
        ResolvedMessagePolicyOutcome::Continue(resolved) => resolved,
        ResolvedMessagePolicyOutcome::Skip(skipped) => {
            return Ok(RemoteToTelegramPipelineOutcome::Skipped(Box::new(skipped)));
        }
    };
    let enrich_span = timer.span();
    let resolved = runner.enricher.enrich_resolved_message(resolved).await;
    enrich_span.end("enrich");
    let delivered = run_resolved_message(
        runner.renderer,
        runner.deliverer,
        runner.store_commands,
        resolved,
    )
    .await?;

    Ok(RemoteToTelegramPipelineOutcome::Delivered(Box::new(
        delivered,
    )))
}

async fn run_resolved_message<S, A>(
    renderer: TelegramRenderer,
    deliverer: TelegramDeliverer<S>,
    store_commands: A,
    resolved: crate::domain::ResolvedMessage,
) -> Result<RemoteToTelegramDelivered, RemoteToTelegramPipelineError>
where
    S: TelegramSender,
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

    Ok(RemoteToTelegramDelivered {
        report: delivery.report,
        effects,
    })
}

/// Terminal-outcome label for the timing line (`outcome=...`).
fn remote_to_telegram_outcome_label(
    outcome: &Result<RemoteToTelegramPipelineOutcome, RemoteToTelegramPipelineError>,
) -> &'static str {
    match outcome {
        Ok(RemoteToTelegramPipelineOutcome::Delivered(_)) => "delivered",
        Ok(RemoteToTelegramPipelineOutcome::Skipped(_)) => "skipped",
        Err(_) => "error",
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum RemoteToTelegramPipelineOutcome {
    Skipped(Box<SkippedMessage>),
    Delivered(Box<RemoteToTelegramDelivered>),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteToTelegramDelivered {
    pub report: crate::domain::DeliveryReport,
    pub effects: PipelineEffects,
}

#[derive(Debug, thiserror::Error)]
pub enum RemoteToTelegramPipelineError {
    #[error("resolve error: {0}")]
    Resolve(#[from] RemoteToTelegramResolveError),

    #[error("render error: {0}")]
    Render(#[from] TelegramRenderError),

    #[error("deliver error: {0}")]
    Deliver(#[from] TelegramDeliverError),

    #[error("delivery lane error: {0}")]
    Lane(#[from] DeliveryLaneError),
}

/// How long a failed archive-topic rename suppresses further edit RPCs for the same
/// (chat, topic, desired title). A permanent failure (e.g. the bot's manage_topics right was
/// revoked) would otherwise burn one RPC per bridged message; the TTL keeps the retry cadence
/// bounded while still self-healing once the cause is fixed.
const TITLE_EDIT_BACKOFF_TTL: Duration = Duration::from_secs(15 * 60);

/// Backoff key for a failed archive-topic rename. The DESIRED title is part of the key on
/// purpose: a display-name change during the window forms a new key and is attempted
/// immediately, instead of being held hostage by the previous title's failure.
type TitleEditBackoffKey = (RemoteChatId, i32, String);

#[derive(Clone)]
pub struct RemoteToTelegramResolver<C> {
    store: SqliteStore,
    routing: RoutingService,
    archive_topics: C,
    pending_self_send: Arc<PendingSelfSend>,
    /// Failed-rename backoff (see [`TITLE_EDIT_BACKOFF_TTL`]). Shared across resolver clones so
    /// the suppression holds wherever the message enters. Bounded without a sweeper: entries are
    /// keyed per failing (topic, desired title), expired ones are dropped whenever a new failure
    /// is recorded (failures are the only writers) or the same key is checked again.
    title_edit_backoff: Arc<Mutex<HashMap<TitleEditBackoffKey, Instant>>>,
    title_edit_backoff_ttl: Duration,
    /// First-contact gate consulted before a chat key is durably minted (see
    /// [`crate::pipelines::NewChatAdmission`]); shared with the event pipeline so both draw from
    /// one per-endpoint budget.
    new_chat_admission: Arc<NewChatAdmission>,
}

impl<C> RemoteToTelegramResolver<C>
where
    C: ArchiveTopicCreator,
{
    pub fn new(
        store: SqliteStore,
        management_target: TelegramDeliveryTarget,
        archive_topics: C,
    ) -> Self {
        let routing = RoutingService::new(store.clone(), management_target);
        Self {
            store,
            routing,
            archive_topics,
            pending_self_send: Arc::new(PendingSelfSend::new()),
            title_edit_backoff: Arc::new(Mutex::new(HashMap::new())),
            title_edit_backoff_ttl: TITLE_EDIT_BACKOFF_TTL,
            new_chat_admission: Arc::new(NewChatAdmission::new()),
        }
    }

    /// Share the first-contact admission budget with the event pipeline (production wires ONE
    /// instance into both; a private default remains for bare constructions and tests).
    pub fn set_new_chat_admission(&mut self, admission: Arc<NewChatAdmission>) {
        self.new_chat_admission = admission;
    }

    /// Share the self-send guard populated by the OneBot deliverer, so this dedup can suppress the
    /// echo of a just-relayed message before its mapping write commits. Without this the resolver
    /// keeps a private, never-recorded guard (gate 1 inert; gate 2 — the mapping check — still runs).
    pub fn set_pending_self_send(&mut self, pending_self_send: Arc<PendingSelfSend>) {
        self.pending_self_send = pending_self_send;
    }

    pub async fn resolve(
        &self,
        ingested: IngestedMessage,
    ) -> Result<ResolveOutcome, RemoteToTelegramResolveError> {
        let (_, remote_chat_id) = self.source_lane_key(&ingested).await?;
        self.resolve_known_remote_chat(ingested, remote_chat_id)
            .await
    }

    pub async fn source_lane_key(
        &self,
        ingested: &IngestedMessage,
    ) -> Result<(DeliveryLaneKey, RemoteChatId), RemoteToTelegramResolveError> {
        if ingested.context.direction() != BridgeDirection::RemoteToTelegram {
            return Err(RemoteToTelegramResolveError::WrongDirection);
        }

        let (chat_key, _) = remote_source(ingested.context.source())?;
        // Existence probe first: known chats resolve regardless of key size (a legacy chat stored
        // before the size gate must keep working — the gate bounds only NEW persistence), and are
        // never charged against the first-contact budget (so a restart costs nothing).
        let remote_chat_id = match self.store.remote_chat_id_if_exists(chat_key).await? {
            Some(id) => id,
            None => {
                // A miss durably mints remote_peer/remote_chat rows + a delivery lane. Size-gate
                // BEFORE the upsert so an attacker-controlled key component (endpoint id or
                // remote id) cannot persist megabytes; then rate-gate the mint.
                if !self.new_chat_admission.key_within_size_limit(chat_key) {
                    return Err(RemoteToTelegramResolveError::OversizedChatKey);
                }
                match self.new_chat_admission.admit(chat_key) {
                    super::admission::NewChatDecision::Admitted => {
                        self.store.upsert_remote_chat(chat_key, None).await?
                    }
                    super::admission::NewChatDecision::RateLimited => {
                        return Err(RemoteToTelegramResolveError::NewChatRateLimited);
                    }
                }
            }
        };

        Ok((DeliveryLaneKey::Remote { remote_chat_id }, remote_chat_id))
    }

    pub async fn resolve_known_remote_chat(
        &self,
        mut ingested: IngestedMessage,
        remote_chat_id: RemoteChatId,
    ) -> Result<ResolveOutcome, RemoteToTelegramResolveError> {
        if ingested.context.direction() != BridgeDirection::RemoteToTelegram {
            return Err(RemoteToTelegramResolveError::WrongDirection);
        }

        let (chat_key, msg_id) = remote_source(ingested.context.source())?;

        let existing = self
            .store
            .message_mappings_by_remote_message(remote_chat_id, msg_id)
            .await?;
        // `self_originated` = the sender is our own login account, i.e. the platform echo of a
        // message we just relayed (WeChat reports the account's own outgoing messages as events).
        let self_originated = matches!(
            &ingested.message.sender.identity,
            SenderIdentity::Remote(peer) if peer.remote_id == chat_key.endpoint.login_user_id
        );
        // Self-echo dedup, gate 1 — the in-memory pending-self-send guard, keyed by the remote msg id.
        // The relay published this id the instant its send resolved, so this suppresses the echo even
        // when the relay's mapping WRITE has not committed yet — the read-before-write race the mapping
        // check (gate 2) cannot win. Content-agnostic (works for caption-less media), consume-on-hit,
        // and only for self-originated messages, so a genuine remote-typed message — carrying an id we
        // never relayed — is never affected. See services::pending_self_send.
        let guard_hit =
            self_originated && self.pending_self_send.try_consume(remote_chat_id, msg_id);
        log::debug!(
            "remote dedup check: remote_chat_id={} msg_id={} self_originated={} guard_hit={} mapping_found={}",
            remote_chat_id.0,
            msg_id,
            self_originated,
            guard_hit,
            !existing.is_empty(),
        );
        if guard_hit || !existing.is_empty() {
            return Ok(ResolveOutcome::Skipped(
                ingested.skip(SkipReason::Duplicate),
            ));
        }
        // A self-originated message that matched NEITHER gate is NOT our relay's echo: the gate-1
        // guard suppresses those the instant the send resolves. It is the account's own message that
        // did not originate from a telegram->remote relay — typed directly in the remote client, or,
        // when two logins bridge the same conversation, the same message reported by the other login.
        // Mirroring it to Telegram is the correct first-time delivery, not a duplicate, so this is a
        // routine DEBUG note. (A genuine relay-echo dedup failure is rare and would surface as a
        // visible duplicate in the linked chat; the `remote dedup check` line above carries the same
        // self_originated / guard / mapping fields for tracing it.)
        if self_originated {
            log::debug!(
                "mirroring a self-originated remote message not relayed by the bridge (direct send or cross-login report): remote_chat_id={} msg_id={}",
                remote_chat_id.0,
                msg_id,
            );
        }

        let (target, route_source) = self
            .resolve_target(chat_key, remote_chat_id, &ingested.context.common.timer)
            .await?;
        // Resolve the management-chat header while `chat_key` (borrowed from `ingested.context`) is
        // still live, before the diagnostic below needs a mutable borrow of the same context.
        let management_header = self
            .resolve_management_header(route_source, chat_key, remote_chat_id)
            .await?;
        let reply_to = match self
            .resolve_reply(&ingested, remote_chat_id, target.chat_id)
            .await?
        {
            ReplyLookup::Found(reply) => Some(reply),
            ReplyLookup::WrongChat => {
                let message = match &ingested.message.reply_to {
                    Some(SourceMessageRef::Remote { msg_id, .. }) => format!(
                        "remote reply target {msg_id} is mapped in a different Telegram chat \
                         than the delivery target (the route changed since it was bridged) — \
                         sending without the reply link"
                    ),
                    _ => "remote reply target is mapped in a different Telegram chat".to_owned(),
                };
                ingested
                    .context
                    .record_diagnostic(PipelineDiagnosticKind::ReplyMappingMissing, message);
                None
            }
            ReplyLookup::NoMapping => {
                if has_remote_reply(&ingested) {
                    // Name the replied-to remote message id so the missing mapping is diagnosable:
                    // it tells you exactly which id to check in `message_mapping` (e.g. to confirm
                    // whether the target was simply never bridged, or its id changed across a
                    // NapCat restart).
                    let message = match &ingested.message.reply_to {
                        Some(SourceMessageRef::Remote { msg_id, .. }) => {
                            format!("remote reply target {msg_id} has no Telegram mapping")
                        }
                        _ => "remote reply target has no Telegram mapping".to_owned(),
                    };
                    ingested
                        .context
                        .record_diagnostic(PipelineDiagnosticKind::ReplyMappingMissing, message);
                }
                None
            }
        };
        let sender_badge = self.resolve_sender_badge(&ingested).await?;
        let display = DisplayContext {
            sender_name: Some(ingested.message.sender.display_name.clone()),
            sender_badge,
            body_spoiler: false,
            management_header,
            renamed_from: None,
        };
        // Capture the remote sender id so a `/rule` reply to this bridged message opens this exact
        // sender's panel (a group member's id differs from the chat's). Always a remote user here.
        let remote_sender_id = match &ingested.message.sender.identity {
            SenderIdentity::Remote(peer) => Some(peer.remote_id.clone()),
            _ => None,
        };

        Ok(ResolveOutcome::Resolved(ingested.into_resolved(
            ResolvedStage {
                remote_chat_id,
                remote_sender_id,
                target: DeliveryTarget::Telegram(target),
                reply_to,
                display,
            },
        )))
    }

    async fn resolve_target(
        &self,
        chat_key: &RemoteChatKey,
        remote_chat_id: RemoteChatId,
        timer: &crate::services::StageTimer,
    ) -> Result<(TelegramDeliveryTarget, TelegramRouteSource), RemoteToTelegramResolveError> {
        match self
            .routing
            .remote_to_telegram(&chat_key.endpoint, remote_chat_id)
            .await?
        {
            RemoteToTelegramRoute::Ready(route) => {
                // Lazy archive-topic title sync. A topic's title is set once at creation — BEFORE
                // the first profile enrichment can have run for a first-contact chat — so the
                // stored title is reconciled with the CURRENT display name here, on the chat's
                // next bridged message.
                if let Some(stored_title) = route.archive_topic_stored_title {
                    self.sync_archive_topic_title(
                        chat_key,
                        remote_chat_id,
                        &route.target,
                        stored_title,
                    )
                    .await?;
                }
                Ok((route.target, route.source))
            }
            RemoteToTelegramRoute::CreateArchiveTopic {
                archive_chat_id,
                remote_chat_id,
            } => {
                let display_name = self.store.remote_chat_display_name(remote_chat_id).await?;
                let title = archive_topic_title(chat_key, display_name.as_deref());
                let request = CreateArchiveTopicRequest {
                    archive_chat_id,
                    remote_chat_id,
                    title_hint: title.clone(),
                };
                // The sync Telegram createForumTopic RPC sits on the critical path BEFORE enrich;
                // its own bucket pinpoints first-contact archive-topic stalls.
                let archive_span = timer.span();
                let topic_id = self.archive_topics.create_archive_topic(request).await?;
                archive_span.end_bucket("resolve.archive_topic");
                self.store
                    .upsert_archive_topic(&chat_key.endpoint, topic_id, remote_chat_id, &title)
                    .await?;

                Ok((
                    TelegramDeliveryTarget {
                        chat_id: archive_chat_id,
                        topic_id: Some(topic_id),
                    },
                    TelegramRouteSource::ArchiveTopic,
                ))
            }
        }
    }

    /// Renames the live archive topic when `stored_title` — the title the topic is known to carry
    /// (`archive_topic.title`) — differs from what the chat's CURRENT display name yields
    /// (already clamped by [`archive_topic_title`]), including the unknown (NULL) title of a
    /// pre-0003 row. An unchanged name costs zero RPCs: the sync is a pure string compare against
    /// the title the route already carried out of the routing lookup. An edit failure only logs —
    /// the message still delivers into the topic and the column stays stale — and arms the
    /// [`TITLE_EDIT_BACKOFF_TTL`] backoff for this exact (topic, desired title), so a permanent
    /// failure costs at most one RPC per TTL instead of one per bridged message; the sync
    /// self-heals on the first message past the TTL (or immediately, if the name changes again).
    async fn sync_archive_topic_title(
        &self,
        chat_key: &RemoteChatKey,
        remote_chat_id: RemoteChatId,
        target: &TelegramDeliveryTarget,
        stored_title: Option<String>,
    ) -> Result<(), RemoteToTelegramResolveError> {
        let display_name = self.store.remote_chat_display_name(remote_chat_id).await?;
        let desired = archive_topic_title(chat_key, display_name.as_deref());
        if stored_title.as_deref() == Some(desired.as_str()) {
            return Ok(());
        }
        // An archive-topic route always carries a topic id; guard against a malformed target.
        let Some(topic_id) = target.topic_id else {
            return Ok(());
        };
        let backoff_key = (remote_chat_id, topic_id, desired.clone());
        if self.title_edit_suppressed(&backoff_key) {
            return Ok(());
        }
        if let Err(error) = self
            .archive_topics
            .edit_archive_topic_title(target.chat_id, topic_id, desired.clone())
            .await
        {
            self.record_title_edit_failure(backoff_key);
            // WARN, not a diagnostic: delivery is unaffected and the stale column retries past
            // the backoff — pushing a management-chat notification per failure would spam.
            log::warn!(
                "archive topic title sync failed for remote_chat {} (topic {topic_id} in chat {}): \
                 {error}; retrying after the backoff",
                remote_chat_id.0,
                target.chat_id,
            );
            return Ok(());
        }
        // The rename stuck: drop any backoff armed for this topic under an OLDER desired title —
        // without this, a key armed by a failed rename to title A would outlive a later successful
        // rename to B and wrongly suppress a future rename BACK to A within its TTL.
        {
            let mut backoff = self.title_edit_backoff.lock().unwrap();
            backoff.retain(|(chat, topic, _), _| !(*chat == remote_chat_id && *topic == topic_id));
        }
        // Only reached once Telegram provably holds `desired` (a rename to the same title comes
        // back TOPIC_NOT_MODIFIED, which the sender maps to success). The column write is
        // cosmetic bookkeeping — Telegram already holds the new title — so a store hiccup here
        // must not sink the message: fail open, leave the column stale, and let the next
        // message's TOPIC_NOT_MODIFIED pass heal it.
        if let Err(error) = self
            .store
            .update_archive_topic_title(remote_chat_id, &desired)
            .await
        {
            log::warn!(
                "archive topic title synced on Telegram but the column write failed for \
                 remote_chat {} (topic {topic_id}): {error}; the next message re-syncs it",
                remote_chat_id.0,
            );
        }
        Ok(())
    }

    /// True while `key` is inside its failed-rename backoff window. An expired entry is removed
    /// on the way out, so re-checked keys never linger in the map.
    fn title_edit_suppressed(&self, key: &TitleEditBackoffKey) -> bool {
        let mut backoff = self.title_edit_backoff.lock().unwrap();
        match backoff.get(key) {
            Some(failed_at) if failed_at.elapsed() < self.title_edit_backoff_ttl => true,
            Some(_) => {
                backoff.remove(key);
                false
            }
            None => false,
        }
    }

    /// Arms the backoff for a just-failed rename. Failures are the map's only writers, so the
    /// expired-entry prune here (plus the on-check removal above) bounds the map to
    /// currently-failing keys without a sweeper.
    fn record_title_edit_failure(&self, key: TitleEditBackoffKey) {
        let ttl = self.title_edit_backoff_ttl;
        let mut backoff = self.title_edit_backoff.lock().unwrap();
        backoff.retain(|_, failed_at| failed_at.elapsed() < ttl);
        backoff.insert(key, Instant::now());
    }

    /// Builds the management-chat header. Only messages that fall back to the management chat (no
    /// direct link or archive topic) get a source-identifying header (`👥 [group] sender:` /
    /// `👤 name:`); direct-link and archive-topic routes return `None` and render as just `sender:`.
    async fn resolve_management_header(
        &self,
        route_source: TelegramRouteSource,
        chat_key: &RemoteChatKey,
        remote_chat_id: RemoteChatId,
    ) -> Result<Option<ManagementHeader>, RemoteToTelegramResolveError> {
        if route_source != TelegramRouteSource::ManagementChat {
            return Ok(None);
        }

        let title = self.store.remote_chat_display_name(remote_chat_id).await?;
        Ok(Some(match chat_key.peer_type {
            PeerType::Group => ManagementHeader::Group {
                label: title
                    .filter(|name| !name.is_empty())
                    .unwrap_or_else(|| chat_key.remote_id.clone()),
                // The GROUP's own avatar badge: the management header is the one surface where
                // the chat itself is displayed, so it gets the same custom-emoji treatment as
                // senders. Allocation is demand-driven (profile enrichment lazily badges
                // management-routed groups), so this is a plain indexed read.
                badge: self
                    .store
                    .custom_emoji_slot_by_remote_peer(&chat_key.peer_key())
                    .await?
                    .map(|slot| SenderBadge::CustomEmoji {
                        custom_emoji_id: slot.custom_emoji_id,
                    }),
            },
            PeerType::User => ManagementHeader::Private { title },
        }))
    }

    /// Resolve the replied-to remote message to its Telegram counterpart IN THE DELIVERY TARGET
    /// CHAT. A mapping row whose `tg_chat_id` differs (the route changed since the target was
    /// bridged — e.g. `/link` re-pointed the chat) must not be used: Telegram replies carry only
    /// the msg_id, so quoting a foreign chat's id would reference an unrelated message.
    async fn resolve_reply(
        &self,
        ingested: &IngestedMessage,
        remote_chat_id: RemoteChatId,
        target_chat_id: i64,
    ) -> Result<ReplyLookup, RemoteToTelegramResolveError> {
        let Some(SourceMessageRef::Remote { msg_id, .. }) = &ingested.message.reply_to else {
            return Ok(ReplyLookup::NoMapping);
        };

        let mappings = self
            .store
            .message_mappings_by_remote_message(remote_chat_id, msg_id)
            .await?;
        if mappings.is_empty() {
            return Ok(ReplyLookup::NoMapping);
        }
        let Some(mapping) = mappings
            .into_iter()
            .find(|mapping| mapping.tg_chat_id == target_chat_id)
        else {
            return Ok(ReplyLookup::WrongChat);
        };

        Ok(ReplyLookup::Found(ResolvedReply::Telegram(
            TelegramMessageRef {
                chat: crate::domain::TelegramChatRef {
                    chat_id: mapping.tg_chat_id,
                },
                msg_id: mapping.tg_msg_id,
            },
        )))
    }

    async fn resolve_sender_badge(
        &self,
        ingested: &IngestedMessage,
    ) -> Result<Option<SenderBadge>, RemoteToTelegramResolveError> {
        let SenderIdentity::Remote(peer) = &ingested.message.sender.identity else {
            return Ok(None);
        };

        Ok(self
            .store
            .custom_emoji_slot_by_remote_peer(peer)
            .await?
            .map(|slot| SenderBadge::CustomEmoji {
                custom_emoji_id: slot.custom_emoji_id,
            }))
    }
}

/// Outcome of resolving a remote reply against `message_mapping`, split so the caller can emit a
/// precise diagnostic: "never bridged" and "bridged, but into a different chat" need different
/// operator responses.
enum ReplyLookup {
    /// No mapping rows exist for the replied-to id (or the message carries no reply).
    NoMapping,
    /// Mapping rows exist, but none in the delivery target chat — the route changed since.
    WrongChat,
    Found(ResolvedReply),
}

pub trait ArchiveTopicCreator: Send + Sync {
    fn create_archive_topic(
        &self,
        request: CreateArchiveTopicRequest,
    ) -> Pin<Box<dyn Future<Output = Result<i32, RemoteToTelegramResolveError>> + Send + '_>>;

    /// Rename an existing archive forum topic to `title` (the lazy title sync). Renaming to the
    /// title the topic already carries must be reported as success — Telegram spells that
    /// 400 TOPIC_NOT_MODIFIED, and it is the expected first sync of a row whose stored title is
    /// unknown (pre-0003 rows).
    fn edit_archive_topic_title(
        &self,
        archive_chat_id: i64,
        topic_id: i32,
        title: String,
    ) -> Pin<Box<dyn Future<Output = Result<(), RemoteToTelegramResolveError>> + Send + '_>>;
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CreateArchiveTopicRequest {
    pub archive_chat_id: i64,
    pub remote_chat_id: RemoteChatId,
    pub title_hint: String,
}

#[derive(Debug, thiserror::Error)]
pub enum RemoteToTelegramResolveError {
    #[error("remote_to_telegram received a message from the wrong direction")]
    WrongDirection,

    #[error("remote_to_telegram requires a remote source message")]
    NonRemoteSource,

    #[error("store error: {0}")]
    Store(#[from] StoreError),

    #[error("routing error: {0}")]
    Routing(#[from] RoutingError),

    #[error("failed to create Telegram archive topic: {0}")]
    ArchiveTopicCreate(String),

    #[error(
        "first-contact chat dropped by new-chat admission (unseen keys minted too fast; known chats are unaffected)"
    )]
    NewChatRateLimited,

    #[error("first-contact chat key rejected: platform id exceeds the persistence size cap")]
    OversizedChatKey,

    #[error("failed to edit Telegram archive topic title: {0}")]
    ArchiveTopicEdit(String),
}

fn remote_source(
    source: &SourceMessageRef,
) -> Result<(&RemoteChatKey, &str), RemoteToTelegramResolveError> {
    match source {
        SourceMessageRef::Remote { chat, msg_id } => Ok((chat, msg_id)),
        SourceMessageRef::Telegram { .. } => Err(RemoteToTelegramResolveError::NonRemoteSource),
    }
}

/// Telegram's hard cap on forum topic titles (128 UTF-8 characters).
pub(crate) const TELEGRAM_TOPIC_TITLE_MAX_CHARS: usize = 128;

/// Clamps a topic title to [`TELEGRAM_TOPIC_TITLE_MAX_CHARS`] — the ONE normalization shared by
/// the create path (`adapters/telegram/sender.rs`), the rename path and [`archive_topic_title`].
/// Everything written to `archive_topic.title` or compared against it must equal the title the
/// live topic actually carries; an over-long title that skipped the clamp would compare as
/// "differs" forever and re-fire the rename RPC on every message.
pub(crate) fn clamp_archive_topic_title(title: String) -> String {
    if title.chars().count() <= TELEGRAM_TOPIC_TITLE_MAX_CHARS {
        return title;
    }
    title.chars().take(TELEGRAM_TOPIC_TITLE_MAX_CHARS).collect()
}

/// The EFFECTIVE title of an archive forum topic, mirroring the legacy bridge: `👥 <群名>` for a
/// group, `👤 <名>` for a private chat. Falls back to `👥 <id>` when the display name isn't
/// resolved yet (e.g. before the first profile refresh) so the topic is still identifiable — the
/// icon already conveys the peer kind, so no `group:`/`user:` prefix is added to the id. Clamped
/// via [`clamp_archive_topic_title`], so the result is safe to store in `archive_topic.title` and
/// to compare against it (the lazy title sync).
/// Shared with the deleted-topic recovery (`delivery/topic_recovery.rs`) so a recreated topic is
/// titled identically to a first-contact one.
pub(crate) fn archive_topic_title(chat_key: &RemoteChatKey, display_name: Option<&str>) -> String {
    let icon = match chat_key.peer_type {
        PeerType::Group => "👥",
        PeerType::User => "👤",
    };
    let title = match display_name.map(str::trim).filter(|name| !name.is_empty()) {
        Some(name) => format!("{icon} {name}"),
        None => format!("{icon} {}", chat_key.remote_id),
    };
    clamp_archive_topic_title(title)
}

fn has_remote_reply(ingested: &IngestedMessage) -> bool {
    matches!(
        &ingested.message.reply_to,
        Some(SourceMessageRef::Remote { .. })
    )
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    use tokio::sync::oneshot;
    use tokio::time::timeout;

    use super::{
        ArchiveTopicCreator, CreateArchiveTopicRequest, RemoteToTelegramPipeline,
        RemoteToTelegramPipelineOutcome, RemoteToTelegramResolveError, RemoteToTelegramResolver,
    };
    use crate::delivery::{DeliveryLaneManager, TelegramDeliveryError, TelegramSender};
    use crate::domain::{
        BridgeDirection, BridgeMessage, DeliveryTarget, Endpoint, ImType, IngestedMessage,
        ManagementHeader, MediaKind, MediaPart, MediaSource, MessageFlags, MessageMappingDraft,
        MessagePart, MessageStatus, PeerType, PipelineDiagnosticKind, RemoteChatId, RemoteChatKey,
        RemotePartId, RemotePeerKey, RenderItem, ResolveOutcome, ResolvedMessage, ResolvedReply,
        Sender, SenderBadge, SourceChat, SourceMessageRef, StoreCommand, TelegramChatRef,
        TelegramDeliveryTarget, TelegramMessageRef, TelegramRenderMessage, TextPart,
    };
    use crate::pipelines::StoreCommandApplier;
    use crate::services::{RemoteSenderRule, RemoteSenderRuleSet, ResolvedMessageEnricher};
    use crate::store::{CustomEmojiSlotAssignment, SqliteStore, StoreError};

    #[derive(Clone)]
    struct FakeArchiveTopicCreator {
        topic_id: i32,
        requests: Arc<Mutex<Vec<CreateArchiveTopicRequest>>>,
        edits: Arc<Mutex<Vec<(i64, i32, String)>>>,
        edit_error: Arc<Mutex<Option<String>>>,
    }

    impl FakeArchiveTopicCreator {
        fn new(topic_id: i32) -> Self {
            Self {
                topic_id,
                requests: Arc::new(Mutex::new(Vec::new())),
                edits: Arc::new(Mutex::new(Vec::new())),
                edit_error: Arc::new(Mutex::new(None)),
            }
        }

        fn requests(&self) -> Vec<CreateArchiveTopicRequest> {
            self.requests.lock().unwrap().clone()
        }

        fn edits(&self) -> Vec<(i64, i32, String)> {
            self.edits.lock().unwrap().clone()
        }

        /// Makes every subsequent `edit_archive_topic_title` fail with `message` (the call is
        /// still recorded, so tests can count retries).
        fn fail_edits_with(&self, message: &str) {
            *self.edit_error.lock().unwrap() = Some(message.to_owned());
        }

        /// Lets subsequent `edit_archive_topic_title` calls succeed again.
        fn clear_edit_failure(&self) {
            *self.edit_error.lock().unwrap() = None;
        }
    }

    impl ArchiveTopicCreator for FakeArchiveTopicCreator {
        fn create_archive_topic(
            &self,
            request: CreateArchiveTopicRequest,
        ) -> std::pin::Pin<
            Box<
                dyn std::future::Future<Output = Result<i32, RemoteToTelegramResolveError>>
                    + Send
                    + '_,
            >,
        > {
            let topic_id = self.topic_id;
            self.requests.lock().unwrap().push(request);
            Box::pin(async move { Ok(topic_id) })
        }

        fn edit_archive_topic_title(
            &self,
            archive_chat_id: i64,
            topic_id: i32,
            title: String,
        ) -> std::pin::Pin<
            Box<
                dyn std::future::Future<Output = Result<(), RemoteToTelegramResolveError>>
                    + Send
                    + '_,
            >,
        > {
            self.edits
                .lock()
                .unwrap()
                .push((archive_chat_id, topic_id, title));
            let result = match self.edit_error.lock().unwrap().clone() {
                Some(message) => Err(RemoteToTelegramResolveError::ArchiveTopicEdit(message)),
                None => Ok(()),
            };
            Box::pin(async move { result })
        }
    }

    #[derive(Clone)]
    struct FakeTelegramSender {
        sent: Arc<Mutex<Vec<SentTelegramItem>>>,
        next_msg_id: Arc<Mutex<i32>>,
    }

    #[derive(Debug, Clone, PartialEq, Eq)]
    struct SentTelegramItem {
        target: TelegramDeliveryTarget,
        item_id: String,
        content: String,
        reply_msg_id: Option<i32>,
    }

    impl FakeTelegramSender {
        fn new(first_msg_id: i32) -> Self {
            Self {
                sent: Arc::new(Mutex::new(Vec::new())),
                next_msg_id: Arc::new(Mutex::new(first_msg_id)),
            }
        }

        fn sent(&self) -> Vec<SentTelegramItem> {
            self.sent.lock().unwrap().clone()
        }
    }

    impl TelegramSender for FakeTelegramSender {
        fn send<'a>(
            &'a self,
            target: &'a TelegramDeliveryTarget,
            item: &'a RenderItem<TelegramRenderMessage>,
        ) -> std::pin::Pin<
            Box<
                dyn std::future::Future<Output = Result<TelegramMessageRef, TelegramDeliveryError>>
                    + Send
                    + 'a,
            >,
        > {
            let this = self.clone();
            let target = target.clone();
            let item_id = item.item_id.as_str().to_owned();
            let content = item.target.content.clone();
            let reply_msg_id = item.target.reply_to.as_ref().map(|reply| reply.msg_id);

            Box::pin(async move {
                this.sent.lock().unwrap().push(SentTelegramItem {
                    target: target.clone(),
                    item_id,
                    content,
                    reply_msg_id,
                });
                let msg_id = {
                    let mut next_msg_id = this.next_msg_id.lock().unwrap();
                    let msg_id = *next_msg_id;
                    *next_msg_id += 1;
                    msg_id
                };

                Ok(TelegramMessageRef {
                    chat: TelegramChatRef {
                        chat_id: target.chat_id,
                    },
                    msg_id,
                })
            })
        }
    }

    #[derive(Clone)]
    struct FailingStoreCommandApplier;

    impl StoreCommandApplier for FailingStoreCommandApplier {
        fn apply_store_command<'a>(
            &'a self,
            _command: &'a StoreCommand,
        ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), StoreError>> + Send + 'a>>
        {
            Box::pin(async { Err(StoreError::MissingAfterWrite) })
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
        ) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + 'a>> {
            self.executed.lock().unwrap().push(effects.clone());
            Box::pin(async {})
        }
    }

    #[derive(Clone)]
    struct FallbackMediaEnricher;

    impl ResolvedMessageEnricher for FallbackMediaEnricher {
        fn enrich_resolved_message<'a>(
            &'a self,
            mut resolved: ResolvedMessage,
        ) -> std::pin::Pin<Box<dyn std::future::Future<Output = ResolvedMessage> + Send + 'a>>
        {
            Box::pin(async move {
                resolved
                    .context
                    .record_diagnostic(PipelineDiagnosticKind::MediaFailed, "media failed");
                resolved.message.parts =
                    vec![MessagePart::Unsupported(crate::domain::UnsupportedPart {
                        label: "image".to_owned(),
                        fallback: vec![TextPart::plain("[图片下载失败]")],
                    })];
                resolved
            })
        }
    }

    #[derive(Clone)]
    struct PanickingEnricher;

    impl ResolvedMessageEnricher for PanickingEnricher {
        fn enrich_resolved_message<'a>(
            &'a self,
            _resolved: ResolvedMessage,
        ) -> std::pin::Pin<Box<dyn std::future::Future<Output = ResolvedMessage> + Send + 'a>>
        {
            Box::pin(async { panic!("filtered messages must not reach enrichment") })
        }
    }

    #[derive(Clone)]
    struct BlockingTelegramSender {
        sent: Arc<Mutex<Vec<SentTelegramItem>>>,
        next_msg_id: Arc<Mutex<i32>>,
        calls: Arc<AtomicUsize>,
        first_started: Arc<Mutex<Option<oneshot::Sender<()>>>>,
        second_started: Arc<Mutex<Option<oneshot::Sender<()>>>>,
        release_first: Arc<Mutex<Option<oneshot::Receiver<()>>>>,
    }

    impl BlockingTelegramSender {
        fn new(
            first_started: oneshot::Sender<()>,
            second_started: oneshot::Sender<()>,
            release_first: oneshot::Receiver<()>,
        ) -> Self {
            Self {
                sent: Arc::new(Mutex::new(Vec::new())),
                next_msg_id: Arc::new(Mutex::new(900)),
                calls: Arc::new(AtomicUsize::new(0)),
                first_started: Arc::new(Mutex::new(Some(first_started))),
                second_started: Arc::new(Mutex::new(Some(second_started))),
                release_first: Arc::new(Mutex::new(Some(release_first))),
            }
        }

        fn sent(&self) -> Vec<SentTelegramItem> {
            self.sent.lock().unwrap().clone()
        }
    }

    impl TelegramSender for BlockingTelegramSender {
        fn send<'a>(
            &'a self,
            target: &'a TelegramDeliveryTarget,
            item: &'a RenderItem<TelegramRenderMessage>,
        ) -> std::pin::Pin<
            Box<
                dyn std::future::Future<Output = Result<TelegramMessageRef, TelegramDeliveryError>>
                    + Send
                    + 'a,
            >,
        > {
            let this = self.clone();
            let target = target.clone();
            let item_id = item.item_id.as_str().to_owned();
            let content = item.target.content.clone();
            let reply_msg_id = item.target.reply_to.as_ref().map(|reply| reply.msg_id);

            Box::pin(async move {
                let call_index = this.calls.fetch_add(1, Ordering::SeqCst) + 1;
                if call_index == 1 {
                    if let Some(started) = this.first_started.lock().unwrap().take() {
                        let _ = started.send(());
                    }
                    let release_first = this
                        .release_first
                        .lock()
                        .unwrap()
                        .take()
                        .expect("first send release channel");
                    let _ = release_first.await;
                } else if call_index == 2
                    && let Some(started) = this.second_started.lock().unwrap().take()
                {
                    let _ = started.send(());
                }

                this.sent.lock().unwrap().push(SentTelegramItem {
                    target: target.clone(),
                    item_id,
                    content,
                    reply_msg_id,
                });
                let msg_id = {
                    let mut next_msg_id = this.next_msg_id.lock().unwrap();
                    let msg_id = *next_msg_id;
                    *next_msg_id += 1;
                    msg_id
                };

                Ok(TelegramMessageRef {
                    chat: TelegramChatRef {
                        chat_id: target.chat_id,
                    },
                    msg_id,
                })
            })
        }
    }

    async fn migrated_store() -> SqliteStore {
        let store = SqliteStore::in_memory().await.unwrap();
        store.migrate().await.unwrap();
        store
    }

    fn chat_key() -> RemoteChatKey {
        RemoteChatKey::new(Endpoint::new(ImType::Qq, "10001"), PeerType::Group, "42")
    }

    fn remote_message(msg_id: &str) -> BridgeMessage {
        let chat = chat_key();
        BridgeMessage {
            source: SourceMessageRef::Remote {
                chat: chat.clone(),
                msg_id: msg_id.to_owned(),
            },
            chat: SourceChat::Remote(chat),
            sender: Sender::remote(
                RemotePeerKey::new(ImType::Qq, PeerType::User, "u1"),
                "Alice",
            ),
            timestamp: 1,
            reply_to: None,
            thread: None,
            parts: Vec::new(),
            flags: MessageFlags::default(),
        }
    }

    fn remote_text_message(msg_id: &str, text: &str) -> BridgeMessage {
        let mut message = remote_message(msg_id);
        message.parts.push(MessagePart::text(text));
        message
    }

    fn remote_image_message(msg_id: &str, file_id: &str) -> BridgeMessage {
        let mut message = remote_message(msg_id);
        message.parts.push(MessagePart::Media(MediaPart {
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
        }));
        message
    }

    fn resolver(
        store: SqliteStore,
        creator: FakeArchiveTopicCreator,
    ) -> RemoteToTelegramResolver<FakeArchiveTopicCreator> {
        let management_target = TelegramDeliveryTarget {
            chat_id: -999,
            topic_id: None,
        };
        RemoteToTelegramResolver::new(store, management_target, creator)
    }

    fn remote_message_in_chat(msg_id: &str, remote_id: &str) -> BridgeMessage {
        let chat = RemoteChatKey::new(
            Endpoint::new(ImType::Qq, "10001"),
            PeerType::Group,
            remote_id,
        );
        let mut message = remote_message(msg_id);
        message.source = SourceMessageRef::Remote {
            chat: chat.clone(),
            msg_id: msg_id.to_owned(),
        };
        message.chat = SourceChat::Remote(chat);
        message
    }

    /// First-contact admission only gates chats the store has never seen: an unadmitted new key
    /// mints nothing (no remote_chat row, no lane), while known chats flow with the bucket empty.
    #[tokio::test]
    async fn first_contact_admission_gates_unknown_chats_only() {
        let store = migrated_store().await;
        let mut resolver = resolver(store.clone(), FakeArchiveTopicCreator::new(88));
        resolver.set_new_chat_admission(Arc::new(super::super::NewChatAdmission::with_limits(
            1.0, 0.0,
        )));

        // The single token mints the first unknown chat.
        let (_, first_id) = resolver
            .source_lane_key(&IngestedMessage::new(
                BridgeDirection::RemoteToTelegram,
                remote_message_in_chat("m1", "42"),
            ))
            .await
            .unwrap();

        // A second, different unknown chat is denied — and durably NOT minted.
        let denied = resolver
            .source_lane_key(&IngestedMessage::new(
                BridgeDirection::RemoteToTelegram,
                remote_message_in_chat("m2", "43"),
            ))
            .await;
        assert!(matches!(
            denied,
            Err(RemoteToTelegramResolveError::NewChatRateLimited)
        ));
        let unknown_key =
            RemoteChatKey::new(Endpoint::new(ImType::Qq, "10001"), PeerType::Group, "43");
        assert!(
            store
                .remote_chat_id_if_exists(&unknown_key)
                .await
                .unwrap()
                .is_none(),
            "a denied first contact must not mint the chat"
        );

        // The now-known chat keeps flowing even with the bucket empty.
        let (_, again) = resolver
            .source_lane_key(&IngestedMessage::new(
                BridgeDirection::RemoteToTelegram,
                remote_message_in_chat("m3", "42"),
            ))
            .await
            .unwrap();
        assert_eq!(first_id, again);
    }

    /// A chat persisted before the size cap existed (its key exceeds it) must keep resolving:
    /// reads never re-validate, so a known oversized-key chat resolves via the existence probe.
    #[tokio::test]
    async fn legacy_oversized_key_chat_still_resolves() {
        let store = migrated_store().await;
        let oversized_id = "9".repeat(300); // over the persistence component cap
        // Seed the pre-upgrade row via raw SQL — the current `upsert_remote_chat` write chokepoint
        // would (correctly) reject this key, so we simulate an older binary having written it.
        let now = 1_700_000_000i64;
        let peer_id: i64 = sqlx::query_scalar(
            "INSERT INTO remote_peer (im_type, peer_type, remote_id, created_at, updated_at) \
             VALUES ('qq', 'group', ?, ?, ?) RETURNING id",
        )
        .bind(&oversized_id)
        .bind(now)
        .bind(now)
        .fetch_one(store.pool())
        .await
        .unwrap();
        let existing: i64 = sqlx::query_scalar(
            "INSERT INTO remote_chat (endpoint, remote_peer_id, created_at, updated_at) \
             VALUES ('qq:10001', ?, ?, ?) RETURNING id",
        )
        .bind(peer_id)
        .bind(now)
        .bind(now)
        .fetch_one(store.pool())
        .await
        .unwrap();

        // Admission has ZERO tokens, so a NEW oversized key would be rejected outright — proving
        // the known chat resolves via the existence probe, not the mint path.
        let mut resolver = resolver(store.clone(), FakeArchiveTopicCreator::new(88));
        resolver.set_new_chat_admission(Arc::new(super::super::NewChatAdmission::with_limits(
            0.0, 0.0,
        )));

        let (_, resolved) = resolver
            .source_lane_key(&IngestedMessage::new(
                BridgeDirection::RemoteToTelegram,
                remote_message_in_chat("m1", &oversized_id),
            ))
            .await
            .unwrap();
        assert_eq!(
            RemoteChatId(existing),
            resolved,
            "a legacy oversized-key chat must still resolve"
        );
    }

    #[tokio::test]
    async fn resolves_direct_link_target() {
        let store = migrated_store().await;
        let remote_chat_id = store
            .upsert_remote_chat(&chat_key(), Some("group name"))
            .await
            .unwrap();
        store
            .upsert_direct_link(2, -100, remote_chat_id)
            .await
            .unwrap();
        let resolver = resolver(store, FakeArchiveTopicCreator::new(88));

        let outcome = resolver
            .resolve(IngestedMessage::new(
                BridgeDirection::RemoteToTelegram,
                remote_message("m1"),
            ))
            .await
            .unwrap();

        let ResolveOutcome::Resolved(resolved) = outcome else {
            unreachable!();
        };
        assert_eq!(resolved.context.stage.remote_chat_id, remote_chat_id);
        // The sender's remote id is captured for `/rule` reply-routing (the member, not the group).
        assert_eq!(
            resolved.context.stage.remote_sender_id.as_deref(),
            Some("u1")
        );
        assert_eq!(
            resolved.context.stage.target,
            DeliveryTarget::Telegram(TelegramDeliveryTarget {
                chat_id: -100,
                topic_id: None,
            })
        );
        assert_eq!(
            resolved.context.stage.display.sender_name.as_deref(),
            Some("Alice")
        );
        assert!(resolved.context.stage.display.sender_badge.is_none());
        // A direct-link route shows just `sender:` — no management-chat source header.
        assert!(resolved.context.stage.display.management_header.is_none());
    }

    #[tokio::test]
    async fn management_fallback_builds_group_header_with_group_name() {
        let store = migrated_store().await;
        let remote_chat_id = store
            .upsert_remote_chat(&chat_key(), Some("我的群"))
            .await
            .unwrap();
        // No direct link and no endpoint archive → falls back to the management chat.
        let resolver = resolver(store, FakeArchiveTopicCreator::new(88));

        let outcome = resolver
            .resolve(IngestedMessage::new(
                BridgeDirection::RemoteToTelegram,
                remote_message("m1"),
            ))
            .await
            .unwrap();

        let ResolveOutcome::Resolved(resolved) = outcome else {
            unreachable!();
        };
        assert_eq!(
            resolved.context.stage.target,
            DeliveryTarget::Telegram(TelegramDeliveryTarget {
                chat_id: -999,
                topic_id: None,
            })
        );
        assert_eq!(
            resolved.context.stage.display.management_header,
            Some(ManagementHeader::Group {
                label: "我的群".to_owned(),
                badge: None,
            })
        );
        let _ = remote_chat_id;
    }

    #[tokio::test]
    async fn management_fallback_group_header_falls_back_to_group_id() {
        let store = migrated_store().await;
        // No display name (e.g. before the first profile refresh) → bracket falls back to group id.
        store.upsert_remote_chat(&chat_key(), None).await.unwrap();
        let resolver = resolver(store, FakeArchiveTopicCreator::new(88));

        let outcome = resolver
            .resolve(IngestedMessage::new(
                BridgeDirection::RemoteToTelegram,
                remote_message("m1"),
            ))
            .await
            .unwrap();

        let ResolveOutcome::Resolved(resolved) = outcome else {
            unreachable!();
        };
        assert_eq!(
            resolved.context.stage.display.management_header,
            Some(ManagementHeader::Group {
                label: "42".to_owned(),
                badge: None,
            })
        );
    }

    #[tokio::test]
    async fn management_fallback_group_header_carries_the_group_badge() {
        // The management header is the one surface showing the chat itself: when the GROUP peer
        // has a custom-emoji slot, the header carries it so the renderer can badge the label.
        let store = migrated_store().await;
        store
            .upsert_remote_chat(&chat_key(), Some("我的群"))
            .await
            .unwrap();
        let group_peer_id = store
            .upsert_remote_peer(&chat_key().peer_key(), Some("我的群"), None, None)
            .await
            .unwrap();
        let emoji_set = store
            .upsert_custom_emoji_set(0, "teleporter_ce_0_by_bot")
            .await
            .unwrap();
        store
            .upsert_custom_emoji_slot(&CustomEmojiSlotAssignment {
                slot_number: 3,
                remote_peer_id: group_peer_id,
                set_id: emoji_set.id,
                set_slot_index: 3,
                avatar_hash: "group-hash".to_owned(),
                custom_emoji_id: "group-emoji".to_owned(),
            })
            .await
            .unwrap();
        let resolver = resolver(store, FakeArchiveTopicCreator::new(88));

        let outcome = resolver
            .resolve(IngestedMessage::new(
                BridgeDirection::RemoteToTelegram,
                remote_message("m1"),
            ))
            .await
            .unwrap();

        let ResolveOutcome::Resolved(resolved) = outcome else {
            unreachable!();
        };
        assert_eq!(
            resolved.context.stage.display.management_header,
            Some(ManagementHeader::Group {
                label: "我的群".to_owned(),
                badge: Some(SenderBadge::CustomEmoji {
                    custom_emoji_id: "group-emoji".to_owned(),
                }),
            })
        );
    }

    #[tokio::test]
    async fn resolves_existing_custom_emoji_slot_as_sender_badge() {
        let store = migrated_store().await;
        let remote_chat_id = store
            .upsert_remote_chat(&chat_key(), Some("group name"))
            .await
            .unwrap();
        store
            .upsert_direct_link(2, -100, remote_chat_id)
            .await
            .unwrap();
        let peer_key = RemotePeerKey::new(ImType::Qq, PeerType::User, "u1");
        let remote_peer_id = store
            .upsert_remote_peer(&peer_key, Some("Alice"), None, None)
            .await
            .unwrap();
        let emoji_set = store
            .upsert_custom_emoji_set(0, "teleporter_ce_0_by_bot")
            .await
            .unwrap();
        store
            .upsert_custom_emoji_slot(&CustomEmojiSlotAssignment {
                slot_number: 7,
                remote_peer_id,
                set_id: emoji_set.id,
                set_slot_index: 7,
                avatar_hash: "avatar-hash-1".to_owned(),
                custom_emoji_id: "emoji-1".to_owned(),
            })
            .await
            .unwrap();
        let resolver = resolver(store, FakeArchiveTopicCreator::new(88));

        let outcome = resolver
            .resolve(IngestedMessage::new(
                BridgeDirection::RemoteToTelegram,
                remote_message("m1"),
            ))
            .await
            .unwrap();

        let ResolveOutcome::Resolved(resolved) = outcome else {
            unreachable!();
        };
        assert_eq!(
            resolved.context.stage.display.sender_badge,
            Some(SenderBadge::CustomEmoji {
                custom_emoji_id: "emoji-1".to_owned(),
            })
        );
    }

    #[tokio::test]
    async fn skips_duplicate_remote_message() {
        let store = migrated_store().await;
        let remote_chat_id = store
            .upsert_remote_chat(&chat_key(), Some("group name"))
            .await
            .unwrap();
        store
            .save_message_mapping(&MessageMappingDraft {
                remote_chat_id,
                remote_sender_id: None,
                remote_msg_id: "m1".to_owned(),
                remote_part_id: RemotePartId::primary(),
                tg_chat_id: -100,
                tg_msg_id: 900,
                content: "preview".to_owned(),
                status: MessageStatus::Sent,
            })
            .await
            .unwrap();
        let resolver = resolver(store, FakeArchiveTopicCreator::new(88));

        let outcome = resolver
            .resolve(IngestedMessage::new(
                BridgeDirection::RemoteToTelegram,
                remote_message("m1"),
            ))
            .await
            .unwrap();

        let ResolveOutcome::Skipped(skipped) = outcome else {
            unreachable!();
        };
        assert_eq!(skipped.reason, crate::domain::SkipReason::Duplicate);
    }

    #[tokio::test]
    async fn pending_self_send_guard_suppresses_only_the_recorded_self_echo() {
        let store = migrated_store().await;
        let remote_chat_id = store
            .upsert_remote_chat(&chat_key(), Some("group name"))
            .await
            .unwrap();
        // A direct link so a NON-suppressed message resolves instead of erroring on a missing route.
        store
            .upsert_direct_link(2, -100, remote_chat_id)
            .await
            .unwrap();

        let guard = std::sync::Arc::new(crate::services::PendingSelfSend::new());
        let mut resolver = resolver(store, FakeArchiveTopicCreator::new(88));
        resolver.set_pending_self_send(guard.clone());

        // A self-originated echo: its sender is our own login account (`chat_key` endpoint id 10001).
        let self_echo = |msg_id: &str, text: &str| {
            let mut message = remote_message(msg_id);
            message.sender = Sender::remote(
                RemotePeerKey::new(ImType::Qq, PeerType::User, "10001"),
                "Me",
            );
            message.parts = vec![MessagePart::text(text)];
            message
        };

        // Record the relay by its remote msg id; the matching self-echo is suppressed even with NO
        // mapping row committed — this is the race the mapping-based dedup cannot win.
        guard.record(remote_chat_id, "m1");
        let outcome = resolver
            .resolve(IngestedMessage::new(
                BridgeDirection::RemoteToTelegram,
                self_echo("m1", "hello"),
            ))
            .await
            .unwrap();
        let ResolveOutcome::Skipped(skipped) = outcome else {
            unreachable!("the recorded self-echo must be deduped by the guard");
        };
        assert_eq!(skipped.reason, crate::domain::SkipReason::Duplicate);

        // Consume-on-hit: a second self-echo with an UNRECORDED id is NOT guard-suppressed (and has no
        // mapping), so it falls through and resolves normally — proving the guard never over-suppresses.
        let outcome = resolver
            .resolve(IngestedMessage::new(
                BridgeDirection::RemoteToTelegram,
                self_echo("m2", "hello"),
            ))
            .await
            .unwrap();
        assert!(
            matches!(outcome, ResolveOutcome::Resolved(_)),
            "an un-recorded self-message is mirrored, not dropped"
        );
    }

    #[tokio::test]
    async fn pending_self_send_guard_suppresses_caption_less_media_self_echo_by_msg_id() {
        // Regression for the live 13:27 dup: a caption-less image relayed tg->wechat is echoed back
        // (`message_sent`). It has NO text to fingerprint, so the content-fingerprint gate is inert;
        // only the remote-msg-id key, recorded the instant the relay's send resolved, can suppress it.
        let store = migrated_store().await;
        let remote_chat_id = store
            .upsert_remote_chat(&chat_key(), Some("group name"))
            .await
            .unwrap();
        // A direct link so a NON-suppressed message resolves instead of erroring on a missing route.
        store
            .upsert_direct_link(2, -100, remote_chat_id)
            .await
            .unwrap();

        let guard = std::sync::Arc::new(crate::services::PendingSelfSend::new());
        let mut resolver = resolver(store, FakeArchiveTopicCreator::new(88));
        resolver.set_pending_self_send(guard.clone());

        // A self-originated pure-image echo (no caption): sender is our own login account.
        let self_media_echo = |msg_id: &str| {
            let mut message = remote_image_message(msg_id, "file-1");
            message.sender = Sender::remote(
                RemotePeerKey::new(ImType::Qq, PeerType::User, "10001"),
                "Me",
            );
            message
        };

        // The relay recorded the remote msg id (content-agnostic — there is no text to key on). Its
        // echo, carrying the SAME id, is suppressed even with NO mapping row committed.
        guard.record(remote_chat_id, "img-1");
        let outcome = resolver
            .resolve(IngestedMessage::new(
                BridgeDirection::RemoteToTelegram,
                self_media_echo("img-1"),
            ))
            .await
            .unwrap();
        let ResolveOutcome::Skipped(skipped) = outcome else {
            unreachable!("the caption-less media self-echo must be deduped by its remote msg id");
        };
        assert_eq!(skipped.reason, crate::domain::SkipReason::Duplicate);

        // A different id (a genuine self-message, or the same image re-sent) is NOT suppressed.
        let outcome = resolver
            .resolve(IngestedMessage::new(
                BridgeDirection::RemoteToTelegram,
                self_media_echo("img-2"),
            ))
            .await
            .unwrap();
        assert!(
            matches!(outcome, ResolveOutcome::Resolved(_)),
            "an un-recorded media self-message is mirrored, not dropped"
        );
    }

    #[tokio::test]
    async fn non_self_message_is_never_guard_suppressed_even_if_its_id_was_recorded() {
        // Locks in the `self_originated &&` short-circuit: a message from ANOTHER user must never touch
        // the guard, even if its remote msg id happens to equal one a relay recorded. Without the
        // short-circuit this would wrongly drop a genuine inbound message.
        let store = migrated_store().await;
        let remote_chat_id = store
            .upsert_remote_chat(&chat_key(), Some("group name"))
            .await
            .unwrap();
        store
            .upsert_direct_link(2, -100, remote_chat_id)
            .await
            .unwrap();

        let guard = std::sync::Arc::new(crate::services::PendingSelfSend::new());
        let mut resolver = resolver(store, FakeArchiveTopicCreator::new(88));
        resolver.set_pending_self_send(guard.clone());

        // A relay recorded id "m1". `remote_message` is from user "u1" (≠ login id "10001"), so it is
        // NOT self-originated and must resolve normally — without consuming the guard entry.
        guard.record(remote_chat_id, "m1");
        let outcome = resolver
            .resolve(IngestedMessage::new(
                BridgeDirection::RemoteToTelegram,
                remote_message("m1"),
            ))
            .await
            .unwrap();
        assert!(
            matches!(outcome, ResolveOutcome::Resolved(_)),
            "a non-self message is mirrored, never guard-suppressed"
        );
        // The entry is untouched, still available to suppress the real self-echo.
        assert!(
            guard.try_consume(remote_chat_id, "m1"),
            "the non-self message must not have consumed the guard entry"
        );
    }

    #[tokio::test]
    async fn archive_topic_title_uses_resolved_group_name() {
        let store = migrated_store().await;
        store
            .upsert_remote_chat(&chat_key(), Some("我的群"))
            .await
            .unwrap();
        store
            .upsert_endpoint_archive(&chat_key().endpoint, -1000)
            .await
            .unwrap();
        let creator = FakeArchiveTopicCreator::new(88);
        let resolver = resolver(store.clone(), creator.clone());

        resolver
            .resolve(IngestedMessage::new(
                BridgeDirection::RemoteToTelegram,
                remote_message("m1"),
            ))
            .await
            .unwrap();

        assert_eq!(creator.requests().len(), 1);
        assert_eq!(creator.requests()[0].title_hint, "👥 我的群");
    }

    #[tokio::test]
    async fn creates_archive_topic_when_endpoint_archive_exists_without_topic() {
        let store = migrated_store().await;
        store
            .upsert_endpoint_archive(&chat_key().endpoint, -1000)
            .await
            .unwrap();
        let creator = FakeArchiveTopicCreator::new(88);
        let resolver = resolver(store.clone(), creator.clone());

        let outcome = resolver
            .resolve(IngestedMessage::new(
                BridgeDirection::RemoteToTelegram,
                remote_message("m1"),
            ))
            .await
            .unwrap();

        let ResolveOutcome::Resolved(resolved) = outcome else {
            unreachable!();
        };
        assert_eq!(
            resolved.context.stage.target,
            DeliveryTarget::Telegram(TelegramDeliveryTarget {
                chat_id: -1000,
                topic_id: Some(88),
            })
        );
        assert_eq!(creator.requests().len(), 1);
        // No resolved name yet → fallback keeps the topic identifiable (icon + peer_type:id).
        assert_eq!(creator.requests()[0].title_hint, "👥 42");

        let saved_topic = store
            .archive_topic_by_remote_chat(resolved.context.stage.remote_chat_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(saved_topic.tg_topic_id, 88);
        // The created topic's title is recorded, so the lazy sync can later compare against it.
        assert_eq!(saved_topic.title.as_deref(), Some("👥 42"));
    }

    #[tokio::test]
    async fn renames_archive_topic_when_the_display_name_evolved() {
        let store = migrated_store().await;
        // First contact: the topic was created before any profile enrichment, so it carries the
        // bare-id title.
        let remote_chat_id = store.upsert_remote_chat(&chat_key(), None).await.unwrap();
        store
            .upsert_endpoint_archive(&chat_key().endpoint, -1000)
            .await
            .unwrap();
        store
            .upsert_archive_topic(&chat_key().endpoint, 88, remote_chat_id, "👥 42")
            .await
            .unwrap();
        // Enrichment has since learned the real name.
        store
            .upsert_remote_chat(&chat_key(), Some("海南省人民医院"))
            .await
            .unwrap();
        let creator = FakeArchiveTopicCreator::new(88);
        let resolver = resolver(store.clone(), creator.clone());

        let outcome = resolver
            .resolve(IngestedMessage::new(
                BridgeDirection::RemoteToTelegram,
                remote_message("m1"),
            ))
            .await
            .unwrap();

        // The message still resolves into the existing topic...
        let ResolveOutcome::Resolved(resolved) = outcome else {
            unreachable!();
        };
        assert_eq!(
            resolved.context.stage.target,
            DeliveryTarget::Telegram(TelegramDeliveryTarget {
                chat_id: -1000,
                topic_id: Some(88),
            })
        );
        // ...and exactly one rename brought the topic in line with the learned name.
        assert_eq!(
            creator.edits(),
            vec![(-1000, 88, "👥 海南省人民医院".to_owned())]
        );
        let row = store
            .archive_topic_by_remote_chat(remote_chat_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(row.title.as_deref(), Some("👥 海南省人民医院"));
    }

    #[tokio::test]
    async fn skips_the_rename_rpc_when_the_stored_title_matches() {
        let store = migrated_store().await;
        let remote_chat_id = store
            .upsert_remote_chat(&chat_key(), Some("group name"))
            .await
            .unwrap();
        store
            .upsert_endpoint_archive(&chat_key().endpoint, -1000)
            .await
            .unwrap();
        store
            .upsert_archive_topic(&chat_key().endpoint, 88, remote_chat_id, "👥 group name")
            .await
            .unwrap();
        let creator = FakeArchiveTopicCreator::new(88);
        let resolver = resolver(store.clone(), creator.clone());

        let outcome = resolver
            .resolve(IngestedMessage::new(
                BridgeDirection::RemoteToTelegram,
                remote_message("m1"),
            ))
            .await
            .unwrap();

        assert!(matches!(outcome, ResolveOutcome::Resolved(_)));
        // An unchanged name costs zero RPCs: the sync is a pure string compare.
        assert!(creator.edits().is_empty());
    }

    #[tokio::test]
    async fn backfills_a_legacy_null_title_via_the_rename_path() {
        let store = migrated_store().await;
        let remote_chat_id = store
            .upsert_remote_chat(&chat_key(), Some("group name"))
            .await
            .unwrap();
        store
            .upsert_endpoint_archive(&chat_key().endpoint, -1000)
            .await
            .unwrap();
        store
            .upsert_archive_topic(&chat_key().endpoint, 88, remote_chat_id, "👥 group name")
            .await
            .unwrap();
        // A pre-0003 row: the live title was never recorded.
        sqlx::query("UPDATE archive_topic SET title = NULL")
            .execute(store.pool())
            .await
            .unwrap();
        let creator = FakeArchiveTopicCreator::new(88);
        let resolver = resolver(store.clone(), creator.clone());

        resolver
            .resolve(IngestedMessage::new(
                BridgeDirection::RemoteToTelegram,
                remote_message("m1"),
            ))
            .await
            .unwrap();

        // An unknown stored title counts as differing: one edit (the sender maps the expected
        // TOPIC_NOT_MODIFIED to success) and the column is backfilled.
        assert_eq!(
            creator.edits(),
            vec![(-1000, 88, "👥 group name".to_owned())]
        );
        let row = store
            .archive_topic_by_remote_chat(remote_chat_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(row.title.as_deref(), Some("👥 group name"));
    }

    #[tokio::test]
    async fn failed_title_edit_backs_off_within_ttl_then_retries_and_recovers() {
        // NOTE on time: the clock is paused ONLY around the `advance` below. Running the whole
        // test under `start_paused` starves sqlx's pool-acquire timeout (queries complete on a
        // blocking thread the auto-advancing timer cannot see) into a spurious `PoolTimedOut`.
        let store = migrated_store().await;
        let remote_chat_id = store.upsert_remote_chat(&chat_key(), None).await.unwrap();
        store
            .upsert_endpoint_archive(&chat_key().endpoint, -1000)
            .await
            .unwrap();
        store
            .upsert_archive_topic(&chat_key().endpoint, 88, remote_chat_id, "👥 42")
            .await
            .unwrap();
        store
            .upsert_remote_chat(&chat_key(), Some("新名字"))
            .await
            .unwrap();
        let creator = FakeArchiveTopicCreator::new(88);
        creator.fail_edits_with("rpc error 400: CHAT_ADMIN_REQUIRED");
        let mut resolver = resolver(store.clone(), creator.clone());
        resolver.title_edit_backoff_ttl = Duration::from_secs(60);

        let outcome = resolver
            .resolve(IngestedMessage::new(
                BridgeDirection::RemoteToTelegram,
                remote_message("m1"),
            ))
            .await
            .unwrap();

        // The failed rename never blocks delivery: the message still resolves into the topic.
        let ResolveOutcome::Resolved(resolved) = outcome else {
            unreachable!("a failed title sync must not fail the message");
        };
        assert_eq!(
            resolved.context.stage.target,
            DeliveryTarget::Telegram(TelegramDeliveryTarget {
                chat_id: -1000,
                topic_id: Some(88),
            })
        );
        assert_eq!(creator.edits().len(), 1);
        // The column stays stale — the rename is NOT recorded as done.
        let row = store
            .archive_topic_by_remote_chat(remote_chat_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(row.title.as_deref(), Some("👥 42"));

        // Within the TTL the known-failing (topic, title) pair burns no further RPC — a permanent
        // failure (e.g. manage_topics revoked) must not cost one edit per bridged message. The
        // pure compare still runs; delivery is untouched.
        resolver
            .resolve(IngestedMessage::new(
                BridgeDirection::RemoteToTelegram,
                remote_message("m2"),
            ))
            .await
            .unwrap();
        assert_eq!(
            creator.edits().len(),
            1,
            "no edit inside the backoff window"
        );

        // Once the TTL lapses the sync retries; on success the column records the live title and
        // later messages go quiet again. (Jump tokio's clock past the TTL, then resume real time
        // so the store calls below run un-starved.)
        tokio::time::pause();
        tokio::time::advance(Duration::from_secs(61)).await;
        tokio::time::resume();
        creator.clear_edit_failure();
        resolver
            .resolve(IngestedMessage::new(
                BridgeDirection::RemoteToTelegram,
                remote_message("m3"),
            ))
            .await
            .unwrap();
        assert_eq!(creator.edits().len(), 2, "the TTL lapse re-arms the edit");
        let row = store
            .archive_topic_by_remote_chat(remote_chat_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(row.title.as_deref(), Some("👥 新名字"));

        resolver
            .resolve(IngestedMessage::new(
                BridgeDirection::RemoteToTelegram,
                remote_message("m4"),
            ))
            .await
            .unwrap();
        assert_eq!(creator.edits().len(), 2, "a synced title costs zero RPCs");
    }

    #[tokio::test]
    async fn a_new_desired_title_bypasses_the_edit_backoff() {
        let store = migrated_store().await;
        let remote_chat_id = store.upsert_remote_chat(&chat_key(), None).await.unwrap();
        store
            .upsert_endpoint_archive(&chat_key().endpoint, -1000)
            .await
            .unwrap();
        store
            .upsert_archive_topic(&chat_key().endpoint, 88, remote_chat_id, "👥 42")
            .await
            .unwrap();
        store
            .upsert_remote_chat(&chat_key(), Some("名字A"))
            .await
            .unwrap();
        let creator = FakeArchiveTopicCreator::new(88);
        creator.fail_edits_with("rpc error 400: CHAT_ADMIN_REQUIRED");
        let resolver = resolver(store.clone(), creator.clone());

        resolver
            .resolve(IngestedMessage::new(
                BridgeDirection::RemoteToTelegram,
                remote_message("m1"),
            ))
            .await
            .unwrap();
        assert_eq!(creator.edits().len(), 1);

        // The backoff key includes the DESIRED title, so a name change during the window is not
        // held hostage by the previous failure — the fresh title is attempted immediately.
        store
            .upsert_remote_chat(&chat_key(), Some("名字B"))
            .await
            .unwrap();
        resolver
            .resolve(IngestedMessage::new(
                BridgeDirection::RemoteToTelegram,
                remote_message("m2"),
            ))
            .await
            .unwrap();
        assert_eq!(creator.edits().len(), 2);
        assert_eq!(creator.edits()[1].2, "👥 名字B");
    }

    #[tokio::test]
    async fn a_successful_rename_clears_stale_backoff_keys_for_the_topic() {
        let store = migrated_store().await;
        let remote_chat_id = store.upsert_remote_chat(&chat_key(), None).await.unwrap();
        store
            .upsert_endpoint_archive(&chat_key().endpoint, -1000)
            .await
            .unwrap();
        store
            .upsert_archive_topic(&chat_key().endpoint, 88, remote_chat_id, "👥 42")
            .await
            .unwrap();
        store
            .upsert_remote_chat(&chat_key(), Some("名字A"))
            .await
            .unwrap();
        let creator = FakeArchiveTopicCreator::new(88);
        creator.fail_edits_with("rpc error 400: CHAT_ADMIN_REQUIRED");
        let resolver = resolver(store.clone(), creator.clone());

        // m1: the rename to A fails and arms the backoff for (topic 88, "👥 名字A").
        resolver
            .resolve(IngestedMessage::new(
                BridgeDirection::RemoteToTelegram,
                remote_message("m1"),
            ))
            .await
            .unwrap();
        assert_eq!(creator.edits().len(), 1);

        // m2: the name moves to B and the rename SUCCEEDS — success must sweep the topic's stale
        // backoff keys, not just satisfy its own.
        creator.clear_edit_failure();
        store
            .upsert_remote_chat(&chat_key(), Some("名字B"))
            .await
            .unwrap();
        resolver
            .resolve(IngestedMessage::new(
                BridgeDirection::RemoteToTelegram,
                remote_message("m2"),
            ))
            .await
            .unwrap();
        assert_eq!(creator.edits().len(), 2);

        // m3: the name moves BACK to A well inside the original key's TTL. Had m2's success left
        // the (topic 88, "👥 名字A") key armed, this rename would be wrongly suppressed and the
        // topic stuck on B until the TTL lapsed.
        store
            .upsert_remote_chat(&chat_key(), Some("名字A"))
            .await
            .unwrap();
        resolver
            .resolve(IngestedMessage::new(
                BridgeDirection::RemoteToTelegram,
                remote_message("m3"),
            ))
            .await
            .unwrap();
        assert_eq!(
            creator.edits().len(),
            3,
            "the stale backoff key must not outlive a success"
        );
        assert_eq!(creator.edits()[2].2, "👥 名字A");
        let row = store
            .archive_topic_by_remote_chat(remote_chat_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(row.title.as_deref(), Some("👥 名字A"));
    }

    #[tokio::test]
    async fn an_overlong_display_name_syncs_the_clamped_title_once_then_goes_quiet() {
        let store = migrated_store().await;
        let remote_chat_id = store.upsert_remote_chat(&chat_key(), None).await.unwrap();
        store
            .upsert_endpoint_archive(&chat_key().endpoint, -1000)
            .await
            .unwrap();
        store
            .upsert_archive_topic(&chat_key().endpoint, 88, remote_chat_id, "👥 42")
            .await
            .unwrap();
        let long_name = "名".repeat(300);
        store
            .upsert_remote_chat(&chat_key(), Some(&long_name))
            .await
            .unwrap();
        let creator = FakeArchiveTopicCreator::new(88);
        let resolver = resolver(store.clone(), creator.clone());

        resolver
            .resolve(IngestedMessage::new(
                BridgeDirection::RemoteToTelegram,
                remote_message("m1"),
            ))
            .await
            .unwrap();

        // Compared, sent AND stored is the EFFECTIVE title — clamped to Telegram's 128-char topic
        // cap by the normalization shared with the create path. An unclamped desired title would
        // never equal what the live topic can carry, re-firing the rename on every message.
        let clamped: String = format!("👥 {long_name}").chars().take(128).collect();
        assert_eq!(clamped.chars().count(), 128);
        assert_eq!(creator.edits(), vec![(-1000, 88, clamped.clone())]);
        let row = store
            .archive_topic_by_remote_chat(remote_chat_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(row.title.as_deref(), Some(clamped.as_str()));

        resolver
            .resolve(IngestedMessage::new(
                BridgeDirection::RemoteToTelegram,
                remote_message("m2"),
            ))
            .await
            .unwrap();
        assert_eq!(
            creator.edits().len(),
            1,
            "the clamped stored title matches the clamped desired title — zero RPCs"
        );
    }

    #[tokio::test]
    async fn resolves_remote_reply_to_telegram_message() {
        let store = migrated_store().await;
        let remote_chat_id = store
            .upsert_remote_chat(&chat_key(), Some("group name"))
            .await
            .unwrap();
        store
            .upsert_direct_link(2, -100, remote_chat_id)
            .await
            .unwrap();
        store
            .save_message_mapping(&MessageMappingDraft {
                remote_chat_id,
                remote_sender_id: None,
                remote_msg_id: "old".to_owned(),
                remote_part_id: RemotePartId::primary(),
                tg_chat_id: -100,
                tg_msg_id: 900,
                content: "old preview".to_owned(),
                status: MessageStatus::Sent,
            })
            .await
            .unwrap();
        let mut message = remote_message("m2");
        message.reply_to = Some(SourceMessageRef::Remote {
            chat: chat_key(),
            msg_id: "old".to_owned(),
        });
        let resolver = resolver(store, FakeArchiveTopicCreator::new(88));

        let outcome = resolver
            .resolve(IngestedMessage::new(
                BridgeDirection::RemoteToTelegram,
                message,
            ))
            .await
            .unwrap();

        let ResolveOutcome::Resolved(resolved) = outcome else {
            unreachable!();
        };
        assert_eq!(
            resolved.context.stage.reply_to,
            Some(ResolvedReply::Telegram(crate::domain::TelegramMessageRef {
                chat: crate::domain::TelegramChatRef { chat_id: -100 },
                msg_id: 900,
            }))
        );
    }

    #[tokio::test]
    async fn drops_reply_whose_mapping_lives_in_a_different_telegram_chat() {
        let store = migrated_store().await;
        let remote_chat_id = store
            .upsert_remote_chat(&chat_key(), Some("group name"))
            .await
            .unwrap();
        store
            .upsert_direct_link(2, -100, remote_chat_id)
            .await
            .unwrap();
        // The replied-to message was bridged BEFORE the route changed: its mapping points at the
        // old chat (-999). Using its tg_msg_id in the new chat (-100) would quote an unrelated
        // message, so the reply link must be dropped instead.
        store
            .save_message_mapping(&MessageMappingDraft {
                remote_chat_id,
                remote_sender_id: None,
                remote_msg_id: "old".to_owned(),
                remote_part_id: RemotePartId::primary(),
                tg_chat_id: -999,
                tg_msg_id: 900,
                content: "old preview".to_owned(),
                status: MessageStatus::Sent,
            })
            .await
            .unwrap();
        let mut message = remote_message("m2");
        message.reply_to = Some(SourceMessageRef::Remote {
            chat: chat_key(),
            msg_id: "old".to_owned(),
        });
        let resolver = resolver(store, FakeArchiveTopicCreator::new(88));

        let outcome = resolver
            .resolve(IngestedMessage::new(
                BridgeDirection::RemoteToTelegram,
                message,
            ))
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
                .contains("different Telegram chat"),
            "diagnostic should say the mapping is in another chat, got: {}",
            resolved.context.diagnostics()[0].message
        );
    }

    #[tokio::test]
    async fn records_diagnostic_when_remote_reply_mapping_is_missing() {
        let store = migrated_store().await;
        let remote_chat_id = store
            .upsert_remote_chat(&chat_key(), Some("group name"))
            .await
            .unwrap();
        store
            .upsert_direct_link(2, -100, remote_chat_id)
            .await
            .unwrap();
        let mut message = remote_message("m2");
        message.reply_to = Some(SourceMessageRef::Remote {
            chat: chat_key(),
            msg_id: "missing".to_owned(),
        });
        let resolver = resolver(store, FakeArchiveTopicCreator::new(88));

        let outcome = resolver
            .resolve(IngestedMessage::new(
                BridgeDirection::RemoteToTelegram,
                message,
            ))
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
        // The diagnostic names the replied-to remote id so the miss is checkable.
        assert!(
            resolved.context.diagnostics()[0]
                .message
                .contains("missing"),
            "diagnostic should name the target id, got: {}",
            resolved.context.diagnostics()[0].message
        );
    }

    #[tokio::test]
    async fn falls_back_to_management_chat_without_direct_or_archive() {
        let store = migrated_store().await;
        let resolver = resolver(store, FakeArchiveTopicCreator::new(88));

        let outcome = resolver
            .resolve(IngestedMessage::new(
                BridgeDirection::RemoteToTelegram,
                remote_message("m1"),
            ))
            .await
            .unwrap();

        let ResolveOutcome::Resolved(resolved) = outcome else {
            unreachable!();
        };
        assert_eq!(
            resolved.context.stage.target,
            DeliveryTarget::Telegram(TelegramDeliveryTarget {
                chat_id: -999,
                topic_id: None,
            })
        );
    }

    #[tokio::test]
    async fn pipeline_delivers_and_persists_mapping_effects() {
        let store = migrated_store().await;
        let remote_chat_id = store
            .upsert_remote_chat(&chat_key(), Some("group name"))
            .await
            .unwrap();
        store
            .upsert_direct_link(2, -100, remote_chat_id)
            .await
            .unwrap();
        let sender = FakeTelegramSender::new(900);
        let pipeline = RemoteToTelegramPipeline::new(
            store.clone(),
            TelegramDeliveryTarget {
                chat_id: -999,
                topic_id: None,
            },
            FakeArchiveTopicCreator::new(88),
            sender.clone(),
        );

        let outcome = pipeline
            .process(IngestedMessage::new(
                BridgeDirection::RemoteToTelegram,
                remote_text_message("m1", "hello"),
            ))
            .await
            .unwrap();

        let RemoteToTelegramPipelineOutcome::Delivered(delivered) = outcome else {
            unreachable!();
        };
        assert_eq!(sender.sent().len(), 1);
        assert_eq!(sender.sent()[0].target.chat_id, -100);
        assert!(delivered.effects.diagnostics.is_empty());

        let mapping = store
            .message_mapping_by_remote_part(remote_chat_id, "m1", &RemotePartId::primary())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(mapping.tg_msg_id, 900);
        assert_eq!(mapping.content, "Alice:\nhello");
    }

    #[tokio::test]
    async fn pipeline_rewrites_sender_display_name_before_render() {
        let store = migrated_store().await;
        let remote_chat_id = store
            .upsert_remote_chat(&chat_key(), Some("group name"))
            .await
            .unwrap();
        store
            .upsert_direct_link(2, -100, remote_chat_id)
            .await
            .unwrap();
        let sender = FakeTelegramSender::new(900);
        let pipeline = RemoteToTelegramPipeline::new(
            store.clone(),
            TelegramDeliveryTarget {
                chat_id: -999,
                topic_id: None,
            },
            FakeArchiveTopicCreator::new(88),
            sender.clone(),
        )
        .with_resolved_message_policy(Arc::new(RemoteSenderRuleSet::new(vec![
            RemoteSenderRule::rename(
                Some(chat_key()),
                RemotePeerKey::new(ImType::Qq, PeerType::User, "u1"),
                "Muted Alice",
            ),
        ])));

        let outcome = pipeline
            .process(IngestedMessage::new(
                BridgeDirection::RemoteToTelegram,
                remote_text_message("m1", "hello"),
            ))
            .await
            .unwrap();

        let RemoteToTelegramPipelineOutcome::Delivered(delivered) = outcome else {
            unreachable!();
        };
        assert!(delivered.effects.diagnostics.is_empty());
        // The rename rule also surfaces the original name as a trailing spoiler: `新名 (原名):`.
        assert_eq!(sender.sent()[0].content, "Muted Alice (Alice):\nhello");
        let mapping = store
            .message_mapping_by_remote_part(remote_chat_id, "m1", &RemotePartId::primary())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(mapping.content, "Muted Alice (Alice):\nhello");
    }

    #[tokio::test]
    async fn pipeline_filters_remote_sender_before_delivery() {
        let store = migrated_store().await;
        let remote_chat_id = store
            .upsert_remote_chat(&chat_key(), Some("group name"))
            .await
            .unwrap();
        store
            .upsert_direct_link(2, -100, remote_chat_id)
            .await
            .unwrap();
        let sender = FakeTelegramSender::new(900);
        let pipeline = RemoteToTelegramPipeline::with_store_applier_lane_manager_and_enricher(
            store.clone(),
            TelegramDeliveryTarget {
                chat_id: -999,
                topic_id: None,
            },
            FakeArchiveTopicCreator::new(88),
            sender.clone(),
            store.clone(),
            DeliveryLaneManager::new(),
            PanickingEnricher,
        )
        .with_resolved_message_policy(Arc::new(RemoteSenderRuleSet::new(vec![
            RemoteSenderRule::filter(
                Some(chat_key()),
                RemotePeerKey::new(ImType::Qq, PeerType::User, "u1"),
            ),
        ])));

        let outcome = pipeline
            .process(IngestedMessage::new(
                BridgeDirection::RemoteToTelegram,
                remote_text_message("m1", "hello"),
            ))
            .await
            .unwrap();

        let RemoteToTelegramPipelineOutcome::Skipped(skipped) = outcome else {
            unreachable!();
        };
        assert_eq!(skipped.reason, crate::domain::SkipReason::Filtered);
        assert!(sender.sent().is_empty());
        assert!(
            store
                .message_mappings_by_remote_message(remote_chat_id, "m1")
                .await
                .unwrap()
                .is_empty()
        );
    }

    #[tokio::test]
    async fn pipeline_renders_existing_custom_emoji_sender_badge() {
        let store = migrated_store().await;
        let remote_chat_id = store
            .upsert_remote_chat(&chat_key(), Some("group name"))
            .await
            .unwrap();
        store
            .upsert_direct_link(2, -100, remote_chat_id)
            .await
            .unwrap();
        let peer_key = RemotePeerKey::new(ImType::Qq, PeerType::User, "u1");
        let remote_peer_id = store
            .upsert_remote_peer(&peer_key, Some("Alice"), None, None)
            .await
            .unwrap();
        let emoji_set = store
            .upsert_custom_emoji_set(0, "teleporter_ce_0_by_bot")
            .await
            .unwrap();
        store
            .upsert_custom_emoji_slot(&CustomEmojiSlotAssignment {
                slot_number: 7,
                remote_peer_id,
                set_id: emoji_set.id,
                set_slot_index: 7,
                avatar_hash: "avatar-hash-1".to_owned(),
                custom_emoji_id: "emoji-1".to_owned(),
            })
            .await
            .unwrap();
        let sender = FakeTelegramSender::new(900);
        let pipeline = RemoteToTelegramPipeline::new(
            store.clone(),
            TelegramDeliveryTarget {
                chat_id: -999,
                topic_id: None,
            },
            FakeArchiveTopicCreator::new(88),
            sender.clone(),
        );

        let outcome = pipeline
            .process(IngestedMessage::new(
                BridgeDirection::RemoteToTelegram,
                remote_text_message("m1", "hello"),
            ))
            .await
            .unwrap();

        let RemoteToTelegramPipelineOutcome::Delivered(delivered) = outcome else {
            unreachable!();
        };
        assert!(delivered.effects.diagnostics.is_empty());
        assert_eq!(sender.sent()[0].content, "🙂 Alice:\nhello");
        let mapping = store
            .message_mapping_by_remote_part(remote_chat_id, "m1", &RemotePartId::primary())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(mapping.content, "🙂 Alice:\nhello");
    }

    #[tokio::test]
    async fn pipeline_runs_enricher_after_resolve_and_before_render() {
        let store = migrated_store().await;
        let remote_chat_id = store
            .upsert_remote_chat(&chat_key(), Some("group name"))
            .await
            .unwrap();
        store
            .upsert_direct_link(2, -100, remote_chat_id)
            .await
            .unwrap();
        let sender = FakeTelegramSender::new(900);
        let pipeline = RemoteToTelegramPipeline::with_store_applier_lane_manager_and_enricher(
            store.clone(),
            TelegramDeliveryTarget {
                chat_id: -999,
                topic_id: None,
            },
            FakeArchiveTopicCreator::new(88),
            sender.clone(),
            store.clone(),
            DeliveryLaneManager::new(),
            FallbackMediaEnricher,
        );

        let outcome = pipeline
            .process(IngestedMessage::new(
                BridgeDirection::RemoteToTelegram,
                remote_image_message("m1", "img1"),
            ))
            .await
            .unwrap();

        let RemoteToTelegramPipelineOutcome::Delivered(delivered) = outcome else {
            unreachable!();
        };
        assert_eq!(sender.sent()[0].content, "Alice:\n[图片下载失败]");
        assert!(
            delivered
                .effects
                .diagnostics
                .iter()
                .any(|diagnostic| diagnostic.kind == PipelineDiagnosticKind::MediaFailed)
        );
        assert!(
            delivered
                .effects
                .diagnostics
                .iter()
                .any(|diagnostic| diagnostic.kind == PipelineDiagnosticKind::RenderLoss)
        );
    }

    #[tokio::test]
    async fn pipeline_skips_duplicate_after_mapping_is_saved() {
        let store = migrated_store().await;
        let remote_chat_id = store
            .upsert_remote_chat(&chat_key(), Some("group name"))
            .await
            .unwrap();
        store
            .upsert_direct_link(2, -100, remote_chat_id)
            .await
            .unwrap();
        let sender = FakeTelegramSender::new(900);
        let pipeline = RemoteToTelegramPipeline::new(
            store,
            TelegramDeliveryTarget {
                chat_id: -999,
                topic_id: None,
            },
            FakeArchiveTopicCreator::new(88),
            sender.clone(),
        );

        pipeline
            .process(IngestedMessage::new(
                BridgeDirection::RemoteToTelegram,
                remote_text_message("m1", "hello"),
            ))
            .await
            .unwrap();
        let second = pipeline
            .process(IngestedMessage::new(
                BridgeDirection::RemoteToTelegram,
                remote_text_message("m1", "hello again"),
            ))
            .await
            .unwrap();

        let RemoteToTelegramPipelineOutcome::Skipped(skipped) = second else {
            unreachable!();
        };
        assert_eq!(skipped.reason, crate::domain::SkipReason::Duplicate);
        assert_eq!(sender.sent().len(), 1);
    }

    #[tokio::test]
    async fn pipeline_records_diagnostic_when_mapping_store_fails() {
        let store = migrated_store().await;
        let remote_chat_id = store
            .upsert_remote_chat(&chat_key(), Some("group name"))
            .await
            .unwrap();
        store
            .upsert_direct_link(2, -100, remote_chat_id)
            .await
            .unwrap();
        let pipeline = RemoteToTelegramPipeline::with_store_applier(
            store.clone(),
            TelegramDeliveryTarget {
                chat_id: -999,
                topic_id: None,
            },
            FakeArchiveTopicCreator::new(88),
            FakeTelegramSender::new(900),
            FailingStoreCommandApplier,
        );

        let outcome = pipeline
            .process(IngestedMessage::new(
                BridgeDirection::RemoteToTelegram,
                remote_text_message("m1", "hello"),
            ))
            .await
            .unwrap();

        let RemoteToTelegramPipelineOutcome::Delivered(delivered) = outcome else {
            unreachable!();
        };
        assert!(delivered.report.diagnostics.is_empty());
        assert!(
            delivered
                .effects
                .diagnostics
                .iter()
                .any(|diagnostic| diagnostic.kind
                    == crate::domain::PipelineDiagnosticKind::MappingStoreFailed)
        );
        assert!(
            store
                .message_mappings_by_remote_message(remote_chat_id, "m1")
                .await
                .unwrap()
                .is_empty()
        );
    }

    #[tokio::test]
    async fn pipeline_serializes_processing_by_source_lane() {
        let store = migrated_store().await;
        let remote_chat_id = store
            .upsert_remote_chat(&chat_key(), Some("group name"))
            .await
            .unwrap();
        store
            .upsert_direct_link(2, -100, remote_chat_id)
            .await
            .unwrap();
        let (first_started_tx, first_started_rx) = oneshot::channel();
        let (second_started_tx, second_started_rx) = oneshot::channel();
        let (release_first_tx, release_first_rx) = oneshot::channel();
        let sender =
            BlockingTelegramSender::new(first_started_tx, second_started_tx, release_first_rx);
        let pipeline = Arc::new(RemoteToTelegramPipeline::new(
            store,
            TelegramDeliveryTarget {
                chat_id: -999,
                topic_id: None,
            },
            FakeArchiveTopicCreator::new(88),
            sender.clone(),
        ));

        let first_pipeline = pipeline.clone();
        let first = tokio::spawn(async move {
            first_pipeline
                .process(IngestedMessage::new(
                    BridgeDirection::RemoteToTelegram,
                    remote_text_message("m1", "first"),
                ))
                .await
                .unwrap()
        });
        first_started_rx.await.unwrap();

        let second_pipeline = pipeline.clone();
        let second = tokio::spawn(async move {
            second_pipeline
                .process(IngestedMessage::new(
                    BridgeDirection::RemoteToTelegram,
                    remote_text_message("m2", "second"),
                ))
                .await
                .unwrap()
        });

        assert!(
            timeout(Duration::from_millis(100), second_started_rx)
                .await
                .is_err()
        );
        release_first_tx.send(()).unwrap();
        first.await.unwrap();
        second.await.unwrap();

        assert_eq!(
            sender
                .sent()
                .iter()
                .map(|item| item.content.as_str())
                .collect::<Vec<_>>(),
            vec!["Alice:\nfirst", "Alice:\nsecond"]
        );
    }

    #[tokio::test]
    async fn pipeline_resolves_reply_after_previous_mapping_is_saved() {
        let store = migrated_store().await;
        let remote_chat_id = store
            .upsert_remote_chat(&chat_key(), Some("group name"))
            .await
            .unwrap();
        store
            .upsert_direct_link(2, -100, remote_chat_id)
            .await
            .unwrap();
        let (first_started_tx, first_started_rx) = oneshot::channel();
        let (second_started_tx, second_started_rx) = oneshot::channel();
        let (release_first_tx, release_first_rx) = oneshot::channel();
        let sender =
            BlockingTelegramSender::new(first_started_tx, second_started_tx, release_first_rx);
        let pipeline = Arc::new(RemoteToTelegramPipeline::new(
            store,
            TelegramDeliveryTarget {
                chat_id: -999,
                topic_id: None,
            },
            FakeArchiveTopicCreator::new(88),
            sender.clone(),
        ));

        let first_pipeline = pipeline.clone();
        let first = tokio::spawn(async move {
            first_pipeline
                .process(IngestedMessage::new(
                    BridgeDirection::RemoteToTelegram,
                    remote_text_message("m1", "first"),
                ))
                .await
                .unwrap()
        });
        first_started_rx.await.unwrap();

        let second_pipeline = pipeline.clone();
        let second = tokio::spawn(async move {
            let mut message = remote_text_message("m2", "second");
            message.reply_to = Some(SourceMessageRef::Remote {
                chat: chat_key(),
                msg_id: "m1".to_owned(),
            });
            second_pipeline
                .process(IngestedMessage::new(
                    BridgeDirection::RemoteToTelegram,
                    message,
                ))
                .await
                .unwrap()
        });

        assert!(
            timeout(Duration::from_millis(100), second_started_rx)
                .await
                .is_err()
        );
        release_first_tx.send(()).unwrap();
        first.await.unwrap();
        second.await.unwrap();

        assert_eq!(
            sender
                .sent()
                .iter()
                .map(|item| (item.content.as_str(), item.reply_msg_id))
                .collect::<Vec<_>>(),
            vec![("Alice:\nfirst", None), ("Alice:\nsecond", Some(900))]
        );
    }

    #[tokio::test]
    async fn post_pipeline_effects_synthesize_pipeline_failed_on_err() {
        let recorder = RecordingEffectsExecutor::default();
        let source = SourceMessageRef::Remote {
            chat: chat_key(),
            msg_id: "m1".to_owned(),
        };

        // A hard pipeline error (here a resolve-stage archive-topic failure) must synthesize a
        // PipelineFailed diagnostic so the operator-facing sinks see it.
        let outcome: Result<RemoteToTelegramPipelineOutcome, _> =
            Err(super::RemoteToTelegramPipelineError::Resolve(
                RemoteToTelegramResolveError::ArchiveTopicCreate("no permission".to_owned()),
            ));
        super::run_post_pipeline_effects(Some(&recorder), &source, &outcome).await;

        let executed = recorder.executed();
        assert_eq!(executed.len(), 1);
        assert_eq!(executed[0].direction, BridgeDirection::RemoteToTelegram);
        assert_eq!(executed[0].source, source);
        assert!(executed[0].store_commands.is_empty());
        assert!(executed[0].notify_commands.is_empty());
        assert_eq!(executed[0].diagnostics.len(), 1);
        assert_eq!(
            executed[0].diagnostics[0].kind,
            PipelineDiagnosticKind::PipelineFailed
        );
        assert!(executed[0].diagnostics[0].message.contains("resolve error"));

        // A skipped outcome with no accumulated diagnostics stays silent (no empty effects run).
        let skipped = IngestedMessage::new(BridgeDirection::RemoteToTelegram, remote_message("m2"))
            .skip(crate::domain::SkipReason::Duplicate);
        let outcome = Ok(RemoteToTelegramPipelineOutcome::Skipped(Box::new(skipped)));
        super::run_post_pipeline_effects(Some(&recorder), &source, &outcome).await;
        assert_eq!(recorder.executed().len(), 1);
    }
}
