//! Per-message stage timing for the two bridge pipelines.
//!
//! The bridge has no `tracing` dependency (only `log` + `flexi_logger`), and the architecture
//! already carries a [`crate::domain::CommonContext`] verbatim through every pipeline stage and
//! across the detached lane-job hand-off. So a lightweight timer living in `CommonContext` threads
//! across all stages — and across the non-blocking `enqueue` -> lane-worker task boundary — WITHOUT
//! spans or signature churn: each stage brackets its `await` with a [`StageSpan`], and one summary
//! line is emitted per message when the job finishes.
//!
//! Everything is gated by [`StageTimingPolicy`] (a process-global atomic flag set once at startup
//! from `[telemetry].trace_timing`). When disabled, [`StageTimer::new`] returns [`StageTimer::Disabled`]
//! — a unit variant — and every method is an inlined no-op: no `Instant::now()`, no allocation, no
//! lock. The only always-on cost is one atomic load per ingested message.
//!
//! ## What is measured
//!
//! - `recv` — wire-read -> post-normalize (ingress/parse CPU); does NOT include OS/socket buffer time.
//! - `lane_wait` — enqueue -> lane-worker job start (per-source FIFO queue time).
//! - per-stage wall-clock — resolve / reserve / enrich / true_up / policy / render / deliver / store,
//!   recorded as disjoint spans (each ends before the next begins, awaited serially in one lane job,
//!   so there is no async double-counting).
//! - additive sub-buckets — e.g. `enrich.queue` / `enrich.download` / `enrich.transcode` (the parts
//!   loop is serial, so multiple media sum into one bucket with an `n` count and a `max`), the
//!   `resolve.archive_topic` sync Telegram RPC, and `deliver.flood_wait` (mandated 420 sleeps, fed
//!   via a task-local so they are isolated from genuine send latency without threading the timer
//!   through the grammers send path).
//! - `effects` — post-pipeline notify/diagnostic execution (which can itself send), otherwise dark
//!   time between `store` and the emit.
//! - `residual` — `job_total - sum(stages) - effects`; a large residual flags unmeasured `await`.

use std::fmt;
use std::future::Future;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::domain::{BridgeDirection, SourceMessageRef};

static ENABLED: AtomicBool = AtomicBool::new(false);
/// `0` = emit every message; `N` = emit only when `total_ms >= N` (slow-only mode).
static SLOW_MS: AtomicU64 = AtomicU64::new(0);
static NEXT_ID: AtomicU32 = AtomicU32::new(1);

/// Process-global on/off gate for stage timing, set once at startup so the flag need not be threaded
/// through every ingress/pipeline constructor.
pub struct StageTimingPolicy;

impl StageTimingPolicy {
    /// Install the timing policy. Idempotent; call once after config load, before the pumps start.
    /// `slow_ms = None` emits a line for every message; `Some(n)` emits only messages whose total
    /// wall-clock is at least `n` ms.
    pub fn install(enabled: bool, slow_ms: Option<u64>) {
        SLOW_MS.store(slow_ms.unwrap_or(0), Ordering::Relaxed);
        ENABLED.store(enabled, Ordering::Relaxed);
    }

    /// Whether stage timing is currently enabled (one relaxed atomic load).
    pub fn is_enabled() -> bool {
        ENABLED.load(Ordering::Relaxed)
    }

    #[cfg(test)]
    fn reset() {
        ENABLED.store(false, Ordering::Relaxed);
        SLOW_MS.store(0, Ordering::Relaxed);
    }

    /// Serialize every test that writes the process-global gate (`install`/`reset`). The lock
    /// lives next to the statics it guards so gate-touching tests in ANY module (not just this
    /// file's) share the one serialization point — the test binary runs tests on multiple
    /// threads, and an unsynchronized `install` can race another test's expectation.
    #[cfg(test)]
    pub(crate) fn test_gate_guard() -> std::sync::MutexGuard<'static, ()> {
        static GATE_LOCK: Mutex<()> = Mutex::new(());
        GATE_LOCK.lock().unwrap_or_else(|e| e.into_inner())
    }
}

