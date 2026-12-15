//! HTTP route handlers for health checks

use super::config::HealthServerConfig;
use super::postgres::{check_patroni_role, is_in_recovery, recovery, Recovery, ReplayHistory};
use axum::{
    extract::{Query, State},
    http::StatusCode,
    response::IntoResponse,
    routing::{get, post},
    Router,
};
use std::collections::HashMap;
use std::sync::{Mutex, OnceLock, PoisonError};
use std::time::{Duration, Instant};
use tracing::debug;

/// The `/replica` parameter that bounds how stale a replica may be. Its own
/// name, not Patroni's `lag` (which counts bytes and answers 503): a check
/// aimed at Patroni's API by mistake must not read this as ten bytes.
pub const MAX_REPLAY_LAG_PARAM: &str = "max_replay_lag_seconds";

/// What this node's PostgreSQL had received and when, fed by every `/replica`
/// check. One per process, as there is one PostgreSQL per process.
fn replay_history() -> &'static Mutex<ReplayHistory> {
    static HISTORY: OnceLock<Mutex<ReplayHistory>> = OnceLock::new();
    HISTORY.get_or_init(Mutex::default)
}

/// Create the router with all health check endpoints
pub fn create_router(config: HealthServerConfig) -> Router {
    Router::new()
        .route("/primary", get(primary_handler))
        .route("/replica", get(replica_handler))
        .route("/health", get(health_handler))
        .route("/credentials/rotate", post(super::credentials::rotate))
        .with_state(config)
}

/// Handler for /primary endpoint
///
/// Returns 200 if this node is the primary (pg_is_in_recovery() = false)
/// Returns 503 if this node is a replica or unreachable
/// Falls back to Patroni API if PostgreSQL is unreachable
///
/// The whole check (including the Patroni fallback) is bounded by
/// check_timeout_ms. Without this, is_in_recovery's connect + check_patroni_role's
/// request each carry their own timeout, and since they run sequentially in
/// the fallback path, their worst cases stack -- easily exceeding HAProxy's
/// own timeout_check (default 3s) and turning an otherwise-healthy primary
/// into a Layer7 timeout / "no leader" flap on HAProxy's side.
async fn primary_handler(State(config): State<HealthServerConfig>) -> impl IntoResponse {
    let budget = Duration::from_millis(config.check_timeout_ms);
    match tokio::time::timeout(budget, primary_check(&config)).await {
        Ok(result) => result,
        Err(_) => {
            debug!(
                timeout_ms = config.check_timeout_ms,
                "Primary check: TIMEOUT (exceeded check budget)"
            );
            (StatusCode::SERVICE_UNAVAILABLE, "timeout")
        }
    }
}

async fn primary_check(config: &HealthServerConfig) -> (StatusCode, &'static str) {
    match is_in_recovery(config).await {
        Ok(false) => {
            debug!("Primary check: OK (not in recovery)");
            (StatusCode::OK, "primary")
        }
        Ok(true) => {
            debug!("Primary check: FAIL (in recovery)");
            (StatusCode::SERVICE_UNAVAILABLE, "replica")
        }
        Err(e) => {
            debug!(error = %e, "Primary check: PostgreSQL unreachable, falling back to Patroni");
            match check_patroni_role(config, "primary").await {
                Ok(true) => {
                    debug!("Primary check: OK (via Patroni fallback)");
                    (StatusCode::OK, "primary")
                }
                Ok(false) => {
                    debug!("Primary check: FAIL (via Patroni fallback)");
                    (StatusCode::SERVICE_UNAVAILABLE, "replica")
                }
                Err(e) => {
                    debug!(error = %e, "Primary check: FAIL (Patroni also unreachable)");
                    (StatusCode::SERVICE_UNAVAILABLE, "error")
                }
            }
        }
    }
}

