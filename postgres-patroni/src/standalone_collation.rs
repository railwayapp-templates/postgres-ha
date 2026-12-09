//! Collation-version repair, as the standalone Postgres image does it. The
//! standalone server runs it on every boot; a Patroni leader runs the same
//! check and rebuild through `bootstrap::refresh_collation_versions`.
//!
//! A text index is ordered by the collation library (glibc, ICU) that built
//! it. When the library under a live volume changes (an image rebuild on a
//! newer distro), PostgreSQL records the old version and warns, and rows can
//! become unfindable through their indexes. Refreshing the recorded version
//! WITHOUT rebuilding those indexes silences the warning and keeps the
//! corruption (2026-08-29). So, on every boot, once the server accepts
//! connections and is not in recovery:
//!
//! 1. compare each database's recorded versions with the library's;
//! 2. if any differ, rebuild every index that depends on a changed collation
//!    (CONCURRENTLY; plainly for an exclusion-constraint index, which
//!    CONCURRENTLY refuses);
//! 3. only then refresh the recorded versions. A database whose rebuild
//!    failed keeps its stale stamps and is retried on the next boot.
//!
//! Runs in-process (tokio-postgres over the local socket): the supervisor
//! reaps every child with waitpid(-1), so a psql child's exit status would
//! be stolen.

use crate::major_upgrade::marker_flag;
use crate::standalone_post_upgrade;
use std::path::Path;
use std::time::{Duration, Instant};
use tokio_postgres::{Client, NoTls};
use tracing::info;

const PREFIX: &str = "collation-refresh";
const SOCKET_DIR: &str = "/var/run/postgresql";

/// The superuser the repair connects as, over the local socket.
pub struct Login {
    pub user: String,
    /// Empty when the socket asks for none.
    pub password: String,
}

impl Login {
    /// The standalone server's superuser, from the service's variables.
    pub(crate) fn from_env() -> Self {
        Login {
            user: std::env::var("POSTGRES_USER").unwrap_or_else(|_| "postgres".to_string()),
            password: std::env::var("POSTGRES_PASSWORD")
                .or_else(|_| std::env::var("PGPASSWORD"))
                .unwrap_or_default(),
        }
    }
}

/// Connect as the standalone server's superuser.
pub(crate) async fn connect(db: &str) -> anyhow::Result<Client> {
    connect_as(&Login::from_env(), db).await
}

pub(crate) async fn connect_as(login: &Login, db: &str) -> anyhow::Result<Client> {
    connect_named(login, db, "postgres-wrapper collation-refresh").await
}

/// `connect_as`, under the application name the caller shows in
/// `pg_stat_activity`.
pub(crate) async fn connect_named(
    login: &Login,
    db: &str,
    application_name: &str,
) -> anyhow::Result<Client> {
    let mut config = tokio_postgres::Config::new();
    config
        .host(SOCKET_DIR)
        .port(5432)
        .user(&login.user)
        .dbname(db)
        .application_name(application_name)
        .connect_timeout(Duration::from_secs(5));
    if !login.password.is_empty() {
        config.password(&login.password);
    }
    let (client, connection) = config.connect(NoTls).await?;
    tokio::spawn(async move {
        let _ = connection.await;
    });
    Ok(client)
}