/// A per-message stage timer carried in [`crate::domain::CommonContext`]. `Disabled` is a zero-cost
/// unit; `Enabled` shares one [`StageTimerInner`] across all clones (the clone made before the move
/// into the lane-job closure and the copy threaded through the stages alias the same inner via the
/// `Arc`). Interior mutability is a `Mutex` — not `RefCell` — because the pipeline future must be
/// `Send`; the lock is uncontended in practice (one lane job touches it at a time).
#[derive(Clone, Default)]
pub enum StageTimer {
    #[default]
    Disabled,
    Enabled(Arc<Mutex<StageTimerInner>>),
}

/// Always-equal: two `CommonContext`s that differ ONLY in timing state compare equal. This keeps
/// `CommonContext`'s `#[derive(PartialEq, Eq)]` intact (no test compares whole contexts; all compare
/// sub-fields). It also means `CommonContext` equality deliberately IGNORES timing — do not rely on
/// derived equality of a timed context for structural comparison.
impl PartialEq for StageTimer {
    fn eq(&self, _other: &Self) -> bool {
        true
    }
}
impl Eq for StageTimer {}

impl fmt::Debug for StageTimer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Disabled => f.write_str("StageTimer::Disabled"),
            Self::Enabled(_) => f.write_str("StageTimer::Enabled"),
        }
    }
}

impl StageTimer {
    /// Build a timer for a freshly ingested message. Reads the global gate (one atomic load); when
    /// disabled returns the unit `Disabled` WITHOUT reading the clock or allocating. `ingress_at`
    /// (and the initial `wire_recv_at`) is captured here, off the lane.
    pub fn new(direction: BridgeDirection, source: &SourceMessageRef) -> Self {
        if !ENABLED.load(Ordering::Relaxed) {
            return Self::Disabled;
        }
        let now = Instant::now();
        Self::Enabled(Arc::new(Mutex::new(StageTimerInner {
            id: NEXT_ID.fetch_add(1, Ordering::Relaxed),
            direction,
            source_tag: source_tag(source),
            wire_recv_at: now,
            ingress_at: now,
            job_start_at: None,
            stages: Vec::new(),
            buckets: Vec::new(),
            effects: None,
            deliver_items: None,
        })))
    }

    pub fn is_enabled(&self) -> bool {
        matches!(self, Self::Enabled(_))
    }

    fn with_inner(&self, f: impl FnOnce(&mut StageTimerInner)) {
        if let Self::Enabled(inner) = self
            && let Ok(mut guard) = inner.lock()
        {
            f(&mut guard);
        }
    }

    /// Start a stage span. Disabled => a no-op handle (no `Instant::now()`).
    pub fn span(&self) -> StageSpan {
        match self {
            Self::Disabled => StageSpan(None),
            Self::Enabled(_) => StageSpan(Some((self.clone(), Instant::now()))),
        }
    }

    /// Override `wire_recv_at` with the instant the inbound frame/update was read off the wire
    /// (captured in the read loop, before classify/normalize). `recv` then reports parse+normalize
    /// CPU time. The instant is stored as-is (no clamping); if it postdates `ingress_at`, `recv`
    /// saturates at 0.
    pub fn set_wire_recv_at(&self, at: Instant) {
        self.with_inner(|inner| inner.wire_recv_at = at);
    }

    /// Record the lane-worker job start (first line inside the lane-job closure, on the worker).
    /// `lane_wait = job_start_at - ingress_at`.
    pub fn mark_job_start(&self) {
        self.with_inner(|inner| inner.job_start_at = Some(Instant::now()));
    }

    fn record(&self, name: &'static str, dur: Duration) {
        self.with_inner(|inner| inner.stages.push((name, dur)));
    }

    /// Add to an additive sub-bucket (e.g. `enrich.download`), tracking total, count, and max so one
    /// slow object in a multi-media message is not hidden by the sum.
    pub fn accumulate(&self, name: &'static str, dur: Duration) {
        self.with_inner(|inner| inner.accumulate(name, dur));
    }

    fn record_effects(&self, dur: Duration) {
        self.with_inner(|inner| inner.effects = Some(dur));
    }

    /// Record the mandated flood-wait total + count captured for this job's deliver stage.
    pub fn record_flood_wait(&self, total: Duration, count: u32) {
        if count == 0 {
            return;
        }
        self.with_inner(|inner| {
            inner.buckets.push((
                "deliver.flood_wait",
                BucketAccum {
                    total,
                    count,
                    max: total,
                },
            ));
        });
    }

