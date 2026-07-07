use std::future::Future;
use std::time::Duration;

use grammers_client::InvocationError;
use grammers_client::sender::RpcError;

/// Retries `attempt` when Telegram answers with a 420 wait (`FLOOD_WAIT`/`SLOWMODE_WAIT`) at or
/// below `max_flood_wait_secs`, sleeping the FULL server-mandated duration between attempts, up to
/// `max_flood_retries` times.
///
/// Sleeping less than the mandated value would feed the active flood with a doomed premature retry
/// (Telegram may extend the penalty), so a wait ABOVE the bound fails fast instead of being capped.
/// grammers' default `AutoSleep` policy already absorbs the first ≤60s flood inside
/// `Client::invoke`; this loop handles repeats and the 60s–`max_flood_wait_secs` band.
///
/// The two bounds are parameters rather than constants because different call sites tolerate
/// different stalls: a user-facing message send keeps the message path's 300s/3 bound, while the
/// background, fully idempotent, latency-insensitive custom-emoji sticker path (whose sticker-set
/// RPCs are throttled far harder than `sendMessage`) tolerates a larger bound. There is exactly one
/// flood policy in the codebase — this function — so the two paths cannot drift.
pub(crate) async fn invoke_with_flood_wait<T, F, Fut>(
    op: &str,
    context: &str,
    max_flood_wait_secs: u32,
    max_flood_retries: u32,
    mut attempt: F,
) -> Result<T, InvocationError>
where
    F: FnMut() -> Fut,
    Fut: Future<Output = Result<T, InvocationError>>,
{
    let mut retries = 0u32;
    loop {
        match attempt().await {
            Ok(value) => return Ok(value),
            Err(InvocationError::Rpc(ref rpc))
                if rpc.code == 420
                    && rpc.value.is_some_and(|secs| secs <= max_flood_wait_secs)
                    && retries < max_flood_retries =>
            {
                let wait_secs = u64::from(rpc.value.unwrap_or(0));
                retries += 1;
                log::warn!(
                    "{op} got {} for {context}; waiting {wait_secs}s \
                     (retry {retries}/{max_flood_retries})",
                    rpc.name
                );
                // Feed the per-job flood-wait accumulator (if a timing scope is active) so the mandated
                // sleep is isolated into the timing line's `deliver.flood_wait`, not mistaken for send
                // latency. A silent no-op outside a `capture_flood_wait` scope.
                crate::services::timing::record_flood_wait_ms(wait_secs.saturating_mul(1000));
                tokio::time::sleep(Duration::from_secs(wait_secs)).await;
            }
            Err(error) => return Err(error),
        }
    }
}

/// Recovers the [`InvocationError`] grammers' `upload_stream` wraps into an `io::Error` when a
/// `upload.saveFilePart` chunk invoke fails, mapping anything else to [`InvocationError::Io`].
///
/// Every `upload_stream` call site MUST run inside [`invoke_with_flood_wait`] with its errors
/// mapped through this helper: without the recovery a chunk's 420 `FLOOD_WAIT` reaches the retry
/// loop as an opaque `Io` error and silently bypasses the single flood policy (and, on the
/// custom-emoji path, loses the `retry_after` the refresh pass's circuit breaker keys on).
pub(crate) fn recover_upload_invocation_error(error: std::io::Error) -> InvocationError {
    match error.downcast::<InvocationError>() {
        Ok(invocation) => invocation,
        Err(io_error) => InvocationError::Io(io_error),
    }
}

/// Whether a Telegram RPC error on the **send path** is a transient *pre-creation* server failure
/// that is safe to retry with a fresh `random_id`. Currently only `INTERDC_CALL_ERROR`: the front
/// DC failed its inter-DC call *before* the message was created, so a retry cannot duplicate.
/// (For `INTERDC_CALL_ERROR`, `rpc.value` is the DC number, not an error subtype — discriminate on
/// the name.)
///
/// Deliberately a STRICTER set than the inbound-stream predicate (`is_retryable_stream_error` in
/// `grammers.rs`): a send must NEVER retry `Io`/`Transport`/`Dropped` or the timeout family
/// (`±503`/`*_TIMEOUT`). Those are *post-hand-off ambiguous* — the message may already exist — and
/// grammers' high-level `send_message` mints a new `random_id` per attempt, so blindly retrying any
/// of them would duplicate. Keep this predicate physically separate from the stream one: folding
/// them together would let a future edit silently make sends retry an ambiguous error and start
/// duplicating.
pub(crate) fn is_transient_send_rpc(rpc: &RpcError) -> bool {
    rpc.name == "INTERDC_CALL_ERROR"
}