/// The query listing a database's indexes that depend on a suspect
/// collation, as `"<1 if exclusion constraint, else 0> <schema>.<index>"`.
/// The standalone image's query, verbatim in substance: a suspect collation
/// is a stale named one, every predefined collation of a provider that has a
/// stale one (or of a stale default), and the default itself when it is
/// stale; dependencies come from indcollation (key columns), pg_depend
/// (predicates, expressions) and, because PostgreSQL records no pg_depend
/// edge to the pinned default collation, every expression or partial index
/// when the default is suspect.
pub fn suspect_indexes_sql(
    baseline_unknown: bool,
    trust_predefined: bool,
    pg_major: u32,
) -> String {
    let bu = i32::from(baseline_unknown);
    let tp = i32::from(trust_predefined);
    let dflt_cte = if pg_major >= 15 {
        "SELECT datlocprovider AS p,
                (datcollversion IS NOT NULL AND datcollversion IS DISTINCT FROM pg_database_collation_actual_version(oid)) AS stale,
                (pg_database_collation_actual_version(oid) IS NOT NULL) AS versioned
         FROM pg_database WHERE datname = current_database()"
    } else {
        "SELECT 'c'::\"char\" AS p,
                (datcollate NOT IN ('C', 'POSIX') AND EXISTS (SELECT 1 FROM stale_stamped WHERE collprovider = 'c')) AS stale,
                false AS versioned
         FROM pg_database WHERE datname = current_database()"
    };
    format!(
        "WITH stale_stamped AS (
           SELECT oid, collprovider FROM pg_collation
           WHERE collversion IS NOT NULL
             AND collversion IS DISTINCT FROM pg_collation_actual_version(oid)
             AND (oid >= 16384 OR {tp} = 1)
         ), dflt AS (
           {dflt_cte}
         ), stale_providers AS (
           SELECT collprovider AS p FROM stale_stamped
           UNION SELECT p FROM dflt WHERE stale
         ), suspect AS (
           SELECT oid FROM stale_stamped
           UNION SELECT oid FROM pg_collation
             WHERE {bu} = 1 AND oid >= 16384
               AND pg_collation_actual_version(oid) IS NOT NULL
           UNION SELECT c.oid FROM pg_collation c
             WHERE c.oid < 16384 AND c.collname <> 'default'
               AND pg_collation_actual_version(c.oid) IS NOT NULL
               AND ({bu} = 1 OR c.collprovider IN (SELECT p FROM stale_providers))
           UNION SELECT c.oid FROM pg_collation c, dflt d
             WHERE c.collname = 'default'
               AND (d.stale
                    OR ({bu} = 1 AND d.versioned)
                    OR (d.versioned AND d.p IN (SELECT p FROM stale_providers)))
         ), suspect_index_oids AS (
           SELECT i.indexrelid AS oid
           FROM pg_index i,
                unnest(string_to_array(i.indcollation::text, ' ')::oid[]) u(collid)
           WHERE u.collid IN (SELECT oid FROM suspect)
           UNION
           SELECT d.objid
           FROM pg_depend d
           WHERE d.classid = 'pg_class'::regclass
             AND d.refclassid = 'pg_collation'::regclass
             AND d.refobjid IN (SELECT oid FROM suspect)
           UNION
           SELECT i.indexrelid FROM pg_index i
           WHERE (i.indexprs IS NOT NULL OR i.indpred IS NOT NULL)
             AND 100::oid IN (SELECT oid FROM suspect)
         )
         SELECT DISTINCT (EXISTS (SELECT 1 FROM pg_constraint x WHERE x.conindid = i.indexrelid AND x.contype = 'x'))::int
                || ' ' || format('%I.%I', n.nspname, c.relname)
         FROM suspect_index_oids s
         JOIN pg_index i ON i.indexrelid = s.oid
         JOIN pg_class c ON c.oid = i.indexrelid
         JOIN pg_namespace n ON n.oid = c.relnamespace
         WHERE c.relkind = 'i'
           AND n.nspname NOT IN ('pg_catalog', 'pg_toast', 'information_schema')
           AND n.nspname NOT LIKE 'pg_temp%'
           AND n.nspname NOT LIKE 'pg_toast_temp%'"
    )
}

const REFRESH_NAMED_SQL: &str = "DO $$
  DECLARE r record;
  BEGIN
    FOR r IN SELECT oid FROM pg_collation
             WHERE collversion IS NOT NULL
               AND collversion IS DISTINCT FROM pg_collation_actual_version(oid)
    LOOP
      BEGIN
        EXECUTE format('ALTER COLLATION %s REFRESH VERSION', r.oid::regcollation);
      EXCEPTION WHEN OTHERS THEN
        RAISE WARNING 'could not refresh collation %: %', r.oid::regcollation, SQLERRM;
      END;
    END LOOP;
  END $$";