    /// Record how many send RPCs the deliver stage issued (interprets a large multi-send `deliver`).
    pub fn set_deliver_items(&self, items: usize) {
        self.with_inner(|inner| inner.deliver_items = Some(items as u32));
    }

    /// Emit the one-line summary for this message (subject to the `slow_ms` gate). Called once, from
    /// the lane-job closure, after the post-pipeline effects span. No-op when disabled.
    pub fn finish_and_log(&self, outcome: &'static str) {
        self.with_inner(|inner| inner.finish_and_log(outcome));
    }
}

/// A scoped stage span: captures `Instant::now()` on construction, computes the elapsed on `end*`.
/// `None` when the parent timer is disabled (all methods are no-ops).
pub struct StageSpan(Option<(StageTimer, Instant)>);

impl StageSpan {
    /// End the span and record it as a top-level stage.
    pub fn end(self, name: &'static str) {
        if let Some((timer, start)) = self.0 {
            timer.record(name, start.elapsed());
        }
    }

    /// End the span and add it to an additive sub-bucket.
    pub fn end_bucket(self, name: &'static str) {
        if let Some((timer, start)) = self.0 {
            timer.accumulate(name, start.elapsed());
        }
    }

    /// End the span and record it as the post-pipeline effects duration.
    pub fn end_effects(self) {
        if let Some((timer, start)) = self.0 {
            timer.record_effects(start.elapsed());
        }
    }
}

struct BucketAccum {
    total: Duration,
    count: u32,
    max: Duration,
}

