//! Postgres metrics over OTLP, sent by the wrapper itself.
//!
//! On when the service's variables carry an OTLP endpoint (Railway sets them
//! on a service whose project has custom metrics; a user can point them at
//! their own collector), off otherwise. Once per export interval the task
//! reads `pg_stat_database` over the local socket and sends one batch:
//! activity counters as the increase since the previous read, connection
//! counts and sizes as they are. Names and units are those of the
//! OpenTelemetry Collector's `postgresql` receiver, with the database name as
//! a point attribute.
//!
//! The increases are computed here, not by the SDK: fed the server's running
//! totals, its delta mode sends the whole total as the first increase, so
//! every restart of this process would read as a burst.

use crate::bootstrap::read_credentials;
use crate::standalone_collation::{connect_named, Login};
use anyhow::Context;
use opentelemetry::metrics::{Counter, Meter, MeterProvider as _};
use opentelemetry::KeyValue;
use opentelemetry_otlp::MetricExporter;
use opentelemetry_sdk::error::OTelSdkResult;
use opentelemetry_sdk::metrics::data::ResourceMetrics;
use opentelemetry_sdk::metrics::exporter::PushMetricExporter;
use opentelemetry_sdk::metrics::{PeriodicReader, SdkMeterProvider, Temporality};
use std::collections::HashMap;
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
const COUNTERS: [(&str, &str, &str); 11] = [
    ("xact_commit", "postgresql.commits", "1"),
    ("xact_rollback", "postgresql.rollbacks", "1"),
    ("deadlocks", "postgresql.deadlocks", "{deadlock}"),
    ("temp_files", "postgresql.temp_files", "{temp_file}"),
    ("blks_hit", "postgresql.blks_hit", "{blks_hit}"),
    ("blks_read", "postgresql.blks_read", "{blks_read}"),
    ("tup_returned", "postgresql.tup_returned", "{tup_returned}"),
    ("tup_fetched", "postgresql.tup_fetched", "{tup_fetched}"),
    ("tup_inserted", "postgresql.tup_inserted", "{tup_inserted}"),
    ("tup_updated", "postgresql.tup_updated", "{tup_updated}"),
    ("tup_deleted", "postgresql.tup_deleted", "{tup_deleted}"),
];
type Totals = [i64; COUNTERS.len()];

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
    totals: Totals,
}

/// The latest read, for the instruments that report values as they are.
#[derive(Default)]
struct Snapshot {
    databases: Vec<Database>,
    max_connections: i64,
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

async fn run(config: Config) -> anyhow::Result<()> {
    let exporter = MetricExporter::builder()
        .with_http()
        .with_temporality(config.temporality)
        .build()
        .context("build the OTLP exporter")?;
    let reader = PeriodicReader::builder(Logged {
        inner: exporter,
        last_error: Mutex::new(None),
    })
    .with_interval(NEVER)
    .build();
    let provider = SdkMeterProvider::builder().with_reader(reader).build();
    let meter = provider.meter(env!("CARGO_PKG_NAME"));
    let snapshot = Arc::new(Mutex::new(Snapshot::default()));
    observe_snapshot(&meter, &snapshot);
    let counters: Vec<Counter<u64>> = COUNTERS
        .iter()
        .map(|(_, name, unit)| meter.u64_counter(*name).with_unit(*unit).build())
        .collect();
    info!(
        interval_secs = config.interval.as_secs(),
        "{PREFIX}: exporting Postgres metrics over OTLP"
    );

    let sql = read_sql();
    let mut client = None;
    let mut before: HashMap<u32, Totals> = HashMap::new();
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
        for (database, increase) in increases(&before, &read.databases) {
            let attributes = [KeyValue::new(DATABASE, database.to_string())];
            for (counter, by) in counters.iter().zip(increase) {
                counter.add(by, &attributes);
            }
        }
        before = read.databases.iter().map(|d| (d.oid, d.totals)).collect();
        if let Ok(mut latest) = snapshot.lock() {
            *latest = read;
        }
        // The flush blocks on the reader's thread; the outcome is logged by
        // the exporter.
        let flush = provider.clone();
        let _ = tokio::task::spawn_blocking(move || flush.force_flush()).await;
    }
}