/// Handler for /replica endpoint
///
/// Returns 200 if this node is a replica (pg_is_in_recovery() = true)
/// Returns 503 if this node is the primary or unreachable
/// Falls back to Patroni API if PostgreSQL is unreachable
///
/// With `?max_replay_lag_seconds=N`, a replica that has still not replayed
/// WAL it received N seconds ago answers 404. HAProxy reads a 404 as "send no
/// new connection here, keep the open ones" (`http-check disable-on-404`),
/// where a 503 marks the server down and shuts its sessions: a report whose
/// own long query is what holds replay back must not be cut for it. Without
/// the parameter, or with one that is not a number, nothing is bounded, so a
/// proxy that never asks sees the answers it always saw.
///
/// What is bounded is replay against receipt. A replica cut off from a live
/// primary has replayed all it received and reads as current.
///
/// See primary_handler's doc comment for why this is wrapped in check_timeout_ms.
async fn replica_handler(
    State(config): State<HealthServerConfig>,
    Query(params): Query<HashMap<String, String>>,
) -> impl IntoResponse {
    let max_lag = params
        .get(MAX_REPLAY_LAG_PARAM)
        .and_then(|raw| raw.parse::<f64>().ok())
        .filter(|seconds| seconds.is_finite() && *seconds > 0.0)
        .map(Duration::from_secs_f64);
    let budget = Duration::from_millis(config.check_timeout_ms);
    match tokio::time::timeout(budget, replica_check(&config, max_lag)).await {
        Ok(result) => result,
        Err(_) => {
            debug!(
                timeout_ms = config.check_timeout_ms,
                "Replica check: TIMEOUT (exceeded check budget)"
            );
            (StatusCode::SERVICE_UNAVAILABLE, "timeout")
        }
    }
}

/// What `/replica` answers for one look at PostgreSQL, which also goes into
/// the history. A replica whose lag cannot be told yet (no sample as old as
/// the bound, or no streaming since it started) is let through: refusing it
/// would take a freshly started replica out for no measured reason.
fn replica_answer(
    history: &mut ReplayHistory,
    now: Instant,
    state: Recovery,
    max_lag: Option<Duration>,
) -> (StatusCode, &'static str) {
    if !state.in_recovery {
        // What a primary received before it was promoted says nothing about
        // the replica it may become again.
        history.clear();
        return (StatusCode::SERVICE_UNAVAILABLE, "primary");
    }
    let lagging = match (max_lag, state.replayed) {
        (Some(bound), Some(replayed)) => history.behind_by_more_than(now, bound, replayed),
        _ => false,
    };
    if let Some(received) = state.received {
        history.observe(now, received);
    }
    if lagging {
        (StatusCode::NOT_FOUND, "lagging")
    } else {
        (StatusCode::OK, "replica")
    }
}

async fn replica_check(
    config: &HealthServerConfig,
    max_lag: Option<Duration>,
) -> (StatusCode, &'static str) {
    match recovery(config).await {
        Ok(state) => {
            let answer = {
                let mut history = replay_history()
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner);
                replica_answer(&mut history, Instant::now(), state, max_lag)
            };
            debug!(
                in_recovery = state.in_recovery,
                received = ?state.received,
                replayed = ?state.replayed,
                max_lag = ?max_lag,
                answer = answer.1,
                "Replica check"
            );
            answer
        }
        Err(e) => {
            debug!(error = %e, "Replica check: PostgreSQL unreachable, falling back to Patroni");
            match check_patroni_role(config, "replica").await {
                Ok(true) => {
                    debug!("Replica check: OK (via Patroni fallback)");
                    (StatusCode::OK, "replica")
                }
                Ok(false) => {
                    debug!("Replica check: FAIL (via Patroni fallback)");
                    (StatusCode::SERVICE_UNAVAILABLE, "primary")
                }
                Err(e) => {
                    debug!(error = %e, "Replica check: FAIL (Patroni also unreachable)");
                    (StatusCode::SERVICE_UNAVAILABLE, "error")
                }
            }
        }
    }
}

/// Handler for /health endpoint
///
/// Returns 200 if PostgreSQL is reachable
/// Returns 503 if unreachable (no Patroni fallback - we want actual PG health)
async fn health_handler(State(config): State<HealthServerConfig>) -> impl IntoResponse {
    let budget = Duration::from_millis(config.check_timeout_ms);
    match tokio::time::timeout(budget, health_check(&config)).await {
        Ok(result) => result,
        Err(_) => {
            debug!(
                timeout_ms = config.check_timeout_ms,
                "Health check: TIMEOUT (exceeded check budget)"
            );
            (StatusCode::SERVICE_UNAVAILABLE, "timeout")
        }
    }
}

