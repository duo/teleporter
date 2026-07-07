use std::sync::atomic::{AtomicU64, Ordering};

/// Why the per-connection Router dropped an inbound event when `dispatch_onebot_input` failed —
/// capacity back-pressure (a saturated source lane) vs any other pipeline/store error. Counting and
/// logging the two apart lets operators tell ordinary load-shedding from genuine failure, instead
/// of conflating them in a single counter.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RouterDropReason {
    /// The source delivery lane's mailbox was full — the runtime is shedding load (back-pressure).
    LaneSaturated,
    /// First-contact admission refused the event (new-chat rate limit / oversized key) — an
    /// intentional, policy-driven drop, not a failure. Logged rate-limited: under a hostile
    /// key-minting flood every denied item takes this path, and one WARN per item would saturate
    /// log I/O with exactly the traffic the admission exists to shed.
    AdmissionDenied,
    /// A store/resolve/render/other pipeline error (or lane teardown) — not capacity pressure.
    Other,
}

/// Server-wide counters for the OneBot no-outbox overload drops (docs/actor-runtime.md §6.3).
///
/// The runtime intentionally drops inbound events on saturation rather than block the demux loop
/// (§6.1). Drops are by design, but without a running count an operator cannot tell ordinary
/// operation from sustained silent bridge data loss. These counters back the totals included in
/// each drop's `log::warn!` and a programmatic [`OverloadCounters::snapshot`] exposed read-only over
/// the `/status` HTTP endpoint. One instance is shared (via `Arc`) across every connection of a server.
#[derive(Debug, Default)]
pub struct OverloadCounters {
    /// Inbound event dropped because the per-connection event channel was full — source lanes
    /// overloaded. The §6.3 ① non-blocking pressure valve.
    event_channel_saturated: AtomicU64,
    /// Inbound event dropped because its router/event channel was already closed (the connection
    /// is tearing down).
    event_channel_closed: AtomicU64,
    /// Inbound event dropped by the router because the source delivery lane's mailbox was full
    /// (`LaneFull`) — capacity back-pressure. The §6.3 ② non-blocking pressure valve.
    router_lane_saturated: AtomicU64,
    /// Inbound event dropped by the router because of a store/resolve/other pipeline error (not
    /// capacity pressure). Split from `router_lane_saturated` so load and failure are not conflated.
    router_dispatch_error: AtomicU64,
    /// Inbound event dropped by first-contact admission (new-chat rate limit / oversized key) —
    /// intentional policy drops, split out so they inflate neither the failure nor the
    /// saturation counters.
    router_admission_denied: AtomicU64,
}

impl OverloadCounters {
    /// Record one event-channel-saturated drop; returns the new running total for that counter.
    pub fn record_event_channel_saturated(&self) -> u64 {
        self.event_channel_saturated.fetch_add(1, Ordering::Relaxed) + 1
    }

    /// Record one event-channel-closed drop; returns the new running total for that counter.
    pub fn record_event_channel_closed(&self) -> u64 {
        self.event_channel_closed.fetch_add(1, Ordering::Relaxed) + 1
    }

    /// Record one router drop, attributing it to the right counter by [`RouterDropReason`]; returns
    /// the new running total for that counter.
    pub fn record_router_drop(&self, reason: RouterDropReason) -> u64 {
        match reason {
            RouterDropReason::LaneSaturated => {
                self.router_lane_saturated.fetch_add(1, Ordering::Relaxed) + 1
            }
            RouterDropReason::AdmissionDenied => {
                self.router_admission_denied.fetch_add(1, Ordering::Relaxed) + 1
            }
            RouterDropReason::Other => {
                self.router_dispatch_error.fetch_add(1, Ordering::Relaxed) + 1
            }
        }
    }

    /// A point-in-time copy of every counter for inspection (tests / metrics).
    pub fn snapshot(&self) -> OverloadCountersSnapshot {
        OverloadCountersSnapshot {
            event_channel_saturated: self.event_channel_saturated.load(Ordering::Relaxed),
            event_channel_closed: self.event_channel_closed.load(Ordering::Relaxed),
            router_lane_saturated: self.router_lane_saturated.load(Ordering::Relaxed),
            router_dispatch_error: self.router_dispatch_error.load(Ordering::Relaxed),
            router_admission_denied: self.router_admission_denied.load(Ordering::Relaxed),
        }
    }
}

/// Plain, copyable snapshot of [`OverloadCounters`]. `Serialize` so a read-only HTTP status
/// endpoint can expose the running drop totals as JSON for production scraping.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, serde::Serialize)]
pub struct OverloadCountersSnapshot {
    pub event_channel_saturated: u64,
    pub event_channel_closed: u64,
    pub router_lane_saturated: u64,
    pub router_dispatch_error: u64,
    pub router_admission_denied: u64,
}

#[cfg(test)]
mod tests {
    use super::{OverloadCounters, RouterDropReason};

    #[test]
    fn records_return_running_totals_per_counter() {
        let counters = OverloadCounters::default();

        assert_eq!(counters.record_event_channel_saturated(), 1);
        assert_eq!(counters.record_event_channel_saturated(), 2);
        assert_eq!(counters.record_event_channel_closed(), 1);
        // Lane-saturation and other dispatch errors accrue to distinct counters.
        assert_eq!(
            counters.record_router_drop(RouterDropReason::LaneSaturated),
            1
        );
        assert_eq!(
            counters.record_router_drop(RouterDropReason::LaneSaturated),
            2
        );
        assert_eq!(counters.record_router_drop(RouterDropReason::Other), 1);

        let snapshot = counters.snapshot();
        assert_eq!(snapshot.event_channel_saturated, 2);
        assert_eq!(snapshot.event_channel_closed, 1);
        assert_eq!(snapshot.router_lane_saturated, 2);
        assert_eq!(snapshot.router_dispatch_error, 1);
    }
}
