//! Postgres metrics over OTLP, sent by the wrapper itself.
//!
//! On when the service's variables carry an OTLP endpoint (Railway sets them
//! on a service whose project has custom metrics; a user can point them at
//! their own collector), off otherwise. Once per export interval the task
//! reads the statistics views over the local socket and sends one batch:
//! activity counters as the increase since the previous read; connections,
//! locks, sizes, transaction ages, replication and archiving state as they
//! are.
//! Names and units are those of the OpenTelemetry Collector's `postgresql`
//! receiver where it has the metric, with the database name as a point
//! attribute.
//!
//! The increases are computed here, not by the SDK: fed the server's running
//! totals, its delta mode sends the whole total as the first increase, so
//! every restart of this process would read as a burst.

use crate::bootstrap::read_credentials;
use crate::standalone_collation::{connect_named, Login};
use anyhow::Context;
use opentelemetry::metrics::{AsyncInstrument, Counter, Meter, MeterProvider as _};
use opentelemetry::KeyValue;
use opentelemetry_otlp::MetricExporter;
use opentelemetry_sdk::error::OTelSdkResult;
use opentelemetry_sdk::metrics::data::ResourceMetrics;
use opentelemetry_sdk::metrics::exporter::PushMetricExporter;
use opentelemetry_sdk::metrics::{PeriodicReader, SdkMeterProvider, Temporality};
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::time::{interval_at, timeout, Instant, MissedTickBehavior};
use tokio_postgres::Client;
use tracing::{info, warn};

const PREFIX: &str = "otel-metrics";
const DATABASE: &str = "postgresql.database.name";
/// A read faster than this buys nothing and costs the server a
/// `pg_database_size` walk each time.
const MIN_INTERVAL: Duration = Duration::from_secs(10);
const READ_TIMEOUT: Duration = Duration::from_secs(10);
/// Each database is one point per metric. Bounded so a server with thousands
/// of databases cannot use up the service's ingest allowance.
const MAX_DATABASES: usize = 100;
/// The reader's own timer: far enough out that every export is the flush
/// that follows a read.
const NEVER: Duration = Duration::from_secs(365 * 24 * 60 * 60);

/// `pg_stat_database` columns that only grow: column, metric name, unit.
const COUNTERS: [(&str, &str, &str); 12] = [
    ("xact_commit", "postgresql.commits", "1"),
    ("xact_rollback", "postgresql.rollbacks", "1"),
    ("deadlocks", "postgresql.deadlocks", "{deadlock}"),
    ("temp_files", "postgresql.temp_files", "{temp_file}"),
    ("temp_bytes", "postgresql.temp.io", "By"),
    ("blks_hit", "postgresql.blks_hit", "{blks_hit}"),
    ("blks_read", "postgresql.blks_read", "{blks_read}"),
    ("tup_returned", "postgresql.tup_returned", "{tup_returned}"),
    ("tup_fetched", "postgresql.tup_fetched", "{tup_fetched}"),
    ("tup_inserted", "postgresql.tup_inserted", "{tup_inserted}"),
    ("tup_updated", "postgresql.tup_updated", "{tup_updated}"),
    ("tup_deleted", "postgresql.tup_deleted", "{tup_deleted}"),
];
type Totals = [i64; COUNTERS.len()];

/// One row: limits, role, the longest-open transaction of any other client
/// and the WAL archiver's totals.
const SERVER_SQL: &str = "\
    SELECT current_setting('max_connections')::bigint, pg_is_in_recovery(), \
           COALESCE((SELECT EXTRACT(EPOCH FROM max(now() - xact_start)) FROM pg_stat_activity \
                     WHERE backend_type = 'client backend' AND pid <> pg_backend_pid()), 0)::float8, \
           current_setting('archive_mode') <> 'off', archived_count, failed_count, \
           EXTRACT(EPOCH FROM now() - last_archived_time)::float8 \
    FROM pg_stat_archiver";

