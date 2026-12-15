//! HAProxy configuration from environment variables

use anyhow::{Context, Result};
use common::ConfigExt;

/// Configuration for HAProxy
pub struct Config {
    pub postgres_nodes: String,
    pub max_conn: String,
    pub timeout_connect: String,
    pub timeout_client: String,
    pub timeout_server: String,
    pub timeout_check: String,
    pub check_interval: String,
    pub check_fastinter: String,
    pub check_downinter: String,
    /// Override the health check port from POSTGRES_NODES.
    /// If set, uses this port instead of the patroni port from POSTGRES_NODES.
    /// Set to 8009 to use the direct health server instead of Patroni API.
    pub health_port_override: Option<u16>,
    /// How many seconds behind a replica may be and still be preferred for
    /// new read connections on port 5433. `None` prefers none.
    pub replica_max_lag_seconds: Option<u32>,
    /// Basic-auth account for the stats page when reached over the network.
    /// Loopback (the local monitor and the container healthcheck) never
    /// authenticates. `None` means no credential is available, and remote
    /// access to the stats page is denied outright.
    pub stats_auth: Option<StatsAuth>,
    /// User name the sli probe presents in its StartupMessage. Only the name:
    /// the probe never sends a password, it stops at the server's
    /// authentication request.
    pub probe_user: String,
    /// What spreads this replica's probes inside the 10-second slot.
    pub replica_identity: String,
}

/// The name the sli probe presents: `PGUSER` when set, else `postgres`.
pub(crate) fn resolve_probe_user(pg_user: Option<String>) -> String {
    pg_user
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| "postgres".to_string())
}

/// Credential guarding the stats page for non-loopback clients.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StatsAuth {
    pub user: String,
    pub password: String,
}

/// Resolve the stats credential: `HAPROXY_STATS_USER` / `HAPROXY_STATS_PASSWORD`
/// when set, else the database account the proxy already carries
/// (`PGUSER` / `PGPASSWORD`). An empty password yields `None`.
pub(crate) fn resolve_stats_auth(
    stats_user: Option<String>,
    stats_password: Option<String>,
    pg_user: Option<String>,
    pg_password: Option<String>,
) -> Option<StatsAuth> {
    let non_empty = |v: Option<String>| v.filter(|s| !s.trim().is_empty());
    let password = non_empty(stats_password).or_else(|| non_empty(pg_password))?;
    let user = non_empty(stats_user)
        .or_else(|| non_empty(pg_user))
        .unwrap_or_else(|| "postgres".to_string());
    Some(StatsAuth { user, password })
}

/// The default bound on a replica's replay lag, in seconds.
pub(crate) const DEFAULT_REPLICA_MAX_LAG_SECONDS: u32 = 10;

/// The longest bound that can be asked for. A replica more than half a minute
/// behind is not serving current reads, and a bound that still preferred it
/// would hide that; `0` is the explicit way to have no bound.
pub(crate) const MAX_REPLICA_MAX_LAG_SECONDS: u32 = 30;

/// `HAPROXY_REPLICA_MAX_LAG_SECONDS`: unset or empty is the default, `0`
/// turns the bound off. Anything else that is not a whole number of seconds,
/// or is above the maximum, fails the start: a value that silently dropped
/// the bound would send reads to a lagging replica with nothing to show for
/// it.
pub(crate) fn parse_replica_max_lag(raw: Option<String>) -> Result<Option<u32>> {
    let Some(raw) = raw.map(|v| v.trim().to_string()).filter(|v| !v.is_empty()) else {
        return Ok(Some(DEFAULT_REPLICA_MAX_LAG_SECONDS));
    };
    let seconds = raw.parse::<u32>().context(format!(
        "HAPROXY_REPLICA_MAX_LAG_SECONDS={raw} is not a whole number of seconds (0 turns the bound off)"
    ))?;
    if seconds > MAX_REPLICA_MAX_LAG_SECONDS {
        anyhow::bail!(
            "HAPROXY_REPLICA_MAX_LAG_SECONDS={raw} is more than the maximum of {MAX_REPLICA_MAX_LAG_SECONDS} seconds (0 turns the bound off)"
        );
    }
    Ok((seconds > 0).then_some(seconds))
}