/// Each counter's increase per database since the previous read. A database
/// seen for the first time yields nothing: its totals predate us. A total
/// that went down (statistics reset, crash recovery) counts as no increase.
/// Keyed by oid, so a rename keeps its history.
fn increases<'a>(
    before: &HashMap<u32, Totals>,
    databases: &'a [Database],
) -> Vec<(&'a str, [u64; COUNTERS.len()])> {
    databases
        .iter()
        .filter_map(|database| {
            let before = before.get(&database.oid)?;
            let mut increase = [0; COUNTERS.len()];
            for (i, by) in increase.iter_mut().enumerate() {
                *by = u64::try_from(database.totals[i] - before[i]).unwrap_or(0);
            }
            Some((database.name.as_str(), increase))
        })
        .collect()
}

fn read_sql() -> String {
    let counters: Vec<String> = COUNTERS
        .iter()
        .map(|(column, ..)| format!("s.{column}"))
        .collect();
    format!(
        "SELECT d.oid, d.datname::text, s.numbackends::bigint, pg_database_size(d.oid), \
                current_setting('max_connections')::bigint, {} \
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
    let rows = timeout(READ_TIMEOUT, client.query(sql, &[]))
        .await
        .context("the read timed out")??;
    let mut read = Snapshot::default();
    for row in &rows {
        let mut totals = [0; COUNTERS.len()];
        for (i, total) in totals.iter_mut().enumerate() {
            *total = row.try_get(5 + i)?;
        }
        read.max_connections = row.try_get(4)?;
        read.databases.push(Database {
            oid: row.try_get(0)?,
            name: row.try_get(1)?,
            backends: row.try_get(2)?,
            size: row.try_get(3)?,
            totals,
        });
    }
    Ok((client, read))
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

/// The instruments that report the latest read as it is. A database that is
/// dropped simply stops being reported.
fn observe_snapshot(meter: &Meter, snapshot: &Arc<Mutex<Snapshot>>) {
    let per_database = |name: &'static str, unit: &'static str, value: fn(&Database) -> i64| {
        let snapshot = snapshot.clone();
        meter
            .i64_observable_up_down_counter(name)
            .with_unit(unit)
            .with_callback(move |observer| {
                let Ok(latest) = snapshot.lock() else { return };
                for database in &latest.databases {
                    let attributes = [KeyValue::new(DATABASE, database.name.clone())];
                    observer.observe(value(database), &attributes);
                }
            })
            .build();
    };
    per_database("postgresql.backends", "1", |d| d.backends);
    per_database("postgresql.db_size", "By", |d| d.size);

    let latest = snapshot.clone();
    meter
        .i64_observable_up_down_counter("postgresql.database.count")
        .with_unit("{databases}")
        .with_callback(move |observer| {
            if let Ok(latest) = latest.lock() {
                observer.observe(latest.databases.len() as i64, &[]);
            }
        })
        .build();
    let latest = snapshot.clone();
    meter
        .i64_observable_gauge("postgresql.connection.max")
        .with_unit("{connections}")
        .with_callback(move |observer| {
            if let Ok(latest) = latest.lock() {
                observer.observe(latest.max_connections, &[]);
            }
        })
        .build();
}

/// The OTLP exporter, logging each change in its outcome: the reader reports
/// a failed export without saying why.
struct Logged {
    inner: MetricExporter,
    last_error: Mutex<Option<String>>,
}

impl PushMetricExporter for Logged {
    async fn export(&self, metrics: &ResourceMetrics) -> OTelSdkResult {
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

    #[test]
    fn the_read_selects_one_column_per_counter() {
        let sql = read_sql();
        for (column, ..) in COUNTERS {
            assert!(sql.contains(&format!("s.{column}")), "{column}");
        }
    }
}