/// Other clients' connections per state. Every state is a row, so one with
/// no connection reads as 0 instead of going missing.
const CONNECTIONS_SQL: &str = "\
    SELECT s.state, count(a.pid) \
    FROM (VALUES ('active'), ('idle'), ('idle in transaction'), \
                 ('idle in transaction (aborted)')) s(state) \
    LEFT JOIN pg_stat_activity a ON a.state = s.state AND a.backend_type = 'client backend' \
                                AND a.pid <> pg_backend_pid() \
    GROUP BY s.state";

/// Other backends' locks per mode, held and waited for. Every pair is a row,
/// as with the connection states. The lock each transaction holds on its own
/// id is left out: there is one per open transaction and it says nothing
/// about contention. A wait on another transaction's id (a row lock) counts.
const LOCKS_SQL: &str = "\
    SELECT m.mode, w.waiting, count(l.locktype) \
    FROM (VALUES ('AccessShareLock'), ('RowShareLock'), ('RowExclusiveLock'), \
                 ('ShareUpdateExclusiveLock'), ('ShareLock'), ('ShareRowExclusiveLock'), \
                 ('ExclusiveLock'), ('AccessExclusiveLock'), ('SIReadLock')) m(mode) \
    CROSS JOIN (VALUES (false), (true)) w(waiting) \
    LEFT JOIN pg_locks l ON l.mode = m.mode AND l.granted <> w.waiting \
                        AND l.pid IS DISTINCT FROM pg_backend_pid() \
                        AND NOT (l.granted AND l.locktype IN ('virtualxid', 'transactionid')) \
    GROUP BY m.mode, w.waiting";

/// The standbys streaming from this server (a base backup has no replay
/// position and is left out), by the name they connect under: on Railway
/// their address changes with every deploy.
const STANDBYS_SQL: &str = "\
    SELECT application_name, \
           GREATEST(COALESCE(pg_wal_lsn_diff( \
               CASE WHEN pg_is_in_recovery() THEN pg_last_wal_receive_lsn() \
                    ELSE pg_current_wal_lsn() END, replay_lsn), 0), 0)::bigint, \
           EXTRACT(EPOCH FROM write_lag)::float8, EXTRACT(EPOCH FROM flush_lag)::float8, \
           EXTRACT(EPOCH FROM replay_lag)::float8 \
    FROM pg_stat_replication WHERE replay_lsn IS NOT NULL";
const OPERATIONS: [&str; 3] = ["write", "flush", "replay"];

struct Config {
    interval: Duration,
    temporality: Temporality,
}

impl Config {
    /// None unless the variables name an OTLP endpoint this exporter can
    /// send to (protobuf over HTTP) and do not switch metrics off.
    fn from_vars(var: impl Fn(&str) -> Option<String>) -> Option<Self> {
        let var = |name: &str| var(name).filter(|v| !v.trim().is_empty());
        let per_signal = |suffix: &str| {
            var(&format!("OTEL_EXPORTER_OTLP_METRICS_{suffix}"))
                .or_else(|| var(&format!("OTEL_EXPORTER_OTLP_{suffix}")))
        };
        per_signal("ENDPOINT")?;
        let is = |value: Option<String>, want: &str| {
            value.is_some_and(|v| v.trim().eq_ignore_ascii_case(want))
        };
        if is(var("OTEL_SDK_DISABLED"), "true") {
            return None;
        }
        let exporter = var("OTEL_METRICS_EXPORTER");
        let protocol = per_signal("PROTOCOL");
        if (exporter.is_some() && !is(exporter, "otlp"))
            || (protocol.is_some() && !is(protocol, "http/protobuf"))
        {
            return None;
        }
        let interval = var("OTEL_METRIC_EXPORT_INTERVAL")
            .and_then(|ms| ms.trim().parse().ok())
            .map_or(Duration::from_secs(60), Duration::from_millis);
        // The specification's default is cumulative; Railway asks for delta.
        let temporality = match var("OTEL_EXPORTER_OTLP_METRICS_TEMPORALITY_PREFERENCE")
            .map(|v| v.trim().to_ascii_lowercase())
            .as_deref()
        {
            Some("delta") => Temporality::Delta,
            Some("lowmemory") => Temporality::LowMemory,
            _ => Temporality::Cumulative,
        };
        Some(Config {
            interval: interval.max(MIN_INTERVAL),
            temporality,
        })
    }
}