impl Config {
    /// Load configuration from environment variables
    pub fn from_env() -> Result<Self> {
        let postgres_nodes = String::env_required("POSTGRES_NODES").context(
            "POSTGRES_NODES is required.\n\
             Format: hostname:pgport:patroniport,hostname:pgport:patroniport,...\n\
             Example: postgres-1.railway.internal:5432:8008,postgres-2.railway.internal:5432:8008",
        )?;

        Ok(Self {
            postgres_nodes,
            max_conn: String::env_or("HAPROXY_MAX_CONN", "1000"),
            timeout_connect: String::env_or("HAPROXY_TIMEOUT_CONNECT", "10s"),
            timeout_client: String::env_or("HAPROXY_TIMEOUT_CLIENT", "30m"),
            timeout_server: String::env_or("HAPROXY_TIMEOUT_SERVER", "30m"),
            timeout_check: String::env_or("HAPROXY_TIMEOUT_CHECK", "3s"),
            check_interval: String::env_or("HAPROXY_CHECK_INTERVAL", "3s"),
            check_fastinter: String::env_or("HAPROXY_CHECK_FASTINTER", "500ms"),
            check_downinter: String::env_or("HAPROXY_CHECK_DOWNINTER", "500ms"),
            health_port_override: match std::env::var("HAPROXY_HEALTH_PORT") {
                // The override exists because of "Patroni REST API blocking
                // issues" — a typo'd value silently dropping it would point
                // every health check at the Patroni port the override was
                // created to avoid. Fail loud on a malformed value instead.
                Ok(raw) => Some(
                    raw.parse::<u16>()
                        .context(format!("HAPROXY_HEALTH_PORT={raw} is not a valid port"))?,
                ),
                Err(_) => None,
            },
            replica_max_lag_seconds: parse_replica_max_lag(
                std::env::var("HAPROXY_REPLICA_MAX_LAG_SECONDS").ok(),
            )?,
            stats_auth: resolve_stats_auth(
                std::env::var("HAPROXY_STATS_USER").ok(),
                std::env::var("HAPROXY_STATS_PASSWORD").ok(),
                std::env::var("PGUSER").ok(),
                std::env::var("PGPASSWORD").ok(),
            ),
            probe_user: resolve_probe_user(std::env::var("PGUSER").ok()),
            replica_identity: std::env::var("RAILWAY_REPLICA_ID")
                .or_else(|_| std::env::var("HOSTNAME"))
                .unwrap_or_default(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn replica_max_lag_defaults_and_can_be_turned_off() {
        assert_eq!(parse_replica_max_lag(None).unwrap(), Some(10));
        assert_eq!(parse_replica_max_lag(Some("  ".into())).unwrap(), Some(10));
        assert_eq!(parse_replica_max_lag(Some("5".into())).unwrap(), Some(5));
        assert_eq!(parse_replica_max_lag(Some("30".into())).unwrap(), Some(30));
        assert_eq!(parse_replica_max_lag(Some("0".into())).unwrap(), None);
    }

    #[test]
    fn a_malformed_replica_max_lag_fails_the_start() {
        for raw in ["10s", "-1", "1.5", "ten", "31", "600"] {
            assert!(parse_replica_max_lag(Some(raw.into())).is_err(), "{raw}");
        }
    }

    fn s(v: &str) -> Option<String> {
        Some(v.to_string())
    }

    #[test]
    fn stats_auth_prefers_explicit_over_database_account() {
        let auth = resolve_stats_auth(s("ops"), s("secret"), s("railway"), s("dbpass")).unwrap();
        assert_eq!(
            auth,
            StatsAuth {
                user: "ops".into(),
                password: "secret".into()
            }
        );
    }

    #[test]
    fn stats_auth_falls_back_to_database_account() {
        let auth = resolve_stats_auth(None, None, s("railway"), s("dbpass")).unwrap();
        assert_eq!(
            auth,
            StatsAuth {
                user: "railway".into(),
                password: "dbpass".into()
            }
        );
    }

    #[test]
    fn stats_auth_defaults_user_when_only_password_is_known() {
        let auth = resolve_stats_auth(None, s("secret"), None, None).unwrap();
        assert_eq!(auth.user, "postgres");
    }

    #[test]
    fn probe_user_is_pguser_or_postgres() {
        assert_eq!(resolve_probe_user(s("railway")), "railway");
        assert_eq!(resolve_probe_user(s(" ")), "postgres");
        assert_eq!(resolve_probe_user(None), "postgres");
    }

    #[test]
    fn stats_auth_is_none_without_a_password() {
        assert!(resolve_stats_auth(s("ops"), None, s("railway"), None).is_none());
        assert!(resolve_stats_auth(None, s("  "), None, s("")).is_none());
    }
}
