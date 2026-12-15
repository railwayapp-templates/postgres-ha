//! PostgreSQL connection and queries

use super::config::HealthServerConfig;
use anyhow::{Context, Result};
use std::collections::VecDeque;
use std::time::{Duration, Instant};
use tokio_postgres::NoTls;
use tracing::debug;

/// What one look at the local PostgreSQL says about its role.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Recovery {
    /// In recovery, so a replica.
    pub in_recovery: bool,
    /// How much WAL this node has received by streaming, as a byte position.
    /// `None` on a node that has not streamed since it started.
    pub received: Option<u64>,
    /// How much WAL it has replayed. `None` outside recovery.
    pub replayed: Option<u64>,
}

/// Positions as bytes since `0/0`, so they compare and travel as plain
/// integers.
const RECOVERY_SQL: &str = "SELECT pg_is_in_recovery(), \
    (pg_last_wal_receive_lsn() - '0/0'::pg_lsn)::bigint, \
    (pg_last_wal_replay_lsn() - '0/0'::pg_lsn)::bigint";

/// How often a received position is kept, at most. Checks arrive from every
/// proxy replica for two backends; one sample a second is all the bound can
/// use.
const SAMPLE_SPACING: Duration = Duration::from_secs(1);

/// How far back received positions are kept. A bound longer than this can
/// never be measured; the proxy asks for 30 seconds at most.
pub const HISTORY_RETENTION: Duration = Duration::from_secs(15 * 60);

/// What this replica had received, and when, over the last minutes.
///
/// The replay lag that matters to a reader is "how old is the newest WAL this
/// replica received and has still not applied". The age of the last replayed
/// commit does not say that: on a quiet primary it is hours, and a single
/// write that has just arrived makes a current replica read as hours behind
/// until it is applied. Remembering when each position arrived does: a
/// replica is more than N seconds behind exactly when it has not yet replayed
/// what it had already received N seconds ago.
#[derive(Debug, Default)]
pub struct ReplayHistory {
    samples: VecDeque<(Instant, u64)>,
}

impl ReplayHistory {
    pub fn observe(&mut self, now: Instant, received: u64) {
        if let Some((at, _)) = self.samples.back() {
            if now.duration_since(*at) < SAMPLE_SPACING {
                return;
            }
        }
        self.samples.push_back((now, received));
        while let Some((at, _)) = self.samples.front() {
            if now.duration_since(*at) <= HISTORY_RETENTION {
                break;
            }
            self.samples.pop_front();
        }
    }

    /// True when WAL received at least `bound` ago is still not replayed.
    /// Only the newest sample that old is asked: an older one can describe
    /// WAL this node no longer has (a rewind), and would hold a current
    /// replica out for as long as it is kept. With no sample that old yet
    /// (the server has just started) nothing is known and the answer is no.
    pub fn behind_by_more_than(&self, now: Instant, bound: Duration, replayed: u64) -> bool {
        self.samples
            .iter()
            .rev()
            .find(|(at, _)| now.duration_since(*at) >= bound)
            .is_some_and(|(_, received)| replayed < *received)
    }

    pub fn clear(&mut self) {
        self.samples.clear();
    }
}

/// Check if PostgreSQL is in recovery mode (i.e., is a replica)
///
/// Returns:
/// - Ok(true) if in recovery (replica)
/// - Ok(false) if not in recovery (primary)
/// - Err if unable to connect or query
pub async fn is_in_recovery(config: &HealthServerConfig) -> Result<bool> {
    Ok(recovery(config).await?.in_recovery)
}

/// The role of the local PostgreSQL and, on a replica, its WAL positions: one
/// connection and one statement, so bounding the lag costs a check nothing.
pub async fn recovery(config: &HealthServerConfig) -> Result<Recovery> {
    // This runs on every HAProxy poll (as often as every 500ms once
    // `fastinter` kicks in), and its failure is what triggers the
    // Patroni/etcd fallback below, which shares the same overall
    // check_timeout_ms budget (see routes.rs). Reserve half that budget for
    // the connect attempt so a slow-to-fail connect can't starve the
    // fallback of its own turn -- derived from config rather than a fixed
    // constant so tuning HEALTH_CHECK_TIMEOUT_MS actually changes this too.
    //
    // Wrapped in tokio::time::timeout rather than libpq's connect_timeout=
    // connparam: that's whole-seconds-only and explicitly documented as
    // unreliable under 2s, too coarse for a sub-second budget.
    let stage_budget = Duration::from_millis(config.check_timeout_ms / 2);

    let password = crate::patroni::read_credential_pin(&crate::paths::pgdata())
        .map(|p| p.app_pass)
        .unwrap_or_else(|| config.pg_password.clone());
    let mut options = tokio_postgres::Config::new();
    options
        .host("localhost")
        .port(config.pg_port)
        .user(&config.pg_user)
        .password(&password)
        .dbname(&config.pg_database);
    let (client, connection) = tokio::time::timeout(stage_budget, async {
        match options.connect(NoTls).await {
            Ok(connection) => Ok(connection),
            Err(original) => {
                if let Some(pending) = super::credentials::pending_password(&crate::paths::pgdata())
                {
                    options.password(pending);
                    options.connect(NoTls).await
                } else {
                    Err(original)
                }
            }
        }
    })
    .await
    .context("Timed out connecting to PostgreSQL")?
    .context("Failed to connect to PostgreSQL")?;

    // The connection future handles network I/O and must be running for
    // the client to work. It completes when the client is dropped.
    tokio::spawn(async move {
        if let Err(e) = connection.await {
            debug!(error = %e, "PostgreSQL connection closed");
        }
    });

    let row = client
        .query_one(RECOVERY_SQL, &[])
        .await
        .context("Failed to execute pg_is_in_recovery()")?;

    let position = |column: usize| {
        row.get::<_, Option<i64>>(column)
            .and_then(|bytes| u64::try_from(bytes).ok())
    };
    Ok(Recovery {
        in_recovery: row.get(0),
        received: position(1),
        replayed: position(2),
    })
}