const REFRESH_DEFAULT_SQL: &str =
    "DO $$ BEGIN EXECUTE format('ALTER DATABASE %I REFRESH COLLATION VERSION', current_database()); END $$";

/// The connectable databases, as the standalone server's superuser.
pub(crate) async fn databases() -> anyhow::Result<Vec<String>> {
    databases_as(&Login::from_env()).await
}

async fn databases_as(login: &Login) -> anyhow::Result<Vec<String>> {
    let client = connect_as(login, "postgres").await?;
    Ok(client
        .query(
            "SELECT datname FROM pg_database WHERE datallowconn ORDER BY datname",
            &[],
        )
        .await?
        .iter()
        .map(|r| r.get::<_, String>(0))
        .collect())
}

/// Outcome of a rebuild pass over every database.
pub struct Rebuild {
    pub reindexed: u64,
    pub failed_dbs: u64,
}

/// Rebuild every index that depends on a suspect collation, database by
/// database, and refresh a database's recorded versions only when all of
/// its rebuilds succeeded. `Err` only when the databases cannot be listed.
pub async fn reindex_stale_collation_indexes(
    login: &Login,
    prefix: &str,
    baseline_unknown: bool,
    trust_predefined: bool,
    pg_major: u32,
) -> anyhow::Result<Rebuild> {
    let mut out = Rebuild {
        reindexed: 0,
        failed_dbs: 0,
    };
    for db in databases_as(login).await? {
        let Ok(client) = connect_as(login, &db).await else {
            info!("{prefix}: {db}: collation staleness check failed; will retry on next boot");
            out.failed_dbs += 1;
            continue;
        };
        // An interrupted REINDEX CONCURRENTLY leaves an invalid _ccnew copy.
        if let Ok(rows) = client
            .query(
                "SELECT format('%I.%I', n.nspname, c.relname) FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace JOIN pg_index i ON i.indexrelid = c.oid WHERE NOT i.indisvalid AND c.relname ~ '_ccnew[0-9]*$'",
                &[],
            )
            .await
        {
            for row in rows {
                let junk: String = row.get(0);
                let _ = client
                    .batch_execute(&format!("DROP INDEX CONCURRENTLY IF EXISTS {junk}"))
                    .await;
            }
        }
        let default_stale = if pg_major >= 15 {
            match client
                .query_opt(
                    "SELECT (datcollversion IS DISTINCT FROM pg_database_collation_actual_version(oid)) FROM pg_database WHERE datname = current_database() AND datcollversion IS NOT NULL",
                    &[],
                )
                .await
            {
                Ok(row) => row.is_some_and(|r| r.get::<_, bool>(0)),
                Err(_) => {
                    info!("{prefix}: {db}: collation staleness check failed; will retry on next boot");
                    out.failed_dbs += 1;
                    continue;
                }
            }
        } else {
            false
        };
        let suspects = match client
            .query(
                &suspect_indexes_sql(baseline_unknown, trust_predefined, pg_major),
                &[],
            )
            .await
        {
            Ok(rows) => rows
                .iter()
                .map(|r| r.get::<_, String>(0))
                .collect::<Vec<_>>(),
            Err(_) => {
                info!("{prefix}: {db}: suspect-index enumeration failed; will retry on next boot");
                out.failed_dbs += 1;
                continue;
            }
        };
        let mut db_failed = false;
        for line in suspects {
            let Some((is_excl, idx)) = line.split_once(' ') else {
                continue;
            };
            let sql = if is_excl == "1" {
                info!("{prefix}: reindexing {db}.{idx} non-concurrently (exclusion constraint; collation version changed)");
                format!("REINDEX INDEX {idx}")
            } else {
                info!("{prefix}: reindexing {db}.{idx} (collation version changed)");
                format!("REINDEX INDEX CONCURRENTLY {idx}")
            };
            match client.batch_execute(&sql).await {
                Ok(()) => out.reindexed += 1,
                Err(e) => {
                    info!("{prefix}:   {db}.{idx}: reindex failed; will retry on next boot ({e})");
                    db_failed = true;
                }
            }
        }
        if db_failed {
            out.failed_dbs += 1;
            continue;
        }
        if client.batch_execute(REFRESH_NAMED_SQL).await.is_err() {
            info!("{prefix}: {db}: named collation version refresh failed (indexes are rebuilt; PostgreSQL may keep warning until ALTER COLLATION ... REFRESH VERSION is run)");
        }
        if default_stale && client.batch_execute(REFRESH_DEFAULT_SQL).await.is_err() {
            info!("{prefix}: {db}: default collation version refresh failed (indexes are rebuilt; PostgreSQL may keep warning until ALTER DATABASE ... REFRESH COLLATION VERSION is run)");
        }
    }
    Ok(out)
}