struct Database {
    oid: u32,
    name: String,
    backends: i64,
    size: i64,
    /// Transactions since the database was last frozen: the distance
    /// already covered toward wraparound.
    xid_age: i64,
    totals: Totals,
}

struct Standby {
    name: String,
    /// Bytes of WAL it has not replayed yet.
    behind: i64,
    /// Seconds of delay per entry of `OPERATIONS`; None while it is idle.
    delay: [Option<f64>; 3],
}

struct Locks {
    mode: String,
    waiting: bool,
    count: i64,
}

#[derive(Clone, Copy)]
struct Archiver {
    archived: i64,
    failed: i64,
    /// None before the first segment is archived.
    last_archived_age: Option<f64>,
}

/// The latest read, for the instruments that report values as they are.
#[derive(Default)]
struct Snapshot {
    databases: Vec<Database>,
    max_connections: i64,
    in_recovery: bool,
    /// Seconds the longest-open transaction has been open; 0 with none.
    oldest_transaction: f64,
    connections: Vec<(String, i64)>,
    locks: Vec<Locks>,
    standbys: Vec<Standby>,
    /// None while `archive_mode` is off.
    archiver: Option<Archiver>,
}

/// Start the exporter if the service's variables ask for it. Needs a tokio
/// runtime; never fails the caller.
pub fn spawn() {
    let Some(config) = Config::from_vars(|name| std::env::var(name).ok()) else {
        return;
    };
    tokio::spawn(async move {
        if let Err(e) = run(config).await {
            warn!(error = %e, "{PREFIX}: stopped");
        }
    });
}

/// The meter provider and the instruments the loop records into.
struct Instruments {
    provider: SdkMeterProvider,
    /// Set when these are replaced: see `Logged`.
    retired: Arc<AtomicBool>,
    counters: Vec<Counter<u64>>,
    archived: Counter<u64>,
    failed: Counter<u64>,
}

impl Instruments {
    fn new<E: PushMetricExporter>(exporter: E, snapshot: &Arc<Mutex<Snapshot>>) -> Self {
        let retired = Arc::new(AtomicBool::new(false));
        let reader = PeriodicReader::builder(Logged {
            inner: exporter,
            last_error: Mutex::new(None),
            retired: retired.clone(),
        })
        .with_interval(NEVER)
        .build();
        let provider = SdkMeterProvider::builder().with_reader(reader).build();
        let meter = provider.meter(env!("CARGO_PKG_NAME"));
        observe_snapshot(&meter, snapshot);
        let counters = COUNTERS
            .iter()
            .map(|(_, name, unit)| meter.u64_counter(*name).with_unit(*unit).build())
            .collect();
        let files = |name| meter.u64_counter(name).with_unit("{file}").build();
        Self {
            retired,
            counters,
            archived: files("postgresql.archiver.archived"),
            failed: files("postgresql.archiver.failed"),
            provider,
        }
    }

    /// Starts over, on a new provider over `exporter`, when a database the
    /// previous read reported is gone from `read`. The SDK keeps exporting,
    /// at its last value, every database a sum such as `postgresql.db_size`
    /// was ever given; only a new provider forgets one. Nothing is lost with
    /// the old one: the flush after the previous read sent all it held.
    fn follow<E: PushMetricExporter>(
        &mut self,
        read: &Snapshot,
        snapshot: &Arc<Mutex<Snapshot>>,
        exporter: impl FnOnce() -> anyhow::Result<E>,
    ) -> anyhow::Result<()> {
        let lost = match snapshot.lock() {
            Ok(before) => lost_a_database(&before, read),
            Err(_) => false,
        };
        if lost {
            let new = Self::new(exporter()?, snapshot);
            self.retired.store(true, Ordering::Relaxed);
            *self = new;
        }
        Ok(())
    }
}

/// Whether a database `before` reported is missing from `now`: dropped,
/// renamed, or closed to connections.
fn lost_a_database(before: &Snapshot, now: &Snapshot) -> bool {
    let still_there = |name: &str| now.databases.iter().any(|d| d.name == name);
    before.databases.iter().any(|d| !still_there(&d.name))
}