/// Fallback: check role via local Patroni REST API
///
/// Patroni knows the cluster state from etcd, so we just ask it.
/// Returns Ok(true) if the endpoint returns 200, Ok(false) otherwise.
pub async fn check_patroni_role(config: &HealthServerConfig, role: &str) -> Result<bool> {
    let url = format!("http://localhost:{}/{}", config.patroni_port, role);

    // Patroni's own answer is gated on its DCS (etcd) state, so this request
    // can legitimately block for as long as etcd is slow to respond to
    // Patroni's internal loop. Keep this short -- same reasoning as
    // is_in_recovery's stage_budget above (and derived from config the same
    // way), it shares the outer check_timeout_ms budget with the
    // already-failed direct check that ran before it.
    let client = reqwest::Client::builder()
        .timeout(Duration::from_millis(config.check_timeout_ms / 2))
        .build()
        .context("Failed to create HTTP client")?;

    let response = client
        .get(&url)
        .send()
        .await
        .context("Failed to connect to Patroni")?;

    Ok(response.status().is_success())
}

#[cfg(test)]
mod replay_history_tests {
    use super::*;

    fn secs(n: u64) -> Duration {
        Duration::from_secs(n)
    }

    #[test]
    fn a_write_that_has_just_arrived_is_not_lag() {
        // Quiet for a minute, then WAL arrives and is not applied yet: the
        // replica is behind by the moment it takes to replay, not by a minute.
        let t0 = Instant::now();
        let mut history = ReplayHistory::default();
        for s in (0..60).step_by(3) {
            history.observe(t0 + secs(s), 1_000);
        }
        history.observe(t0 + secs(60), 5_000);
        assert!(!history.behind_by_more_than(t0 + secs(60), secs(10), 1_000));
    }

    #[test]
    fn wal_received_longer_ago_than_the_bound_and_not_replayed_is_lag() {
        let t0 = Instant::now();
        let mut history = ReplayHistory::default();
        history.observe(t0, 1_000);
        history.observe(t0 + secs(3), 5_000);
        history.observe(t0 + secs(6), 6_000);
        // 9s later replay still sits at 1_000, and 5_000 arrived 9s before.
        assert!(!history.behind_by_more_than(t0 + secs(12), secs(10), 4_999));
        assert!(history.behind_by_more_than(t0 + secs(13), secs(10), 4_999));
        // Replayed up to what had arrived by then: within the bound, however
        // much has arrived since.
        assert!(!history.behind_by_more_than(t0 + secs(13), secs(10), 5_000));
    }

    #[test]
    fn nothing_is_known_before_a_sample_is_as_old_as_the_bound() {
        let t0 = Instant::now();
        let mut history = ReplayHistory::default();
        assert!(!history.behind_by_more_than(t0, secs(10), 0));
        history.observe(t0, 9_000);
        assert!(!history.behind_by_more_than(t0 + secs(9), secs(10), 0));
        assert!(history.behind_by_more_than(t0 + secs(10), secs(10), 0));
    }

    #[test]
    fn only_the_newest_old_enough_sample_is_asked() {
        // After a rewind the node replays a shorter history than it once
        // received. The stale sample stops mattering as soon as a newer one
        // is as old as the bound.
        let t0 = Instant::now();
        let mut history = ReplayHistory::default();
        history.observe(t0, 9_000);
        history.observe(t0 + secs(5), 2_000);
        assert!(history.behind_by_more_than(t0 + secs(12), secs(10), 2_000));
        assert!(!history.behind_by_more_than(t0 + secs(15), secs(10), 2_000));
    }

    #[test]
    fn samples_are_spaced_and_old_ones_dropped() {
        let t0 = Instant::now();
        let mut history = ReplayHistory::default();
        for ms in (0..5_000).step_by(100) {
            history.observe(t0 + Duration::from_millis(ms), ms);
        }
        assert_eq!(history.samples.len(), 5);
        history.observe(t0 + HISTORY_RETENTION + secs(10), 1);
        assert_eq!(history.samples.len(), 1);
    }
}