pub struct StageTimerInner {
    id: u32,
    direction: BridgeDirection,
    source_tag: String,
    wire_recv_at: Instant,
    ingress_at: Instant,
    job_start_at: Option<Instant>,
    stages: Vec<(&'static str, Duration)>,
    buckets: Vec<(&'static str, BucketAccum)>,
    effects: Option<Duration>,
    deliver_items: Option<u32>,
}

impl StageTimerInner {
    fn accumulate(&mut self, name: &'static str, dur: Duration) {
        if let Some((_, bucket)) = self.buckets.iter_mut().find(|(n, _)| *n == name) {
            bucket.total += dur;
            bucket.count += 1;
            bucket.max = bucket.max.max(dur);
        } else {
            self.buckets.push((
                name,
                BucketAccum {
                    total: dur,
                    count: 1,
                    max: dur,
                },
            ));
        }
    }

    fn finish_and_log(&mut self, outcome: &'static str) {
        if let Some(line) = self.summary_line(outcome, Instant::now()) {
            log::info!("{line}");
        }
    }

    /// Compute the summary line, or `None` when the total wall-clock (measured against the
    /// injected `now`) is below the `slow_ms` gate. Split from [`Self::finish_and_log`] so both
    /// gate branches are unit-testable with a synthetic clock instead of real wall-clock sleeps.
    fn summary_line(&self, outcome: &'static str, now: Instant) -> Option<String> {
        let job_start = self.job_start_at.unwrap_or(self.ingress_at);
        let total = now.saturating_duration_since(self.ingress_at);
        let slow_ms = SLOW_MS.load(Ordering::Relaxed);
        if ms(total) < u128::from(slow_ms) {
            return None;
        }

        let lane_wait = job_start.saturating_duration_since(self.ingress_at);
        let recv = self.ingress_at.saturating_duration_since(self.wire_recv_at);
        let job_total = now.saturating_duration_since(job_start);
        let stages_sum: Duration = self.stages.iter().map(|(_, d)| *d).sum();
        let effects = self.effects.unwrap_or_default();
        let residual = job_total.saturating_sub(stages_sum).saturating_sub(effects);

        Some(self.format_line(outcome, total, recv, lane_wait, effects, residual))
    }

    /// Build the one-line summary. Split from [`Self::finish_and_log`] so the exact field layout
    /// (stage list, parenthesized additive buckets, `×N[max]`, deliver `sends`, effects, residual) is
    /// unit-testable without driving real wall-clock durations.
    fn format_line(
        &self,
        outcome: &'static str,
        total: Duration,
        recv: Duration,
        lane_wait: Duration,
        effects: Duration,
        residual: Duration,
    ) -> String {
        let mut line = format!(
            "dir={} id={} outcome={} total={}ms recv={}ms lane_wait={}ms",
            direction_label(self.direction),
            self.id,
            outcome,
            ms(total),
            ms(recv),
            ms(lane_wait),
        );
        for (name, dur) in &self.stages {
            line.push_str(&format!(" {name}={}ms", ms(*dur)));
            let subs: Vec<&(&'static str, BucketAccum)> = self
                .buckets
                .iter()
                .filter(|(bname, _)| bucket_parent(bname) == Some(*name))
                .collect();
            let deliver_n = (*name == "deliver")
                .then_some(self.deliver_items)
                .flatten()
                .filter(|n| *n > 1);
            if !subs.is_empty() || deliver_n.is_some() {
                line.push_str(" (");
                let mut first = true;
                for (bname, bucket) in subs {
                    if !first {
                        line.push(' ');
                    }
                    first = false;
                    line.push_str(&format!("{}={}ms", bucket_suffix(bname), ms(bucket.total)));
                    if bucket.count > 1 {
                        line.push_str(&format!("×{}[max={}ms]", bucket.count, ms(bucket.max)));
                    }
                }
                if let Some(n) = deliver_n {
                    if !first {
                        line.push(' ');
                    }
                    line.push_str(&format!("sends={n}"));
                }
                line.push(')');
            }
        }
        line.push_str(&format!(
            " effects={}ms residual={}ms src={}",
            ms(effects),
            ms(residual),
            self.source_tag,
        ));

        line
    }
}

fn ms(d: Duration) -> u128 {
    d.as_millis()
}

fn direction_label(direction: BridgeDirection) -> &'static str {
    match direction {
        BridgeDirection::RemoteToTelegram => "remote->tg",
        BridgeDirection::TelegramToRemote => "tg->remote",
    }
}

/// The top-level stage a `parent.suffix` bucket name belongs under (e.g. `enrich.download` -> `enrich`).
fn bucket_parent(name: &str) -> Option<&str> {
    name.split_once('.').map(|(parent, _)| parent)
}

fn bucket_suffix(name: &str) -> &str {
    name.split_once('.')
        .map(|(_, suffix)| suffix)
        .unwrap_or(name)
}

/// A compact source tag for cross-referencing nearby log lines (single-process bridge, so a local
/// id counter + this tag is enough; no global/cross-process uniqueness needed).
fn source_tag(source: &SourceMessageRef) -> String {
    match source {
        SourceMessageRef::Telegram { chat, msg_id } => format!("tg:{}:{msg_id}", chat.chat_id),
        SourceMessageRef::Remote { chat, msg_id } => format!("rm:{}:{msg_id}", chat.remote_id),
    }
}

// ---- flood-wait task-local accumulator -------------------------------------------------------
//
// `invoke_with_flood_wait` sits deep inside the grammers send path with no timer in scope. A
// task-local accumulator lets it report mandated 420 sleeps without threading the timer through —
// the lane job scopes the accumulator around its run, and `record_flood_wait_ms` adds into it.

#[derive(Default)]
struct FloodWaitAccum {
    total_ms: AtomicU64,
    count: AtomicU32,
}

tokio::task_local! {
    static FLOOD_WAIT: Arc<FloodWaitAccum>;
}

/// Run `f` with a fresh flood-wait accumulator in scope so [`record_flood_wait_ms`] (called deep in
/// the grammers send path) has somewhere to land. The accumulator is read as a delta around the
/// deliver span via [`current_flood_wait`], so a 420 during resolve (`create_forum_topic`) or effects
/// (a notification send) stays attributed to those stages' own wall-clock, NOT to `deliver.flood_wait`.
pub async fn with_flood_wait_scope<F: Future>(f: F) -> F::Output {
    let cell = Arc::new(FloodWaitAccum::default());
    FLOOD_WAIT.scope(cell, f).await
}

/// The current task's accumulated `(total_ms, count)` of mandated flood-wait, or `(0, 0)` outside a
/// [`with_flood_wait_scope`]. Snapshot it before and after a stage to attribute the flood-wait that
/// occurred DURING that stage.
pub fn current_flood_wait() -> (u64, u32) {
    FLOOD_WAIT
        .try_with(|cell| {
            (
                cell.total_ms.load(Ordering::Relaxed),
                cell.count.load(Ordering::Relaxed),
            )
        })
        .unwrap_or((0, 0))
}

/// Add a mandated flood-wait sleep to the current task's accumulator, if one is in scope. Cheap and
/// always safe to call (a no-op outside a [`with_flood_wait_scope`]).
pub fn record_flood_wait_ms(wait_ms: u64) {
    let _ = FLOOD_WAIT.try_with(|cell| {
        cell.total_ms.fetch_add(wait_ms, Ordering::Relaxed);
        cell.count.fetch_add(1, Ordering::Relaxed);
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::TelegramChatRef;

    fn tg_source() -> SourceMessageRef {
        SourceMessageRef::Telegram {
            chat: TelegramChatRef { chat_id: -100 },
            msg_id: 42,
        }
    }

    // The global gate is process-wide; these tests must run serially (via the shared
    // `test_gate_guard`, which also covers gate-touching tests in other modules). A single test
    // exercises the enabled path end-to-end to avoid cross-test interference on the static flag.
    #[test]
    fn disabled_timer_is_a_no_op_and_allocates_nothing() {
        let _guard = StageTimingPolicy::test_gate_guard();
        StageTimingPolicy::reset();
        let timer = StageTimer::new(BridgeDirection::TelegramToRemote, &tg_source());
        assert!(matches!(timer, StageTimer::Disabled));
        assert!(!timer.is_enabled());
        // All methods are no-ops and must not panic.
        timer.mark_job_start();
        let span = timer.span();
        span.end("resolve");
        timer.accumulate("enrich.download", Duration::from_millis(5));
        timer.record_flood_wait(Duration::from_secs(1), 1);
        timer.finish_and_log("delivered");
        // Two disabled timers compare equal (keeps CommonContext derives intact).
        assert_eq!(
            StageTimer::new(BridgeDirection::TelegramToRemote, &tg_source()),
            StageTimer::new(BridgeDirection::RemoteToTelegram, &tg_source()),
        );
    }

    #[test]
    fn enabled_timer_records_stages_and_additive_buckets() {
        let _guard = StageTimingPolicy::test_gate_guard();
        StageTimingPolicy::install(true, None);
        let timer = StageTimer::new(BridgeDirection::RemoteToTelegram, &tg_source());
        assert!(timer.is_enabled());
        timer.mark_job_start();

        timer.span().end("resolve");
        timer.accumulate("enrich.download", Duration::from_millis(10));
        timer.accumulate("enrich.download", Duration::from_millis(30));
        timer.accumulate("enrich.transcode", Duration::from_millis(5));

        if let StageTimer::Enabled(inner) = &timer {
            let guard = inner.lock().unwrap();
            assert_eq!(guard.stages.len(), 1);
            assert_eq!(guard.stages[0].0, "resolve");
            let (_, download) = guard
                .buckets
                .iter()
                .find(|(n, _)| *n == "enrich.download")
                .unwrap();
            // Two media summed into one bucket with count + max.
            assert_eq!(download.count, 2);
            assert_eq!(download.total, Duration::from_millis(40));
            assert_eq!(download.max, Duration::from_millis(30));
        } else {
            panic!("expected enabled timer");
        }

        // Enabled timers also compare equal (always-equal PartialEq).
        let other = StageTimer::new(BridgeDirection::RemoteToTelegram, &tg_source());
        assert_eq!(timer, other);
        timer.finish_and_log("delivered");
        StageTimingPolicy::reset();
    }

    #[test]
    fn slow_ms_gate_blocks_fast_messages_and_emits_slow_ones() {
        let _guard = StageTimingPolicy::test_gate_guard();
        // Drive both gate branches deterministically by injecting `now` into `summary_line`
        // instead of sleeping real wall-clock time.
        StageTimingPolicy::install(true, Some(5_000));
        let ingress = Instant::now();
        let inner = StageTimerInner {
            id: 7,
            direction: BridgeDirection::TelegramToRemote,
            source_tag: "tg:-100:42".to_owned(),
            wire_recv_at: ingress,
            ingress_at: ingress,
            job_start_at: Some(ingress),
            stages: vec![("resolve", Duration::from_millis(1))],
            buckets: Vec::new(),
            effects: None,
            deliver_items: None,
        };

        // One millisecond below the threshold: the gate blocks the line.
        assert!(
            inner
                .summary_line("delivered", ingress + Duration::from_millis(4_999))
                .is_none()
        );

        // Exactly at the threshold: the gate lets the line through (`>=` semantics).
        let line = inner
            .summary_line("delivered", ingress + Duration::from_millis(5_000))
            .expect("a message at the slow_ms threshold must emit");
        assert!(line.starts_with("dir=tg->remote id=7 outcome=delivered"));
        assert!(line.contains("total=5000ms"));

        // slow_ms = None (stored as 0) emits every message, even an instant one.
        StageTimingPolicy::install(true, None);
        assert!(inner.summary_line("delivered", ingress).is_some());
        StageTimingPolicy::reset();
    }

    #[tokio::test]
    async fn flood_wait_scope_accumulates_and_reads_as_delta() {
        let out = with_flood_wait_scope(async {
            assert_eq!(current_flood_wait(), (0, 0));
            record_flood_wait_ms(1000);
            let mid = current_flood_wait();
            record_flood_wait_ms(500);
            let end = current_flood_wait();
            assert_eq!(mid, (1000, 1));
            assert_eq!(end, (1500, 2));
            // The before/after delta isolates the second wait — this is how deliver attributes only
            // the flood-wait that happened DURING the deliver span, not resolve's or effects'.
            assert_eq!((end.0 - mid.0, end.1 - mid.1), (500, 1));
            7
        })
        .await;
        assert_eq!(out, 7);
        // Outside a scope, record is a silent no-op and the reader returns zero.
        record_flood_wait_ms(999);
        assert_eq!(current_flood_wait(), (0, 0));
    }

    #[test]
    fn format_line_groups_buckets_and_reports_residual() {
        // Build an inner with synthetic stages/buckets (no real wall-clock) and assert the exact
        // layout: parenthesized additive buckets under their parent stage, `×N[max]`, deliver `sends`,
        // effects, residual, src.
        let now = Instant::now();
        let inner = StageTimerInner {
            id: 4823,
            direction: BridgeDirection::RemoteToTelegram,
            source_tag: "rm:42:901".to_owned(),
            wire_recv_at: now,
            ingress_at: now,
            job_start_at: Some(now),
            stages: vec![
                ("resolve", Duration::from_millis(2210)),
                ("enrich", Duration::from_millis(540)),
                ("render", Duration::from_millis(1)),
                ("deliver", Duration::from_millis(5360)),
                ("store", Duration::from_millis(3)),
            ],
            buckets: vec![
                (
                    "resolve.archive_topic",
                    BucketAccum {
                        total: Duration::from_millis(2180),
                        count: 1,
                        max: Duration::from_millis(2180),
                    },
                ),
                (
                    "enrich.download",
                    BucketAccum {
                        total: Duration::from_millis(470),
                        count: 2,
                        max: Duration::from_millis(300),
                    },
                ),
                (
                    "deliver.flood_wait",
                    BucketAccum {
                        total: Duration::from_millis(5000),
                        count: 1,
                        max: Duration::from_millis(5000),
                    },
                ),
            ],
            effects: Some(Duration::from_millis(2)),
            deliver_items: Some(3),
        };

        let line = inner.format_line(
            "delivered",
            Duration::from_millis(8123),
            Duration::from_millis(0),
            Duration::from_millis(12),
            Duration::from_millis(2),
            Duration::from_millis(1),
        );

        assert_eq!(
            line,
            "dir=remote->tg id=4823 outcome=delivered total=8123ms recv=0ms lane_wait=12ms \
             resolve=2210ms (archive_topic=2180ms) enrich=540ms (download=470ms×2[max=300ms]) \
             render=1ms deliver=5360ms (flood_wait=5000ms sends=3) store=3ms \
             effects=2ms residual=1ms src=rm:42:901"
        );
    }

    #[test]
    fn bucket_parent_and_suffix_split_on_dot() {
        assert_eq!(bucket_parent("enrich.download"), Some("enrich"));
        assert_eq!(bucket_suffix("enrich.download"), "download");
        assert_eq!(bucket_parent("deliver.flood_wait"), Some("deliver"));
        assert_eq!(bucket_suffix("resolve.archive_topic"), "archive_topic");
    }
}