async fn run(config: Config) -> anyhow::Result<()> {
    let exporter = || {
        MetricExporter::builder()
            .with_http()
            .with_temporality(config.temporality)
            .build()
            .context("build the OTLP exporter")
    };
    let snapshot = Arc::new(Mutex::new(Snapshot::default()));
    let mut instruments = Instruments::new(exporter()?, &snapshot);
    info!(
        interval_secs = config.interval.as_secs(),
        "{PREFIX}: exporting Postgres metrics over OTLP"
    );

    let sql = databases_sql();
    let mut client = None;
    let mut before: HashMap<u32, Totals> = HashMap::new();
    let mut archiver_before: Option<Archiver> = None;
    let mut failing = false;
    // The first read waits one interval: the server is still starting.
    let mut ticks = interval_at(Instant::now() + config.interval, config.interval);
    ticks.set_missed_tick_behavior(MissedTickBehavior::Delay);
    loop {
        ticks.tick().await;
        let read = match read(client.take(), &sql).await {
            Ok((open, read)) => {
                client = Some(open);
                read
            }
            Err(e) => {
                if !failing {
                    warn!(error = %e, "{PREFIX}: could not read pg_stat_database; retrying every interval");
                }
                failing = true;
                continue;
            }
        };
        if failing {
            info!("{PREFIX}: reading pg_stat_database again");
        }
        failing = false;
        instruments.follow(&read, &snapshot, exporter)?;
        for (database, increase) in increases(&before, &read.databases) {
            let attributes = [KeyValue::new(DATABASE, database.to_string())];
            for (counter, by) in instruments.counters.iter().zip(increase) {
                counter.add(by, &attributes);
            }
        }
        before = read.databases.iter().map(|d| (d.oid, d.totals)).collect();
        if let (Some(before), Some(now)) = (archiver_before, read.archiver) {
            let (archived, failed) = (&instruments.archived, &instruments.failed);
            archived.add(increase(before.archived, now.archived), &[]);
            failed.add(increase(before.failed, now.failed), &[]);
        }
        archiver_before = read.archiver;
        if let Ok(mut latest) = snapshot.lock() {
            *latest = read;
        }
        // The flush blocks on the reader's thread; the outcome is logged by
        // the exporter.
        let flush = instruments.provider.clone();
        let _ = tokio::task::spawn_blocking(move || flush.force_flush()).await;
    }
}

/// A total's increase since the previous read. One that went down
/// (statistics reset, crash recovery) counts as no increase.
fn increase(before: i64, now: i64) -> u64 {
    u64::try_from(now - before).unwrap_or(0)
}

/// Each counter's increase per database since the previous read. A database
/// seen for the first time yields nothing: its totals predate us. Keyed by
/// oid, so a rename keeps its history.
fn increases<'a>(
    before: &HashMap<u32, Totals>,
    databases: &'a [Database],
) -> Vec<(&'a str, [u64; COUNTERS.len()])> {
    databases
        .iter()
        .filter_map(|database| {
            let before = before.get(&database.oid)?;
            let mut by = [0; COUNTERS.len()];
            for (i, by) in by.iter_mut().enumerate() {
                *by = increase(before[i], database.totals[i]);
            }
            Some((database.name.as_str(), by))
        })
        .collect()
}

fn databases_sql() -> String {
    let counters: Vec<String> = COUNTERS
        .iter()
        .map(|(column, ..)| format!("s.{column}"))
        .collect();
    format!(
        "SELECT d.oid, d.datname::text, s.numbackends::bigint, pg_database_size(d.oid), \
                age(d.datfrozenxid)::bigint, {} \
         FROM pg_database d JOIN pg_stat_database s ON s.datid = d.oid \
         WHERE d.datallowconn AND NOT d.datistemplate \
         ORDER BY d.oid LIMIT {MAX_DATABASES}",
        counters.join(", ")
    )
}

/// One read, over `open` when the previous read left a usable connection.
/// The connection is handed back only on success, so a failed read
/// reconnects.
async fn read(open: Option<Client>, sql: &str) -> anyhow::Result<(Client, Snapshot)> {
    let client = match open {
        Some(client) if !client.is_closed() => client,
        _ => connect_named(&login()?, "postgres", "postgres-wrapper otel-metrics").await?,
    };
    let read = timeout(READ_TIMEOUT, query(&client, sql))
        .await
        .context("the read timed out")??;
    Ok((client, read))
}

