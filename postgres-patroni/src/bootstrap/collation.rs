//! Collation version repair on a Patroni leader
//!
//! A text index is ordered by the collation library (glibc, ICU) that built
//! it. When the library under a volume changes (an image on a newer distro,
//! a standalone volume converted to HA), PostgreSQL records the old version
//! and warns on every connection. Refreshing the recorded version alone
//! silences the warning and keeps indexes ordered for the old library, so
//! rows can no longer be found through them (2026-08-29). The dependent
//! indexes are rebuilt first and the version refreshed only afterwards: the
//! same check and rebuild the standalone server runs (`standalone_collation`).
//!
//! Must run on the primary: REINDEX and ALTER DATABASE fail on a replica.
//! The rebuilt indexes and the refreshed pg_database.datcollversion reach
//! the replicas through WAL, so no replica acts on its own. A database whose
//! rebuild failed, or a pass cut short by a demotion, keeps its stale
//! version and is tried again on the next boot or promotion.

use super::read_credentials;
use crate::pgdata;
use crate::standalone_collation::{connect_as, repair_stale_collations, Login};
use std::fs;
use tracing::{info, warn};

/// Session advisory lock key for one repair pass at a time ("RWcr" + 1).
const PASS_LOCK_KEY: i64 = 0x5257_6372_0000_0001;

/// Rebuild what depends on a changed collation, then refresh the recorded
/// versions, in every connectable database. Does nothing when PG_VERSION
/// cannot be read (before initdb).
pub async fn refresh_collation_versions() {
    let pg_version_file = format!("{}/PG_VERSION", pgdata());
    let pg_major: u32 = match fs::read_to_string(&pg_version_file) {
        Ok(v) => v.trim().parse().unwrap_or(0),
        Err(_) => return,
    };
    if pg_major < 13 {
        return;
    }

    let login = match read_credentials() {
        Ok(c) => Login {
            user: c.superuser,
            password: c.superuser_pass,
        },
        Err(e) => {
            warn!(error = %e, "collation-refresh: could not read credentials");
            return;
        }
    };

    // The boot pass and a promotion's callback can start within seconds of
    // each other. Two passes would rebuild the same indexes at once, and
    // one would drop the unfinished copy the other is still building. The
    // lock lasts as long as this connection.
    let pass = match connect_as(&login, "postgres").await {
        Ok(client) => client,
        Err(e) => {
            warn!(error = %e, "collation-refresh: could not connect; will retry on the next boot or promotion");
            return;
        }
    };
    match pass
        .query_one("SELECT pg_try_advisory_lock($1)", &[&PASS_LOCK_KEY])
        .await
    {
        Ok(row) if row.get::<_, bool>(0) => {}
        Ok(_) => {
            info!("collation-refresh: another pass is already running on this server; leaving it to that one");
            return;
        }
        Err(e) => {
            warn!(error = %e, "collation-refresh: could not take the pass lock; will retry on the next boot or promotion");
            return;
        }
    }

    repair_stale_collations(&login, pg_major, None).await;
    drop(pass);
}