async fn health_check(config: &HealthServerConfig) -> (StatusCode, &'static str) {
    match is_in_recovery(config).await {
        Ok(in_recovery) => {
            let role = if in_recovery { "replica" } else { "primary" };
            debug!(role, "Health check: OK");
            (StatusCode::OK, role)
        }
        Err(e) => {
            debug!(error = %e, "Health check: FAIL");
            (StatusCode::SERVICE_UNAVAILABLE, "error")
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const BOUND: Option<Duration> = Some(Duration::from_secs(10));

    fn replica(received: u64, replayed: u64) -> Recovery {
        Recovery {
            in_recovery: true,
            received: Some(received),
            replayed: Some(replayed),
        }
    }

    fn at(t0: Instant, secs: u64) -> Instant {
        t0 + Duration::from_secs(secs)
    }

    #[test]
    fn a_replica_that_keeps_up_is_served() {
        let t0 = Instant::now();
        let mut history = ReplayHistory::default();
        for s in (0..60).step_by(3) {
            let position = 1_000 * (s + 1);
            // Always a little behind what has just arrived.
            let answer = replica_answer(
                &mut history,
                at(t0, s),
                replica(position, position - 500),
                BOUND,
            );
            assert_eq!(answer.0, StatusCode::OK, "at {s}s");
        }
    }

    #[test]
    fn a_replica_past_the_bound_takes_no_new_connection_and_keeps_its_sessions() {
        let t0 = Instant::now();
        let mut history = ReplayHistory::default();
        assert_eq!(
            replica_answer(&mut history, t0, replica(5_000, 1_000), BOUND).0,
            StatusCode::OK
        );
        assert_eq!(
            replica_answer(&mut history, at(t0, 9), replica(6_000, 1_000), BOUND).0,
            StatusCode::OK
        );
        // 404, not 503: HAProxy keeps the open sessions on a 404.
        assert_eq!(
            replica_answer(&mut history, at(t0, 12), replica(7_000, 1_000), BOUND),
            (StatusCode::NOT_FOUND, "lagging")
        );
        // Replay catches up with what had arrived by then: served again.
        assert_eq!(
            replica_answer(&mut history, at(t0, 15), replica(9_000, 6_000), BOUND).0,
            StatusCode::OK
        );
    }

    #[test]
    fn nothing_is_bounded_unless_the_proxy_asks() {
        let t0 = Instant::now();
        let mut history = ReplayHistory::default();
        replica_answer(&mut history, t0, replica(5_000, 1_000), None);
        assert_eq!(
            replica_answer(&mut history, at(t0, 3_600), replica(5_000, 1_000), None).0,
            StatusCode::OK
        );
    }

    #[test]
    fn a_replica_that_has_not_streamed_is_served() {
        let t0 = Instant::now();
        let mut history = ReplayHistory::default();
        let archive_only = Recovery {
            in_recovery: true,
            received: None,
            replayed: Some(1_000),
        };
        replica_answer(&mut history, t0, archive_only, BOUND);
        assert_eq!(
            replica_answer(&mut history, at(t0, 60), archive_only, BOUND).0,
            StatusCode::OK
        );
    }

    #[test]
    fn a_primary_is_never_a_replica_and_forgets_what_it_received() {
        let t0 = Instant::now();
        let mut history = ReplayHistory::default();
        replica_answer(&mut history, t0, replica(9_000, 1_000), BOUND);
        let primary = Recovery {
            in_recovery: false,
            received: Some(9_000),
            replayed: None,
        };
        assert_eq!(
            replica_answer(&mut history, at(t0, 5), primary, BOUND),
            (StatusCode::SERVICE_UNAVAILABLE, "primary")
        );
        assert_eq!(
            replica_answer(&mut history, at(t0, 5), primary, None).0,
            StatusCode::SERVICE_UNAVAILABLE
        );
        // Back as a replica on a shorter history: the old sample is gone.
        assert_eq!(
            replica_answer(&mut history, at(t0, 20), replica(2_000, 2_000), BOUND).0,
            StatusCode::OK
        );
        assert_eq!(
            replica_answer(&mut history, at(t0, 31), replica(2_000, 2_000), BOUND).0,
            StatusCode::OK
        );
    }
}