async fn query(client: &Client, databases_sql: &str) -> anyhow::Result<Snapshot> {
    let mut read = Snapshot::default();
    for row in client.query(databases_sql, &[]).await? {
        let mut totals = [0; COUNTERS.len()];
        for (i, total) in totals.iter_mut().enumerate() {
            *total = row.try_get(5 + i)?;
        }
        read.databases.push(Database {
            oid: row.try_get(0)?,
            name: row.try_get(1)?,
            backends: row.try_get(2)?,
            size: row.try_get(3)?,
            xid_age: row.try_get(4)?,
            totals,
        });
    }
    let server = client.query_one(SERVER_SQL, &[]).await?;
    read.max_connections = server.try_get(0)?;
    read.in_recovery = server.try_get(1)?;
    read.oldest_transaction = server.try_get(2)?;
    if server.try_get(3)? {
        read.archiver = Some(Archiver {
            archived: server.try_get(4)?,
            failed: server.try_get(5)?,
            last_archived_age: server.try_get(6)?,
        });
    }
    for row in client.query(CONNECTIONS_SQL, &[]).await? {
        read.connections.push((row.try_get(0)?, row.try_get(1)?));
    }
    for row in client.query(LOCKS_SQL, &[]).await? {
        read.locks.push(Locks {
            mode: row.try_get(0)?,
            waiting: row.try_get(1)?,
            count: row.try_get(2)?,
        });
    }
    for row in client.query(STANDBYS_SQL, &[]).await? {
        read.standbys.push(Standby {
            name: row.try_get(0)?,
            behind: row.try_get(1)?,
            delay: [row.try_get(2)?, row.try_get(3)?, row.try_get(4)?],
        });
    }
    Ok(read)
}

/// The superuser of whichever server this container runs.
fn login() -> anyhow::Result<Login> {
    if !crate::is_patroni_enabled() {
        return Ok(Login::from_env());
    }
    let credentials = read_credentials()?;
    Ok(Login {
        user: credentials.superuser,
        password: credentials.superuser_pass,
    })
}

type Points<T> = Vec<(T, Vec<KeyValue>)>;

/// A callback reporting `points` of the latest read.
fn observe<T: 'static>(
    snapshot: &Arc<Mutex<Snapshot>>,
    points: fn(&Snapshot) -> Points<T>,
) -> impl Fn(&dyn AsyncInstrument<T>) + Send + Sync + 'static {
    let snapshot = snapshot.clone();
    move |observer| {
        let Ok(latest) = snapshot.lock() else { return };
        for (value, attributes) in points(&latest) {
            observer.observe(value, &attributes);
        }
    }
}

fn per_database(read: &Snapshot, value: fn(&Database) -> i64) -> Points<i64> {
    let point = |d: &Database| (value(d), vec![KeyValue::new(DATABASE, d.name.clone())]);
    read.databases.iter().map(point).collect()
}

fn wal_delays(read: &Snapshot) -> Points<f64> {
    let mut points = Vec::new();
    for standby in &read.standbys {
        for (operation, delay) in OPERATIONS.iter().zip(standby.delay) {
            let Some(delay) = delay else { continue };
            let attributes = vec![
                KeyValue::new("operation", *operation),
                KeyValue::new("replication_client", standby.name.clone()),
            ];
            points.push((delay, attributes));
        }
    }
    points
}

fn lock_counts(read: &Snapshot) -> Points<i64> {
    let point = |locks: &Locks| {
        let state = if locks.waiting { "waiting" } else { "granted" };
        let attributes = vec![
            KeyValue::new("mode", locks.mode.clone()),
            KeyValue::new("state", state),
        ];
        (locks.count, attributes)
    };
    read.locks.iter().map(point).collect()
}