pub(crate) async fn wait_ready(login: &Login, deadline: Instant) -> bool {
    loop {
        if let Ok(client) = connect_as(login, "postgres").await {
            if let Ok(row) = client.query_one("SELECT pg_is_in_recovery()", &[]).await {
                if !row.get::<_, bool>(0) {
                    return true;
                }
            }
        }
        if Instant::now() >= deadline {
            return false;
        }
        tokio::time::sleep(Duration::from_secs(5)).await;
    }
}

/// Wait for a staged post-upgrade ANALYZE before reindexing, as the
/// standalone image does: both compete for the same I/O right after an
/// upgrade.
pub(crate) async fn wait_for_staged_analyze(prefix: &str, volume_root: &str) {
    if !marker_flag(volume_root, "needsAnalyze") {
        return;
    }
    let secs = std::env::var("POST_UPGRADE_REINDEX_WAIT_SECONDS")
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
        .unwrap_or(14400);
    let deadline = Instant::now() + Duration::from_secs(secs);
    info!("{prefix}: reindex waits for the staged statistics rebuild to finish");
    while !standalone_post_upgrade::analyze_ended() && marker_flag(volume_root, "needsAnalyze") {
        if Instant::now() >= deadline {
            info!(
                "{prefix}: staged statistics rebuild still running after {secs}s; reindex proceeds"
            );
            return;
        }
        tokio::time::sleep(Duration::from_secs(5)).await;
    }
    info!("{prefix}: staged statistics rebuild finished; reindex check starts");
}

/// The boot-time check, spawned beside the standalone server.
pub async fn refresh_after_boot(pgdata: String, volume_root: String) {
    if marker_flag(&volume_root, "needsReindex") {
        info!("{PREFIX}: deferred — the post-upgrade reindex owns collation versions until it completes");
        return;
    }
    let wait = std::env::var("COLLATION_REFRESH_WAIT_SECONDS")
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
        .unwrap_or(86400);
    let login = Login::from_env();
    if !wait_ready(&login, Instant::now() + Duration::from_secs(wait)).await {
        return;
    }
    let pg_major: u32 = std::fs::read_to_string(Path::new(&pgdata).join("PG_VERSION"))
        .ok()
        .and_then(|s| s.trim().parse().ok())
        .unwrap_or(0);
    if pg_major < 13 {
        return;
    }
    repair_stale_collations(&login, pg_major, Some(&volume_root)).await;
}