/// Whether a Telegram RPC error on the **send path** is *post-hand-off ambiguous*: the timeout
/// family (`±503` / `Timeout` / `*_TIMEOUT`) fires after the request was handed to the server, so
/// the message MAY already have been created. Classification-only — used to report
/// `DeliveryUnknown` instead of `DeliveryFailed` — and deliberately NEVER consulted by any retry
/// predicate: retrying an ambiguous send with a fresh `random_id` would duplicate (see
/// [`is_transient_send_rpc`], the strictly pre-creation retryable set).
pub(crate) fn is_ambiguous_send_rpc(rpc: &RpcError) -> bool {
    rpc.code == 503 || rpc.code == -503 || rpc.name == "Timeout" || rpc.name.ends_with("_TIMEOUT")
}

/// [`invoke_with_flood_wait`] plus a small bounded retry for the *pre-creation* transient server
/// failures classified by [`is_transient_send_rpc`]. The inner call still owns the single 420 flood
/// policy; this outer loop only re-drives it (after a fixed `server_backoff`) when the error
/// provably failed before the message was created — so the fresh-`random_id` retry is
/// duplicate-safe. Every other error, including the ambiguous timeout family and `Io`/`Dropped`,
/// propagates immediately.
///
/// `max_server_retries` is kept small at the call site because each server retry nests the full
/// flood policy: a 420×server interleave can otherwise compound into a multi-minute lane stall.
pub(crate) async fn invoke_with_retry<T, F, Fut>(
    op: &str,
    context: &str,
    max_flood_wait_secs: u32,
    max_flood_retries: u32,
    max_server_retries: u32,
    server_backoff: Duration,
    mut attempt: F,
) -> Result<T, InvocationError>
where
    F: FnMut() -> Fut,
    Fut: Future<Output = Result<T, InvocationError>>,
{
    let mut retries = 0u32;
    loop {
        let result = invoke_with_flood_wait(
            op,
            context,
            max_flood_wait_secs,
            max_flood_retries,
            &mut attempt,
        )
        .await;
        match result {
            Err(InvocationError::Rpc(ref rpc))
                if is_transient_send_rpc(rpc) && retries < max_server_retries =>
            {
                retries += 1;
                log::warn!(
                    "{op} got transient server error {} (code {}) for {context}; retrying after \
                     {}ms (retry {retries}/{max_server_retries})",
                    rpc.name,
                    rpc.code,
                    server_backoff.as_millis(),
                );
                tokio::time::sleep(server_backoff).await;
            }
            other => return other,
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use super::{
        invoke_with_flood_wait, invoke_with_retry, is_transient_send_rpc,
        recover_upload_invocation_error,
    };

    const TEST_MAX_FLOOD_WAIT_SECS: u32 = 300;
    const TEST_MAX_FLOOD_RETRIES: u32 = 3;
    const TEST_MAX_SERVER_RETRIES: u32 = 1;
    const TEST_SERVER_BACKOFF: std::time::Duration = std::time::Duration::from_millis(500);

    fn flood_error(wait_secs: u32) -> grammers_client::InvocationError {
        grammers_client::InvocationError::Rpc(grammers_client::sender::RpcError {
            code: 420,
            name: "FLOOD_WAIT".to_owned(),
            value: Some(wait_secs),
            caused_by: None,
        })
    }

    #[tokio::test(start_paused = true)]
    async fn sleeps_the_full_mandated_wait_then_retries() {
        let outcomes = Arc::new(Mutex::new(vec![Ok(7), Err(flood_error(90))]));
        let attempts = Arc::new(Mutex::new(0u32));

        let started = tokio::time::Instant::now();
        let result = invoke_with_flood_wait(
            "test_op",
            "chat -100",
            TEST_MAX_FLOOD_WAIT_SECS,
            TEST_MAX_FLOOD_RETRIES,
            || {
                let outcomes = outcomes.clone();
                let attempts = attempts.clone();
                async move {
                    *attempts.lock().unwrap() += 1;
                    outcomes.lock().unwrap().pop().unwrap()
                }
            },
        )
        .await;

        assert_eq!(result.unwrap(), 7);
        assert_eq!(*attempts.lock().unwrap(), 2);
        // 90s exceeds the old 60s min-cap: the full server-mandated wait must elapse.
        assert!(started.elapsed() >= std::time::Duration::from_secs(90));
    }

    #[tokio::test(start_paused = true)]
    async fn fails_fast_when_the_wait_exceeds_the_bound() {
        let attempts = Arc::new(Mutex::new(0u32));

        let started = tokio::time::Instant::now();
        let result: Result<i32, _> = invoke_with_flood_wait(
            "test_op",
            "chat -100",
            TEST_MAX_FLOOD_WAIT_SECS,
            TEST_MAX_FLOOD_RETRIES,
            || {
                let attempts = attempts.clone();
                async move {
                    *attempts.lock().unwrap() += 1;
                    Err(flood_error(TEST_MAX_FLOOD_WAIT_SECS + 1))
                }
            },
        )
        .await;

        assert!(result.is_err());
        assert_eq!(*attempts.lock().unwrap(), 1);
        assert!(started.elapsed() < std::time::Duration::from_secs(1));
    }

    #[tokio::test(start_paused = true)]
    async fn gives_up_after_the_retry_budget() {
        let attempts = Arc::new(Mutex::new(0u32));

        let result: Result<i32, _> = invoke_with_flood_wait(
            "test_op",
            "chat -100",
            TEST_MAX_FLOOD_WAIT_SECS,
            TEST_MAX_FLOOD_RETRIES,
            || {
                let attempts = attempts.clone();
                async move {
                    *attempts.lock().unwrap() += 1;
                    Err(flood_error(1))
                }
            },
        )
        .await;

        assert!(result.is_err());
        assert_eq!(*attempts.lock().unwrap(), 1 + TEST_MAX_FLOOD_RETRIES);
    }

    #[test]
    fn recover_upload_invocation_error_unwraps_a_flood_wait_intact() {
        // grammers' upload_stream wraps chunk-invoke failures as io::Error(Other, InvocationError);
        // the 420 must come back out with its mandated wait intact so the flood policy sees it.
        let wrapped = std::io::Error::other(flood_error(90));

        match recover_upload_invocation_error(wrapped) {
            grammers_client::InvocationError::Rpc(rpc) => {
                assert_eq!(rpc.code, 420);
                assert_eq!(rpc.value, Some(90));
            }
            other => panic!("expected the wrapped 420 rpc error, got {other:?}"),
        }
    }

    #[test]
    fn recover_upload_invocation_error_keeps_a_plain_io_error_as_io() {
        // A genuine stream/socket failure carries no InvocationError payload: it must map to
        // InvocationError::Io, which the flood policy passes through without retrying.
        let plain = std::io::Error::other("connection reset");

        assert!(matches!(
            recover_upload_invocation_error(plain),
            grammers_client::InvocationError::Io(_)
        ));
    }

    fn interdc_error() -> grammers_client::InvocationError {
        grammers_client::InvocationError::Rpc(grammers_client::sender::RpcError {
            code: 500,
            name: "INTERDC_CALL_ERROR".to_owned(),
            // For INTERDC the value is the DC number (here DC 4), not an error subtype.
            value: Some(4),
            caused_by: None,
        })
    }

    fn timeout_error() -> grammers_client::InvocationError {
        grammers_client::InvocationError::Rpc(grammers_client::sender::RpcError {
            code: -503,
            name: "Timeout".to_owned(),
            value: None,
            caused_by: None,
        })
    }

    fn bad_request_error() -> grammers_client::InvocationError {
        grammers_client::InvocationError::Rpc(grammers_client::sender::RpcError {
            code: 400,
            name: "PEER_ID_INVALID".to_owned(),
            value: None,
            caused_by: None,
        })
    }

    #[tokio::test(start_paused = true)]
    async fn retries_interdc_then_succeeds() {
        let outcomes = Arc::new(Mutex::new(vec![Ok(7), Err(interdc_error())]));
        let attempts = Arc::new(Mutex::new(0u32));

        let result = invoke_with_retry(
            "test_op",
            "chat -100",
            TEST_MAX_FLOOD_WAIT_SECS,
            TEST_MAX_FLOOD_RETRIES,
            TEST_MAX_SERVER_RETRIES,
            TEST_SERVER_BACKOFF,
            || {
                let outcomes = outcomes.clone();
                let attempts = attempts.clone();
                async move {
                    *attempts.lock().unwrap() += 1;
                    outcomes.lock().unwrap().pop().unwrap()
                }
            },
        )
        .await;

        assert_eq!(result.unwrap(), 7);
        assert_eq!(*attempts.lock().unwrap(), 2);
    }

    #[tokio::test(start_paused = true)]
    async fn interdc_exhausts_budget_and_stays_transient() {
        let attempts = Arc::new(Mutex::new(0u32));

        let result: Result<i32, _> = invoke_with_retry(
            "test_op",
            "chat -100",
            TEST_MAX_FLOOD_WAIT_SECS,
            TEST_MAX_FLOOD_RETRIES,
            TEST_MAX_SERVER_RETRIES,
            TEST_SERVER_BACKOFF,
            || {
                let attempts = attempts.clone();
                async move {
                    *attempts.lock().unwrap() += 1;
                    Err(interdc_error())
                }
            },
        )
        .await;

        // 1 initial attempt + MAX_SERVER_RETRIES.
        assert_eq!(*attempts.lock().unwrap(), 1 + TEST_MAX_SERVER_RETRIES);
        // The surviving error is still the transient INTERDC one, so the caller maps it to
        // DeliveryUnknown (arrival uncertain), never DeliveryFailed.
        match result {
            Err(grammers_client::InvocationError::Rpc(rpc)) => assert!(is_transient_send_rpc(&rpc)),
            other => panic!("expected a transient INTERDC rpc error, got {other:?}"),
        }
    }

    #[tokio::test(start_paused = true)]
    async fn does_not_retry_bad_request() {
        let attempts = Arc::new(Mutex::new(0u32));

        let result: Result<i32, _> = invoke_with_retry(
            "test_op",
            "chat -100",
            TEST_MAX_FLOOD_WAIT_SECS,
            TEST_MAX_FLOOD_RETRIES,
            TEST_MAX_SERVER_RETRIES,
            TEST_SERVER_BACKOFF,
            || {
                let attempts = attempts.clone();
                async move {
                    *attempts.lock().unwrap() += 1;
                    Err(bad_request_error())
                }
            },
        )
        .await;

        assert!(result.is_err());
        assert_eq!(*attempts.lock().unwrap(), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn does_not_retry_timeout_family() {
        // -503 TIMEOUT is arrival-ambiguous (the message may already exist): retrying with a fresh
        // random_id would duplicate, so the send path must NOT retry it.
        let attempts = Arc::new(Mutex::new(0u32));

        let result: Result<i32, _> = invoke_with_retry(
            "test_op",
            "chat -100",
            TEST_MAX_FLOOD_WAIT_SECS,
            TEST_MAX_FLOOD_RETRIES,
            TEST_MAX_SERVER_RETRIES,
            TEST_SERVER_BACKOFF,
            || {
                let attempts = attempts.clone();
                async move {
                    *attempts.lock().unwrap() += 1;
                    Err(timeout_error())
                }
            },
        )
        .await;

        assert!(result.is_err());
        assert_eq!(*attempts.lock().unwrap(), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn does_not_retry_dropped() {
        // Io/Transport/Dropped are post-hand-off ambiguous on a send — never retried here.
        let attempts = Arc::new(Mutex::new(0u32));

        let result: Result<i32, _> = invoke_with_retry(
            "test_op",
            "chat -100",
            TEST_MAX_FLOOD_WAIT_SECS,
            TEST_MAX_FLOOD_RETRIES,
            TEST_MAX_SERVER_RETRIES,
            TEST_SERVER_BACKOFF,
            || {
                let attempts = attempts.clone();
                async move {
                    *attempts.lock().unwrap() += 1;
                    Err(grammers_client::InvocationError::Dropped)
                }
            },
        )
        .await;

        assert!(result.is_err());
        assert_eq!(*attempts.lock().unwrap(), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn flood_then_interdc_then_success_composes_budgets() {
        // The inner flood policy absorbs a 420, then the outer loop absorbs an INTERDC — the two
        // budgets compose without either being skipped.
        let outcomes = Arc::new(Mutex::new(vec![
            Ok(7),
            Err(interdc_error()),
            Err(flood_error(30)),
        ]));
        let attempts = Arc::new(Mutex::new(0u32));

        let started = tokio::time::Instant::now();
        let result = invoke_with_retry(
            "test_op",
            "chat -100",
            TEST_MAX_FLOOD_WAIT_SECS,
            TEST_MAX_FLOOD_RETRIES,
            TEST_MAX_SERVER_RETRIES,
            TEST_SERVER_BACKOFF,
            || {
                let outcomes = outcomes.clone();
                let attempts = attempts.clone();
                async move {
                    *attempts.lock().unwrap() += 1;
                    outcomes.lock().unwrap().pop().unwrap()
                }
            },
        )
        .await;

        assert_eq!(result.unwrap(), 7);
        assert_eq!(*attempts.lock().unwrap(), 3);
        assert!(started.elapsed() >= std::time::Duration::from_secs(30) + TEST_SERVER_BACKOFF);
    }

    #[tokio::test(start_paused = true)]
    async fn backoff_is_cancellation_safe() {
        // Cancelling the future mid-backoff (e.g. lane dropped during shutdown) must be clean.
        let attempts = Arc::new(Mutex::new(0u32));

        let fut = invoke_with_retry(
            "test_op",
            "chat -100",
            TEST_MAX_FLOOD_WAIT_SECS,
            TEST_MAX_FLOOD_RETRIES,
            TEST_MAX_SERVER_RETRIES,
            TEST_SERVER_BACKOFF,
            || {
                let attempts = attempts.clone();
                async move {
                    *attempts.lock().unwrap() += 1;
                    Err::<i32, _>(interdc_error())
                }
            },
        );

        // Fire the cancellation (100ms) during the 500ms server backoff.
        let cancelled = tokio::time::timeout(std::time::Duration::from_millis(100), fut).await;
        assert!(
            cancelled.is_err(),
            "outer timeout should fire during the backoff sleep"
        );
        assert_eq!(*attempts.lock().unwrap(), 1);
    }
}