/// The instruments that report the latest read as it is. Values that add up
/// across their attribute are sums, the rest gauges. A gauge stops reporting
/// what is no longer there (a standby that left); a sum does not, hence
/// `Instruments::follow`.
fn observe_snapshot(meter: &Meter, snapshot: &Arc<Mutex<Snapshot>>) {
    let sum = |name: &'static str, unit: &'static str, points| {
        meter
            .i64_observable_up_down_counter(name)
            .with_unit(unit)
            .with_callback(observe(snapshot, points))
            .build();
    };
    let gauge = |name: &'static str, unit: &'static str, points| {
        meter
            .i64_observable_gauge(name)
            .with_unit(unit)
            .with_callback(observe(snapshot, points))
            .build();
    };
    let seconds = |name: &'static str, points| {
        meter
            .f64_observable_gauge(name)
            .with_unit("s")
            .with_callback(observe(snapshot, points))
            .build();
    };
    sum("postgresql.backends", "1", |s| {
        per_database(s, |d| d.backends)
    });
    sum("postgresql.db_size", "By", |s| per_database(s, |d| d.size));
    sum("postgresql.database.count", "{databases}", |s| {
        vec![(s.databases.len() as i64, vec![])]
    });
    sum("postgresql.connection.count", "{connections}", |s| {
        let point =
            |(state, count): &(String, i64)| (*count, vec![KeyValue::new("state", state.clone())]);
        s.connections.iter().map(point).collect()
    });
    sum("postgresql.lock.count", "{lock}", lock_counts);
    gauge("postgresql.connection.max", "{connections}", |s| {
        vec![(s.max_connections, vec![])]
    });
    gauge("postgresql.database.xid_age", "{transaction}", |s| {
        per_database(s, |d| d.xid_age)
    });
    gauge("postgresql.in_recovery", "1", |s| {
        vec![(i64::from(s.in_recovery), vec![])]
    });
    gauge("postgresql.replication.data_delay", "By", |s| {
        let point = |standby: &Standby| {
            let client = KeyValue::new("replication_client", standby.name.clone());
            (standby.behind, vec![client])
        };
        s.standbys.iter().map(point).collect()
    });
    seconds("postgresql.wal.delay", wal_delays);
    seconds("postgresql.transaction.oldest_age", |s| {
        vec![(s.oldest_transaction, vec![])]
    });
    seconds("postgresql.archiver.last_archived_age", |s| {
        let age = s.archiver.and_then(|archiver| archiver.last_archived_age);
        age.map(|age| (age, vec![])).into_iter().collect()
    });
}

/// The OTLP exporter, logging each change in its outcome: the reader reports
/// a failed export without saying why. Once `retired` it sends nothing: a
/// provider exports one last time as it shuts down, and what that carries is
/// the previous export again, lost database included.
struct Logged<E> {
    inner: E,
    last_error: Mutex<Option<String>>,
    retired: Arc<AtomicBool>,
}

impl<E: PushMetricExporter> PushMetricExporter for Logged<E> {
    async fn export(&self, metrics: &ResourceMetrics) -> OTelSdkResult {
        if self.retired.load(Ordering::Relaxed) {
            return Ok(());
        }
        let result = self.inner.export(metrics).await;
        let error = result.as_ref().err().map(ToString::to_string);
        if let Ok(mut last) = self.last_error.lock() {
            if *last != error {
                match &error {
                    Some(e) => {
                        warn!(error = %e, "{PREFIX}: export failed; retrying every interval")
                    }
                    None => info!("{PREFIX}: export recovered"),
                }
                *last = error;
            }
        }
        result
    }

    fn force_flush(&self) -> OTelSdkResult {
        self.inner.force_flush()
    }

    fn shutdown_with_timeout(&self, timeout: Duration) -> OTelSdkResult {
        self.inner.shutdown_with_timeout(timeout)
    }