/// Compare every database's recorded collation versions with the library's
/// and, when any differ, rebuild the dependent indexes and only then refresh
/// the versions. The server must accept writes. `staged_analyze_root` is the
/// volume whose post-upgrade statistics rebuild the reindex waits for; a
/// Patroni member has none.
pub async fn repair_stale_collations(
    login: &Login,
    pg_major: u32,
    staged_analyze_root: Option<&str>,
) {
    let Ok(dbs) = databases_as(login).await else {
        info!("{PREFIX}: could not list databases; will retry on next boot");
        return;
    };
    let mut stale_dbs = 0;
    for db in dbs {
        let Ok(client) = connect_as(login, &db).await else {
            info!("{PREFIX}: {db}: could not read the default collation version; will retry on next boot");
            stale_dbs += 1;
            continue;
        };
        let (mut default_stale, mut old_ver, mut new_ver) =
            (false, "-".to_string(), "-".to_string());
        if pg_major >= 15 {
            match client
                .query_one(
                    "SELECT (datcollversion IS NOT NULL AND datcollversion IS DISTINCT FROM pg_database_collation_actual_version(oid)), coalesce(datcollversion, '-'), coalesce(pg_database_collation_actual_version(oid), '-') FROM pg_database WHERE datname = current_database()",
                    &[],
                )
                .await
            {
                Ok(row) => {
                    default_stale = row.get(0);
                    old_ver = row.get(1);
                    new_ver = row.get(2);
                }
                Err(_) => {
                    info!("{PREFIX}: {db}: could not read the default collation version; will retry on next boot");
                    stale_dbs += 1;
                    continue;
                }
            }
        }
        let named_stale: i64 = match client
            .query_one(
                "SELECT count(*) FROM pg_collation WHERE collversion IS NOT NULL AND collversion IS DISTINCT FROM pg_collation_actual_version(oid)",
                &[],
            )
            .await
        {
            Ok(row) => row.get(0),
            Err(_) => {
                info!("{PREFIX}: {db}: could not read named collation versions; will retry on next boot");
                stale_dbs += 1;
                continue;
            }
        };
        if default_stale || named_stale > 0 {
            stale_dbs += 1;
            if default_stale {
                info!("{PREFIX}: {db}: collation version mismatch — default collation recorded {old_ver}, library provides {new_ver}; {named_stale} named collation(s) stale");
            } else {
                info!("{PREFIX}: {db}: collation version mismatch — {named_stale} named collation(s) recorded under a different library version");
            }
        }
    }
    if stale_dbs == 0 {
        info!("{PREFIX}: collation versions current in every database; nothing to do");
        return;
    }
    info!("{PREFIX}: the collation library changed under this volume (glibc/ICU differs from the one that built the indexes); rebuilding every index that depends on a changed collation BEFORE refreshing version stamps — PostgreSQL keeps warning until that completes, on purpose");
    if let Some(volume_root) = staged_analyze_root {
        wait_for_staged_analyze(PREFIX, volume_root).await;
    }
    match reindex_stale_collation_indexes(login, PREFIX, false, true, pg_major).await {
        Err(_) => info!("{PREFIX}: could not list databases for the rebuild; version stamps left untouched; will retry on next boot"),
        Ok(r) if r.failed_dbs > 0 => info!(
            "{PREFIX}: WARNING: {} database(s) still have collation-dependent indexes that could not be rebuilt ({} rebuilt so far); their version stamps were NOT refreshed and PostgreSQL keeps warning on connect — retried on next boot; REINDEX DATABASE by hand heals sooner",
            r.failed_dbs, r.reindexed
        ),
        Ok(r) => info!(
            "{PREFIX}: rebuilt {} collation-dependent index(es); collation version stamps refreshed",
            r.reindexed
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_default_collation_comes_from_pg_database_from_15_and_libc_before() {
        let sql15 = suspect_indexes_sql(false, true, 15);
        assert!(sql15.contains("pg_database_collation_actual_version"));
        assert!(sql15.contains("(oid >= 16384 OR 1 = 1)"));
        let sql14 = suspect_indexes_sql(true, false, 14);
        assert!(!sql14.contains("datlocprovider"));
        assert!(sql14.contains("WHERE 1 = 1 AND oid >= 16384"));
        assert!(sql14.contains("(oid >= 16384 OR 0 = 1)"));
    }
}