    fn temporality(&self) -> Temporality {
        self.inner.temporality()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use opentelemetry_sdk::metrics::data::{AggregatedMetrics, MetricData};

    fn config(vars: &[(&str, &str)]) -> Option<Config> {
        Config::from_vars(|name| {
            vars.iter()
                .find(|(k, _)| *k == name)
                .map(|(_, v)| v.to_string())
        })
    }

    const ENDPOINT: (&str, &str) = ("OTEL_EXPORTER_OTLP_ENDPOINT", "http://[fd12::10]:4318");

    #[test]
    fn off_without_an_endpoint() {
        assert!(config(&[]).is_none());
        assert!(config(&[("OTEL_EXPORTER_OTLP_ENDPOINT", " ")]).is_none());
        assert!(config(&[("OTEL_METRIC_EXPORT_INTERVAL", "60000")]).is_none());
    }

    #[test]
    fn on_with_either_endpoint_variable() {
        assert!(config(&[ENDPOINT]).is_some());
        assert!(config(&[(
            "OTEL_EXPORTER_OTLP_METRICS_ENDPOINT",
            "http://c:4318/v1/metrics"
        )])
        .is_some());
    }

    #[test]
    fn off_when_the_variables_switch_metrics_off_or_ask_for_another_protocol() {
        assert!(config(&[ENDPOINT, ("OTEL_SDK_DISABLED", "TRUE")]).is_none());
        assert!(config(&[ENDPOINT, ("OTEL_METRICS_EXPORTER", "none")]).is_none());
        assert!(config(&[ENDPOINT, ("OTEL_EXPORTER_OTLP_PROTOCOL", "grpc")]).is_none());
        // The per-signal variable wins over the general one.
        assert!(config(&[
            ENDPOINT,
            ("OTEL_EXPORTER_OTLP_PROTOCOL", "grpc"),
            ("OTEL_EXPORTER_OTLP_METRICS_PROTOCOL", "http/protobuf"),
        ])
        .is_some());
    }

    #[test]
    fn railway_variables_give_delta_every_minute() {
        let config = config(&[
            ENDPOINT,
            ("OTEL_EXPORTER_OTLP_PROTOCOL", "http/protobuf"),
            ("OTEL_METRIC_EXPORT_INTERVAL", "60000"),
            ("OTEL_EXPORTER_OTLP_METRICS_TEMPORALITY_PREFERENCE", "delta"),
            ("OTEL_LOGS_EXPORTER", "none"),
        ])
        .unwrap();
        assert_eq!(config.interval, Duration::from_secs(60));
        assert_eq!(config.temporality, Temporality::Delta);
    }

    #[test]
    fn interval_defaults_to_a_minute_and_has_a_floor() {
        let default = config(&[ENDPOINT]).unwrap();
        assert_eq!(default.interval, Duration::from_secs(60));
        assert_eq!(default.temporality, Temporality::Cumulative);
        let fast = config(&[ENDPOINT, ("OTEL_METRIC_EXPORT_INTERVAL", "100")]).unwrap();
        assert_eq!(fast.interval, MIN_INTERVAL);
    }

    fn database(oid: u32, name: &str, commits: i64) -> Database {
        let mut totals = [0; COUNTERS.len()];
        totals[0] = commits;
        Database {
            oid,
            name: name.to_string(),
            backends: 0,
            size: 0,
            xid_age: 0,
            totals,
        }
    }

    fn remember(databases: &[Database]) -> HashMap<u32, Totals> {
        databases.iter().map(|d| (d.oid, d.totals)).collect()
    }

    #[test]
    fn first_read_only_sets_the_baseline() {
        let read = [database(5, "railway", 1_000_000)];
        assert!(increases(&HashMap::new(), &read).is_empty());
    }

    #[test]
    fn later_reads_report_the_increase() {
        let before = remember(&[database(5, "railway", 100)]);
        let now = [database(5, "railway", 130), database(9, "new", 50)];
        let got = increases(&before, &now);
        // The database created in between only sets its baseline.
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].0, "railway");
        assert_eq!(got[0].1[0], 30);
        assert_eq!(got[0].1[1], 0);
    }

    #[test]
    fn a_reset_counts_as_no_increase_and_moves_the_baseline() {
        let before = remember(&[database(5, "railway", 100)]);
        let reset = [database(5, "railway", 7)];
        assert_eq!(increases(&before, &reset)[0].1[0], 0);
        let next = [database(5, "railway", 10)];
        assert_eq!(increases(&remember(&reset), &next)[0].1[0], 3);
    }

    #[test]
    fn a_rename_keeps_its_history_and_a_reused_name_does_not() {
        let before = remember(&[database(5, "old", 100)]);
        assert_eq!(
            increases(&before, &[database(5, "new", 101)])[0],
            ("new", {
                let mut one = [0; COUNTERS.len()];
                one[0] = 1;
                one
            })
        );
        // Dropped and created again under the same name: another oid.
        assert!(increases(&before, &[database(6, "old", 500)]).is_empty());
    }

    /// Keeps, per export, the database names under `postgresql.db_size`.
    struct Capture(Arc<Mutex<Vec<Vec<String>>>>);

    impl PushMetricExporter for Capture {
        async fn export(&self, metrics: &ResourceMetrics) -> OTelSdkResult {
            let mut names = Vec::new();
            for metric in metrics.scope_metrics().flat_map(|scope| scope.metrics()) {
                let AggregatedMetrics::I64(MetricData::Sum(sum)) = metric.data() else {
                    continue;
                };
                if metric.name() == "postgresql.db_size" {
                    let attributes = sum.data_points().flat_map(|point| point.attributes());
                    names.extend(attributes.map(|a| a.value.as_str().into_owned()));
                }
            }
            names.sort();
            self.0.lock().unwrap().push(names);
            Ok(())
        }

        fn force_flush(&self) -> OTelSdkResult {
            Ok(())
        }

        fn shutdown_with_timeout(&self, _: Duration) -> OTelSdkResult {
            Ok(())
        }

        fn temporality(&self) -> Temporality {
            Temporality::Delta
        }
    }

    #[test]
    fn a_dropped_or_renamed_database_leaves_the_exports() {
        let exports = Arc::new(Mutex::new(Vec::new()));
        let capture = || Ok(Capture(exports.clone()));
        let snapshot = Arc::new(Mutex::new(Snapshot::default()));
        let mut instruments = Instruments::new(capture().unwrap(), &snapshot);
        // What the loop does with each read.
        let mut export = |databases: &[(u32, &str)]| {
            let read = Snapshot {
                databases: databases.iter().map(|(o, n)| database(*o, n, 0)).collect(),
                ..Snapshot::default()
            };
            instruments.follow(&read, &snapshot, capture).unwrap();
            *snapshot.lock().unwrap() = read;
            instruments.provider.force_flush().unwrap();
        };
        export(&[(5, "railway"), (9, "scratch")]);
        export(&[(5, "railway")]);
        export(&[(5, "railway"), (12, "old")]);
        export(&[(5, "railway"), (12, "new")]);
        // One export per read, none from the instruments that were replaced.
        assert_eq!(
            *exports.lock().unwrap(),
            [
                vec!["railway", "scratch"],
                vec!["railway"],
                vec!["old", "railway"],
                vec!["new", "railway"],
            ]
        );
    }

    #[test]
    fn the_read_selects_one_column_per_counter() {
        let sql = databases_sql();
        for (column, ..) in COUNTERS {
            assert!(sql.contains(&format!("s.{column}")), "{column}");
        }
    }

    #[test]
    fn a_standby_reports_only_the_delays_it_has() {
        let read = Snapshot {
            standbys: vec![Standby {
                name: "postgres-2".to_string(),
                behind: 0,
                delay: [None, Some(0.5), None],
            }],
            ..Snapshot::default()
        };
        let points = wal_delays(&read);
        assert_eq!(points.len(), 1);
        assert_eq!(points[0].0, 0.5);
        assert_eq!(points[0].1[0], KeyValue::new("operation", "flush"));
        assert_eq!(
            points[0].1[1],
            KeyValue::new("replication_client", "postgres-2")
        );
    }

    #[test]
    fn a_lock_is_reported_under_its_mode_and_whether_it_waits() {
        let locks = |waiting, count| Locks {
            mode: "ShareLock".to_string(),
            waiting,
            count,
        };
        let read = Snapshot {
            locks: vec![locks(false, 3), locks(true, 1)],
            ..Snapshot::default()
        };
        let points = lock_counts(&read);
        assert_eq!(points[0].0, 3);
        assert_eq!(points[0].1[0], KeyValue::new("mode", "ShareLock"));
        assert_eq!(points[0].1[1], KeyValue::new("state", "granted"));
        assert_eq!(points[1].0, 1);
        assert_eq!(points[1].1[1], KeyValue::new("state", "waiting"));
    }
}
