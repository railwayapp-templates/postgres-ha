//! pgBackRest backup-watcher daemon (leader-only).
//!
//! Long-running task that triggers pgBackRest base backups based on
//! archiving health. Spawned from patroni-runner once Patroni is healthy.
//! Mirrors postgres-ssl's `pgbackrest-backup-watcher.sh` (PRs #45, #59,
//! plus the cadence-override branch).
//!
//! Triggers (any of):
//!   1. NEEDS_INITIAL_BACKUP — no full on record locally AND none in the
//!      S3 catalog. Take the first full immediately so PITR is restorable
//!      from this LSN forward. pgbackrest brackets the base in
//!      pg_backup_start/stop and waits for the closing WAL to archive
//!      before declaring success, so a broken archive_command fails the
//!      backup loudly instead of producing an unrestorable base. A node
//!      with empty local state whose catalog already has a full (a
//!      lifelong replica winning its first election) adopts the catalog
//!      history instead of re-taking a full at the moment of promotion.
//!   2. Gap recovery — a state machine that fires whenever WAL coverage is
//!      diverging from the S3 catalog, regardless of cause. Entry conditions
//!      (any of):
//!        - pgbackrest-archive-push-wrapper.sh dropped a segment and touched
//!          `.pgbackrest_gap_pending` (bucket gone, hard archive-push
//!          failure), or saw pgBackRest drop its queue
//!          (archive-push-queue-max)
//!        - LSN-lag probe found `pg_stat_archiver.last_archived_wal` more
//!          than `WAL_LAG_GAP_THRESHOLD_SEGMENTS` ahead of the catalog max
//!          (async worker silently wedged — queue-max-trip or hung
//!          connection)
//!      A failing archive_command alone (`pg_stat_archiver.failed_count`
//!      growing) loses no WAL — Postgres keeps the segment and retries it —
//!      and is followed by `decide_archive_failure` until Postgres archives
//!      again; it never ends in a backup.
//!      Recovery flow once in the state:
//!        - Wait `GAP_RECOVERY_BACKOFF_SECONDS` (default 10 min) for natural
//!          async recovery. Most short Tigris/S3 hiccups self-heal here.
//!        - Still no catalog progress → pkill the async daemon. Foreground
//!          archive-push respawns it on the next WAL switch. Cycle repeats
//!          every `GAP_RECOVERY_BACKOFF_SECONDS` until catalog advances or
//!          the postgres process exits.
//!        - Catalog max > catalog max at detection (proof async pushed to
//!          S3 successfully) → take a diff backup to re-anchor
//!          `latestRestorableAt`, then clear the gap marker.
//!      Diff (not full) is enough because the customer-visible state is
//!      "latestRestorableAt is fresh". A diff reads everything changed since
//!      the last full, so on a large database it runs for minutes and
//!      competes with live queries for volume I/O — which is why it is kept
//!      for WAL that is actually missing.
//!      Historical missing segments stay missing in the old chain;
//!      retention eventually rolls them off.
//!   3. Periodic full every `WAL_BACKUP_FULL_INTERVAL_HOURS` (default
//!      168 = 7 days). `WAL_BACKUP_FULL_INTERVAL_SECONDS` overrides the
//!      hours setting for the e2e harness (bash arithmetic precludes
//!      fractional hours).
//!   4. Periodic diff every `WAL_BACKUP_DIFF_INTERVAL_HOURS` (default
//!      24 hours).
//!   5. WAL heartbeat — every iteration, if standby-check passes, emit
//!      `pg_logical_emit_message(false, ...)` so archive_timeout=60
//!      flushes a segment on idle DBs. Cost ~16MB/min raw, zstd-3
//!      compresses to a handful of KB. Skip if WAL_HEARTBEAT_DISABLED=1.
//!
//! LSN-lag detection: pgBackRest async mode returns archive_command
//! success to Postgres as soon as the WAL segment lands in the local
//! spool, BEFORE the async worker uploads it to S3. If the async worker
//! hangs or hits an unrecoverable upload error, the spool keeps
//! accepting WAL (foreground returns 0) while the S3 catalog stays
//! frozen. archive-push-queue-max eventually drops segments and ALSO
//! returns 0 to Postgres — so failed_count never increments and the
//! archive-push wrapper never sees a non-zero exit; it touches the gap
//! marker when pgBackRest's output reports the drop. The probe below covers
//! a worker that is wedged without dropping anything.
//!
//! Detection: every iteration, compare pg_stat_archiver.last_archived_wal
//! against the catalog max from `pgbackrest info --output=json` (parsed
//! with serde_json — earlier substring-match extraction had a silent
//! catch-all that collapsed unparseable output into "lag=0", missing real
//! wedges). When lag ≥ `WAL_LAG_GAP_THRESHOLD_SEGMENTS` (default 32 ≈
//! 512 MiB) the watcher enters the gap-recovery state machine described
//! under "Gap recovery" above.
//!
//! HA: this is a leader-only task. Each iteration re-checks the Patroni
//! local API (`http://localhost:8008/leader`) — replicas get HTTP 503
//! and the iteration becomes a no-op. After failover the new leader's
//! watcher takes over within one poll cycle.
//!
//! Standalone (postgres-wrapper without Patroni, see [`WatcherMode`]): there
//! is no Patroni REST API and no DCS. The leader gate is the local server
//! itself — primary means `pg_is_in_recovery()` is false over the local
//! socket — and the steps that read or publish the active repo path through
//! Patroni's DCS `/config` are skipped: the volume's `.pgbackrest_repo_path`
//! marker is the only copy of the path, and there is no peer to tell.
//!
//! State persists at `$PGDATA/.pgbackrest_backup_state` (key=value lines,
//! no JSON dep). The bucket-side `pgbackrest --stanza=main info` is the
//! canonical source of truth for backup history; the local file is a
//! cache that survives restarts. pgBackRest's stanza locks prevent
//! concurrent backups across nodes.

use super::page_cache;
use anyhow::Result;
use std::env;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::time::Duration;
use tokio::process::Command;
use tracing::{debug, info, warn};

const STATE_FILENAME: &str = ".pgbackrest_backup_state";
const GAP_MARKER_FILENAME: &str = ".pgbackrest_gap_pending";
const REPO_PATH_MARKER: &str = ".pgbackrest_repo_path";
const PGBACKREST_CONF_FILE: &str = "/etc/pgbackrest/pgbackrest.conf";
const PATRONI_LEADER_URL: &str = "http://localhost:8008/leader";
const PATRONI_CONFIG_URL: &str = "http://localhost:8008/config";
const PATRONI_REPO_PATH_CONFIG_KEY: &str = "pgbackrest_repo1_path";

/// Which boot mode the watcher runs under. Decides how "am I the node that
/// owns backups" is answered and whether the repo path is mirrored through
/// Patroni's DCS.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WatcherMode {
    /// patroni-runner: Patroni's `/leader` is the gate, DCS carries the
    /// active repo path between members.
    Patroni,
    /// postgres-wrapper's standalone branch: a single server, no Patroni.
    Standalone,
}

/// How a [`WatcherMode`] answers "is this node the one that takes backups".
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum LeaderProbe {
    /// `GET http://localhost:8008/leader` returns 200.
    PatroniRestApi,
    /// `SELECT pg_is_in_recovery()` over the local socket returns false.
    LocalPrimary,
}

impl WatcherMode {
    fn leader_probe(self) -> LeaderProbe {
        match self {
            WatcherMode::Patroni => LeaderProbe::PatroniRestApi,
            WatcherMode::Standalone => LeaderProbe::LocalPrimary,
        }
    }

    /// Whether the active repo path is read from / published to Patroni's
    /// DCS `/config`. Standalone has no DCS: the volume marker is the only
    /// copy, so every DCS broadcast/adopt step is a no-op.
    fn uses_dcs_repo_path(self) -> bool {
        matches!(self, WatcherMode::Patroni)
    }
}

/// What every step that may talk to Patroni needs: the REST client and the
/// boot mode that decides whether it talks to Patroni at all.
struct Coordinator {
    http: reqwest::Client,
    mode: WatcherMode,
}

/// Knobs read from env at startup. All durations in seconds.
struct WatcherConfig {
    poll_interval: u64,
    initial_poll_interval: u64,
    /// Cooldown between gap-recovery actions. After initial detection, the
    /// state machine waits this long for natural async recovery before
    /// kicking the async daemon. Each subsequent pkill cycle also waits
    /// this long before the next pkill. Catalog advance breaks out of the
    /// wait immediately.
    gap_recovery_backoff: u64,
    full_interval: u64,
    diff_interval: u64,
    heartbeat_disabled: bool,
    /// LSN-lag detection — see file header. 32 segments ≈ 512 MiB: far
    /// enough above the steady-state hand-off-vs-upload skew to avoid
    /// false positives, far enough below archive-push-queue-max (default
    /// 5 GiB / 320 segments) to leave headroom for the recovery state
    /// machine to act before the queue actually trips.
    lag_threshold_segments: u64,
    /// How often to verify the S3 catalog actually contains a full backup,
    /// once `last_full_at` is on record. Catches divergence between local
    /// state and S3 reality — a `backup --type=full` that returned exit 0
    /// without committing catalog metadata (interrupted first full / redeploy
    /// race), or a volume that survived a redeploy with stale state. 0
    /// disables the verify (NEEDS_INITIAL_BACKUP still fires on empty state).
    catalog_verify_interval: u64,
    /// Minimum spacing between retries of a FAILING full backup.
    /// NEEDS_INITIAL_BACKUP and the catalog-verify rc=1 clear both leave
    /// `last_full_at` empty, which makes decide_action want a full every poll —
    /// so a full that keeps failing (S3 down, broken backup.info) would hammer
    /// S3 with full-sized pushes. `last_full_failure_at` has two writers:
    /// run_backup on a failed full (cleared on success), and the
    /// catalog-adoption step on an inconclusive `pgbackrest info` probe —
    /// both mean "S3 didn't cooperate just now; hold the full". decide_action
    /// suppresses the next full until this elapses. A full after a
    /// *deliberate* `last_full_at` clear carries no fresh failure marker, so
    /// it fires as soon as the adoption probe reads the catalog conclusively.
    full_retry_backoff: u64,
    /// Like `full_retry_backoff` but for the INITIAL full (none on record yet).
    /// Deliberately much shorter: a cluster with no full at all is completely
    /// unprotected, so a transient archive hiccup on the first attempt — e.g. a
    /// cold-start async archive-push that blows pgbackrest's archive-timeout on
    /// the very first segment — must not leave it without ANY base backup for a
    /// full `full_retry_backoff`. The S3-hammering the long backoff guards
    /// against only matters once a full already exists; until then, retrying
    /// promptly (once the hiccup clears) is the safer trade.
    initial_full_retry_backoff: u64,
    /// Longest the watcher goes without running `pgbackrest stanza-create` —
    /// see `stanza_create_step`. stanza-create holds the stanza's archive
    /// lock while it runs, and archive-push cannot start its async worker
    /// without that lock, so it runs every iteration only while
    /// `pgbackrest info` reports a stanza that is not whole. Otherwise (the
    /// stanza reads whole, or the bucket gave no answer) it runs once this
    /// interval has passed since the last run. 0 runs it every iteration.
    stanza_create_interval: u64,
    /// Minimum age of a half-created-stanza sighting before the watcher acts
    /// on it (see `half_created_stanza_step`). Defaults to `poll_interval`,
    /// so the two sightings are always at least one normal poll apart, even
    /// while the watcher runs its tighter pre-first-full cadence.
    half_stanza_confirm: u64,
    /// Backup stall watchdog — see `run_backup_supervised`.
    stall: StallConfig,
}

/// Knobs of the backup stall watchdog. A running backup is killed only when
/// its reported progress (bytes copied) has not advanced for the stall
/// window; one that keeps copying is never touched, however long it runs.
#[derive(Clone, Copy, Debug)]
struct StallConfig {
    /// `WAL_BACKUP_STALL_SECONDS` (default 1800 = 30 min; 0 disables the
    /// watchdog): the floor of the window. It covers the phases in which
    /// pgBackRest reports no byte progress at all — pg_backup_start
    /// (start-fast=n: a spread checkpoint, or an immediate one when
    /// `backup_start_fast_arg` adds --start-fast), removing a non-resumable
    /// earlier attempt from the bucket, building and saving the manifest, and
    /// the tail after the last progress write (pg_backup_stop plus the
    /// archive-timeout wait for the closing WAL). Seconds to minutes on a
    /// healthy cluster; 30 min is an order of magnitude above that while still
    /// turning an indefinite hang into a retry within the hour.
    floor_seconds: u64,
    /// `WAL_BACKUP_STALL_MIN_BYTES_PER_SECOND` (default 4 MiB/s): scales the
    /// window with the backup's size. pgBackRest stores percent-complete in
    /// hundredths (100% == 10000); its >10 threshold is >0.10 percentage
    /// points. Allow 0.11% at this rate, plus the phase floor above.
    min_bytes_per_second: u64,
    /// `WAL_BACKUP_STALL_POLL_SECONDS` (default 60): progress probe cadence.
    poll_seconds: u64,
    /// `WAL_BACKUP_STALL_KILL_GRACE_SECONDS` (default 60): time between
    /// SIGTERM (pgBackRest stops its workers and releases its lock) and
    /// SIGKILL of whatever is still alive.
    kill_grace_seconds: u64,
}

impl StallConfig {
    fn from_env() -> Self {
        Self {
            floor_seconds: env_u64("WAL_BACKUP_STALL_SECONDS", 1800),
            // 0 would divide by zero / spin the probe loop: fall back.
            min_bytes_per_second: match env_u64("WAL_BACKUP_STALL_MIN_BYTES_PER_SECOND", 4 << 20) {
                0 => 4 << 20,
                v => v,
            },
            poll_seconds: env_u64("WAL_BACKUP_STALL_POLL_SECONDS", 60).max(1),
            kill_grace_seconds: env_u64("WAL_BACKUP_STALL_KILL_GRACE_SECONDS", 60),
        }
    }
}

/// pgBackRest's `db-timeout` default, in seconds; it bounds `pg_backup_start`.
const PGBACKREST_DB_TIMEOUT_DEFAULT_SECONDS: u64 = 1800;

/// `PGBACKREST_DB_TIMEOUT` as seconds: a plain number or one with an s/m/h
/// suffix (what pgBackRest accepts). Anything else is `None`.
fn parse_db_timeout_seconds(raw: Option<&str>) -> Option<u64> {
    let raw = raw?.trim();
    let (num, mult) = if let Some(n) = raw.strip_suffix('h') {
        (n, 3600)
    } else if let Some(n) = raw.strip_suffix('m') {
        (n, 60)
    } else {
        (raw.strip_suffix('s').unwrap_or(raw), 1)
    };
    num.parse::<u64>().ok().map(|n| n * mult)
}

/// Bound the backup-start wait must stay under: pgBackRest's db-timeout or
/// the stall watchdog floor, whichever is lower. A disabled watchdog (0)
/// does not bound it.
fn backup_start_wait_limit_seconds(db_timeout_env: Option<&str>, stall_floor_seconds: u64) -> u64 {
    let db_timeout =
        parse_db_timeout_seconds(db_timeout_env).unwrap_or(PGBACKREST_DB_TIMEOUT_DEFAULT_SECONDS);
    if stall_floor_seconds > 0 {
        db_timeout.min(stall_floor_seconds)
    } else {
        db_timeout
    }
}

/// Pure verdict: a spread backup-start checkpoint that could wait
/// `wait_seconds` needs `--start-fast` under a `limit_seconds` bound.
fn needs_start_fast(wait_seconds: u64, limit_seconds: u64) -> bool {
    wait_seconds >= limit_seconds
}

/// Worst-case seconds `pg_backup_start(fast => false)` can wait on this
/// server: 2 × checkpoint_completion_target × checkpoint_timeout, rounded
/// up. Without start-fast Postgres spreads the backup-start checkpoint over
/// completion_target × checkpoint_timeout however little is dirty (measured
/// on 16: 275 MB dirty, checkpoint_timeout=60s → 55 s wait, 0.5 s with
/// fast), and a request that lands while a spread checkpoint is already
/// running waits for that one and then for its own.
async fn spread_checkpoint_wait_seconds() -> Result<u64> {
    let out = Command::new("psql")
        .args([
            "-U",
            crate::local_superuser().as_str(),
            "-h",
            "/var/run/postgresql",
            "-tAXq",
            "-c",
            "SELECT ceil(2 * t.setting::numeric * c.setting::numeric)::bigint \
             FROM pg_settings t, pg_settings c \
             WHERE t.name = 'checkpoint_timeout' \
             AND c.name = 'checkpoint_completion_target'",
        ])
        .env_remove("PGHOST")
        .env_remove("PGPORT")
        .output()
        .await?;
    if !out.status.success() {
        anyhow::bail!(
            "checkpoint settings query failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
    let text = String::from_utf8_lossy(&out.stdout);
    text.trim()
        .parse::<u64>()
        .map_err(|e| anyhow::anyhow!("checkpoint settings query returned {:?}: {e}", text.trim()))
}

/// Extra `pgbackrest backup` argument for how the backup is opened.
///
/// `pg_backup_start` runs under pgBackRest's db-timeout (1800 s) and the
/// stall watchdog sees no byte progress while it waits for the checkpoint,
/// so a checkpoint_timeout long enough to push the worst case past either
/// limit would make every backup fail before it copies a byte. When the
/// server's settings say so this returns `--start-fast` (one immediate
/// checkpoint) and logs why. An operator who set `PGBACKREST_START_FAST` has
/// decided already: pgBackRest reads that variable directly and it wins
/// over the config file, so the watcher stays out of it. Unknown settings
/// (a failed query) change nothing. Mirrors postgres-ssl's
/// `decide_backup_start_fast`.
async fn backup_start_fast_arg(cfg: &StallConfig) -> Option<&'static str> {
    if env::var_os("PGBACKREST_START_FAST").is_some() {
        return None;
    }
    let wait = match spread_checkpoint_wait_seconds().await {
        Ok(w) => w,
        Err(e) => {
            debug!(error = %e, "pgbackrest-watcher: backup start: checkpoint settings unavailable; starting as configured");
            return None;
        }
    };
    let limit = backup_start_wait_limit_seconds(
        env::var("PGBACKREST_DB_TIMEOUT").ok().as_deref(),
        cfg.floor_seconds,
    );
    if !needs_start_fast(wait, limit) {
        return None;
    }
    info!(
        wait_seconds = wait,
        limit_seconds = limit,
        "pgbackrest-watcher: backup start: a spread checkpoint could wait up to {wait}s (2 x checkpoint_completion_target x checkpoint_timeout), reaching the {limit}s backup-start limit; starting with --start-fast (set PGBACKREST_START_FAST=y or n to decide explicitly)"
    );
    Some("--start-fast")
}

impl WatcherConfig {
    fn from_env() -> Self {
        let full_hours = env_u64("WAL_BACKUP_FULL_INTERVAL_HOURS", 168);
        let diff_hours = env_u64("WAL_BACKUP_DIFF_INTERVAL_HOURS", 24);
        let poll_interval = env_u64("WAL_BACKUP_POLL_INTERVAL_SECONDS", 60);
        Self {
            poll_interval,
            initial_poll_interval: env_u64("WAL_BACKUP_INITIAL_POLL_SECONDS", 5),
            gap_recovery_backoff: env_u64("WAL_BACKUP_GAP_RECOVERY_BACKOFF_SECONDS", 600),
            // WAL_BACKUP_FULL_INTERVAL_SECONDS overrides hours for the e2e
            // harness (bash arithmetic in postgres-ssl precludes fractional
            // hours; we mirror the override here for parity). 0 means "no
            // periodic full" — gap-recovery and NEEDS_INITIAL_BACKUP still
            // fire.
            full_interval: env_u64_optional("WAL_BACKUP_FULL_INTERVAL_SECONDS")
                .unwrap_or(full_hours.saturating_mul(3600)),
            diff_interval: env_u64_optional("WAL_BACKUP_DIFF_INTERVAL_SECONDS")
                .unwrap_or(diff_hours.saturating_mul(3600)),
            heartbeat_disabled: env::var("WAL_HEARTBEAT_DISABLED")
                .ok()
                .map(|s| s == "1" || s.eq_ignore_ascii_case("true"))
                .unwrap_or(false),
            lag_threshold_segments: env_u64("WAL_LAG_GAP_THRESHOLD_SEGMENTS", 32),
            catalog_verify_interval: env_u64("WAL_BACKUP_CATALOG_VERIFY_INTERVAL_SECONDS", 3600),
            full_retry_backoff: env_u64("WAL_BACKUP_FULL_RETRY_BACKOFF_SECONDS", 600),
            initial_full_retry_backoff: env_u64(
                "WAL_BACKUP_INITIAL_FULL_RETRY_BACKOFF_SECONDS",
                30,
            ),
            stanza_create_interval: env_u64("WAL_BACKUP_STANZA_CREATE_INTERVAL_SECONDS", 3600),
            half_stanza_confirm: env_u64("WAL_BACKUP_HALF_STANZA_CONFIRM_SECONDS", poll_interval),
            stall: StallConfig::from_env(),
        }
    }
}

fn env_u64(key: &str, default: u64) -> u64 {
    env_u64_optional(key).unwrap_or(default)
}

fn env_u64_optional(key: &str) -> Option<u64> {
    env::var(key).ok().and_then(|s| s.parse::<u64>().ok())
}

/// Snapshot of `pg_stat_archiver` for a single iteration.
#[derive(Default, Clone)]
struct ArchiverStats {
    failed_count: i64,
    last_archived_epoch: i64,
    last_failed_epoch: i64,
    /// 24-char hex WAL filename of the most-recent segment Postgres handed
    /// off to the archive process. Empty when `pg_stat_archiver` reports
    /// NULL (cluster just started, never archived). Used by the LSN-lag
    /// probe to compare against `pgbackrest info`'s repo high-water.
    last_archived_wal: String,
    /// 24-char hex WAL filename of the most-recent failed archive attempt.
    /// Sticky until postgres restart — always check `last_failed_epoch >
    /// last_archived_epoch` before acting on it to confirm the failure is
    /// currently active rather than historical.
    last_failed_wal: String,
    /// `0x100000000 / wal_segment_size` — how many WAL segments fit per
    /// XLogId. Default 256 for the standard 16 MiB segsize. Postgres
    /// allows any power-of-2 between 1 MiB and 1 GiB at initdb (via
    /// `initdb --wal-segsize=N`), so hardcoding 256 would mis-scale lag
    /// by `(default / actual)` on non-default clusters. Carried alongside
    /// `failed_count` so every consumer sees a single coherent snapshot.
    segments_per_log_file: u64,
}

/// Default segments-per-XLogId for a 16 MiB wal_segment_size — used as a
/// safe pre-query placeholder before `refresh_archiver_stats` fills the
/// real value. 0x100000000 / 16777216 = 256.
const DEFAULT_SEGMENTS_PER_LOG_FILE: u64 = 256;

/// Spawn the watcher as a tokio task. Returns immediately. Bails (logs
/// and exits the task) if WAL_ARCHIVE_BUCKET is unset.
///
/// Supervisor: `run()` is wrapped in a respawn loop. Each respawn cycle
/// launches one `tokio::task::spawn(run())` task whose lifetime spans the
/// entire watcher main loop (all iterations); if any iteration inside
/// the task panics or returns Err, the task ends, the supervisor logs
/// the cause, and `tokio::time::sleep(5s)` later it spawns a fresh
/// task. The boundary is at *task lifetime* — not per iteration —
/// which gives panic isolation from the rest of patroni-runner (a
/// panic in `run` surfaces as `JoinError::is_panic()` on this side
/// rather than aborting the host process). State that needs to
/// persist across respawns lives on disk (`.pgbackrest_backup_state`
/// + `.pgbackrest_gap_pending`), so a fresh task picks up the
/// in-flight recovery state where the old one left off.
pub fn spawn(data_dir: String) {
    spawn_with_mode(data_dir, WatcherMode::Patroni);
}

/// [`spawn`] for an explicit boot mode. postgres-wrapper's standalone
/// branch runs the watcher with [`WatcherMode::Standalone`].
pub fn spawn_with_mode(data_dir: String, mode: WatcherMode) {
    if env::var("WAL_ARCHIVE_BUCKET")
        .ok()
        .filter(|s| !s.is_empty())
        .is_none()
    {
        return;
    }

    tokio::spawn(async move {
        loop {
            let dd = data_dir.clone();
            let h = tokio::task::spawn(async move { run(dd, mode).await });
            match h.await {
                Ok(Ok(())) => {
                    warn!("pgbackrest-watcher: returned unexpectedly; restarting in 5s")
                }
                Ok(Err(e)) => {
                    warn!(error = %e, "pgbackrest-watcher: failed; restarting in 5s")
                }
                Err(e) if e.is_panic() => {
                    warn!(panic = ?e, "pgbackrest-watcher: panicked; restarting in 5s")
                }
                Err(e) => {
                    warn!(error = %e, "pgbackrest-watcher: task was cancelled; restarting in 5s")
                }
            }
            tokio::time::sleep(Duration::from_secs(5)).await;
        }
    });
}

async fn run(data_dir: String, mode: WatcherMode) -> Result<()> {
    let config = WatcherConfig::from_env();
    info!(
        mode = ?mode,
        poll = config.poll_interval,
        initial_poll = config.initial_poll_interval,
        full = config.full_interval,
        diff = config.diff_interval,
        gap_recovery_backoff = config.gap_recovery_backoff,
        heartbeat_disabled = config.heartbeat_disabled,
        lag_threshold_segments = config.lag_threshold_segments,
        "pgbackrest-watcher: starting"
    );

    // HTTP client used to ask Patroni "are we the leader right now". 5s
    // timeout because the API is local and any latency above that
    // probably means Patroni is wedged — we skip backups in that case
    // anyway via the "not leader" path.
    let client = Coordinator {
        http: super::rest::client(Duration::from_secs(5))?,
        mode,
    };

    if let Err(e) = migrate_legacy_state_field_names(&format!("{data_dir}/{STATE_FILENAME}")) {
        warn!(error = %e, "pgbackrest-watcher: state: renaming legacy field names failed; retrying at the next start");
    }

    loop {
        watcher_iteration(&data_dir, &config, &client).await;
        let state_path = format!("{data_dir}/{STATE_FILENAME}");
        let interval = if read_state_field(&state_path, "last_full_at").is_none() {
            config.initial_poll_interval
        } else {
            config.poll_interval
        };
        tokio::time::sleep(Duration::from_secs(interval)).await;
    }
}

async fn watcher_iteration(data_dir: &str, config: &WatcherConfig, client: &Coordinator) {
    // Sync per-cluster repo path on every iteration. The marker may not
    // exist on the very first iteration if patroni-runner's bootstrap
    // subshell hasn't run yet; later iterations pick it up.
    sync_repo_path_from_marker(data_dir);

    if !pg_isready().await {
        // Routine during bootstrap/clone, where this can fire every poll
        // for minutes at INFO — debug-only to avoid drowning out real signal.
        debug!("pgbackrest-watcher: iteration skipped (pg_isready=fail)");
        return;
    }

    // Leader check — every iteration. Replica skips backups; new leader
    // takes over within one poll cycle after failover. Standalone: the
    // local server being primary is the whole answer.
    match client.mode.leader_probe() {
        LeaderProbe::PatroniRestApi => match is_patroni_leader(client).await {
            Ok(true) => {}
            Ok(false) => {
                info!("pgbackrest-watcher: iteration skipped (not the primary)");
                return;
            }
            Err(e) => {
                warn!(error = %e, "pgbackrest-watcher: iteration skipped (could not check whether this node is the primary)");
                return;
            }
        },
        LeaderProbe::LocalPrimary => match pg_is_in_recovery().await {
            Ok(false) => {}
            Ok(true) => {
                info!("pgbackrest-watcher: iteration skipped (standalone server is in recovery)");
                return;
            }
            Err(e) => {
                warn!(error = %e, "pgbackrest-watcher: iteration skipped (standalone primary probe failed)");
                return;
            }
        },
    }

    // Standby check via pg_is_in_recovery() — second-line guarantee
    // beyond the Patroni leader API. A node could be in standby mode
    // briefly after promotion before pg_is_in_recovery() flips, or
    // could be Patroni-leader but Postgres-recovery during a contended
    // failover. Skip in either case.
    match pg_is_in_recovery().await {
        Ok(true) => {
            info!("pgbackrest-watcher: iteration skipped (pg_is_in_recovery)");
            return;
        }
        Ok(false) => {}
        Err(e) => {
            warn!(error = %e, "pgbackrest-watcher: iteration skipped (in_recovery probe failed)");
            return;
        }
    }

    if finalize_pending_wal_regression_migration_if_needed(data_dir, client).await {
        return;
    }

    if let Err(e) = converge_repo_path_with_patroni_dcs(data_dir, client).await {
        warn!(error = %e, "pgbackrest-watcher: failed to converge repo path with etcd");
    }

    if !config.heartbeat_disabled {
        emit_wal_heartbeat().await;
    }

    let stats = match refresh_archiver_stats().await {
        Ok(s) => s,
        Err(e) => {
            warn!(error = %e, "pgbackrest-watcher: pg_stat_archiver query failed (transient)");
            return;
        }
    };

    // Stanza health — every iteration. `pgbackrest info` (no lock) says
    // whether the stanza is whole; stanza-create runs on the spot when it is
    // not, so a broken stanza is fixed on the next poll rather than waiting up
    // to catalog_verify_interval, and once per stanza_create_interval
    // otherwise.
    stanza_create_step(data_dir, config, client, &stats).await;

    adopt_backup_history_from_catalog(data_dir).await;

    // Gap-recovery state machine — detects WAL/catalog divergence and
    // drives the kick-and-diff sequence. Runs every iteration;
    // pgbackrest info is cheap enough that throttling isn't worth the
    // false-negative window the earlier throttled version introduced.
    gap_recovery_step(data_dir, config, client, &stats).await;

    // Catalog verification — once a full is on record, periodically confirm S3
    // actually has one. May clear last_full_at (catalog says no full, or a
    // persistently-broken backup.info while WAL keeps flowing), in which case
    // the decide_action below sees no full and re-fires NEEDS_INITIAL_BACKUP.
    catalog_verify_step(data_dir, config).await;

    let action = decide_action(data_dir, config, &stats);
    match action {
        Action::None { reason } => {
            info!(reason = %reason, "pgbackrest-watcher: no action");
        }
        Action::Full | Action::Diff => {
            run_backup(data_dir, config, action, &stats).await;
        }
    }
}

fn sync_repo_path_from_marker(data_dir: &str) {
    let marker = format!("{data_dir}/{REPO_PATH_MARKER}");
    if let Ok(value) = fs::read_to_string(&marker) {
        let trimmed = value.trim();
        if crate::pgbackrest::repo_path_is_usable(trimmed) {
            env::set_var("PGBACKREST_REPO1_PATH", trimmed);
        }
    }
}

async fn pg_isready() -> bool {
    let res = Command::new("pg_isready")
        .args([
            "-h",
            "127.0.0.1",
            "-p",
            "5432",
            "-U",
            crate::local_superuser().as_str(),
            "-q",
        ])
        .env_remove("PGHOST")
        .env_remove("PGPORT")
        .status()
        .await;
    matches!(res, Ok(s) if s.success())
}

/// Patroni's `/leader` returns HTTP 200 only on the leader; non-leaders
/// (and unhealthy nodes) get 503. This is the canonical "am I leader"
/// check used by HAProxy too.
async fn is_patroni_leader(client: &Coordinator) -> Result<bool> {
    let resp = client.http.get(PATRONI_LEADER_URL).send().await?;
    Ok(resp.status() == 200)
}

async fn pg_is_in_recovery() -> Result<bool> {
    let out = Command::new("psql")
        .args([
            "-U",
            crate::local_superuser().as_str(),
            "-h",
            "/var/run/postgresql",
            "-tAXq",
            "-c",
            "SELECT pg_is_in_recovery()",
        ])
        .env_remove("PGHOST")
        .env_remove("PGPORT")
        .output()
        .await?;
    if !out.status.success() {
        anyhow::bail!(
            "pg_is_in_recovery failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim() == "t")
}

async fn refresh_archiver_stats() -> Result<ArchiverStats> {
    // Combined query: pg_stat_archiver columns + wal_segment_size in 8 KiB
    // pages (pg_settings's PGC_INTERNAL unit for this GUC). Folding both
    // into a single round-trip keeps watcher iteration cheap.
    //
    // COALESCE WAL names to '-' so split_whitespace() doesn't collapse an
    // empty trailing column into the preceding one and corrupt the bind.
    // The sentinel is stripped below.
    let out = Command::new("psql")
        .args([
            "-U",
            crate::local_superuser().as_str(),
            "-h",
            "/var/run/postgresql",
            "-tAXq",
            "-F",
            " ",
            "-c",
            "SELECT failed_count, \
             COALESCE(EXTRACT(EPOCH FROM last_archived_time)::bigint, 0), \
             COALESCE(EXTRACT(EPOCH FROM last_failed_time)::bigint, 0), \
             COALESCE(last_archived_wal, '-'), \
             COALESCE(last_failed_wal, '-'), \
             (SELECT setting::bigint FROM pg_settings WHERE name = 'wal_segment_size') \
             FROM pg_stat_archiver",
        ])
        .env_remove("PGHOST")
        .env_remove("PGPORT")
        .output()
        .await?;
    if !out.status.success() {
        anyhow::bail!(
            "pg_stat_archiver query failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
    let stdout = String::from_utf8_lossy(&out.stdout);
    let line = stdout.lines().next().unwrap_or("").trim();
    if line.is_empty() {
        anyhow::bail!("pg_stat_archiver returned empty result");
    }
    let parts: Vec<&str> = line.split_whitespace().collect();
    if parts.len() < 6 {
        anyhow::bail!("pg_stat_archiver malformed: {line}");
    }
    let sentinel_to_empty = |s: &str| {
        if s == "-" {
            String::new()
        } else {
            s.to_string()
        }
    };
    // wal_segment_size is reported as the number of 8 KiB pages per
    // segment. Convert to bytes, then to segments-per-XLogId. Fall back
    // to the default (256 = 16 MiB segsize) on any parse failure; that's
    // strictly better than panicking, and a wrong-by-power-of-2 scaling
    // gets the watcher firing on a slightly different threshold rather
    // than not at all.
    let segments_per_log_file = parts[5]
        .parse::<u64>()
        .ok()
        .filter(|&p| p > 0)
        .and_then(|pages_per_segment| {
            let bytes = pages_per_segment.checked_mul(8 * 1024)?;
            if bytes == 0 || 0x1_0000_0000u64 % bytes != 0 {
                return None;
            }
            Some(0x1_0000_0000u64 / bytes)
        })
        .unwrap_or(DEFAULT_SEGMENTS_PER_LOG_FILE);
    Ok(ArchiverStats {
        failed_count: parts[0].parse().unwrap_or(0),
        last_archived_epoch: parts[1].parse().unwrap_or(0),
        last_failed_epoch: parts[2].parse().unwrap_or(0),
        last_archived_wal: sentinel_to_empty(parts[3]),
        last_failed_wal: sentinel_to_empty(parts[4]),
        segments_per_log_file,
    })
}

/// Emit a tiny non-transactional WAL record so archive_timeout=60 has
/// something to flush on idle DBs. Without this, idle Postgres never
/// advances the LSN, archive_timeout never forces a segment switch, and
/// pg_stat_archiver.last_archived_time stalls until the next CHECKPOINT
/// (default 5 min). Failure is non-fatal — a temporary blocked emit
/// just postpones the next switch by one tick. Mirrors postgres-ssl
/// PR #45.
async fn emit_wal_heartbeat() {
    let _ = Command::new("psql")
        .args([
            "-U",
            crate::local_superuser().as_str(),
            "-h",
            "/var/run/postgresql",
            "-tAXq",
            "-c",
            "SELECT pg_logical_emit_message(false, 'rwy_pitr_heartbeat', '')",
        ])
        .env_remove("PGHOST")
        .env_remove("PGPORT")
        .output()
        .await;
}

/// Reduce a `pg_stat_archiver.last_archived_wal` value to the plain 24-char
/// hex WAL segment it refers to, or None when it names no segment.
///
/// archive_command is handed more than plain segments, and pg_stat_archiver
/// records whichever file went through last:
///   * `000000010000000000000005`                 — a plain segment
///   * `000000010000000000000005.00000028.backup` — a backup label, archived
///     right after every `pg_backup_stop`
///   * `000000010000000000000005.partial`         — a partial segment,
///     archived when a standby is promoted
///   * `00000002.history`                         — a timeline history file,
///     also written at promotion
///
/// The first three all name a segment that has been handed off, so they
/// reduce to it. A history file names no segment at all.
///
/// Feeding the raw value to `segment_to_number` rejected everything but the
/// first form, which made `probe_catalog_max` fail for the whole window
/// between a backup label being archived and the next plain segment — on a
/// quiet database, an unbounded one. Observed in CI as
/// `malformed last_archived_wal: 00000002000000000000000D.00000028.backup`.
fn archived_wal_segment(wal: &str) -> Option<&str> {
    let base = wal.split('.').next().unwrap_or(wal);
    (base.len() == 24 && base.chars().all(|c| c.is_ascii_hexdigit())).then_some(base)
}

/// 24-char hex WAL filename → absolute segment count.
/// `segments_per_log_file` = `0x100000000 / wal_segment_size`; the caller
/// (always sourced from `ArchiverStats.segments_per_log_file`) carries
/// the cluster's actual GUC value rather than the 256 hardcode, so a
/// cluster initdb'd with `--wal-segsize=N` (legal between 1 MiB and 1
/// GiB, powers of 2) computes lag correctly. Returns None on malformed
/// input so callers short-circuit. Strict shape + hex check avoids
/// letting a stray non-hex character feed `u64::from_str_radix` and
/// surface a parse error to the watcher loop.
fn segment_to_number(wal: &str, segments_per_log_file: u64) -> Option<u64> {
    if wal.len() != 24 || !wal.chars().all(|c| c.is_ascii_hexdigit()) {
        return None;
    }
    let log = u64::from_str_radix(&wal[8..16], 16).ok()?;
    let seg = u64::from_str_radix(&wal[16..24], 16).ok()?;
    Some(log * segments_per_log_file + seg)
}

/// Probe state passed to `gap_recovery_step` and returned for tests.
/// `catalog_max` is None when the catalog has no archive entries for the
/// current timeline yet (fresh stanza); `Err` from `probe_catalog_max`
/// is "pgbackrest info failed" — leave state alone.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
struct CatalogProbe {
    catalog_max: Option<String>,
    lag: u64,
}

/// Parse `pgbackrest info --output=json` and extract the lex-max archive
/// segment whose first 8 hex chars match `tl_hex`. Returns None when the
/// timeline isn't in the catalog (legitimate "fresh stanza" case).
/// Bubbles up serde_json errors so the caller distinguishes "no entries"
/// from "couldn't parse" — the previous substring-based extractor
/// collapsed both into "lag=0" and silently masked real wedges.
fn parse_catalog_max(info_json: &str, tl_hex: &str) -> Result<Option<String>> {
    let v: serde_json::Value = serde_json::from_str(info_json)?;
    let stanzas = v
        .as_array()
        .ok_or_else(|| anyhow::anyhow!("pgbackrest info JSON top-level not an array"))?;
    let mut best: Option<String> = None;
    for stanza in stanzas {
        let Some(archives) = stanza.get("archive").and_then(|a| a.as_array()) else {
            continue;
        };
        for archive in archives {
            let Some(max) = archive.get("max").and_then(|m| m.as_str()) else {
                continue;
            };
            if max.len() != 24 || !max.chars().all(|c| c.is_ascii_hexdigit()) {
                continue;
            }
            if &max[..8] != tl_hex {
                continue;
            }
            match &best {
                None => best = Some(max.to_string()),
                Some(prev) if max > prev.as_str() => best = Some(max.to_string()),
                _ => {}
            }
        }
    }
    Ok(best)
}

/// Run `pgbackrest info` and extract the catalog max for the current
/// timeline plus computed lag. Returns Err on transient probe failure
/// (`pgbackrest info` errored or stdout didn't parse) so the caller
/// leaves any in-flight state alone.
async fn probe_catalog_max(stats: &ArchiverStats) -> Result<CatalogProbe> {
    if stats.last_archived_wal.is_empty() {
        return Ok(CatalogProbe::default());
    }
    let segment = match archived_wal_segment(&stats.last_archived_wal) {
        Some(seg) => seg,
        None => {
            // A timeline history file is the one legitimate last_archived_wal
            // that names no segment; anything else here means our reading of
            // pg_stat_archiver is wrong and is worth saying out loud. Neither
            // is an S3 failure, so both return "nothing to measure this
            // iteration" instead of Err: the caller reads Err as an S3
            // blackout and can pkill a perfectly healthy async daemon.
            if !stats.last_archived_wal.ends_with(".history") {
                warn!(
                    last_archived_wal = %stats.last_archived_wal,
                    "pgbackrest-watcher: last_archived_wal names no WAL segment; skipping the lag probe this iteration"
                );
            }
            return Ok(CatalogProbe::default());
        }
    };
    let handed_off = segment_to_number(segment, stats.segments_per_log_file).ok_or_else(|| {
        anyhow::anyhow!("malformed last_archived_wal: {}", stats.last_archived_wal)
    })?;

    let info_json = pgbackrest_info_json().await.ok_or_else(|| {
        anyhow::anyhow!("pgbackrest info errored, timed out, or returned empty output")
    })?;
    let tl_hex = &segment[..8];
    let catalog_max = parse_catalog_max(&info_json, tl_hex)?;
    let lag = match catalog_max
        .as_deref()
        .and_then(|w| segment_to_number(w, stats.segments_per_log_file))
    {
        Some(n) => handed_off.saturating_sub(n),
        None => 0,
    };
    Ok(CatalogProbe { catalog_max, lag })
}

/// Three-state result of probing whether the S3 catalog holds a full backup.
/// Mirrors postgres-ssl's `catalog_check_backup` rc=0/1/2 contract.
#[derive(Debug, PartialEq, Eq)]
enum CatalogBackupState {
    /// At least one `type == "full"` entry in the catalog.
    FullPresent,
    /// pgbackrest exited 0, JSON parsed, no full present (conclusive).
    NoFull,
    /// pgbackrest errored / timed out / empty / unparseable output — could be
    /// an S3 outage, auth failure, or a rejected backup.info. NOT proof of
    /// "no full"; the caller must not clear local state on this alone.
    Inconclusive,
}

/// Returns true if any stanza in `pgbackrest info --output=json` carries a
/// backup with `type == "full"`. Bubbles up serde_json errors so the caller
/// can treat a parse failure as inconclusive rather than "no full" (the
/// distinction the deadlock breaker hinges on).
fn parse_has_full(info_json: &str) -> Result<bool> {
    let v: serde_json::Value = serde_json::from_str(info_json)?;
    let stanzas = v
        .as_array()
        .ok_or_else(|| anyhow::anyhow!("pgbackrest info JSON top-level not an array"))?;
    for stanza in stanzas {
        let Some(backups) = stanza.get("backup").and_then(|b| b.as_array()) else {
            continue;
        };
        for backup in backups {
            if backup.get("type").and_then(|t| t.as_str()) == Some("full") {
                return Ok(true);
            }
        }
    }
    Ok(false)
}

/// Run `pgbackrest info --output=json` against repo1 and return stdout.
/// `None` on timeout (60 s), spawn failure, non-zero exit, or empty output —
/// callers treat all of those as inconclusive.
async fn pgbackrest_info_json() -> Option<String> {
    let mut command = Command::new("pgbackrest");
    command
        .args(["--stanza=main", "--repo=1", "info", "--output=json"])
        .env_remove("PGHOST")
        .env_remove("PGPORT");
    bounded_info_output(&mut command, Duration::from_secs(60)).await
}

/// Drain stdout while waiting, and kill/reap an expired probe explicitly.
async fn bounded_info_output(command: &mut Command, limit: Duration) -> Option<String> {
    use std::process::Stdio;
    use tokio::io::AsyncReadExt;
    let mut child = command
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .ok()?;
    let mut stdout = child.stdout.take()?;
    let mut read = tokio::spawn(async move {
        let mut bytes = Vec::new();
        stdout.read_to_end(&mut bytes).await.map(|_| bytes)
    });
    let result = tokio::time::timeout(limit, async {
        let status = child.wait().await.ok()?;
        if !status.success() {
            return None;
        }
        let bytes = (&mut read).await.ok()?.ok()?;
        Some(String::from_utf8_lossy(&bytes).into_owned())
    })
    .await;
    match result {
        Ok(Some(output)) if !output.trim().is_empty() => Some(output),
        _ => {
            read.abort();
            let _ = child.kill().await;
            None
        }
    }
}

/// Probe the S3 catalog for repo1 and classify into the three states above.
async fn catalog_check_backup() -> CatalogBackupState {
    let Some(info_json) = pgbackrest_info_json().await else {
        return CatalogBackupState::Inconclusive;
    };
    match parse_has_full(&info_json) {
        Ok(true) => CatalogBackupState::FullPresent,
        Ok(false) => CatalogBackupState::NoFull,
        Err(_) => CatalogBackupState::Inconclusive,
    }
}

/// Newest full / diff backup stop times (epoch seconds) across all stanzas
/// in `pgbackrest info --output=json`. Bubbles up serde_json errors so the
/// caller can treat a parse failure as inconclusive.
fn parse_latest_backup_stops(info_json: &str) -> Result<(Option<i64>, Option<i64>)> {
    let v: serde_json::Value = serde_json::from_str(info_json)?;
    let stanzas = v
        .as_array()
        .ok_or_else(|| anyhow::anyhow!("pgbackrest info JSON top-level not an array"))?;
    let mut full: Option<i64> = None;
    let mut diff: Option<i64> = None;
    for stanza in stanzas {
        let Some(backups) = stanza.get("backup").and_then(|b| b.as_array()) else {
            continue;
        };
        for backup in backups {
            let Some(stop) = backup
                .get("timestamp")
                .and_then(|t| t.get("stop"))
                .and_then(|s| s.as_i64())
            else {
                continue;
            };
            match backup.get("type").and_then(|t| t.as_str()) {
                Some("full") => full = full.max(Some(stop)),
                Some("diff") => diff = diff.max(Some(stop)),
                _ => {}
            }
        }
    }
    Ok((full, diff))
}

/// What `adopt_backup_history_from_catalog` should do with local state,
/// given the two cheap local-state guards plus (if fetched) the S3
/// catalog's `pgbackrest info` JSON. Split out as a pure function so every
/// branch is unit-testable without shelling out to pgbackrest.
#[derive(Debug, PartialEq, Eq)]
enum AdoptDecision {
    /// Local state already has a full, or a WAL_REGRESSION migration is
    /// pending — decide_action (or the migration) already owns this node.
    NotApplicable,
    /// The probe itself couldn't confirm either way (S3 hiccup, timeout,
    /// unparseable JSON). NOT proof the catalog is empty — the caller
    /// should back off before falling through to NEEDS_INITIAL_BACKUP
    /// rather than treat one bad read as "nothing to adopt".
    Inconclusive,
    /// Probe succeeded and conclusively found no full — a genuinely fresh
    /// stanza. NEEDS_INITIAL_BACKUP fires without delay (an empty cluster
    /// has zero backup protection) unless a failure marker is already on
    /// record — and FreshStanza must NOT clear that marker: after a failed
    /// initial full the catalog stays empty, so every iteration reads
    /// FreshStanza, and clearing here would erase run_backup's retry backoff
    /// and hot-loop full attempts against a broken S3.
    FreshStanza,
    Adopt {
        last_full_at: i64,
        last_diff_at: Option<i64>,
    },
}

fn decide_adopt_backup_history(
    has_local_full: bool,
    wal_regression_pending: bool,
    info_json: Option<&str>,
) -> AdoptDecision {
    if has_local_full || wal_regression_pending {
        return AdoptDecision::NotApplicable;
    }
    let Some(info_json) = info_json else {
        return AdoptDecision::Inconclusive;
    };
    let Ok((full_stop, diff_stop)) = parse_latest_backup_stops(info_json) else {
        return AdoptDecision::Inconclusive;
    };
    let Some(full_stop) = full_stop else {
        return AdoptDecision::FreshStanza;
    };
    AdoptDecision::Adopt {
        last_full_at: full_stop,
        last_diff_at: diff_stop.filter(|d| *d > full_stop),
    }
}

/// A node that has never run a backup (a lifelong replica winning its first
/// election) has an empty local state file even when the stanza already
/// holds backups taken by previous leaders. Left alone, its first leader
/// iteration reads `last_full_at` as absent and fires NEEDS_INITIAL_BACKUP —
/// a full-volume read at the exact moment of promotion, competing with
/// production queries and any member mid-rewind/mid-clone against this
/// node. Instead, seed `last_full_at`/`last_diff_at` from the catalog's
/// newest full/diff stop times so the periodic cadence continues where the
/// previous leader left off. A genuinely fresh stanza (no full in the
/// catalog) still takes the initial full.
///
/// The moment right after promotion is exactly when a `pgbackrest info`
/// probe is most likely to hit a one-off transient hiccup (network still
/// settling, S3 briefly unreachable) — observed in practice. A single
/// inconclusive probe used to fall straight through to decide_action's
/// NEEDS_INITIAL_BACKUP, which fires immediately with no backoff on a
/// first attempt, defeating the whole point of this function. Now an
/// inconclusive probe writes the same `last_full_failure_at` marker
/// `run_backup` writes on a real failed backup, so decide_action's
/// existing `initial_full_retry_backoff` gate gives the probe several more
/// iterations (at the fast initial-poll cadence) to succeed before falling
/// back to taking a full.
async fn adopt_backup_history_from_catalog(data_dir: &str) {
    let state_path = format!("{data_dir}/{STATE_FILENAME}");
    let has_local_full = read_state_field(&state_path, "last_full_at").is_some();
    // Mirror decide_action's migration guard: mid WAL_REGRESSION archive-path
    // migration, `last_full_at` was deliberately cleared to force a full on
    // the NEW repo path. `apply_active_path` flips the local marker/env early
    // in that migration (before finalize_wal_regression_migration completes),
    // so `pgbackrest info` is usually already reading the new (empty) path by
    // the time this would matter — but if `apply_active_path` itself fails
    // mid-migration, env can still point at the OLD path while the pending
    // marker stays set. Skip adoption for the whole window rather than lean
    // on that ordering.
    let wal_regression_pending =
        read_state_field(&state_path, "archive_migration_pending_new_path").is_some();
    if has_local_full || wal_regression_pending {
        return;
    }
    let info_json = pgbackrest_info_json().await;
    let decision =
        decide_adopt_backup_history(has_local_full, wal_regression_pending, info_json.as_deref());
    apply_adopt_decision(&state_path, decision, now_epoch());
}

/// Applies an `AdoptDecision` to the on-disk state file. No pgbackrest
/// calls here — fetching `info_json` is `adopt_backup_history_from_catalog`'s
/// job; this is purely the state-file side, split out (and clock-injected
/// via `now`) so it's unit-testable against a real temp file without
/// shelling out or racing wall-clock resolution.
///
/// Every decision that reaches this function logs its outcome, so a
/// freshly promoted leader's first iterations read as a clear adoption
/// narrative in the deploy logs. NotApplicable is the exception: it's
/// short-circuited at the caller before the probe, and decide_action's
/// per-iteration no-action line already reports both of its causes
/// (`all gates clean (last_full=…)` / `wal_regression migration pending`).
fn apply_adopt_decision(state_path: &str, decision: AdoptDecision, now: i64) {
    match decision {
        AdoptDecision::NotApplicable => {}
        AdoptDecision::FreshStanza => {
            info!(
                "pgbackrest-watcher: catalog conclusively holds no full — nothing to adopt; \
                 initial full will fire via decide_action, honoring any existing retry backoff"
            );
        }
        AdoptDecision::Inconclusive => {
            // Stamp the marker only on the FIRST inconclusive probe.
            // Refreshing it on every subsequent inconclusive iteration would
            // perpetually push the backoff deadline forward, masking a
            // genuinely longer-lived S3 outage from ever falling through to
            // NEEDS_INITIAL_BACKUP at all. Leaving it untouched once set
            // gives a single bounded initial_full_retry_backoff grace
            // window from the first hiccup, not a sliding one.
            if read_state_field(state_path, "last_full_failure_at").is_none() {
                let _ = write_state_field(state_path, "last_full_failure_at", &now.to_string());
                info!(
                    "pgbackrest-watcher: adoption probe inconclusive; stamped failure marker \
                     to hold the initial full for the retry backoff"
                );
            } else {
                info!(
                    "pgbackrest-watcher: adoption probe inconclusive again; backoff marker \
                     unchanged"
                );
            }
        }
        AdoptDecision::Adopt {
            last_full_at,
            last_diff_at,
        } => {
            if let Err(e) = write_state_field(state_path, "last_full_at", &last_full_at.to_string())
            {
                warn!(error = %e, "pgbackrest-watcher: failed to adopt last_full_at from catalog");
                return;
            }
            // Mirror the catalog for the whole pair: with no catalog diff
            // newer than the adopted full, clear any stale local last_diff_at
            // so the diff cadence anchors on the adopted full.
            let diff_value = last_diff_at.map(|d| d.to_string()).unwrap_or_default();
            let _ = write_state_field(state_path, "last_diff_at", &diff_value);
            // Clear any soft-failure marker left by a prior inconclusive
            // probe — mirrors run_backup's success-clears-failure convention.
            let _ = write_state_field(state_path, "last_full_failure_at", "");
            // The probe above already confirmed FullPresent, so stamp
            // last_catalog_verify_at now — otherwise catalog_verify_step
            // (which runs later this same iteration) sees no
            // last_catalog_verify_at on record and immediately re-probes S3
            // a second time for the same answer.
            let _ = write_state_field(state_path, "last_catalog_verify_at", &now.to_string());
            info!(
                last_full_at,
                last_diff_at = ?last_diff_at,
                "pgbackrest-watcher: adopted backup history from S3 catalog (no local state)"
            );
        }
    }
}

/// Re-run the catalog probe with stderr captured and log the exit code + a
/// short tail. `catalog_check_backup` discards stderr, so a persistently
/// rejected backup.info is otherwise invisible — called only when the
/// deadlock breaker trips, so the extra `pgbackrest info` is paid at most
/// once per self-heal.
async fn log_catalog_probe_error() {
    let out = tokio::time::timeout(
        Duration::from_secs(60),
        Command::new("pgbackrest")
            .args(["--stanza=main", "--repo=1", "info", "--output=json"])
            .env_remove("PGHOST")
            .env_remove("PGPORT")
            .output(),
    )
    .await;
    match out {
        Ok(Ok(o)) => {
            let rc = o.status.code().unwrap_or(-1);
            let stderr: String = String::from_utf8_lossy(&o.stderr)
                .replace('\n', " ")
                .chars()
                .take(300)
                .collect();
            warn!(
                rc = rc,
                stderr = %stderr,
                "pgbackrest-watcher: catalog probe diagnostic"
            );
        }
        _ => warn!("pgbackrest-watcher: catalog probe diagnostic: pgbackrest info timed out or failed to spawn"),
    }
}

/// State field holding the epoch of the watcher's last stanza-create run,
/// whatever its outcome. Empty/absent = never.
const LAST_STANZA_CREATE_FIELD: &str = "last_stanza_create_at";

/// What `pgbackrest info` says about the stanza on repo1.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StanzaProbe {
    /// `backup.info` and `archive.info` both loaded: status 0 ("ok") or 2
    /// ("no valid backups").
    Whole,
    /// They did not: status 1 ("missing stanza path"), 3 ("missing stanza
    /// data"), 99 (an error reading the repo or an info file), or any other
    /// code.
    NotWhole,
    /// No answer: killed by the timeout, a non-zero exit, or output with no
    /// status code for the stanza.
    NoAnswer,
}

/// Repo1's status code for stanza `main` in `pgbackrest info --output=json`
/// (src/command/info/info.c). `None` when the output is not JSON, has no
/// stanza `main`, or carries no numeric status code for it.
fn parse_stanza_status_code(info_json: &str) -> Option<u64> {
    let v: serde_json::Value = serde_json::from_str(info_json).ok()?;
    v.as_array()?
        .iter()
        .find(|stanza| stanza.get("name").and_then(|n| n.as_str()) == Some("main"))?
        .get("status")?
        .get("code")?
        .as_u64()
}

fn classify_stanza_status(info_json: Option<&str>) -> StanzaProbe {
    match info_json.and_then(parse_stanza_status_code) {
        Some(0 | 2) => StanzaProbe::Whole,
        Some(_) => StanzaProbe::NotWhole,
        None => StanzaProbe::NoAnswer,
    }
}

/// Asks `pgbackrest info`, which takes no lock, what stanza-create would
/// find. Bounded at 30 s; an expired probe is killed and reaped.
async fn probe_stanza_status() -> StanzaProbe {
    let mut command = Command::new("pgbackrest");
    command
        .args(["--stanza=main", "--repo=1", "info", "--output=json"])
        .env_remove("PGHOST")
        .env_remove("PGPORT");
    let info_json = bounded_info_output(&mut command, Duration::from_secs(30)).await;
    classify_stanza_status(info_json.as_deref())
}

/// Whether the interval has passed since the last stanza-create run. No run
/// on record, an unreadable stamp or one from the future all count as due.
fn stanza_create_due(last_run: Option<i64>, now: i64, interval: u64) -> bool {
    match last_run.filter(|t| *t > 0 && *t <= now) {
        Some(last) => now - last >= interval as i64,
        None => true,
    }
}

/// Outcome of the stanza-create gate for one iteration.
#[derive(Debug, PartialEq, Eq)]
enum StanzaCreateGate {
    /// Run stanza-create now; the run has been stamped.
    Run,
    /// `pgbackrest info` reports a whole stanza and the interval has not
    /// passed. `sighting_ended` says whether a half-created sighting was on
    /// record and has been ended.
    Whole { sighting_ended: bool },
    /// `pgbackrest info` gave no answer and the interval has not passed.
    NoAnswer { last_run_age: i64 },
}

/// Decides whether stanza-create runs this iteration and records the run.
/// `probe` (`pgbackrest info`) is consulted only when the interval has not
/// passed since the last run:
///   - not whole → run now, and on every iteration until the stanza is whole;
///   - whole → no run; a half-created sighting in progress ends here, the
///     same as on a successful stanza-create. Otherwise a transient sighting
///     would stay on record until the next periodic run and let a later
///     sighting skip its confirmation window;
///   - no answer → no run: stanza-create would spend its timeout holding the
///     locks. Once the interval has passed it runs anyway, answer or not, so
///     a bucket that fails only `info` cannot keep it from running for longer
///     than that.
///
/// The stamp is written before the run, whatever its outcome, so a run that
/// fails with no answer from `info` is retried an interval later, not on the
/// next poll.
async fn stanza_create_gate<P, Fut>(
    state_path: &str,
    now: i64,
    interval: u64,
    probe: P,
) -> StanzaCreateGate
where
    P: FnOnce() -> Fut,
    Fut: std::future::Future<Output = StanzaProbe>,
{
    let last_run =
        read_state_field(state_path, LAST_STANZA_CREATE_FIELD).and_then(|s| s.parse::<i64>().ok());
    if !stanza_create_due(last_run, now, interval) {
        match probe().await {
            StanzaProbe::NotWhole => {}
            StanzaProbe::Whole => {
                return StanzaCreateGate::Whole {
                    sighting_ended: clear_half_stanza_sighting(state_path),
                };
            }
            StanzaProbe::NoAnswer => {
                return StanzaCreateGate::NoAnswer {
                    last_run_age: now - last_run.unwrap_or(now),
                };
            }
        }
    }
    let _ = write_state_field(state_path, LAST_STANZA_CREATE_FIELD, &now.to_string());
    StanzaCreateGate::Run
}

/// Runs `pgbackrest stanza-create` when the stanza needs it, and once every
/// `stanza_create_interval` regardless.
///
/// `stanza-create` is idempotent: on a whole stanza it does a few S3 reads
/// and exits 0. It holds the stanza's archive and backup locks for as long as
/// it runs (`lock-type: all` in pgBackRest's command definition), and
/// archive-push starts its async worker only once it gets the archive lock
/// (src/command/archive/push/push.c). While stanza-create waits on a slow
/// bucket, the segment Postgres is handing off waits with it and fails with
/// [082] at archive-timeout.
///
/// `pgbackrest info` takes no lock and reports what stanza-create would find
/// (`probe_stanza_status`), so it decides — see `stanza_create_gate`. A
/// broken stanza is still fixed on the next poll (~60 s) rather than waiting
/// up to `catalog_verify_interval`; on a whole one the repair left for the
/// periodic run is a missing `.info` / `.info.copy` twin, which `info` cannot
/// see because it reads either file. Logs only on failure.
///
/// A failure is also checked for a half-created stanza
/// (`half_created_stanza_kind`), the one stanza-create failure that retrying
/// never fixes; see `half_created_stanza_step`.
async fn stanza_create_step(
    data_dir: &str,
    config: &WatcherConfig,
    client: &Coordinator,
    stats: &ArchiverStats,
) {
    let state_path = format!("{data_dir}/{STATE_FILENAME}");
    match stanza_create_gate(
        &state_path,
        now_epoch(),
        config.stanza_create_interval,
        probe_stanza_status,
    )
    .await
    {
        StanzaCreateGate::Run => {}
        StanzaCreateGate::Whole { sighting_ended } => {
            if sighting_ended {
                info!("pgbackrest-watcher: half-created stanza: pgbackrest info reports a whole stanza; the earlier sighting was transient");
            }
            return;
        }
        StanzaCreateGate::NoAnswer { last_run_age } => {
            info!(
                "pgbackrest-watcher: stanza-create: waiting — pgbackrest info gave no answer (last run {last_run_age}s ago; runs regardless once {}s have passed)",
                config.stanza_create_interval
            );
            return;
        }
    }
    let result = tokio::time::timeout(
        Duration::from_secs(60),
        Command::new("pgbackrest")
            .args(["--stanza=main", "stanza-create"])
            .env_remove("PGHOST")
            .env_remove("PGPORT")
            .output(),
    )
    .await;
    match result {
        Ok(Ok(o)) if o.status.success() => {
            // A whole stanza ends any half-created sighting in progress: the
            // earlier sighting was a stanza-create caught between its writes.
            if clear_half_stanza_sighting(&state_path) {
                info!("pgbackrest-watcher: half-created stanza: stanza-create now succeeds; the earlier sighting was transient");
            }
        }
        Ok(Ok(o)) => {
            // pgBackRest writes ERROR/WARN lines to stderr and the rest of
            // its console log (log-level-console=info) to stdout; classify
            // and excerpt over both so neither the stream split nor the long
            // "command begin" preamble can hide the error.
            let output = format!(
                "{}\n{}",
                String::from_utf8_lossy(&o.stdout),
                String::from_utf8_lossy(&o.stderr)
            );
            let rc = o
                .status
                .code()
                .map_or_else(|| "signal".to_string(), |c| c.to_string());
            warn!(
                "pgbackrest-watcher: stanza-create: exited rc={rc}; {}",
                stanza_create_error_excerpt(&output)
            );
            if let Some(kind) = half_created_stanza_kind(&output) {
                half_created_stanza_step(data_dir, config, client, stats, kind).await;
            }
        }
        Ok(Err(e)) => warn!(error = %e, "pgbackrest-watcher: stanza-create invocation failed"),
        Err(_) => warn!("pgbackrest-watcher: stanza-create timed out"),
    }
}

/// State field holding the epoch of the first half-created-stanza sighting in
/// the current run of sightings. Empty/absent = none.
const HALF_STANZA_FIRST_SEEN_FIELD: &str = "half_stanza_first_seen_at";

/// Which of the two stanza info files is missing on repo1.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HalfStanzaKind {
    /// `archive.info` present, `backup.info` (and its `.copy`) missing — what
    /// an interrupted stanza-create leaves behind.
    BackupInfoMissing,
    /// `backup.info` present, `archive.info` (and its `.copy`) missing.
    ArchiveInfoMissing,
}

impl HalfStanzaKind {
    fn as_str(self) -> &'static str {
        match self {
            HalfStanzaKind::BackupInfoMissing => "backup.info-missing",
            HalfStanzaKind::ArchiveInfoMissing => "archive.info-missing",
        }
    }
}

/// Classifies stanza-create output as a half-created stanza on repo1.
///
/// pgBackRest's stanza-create (src/command/stanza/create.c) writes
/// `archive.info` (+ `.copy`) FIRST and `backup.info` (+ `.copy`) SECOND. A
/// stanza-create interrupted between the two — e.g. a container restarted
/// seconds into its first boot — leaves `archive.info` with no `backup.info`,
/// and from then on every stanza-create refuses to touch the repo:
///
/// ```text
/// ERROR: [055]: archive.info exists but backup.info is missing on repo1
///        HINT: this may be a symptom of repository corruption!
/// ```
///
/// archive-push keeps working (it only needs `archive.info`), but every backup
/// fails loading `backup.info`, so the cluster archives WAL with no base
/// backup to replay it onto — zero restorable points, indefinitely.
/// run_backup's exit-55 → stanza-create → retry cannot help: that
/// stanza-create is the one refusing.
///
/// The symmetric "backup.info exists but archive.info is missing" is the same
/// dead end from the other side: archive-push needs `archive.info`, so WAL
/// stops reaching the repo and every backup's archive check fails with it. It
/// cannot come out of an interrupted stanza-create (`archive.info` is written
/// first), so something removed `archive.info`; whatever backups remain at
/// that path stay there untouched, and a fresh path is the only place new
/// ones can be taken.
///
/// Only repo1 counts: it is the cluster's own bucket and the only repo this
/// watcher writes. On a fork the same message "on repo2" names the source's
/// bucket, which moving repo1 would not fix.
fn half_created_stanza_kind(output: &str) -> Option<HalfStanzaKind> {
    if output.contains("archive.info exists but backup.info is missing on repo1") {
        Some(HalfStanzaKind::BackupInfoMissing)
    } else if output.contains("backup.info exists but archive.info is missing on repo1") {
        Some(HalfStanzaKind::ArchiveInfoMissing)
    } else {
        None
    }
}

/// The part of a failed pgBackRest command's output worth logging: the
/// ERROR/WARN lines and their HINT continuation lines, joined on one line.
/// Falls back to the flattened tail when the output carries none (a kill, a
/// crash before logging). With log-level-console=info the output opens with a
/// long "command begin" line listing every option, so a plain prefix of the
/// output never reaches the error.
fn stanza_create_error_excerpt(output: &str) -> String {
    const MAX_CHARS: usize = 600;
    let lines: Vec<&str> = output
        .lines()
        .map(str::trim)
        .filter(|l| l.contains("ERROR:") || l.contains("WARN:") || l.contains("HINT:"))
        .collect();
    let excerpt = if lines.is_empty() {
        let flat = output.split_whitespace().collect::<Vec<_>>().join(" ");
        let skip = flat.chars().count().saturating_sub(300);
        flat.chars().skip(skip).collect::<String>()
    } else {
        lines.join(" ")
    };
    excerpt.chars().take(MAX_CHARS).collect()
}

/// What to do about a half-created-stanza sighting, given when the first
/// sighting of the current run was recorded.
#[derive(Debug, PartialEq, Eq)]
enum HalfStanzaDecision {
    /// No (valid) earlier sighting — record `now` and wait for a later poll.
    RecordFirstSighting,
    /// Seen before, but less than the confirm window ago.
    Wait { age: i64 },
    /// Seen continuously for at least the confirm window — migrate.
    Migrate { age: i64 },
}

/// Persistence gate for the half-created-stanza heal. A stanza-create
/// running elsewhere (another node mid-bootstrap, a boot-time loop) writes
/// the two info files a few milliseconds apart, so a single sighting can be a
/// stanza caught mid-creation. Only a sighting that persists across a second
/// iteration at least `confirm_seconds` after the first one is acted on.
fn decide_half_stanza(
    first_seen: Option<i64>,
    now: i64,
    confirm_seconds: u64,
) -> HalfStanzaDecision {
    let Some(first_seen) = first_seen.filter(|t| *t > 0 && *t <= now) else {
        return HalfStanzaDecision::RecordFirstSighting;
    };
    let age = now - first_seen;
    if age >= confirm_seconds as i64 {
        HalfStanzaDecision::Migrate { age }
    } else {
        HalfStanzaDecision::Wait { age }
    }
}

/// Heals a half-created stanza on repo1 by moving archiving to a fresh path —
/// the same non-destructive migration the WAL_REGRESSION self-heal uses
/// (`cluster-<sysid>` → `cluster-<sysid>-<epoch>`), including its Patroni DCS
/// broadcast, so replicas adopt the new path exactly as they do after a
/// WAL_REGRESSION migration. Nothing at the old path is written or deleted: it
/// keeps whatever it holds (WAL with no base backup, in the
/// interrupted-stanza-create case), and mono's restore picker keeps listing it
/// with every other cluster-* prefix. After the migration the next
/// stanza-create builds a whole stanza at the new path and NEEDS_INITIAL_BACKUP
/// takes the first full there.
///
/// The first-sighting epoch lives in the state file, so a watcher respawn or
/// a restart does not reset the clock; a failover resets it naturally (the
/// new leader has its own state file) and the new leader re-confirms.
async fn half_created_stanza_step(
    data_dir: &str,
    config: &WatcherConfig,
    client: &Coordinator,
    stats: &ArchiverStats,
    kind: HalfStanzaKind,
) {
    let state_path = format!("{data_dir}/{STATE_FILENAME}");
    let repo_path = env::var("PGBACKREST_REPO1_PATH").unwrap_or_default();
    match observe_half_stanza(&state_path, now_epoch(), config.half_stanza_confirm) {
        HalfStanzaDecision::RecordFirstSighting => {
            info!(
                "pgbackrest-watcher: half-created stanza: {} at {}; re-checking on a later poll (>= {}s) before moving archiving to a fresh path",
                kind.as_str(),
                if repo_path.is_empty() { "unset" } else { &repo_path },
                config.half_stanza_confirm
            );
        }
        HalfStanzaDecision::Wait { .. } => {}
        HalfStanzaDecision::Migrate { age } => {
            info!(
                "pgbackrest-watcher: half-created stanza: {} at {} persisted for {age}s (confirm window {}s); stanza-create cannot repair it — moving archiving to a fresh path, old path left untouched",
                kind.as_str(),
                if repo_path.is_empty() { "unset" } else { &repo_path },
                config.half_stanza_confirm
            );
            if !migrate_to_new_archive_path(data_dir, client, stats, "half-created-stanza").await {
                warn!("pgbackrest-watcher: half-created stanza: migration did not complete; will retry");
                return;
            }
            clear_half_stanza_sighting(&state_path);
            // The fulls that failed against the half-created stanza say
            // nothing about the fresh path; drop their backoff marker. (The
            // catalog-adoption probe later this iteration reads the new path
            // before its stanza exists and may stamp the short initial
            // backoff; the next iteration's stanza-create makes it conclusive.)
            let _ = write_state_field(&state_path, "last_full_failure_at", "");
        }
    }
}

/// State-file side of the persistence gate: reads the first-sighting epoch,
/// decides, and records `now` as the first sighting when there is none. Split
/// out (clock-injected) so it is unit-testable against a real temp file.
fn observe_half_stanza(state_path: &str, now: i64, confirm_seconds: u64) -> HalfStanzaDecision {
    let first_seen = read_state_field(state_path, HALF_STANZA_FIRST_SEEN_FIELD)
        .and_then(|s| s.parse::<i64>().ok());
    let decision = decide_half_stanza(first_seen, now, confirm_seconds);
    if decision == HalfStanzaDecision::RecordFirstSighting {
        let _ = write_state_field(state_path, HALF_STANZA_FIRST_SEEN_FIELD, &now.to_string());
    }
    decision
}

/// Ends the current run of half-created-stanza sightings. Returns whether
/// one was on record.
fn clear_half_stanza_sighting(state_path: &str) -> bool {
    if read_state_field(state_path, HALF_STANZA_FIRST_SEEN_FIELD).is_none() {
        return false;
    }
    let _ = write_state_field(state_path, HALF_STANZA_FIRST_SEEN_FIELD, "");
    true
}

/// Periodically reconcile local `last_full_at` against the S3 catalog, and
/// break the inconclusive-forever deadlock.
///
/// Without this, a `last_full_at` set in state while S3 has no readable full
/// (interrupted first full + same-volume restart) would never be re-taken:
/// NEEDS_INITIAL_BACKUP only fires when `last_full_at` is empty, and nothing
/// else reconciles it. postgres-ssl's bash watcher had this; the Rust port
/// did not — this closes the gap.
///
/// - `FullPresent`  → nothing to do.
/// - `NoFull`       → conclusive (info succeeded, empty backup list). Clear
///   `last_full_at`; decide_action re-fires the full (subject to the
///   full-retry backoff). Safe on a single rc=1 — it's a successful probe, so
///   it can't be a transient.
/// - `Inconclusive` → info errored (S3 hiccup, auth, or a rejected
///   backup.info). Don't clear `last_full_at` — that would burn a full on
///   every transient info error, which are common. Log the otherwise-swallowed
///   stderr. Repairing a missing/half-written `backup.info` is
///   `stanza_create_step`'s job, earlier in the same iteration; once it has,
///   the *next* verify will see `NoFull` and the clear path takes over.
///
/// `last_catalog_verify_at` is stamped on every outcome (including Inconclusive)
/// so the probe runs at most once per interval, not every poll.
///
/// Skips while the gap-recovery marker or a WAL_REGRESSION migration is in
/// flight — those own remediation, and clearing `last_full_at` underneath
/// them would let decide_action take a full mid-recovery (bypassing the
/// gap-marker guard).
async fn catalog_verify_step(data_dir: &str, config: &WatcherConfig) {
    if config.catalog_verify_interval == 0 {
        return;
    }
    let state_path = format!("{data_dir}/{STATE_FILENAME}");

    // No full on record → NEEDS_INITIAL_BACKUP already owns this case.
    if read_state_field(&state_path, "last_full_at").is_none() {
        return;
    }
    if Path::new(&format!("{data_dir}/{GAP_MARKER_FILENAME}")).exists() {
        return;
    }
    if read_state_field(&state_path, "archive_migration_pending_new_path").is_some() {
        return;
    }

    let now = now_epoch();
    if let Some(last) =
        read_state_field(&state_path, "last_catalog_verify_at").and_then(|s| s.parse::<i64>().ok())
    {
        if now - last < config.catalog_verify_interval as i64 {
            return;
        }
    }

    info!("pgbackrest-watcher: verifying S3 catalog has full backup");
    let outcome = catalog_check_backup().await;
    let _ = write_state_field(&state_path, "last_catalog_verify_at", &now.to_string());
    match outcome {
        CatalogBackupState::FullPresent => {
            info!("pgbackrest-watcher: catalog verified — full backup present in S3");
        }
        CatalogBackupState::NoFull => {
            info!("pgbackrest-watcher: catalog shows no full backup despite local state; clearing last_full_at to trigger new full");
            let _ = write_state_field(&state_path, "last_full_at", "");
        }
        CatalogBackupState::Inconclusive => {
            info!("pgbackrest-watcher: catalog check inconclusive (pgbackrest info errored); logging probe error");
            log_catalog_probe_error().await;
        }
    }
}

fn repo_path_marker(data_dir: &str) -> String {
    format!("{data_dir}/{REPO_PATH_MARKER}")
}

fn spool_status_dir(data_dir: &str) -> String {
    format!("{data_dir}/pgbackrest-spool/archive/main/out")
}

/// Rewrite repo1-path in pgbackrest.conf. The marker/env path is authoritative;
/// this is defense-in-depth for bare `docker exec pgbackrest info` diagnostics.
fn rewrite_pgbackrest_conf_path(data_dir: &str, path: &str) -> Result<()> {
    let conf_path = Path::new(PGBACKREST_CONF_FILE);
    if !conf_path.exists() {
        return Ok(());
    }
    let existing = fs::read_to_string(conf_path)?;
    let mut replaced = false;
    let mut out = String::new();
    for line in existing.lines() {
        if line.starts_with("repo1-path=") {
            out.push_str(&format!("repo1-path={path}\n"));
            replaced = true;
        } else {
            out.push_str(line);
            out.push('\n');
        }
    }
    if !replaced {
        out.push_str(&format!("repo1-path={path}\n"));
    }

    let tmp = format!("{data_dir}/.pgbackrest_conf.{}", std::process::id());
    fs::write(&tmp, out)?;
    let copy_res = fs::copy(&tmp, conf_path);
    let _ = fs::remove_file(&tmp);
    copy_res?;
    Ok(())
}

/// Source-of-truth setter for the active archive path. Updates the marker
/// atomically (read by archive-push on every WAL), rewrites pgbackrest.conf for
/// bare-shell diagnostics, and updates this watcher's process env. Idempotent.
fn apply_active_path(data_dir: &str, path: &str) -> Result<()> {
    if !crate::pgbackrest::repo_path_is_usable(path) {
        anyhow::bail!("unusable repo path");
    }
    let marker = repo_path_marker(data_dir);
    let tmp = format!("{marker}.{}", std::process::id());
    fs::write(&tmp, format!("{path}\n"))?;
    fs::set_permissions(&tmp, fs::Permissions::from_mode(0o640))?;
    if let Err(e) = fs::rename(&tmp, &marker) {
        let _ = fs::remove_file(&tmp);
        return Err(e.into());
    }
    if let Err(e) = rewrite_pgbackrest_conf_path(data_dir, path) {
        warn!(error = %e, "pgbackrest-watcher: apply_active_path: failed to rewrite repo1-path in pgbackrest.conf (marker + env are authoritative)");
    }
    env::set_var("PGBACKREST_REPO1_PATH", path);
    Ok(())
}

async fn patroni_dcs_repo_path(client: &Coordinator) -> Result<Option<String>> {
    if !client.mode.uses_dcs_repo_path() {
        return Ok(None);
    }
    let resp = client.http.get(PATRONI_CONFIG_URL).send().await?;
    if !resp.status().is_success() {
        anyhow::bail!("Patroni /config GET returned {}", resp.status());
    }
    let json: serde_json::Value = resp.json().await?;
    Ok(json
        .get(PATRONI_REPO_PATH_CONFIG_KEY)
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| crate::pgbackrest::repo_path_is_usable(s))
        .map(ToOwned::to_owned))
}

async fn patch_patroni_dcs_repo_path(client: &Coordinator, path: &str) -> Result<()> {
    if !client.mode.uses_dcs_repo_path() {
        return Ok(());
    }
    let mut body = serde_json::Map::new();
    body.insert(
        PATRONI_REPO_PATH_CONFIG_KEY.to_string(),
        serde_json::Value::String(path.to_string()),
    );
    let resp = super::rest::authenticate(client.http.patch(PATRONI_CONFIG_URL))
        .json(&body)
        .send()
        .await?;
    if !resp.status().is_success() {
        anyhow::bail!("Patroni /config PATCH returned {}", resp.status());
    }
    Ok(())
}

/// HA path-drift guard: replicas inherit `.pgbackrest_repo_path` during base
/// backup, but later leader-side WAL_REGRESSION migrations do not propagate
/// through PG state. The leader broadcasts the active path through Patroni's
/// DCS, and each leader iteration adopts it before archive activity.
async fn reset_local_backup_state_for_new_archive_path(data_dir: &str) -> Result<()> {
    let state_path = format!("{data_dir}/{STATE_FILENAME}");
    let failed_anchor = refresh_archiver_stats()
        .await
        .map(|s| s.failed_count)
        .unwrap_or(0);
    write_state_field(
        &state_path,
        "last_full_failed_count",
        &failed_anchor.to_string(),
    )?;
    write_state_field(&state_path, "last_full_at", "")?;
    write_state_field(&state_path, "last_diff_at", "")?;
    write_state_field(&state_path, "last_lag_detected_at", "0")?;
    write_state_field(&state_path, "catalog_max_at_detection", "")?;
    write_state_field(&state_path, "last_force_recovery_at", "0")?;
    write_state_field(&state_path, "force_attempts", "0")?;
    let gap_marker = format!("{data_dir}/{GAP_MARKER_FILENAME}");
    let _ = fs::remove_file(&gap_marker);
    Ok(())
}

async fn converge_repo_path_with_patroni_dcs(data_dir: &str, client: &Coordinator) -> Result<()> {
    if !client.mode.uses_dcs_repo_path() {
        return Ok(());
    }
    let state_path = format!("{data_dir}/{STATE_FILENAME}");
    if read_state_field(&state_path, "archive_migration_pending_new_path").is_some() {
        return Ok(());
    }

    let active = env::var("PGBACKREST_REPO1_PATH")
        .ok()
        .filter(|s| crate::pgbackrest::repo_path_is_usable(s));
    let dcs = patroni_dcs_repo_path(client).await?;
    match (active, dcs) {
        (Some(active), Some(dcs_path)) if active != dcs_path => {
            info!(active = %active, dcs_path = %dcs_path, "pgbackrest-watcher: adopting repo path from etcd");
            reset_local_backup_state_for_new_archive_path(data_dir).await?;
            apply_active_path(data_dir, &dcs_path)?;
        }
        (Some(active), None) => {
            patch_patroni_dcs_repo_path(client, &active).await?;
            info!(repo_path = %active, "pgbackrest-watcher: seeded repo path into etcd");
        }
        (None, Some(dcs_path)) => {
            info!(dcs_path = %dcs_path, "pgbackrest-watcher: adopting repo path from etcd");
            reset_local_backup_state_for_new_archive_path(data_dir).await?;
            apply_active_path(data_dir, &dcs_path)?;
        }
        _ => {}
    }
    Ok(())
}

fn write_state_field_required(state_path: &str, field: &str, value: &str) -> bool {
    if let Err(e) = write_state_field(state_path, field, value) {
        warn!(error = %e, field = %field, "pgbackrest-watcher: state-write failed; refusing unsafe archive-path migration step");
        return false;
    }
    true
}

async fn async_daemon_running() -> bool {
    matches!(
        Command::new("pgrep")
            .args(["-f", "archive-push:async"])
            .status()
            .await,
        Ok(s) if s.success()
    )
}

fn clean_spool_status_files(data_dir: &str) -> Result<()> {
    let dir = spool_status_dir(data_dir);
    let Ok(entries) = fs::read_dir(&dir) else {
        return Ok(());
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let Some(name) = path.file_name().and_then(|s| s.to_str()) else {
            continue;
        };
        if name.ends_with(".error") || name.ends_with(".ok") {
            fs::remove_file(&path)?;
        }
    }
    Ok(())
}

/// Finalizes a marker-flipped WAL_REGRESSION migration by forcing pgBackRest's
/// async daemon to re-read repo1-path, clearing stale async status files from
/// the old path, broadcasting the path through Patroni DCS, then clearing the
/// pending sentinel. If any step fails, the pending field remains and the next
/// iteration retries finalization rather than trusting stale `.ok/.error` files.
async fn finalize_wal_regression_migration(
    data_dir: &str,
    client: &Coordinator,
    path: &str,
) -> bool {
    info!("pgbackrest-watcher: archive-migration: kicking async daemon to pick up new repo1-path");
    kick_async_daemon().await;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    while tokio::time::Instant::now() < deadline && async_daemon_running().await {
        tokio::time::sleep(Duration::from_millis(200)).await;
    }

    // Escalate to SIGKILL if SIGTERM wasn't enough — a daemon still alive here
    // may write stale `.ok/.error` status files for the old repo path after the
    // new archive path is active. Matches the shell implementation's
    // kill-then-drain logic.
    if async_daemon_running().await {
        warn!("pgbackrest-watcher: archive-migration: async daemon did not exit after TERM; forcing kill before cleaning spool");
        let _ = Command::new("pkill")
            .args(["-KILL", "-f", "archive-push:async"])
            .status()
            .await;
        let kill_deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        while tokio::time::Instant::now() < kill_deadline && async_daemon_running().await {
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
        if async_daemon_running().await {
            warn!("pgbackrest-watcher: archive-migration: async daemon still alive after SIGKILL; will retry finalization");
            return false;
        }
    }

    if let Err(e) = clean_spool_status_files(data_dir) {
        warn!(error = %e, "pgbackrest-watcher: archive-migration: failed to clean async status files; will retry finalization");
        return false;
    }
    if let Err(e) = patch_patroni_dcs_repo_path(client, path).await {
        warn!(error = %e, "pgbackrest-watcher: archive-migration: failed to publish repo path to etcd; will retry finalization");
        return false;
    }

    let gap_marker = format!("{data_dir}/{GAP_MARKER_FILENAME}");
    let _ = fs::remove_file(&gap_marker);
    let state_path = format!("{data_dir}/{STATE_FILENAME}");
    if !write_state_field_required(&state_path, "archive_migration_pending_new_path", "") {
        warn!("pgbackrest-watcher: archive-migration: failed to clear pending migration marker; will retry finalization");
        return false;
    }

    info!("pgbackrest-watcher: archive-migration: migration finalized at {path}; async status cache cleared");
    true
}

async fn finalize_pending_wal_regression_migration_if_needed(
    data_dir: &str,
    client: &Coordinator,
) -> bool {
    let state_path = format!("{data_dir}/{STATE_FILENAME}");
    let Some(pending) = read_state_field(&state_path, "archive_migration_pending_new_path") else {
        return false;
    };
    if env::var("PGBACKREST_REPO1_PATH").ok().as_deref() != Some(pending.as_str()) {
        return false;
    }
    info!("pgbackrest-watcher: archive-migration: finalizing pending archive-path migration at {pending}");
    finalize_wal_regression_migration(data_dir, client, &pending).await;
    true
}

fn wal_has_async_archive_duplicate_error(
    data_dir: &str,
    wal: &str,
    segments_per_log_file: u64,
) -> bool {
    if segment_to_number(wal, segments_per_log_file).is_none() {
        return false;
    }
    let path = format!("{}/{}.error", spool_status_dir(data_dir), wal);
    fs::read_to_string(path)
        .ok()
        .and_then(|s| s.lines().next().map(ToOwned::to_owned))
        .as_deref()
        == Some("45")
}

/// Async-spool probe for ArchiveDuplicateError (exit 45). Catches quiet-DB
/// regressions where pgBackRest async wrote an error but foreground
/// archive_command has not re-run, so pg_stat_archiver is still NULL/stale.
fn probe_async_duplicate_error(
    data_dir: &str,
    catalog_max: &str,
    segments_per_log_file: u64,
) -> Option<String> {
    let dir_s = spool_status_dir(data_dir);
    let dir = Path::new(&dir_s);
    if !dir.is_dir() {
        return None;
    }
    let mut files: Vec<PathBuf> = fs::read_dir(dir)
        .ok()?
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| {
            p.file_name()
                .and_then(|s| s.to_str())
                .is_some_and(|s| s.ends_with(".error"))
        })
        .collect();
    files.sort();

    let catalog_n = if catalog_max.is_empty() {
        None
    } else {
        segment_to_number(catalog_max, segments_per_log_file)
    };
    for path in files {
        let Some(name) = path.file_name().and_then(|s| s.to_str()) else {
            continue;
        };
        let Some(base) = name.strip_suffix(".error") else {
            continue;
        };
        if segment_to_number(base, segments_per_log_file).is_none() {
            continue;
        }
        let first_line = fs::read_to_string(&path)
            .ok()
            .and_then(|s| s.lines().next().map(ToOwned::to_owned));
        if first_line.as_deref() != Some("45") {
            continue;
        }
        if !catalog_max.is_empty() {
            if &base[..8] != &catalog_max[..8] {
                continue;
            }
            let Some(c_n) = catalog_n else {
                continue;
            };
            let Some(d_n) = segment_to_number(base, segments_per_log_file) else {
                continue;
            };
            if d_n > c_n {
                continue;
            }
        }
        return Some(base.to_string());
    }
    None
}

async fn repo_max_for_wal(wal: &str, current: &str) -> Result<Option<String>> {
    if !current.is_empty() && current.len() == 24 && &current[..8] == &wal[..8] {
        return Ok(Some(current.to_string()));
    }
    let out = tokio::time::timeout(
        Duration::from_secs(30),
        Command::new("pgbackrest")
            .args(["--stanza=main", "--repo=1", "info", "--output=json"])
            .env_remove("PGHOST")
            .env_remove("PGPORT")
            .output(),
    )
    .await
    .map_err(|_| anyhow::anyhow!("pgbackrest info timed out"))??;
    if !out.status.success() {
        anyhow::bail!(
            "pgbackrest info exited non-zero: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
    let info_json = String::from_utf8_lossy(&out.stdout);
    parse_catalog_max(&info_json, &wal[..8])
}

/// Self-heals a WAL_REGRESSION condition by migrating archiving to a fresh S3
/// path suffix (cluster-SYSID-<epoch>). The old path and all backups remain in
/// S3; mono's PITR restore UI enumerates cluster-* histories so orphaned
/// backups remain selectable. Epoch suffixes avoid collisions after repeated
/// volume snapshot rollbacks to pre-self-heal PGDATA.
///
/// `reason` names the trigger in the log lines ("wal-regression", or
/// "half-created-stanza" from `half_created_stanza_step`). Both triggers share
/// every step, including the Patroni DCS broadcast in finalization.
async fn migrate_to_new_archive_path(
    data_dir: &str,
    client: &Coordinator,
    stats: &ArchiverStats,
    reason: &str,
) -> bool {
    let state_path = format!("{data_dir}/{STATE_FILENAME}");
    let Ok(old_path) = env::var("PGBACKREST_REPO1_PATH") else {
        warn!(reason = %reason, "pgbackrest-watcher: archive migration: PGBACKREST_REPO1_PATH unset (marker missing, no env override); cannot migrate");
        return false;
    };
    if old_path.is_empty() {
        warn!(reason = %reason, "pgbackrest-watcher: archive migration: PGBACKREST_REPO1_PATH empty; cannot migrate");
        return false;
    }

    let orig_path = match read_state_field(&state_path, "archive_migration_orig_path") {
        Some(path) => path,
        None => {
            if !write_state_field_required(&state_path, "archive_migration_orig_path", &old_path) {
                return false;
            }
            old_path.clone()
        }
    };

    let new_path = match read_state_field(&state_path, "archive_migration_pending_new_path") {
        Some(path) => path,
        None => {
            let path = format!("{orig_path}-{}", now_epoch());
            if !write_state_field_required(&state_path, "archive_migration_pending_new_path", &path)
            {
                return false;
            }
            path
        }
    };

    if old_path == new_path {
        info!(new_path = %new_path, "pgbackrest-watcher: {reason}: finalizing pending archive-path migration");
        return finalize_wal_regression_migration(data_dir, client, &new_path).await;
    }

    info!(old_path = %old_path, new_path = %new_path, "pgbackrest-watcher: {reason}: migrating archive path; old backups preserved at former path");

    let failed_anchor = refresh_archiver_stats()
        .await
        .map(|s| s.failed_count)
        .unwrap_or(stats.failed_count);
    if !write_state_field_required(
        &state_path,
        "last_full_failed_count",
        &failed_anchor.to_string(),
    ) || !write_state_field_required(&state_path, "last_full_at", "")
        || !write_state_field_required(&state_path, "last_diff_at", "")
        || !write_state_field_required(&state_path, "last_lag_detected_at", "0")
        || !write_state_field_required(&state_path, "catalog_max_at_detection", "")
        || !write_state_field_required(&state_path, "last_force_recovery_at", "0")
        || !write_state_field_required(&state_path, "force_attempts", "0")
    {
        return false;
    }

    if let Err(e) = apply_active_path(data_dir, &new_path) {
        warn!(error = %e, new_path = %new_path, "pgbackrest-watcher: {reason}: failed to apply new archive path; will retry");
        return false;
    }

    if !finalize_wal_regression_migration(data_dir, client, &new_path).await {
        return false;
    }

    info!(new_path = %new_path, "pgbackrest-watcher: {reason}: state reset; next iteration will initialize stanza and take full backup");
    true
}

/// Returns true (and calls `migrate_to_new_archive_path`) when the data is
/// consistent with WAL_REGRESSION: `last_failed_wal` is at or before the S3
/// catalog max on the same timeline, and the failure is currently active
/// (`last_failed_epoch > last_archived_epoch`).
async fn check_wal_regression(
    data_dir: &str,
    client: &Coordinator,
    stats: &ArchiverStats,
    catalog_max: &str,
) -> bool {
    if stats.last_failed_wal.is_empty() || stats.last_failed_wal.len() != 24 {
        return false;
    }
    // Require the file-specific async status code 45 (ArchiveDuplicateError);
    // last_failed_wal <= catalog_max alone only proves the failure is at/before
    // the repo frontier, not that pgBackRest refused a different-checksum WAL.
    if !wal_has_async_archive_duplicate_error(
        data_dir,
        &stats.last_failed_wal,
        stats.segments_per_log_file,
    ) {
        return false;
    }
    // Guard: failure must be currently active (more recent than last success).
    // pg_stat_archiver.last_failed_wal is sticky until postgres restart.
    if stats.last_failed_epoch == 0 || stats.last_failed_epoch <= stats.last_archived_epoch {
        return false;
    }
    let catalog_max = match repo_max_for_wal(&stats.last_failed_wal, catalog_max).await {
        Ok(Some(s)) => s,
        Ok(None) => return false,
        Err(e) => {
            warn!(error = %e, "pgbackrest-watcher: wal-regression catalog probe failed");
            return false;
        }
    };
    if catalog_max.len() != 24 || &stats.last_failed_wal[..8] != &catalog_max[..8] {
        return false;
    }
    let Some(failed_n) = segment_to_number(&stats.last_failed_wal, stats.segments_per_log_file)
    else {
        return false;
    };
    let Some(repo_n) = segment_to_number(&catalog_max, stats.segments_per_log_file) else {
        return false;
    };
    if failed_n > repo_n {
        return false;
    }
    info!(
        failed_wal = %stats.last_failed_wal,
        catalog_max = %catalog_max,
        failed_count = stats.failed_count,
        "pgbackrest-watcher: wal-regression: detected (failed_wal <= catalog_max on same timeline) — self-healing"
    );
    migrate_to_new_archive_path(data_dir, client, stats, "wal-regression").await;
    true
}

/// Clears all gap-recovery state (marker file + state fields). Called
/// after a successful diff (recovery confirmed) or full (re-anchors the
/// baseline). Re-reads pg_stat_archiver to fold any failed pushes during
/// the backup we just ran into the failed_count anchor — without this
/// the next iteration would see failed_count > last_full_failed_count
/// and immediately re-fire detection.
///
/// `fallback_failed_count` is what we anchor with when the post-backup
/// refresh errors (pg restart, brief unavailability right after a long
/// backup). Without a fallback we'd anchor at 0 and the next iteration
/// would see `stats.failed_count > 0` and immediately re-enter recovery
/// on a stale baseline. Callers pass the pre-backup `failed_count` from
/// the iteration's own stats.
async fn clear_gap_recovery_state(data_dir: &str, reason: &str, fallback_failed_count: i64) {
    let state_path = format!("{data_dir}/{STATE_FILENAME}");
    let gap_marker = format!("{data_dir}/{GAP_MARKER_FILENAME}");
    let failed_count = refresh_archiver_stats()
        .await
        .map(|s| s.failed_count)
        .unwrap_or(fallback_failed_count);
    let _ = write_state_field(
        &state_path,
        "last_full_failed_count",
        &failed_count.to_string(),
    );
    let _ = write_state_field(&state_path, "last_lag_detected_at", "0");
    let _ = write_state_field(&state_path, "catalog_max_at_detection", "");
    let _ = write_state_field(&state_path, "last_force_recovery_at", "0");
    let _ = write_state_field(&state_path, "force_attempts", "0");
    if Path::new(&gap_marker).exists() {
        let _ = fs::remove_file(&gap_marker);
        info!(reason = %reason, "pgbackrest-watcher: gap-recovery state cleared");
    }
}

/// Kicks the async daemon. Foreground archive-push respawns it on the
/// next WAL switch (heartbeat + archive_timeout=60 guarantees one within
/// ~60s). Crashed-daemon case: pkill is a no-op, respawn happens
/// regardless. Hung-daemon case: pkill removes the stuck process so the
/// next archive-push can spawn a fresh one. Spool is safe to disrupt —
/// pgBackRest re-uploads from pg_wal on respawn.
///
/// Target: the literal substring "archive-push:async" in the cmdline.
/// pgBackRest spawns the async daemon via
/// cfgExecParam(cfgCmdArchivePush, cfgCmdRoleAsync, ...) and
/// cfgParseCommandRoleName (src/config/parse.c) encodes the role with a
/// colon — argv[1] of the spawned process becomes "archive-push:async".
/// The foreground caller (runs as archive_command, exits in ~300ms) has
/// "archive-push" *without* a colon, so the colon disambiguates: pkill
/// matches the long-lived async daemon but never the foreground call.
/// Verify in a running container with `pgrep -af archive-push:async`.
async fn kick_async_daemon() {
    let _ = Command::new("pkill")
        .args(["-f", "archive-push:async"])
        .status()
        .await;
}

/// Recovery state machine. Replaces the old "wait for grace then take a
/// full" path with: detect → wait 10 min → pkill → wait 10 min → pkill →
/// … → (catalog advances) → take diff → clear. Repeats pkill every
/// backoff window during an extended upstream outage; the diff fires the
/// instant the catalog actually advances past the detection point, which
/// is the only conclusive proof async has resumed pushing to S3.
///
/// Called every iteration. Idempotent — re-entering the function while
/// already in recovery just advances the timers / inspects current
/// catalog max.
/// Snapshot of every input the gap-recovery decision depends on. All
/// fields are plain data — no async, no Result, no I/O. The orchestrator
/// (`gap_recovery_step`) does the I/O to collect this; `decide_gap_recovery`
/// is pure so it can be exhaustively unit-tested without filesystem or
/// subprocess mocks.
#[derive(Debug, Clone, PartialEq, Eq)]
struct GapRecoveryInputs {
    now: i64,
    lag: u64,
    /// `""` when the catalog has no entries for the current timeline (fresh
    /// stanza, never archived). Non-empty values are 24-char hex WAL names.
    catalog_max: String,
    handoff_wal: String,
    failed_count: i64,
    /// `pg_stat_archiver.last_archived_time` / `last_failed_time` as epochs
    /// (`0` = never) and `last_failed_wal` (`""` = never). Postgres keeps all
    /// three until it restarts, so `last_failed_wal` describes a failure that
    /// is still going on only while `last_failed_epoch > last_archived_epoch`.
    last_archived_epoch: i64,
    last_failed_epoch: i64,
    last_failed_wal: String,
    /// Catalog max on `last_failed_wal`'s timeline; `""` when the catalog has
    /// none there or it was not probed. Read only by `archive_failure_over`.
    failed_wal_catalog_max: String,
    marker_present: bool,
    /// `0` when no recovery cycle is in flight (or wrapper-touched marker
    /// the watcher hasn't seen yet) and no archive_command failure is being
    /// followed. Otherwise when the gap-recovery cycle started, or when
    /// `decide_archive_failure` first saw the failure it is following.
    detected_at: i64,
    /// `""` when not yet back-filled.
    catalog_at_detection: String,
    /// `0` when never force-recovered this cycle.
    last_force_recovery_at: i64,
    /// pkill cycles this gap-recovery cycle or this archive_command failure.
    force_attempts: u64,
    last_full_failed: i64,
    threshold_segments: u64,
    backoff_seconds: u64,
    /// `0x100000000 / wal_segment_size` — carried from `ArchiverStats`
    /// so the segment-arithmetic side-channel sees the cluster's actual
    /// segsize instead of the 256 hardcode. See `segment_to_number`.
    segments_per_log_file: u64,
}

/// What the orchestrator should do in this iteration. Exactly one variant
/// per state-machine transition; back-fill writes are their own variants
/// so the orchestrator never has to combine multiple side-effects in one
/// dispatch. Trade-off: a wrapper-touched-marker entry path takes up to
/// two extra iterations before kick logic engages (back-fill detected_at,
/// then back-fill catalog_at_detection). 60-120s of added latency before
/// the first kick is acceptable for the simplification.
#[derive(Debug, Clone, PartialEq, Eq)]
enum GapRecoveryAction {
    /// Not in recovery; no entry condition met.
    NoOp,
    /// First detection — touch marker, write all four state fields,
    /// log entry banner. `catalog_at_detection` is the current catalog
    /// max (may be `""` if the timeline has no archive entries yet).
    Detect { catalog_at_detection: String },
    /// In recovery, `detected_at == 0` (wrapper touched the marker
    /// without the watcher having recorded its own detection time).
    /// Stamp `last_lag_detected_at = now`.
    BackFillDetectedAt,
    /// In recovery, `catalog_at_detection == ""` and `catalog_max != ""`.
    /// Stamp the baseline so the next iteration's advance check has
    /// something to compare against.
    BackFillCatalogAtDetection { value: String },
    /// Catalog has advanced past the detection point — proof the async
    /// daemon is pushing again. Run a diff to anchor the restore point.
    TakeRecoveryDiff,
    /// Backoff has elapsed since the last action. pkill the async
    /// daemon, bump attempts, stamp `last_force_recovery_at = now`.
    KickAsyncDaemon { attempt: u64 },
    /// In recovery, or following an archive_command failure; nothing to do
    /// this iteration.
    Wait,
    /// `failed_count` is past its anchor with no gap marker and lag below the
    /// threshold: an archive_command failure that has lost no WAL, seen for
    /// the first time. Stamp `last_lag_detected_at = now` so the kick backoff
    /// has a start; no marker.
    FollowArchiveFailure,
    /// The followed failure has outlasted the backoff. Same pkill, attempt
    /// bump and `last_force_recovery_at` stamp as `KickAsyncDaemon`, without
    /// the gap marker.
    KickForArchiveFailure { attempt: u64 },
    /// The failure is over (`archive_failure_over`): fold the failures into
    /// the `failed_count` anchor and zero the clock. No backup.
    ArchiveFailureOver,
    /// `failed_count` is back at its anchor while the clock of a followed
    /// failure is still set — a Postgres restart zeroed `pg_stat_archiver`
    /// before the failure ever read as over. Zero the clock so the next
    /// failure starts a fresh backoff window.
    ResetArchiveFailureClock,
}

/// Pure state-machine decision. No I/O, no async. Driven by a
/// `GapRecoveryInputs` snapshot the orchestrator builds; returns the
/// single action to dispatch this iteration. Every branch in the
/// production code path corresponds to one variant of
/// `GapRecoveryAction` and is unit-tested below.
fn decide_gap_recovery(inp: &GapRecoveryInputs) -> GapRecoveryAction {
    if !inp.marker_present {
        // Not in recovery. Two signals, with different meanings:
        //   - LSN lag ≥ threshold (async wedge / queue-max-trip — Postgres
        //     keeps handing off, async doesn't drain to S3): WAL may already
        //     be missing from the repo, so enter recovery, which ends in a
        //     diff.
        //   - failed_count > anchor (archive_command returned non-zero):
        //     Postgres still holds the segment and retries it, so nothing is
        //     missing. `decide_archive_failure` follows it without a backup.
        if inp.lag >= inp.threshold_segments {
            return GapRecoveryAction::Detect {
                catalog_at_detection: inp.catalog_max.clone(),
            };
        }
        if inp.failed_count > inp.last_full_failed {
            return decide_archive_failure(inp);
        }
        if inp.detected_at != 0 {
            return GapRecoveryAction::ResetArchiveFailureClock;
        }
        return GapRecoveryAction::NoOp;
    }

    // Marker present (we're in recovery). Back-fills run first so the
    // state file is normalised before the advance/kick logic.
    if inp.detected_at == 0 {
        return GapRecoveryAction::BackFillDetectedAt;
    }
    if inp.catalog_at_detection.is_empty() {
        if inp.catalog_max.is_empty() {
            // Stanza has no archive entries yet; nothing to anchor
            // against. The kick path is also gated on having a non-empty
            // baseline (no way to detect "catalog advanced" otherwise),
            // so just wait.
            return GapRecoveryAction::Wait;
        }
        return GapRecoveryAction::BackFillCatalogAtDetection {
            value: inp.catalog_max.clone(),
        };
    }

    // Advance check: catalog moved past the detection baseline → diff.
    let curr = segment_to_number(&inp.catalog_max, inp.segments_per_log_file);
    let det = segment_to_number(&inp.catalog_at_detection, inp.segments_per_log_file);
    let advanced = matches!((curr, det), (Some(c), Some(d)) if c > d);
    if advanced {
        return GapRecoveryAction::TakeRecoveryDiff;
    }

    // No advance. Backoff elapsed since the last action → kick.
    let last_action_at = inp.detected_at.max(inp.last_force_recovery_at);
    let since_action = inp.now.saturating_sub(last_action_at);
    if since_action >= inp.backoff_seconds as i64 {
        return GapRecoveryAction::KickAsyncDaemon {
            attempt: inp.force_attempts + 1,
        };
    }

    GapRecoveryAction::Wait
}

/// Whether the archive_command failure `pg_stat_archiver` last recorded is
/// over: Postgres has archived again since, and — for a WAL segment — the
/// repo is known to be past it.
///
/// Postgres retries a failed file until archive_command accepts it, and its
/// archiver always takes the oldest file waiting (pgarch_readyXlog), so an
/// archive after the last failure means the failed file is no longer waiting.
/// That alone is the whole answer for a timeline history or backup-label
/// file, which has no place in the catalog's segment range. For a segment
/// the repo has to agree, one of two ways:
///   - the catalog max on the segment's timeline has reached it;
///   - the file Postgres archived last is a segment on a later timeline. The
///     archiver orders segments by name, so every segment of an earlier
///     timeline goes first, and `pgbackrest info` reports one max per stanza,
///     on the newest timeline — after a failover the catalog has nothing left
///     to say about the timeline the failure happened on.
fn archive_failure_over(inp: &GapRecoveryInputs) -> bool {
    if inp.last_archived_epoch <= inp.last_failed_epoch {
        return false;
    }
    let Some(failed_n) = segment_to_number(&inp.last_failed_wal, inp.segments_per_log_file) else {
        return true;
    };
    let timeline = |wal: &str| u32::from_str_radix(&wal[..8], 16).ok();
    if let Some(handoff) = archived_wal_segment(&inp.handoff_wal) {
        if matches!(
            (timeline(handoff), timeline(&inp.last_failed_wal)),
            (Some(h), Some(f)) if h > f
        ) {
            return true;
        }
    }
    segment_to_number(&inp.failed_wal_catalog_max, inp.segments_per_log_file)
        .is_some_and(|catalog_n| catalog_n >= failed_n)
}

/// Follows an archive_command failure that has lost no WAL: `failed_count` is
/// past its anchor, the gap marker is absent and the catalog keeps up with
/// the handoff. Postgres holds the segment in pg_wal and retries it, so the
/// WAL chain in the repo stays whole and there is nothing for a backup to
/// seal. A single archive-push that outlives pgBackRest's archive-timeout and
/// lands on the retry is the common case; a diff for it reads everything
/// changed since the last full off the data volume for no gain in
/// restorability.
///
/// WAL goes missing only when a segment is dropped, and every drop goes
/// through the archive-push wrapper, which touches the gap marker for its own
/// drops and for pgBackRest's queue-max drop alike. The marker — or lag
/// reaching the threshold — moves this failure into gap recovery on the next
/// iteration, and that ends in a diff.
///
/// While the failure lasts, the async daemon gets the same kick every
/// `backoff_seconds` that gap recovery gives it. Once `archive_failure_over`
/// holds, the failures fold into the anchor.
fn decide_archive_failure(inp: &GapRecoveryInputs) -> GapRecoveryAction {
    if archive_failure_over(inp) {
        return GapRecoveryAction::ArchiveFailureOver;
    }
    if inp.detected_at == 0 {
        return GapRecoveryAction::FollowArchiveFailure;
    }
    let last_action_at = inp.detected_at.max(inp.last_force_recovery_at);
    if inp.now.saturating_sub(last_action_at) >= inp.backoff_seconds as i64 {
        return GapRecoveryAction::KickForArchiveFailure {
            attempt: inp.force_attempts + 1,
        };
    }
    GapRecoveryAction::Wait
}

/// State-file side of the four archive_command-failure actions, with their
/// log lines; `false` for every other action. None of them touches the gap
/// marker. The pkill of `KickForArchiveFailure` is the caller's.
fn apply_archive_failure_action(
    state_path: &str,
    action: &GapRecoveryAction,
    inp: &GapRecoveryInputs,
) -> bool {
    let failed_wal = if inp.last_failed_wal.is_empty() {
        "a WAL file"
    } else {
        inp.last_failed_wal.as_str()
    };
    let write_clock = |since: i64, last_force: i64, attempts: u64| {
        let _ = write_state_field(state_path, "last_lag_detected_at", &since.to_string());
        let _ = write_state_field(
            state_path,
            "last_force_recovery_at",
            &last_force.to_string(),
        );
        let _ = write_state_field(state_path, "force_attempts", &attempts.to_string());
    };
    match action {
        GapRecoveryAction::FollowArchiveFailure => {
            write_clock(inp.now, 0, 0);
            info!(
                failed_wal = %failed_wal,
                failed_count = inp.failed_count,
                last_full_failed = inp.last_full_failed,
                handoff = %inp.handoff_wal,
                catalog_max = %inp.catalog_max,
                backoff_seconds = inp.backoff_seconds,
                "pgbackrest-watcher: archive-failure: archive_command failed; Postgres keeps the file and retries — first pkill after backoff if it has not archived by then"
            );
        }
        GapRecoveryAction::KickForArchiveFailure { attempt } => {
            write_clock(inp.detected_at, inp.now, *attempt);
            info!(
                failed_wal = %failed_wal,
                handoff = %inp.handoff_wal,
                catalog_max = %inp.catalog_max,
                attempt,
                stuck_min = (inp.now - inp.detected_at) / 60,
                "pgbackrest-watcher: archive-failure: still failing, pkill async daemon"
            );
        }
        GapRecoveryAction::ArchiveFailureOver => {
            let _ = write_state_field(
                state_path,
                "last_full_failed_count",
                &inp.failed_count.to_string(),
            );
            write_clock(0, 0, 0);
            info!(
                failed_wal = %failed_wal,
                failed_count = inp.failed_count,
                last_full_failed = inp.last_full_failed,
                handoff = %inp.handoff_wal,
                catalog_max = %inp.catalog_max,
                force_attempts = inp.force_attempts,
                "pgbackrest-watcher: archive-failure: over — Postgres archived the failed file on retry; no WAL was lost, no backup needed"
            );
        }
        GapRecoveryAction::ResetArchiveFailureClock => write_clock(0, 0, 0),
        _ => return false,
    }
    true
}

async fn gap_recovery_step(
    data_dir: &str,
    config: &WatcherConfig,
    client: &Coordinator,
    stats: &ArchiverStats,
) {
    let now = now_epoch();
    let state_path = format!("{data_dir}/{STATE_FILENAME}");
    let gap_marker = format!("{data_dir}/{GAP_MARKER_FILENAME}");

    let probe = match probe_catalog_max(stats).await {
        Ok(p) => {
            // Probe succeeded — reset consecutive-failure tracking.
            let _ = write_state_field(&state_path, "probe_fail_since", "0");
            let _ = write_state_field(&state_path, "probe_fail_wal_at_start", "");
            p
        }
        Err(e) => {
            // S3 blind-spot kick: probe_catalog_max requires S3 reads. When
            // S3 is completely unreachable (e.g. Tigris outage), every probe
            // times out — the lag-threshold path never fires and a hung async
            // worker is never killed even though the spool keeps accumulating
            // WAL behind a queue-max-trip.
            //
            // If the blackout exceeds gap_recovery_backoff AND
            // last_archived_wal has advanced (postgres is still handing WAL
            // to the spool), pkill the async daemon. The hung S3 connection
            // is torn down; archive_command respawns the async process on the
            // next WAL switch, which retries once S3 recovers. The clock
            // resets after each kick so we don't pkill every iteration.
            warn!(error = %e, "pgbackrest-watcher: pgbackrest info probe failed; leaving gap-recovery state unchanged");

            let probe_fail_since: i64 = read_state_field(&state_path, "probe_fail_since")
                .and_then(|s| s.parse().ok())
                .unwrap_or(0);
            let probe_fail_wal: String =
                read_state_field(&state_path, "probe_fail_wal_at_start").unwrap_or_default();

            if probe_fail_since == 0 {
                let _ = write_state_field(&state_path, "probe_fail_since", &now.to_string());
                let _ = write_state_field(
                    &state_path,
                    "probe_fail_wal_at_start",
                    &stats.last_archived_wal,
                );
            } else {
                let blackout_s = now - probe_fail_since;
                let wal_advanced = !stats.last_archived_wal.is_empty()
                    && !probe_fail_wal.is_empty()
                    && stats.last_archived_wal != probe_fail_wal;
                if blackout_s >= config.gap_recovery_backoff as i64 && wal_advanced {
                    warn!(
                        blackout_s = blackout_s,
                        wal_at_start = %probe_fail_wal,
                        wal_now = %stats.last_archived_wal,
                        "pgbackrest-watcher: S3 unreachable while postgres keeps handing WAL — kicking async daemon (blind-spot kick)"
                    );
                    kick_async_daemon().await;
                    // Reset so the next kick fires after another full backoff.
                    let _ = write_state_field(&state_path, "probe_fail_since", &now.to_string());
                    let _ = write_state_field(
                        &state_path,
                        "probe_fail_wal_at_start",
                        &stats.last_archived_wal,
                    );
                }
            }
            return;
        }
    };
    let catalog_max = probe.catalog_max.unwrap_or_default();

    // Async-spool WAL_REGRESSION probe runs before pg_stat-based detection.
    // pgBackRest async writes `<wal>.error` before foreground archive_command
    // has necessarily re-run, so pg_stat_archiver can still be NULL/stale on
    // quiet DBs. With empty catalog_max (common after postgres restart), exit
    // 45 is sufficient proof: the segment already exists remotely with a
    // different checksum.
    if let Some(dup_seg) =
        probe_async_duplicate_error(data_dir, &catalog_max, stats.segments_per_log_file)
    {
        info!(dup_seg = %dup_seg, catalog_max = %catalog_max, "pgbackrest-watcher: wal-regression: async spool ArchiveDuplicateError — self-healing");
        migrate_to_new_archive_path(data_dir, client, stats, "wal-regression").await;
        return;
    }

    // WAL_REGRESSION is structural (archive path conflict after volume
    // rollback), not a transient async lag. Migrate to a new non-conflicting
    // repo path and return so the next iteration starts clean.
    if check_wal_regression(data_dir, client, stats, &catalog_max).await {
        return;
    }

    let marker_present = Path::new(&gap_marker).exists();
    let last_full_failed = read_state_field(&state_path, "last_full_failed_count")
        .and_then(|s| s.parse::<i64>().ok())
        .unwrap_or(0);

    // The one extra reading `archive_failure_over` needs: where the catalog
    // stands on the failed segment's timeline. Free when that is the timeline
    // the lag probe just read; otherwise one more `pgbackrest info`, and only
    // while a failure is being followed that Postgres has archived past.
    let mut failed_wal_catalog_max = String::new();
    if !marker_present
        && stats.failed_count > last_full_failed
        && stats.last_archived_epoch > stats.last_failed_epoch
        && segment_to_number(&stats.last_failed_wal, stats.segments_per_log_file).is_some()
    {
        match repo_max_for_wal(&stats.last_failed_wal, &catalog_max).await {
            Ok(max) => failed_wal_catalog_max = max.unwrap_or_default(),
            Err(e) => {
                warn!(error = %e, "pgbackrest-watcher: archive-failure: catalog probe for the failed segment's timeline failed")
            }
        }
    }

    let inp = GapRecoveryInputs {
        now,
        lag: probe.lag,
        catalog_max,
        handoff_wal: stats.last_archived_wal.clone(),
        failed_count: stats.failed_count,
        last_archived_epoch: stats.last_archived_epoch,
        last_failed_epoch: stats.last_failed_epoch,
        last_failed_wal: stats.last_failed_wal.clone(),
        failed_wal_catalog_max,
        marker_present,
        detected_at: read_state_field(&state_path, "last_lag_detected_at")
            .and_then(|s| s.parse::<i64>().ok())
            .unwrap_or(0),
        catalog_at_detection: read_state_field(&state_path, "catalog_max_at_detection")
            .unwrap_or_default(),
        last_force_recovery_at: read_state_field(&state_path, "last_force_recovery_at")
            .and_then(|s| s.parse::<i64>().ok())
            .unwrap_or(0),
        force_attempts: read_state_field(&state_path, "force_attempts")
            .and_then(|s| s.parse::<u64>().ok())
            .unwrap_or(0),
        last_full_failed,
        threshold_segments: config.lag_threshold_segments,
        backoff_seconds: config.gap_recovery_backoff,
        segments_per_log_file: stats.segments_per_log_file,
    };

    let action = decide_gap_recovery(&inp);
    if apply_archive_failure_action(&state_path, &action, &inp) {
        if matches!(action, GapRecoveryAction::KickForArchiveFailure { .. }) {
            kick_async_daemon().await;
        }
        return;
    }
    match action {
        GapRecoveryAction::NoOp => {}

        GapRecoveryAction::Detect {
            catalog_at_detection,
        } => {
            if let Err(e) = fs::write(&gap_marker, "") {
                warn!(error = %e, "pgbackrest-watcher: failed to write gap marker");
                return;
            }
            let _ = write_state_field(&state_path, "last_lag_detected_at", &now.to_string());
            let _ = write_state_field(
                &state_path,
                "catalog_max_at_detection",
                &catalog_at_detection,
            );
            let _ = write_state_field(&state_path, "last_force_recovery_at", "0");
            let _ = write_state_field(&state_path, "force_attempts", "0");
            info!(
                handoff = %inp.handoff_wal,
                catalog_max = %inp.catalog_max,
                lag = inp.lag,
                threshold = inp.threshold_segments,
                failed_count = inp.failed_count,
                last_full_failed = inp.last_full_failed,
                backoff_seconds = inp.backoff_seconds,
                "pgbackrest-watcher: entering gap-recovery, first pkill after backoff if catalog hasn't advanced"
            );
        }

        GapRecoveryAction::BackFillDetectedAt => {
            let _ = write_state_field(&state_path, "last_lag_detected_at", &now.to_string());
        }

        GapRecoveryAction::BackFillCatalogAtDetection { value } => {
            let _ = write_state_field(&state_path, "catalog_max_at_detection", &value);
        }

        GapRecoveryAction::TakeRecoveryDiff => {
            info!(
                catalog_at_detection = %inp.catalog_at_detection,
                catalog_max = %inp.catalog_max,
                force_attempts = inp.force_attempts,
                "pgbackrest-watcher: gap-recovery — catalog advanced, taking diff to anchor restore point"
            );
            // Branch on run_backup's actual return — looking up
            // last_diff_at as a "did it succeed?" proxy would match an
            // unrelated periodic diff that happened to land seconds
            // earlier, and incorrectly clear state on a recovery diff
            // that actually failed. stats.failed_count is the
            // pre-backup fallback for clear_gap_recovery_state's
            // post-backup refresh.
            if run_backup(data_dir, config, Action::Diff, stats).await {
                clear_gap_recovery_state(
                    data_dir,
                    "cleared by gap-recovery diff",
                    stats.failed_count,
                )
                .await;
            } else {
                warn!("pgbackrest-watcher: gap-recovery diff failed; retry on next iteration");
            }
        }

        GapRecoveryAction::KickAsyncDaemon { attempt } => {
            let stuck_min = (now - inp.detected_at) / 60;
            info!(
                catalog_at_detection = %inp.catalog_at_detection,
                handoff = %inp.handoff_wal,
                lag = inp.lag,
                attempt,
                stuck_min,
                "pgbackrest-watcher: gap-recovery — catalog still frozen, pkill async daemon"
            );
            kick_async_daemon().await;
            let _ = write_state_field(&state_path, "last_force_recovery_at", &now.to_string());
            let _ = write_state_field(&state_path, "force_attempts", &attempt.to_string());
        }

        GapRecoveryAction::Wait => {
            // No log line during the wait — per-iteration tracing in the
            // surrounding watcher_iteration loop already surfaces enough
            // state; printing the same "still waiting" message every
            // minute for 10 minutes per backoff cycle is just spam.
        }

        // Dispatched by apply_archive_failure_action above.
        GapRecoveryAction::FollowArchiveFailure
        | GapRecoveryAction::KickForArchiveFailure { .. }
        | GapRecoveryAction::ArchiveFailureOver
        | GapRecoveryAction::ResetArchiveFailureClock => {}
    }
}

#[derive(Debug)]
enum Action {
    Full,
    Diff,
    None { reason: String },
}

/// Whether a full backup may be (re)attempted given the last failure time.
/// `None` last-failure (a clean state, or a deliberate `last_full_at` clear
/// that left no failure marker) is always ready. After a failure, the caller
/// passes the appropriate backoff: the short `initial_full_retry_backoff` while
/// no full exists yet, the long `full_retry_backoff` once one does.
fn full_retry_ready(last_full_failure_at: Option<i64>, now: i64, backoff: u64) -> bool {
    last_full_failure_at.map_or(true, |t| now >= t + backoff as i64)
}

fn decide_action(data_dir: &str, config: &WatcherConfig, stats: &ArchiverStats) -> Action {
    let state_path = format!("{data_dir}/{STATE_FILENAME}");
    let gap_marker = format!("{data_dir}/{GAP_MARKER_FILENAME}");

    let last_full =
        read_state_field(&state_path, "last_full_at").and_then(|s| s.parse::<i64>().ok());
    let last_diff =
        read_state_field(&state_path, "last_diff_at").and_then(|s| s.parse::<i64>().ok());
    let last_full_failed = read_state_field(&state_path, "last_full_failed_count")
        .and_then(|s| s.parse::<i64>().ok())
        .unwrap_or(0);

    let now = now_epoch();

    // WAL_REGRESSION migration in-flight: async daemon was killed and the
    // marker was flipped, but spool cleanup or DCS broadcast may not have
    // completed yet. Stale old-path .ok files would let archive_command
    // return success without uploading WAL to the new path, producing an
    // unrestorable backup. Block all backups until finalization clears the
    // field. finalize_pending_wal_regression_migration_if_needed runs at
    // the top of every watcher_iteration and retries until it succeeds.
    if read_state_field(&state_path, "archive_migration_pending_new_path").is_some() {
        return Action::None {
            reason: "wal_regression migration pending finalization".to_string(),
        };
    }

    // Full-retry backoff. NEEDS_INITIAL and the catalog-verify rc=1 clear both
    // leave last_full_at empty, so a full that keeps FAILING (S3 down, broken
    // backup.info) would otherwise be re-attempted every poll, hammering S3
    // with full-sized pushes. last_full_failure_at has two writers: run_backup
    // when a full FAILS (cleared on success), and the catalog-adoption step
    // when its pgbackrest info probe is inconclusive — both mean "S3 didn't
    // cooperate just now; hold the full". A full that follows a deliberate
    // last_full_at clear (fresh enable, rc=1 self-heal, WAL_REGRESSION
    // migrate) leaves no marker, so it fires as soon as the adoption probe
    // reads the catalog conclusively.
    let last_full_failure_at =
        read_state_field(&state_path, "last_full_failure_at").and_then(|s| s.parse::<i64>().ok());

    // NEEDS_INITIAL_BACKUP — no full on record, take it now. pgbackrest
    // backup brackets the base in pg_backup_start/stop and waits for the
    // closing WAL to archive before declaring success, so a broken
    // archive_command fails the backup loudly instead of producing an
    // unrestorable base. A failed initial full retries on the SHORT
    // initial_full_retry_backoff (not full_retry_backoff): with no base backup
    // at all the cluster is unprotected, so we don't sit out a 10-minute
    // backoff after a transient first-attempt hiccup.
    if last_full.is_none() {
        if full_retry_ready(last_full_failure_at, now, config.initial_full_retry_backoff) {
            return Action::Full;
        }
        return Action::None {
            reason: "initial full within retry backoff".to_string(),
        };
    }
    let last_full = last_full.unwrap();

    // Gap-recovery state machine owns the .pgbackrest_gap_pending marker.
    // While the marker is present, decide_action stays silent —
    // gap_recovery_step already ran this iteration and either took a
    // diff, kicked the async daemon, or is waiting on the backoff.
    // Racing a periodic full on top of an in-flight recovery would burn
    // a full at the worst time (mid-outage).
    if Path::new(&gap_marker).exists() {
        return Action::None {
            reason: "gap-recovery in progress (state machine owns the marker)".to_string(),
        };
    }

    // Periodic full. full_interval=0 disables periodic fulls (gap +
    // initial still fire). Same retry backoff so a failing periodic full
    // doesn't re-fire every poll once it's due.
    if config.full_interval > 0 && now >= last_full + config.full_interval as i64 {
        if full_retry_ready(last_full_failure_at, now, config.full_retry_backoff) {
            return Action::Full;
        }
        return Action::None {
            reason: "periodic full within retry backoff".to_string(),
        };
    }

    // Periodic diff.
    if config.diff_interval > 0 {
        let diff_anchor = last_diff.unwrap_or(last_full);
        if now >= diff_anchor + config.diff_interval as i64 {
            return Action::Diff;
        }
    }

    Action::None {
        reason: all_gates_clean_reason(last_full, last_diff, stats.failed_count, last_full_failed),
    }
}

/// The reason logged when an iteration has nothing to do. The two counters
/// are `pg_stat_archiver.failed_count` now and at the last full backup, and
/// are named for that: printed as `failed=` and `last_full_failed=` they read
/// as failed backups. The text up to `last_full=` is matched by the PITR
/// monitor's noise filter and stays as it is.
fn all_gates_clean_reason(
    last_full: i64,
    last_diff: Option<i64>,
    archive_failures: i64,
    archive_failures_at_last_full: i64,
) -> String {
    format!(
        "all gates clean (last_full={last_full}, last_diff={last_diff:?}, wal_archive_failures={archive_failures}, wal_archive_failures_at_last_full={archive_failures_at_last_full})"
    )
}

// ---- Backup stall watchdog ------------------------------------------------
//
// `pgbackrest backup` has no bound of its own: a backup wedged on a hung
// bucket connection (or anything else that stops it copying) used to block
// this loop forever — no further backups, no iteration lines, while
// archive-push kept working, so the only visible symptom was a catalog whose
// newest backup kept ageing. The backup now runs as a child supervised by
// PROGRESS, never by wall clock: a multi-TB full legitimately runs for hours.
//
// Progress source: `pgbackrest info --output=json` reports a running backup's
// progress under the stanza's `status.lock.backup` — `held` (a valid backup
// lock exists on this host), `size` (total bytes) and `size-cplt` (bytes
// copied so far), the latter two only once the copy phase has started
// (pgBackRest >= 2.38; src/command/info/info.c, stanzaStatusBackupLockAdd:
// STATUS_KEY_LOCK_HELD_VAR "held", STATUS_KEY_LOCK_SIZE_VAR "size",
// STATUS_KEY_LOCK_SIZE_COMPLETE_VAR "size-cplt" — unchanged in 2.59.0). The
// lock is read from this host's lock-path, which is where the child runs.

/// One observation of the running backup's progress. Any change between two
/// observations counts as progress (lock taken, copy phase started, bytes
/// copied).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct BackupProgress {
    held: bool,
    size_complete: Option<u64>,
    size: Option<u64>,
}

/// Extract `status.lock.backup` of stanza `main` from `pgbackrest info
/// --output=json`. `None` when the JSON is unparseable or carries no lock
/// object — callers treat that as an inconclusive probe.
fn parse_backup_progress(info_json: &str) -> Option<BackupProgress> {
    let v: serde_json::Value = serde_json::from_str(info_json).ok()?;
    let stanza = v
        .as_array()?
        .iter()
        .find(|s| s.get("name").and_then(|n| n.as_str()) == Some("main"))?;
    let lock = stanza.get("status")?.get("lock")?.get("backup")?;
    if !lock.is_object() {
        return None;
    }
    Some(BackupProgress {
        held: lock.get("held").and_then(|h| h.as_bool()).unwrap_or(false),
        size_complete: lock.get("size-cplt").and_then(|s| s.as_u64()),
        size: lock.get("size").and_then(|s| s.as_u64()),
    })
}

/// Effective stall window for a backup of `size` bytes (0 = not reported
/// yet): max(floor, 0.11 % of size / min rate). See `StallConfig`.
fn backup_stall_window(size: u64, cfg: &StallConfig) -> u64 {
    let scaled = size / 10_000 * 11 / cfg.min_bytes_per_second.max(1);
    scaled.max(cfg.floor_seconds)
}

/// Pure stall bookkeeping: feed it every probe result, ask it whether the
/// backup has stalled. An inconclusive probe resets the observation window.
#[derive(Debug)]
struct StallTracker {
    last: Option<BackupProgress>,
    last_progress_at: i64,
}

impl StallTracker {
    fn new(started_at: i64) -> Self {
        Self {
            last: None,
            last_progress_at: started_at,
        }
    }

    fn observe(&mut self, now: i64, probe: Option<BackupProgress>) {
        if let Some(p) = probe {
            if self.last != Some(p) {
                self.last = Some(p);
                self.last_progress_at = now;
            }
        } else {
            // Telemetry failure is not evidence that the backup stopped.
            // Require a full fresh window after observations resume.
            self.last = None;
            self.last_progress_at = now;
        }
    }

    fn size(&self) -> u64 {
        self.last.and_then(|p| p.size).unwrap_or(0)
    }

    fn stalled_for(&self, now: i64) -> u64 {
        (now - self.last_progress_at).max(0) as u64
    }

    fn is_stalled(&self, now: i64, cfg: &StallConfig) -> bool {
        self.last.is_some()
            && cfg.floor_seconds > 0
            && self.stalled_for(now) >= backup_stall_window(self.size(), cfg)
    }
}

/// Every descendant PID of `pid`, depth-first, via `pgrep -P` (procps is in
/// the image; the watcher already relies on pgrep/pkill).
async fn descendant_pids(pid: u32) -> Vec<u32> {
    let mut out = Vec::new();
    let mut stack = vec![pid];
    while let Some(p) = stack.pop() {
        let Ok(o) = Command::new("pgrep")
            .args(["-P", &p.to_string()])
            .output()
            .await
        else {
            continue;
        };
        for child in String::from_utf8_lossy(&o.stdout)
            .split_whitespace()
            .filter_map(|s| s.parse::<u32>().ok())
        {
            out.push(child);
            stack.push(child);
        }
    }
    out
}

fn send_signal(pid: u32, sig: nix::sys::signal::Signal) {
    let _ = nix::sys::signal::kill(nix::unistd::Pid::from_raw(pid as i32), sig);
}

/// SIGTERM the backup (pgBackRest stops its local workers and releases the
/// stanza lock itself), wait up to the grace period, then SIGKILL whatever of
/// the process tree is still alive. Descendants are snapshotted first: once
/// the parent dies they are reparented and can no longer be found through
/// it. The partial backup left in the repo is pgBackRest's to handle — the
/// next full resumes it, the next diff/incr discards it.
async fn kill_process_tree(child: &mut tokio::process::Child, grace: Duration) {
    use nix::sys::signal::Signal;
    let Some(pid) = child.id() else {
        return;
    };
    let tree = descendant_pids(pid).await;
    send_signal(pid, Signal::SIGTERM);
    if tokio::time::timeout(grace, child.wait()).await.is_err() {
        let _ = child.start_kill();
    }
    for p in tree {
        send_signal(p, Signal::SIGKILL);
    }
}

/// Run `pgbackrest backup --type=<type>` under the stall watchdog and return
/// its exit status (a signal status when the watchdog killed it). A backup
/// whose progress keeps moving runs to completion exactly as an unsupervised
/// call would; `WAL_BACKUP_STALL_SECONDS=0` turns supervision off.
async fn run_backup_supervised(
    backup_type: &str,
    cfg: &StallConfig,
) -> std::io::Result<std::process::ExitStatus> {
    let type_arg = format!("--type={backup_type}");
    let mut args = vec![
        "--stanza=main",
        "backup",
        type_arg.as_str(),
        "--no-expire-auto",
    ];
    if let Some(flag) = backup_start_fast_arg(cfg).await {
        args.push(flag);
    }
    let mut child = Command::new("pgbackrest")
        .args(&args)
        .env_remove("PGHOST")
        .env_remove("PGPORT")
        .spawn()?;
    if cfg.floor_seconds == 0 {
        return child.wait().await;
    }
    let mut tracker = StallTracker::new(now_epoch());
    loop {
        tokio::select! {
            status = child.wait() => return status,
            _ = tokio::time::sleep(Duration::from_secs(cfg.poll_seconds)) => {}
        }
        let probe = pgbackrest_info_json()
            .await
            .and_then(|j| parse_backup_progress(&j));
        let now = now_epoch();
        tracker.observe(now, probe);
        if tracker.is_stalled(now, cfg) {
            // Exited while the probe ran: nothing to kill.
            if let Some(status) = child.try_wait()? {
                return Ok(status);
            }
            warn!(
                backup_type = %backup_type,
                window_seconds = backup_stall_window(tracker.size(), cfg),
                last_progress = ?tracker.last,
                "pgbackrest-watcher: backup stalled: no progress for {}s; killed",
                tracker.stalled_for(now)
            );
            kill_process_tree(&mut child, Duration::from_secs(cfg.kill_grace_seconds)).await;
            return child.wait().await;
        }
    }
}

/// Drop the page cache a full backup filled, keeping what was cached before
/// it started, and log what the container's page cache came down to.
async fn release_backup_page_cache(snapshot: page_cache::Snapshot) {
    let before = page_cache::cgroup_file_bytes();
    let released = match tokio::task::spawn_blocking(move || page_cache::release(&snapshot)).await {
        Ok(released) => released,
        Err(e) => {
            warn!(error = %e, "pgbackrest-watcher: could not release the page cache the full backup filled");
            return;
        }
    };
    let after = page_cache::cgroup_file_bytes();
    info!(
        files = released.files,
        released_mib = released.bytes >> 20,
        page_cache_before_mib = ?before.map(|b| b >> 20),
        page_cache_after_mib = ?after.map(|b| b >> 20),
        "pgbackrest-watcher: released the page cache the full backup filled"
    );
}

/// Run `pgbackrest backup --type=<type>` and apply the post-success
/// bookkeeping (state-file timestamps, gap-recovery state clear on a
/// full, PITR anchor emit). Returns `true` if the backup succeeded so
/// callers can branch on the actual exit code rather than guessing from
/// `last_diff_at` proxies that could match an unrelated periodic diff
/// completed seconds earlier.
async fn run_backup(
    data_dir: &str,
    config: &WatcherConfig,
    action: Action,
    stats_pre: &ArchiverStats,
) -> bool {
    let backup_type = match action {
        Action::Full => "full",
        Action::Diff => "diff",
        Action::None { .. } => return false,
    };
    info!(backup_type = %backup_type, "pgbackrest-watcher: running pgbackrest backup --type={backup_type}");

    // --no-expire-auto: pgBackRest's default (expire-auto=y) runs the
    // post-backup retention expire as part of this same command, so a
    // failure/timeout during expire (e.g. a slow S3-compatible endpoint on
    // the post-backup bucket listing) makes `backup` itself return non-zero
    // even though the backup already landed and is durable in the catalog.
    // That false failure used to keep last_full_at empty forever, so
    // decide_action treated the backup as permanently overdue and re-ran a
    // brand-new FULL upload every retry cycle — unbounded egress from
    // re-uploading the entire database in a loop. Expire now runs as its
    // own explicit, non-gating step below, only after the backup is
    // confirmed to have actually succeeded. Mirrors postgres-ssl's
    // `pgbackrest-backup-watcher.sh` fix.
    // A full reads the whole data directory through the page cache, and the
    // container is metered with those pages until they are dropped. A diff
    // reads what changed since the full and is left alone.
    let cache_before = if backup_type == "full" {
        let root = PathBuf::from(data_dir);
        tokio::task::spawn_blocking(move || page_cache::snapshot(&root))
            .await
            .ok()
    } else {
        None
    };

    let mut res = run_backup_supervised(backup_type, &config.stall).await;

    // Exit 55 = FileMissingError: backup.info absent — stanza was never
    // initialized (bootstrap stanza-create failed or timed out on first
    // boot). Run stanza-create now and retry once; the watcher loop handles
    // subsequent retries.
    if res.as_ref().ok().and_then(|s| s.code()) == Some(55) {
        info!("pgbackrest-watcher: stanza not initialized (exit 55), running stanza-create then retrying");
        let sc = Command::new("pgbackrest")
            .args(["--stanza=main", "stanza-create"])
            .env_remove("PGHOST")
            .env_remove("PGPORT")
            .status()
            .await;
        match sc {
            Ok(s) if s.success() => info!("pgbackrest-watcher: stanza-create completed"),
            Ok(s) => warn!(status = ?s, "pgbackrest-watcher: stanza-create failed"),
            Err(e) => warn!(error = %e, "pgbackrest-watcher: stanza-create invocation failed"),
        }
        res = run_backup_supervised(backup_type, &config.stall).await;
    }

    // Whether or not the backup succeeded: a full that failed halfway read
    // its half all the same.
    if let Some(snapshot) = cache_before {
        release_backup_page_cache(snapshot).await;
    }

    match res {
        Ok(s) if s.success() => {
            let now = now_epoch();
            let state_path = format!("{data_dir}/{STATE_FILENAME}");
            match backup_type {
                "full" => {
                    let _ = write_state_field(&state_path, "last_full_at", &now.to_string());
                    let _ = write_state_field(&state_path, "last_diff_at", &now.to_string());
                    // Clear the failure marker so a subsequent deliberate
                    // last_full_at clear (catalog-verify rc=1, WAL_REGRESSION
                    // migrate) re-fires the full immediately rather than
                    // inheriting this run's backoff.
                    let _ = write_state_field(&state_path, "last_full_failure_at", "");
                    // pgbackrest backup exiting 0 is proof S3 has the full.
                    // Stamp last_catalog_verify_at so catalog_verify_step
                    // skips the next-iteration immediate check (which fires
                    // whenever last_catalog_verify_at is unset) and defers to
                    // the normal catalog_verify_interval cadence instead.
                    let _ =
                        write_state_field(&state_path, "last_catalog_verify_at", &now.to_string());
                    // clear_gap_recovery_state refreshes pg_stat_archiver
                    // and writes last_full_failed_count itself — folds any
                    // failure-during-backup into the anchor so the next
                    // iteration doesn't re-fire detection. Pre-backup
                    // failed_count is the fallback if the post-backup
                    // refresh errors (pg restart, brief unavailability).
                    clear_gap_recovery_state(
                        data_dir,
                        "cleared by full backup",
                        stats_pre.failed_count,
                    )
                    .await;
                }
                "diff" => {
                    let _ = write_state_field(&state_path, "last_diff_at", &now.to_string());
                }
                _ => {}
            }
            info!(backup_type = %backup_type, "pgbackrest-watcher: backup --type={backup_type} completed");

            // Retention is best-effort and deliberately decoupled from
            // backup success (see --no-expire-auto above): a failure here
            // just leaves old backups/WAL around for one more cycle. The
            // next scheduled backup (full or diff, per the normal cadence —
            // no dedicated retry loop for expire alone) tries again;
            // nothing about current restorability regresses in the
            // meantime. Logged distinctly from "backup failed" above so
            // this can't be mistaken for a backup failure.
            let expire_res = Command::new("pgbackrest")
                .args(["--stanza=main", "expire"])
                .env_remove("PGHOST")
                .env_remove("PGPORT")
                .status()
                .await;
            match expire_res {
                Ok(s) if s.success() => {}
                Ok(s) => {
                    warn!(status = ?s, backup_type = %backup_type, "pgbackrest-watcher: expire failed after successful backup (retention not enforced this cycle; will retry after next backup)")
                }
                Err(e) => {
                    warn!(error = %e, backup_type = %backup_type, "pgbackrest-watcher: expire invocation failed after successful backup (retention not enforced this cycle; will retry after next backup)")
                }
            }

            emit_pitr_anchor().await;
            true
        }
        Ok(s) => {
            // Record failure time only for fulls so decide_action can space
            // failing-full retries (full_retry_backoff) without hammering S3
            // every poll. Diffs aren't gated. A backup the stall watchdog
            // killed lands here like any other failure: same marker, same
            // backoff, and the loop carries on.
            if backup_type == "full" {
                let state_path = format!("{data_dir}/{STATE_FILENAME}");
                let _ = write_state_field(
                    &state_path,
                    "last_full_failure_at",
                    &now_epoch().to_string(),
                );
            }
            warn!(status = ?s, backup_type = %backup_type, "pgbackrest-watcher: backup --type={backup_type} failed (will retry next poll)");
            false
        }
        Err(e) => {
            if backup_type == "full" {
                let state_path = format!("{data_dir}/{STATE_FILENAME}");
                let _ = write_state_field(
                    &state_path,
                    "last_full_failure_at",
                    &now_epoch().to_string(),
                );
            }
            warn!(error = %e, "pgbackrest-watcher: backup invocation failed");
            false
        }
    }
}

/// Emits one transactional commit right after a successful backup so the
/// PITR picker has a commit-timestamp anchor to clamp `recovery_target_time`
/// against. Without this, a brand-new cluster with a base backup but zero
/// user commits leaves `pg_last_committed_xact()` and
/// `pg_xact_commit_timestamp(newest_commit_ts_xid from pg_control_checkpoint())`
/// both NULL — the picker has no safe ceiling and any restore target FATALs
/// recovery with "recovery ended before configured recovery target was
/// reached" (it only stops at XLOG_XACT_COMMIT records).
///
/// `transactional=true` produces a real XLOG_XACT_COMMIT record with a
/// commit timestamp, populates `pg_commit_ts/`, and the next checkpoint
/// persists `newest_commit_ts_xid` into pg_control. The picker's
/// GREATEST-of-two-sources query picks it up on the next 30s probe refresh.
///
/// Idempotent: every subsequent backup re-fires the emit. If the cluster
/// already has user commits, the extra anchor is invisible noise (one
/// trivial transaction, no table side effect). Failure is non-fatal — the
/// next iteration's backup retries.
async fn emit_pitr_anchor() {
    let res = Command::new("psql")
        .args([
            "-U",
            crate::local_superuser().as_str(),
            "-h",
            "/var/run/postgresql",
            "-tAXq",
            "-c",
            "SELECT pg_logical_emit_message(true, 'rwy_pitr_anchor', '')",
        ])
        .env_remove("PGHOST")
        .env_remove("PGPORT")
        .output()
        .await;
    match res {
        Ok(o) if o.status.success() => info!("pgbackrest-watcher: pitr anchor emitted"),
        Ok(o) => warn!(
            status = ?o.status,
            stderr = %String::from_utf8_lossy(&o.stderr),
            "pgbackrest-watcher: pitr anchor emit failed (non-fatal)"
        ),
        Err(e) => {
            warn!(error = %e, "pgbackrest-watcher: pitr anchor invocation failed (non-fatal)")
        }
    }
}

fn read_state_field(state_path: &str, field: &str) -> Option<String> {
    let content = fs::read_to_string(state_path).ok()?;
    let prefix = format!("{field}=");
    content
        .lines()
        .filter_map(|line| line.strip_prefix(&prefix))
        .next_back()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

fn write_state_field(state_path: &str, field: &str, value: &str) -> Result<()> {
    let prefix = format!("{field}=");
    let existing = fs::read_to_string(state_path).unwrap_or_default();
    let mut new_lines: Vec<String> = existing
        .lines()
        .filter(|line| !line.starts_with(&prefix))
        .map(|s| s.to_string())
        .collect();
    new_lines.push(format!("{field}={value}"));
    let mut out = new_lines.join("\n");
    out.push('\n');
    // A temporary file and a rename, as the standalone image's watcher does:
    // a reader (or a volume snapshot) sees the old file or the new one, and
    // the write succeeds whoever owns the current file, because it only
    // needs the directory (PGDATA, the watcher's own). Rewriting in place
    // failed with EACCES on a state file left owned by root, every write was
    // dropped, and a cleared last_full_at never stayed cleared: no new full.
    let tmp = format!("{state_path}.tmp");
    fs::write(&tmp, out)?;
    fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o640))?;
    fs::rename(&tmp, state_path)?;
    Ok(())
}

/// State-file fields renamed when the archive-path migration stopped being
/// specific to WAL regression (the standalone image renamed them first; its
/// volumes carry the new names, and this image's older builds wrote the old
/// ones).
const LEGACY_STATE_FIELDS: [(&str, &str); 2] = [
    ("wal_regression_orig_path", "archive_migration_orig_path"),
    (
        "wal_regression_pending_new_path",
        "archive_migration_pending_new_path",
    ),
];

/// One-shot rename of the legacy field names, at watcher start, so every
/// reader can assume the new names and nothing reads with a fallback (a
/// fallback would never let the "cleared" state stick: writing the new key
/// empty while a legacy key still held a path would keep resolving to the
/// stale path). A populated new key wins: only the legacy writer set the
/// legacy key, so the rename already ran and the legacy line is a leftover.
fn migrate_legacy_state_field_names(state_path: &str) -> Result<()> {
    if !Path::new(state_path).exists() {
        return Ok(());
    }
    for (legacy, new) in LEGACY_STATE_FIELDS {
        let prefix = format!("{legacy}=");
        let contents = fs::read_to_string(state_path)?;
        if !contents.lines().any(|l| l.starts_with(&prefix)) {
            continue;
        }
        let value = read_state_field(state_path, legacy);
        if read_state_field(state_path, new).is_none() {
            if let Some(v) = value.as_deref() {
                write_state_field(state_path, new, v)?;
            }
        }
        let contents = fs::read_to_string(state_path)?;
        let mut kept: Vec<&str> = contents
            .lines()
            .filter(|l| !l.starts_with(&prefix))
            .collect();
        kept.push("");
        let tmp = format!("{state_path}.tmp");
        fs::write(&tmp, kept.join("\n"))?;
        fs::rename(&tmp, state_path)?;
        info!("pgbackrest-watcher: state: renamed {legacy} → {new}");
    }
    Ok(())
}

fn now_epoch() -> i64 {
    use std::time::{SystemTime, UNIX_EPOCH};
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::{
        apply_archive_failure_action, archived_wal_segment, decide_adopt_backup_history,
        decide_gap_recovery, full_retry_ready, parse_catalog_max, parse_has_full,
        parse_latest_backup_stops, probe_async_duplicate_error, segment_to_number,
        wal_has_async_archive_duplicate_error, AdoptDecision, GapRecoveryAction, GapRecoveryInputs,
        GAP_MARKER_FILENAME,
    };
    use super::{
        converge_repo_path_with_patroni_dcs, patch_patroni_dcs_repo_path, patroni_dcs_repo_path,
        Coordinator, LeaderProbe, WatcherMode, REPO_PATH_MARKER, STATE_FILENAME,
    };
    use std::fs;

    #[test]
    fn all_gates_clean_reason_names_the_counters_as_wal_archive_failures() {
        let reason = super::all_gates_clean_reason(1_796_278_500, Some(1_796_364_900), 5, 5);
        // The PITR monitor filters this line by its opening.
        assert!(reason.starts_with("all gates clean (last_full=1796278500, "));
        assert!(reason.contains("wal_archive_failures=5, wal_archive_failures_at_last_full=5"));
        // As `failed=5, last_full_failed=5` it read as five failed full backups.
        assert!(!reason.contains(" failed="));
        assert!(!reason.contains("last_full_failed="));
    }

    #[test]
    fn legacy_state_field_names_are_renamed_once_and_a_populated_new_key_wins() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(STATE_FILENAME);
        let path = path.to_str().unwrap();
        fs::write(
            path,
            "last_full_at=1\nwal_regression_orig_path=/old\nwal_regression_pending_new_path=/legacy\narchive_migration_pending_new_path=/already\n",
        )
        .unwrap();
        super::migrate_legacy_state_field_names(path).unwrap();
        let out = fs::read_to_string(path).unwrap();
        assert!(!out.contains("wal_regression_"), "{out}");
        assert!(out.contains("archive_migration_orig_path=/old\n"), "{out}");
        assert!(
            out.contains("archive_migration_pending_new_path=/already\n"),
            "{out}"
        );
        assert!(out.contains("last_full_at=1\n"), "{out}");
        // A second start finds nothing to do.
        super::migrate_legacy_state_field_names(path).unwrap();
        assert_eq!(fs::read_to_string(path).unwrap(), out);
    }

    #[test]
    fn patroni_mode_asks_patroni_standalone_asks_the_local_server() {
        assert_eq!(
            WatcherMode::Patroni.leader_probe(),
            LeaderProbe::PatroniRestApi
        );
        assert_eq!(
            WatcherMode::Standalone.leader_probe(),
            LeaderProbe::LocalPrimary
        );
    }

    #[test]
    fn only_patroni_mode_mirrors_the_repo_path_through_dcs() {
        assert!(WatcherMode::Patroni.uses_dcs_repo_path());
        assert!(!WatcherMode::Standalone.uses_dcs_repo_path());
    }

    /// Standalone has no Patroni REST API. Every DCS step must return
    /// without a request — the client here points nowhere real, so any
    /// attempt would surface as an error — and must leave the volume's
    /// repo-path marker and watcher state exactly as they were.
    #[tokio::test]
    async fn standalone_skips_every_dcs_step_and_keeps_the_marker() {
        let dir = tempfile::tempdir().unwrap();
        let data_dir = dir.path().to_str().unwrap();
        let marker = dir.path().join(REPO_PATH_MARKER);
        let state = dir.path().join(STATE_FILENAME);
        fs::write(&marker, "/pgbackrest/cluster-7000000000000000001\n").unwrap();
        fs::write(&state, "last_full_at=1700000000\n").unwrap();

        let coord = Coordinator {
            http: reqwest::Client::builder()
                .timeout(std::time::Duration::from_millis(200))
                .build()
                .unwrap(),
            mode: WatcherMode::Standalone,
        };
        assert_eq!(patroni_dcs_repo_path(&coord).await.unwrap(), None);
        patch_patroni_dcs_repo_path(&coord, "/pgbackrest/cluster-1")
            .await
            .unwrap();
        converge_repo_path_with_patroni_dcs(data_dir, &coord)
            .await
            .unwrap();

        assert_eq!(
            fs::read_to_string(&marker).unwrap(),
            "/pgbackrest/cluster-7000000000000000001\n"
        );
        assert_eq!(
            fs::read_to_string(&state).unwrap(),
            "last_full_at=1700000000\n"
        );
    }

    /// Baseline `GapRecoveryInputs` for tests — every field at its
    /// "nothing happening" default. Individual tests override only the
    /// fields they care about. Mirrors `WatcherConfig::from_env`
    /// defaults: threshold=32 segments, backoff=600s.
    fn base_inputs() -> GapRecoveryInputs {
        GapRecoveryInputs {
            now: 10_000,
            lag: 0,
            catalog_max: String::new(),
            handoff_wal: String::new(),
            failed_count: 0,
            last_archived_epoch: 0,
            last_failed_epoch: 0,
            last_failed_wal: String::new(),
            failed_wal_catalog_max: String::new(),
            marker_present: false,
            detected_at: 0,
            catalog_at_detection: String::new(),
            last_force_recovery_at: 0,
            force_attempts: 0,
            last_full_failed: 0,
            threshold_segments: 32,
            backoff_seconds: 600,
            segments_per_log_file: 256,
        }
    }

    #[test]
    fn full_retry_ready_no_prior_failure_is_always_ready() {
        // Clean state / deliberate last_full_at clear (no failure marker) →
        // fire immediately, regardless of backoff.
        assert!(full_retry_ready(None, 10_000, 600));
        assert!(full_retry_ready(None, 0, 600));
    }

    #[test]
    fn full_retry_ready_respects_backoff_window() {
        // Failed at t=1000; not ready until t >= 1000 + backoff.
        assert!(!full_retry_ready(Some(1000), 1029, 30)); // 29s elapsed < 30
        assert!(full_retry_ready(Some(1000), 1030, 30)); // exactly at the window
        assert!(full_retry_ready(Some(1000), 5000, 30)); // well past
    }

    #[test]
    fn initial_full_retries_far_sooner_than_periodic_full() {
        // The whole point of the fix: after the same first-attempt failure, the
        // initial full (short backoff) is ready long before a periodic full
        // (long backoff) would be. 60s after a failure with the defaults:
        let failed_at = Some(1000_i64);
        let now = 1060; // 60s later
        assert!(full_retry_ready(failed_at, now, 30)); // initial: ready
        assert!(!full_retry_ready(failed_at, now, 600)); // periodic: still backing off
    }

    #[test]
    fn segment_to_number_real_values() {
        // Real cache values (admin monitor warning detail). Lag must match
        // the segment math the monitor uses (713 segments for both).
        assert_eq!(
            segment_to_number("000000010000001D000000ED", 256),
            Some(7661)
        );
        assert_eq!(
            segment_to_number("000000010000001B00000024", 256),
            Some(6948)
        );
        assert_eq!(
            segment_to_number("000000010000001D000000ED", 256).unwrap()
                - segment_to_number("000000010000001B00000024", 256).unwrap(),
            713
        );
    }

    #[test]
    fn archived_wal_segment_reduces_real_pg_stat_archiver_values() {
        // Plain segment: itself.
        assert_eq!(
            archived_wal_segment("000000010000000000000005"),
            Some("000000010000000000000005")
        );
        // Backup label, archived after every pg_backup_stop. This exact
        // shape was rejected in CI and sent the watcher down the S3
        // blind-spot path on a healthy cluster.
        assert_eq!(
            archived_wal_segment("00000002000000000000000D.00000028.backup"),
            Some("00000002000000000000000D")
        );
        // Partial segment, archived on promotion.
        assert_eq!(
            archived_wal_segment("000000010000000000000005.partial"),
            Some("000000010000000000000005")
        );
        // Timeline history file: names no segment.
        assert_eq!(archived_wal_segment("00000002.history"), None);
        // Genuine garbage stays None rather than being coerced.
        assert_eq!(archived_wal_segment(""), None);
        assert_eq!(archived_wal_segment("not-a-wal"), None);
        assert_eq!(archived_wal_segment("00000001000000000000000.backup"), None);
        assert_eq!(
            archived_wal_segment("zzzzzzzzzzzzzzzzzzzzzzzz.00000028.backup"),
            None
        );
    }

    #[test]
    fn archived_wal_segment_feeds_segment_to_number() {
        // The point of the reduction: a backup label must measure the same
        // handoff position as the plain segment it labels.
        let plain = segment_to_number(
            archived_wal_segment("00000002000000000000000D").unwrap(),
            256,
        );
        let labelled = segment_to_number(
            archived_wal_segment("00000002000000000000000D.00000028.backup").unwrap(),
            256,
        );
        assert_eq!(plain, labelled);
        assert_eq!(plain, Some(0x0D));

        // ...and the regression itself: the raw value is what probe_catalog_max
        // used to hand segment_to_number, which rejected it and produced the
        // Err the caller mistook for an S3 blackout.
        assert_eq!(
            segment_to_number("00000002000000000000000D.00000028.backup", 256),
            None
        );
    }

    #[test]
    fn segment_to_number_rejects_malformed() {
        assert_eq!(segment_to_number("", 256), None);
        assert_eq!(segment_to_number("not24", 256), None);
        assert_eq!(segment_to_number("abcdefghijklmnopqrstuvwx", 256), None); // 24 non-hex
        assert_eq!(segment_to_number("000000010000001B0000002", 256), None); // 23 chars
        assert_eq!(segment_to_number("000000010000001B0000002__", 256), None); // 25 chars
    }

    #[test]
    fn segment_to_number_non_default_segsize() {
        // wal_segment_size = 32 MiB → segments_per_log_file = 128. A WAL
        // file name like 00000001 00000002 0000005A means "log 2, offset
        // 0x5A" = 2*128 + 0x5A under 32 MiB segsize (vs. 2*256 + 0x5A
        // = 602 under the 16 MiB hardcode).
        assert_eq!(
            segment_to_number("00000001000000020000005A", 128),
            Some(2 * 128 + 0x5A)
        );
        // wal_segment_size = 1 MiB → segments_per_log_file = 4096.
        assert_eq!(
            segment_to_number("00000001000000010000000A", 4096),
            Some(4096 + 0x0A)
        );
        // Two segments across an XLogId boundary scale linearly with
        // segments_per_log_file: same hex inputs, different divisor.
        let a16 = segment_to_number("000000010000000200000010", 256).unwrap();
        let b16 = segment_to_number("000000010000000100000010", 256).unwrap();
        assert_eq!(a16 - b16, 256);
        let a32 = segment_to_number("000000010000000200000010", 128).unwrap();
        let b32 = segment_to_number("000000010000000100000010", 128).unwrap();
        assert_eq!(a32 - b32, 128);
    }

    #[test]
    fn parse_catalog_max_picks_matching_timeline() {
        // Single-timeline case (the AlgoEd-shape input).
        let info = r#"[{"archive":[{"id":"18-1","min":"000000010000000000000001","max":"000000010000001B00000024"}],"backup":[]}]"#;
        assert_eq!(
            parse_catalog_max(info, "00000001").unwrap(),
            Some("000000010000001B00000024".to_string())
        );
        // Wrong timeline → None.
        assert_eq!(parse_catalog_max(info, "00000002").unwrap(), None);
    }

    #[test]
    fn parse_catalog_max_handles_multi_timeline() {
        // Multi-timeline post-failover catalog. Match the requested one.
        let info = r#"[{"archive":[
            {"id":"18-1","min":"000000010000000000000001","max":"000000010000001A00000010"},
            {"id":"18-2","min":"000000020000000000000005","max":"000000020000000200000050"}
        ],"backup":[]}]"#;
        assert_eq!(
            parse_catalog_max(info, "00000002").unwrap(),
            Some("000000020000000200000050".to_string())
        );
        assert_eq!(
            parse_catalog_max(info, "00000001").unwrap(),
            Some("000000010000001A00000010".to_string())
        );
    }

    #[test]
    fn parse_catalog_max_returns_none_when_timeline_absent() {
        let info = r#"[{"archive":[],"backup":[]}]"#;
        assert_eq!(parse_catalog_max(info, "00000001").unwrap(), None);
    }

    #[test]
    fn parse_catalog_max_errors_on_malformed_json() {
        // The bug this whole change fixes: previous text-match extractor
        // silently returned None ("treat as no entries") for unparseable
        // output, which the caller collapsed to lag=0 — masking real
        // wedges. parse_catalog_max now bubbles a serde_json error so the
        // caller logs "probe failed" and leaves state alone instead of
        // pretending everything's fine.
        assert!(parse_catalog_max("not json at all", "00000001").is_err());
        assert!(parse_catalog_max("{\"not\": \"an array\"}", "00000001").is_err());
    }

    #[test]
    fn parse_catalog_max_skips_null_max() {
        // pgBackRest can emit `"max": null` when a stanza exists but the
        // archive section has been wiped. Treat as "no entry for this
        // timeline" rather than a parse error.
        let info = r#"[{"archive":[{"id":"18-1","min":null,"max":null}],"backup":[]}]"#;
        assert_eq!(parse_catalog_max(info, "00000001").unwrap(), None);
    }

    #[test]
    fn parse_catalog_max_handles_pretty_printed_json() {
        // Review feedback: JSON output may include spaces/newlines. The old
        // substring matcher would silently return None here.
        let info = r#"[
          {
            "archive": [
              { "id": "18-1", "min": "000000010000000000000001", "max": "000000010000001B00000024" }
            ],
            "backup": []
          }
        ]"#;
        assert_eq!(
            parse_catalog_max(info, "00000001").unwrap(),
            Some("000000010000001B00000024".to_string())
        );
    }

    // ---- parse_has_full: catalog-verify backup detection ----

    #[test]
    fn parse_has_full_detects_full() {
        let info = r#"[{"archive":[],"backup":[{"type":"full","label":"x"}]}]"#;
        assert!(parse_has_full(info).unwrap());
    }

    #[test]
    fn parse_has_full_false_on_empty_backup_list() {
        // Stanza exists (post stanza-create) but no full taken yet → conclusive
        // "no full", which drives the NoFull self-heal (clear last_full_at),
        // NOT the inconclusive deadlock path.
        let info = r#"[{"archive":[{"id":"18-1","max":"000000010000000000000003"}],"backup":[]}]"#;
        assert!(!parse_has_full(info).unwrap());
    }

    #[test]
    fn parse_has_full_false_when_only_diff_incr_present() {
        let info = r#"[{"backup":[{"type":"diff"},{"type":"incr"}]}]"#;
        assert!(!parse_has_full(info).unwrap());
    }

    #[test]
    fn parse_has_full_errors_on_malformed_json() {
        // A parse error must surface as Err so the caller classifies it
        // inconclusive — never as a false "no full" that would wrongly clear
        // last_full_at on a transient unparseable response.
        assert!(parse_has_full("not json").is_err());
    }

    // ---- parse_latest_backup_stops: catalog adoption ----

    #[test]
    fn parse_latest_backup_stops_picks_newest_of_each_type() {
        let info = r#"[{"backup":[
            {"type":"full","timestamp":{"start":100,"stop":200}},
            {"type":"diff","timestamp":{"start":300,"stop":400}},
            {"type":"full","timestamp":{"start":150,"stop":250}},
            {"type":"incr","timestamp":{"start":500,"stop":600}}
        ]}]"#;
        assert_eq!(
            parse_latest_backup_stops(info).unwrap(),
            (Some(250), Some(400))
        );
    }

    #[test]
    fn parse_latest_backup_stops_none_when_no_backups() {
        let info = r#"[{"archive":[{"id":"18-1"}],"backup":[]}]"#;
        assert_eq!(parse_latest_backup_stops(info).unwrap(), (None, None));
    }

    #[test]
    fn parse_latest_backup_stops_skips_entries_without_timestamp() {
        // Older catalog entries or partial JSON: an entry missing
        // timestamp.stop must not panic or poison the others.
        let info = r#"[{"backup":[
            {"type":"full"},
            {"type":"full","timestamp":{"start":100,"stop":200}}
        ]}]"#;
        assert_eq!(parse_latest_backup_stops(info).unwrap(), (Some(200), None));
    }

    #[test]
    fn parse_latest_backup_stops_errors_on_malformed_json() {
        // Err (not (None, None)) so the adopt step skips this iteration
        // instead of concluding "fresh stanza" from a transient bad read.
        assert!(parse_latest_backup_stops("not json").is_err());
    }

    // ---- decide_adopt_backup_history: catalog-history adoption on promotion ----

    const FULL_ONLY_INFO: &str = r#"[{"backup":[
        {"type":"full","timestamp":{"start":100,"stop":200}}
    ]}]"#;

    const FULL_AND_NEWER_DIFF_INFO: &str = r#"[{"backup":[
        {"type":"full","timestamp":{"start":100,"stop":200}},
        {"type":"diff","timestamp":{"start":300,"stop":400}}
    ]}]"#;

    const FULL_AND_OLDER_DIFF_INFO: &str = r#"[{"backup":[
        {"type":"full","timestamp":{"start":300,"stop":400}},
        {"type":"diff","timestamp":{"start":100,"stop":200}}
    ]}]"#;

    const NO_BACKUP_INFO: &str = r#"[{"archive":[{"id":"18-1"}],"backup":[]}]"#;

    #[test]
    fn adopt_not_applicable_when_local_full_already_present() {
        // has_local_full=true short-circuits regardless of what the catalog
        // holds — decide_action already owns a node with local state.
        assert_eq!(
            decide_adopt_backup_history(true, false, Some(FULL_ONLY_INFO)),
            AdoptDecision::NotApplicable
        );
    }

    #[test]
    fn adopt_not_applicable_when_wal_regression_migration_pending() {
        // Mid archive-path migration, pgbackrest info may still read the old
        // path (or the new, empty one) — either way adoption must wait.
        assert_eq!(
            decide_adopt_backup_history(false, true, Some(FULL_ONLY_INFO)),
            AdoptDecision::NotApplicable
        );
    }

    #[test]
    fn adopt_not_applicable_when_both_guards_true() {
        assert_eq!(
            decide_adopt_backup_history(true, true, Some(FULL_ONLY_INFO)),
            AdoptDecision::NotApplicable
        );
    }

    #[test]
    fn adopt_inconclusive_when_probe_returned_nothing() {
        // pgbackrest_info_json() returned None (timeout, spawn failure,
        // non-zero exit, empty output) — not proof of "no full". Distinct
        // from NotApplicable/FreshStanza: the caller backs off and retries
        // rather than treating this as settled either way.
        assert_eq!(
            decide_adopt_backup_history(false, false, None),
            AdoptDecision::Inconclusive
        );
    }

    #[test]
    fn adopt_inconclusive_on_malformed_catalog_json() {
        assert_eq!(
            decide_adopt_backup_history(false, false, Some("not json")),
            AdoptDecision::Inconclusive
        );
    }

    #[test]
    fn adopt_fresh_stanza_when_catalog_conclusively_has_no_backups() {
        // Catalog probe succeeded but the backup list is empty — a real
        // fresh stanza. NEEDS_INITIAL_BACKUP should fire without delay,
        // unlike the Inconclusive case.
        assert_eq!(
            decide_adopt_backup_history(false, false, Some(NO_BACKUP_INFO)),
            AdoptDecision::FreshStanza
        );
    }

    #[test]
    fn adopt_seeds_full_only_when_no_diff_present() {
        assert_eq!(
            decide_adopt_backup_history(false, false, Some(FULL_ONLY_INFO)),
            AdoptDecision::Adopt {
                last_full_at: 200,
                last_diff_at: None,
            }
        );
    }

    #[test]
    fn adopt_seeds_full_and_diff_when_diff_is_newer() {
        assert_eq!(
            decide_adopt_backup_history(false, false, Some(FULL_AND_NEWER_DIFF_INFO)),
            AdoptDecision::Adopt {
                last_full_at: 200,
                last_diff_at: Some(400),
            }
        );
    }

    #[test]
    fn adopt_drops_diff_older_than_the_adopted_full() {
        // A diff stop time from before the newest full is stale relative to
        // it (e.g. an earlier cycle's diff); only last_full_at is seeded so
        // the diff cadence anchors off last_full_at instead.
        assert_eq!(
            decide_adopt_backup_history(false, false, Some(FULL_AND_OLDER_DIFF_INFO)),
            AdoptDecision::Adopt {
                last_full_at: 400,
                last_diff_at: None,
            }
        );
    }

    #[test]
    fn adopt_drops_diff_equal_to_the_adopted_full() {
        // Boundary: diff_stop == full_stop is filtered out (`>`, not `>=`).
        let info = r#"[{"backup":[
            {"type":"full","timestamp":{"start":100,"stop":200}},
            {"type":"diff","timestamp":{"start":100,"stop":200}}
        ]}]"#;
        assert_eq!(
            decide_adopt_backup_history(false, false, Some(info)),
            AdoptDecision::Adopt {
                last_full_at: 200,
                last_diff_at: None,
            }
        );
    }

    #[test]
    fn adopt_picks_newest_full_across_multiple_entries() {
        let info = r#"[{"backup":[
            {"type":"full","timestamp":{"start":100,"stop":200}},
            {"type":"full","timestamp":{"start":500,"stop":600}},
            {"type":"full","timestamp":{"start":300,"stop":400}}
        ]}]"#;
        assert_eq!(
            decide_adopt_backup_history(false, false, Some(info)),
            AdoptDecision::Adopt {
                last_full_at: 600,
                last_diff_at: None,
            }
        );
    }

    #[test]
    fn adopt_ignores_incr_backups() {
        // Only full/diff feed last_full_at/last_diff_at — an incr-only
        // catalog (shouldn't happen without a preceding full/diff, but
        // defensively) must not be adopted as a full.
        let info = r#"[{"backup":[
            {"type":"incr","timestamp":{"start":100,"stop":200}}
        ]}]"#;
        assert_eq!(
            decide_adopt_backup_history(false, false, Some(info)),
            AdoptDecision::FreshStanza
        );
    }

    // ---- apply_adopt_decision: real state-file side effects ----
    //
    // These drive the real, production `apply_adopt_decision` function
    // against a real temp state file (the clock is injected, so no sleeps
    // or wall-clock races — `decide_adopt_backup_history` above already
    // covers what decision gets made from a given probe result; this
    // covers what actually happens to the state file for each decision).

    use super::{apply_adopt_decision, read_state_field, write_state_field};

    /// Fresh tempdir per call. The returned guard keeps the dir alive for
    /// the test's scope and removes it on drop, so no state file survives
    /// into another test or a later `cargo test` run.
    fn temp_state_path() -> (tempfile::TempDir, String) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state").to_string_lossy().into_owned();
        (dir, path)
    }

    #[test]
    fn apply_adopt_writes_full_and_diff_to_state_file() {
        let (_dir, state_path) = temp_state_path();
        let decision = decide_adopt_backup_history(false, false, Some(FULL_AND_NEWER_DIFF_INFO));
        apply_adopt_decision(&state_path, decision, 12345);
        assert_eq!(
            read_state_field(&state_path, "last_full_at"),
            Some("200".to_string())
        );
        assert_eq!(
            read_state_field(&state_path, "last_diff_at"),
            Some("400".to_string())
        );
        assert_eq!(
            read_state_field(&state_path, "last_catalog_verify_at"),
            Some("12345".to_string()),
            "a successful adopt should stamp last_catalog_verify_at so \
             catalog_verify_step doesn't immediately re-probe S3"
        );
    }

    #[test]
    fn apply_adopt_writes_full_only_when_no_diff_adopted() {
        let (_dir, state_path) = temp_state_path();
        let decision = decide_adopt_backup_history(false, false, Some(FULL_ONLY_INFO));
        apply_adopt_decision(&state_path, decision, 12345);
        assert_eq!(
            read_state_field(&state_path, "last_full_at"),
            Some("200".to_string())
        );
        assert_eq!(read_state_field(&state_path, "last_diff_at"), None);
    }

    #[test]
    fn apply_adopt_clears_stale_local_diff_when_catalog_has_none_newer() {
        // A local last_diff_at with no matching last_full_at must not
        // survive adoption: the adopted pair mirrors the catalog, and a
        // stale diff timestamp older than the adopted full would anchor the
        // diff cadence on it instead of the full.
        let (_dir, state_path) = temp_state_path();
        write_state_field(&state_path, "last_diff_at", "50").unwrap();

        let decision = decide_adopt_backup_history(false, false, Some(FULL_ONLY_INFO));
        apply_adopt_decision(&state_path, decision, 12345);

        assert_eq!(
            read_state_field(&state_path, "last_full_at"),
            Some("200".to_string())
        );
        assert_eq!(read_state_field(&state_path, "last_diff_at"), None);
    }

    #[test]
    fn apply_adopt_not_applicable_and_fresh_stanza_touch_nothing() {
        for decision in [AdoptDecision::NotApplicable, AdoptDecision::FreshStanza] {
            let (_dir, state_path) = temp_state_path();
            apply_adopt_decision(&state_path, decision, 12345);
            assert_eq!(read_state_field(&state_path, "last_full_at"), None);
            assert_eq!(read_state_field(&state_path, "last_full_failure_at"), None);
        }
    }

    #[test]
    fn apply_adopt_inconclusive_marker_is_stamped_once_not_refreshed() {
        // Regression test for the redundant-full bug this backoff exists to
        // close: repeated Inconclusive results must not keep pushing the
        // backoff deadline forward with each new `now`, or a genuine S3
        // outage would never fall through to NEEDS_INITIAL_BACKUP at all.
        let (_dir, state_path) = temp_state_path();

        apply_adopt_decision(&state_path, AdoptDecision::Inconclusive, 1000);
        assert_eq!(
            read_state_field(&state_path, "last_full_failure_at"),
            Some("1000".to_string())
        );

        // Later iterations, later "now" values, still Inconclusive: the
        // marker must stay pinned to the FIRST probe's timestamp.
        apply_adopt_decision(&state_path, AdoptDecision::Inconclusive, 5000);
        apply_adopt_decision(&state_path, AdoptDecision::Inconclusive, 9999);
        assert_eq!(
            read_state_field(&state_path, "last_full_failure_at"),
            Some("1000".to_string()),
            "backoff marker must stay pinned to the first inconclusive probe's timestamp"
        );
    }

    #[test]
    fn apply_adopt_success_clears_a_prior_inconclusive_marker() {
        let (_dir, state_path) = temp_state_path();
        apply_adopt_decision(&state_path, AdoptDecision::Inconclusive, 1000);
        assert_eq!(
            read_state_field(&state_path, "last_full_failure_at"),
            Some("1000".to_string())
        );

        let decision = decide_adopt_backup_history(false, false, Some(FULL_ONLY_INFO));
        apply_adopt_decision(&state_path, decision, 2000);

        assert_eq!(read_state_field(&state_path, "last_full_failure_at"), None);
        assert_eq!(
            read_state_field(&state_path, "last_full_at"),
            Some("200".to_string())
        );
    }

    #[test]
    fn apply_adopt_on_unwritable_state_path_leaves_no_partial_state() {
        // Every write targets the same unwritable path (a directory), so
        // this pins the coarse property — no panic, no partial state such
        // as a last_diff_at with no matching last_full_at (which would
        // corrupt decide_action's invariants) — rather than the order of
        // the individual writes.
        let dir = tempfile::tempdir().unwrap();
        let state_path = dir.path().to_string_lossy().into_owned(); // a directory, not a file — write fails
        let decision = decide_adopt_backup_history(false, false, Some(FULL_AND_NEWER_DIFF_INFO));
        apply_adopt_decision(&state_path, decision, 12345);
        assert!(fs::read_dir(dir.path()).unwrap().next().is_none());
    }

    // ---- decide_gap_recovery: state-machine transitions ----
    //
    // The orchestrator (`gap_recovery_step`) is a thin dispatcher around
    // `decide_gap_recovery`. Every state-machine transition has its own
    // variant on `GapRecoveryAction`, and each variant has a test below
    // that pins the conditions that produce it. Future refactors should
    // change the rule set in `decide_gap_recovery` only; the
    // orchestrator's match arms are pure I/O.

    #[test]
    fn not_in_recovery_lag_below_threshold_is_noop() {
        let inp = GapRecoveryInputs {
            lag: 31,
            catalog_max: "000000010000000000000020".into(),
            ..base_inputs()
        };
        assert_eq!(decide_gap_recovery(&inp), GapRecoveryAction::NoOp);
    }

    #[test]
    fn not_in_recovery_lag_at_threshold_triggers_detect() {
        let inp = GapRecoveryInputs {
            lag: 32,
            catalog_max: "000000010000000000000020".into(),
            ..base_inputs()
        };
        assert_eq!(
            decide_gap_recovery(&inp),
            GapRecoveryAction::Detect {
                catalog_at_detection: "000000010000000000000020".into(),
            }
        );
    }

    // ---- archive_command failure that loses no WAL -----------------------
    //
    // `failed_count` past its anchor, no gap marker, lag below the threshold.
    // Segment names: SEG_1F..SEG_22 are consecutive segments on timeline 1.

    const SEG_1F: &str = "00000001000000000000001F";
    const SEG_20: &str = "000000010000000000000020";
    const SEG_21: &str = "000000010000000000000021";
    const SEG_22: &str = "000000010000000000000022";

    /// One archive-push for SEG_20 has just failed: Postgres last archived
    /// SEG_1F at t=9_900, the failure is at t=9_950, the watcher polls at
    /// t=10_000 and the catalog stands at SEG_1F.
    fn failing_inputs() -> GapRecoveryInputs {
        GapRecoveryInputs {
            failed_count: 1,
            last_full_failed: 0,
            last_archived_epoch: 9_900,
            last_failed_epoch: 9_950,
            last_failed_wal: SEG_20.into(),
            handoff_wal: SEG_1F.into(),
            catalog_max: SEG_1F.into(),
            failed_wal_catalog_max: SEG_1F.into(),
            ..base_inputs()
        }
    }

    #[test]
    fn failed_count_growth_alone_is_followed_not_gap_recovery() {
        assert_eq!(
            decide_gap_recovery(&failing_inputs()),
            GapRecoveryAction::FollowArchiveFailure
        );
        // Whatever the size of the jump, and with no archive ever recorded.
        let inp = GapRecoveryInputs {
            failed_count: 13,
            ..base_inputs()
        };
        assert_eq!(
            decide_gap_recovery(&inp),
            GapRecoveryAction::FollowArchiveFailure
        );
    }

    #[test]
    fn archive_failure_is_over_once_postgres_archived_and_catalog_reached_the_segment() {
        // The retry landed: Postgres archived SEG_20 after the failure and
        // the catalog has it.
        let inp = GapRecoveryInputs {
            detected_at: 10_000,
            now: 10_060,
            last_archived_epoch: 9_955,
            handoff_wal: SEG_20.into(),
            catalog_max: SEG_20.into(),
            failed_wal_catalog_max: SEG_20.into(),
            ..failing_inputs()
        };
        assert_eq!(
            decide_gap_recovery(&inp),
            GapRecoveryAction::ArchiveFailureOver
        );
        // Same when the catalog is already past the failed segment.
        let inp = GapRecoveryInputs {
            handoff_wal: SEG_22.into(),
            catalog_max: SEG_22.into(),
            failed_wal_catalog_max: SEG_22.into(),
            ..inp
        };
        assert_eq!(
            decide_gap_recovery(&inp),
            GapRecoveryAction::ArchiveFailureOver
        );
    }

    #[test]
    fn archive_failure_already_over_at_first_sight_is_never_followed() {
        // The failure and its successful retry both fell between two polls.
        let inp = GapRecoveryInputs {
            detected_at: 0,
            last_archived_epoch: 9_955,
            handoff_wal: SEG_20.into(),
            catalog_max: SEG_20.into(),
            failed_wal_catalog_max: SEG_20.into(),
            ..failing_inputs()
        };
        assert_eq!(
            decide_gap_recovery(&inp),
            GapRecoveryAction::ArchiveFailureOver
        );
    }

    #[test]
    fn archive_failure_is_not_over_while_the_catalog_is_short_of_the_segment() {
        // Postgres reports an archive after the failure (the foreground
        // returned 0) but the repo does not have the segment yet.
        let inp = GapRecoveryInputs {
            detected_at: 10_000,
            now: 10_060,
            last_archived_epoch: 9_955,
            handoff_wal: SEG_20.into(),
            ..failing_inputs()
        };
        assert_eq!(decide_gap_recovery(&inp), GapRecoveryAction::Wait);
        // No catalog reading for the segment's timeline is not proof either.
        let inp = GapRecoveryInputs {
            catalog_max: String::new(),
            failed_wal_catalog_max: String::new(),
            ..inp
        };
        assert_eq!(decide_gap_recovery(&inp), GapRecoveryAction::Wait);
    }

    #[test]
    fn archive_failure_is_not_over_while_postgres_has_not_archived_since() {
        // Catalog at or past the failed segment name, but nothing archived
        // after the failure: the failure is still the latest word.
        let inp = GapRecoveryInputs {
            detected_at: 10_000,
            now: 10_060,
            catalog_max: SEG_21.into(),
            failed_wal_catalog_max: SEG_21.into(),
            ..failing_inputs()
        };
        assert_eq!(decide_gap_recovery(&inp), GapRecoveryAction::Wait);
        // Same second counts as not after.
        let inp = GapRecoveryInputs {
            last_archived_epoch: 9_950,
            ..inp
        };
        assert_eq!(decide_gap_recovery(&inp), GapRecoveryAction::Wait);
    }

    #[test]
    fn archive_failure_for_a_non_segment_file_is_over_on_postgres_order_alone() {
        // A timeline history file has no place in the catalog's segment
        // range; Postgres archiving after the failure is the whole answer.
        let inp = GapRecoveryInputs {
            detected_at: 10_000,
            now: 10_060,
            last_failed_wal: "00000002.history".into(),
            last_archived_epoch: 9_955,
            failed_wal_catalog_max: String::new(),
            ..failing_inputs()
        };
        assert_eq!(
            decide_gap_recovery(&inp),
            GapRecoveryAction::ArchiveFailureOver
        );
        // Still failing: followed like any other file.
        let inp = GapRecoveryInputs {
            last_archived_epoch: 9_900,
            ..inp
        };
        assert_eq!(decide_gap_recovery(&inp), GapRecoveryAction::Wait);
    }

    #[test]
    fn archive_failure_on_an_earlier_timeline_is_over_once_a_later_timeline_archives() {
        // After a failover the catalog max is on the new timeline and says
        // nothing about timeline 1. Postgres archives segments in name order,
        // so a timeline-2 segment archived after the failure means SEG_20 of
        // timeline 1 was no longer waiting.
        let inp = GapRecoveryInputs {
            detected_at: 10_000,
            now: 10_060,
            last_archived_epoch: 9_955,
            handoff_wal: "000000020000000000000021".into(),
            catalog_max: "000000020000000000000021".into(),
            failed_wal_catalog_max: String::new(),
            ..failing_inputs()
        };
        assert_eq!(
            decide_gap_recovery(&inp),
            GapRecoveryAction::ArchiveFailureOver
        );
        // A backup label on the later timeline names a segment there too.
        let inp = GapRecoveryInputs {
            handoff_wal: "000000020000000000000021.00000028.backup".into(),
            ..inp
        };
        assert_eq!(
            decide_gap_recovery(&inp),
            GapRecoveryAction::ArchiveFailureOver
        );
        // A history file archived last proves nothing about segments: it
        // jumps the archiver's queue.
        let inp = GapRecoveryInputs {
            handoff_wal: "00000002.history".into(),
            ..inp
        };
        assert_eq!(decide_gap_recovery(&inp), GapRecoveryAction::Wait);
        // Nor does an archive that predates the failure.
        let inp = GapRecoveryInputs {
            handoff_wal: "000000020000000000000021".into(),
            last_archived_epoch: 9_900,
            ..inp
        };
        assert_eq!(decide_gap_recovery(&inp), GapRecoveryAction::Wait);
    }

    #[test]
    fn persistent_archive_failure_kicks_at_each_backoff_and_never_takes_a_backup() {
        let followed = GapRecoveryInputs {
            detected_at: 10_000,
            ..failing_inputs()
        };
        // Inside the first backoff window.
        let inp = GapRecoveryInputs {
            now: 10_599,
            ..followed.clone()
        };
        assert_eq!(decide_gap_recovery(&inp), GapRecoveryAction::Wait);
        // At the window: first kick.
        let inp = GapRecoveryInputs {
            now: 10_600,
            ..followed.clone()
        };
        assert_eq!(
            decide_gap_recovery(&inp),
            GapRecoveryAction::KickForArchiveFailure { attempt: 1 }
        );
        // The next window counts from the kick.
        let kicked = GapRecoveryInputs {
            last_force_recovery_at: 10_600,
            force_attempts: 1,
            ..followed
        };
        let inp = GapRecoveryInputs {
            now: 11_199,
            ..kicked.clone()
        };
        assert_eq!(decide_gap_recovery(&inp), GapRecoveryAction::Wait);
        let inp = GapRecoveryInputs {
            now: 11_200,
            ..kicked
        };
        assert_eq!(
            decide_gap_recovery(&inp),
            GapRecoveryAction::KickForArchiveFailure { attempt: 2 }
        );
    }

    #[test]
    fn lag_at_threshold_enters_gap_recovery_even_while_a_failure_is_followed() {
        let inp = GapRecoveryInputs {
            detected_at: 10_000,
            now: 10_060,
            lag: 32,
            ..failing_inputs()
        };
        assert_eq!(
            decide_gap_recovery(&inp),
            GapRecoveryAction::Detect {
                catalog_at_detection: SEG_1F.into(),
            }
        );
    }

    #[test]
    fn dropped_segment_moves_a_followed_failure_into_gap_recovery_and_ends_in_a_diff() {
        // The wrapper dropped a segment while the failure was being followed:
        // the marker is there, the clock and kick count carry over.
        let dropped = GapRecoveryInputs {
            marker_present: true,
            detected_at: 10_000,
            last_force_recovery_at: 10_600,
            force_attempts: 1,
            now: 10_660,
            ..failing_inputs()
        };
        assert_eq!(
            decide_gap_recovery(&dropped),
            GapRecoveryAction::BackFillCatalogAtDetection {
                value: SEG_1F.into(),
            }
        );
        // The bucket receives WAL again: diff, even though by now Postgres
        // has archived past the failed segment.
        let inp = GapRecoveryInputs {
            catalog_at_detection: SEG_1F.into(),
            last_archived_epoch: 10_700,
            handoff_wal: SEG_22.into(),
            catalog_max: SEG_22.into(),
            failed_wal_catalog_max: SEG_22.into(),
            now: 10_720,
            ..dropped
        };
        assert_eq!(
            decide_gap_recovery(&inp),
            GapRecoveryAction::TakeRecoveryDiff
        );
    }

    #[test]
    fn clock_left_by_a_failure_that_a_restart_erased_is_reset() {
        // pg_stat_archiver was zeroed by a Postgres restart: failed_count is
        // back under the anchor while the clock is still set.
        let inp = GapRecoveryInputs {
            failed_count: 0,
            last_full_failed: 0,
            detected_at: 10_000,
            last_force_recovery_at: 10_600,
            force_attempts: 1,
            now: 10_660,
            ..base_inputs()
        };
        assert_eq!(
            decide_gap_recovery(&inp),
            GapRecoveryAction::ResetArchiveFailureClock
        );
    }

    /// Feeds each poll's decision through the state-file writer and returns
    /// what the next poll would read back, the way `gap_recovery_step` does.
    fn poll(
        state_path: &str,
        data_dir: &std::path::Path,
        observed: GapRecoveryInputs,
    ) -> GapRecoveryAction {
        let field = |name: &str| {
            read_state_field(state_path, name)
                .and_then(|s| s.parse::<i64>().ok())
                .unwrap_or(0)
        };
        let inp = GapRecoveryInputs {
            marker_present: data_dir.join(GAP_MARKER_FILENAME).exists(),
            detected_at: field("last_lag_detected_at"),
            last_force_recovery_at: field("last_force_recovery_at"),
            force_attempts: field("force_attempts") as u64,
            last_full_failed: field("last_full_failed_count"),
            ..observed
        };
        let action = decide_gap_recovery(&inp);
        apply_archive_failure_action(state_path, &action, &inp);
        action
    }

    #[test]
    fn single_archive_push_timeout_ends_without_marker_or_backup() {
        let (dir, state_path) = temp_state_path();
        fs::write(&state_path, "last_full_at=5000\nlast_full_failed_count=4\n").unwrap();

        // Poll 1: one failure past the anchor of 4, retry not landed yet.
        let first = poll(
            &state_path,
            dir.path(),
            GapRecoveryInputs {
                failed_count: 5,
                ..failing_inputs()
            },
        );
        assert_eq!(first, GapRecoveryAction::FollowArchiveFailure);
        assert_eq!(
            read_state_field(&state_path, "last_lag_detected_at").as_deref(),
            Some("10000")
        );
        assert_eq!(
            read_state_field(&state_path, "last_full_failed_count").as_deref(),
            Some("4")
        );

        // Poll 2, a minute later: Postgres archived the segment on retry and
        // the catalog has it.
        let second = poll(
            &state_path,
            dir.path(),
            GapRecoveryInputs {
                now: 10_060,
                failed_count: 5,
                last_archived_epoch: 9_955,
                handoff_wal: SEG_20.into(),
                catalog_max: SEG_20.into(),
                failed_wal_catalog_max: SEG_20.into(),
                ..failing_inputs()
            },
        );
        assert_eq!(second, GapRecoveryAction::ArchiveFailureOver);
        assert_eq!(
            read_state_field(&state_path, "last_full_failed_count").as_deref(),
            Some("5")
        );
        assert_eq!(
            read_state_field(&state_path, "last_lag_detected_at").as_deref(),
            Some("0")
        );
        assert_eq!(
            read_state_field(&state_path, "force_attempts").as_deref(),
            Some("0")
        );

        // Poll 3: nothing left to follow.
        let third = poll(
            &state_path,
            dir.path(),
            GapRecoveryInputs {
                now: 10_120,
                failed_count: 5,
                last_archived_epoch: 10_100,
                handoff_wal: SEG_21.into(),
                catalog_max: SEG_21.into(),
                failed_wal_catalog_max: SEG_21.into(),
                ..failing_inputs()
            },
        );
        assert_eq!(third, GapRecoveryAction::NoOp);

        assert!(!dir.path().join(GAP_MARKER_FILENAME).exists());
        assert_eq!(
            read_state_field(&state_path, "last_full_at").as_deref(),
            Some("5000")
        );
        assert_eq!(read_state_field(&state_path, "last_diff_at"), None);
    }

    #[test]
    fn persistent_failure_records_each_kick_then_hands_over_to_gap_recovery_on_a_drop() {
        let (dir, state_path) = temp_state_path();
        fs::write(&state_path, "last_full_at=5000\n").unwrap();
        let at = |now: i64| GapRecoveryInputs {
            now,
            ..failing_inputs()
        };

        assert_eq!(
            poll(&state_path, dir.path(), at(10_000)),
            GapRecoveryAction::FollowArchiveFailure
        );
        assert_eq!(
            poll(&state_path, dir.path(), at(10_300)),
            GapRecoveryAction::Wait
        );
        assert_eq!(
            poll(&state_path, dir.path(), at(10_600)),
            GapRecoveryAction::KickForArchiveFailure { attempt: 1 }
        );
        assert_eq!(
            poll(&state_path, dir.path(), at(10_660)),
            GapRecoveryAction::Wait
        );
        assert_eq!(
            poll(&state_path, dir.path(), at(11_200)),
            GapRecoveryAction::KickForArchiveFailure { attempt: 2 }
        );
        assert_eq!(
            read_state_field(&state_path, "last_lag_detected_at").as_deref(),
            Some("10000")
        );
        assert_eq!(
            read_state_field(&state_path, "last_force_recovery_at").as_deref(),
            Some("11200")
        );
        assert_eq!(
            read_state_field(&state_path, "force_attempts").as_deref(),
            Some("2")
        );
        assert!(!dir.path().join(GAP_MARKER_FILENAME).exists());

        // The wrapper drops a segment: gap recovery owns the next poll, with
        // the clock and kick count the failure left.
        fs::write(dir.path().join(GAP_MARKER_FILENAME), "").unwrap();
        assert_eq!(
            poll(&state_path, dir.path(), at(11_260)),
            GapRecoveryAction::BackFillCatalogAtDetection {
                value: SEG_1F.into(),
            }
        );
        assert_eq!(
            read_state_field(&state_path, "force_attempts").as_deref(),
            Some("2")
        );
    }

    #[test]
    fn apply_archive_failure_action_leaves_gap_recovery_actions_alone() {
        let (_dir, state_path) = temp_state_path();
        fs::write(&state_path, "last_full_failed_count=4\n").unwrap();
        for action in [
            GapRecoveryAction::NoOp,
            GapRecoveryAction::Wait,
            GapRecoveryAction::TakeRecoveryDiff,
            GapRecoveryAction::BackFillDetectedAt,
            GapRecoveryAction::KickAsyncDaemon { attempt: 1 },
            GapRecoveryAction::Detect {
                catalog_at_detection: SEG_1F.into(),
            },
        ] {
            assert!(!apply_archive_failure_action(
                &state_path,
                &action,
                &failing_inputs()
            ));
        }
        assert_eq!(
            fs::read_to_string(&state_path).unwrap(),
            "last_full_failed_count=4\n"
        );
    }

    #[test]
    fn not_in_recovery_failed_count_equal_anchor_is_noop() {
        // Boundary: failed_count *equal* to the anchor isn't growth.
        // (Tests the `>` vs `>=` mistake that's easy to make.)
        let inp = GapRecoveryInputs {
            lag: 0,
            failed_count: 13,
            last_full_failed: 13,
            ..base_inputs()
        };
        assert_eq!(decide_gap_recovery(&inp), GapRecoveryAction::NoOp);
    }

    #[test]
    fn marker_present_missing_detected_at_back_fills_first() {
        // Wrapper touched the marker, watcher's first iteration sees it
        // and hasn't recorded its own detection time yet. Stamp
        // detected_at = now. Other fields irrelevant on this branch —
        // back-fill takes priority over everything else.
        let inp = GapRecoveryInputs {
            marker_present: true,
            detected_at: 0,
            catalog_at_detection: String::new(),
            catalog_max: "000000010000000000000050".into(),
            lag: 100,
            ..base_inputs()
        };
        assert_eq!(
            decide_gap_recovery(&inp),
            GapRecoveryAction::BackFillDetectedAt
        );
    }

    #[test]
    fn marker_present_empty_catalog_max_and_no_baseline_waits() {
        // Fresh stanza: marker is set, detected_at recorded, but the
        // catalog still has no archive entries for this timeline, so
        // there's nothing to anchor against. Just wait — the catalog
        // will populate once archiving starts, and the next iteration
        // will back-fill catalog_at_detection.
        let inp = GapRecoveryInputs {
            marker_present: true,
            detected_at: 9_000,
            catalog_at_detection: String::new(),
            catalog_max: String::new(),
            ..base_inputs()
        };
        assert_eq!(decide_gap_recovery(&inp), GapRecoveryAction::Wait);
    }

    #[test]
    fn marker_present_empty_baseline_with_non_empty_catalog_back_fills() {
        // Audit #3 fix codified: we only back-fill catalog_at_detection
        // once catalog_max is non-empty, so the baseline captures a real
        // segment to compare against on the next iteration.
        let inp = GapRecoveryInputs {
            marker_present: true,
            detected_at: 9_000,
            catalog_at_detection: String::new(),
            catalog_max: "000000010000000000000050".into(),
            ..base_inputs()
        };
        assert_eq!(
            decide_gap_recovery(&inp),
            GapRecoveryAction::BackFillCatalogAtDetection {
                value: "000000010000000000000050".into(),
            }
        );
    }

    #[test]
    fn marker_present_catalog_advanced_triggers_diff() {
        // The whole point of the state machine: catalog moved past the
        // detection baseline → async is pushing again → diff to anchor
        // the restore point.
        let inp = GapRecoveryInputs {
            marker_present: true,
            detected_at: 9_000,
            catalog_at_detection: "000000010000000000000050".into(),
            catalog_max: "000000010000000000000051".into(),
            ..base_inputs()
        };
        assert_eq!(
            decide_gap_recovery(&inp),
            GapRecoveryAction::TakeRecoveryDiff
        );
    }

    #[test]
    fn marker_present_catalog_equal_to_baseline_within_backoff_waits() {
        // No advance, backoff not yet elapsed. Don't kick.
        let inp = GapRecoveryInputs {
            now: 10_000,
            marker_present: true,
            detected_at: 9_700, // 300s ago (< 600s backoff)
            catalog_at_detection: "000000010000000000000050".into(),
            catalog_max: "000000010000000000000050".into(),
            ..base_inputs()
        };
        assert_eq!(decide_gap_recovery(&inp), GapRecoveryAction::Wait);
    }

    #[test]
    fn marker_present_catalog_equal_to_baseline_at_backoff_kicks_first_attempt() {
        // Backoff elapsed since the only prior action (detection) →
        // first pkill cycle.
        let inp = GapRecoveryInputs {
            now: 10_000,
            marker_present: true,
            detected_at: 9_400, // 600s ago (== backoff)
            last_force_recovery_at: 0,
            force_attempts: 0,
            catalog_at_detection: "000000010000000000000050".into(),
            catalog_max: "000000010000000000000050".into(),
            ..base_inputs()
        };
        assert_eq!(
            decide_gap_recovery(&inp),
            GapRecoveryAction::KickAsyncDaemon { attempt: 1 }
        );
    }

    #[test]
    fn marker_present_within_backoff_after_kick_waits() {
        // We've kicked once; backoff resets from `last_force_recovery_at`.
        let inp = GapRecoveryInputs {
            now: 10_000,
            marker_present: true,
            detected_at: 8_000,
            last_force_recovery_at: 9_700, // 300s ago (< 600s)
            force_attempts: 1,
            catalog_at_detection: "000000010000000000000050".into(),
            catalog_max: "000000010000000000000050".into(),
            ..base_inputs()
        };
        assert_eq!(decide_gap_recovery(&inp), GapRecoveryAction::Wait);
    }

    #[test]
    fn marker_present_at_backoff_after_kick_kicks_again_with_incremented_attempt() {
        // Extended outage: second pkill cycle, attempts bumped to 2.
        let inp = GapRecoveryInputs {
            now: 10_000,
            marker_present: true,
            detected_at: 8_000,
            last_force_recovery_at: 9_400, // 600s ago (== backoff)
            force_attempts: 1,
            catalog_at_detection: "000000010000000000000050".into(),
            catalog_max: "000000010000000000000050".into(),
            ..base_inputs()
        };
        assert_eq!(
            decide_gap_recovery(&inp),
            GapRecoveryAction::KickAsyncDaemon { attempt: 2 }
        );
    }

    #[test]
    fn marker_present_catalog_lower_than_baseline_does_not_diff() {
        // Edge case: pgbackrest info returned a catalog max that
        // parses to a lower segment number than catalog_at_detection
        // (could happen on a stanza rebuild or timeline rollback).
        // Don't treat that as "advance" — the diff would anchor against
        // a regressed baseline. Wait until the catalog catches up.
        let inp = GapRecoveryInputs {
            now: 10_000,
            marker_present: true,
            detected_at: 9_900,
            catalog_at_detection: "000000010000000000000051".into(),
            catalog_max: "000000010000000000000050".into(),
            ..base_inputs()
        };
        assert_eq!(decide_gap_recovery(&inp), GapRecoveryAction::Wait);
    }

    #[test]
    fn marker_present_advance_takes_priority_over_backoff_kick() {
        // If the catalog HAS advanced, even with backoff elapsed and
        // attempts pending, we diff (not kick). Advance is the
        // higher-signal event.
        let inp = GapRecoveryInputs {
            now: 10_000,
            marker_present: true,
            detected_at: 8_000, // 2000s ago, way past backoff
            last_force_recovery_at: 0,
            force_attempts: 0,
            catalog_at_detection: "000000010000000000000050".into(),
            catalog_max: "000000010000000000000051".into(),
            ..base_inputs()
        };
        assert_eq!(
            decide_gap_recovery(&inp),
            GapRecoveryAction::TakeRecoveryDiff
        );
    }

    #[test]
    fn probe_async_duplicate_error_filters_to_exit45_wal_segments() {
        let tmp = tempfile::tempdir().unwrap();
        let out_dir = tmp.path().join("pgbackrest-spool/archive/main/out");
        fs::create_dir_all(&out_dir).unwrap();

        // Backup-history files archive through the same path but must not
        // short-circuit the scan with a non-segment basename.
        fs::write(
            out_dir.join("000000010000000000000002.00000028.backup.error"),
            "45\nArchiveDuplicateError\n",
        )
        .unwrap();
        // Wrong exit code: not WAL_REGRESSION.
        fs::write(out_dir.join("000000010000000000000003.error"), "82\n").unwrap();
        // Valid exit-45 WAL segment at or before catalog max.
        fs::write(
            out_dir.join("000000010000000000000004.error"),
            "45\nArchiveDuplicateError\n",
        )
        .unwrap();

        assert_eq!(
            probe_async_duplicate_error(
                tmp.path().to_str().unwrap(),
                "000000010000000000000004",
                256,
            ),
            Some("000000010000000000000004".to_string())
        );
        assert!(wal_has_async_archive_duplicate_error(
            tmp.path().to_str().unwrap(),
            "000000010000000000000004",
            256,
        ));
        assert!(!wal_has_async_archive_duplicate_error(
            tmp.path().to_str().unwrap(),
            "000000010000000000000003",
            256,
        ));
    }

    // ── half-created stanza ─────────────────────────────────────────────

    use super::{
        clear_half_stanza_sighting, decide_half_stanza, half_created_stanza_kind,
        observe_half_stanza, stanza_create_error_excerpt, HalfStanzaDecision, HalfStanzaKind,
        HALF_STANZA_FIRST_SEEN_FIELD,
    };

    /// Console output of a real pgBackRest 2.59.1 stanza-create against a repo
    /// holding archive.info but no backup.info: the "command begin" line runs
    /// far past 300 chars before the ERROR.
    const HALF_STANZA_OUTPUT: &str = "P00   INFO: stanza-create command begin 2.59.1: --exec-id=123-abcdef01 --log-level-console=info --log-level-file=off --pg1-path=/var/lib/postgresql/data/pgdata --pg1-socket-path=/var/run/postgresql --repo1-path=/pgbackrest/cluster-7400000000000000001 --repo1-s3-bucket=bucket --repo1-s3-endpoint=storage.example --repo1-s3-key=<redacted> --repo1-s3-key-secret=<redacted> --repo1-s3-region=auto --repo1-s3-uri-style=path --repo1-type=s3 --stanza=main\n\
P00   INFO: stanza-create for stanza 'main' on repo1\n\
P00  ERROR: [055]: archive.info exists but backup.info is missing on repo1\n\
            HINT: this may be a symptom of repository corruption!\n\
P00   INFO: stanza-create command end: aborted with exception [055]\n";

    #[test]
    fn half_created_stanza_kind_detects_both_directions_on_repo1() {
        assert_eq!(
            half_created_stanza_kind(HALF_STANZA_OUTPUT),
            Some(HalfStanzaKind::BackupInfoMissing)
        );
        assert_eq!(
            half_created_stanza_kind(
                "P00  ERROR: [055]: backup.info exists but archive.info is missing on repo1\n"
            ),
            Some(HalfStanzaKind::ArchiveInfoMissing)
        );
    }

    #[test]
    fn half_created_stanza_kind_ignores_repo2_and_other_errors() {
        // A fork's source bucket (repo2) is not ours to move.
        assert_eq!(
            half_created_stanza_kind(
                "P00  ERROR: [055]: archive.info exists but backup.info is missing on repo2\n"
            ),
            None
        );
        // A different rc=55 (FileMissingError) text is not the half-created stanza.
        assert_eq!(
            half_created_stanza_kind(
                "P00  ERROR: [055]: unable to load info file '/pgbackrest/backup/main/backup.info' or '/pgbackrest/backup/main/backup.info.copy'\n"
            ),
            None
        );
        assert_eq!(
            half_created_stanza_kind("P00  ERROR: [028]: backup and archive info files exist but do not match the database\n"),
            None
        );
        assert_eq!(half_created_stanza_kind(""), None);
    }

    #[test]
    fn stanza_create_error_excerpt_keeps_the_error_not_the_preamble() {
        let excerpt = stanza_create_error_excerpt(HALF_STANZA_OUTPUT);
        assert_eq!(
            excerpt,
            "P00  ERROR: [055]: archive.info exists but backup.info is missing on repo1 \
             HINT: this may be a symptom of repository corruption!"
        );
        assert!(!excerpt.contains("command begin"));
    }

    #[test]
    fn stanza_create_error_excerpt_falls_back_to_the_tail() {
        let long = format!("{} tail-marker", "x".repeat(1000));
        let excerpt = stanza_create_error_excerpt(&long);
        assert!(excerpt.ends_with("tail-marker"));
        assert_eq!(excerpt.chars().count(), 300);
        assert_eq!(stanza_create_error_excerpt("short\noutput"), "short output");
    }

    #[test]
    fn decide_half_stanza_first_sighting_is_recorded_not_acted_on() {
        assert_eq!(
            decide_half_stanza(None, 10_000, 60),
            HalfStanzaDecision::RecordFirstSighting
        );
        // Garbage / future epochs restart the clock rather than migrating.
        assert_eq!(
            decide_half_stanza(Some(0), 10_000, 60),
            HalfStanzaDecision::RecordFirstSighting
        );
        assert_eq!(
            decide_half_stanza(Some(20_000), 10_000, 60),
            HalfStanzaDecision::RecordFirstSighting
        );
    }

    #[test]
    fn decide_half_stanza_waits_inside_the_confirm_window() {
        // Initial-poll cadence (5 s) sightings inside one normal poll wait.
        assert_eq!(
            decide_half_stanza(Some(10_000), 10_005, 60),
            HalfStanzaDecision::Wait { age: 5 }
        );
        assert_eq!(
            decide_half_stanza(Some(10_000), 10_059, 60),
            HalfStanzaDecision::Wait { age: 59 }
        );
        // Same-second re-sighting (a stanza-create caught mid-write) waits.
        assert_eq!(
            decide_half_stanza(Some(10_000), 10_000, 60),
            HalfStanzaDecision::Wait { age: 0 }
        );
    }

    #[test]
    fn decide_half_stanza_migrates_once_the_window_has_passed() {
        assert_eq!(
            decide_half_stanza(Some(10_000), 10_060, 60),
            HalfStanzaDecision::Migrate { age: 60 }
        );
        assert_eq!(
            decide_half_stanza(Some(10_000), 90_000, 60),
            HalfStanzaDecision::Migrate { age: 80_000 }
        );
    }

    #[test]
    fn observe_half_stanza_persists_first_sighting_across_iterations() {
        let (_dir, path) = temp_state_path();
        assert_eq!(
            observe_half_stanza(&path, 10_000, 60),
            HalfStanzaDecision::RecordFirstSighting
        );
        assert_eq!(
            read_state_field(&path, HALF_STANZA_FIRST_SEEN_FIELD).as_deref(),
            Some("10000")
        );
        // A later iteration inside the window must not move the epoch.
        assert_eq!(
            observe_half_stanza(&path, 10_030, 60),
            HalfStanzaDecision::Wait { age: 30 }
        );
        assert_eq!(
            read_state_field(&path, HALF_STANZA_FIRST_SEEN_FIELD).as_deref(),
            Some("10000")
        );
        assert_eq!(
            observe_half_stanza(&path, 10_061, 60),
            HalfStanzaDecision::Migrate { age: 61 }
        );
    }

    #[test]
    fn clear_half_stanza_sighting_restarts_the_clock() {
        let (_dir, path) = temp_state_path();
        assert!(!clear_half_stanza_sighting(&path));
        observe_half_stanza(&path, 10_000, 60);
        // A successful stanza-create between sightings clears it...
        assert!(clear_half_stanza_sighting(&path));
        assert_eq!(read_state_field(&path, HALF_STANZA_FIRST_SEEN_FIELD), None);
        // ...so a sighting long after the first one starts over, not migrates.
        assert_eq!(
            observe_half_stanza(&path, 99_000, 60),
            HalfStanzaDecision::RecordFirstSighting
        );
    }

    #[test]
    fn observe_half_stanza_leaves_other_state_fields_alone() {
        let (_dir, path) = temp_state_path();
        write_state_field(&path, "last_full_failure_at", "9000").unwrap();
        write_state_field(
            &path,
            "archive_migration_orig_path",
            "/pgbackrest/cluster-1",
        )
        .unwrap();
        observe_half_stanza(&path, 10_000, 60);
        clear_half_stanza_sighting(&path);
        assert_eq!(
            read_state_field(&path, "last_full_failure_at").as_deref(),
            Some("9000")
        );
        assert_eq!(
            read_state_field(&path, "archive_migration_orig_path").as_deref(),
            Some("/pgbackrest/cluster-1")
        );
    }
}

#[cfg(test)]
mod stanza_create_tests {
    use super::{
        classify_stanza_status, observe_half_stanza, parse_stanza_status_code, read_state_field,
        stanza_create_due, stanza_create_gate, write_state_field, HalfStanzaDecision,
        StanzaCreateGate, StanzaProbe, HALF_STANZA_FIRST_SEEN_FIELD, LAST_STANZA_CREATE_FIELD,
    };
    use std::cell::Cell;

    const HOUR: u64 = 3600;
    const POLL: i64 = 60;
    const T0: i64 = 1_700_000_000;

    fn temp_state_path() -> (tempfile::TempDir, String) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state").to_string_lossy().into_owned();
        (dir, path)
    }

    fn info_with_status(code: &str) -> String {
        format!(
            r#"[{{"archive":[],"backup":[],"name":"main","status":{{"code":{code},"lock":{{"backup":{{"held":false}}}},"message":"m"}}}}]"#
        )
    }

    /// One watcher poll against a `pgbackrest info` that answers `probe`.
    /// Returns the gate's outcome and whether `info` was consulted.
    async fn poll_at(
        state_path: &str,
        now: i64,
        interval: u64,
        probe: StanzaProbe,
    ) -> (StanzaCreateGate, bool) {
        let asked = Cell::new(false);
        let gate = stanza_create_gate(state_path, now, interval, || {
            asked.set(true);
            async move { probe }
        })
        .await;
        (gate, asked.get())
    }

    /// Polls every minute over `[from, until)` and counts stanza-create runs.
    async fn runs_between(
        state_path: &str,
        from: i64,
        until: i64,
        interval: u64,
        probe: StanzaProbe,
    ) -> usize {
        let mut runs = 0;
        let mut now = from;
        while now < until {
            if poll_at(state_path, now, interval, probe).await.0 == StanzaCreateGate::Run {
                runs += 1;
            }
            now += POLL;
        }
        runs
    }

    fn last_run(state_path: &str) -> Option<String> {
        read_state_field(state_path, LAST_STANZA_CREATE_FIELD)
    }

    #[test]
    fn status_code_is_read_from_stanza_main() {
        assert_eq!(parse_stanza_status_code(&info_with_status("0")), Some(0));
        assert_eq!(parse_stanza_status_code(&info_with_status("99")), Some(99));
        // A real `info` answer for a stanza that does not exist on the repo.
        let missing = r#"[{"archive":[],"backup":[],"cipher":"none","db":[],"name":"main","repo":[{"cipher":"none","key":1,"status":{"code":1,"message":"missing stanza path"}}],"status":{"code":1,"lock":{"backup":{"held":false}},"message":"missing stanza path"}}]"#;
        assert_eq!(parse_stanza_status_code(missing), Some(1));
        // Another stanza's status is not this stanza's.
        let other = r#"[{"name":"other","status":{"code":0}},{"name":"main","status":{"code":3}}]"#;
        assert_eq!(parse_stanza_status_code(other), Some(3));
    }

    #[test]
    fn status_code_is_absent_when_info_does_not_carry_one() {
        for output in [
            "",
            "not json",
            "[]",
            "{}",
            r#"[{"name":"other","status":{"code":0}}]"#,
            r#"[{"name":"main"}]"#,
            r#"[{"name":"main","status":{"message":"ok"}}]"#,
            r#"[{"name":"main","status":{"code":"0"}}]"#,
            r#"[{"name":"main","status":{"code":-1}}]"#,
            r#"[{"name":"main","status":{"code":null}}]"#,
        ] {
            assert_eq!(parse_stanza_status_code(output), None, "{output}");
        }
    }

    #[test]
    fn stanza_is_whole_on_status_0_and_2_only() {
        for (code, want) in [
            ("0", StanzaProbe::Whole),
            ("2", StanzaProbe::Whole),
            ("1", StanzaProbe::NotWhole),
            ("3", StanzaProbe::NotWhole),
            ("99", StanzaProbe::NotWhole),
            ("4", StanzaProbe::NotWhole),
        ] {
            assert_eq!(
                classify_stanza_status(Some(&info_with_status(code))),
                want,
                "status {code}"
            );
        }
        // Killed by its timeout or a non-zero exit: no output at all.
        assert_eq!(classify_stanza_status(None), StanzaProbe::NoAnswer);
        assert_eq!(classify_stanza_status(Some("")), StanzaProbe::NoAnswer);
        assert_eq!(
            classify_stanza_status(Some("P00  ERROR: [056]: unable to find primary")),
            StanzaProbe::NoAnswer
        );
        assert_eq!(classify_stanza_status(Some("[]")), StanzaProbe::NoAnswer);
    }

    #[test]
    fn due_when_never_run_unreadable_or_past_the_interval() {
        assert!(stanza_create_due(None, T0, HOUR));
        assert!(stanza_create_due(Some(0), T0, HOUR));
        assert!(stanza_create_due(Some(-5), T0, HOUR));
        // A stamp from the future (clock stepped back, corrupt state).
        assert!(stanza_create_due(Some(T0 + 1), T0, HOUR));
        assert!(!stanza_create_due(Some(T0), T0, HOUR));
        assert!(!stanza_create_due(Some(T0 - 3599), T0, HOUR));
        assert!(stanza_create_due(Some(T0 - 3600), T0, HOUR));
        // Interval 0: every iteration.
        assert!(stanza_create_due(Some(T0), T0, 0));
    }

    #[tokio::test]
    async fn first_iteration_runs_without_asking_info() {
        let (_dir, state_path) = temp_state_path();
        let (gate, asked) = poll_at(&state_path, T0, HOUR, StanzaProbe::NoAnswer).await;
        assert_eq!(gate, StanzaCreateGate::Run);
        assert!(!asked, "info must not be consulted when a run is due");
        assert_eq!(last_run(&state_path), Some(T0.to_string()));
    }

    #[tokio::test]
    async fn whole_stanza_runs_once_per_hour_not_every_poll() {
        let (_dir, state_path) = temp_state_path();
        // 120 polls over two hours: the first one, and one an hour later.
        let runs = runs_between(
            &state_path,
            T0,
            T0 + 2 * HOUR as i64,
            HOUR,
            StanzaProbe::Whole,
        )
        .await;
        assert_eq!(runs, 2);
        assert_eq!(last_run(&state_path), Some((T0 + 3600).to_string()));
        // Between runs the answer is "whole", after asking info.
        let (gate, asked) = poll_at(&state_path, T0 + 3660, HOUR, StanzaProbe::Whole).await;
        assert_eq!(
            gate,
            StanzaCreateGate::Whole {
                sighting_ended: false
            }
        );
        assert!(asked);
    }

    #[tokio::test]
    async fn stanza_that_is_not_whole_runs_on_every_poll_until_repaired() {
        let (_dir, state_path) = temp_state_path();
        let runs = runs_between(&state_path, T0, T0 + 600, HOUR, StanzaProbe::NotWhole).await;
        assert_eq!(runs, 10);
        assert_eq!(last_run(&state_path), Some((T0 + 540).to_string()));
        // Repaired: back to the hourly run, counted from the last run.
        let runs = runs_between(&state_path, T0 + 600, T0 + 4200, HOUR, StanzaProbe::Whole).await;
        assert_eq!(runs, 1);
        assert_eq!(last_run(&state_path), Some((T0 + 4140).to_string()));
    }

    #[tokio::test]
    async fn no_answer_from_info_holds_stanza_create_back() {
        let (_dir, state_path) = temp_state_path();
        write_state_field(&state_path, LAST_STANZA_CREATE_FIELD, &T0.to_string()).unwrap();
        let (gate, asked) = poll_at(&state_path, T0 + 600, HOUR, StanzaProbe::NoAnswer).await;
        assert_eq!(gate, StanzaCreateGate::NoAnswer { last_run_age: 600 });
        assert!(asked);
        assert_eq!(last_run(&state_path), Some(T0.to_string()));
    }

    #[tokio::test]
    async fn two_hours_without_an_answer_still_run_once_per_hour() {
        let (_dir, state_path) = temp_state_path();
        write_state_field(&state_path, LAST_STANZA_CREATE_FIELD, &T0.to_string()).unwrap();
        // Polls at T0+60 .. T0+7200: runs at T0+3600 and T0+7200, and the
        // poll right after each run does not repeat it.
        let runs = runs_between(
            &state_path,
            T0 + POLL,
            T0 + 2 * HOUR as i64 + POLL,
            HOUR,
            StanzaProbe::NoAnswer,
        )
        .await;
        assert_eq!(runs, 2);
        assert_eq!(last_run(&state_path), Some((T0 + 7200).to_string()));
    }

    #[tokio::test]
    async fn answer_after_a_blackout_with_the_stanza_not_whole_runs_at_once() {
        let (_dir, state_path) = temp_state_path();
        write_state_field(&state_path, LAST_STANZA_CREATE_FIELD, &T0.to_string()).unwrap();
        assert_eq!(
            runs_between(
                &state_path,
                T0 + POLL,
                T0 + 600,
                HOUR,
                StanzaProbe::NoAnswer
            )
            .await,
            0
        );
        let (gate, _) = poll_at(&state_path, T0 + 600, HOUR, StanzaProbe::NotWhole).await;
        assert_eq!(gate, StanzaCreateGate::Run);
        assert_eq!(last_run(&state_path), Some((T0 + 600).to_string()));
    }

    #[tokio::test]
    async fn interval_zero_runs_on_every_poll_without_asking_info() {
        let (_dir, state_path) = temp_state_path();
        for i in 0..5 {
            let (gate, asked) = poll_at(&state_path, T0 + i * POLL, 0, StanzaProbe::Whole).await;
            assert_eq!(gate, StanzaCreateGate::Run);
            assert!(!asked);
        }
    }

    #[tokio::test]
    async fn unreadable_or_future_stamp_counts_as_due() {
        for stamp in ["garbage", "0", "", &(T0 + 86_400).to_string()] {
            let (_dir, state_path) = temp_state_path();
            write_state_field(&state_path, LAST_STANZA_CREATE_FIELD, stamp).unwrap();
            let (gate, asked) = poll_at(&state_path, T0, HOUR, StanzaProbe::Whole).await;
            assert_eq!(gate, StanzaCreateGate::Run, "stamp {stamp:?}");
            assert!(!asked, "stamp {stamp:?}");
            assert_eq!(last_run(&state_path), Some(T0.to_string()));
        }
    }

    #[tokio::test]
    async fn half_created_stanza_reaches_its_confirmation_gate_on_every_poll() {
        // `info` reports a half-created stanza as not whole, so stanza-create
        // keeps running — and failing with the error the confirmation gate
        // reads — on consecutive polls, not once an hour.
        let (_dir, state_path) = temp_state_path();
        write_state_field(&state_path, LAST_STANZA_CREATE_FIELD, &T0.to_string()).unwrap();
        let (gate, _) = poll_at(&state_path, T0 + 60, HOUR, StanzaProbe::NotWhole).await;
        assert_eq!(gate, StanzaCreateGate::Run);
        assert_eq!(
            observe_half_stanza(&state_path, T0 + 60, 60),
            HalfStanzaDecision::RecordFirstSighting
        );
        let (gate, _) = poll_at(&state_path, T0 + 120, HOUR, StanzaProbe::NotWhole).await;
        assert_eq!(gate, StanzaCreateGate::Run);
        assert_eq!(
            observe_half_stanza(&state_path, T0 + 120, 60),
            HalfStanzaDecision::Migrate { age: 60 }
        );
    }

    #[tokio::test]
    async fn whole_stanza_reported_by_info_ends_a_half_created_sighting() {
        let (_dir, state_path) = temp_state_path();
        write_state_field(&state_path, LAST_STANZA_CREATE_FIELD, &T0.to_string()).unwrap();
        assert_eq!(
            observe_half_stanza(&state_path, T0, 60),
            HalfStanzaDecision::RecordFirstSighting
        );
        let (gate, _) = poll_at(&state_path, T0 + 60, HOUR, StanzaProbe::Whole).await;
        assert_eq!(
            gate,
            StanzaCreateGate::Whole {
                sighting_ended: true
            }
        );
        assert_eq!(
            read_state_field(&state_path, HALF_STANZA_FIRST_SEEN_FIELD),
            None
        );
        // A later sighting starts its confirmation window from scratch.
        assert_eq!(
            observe_half_stanza(&state_path, T0 + 600, 60),
            HalfStanzaDecision::RecordFirstSighting
        );
    }

    #[tokio::test]
    async fn half_created_sighting_is_kept_while_info_gives_no_answer() {
        let (_dir, state_path) = temp_state_path();
        write_state_field(&state_path, LAST_STANZA_CREATE_FIELD, &T0.to_string()).unwrap();
        assert_eq!(
            observe_half_stanza(&state_path, T0, 60),
            HalfStanzaDecision::RecordFirstSighting
        );
        let (gate, _) = poll_at(&state_path, T0 + 60, HOUR, StanzaProbe::NoAnswer).await;
        assert_eq!(gate, StanzaCreateGate::NoAnswer { last_run_age: 60 });
        assert_eq!(
            read_state_field(&state_path, HALF_STANZA_FIRST_SEEN_FIELD),
            Some(T0.to_string())
        );
    }
}

#[cfg(test)]
mod start_fast_tests {
    use super::{backup_start_wait_limit_seconds, needs_start_fast, parse_db_timeout_seconds};

    #[test]
    fn db_timeout_parses_seconds_and_suffixes() {
        assert_eq!(parse_db_timeout_seconds(Some("1800")), Some(1800));
        assert_eq!(parse_db_timeout_seconds(Some("900s")), Some(900));
        assert_eq!(parse_db_timeout_seconds(Some("45m")), Some(2700));
        assert_eq!(parse_db_timeout_seconds(Some("2h")), Some(7200));
        assert_eq!(parse_db_timeout_seconds(None), None);
        assert_eq!(parse_db_timeout_seconds(Some("")), None);
        assert_eq!(parse_db_timeout_seconds(Some("m")), None);
        assert_eq!(parse_db_timeout_seconds(Some("1800.5")), None);
    }

    #[test]
    fn limit_is_the_lower_of_db_timeout_and_stall_floor() {
        assert_eq!(backup_start_wait_limit_seconds(None, 1800), 1800);
        assert_eq!(backup_start_wait_limit_seconds(None, 600), 600);
        assert_eq!(backup_start_wait_limit_seconds(None, 0), 1800);
        assert_eq!(backup_start_wait_limit_seconds(Some("1h"), 0), 3600);
        assert_eq!(backup_start_wait_limit_seconds(Some("1h"), 1800), 1800);
        assert_eq!(backup_start_wait_limit_seconds(Some("junk"), 0), 1800);
    }

    #[test]
    fn start_fast_once_the_spread_wait_reaches_the_limit() {
        // 2 x 0.9 x checkpoint_timeout: 5min -> 540, 16min -> 1728, 17min -> 1836.
        assert!(!needs_start_fast(540, 1800));
        assert!(!needs_start_fast(1728, 1800));
        assert!(needs_start_fast(1836, 1800));
        assert!(needs_start_fast(2160, 1800));
        // A 600 s stall floor bounds a 400s checkpoint_timeout (720) but not 5min.
        assert!(!needs_start_fast(540, 600));
        assert!(needs_start_fast(720, 600));
    }
}

#[cfg(test)]
mod stall_tests {
    use super::{
        backup_stall_window, kill_process_tree, parse_backup_progress, BackupProgress, StallConfig,
        StallTracker,
    };
    use std::time::Duration;

    const GIB: u64 = 1 << 30;

    fn cfg() -> StallConfig {
        StallConfig {
            floor_seconds: 1800,
            min_bytes_per_second: 4 << 20,
            poll_seconds: 60,
            kill_grace_seconds: 60,
        }
    }

    /// `pgbackrest info --output=json` shape for a stanza with a running
    /// backup, as emitted by pgBackRest 2.59 (`status.lock.backup`).
    fn info_json(lock_backup: &str) -> String {
        format!(
            r#"[{{"name":"main","status":{{"code":0,"message":"ok","lock":{{"backup":{lock_backup},"restore":{{"held":false}}}}}},"backup":[]}}]"#
        )
    }

    fn copying(done: u64, size: u64) -> Option<BackupProgress> {
        Some(BackupProgress {
            held: true,
            size_complete: Some(done),
            size: Some(size),
        })
    }

    #[test]
    fn parse_progress_during_copy() {
        let j = info_json(
            r#"{"held":true,"size-cplt":1234,"size":5678,"repo":[{"key":1,"size":5678,"size-cplt":1234}]}"#,
        );
        assert_eq!(parse_backup_progress(&j), copying(1234, 5678));
    }

    #[test]
    fn parse_progress_before_copy_phase() {
        let j = info_json(r#"{"held":true}"#);
        assert_eq!(
            parse_backup_progress(&j),
            Some(BackupProgress {
                held: true,
                size_complete: None,
                size: None
            })
        );
    }

    #[test]
    fn parse_progress_no_backup_running() {
        let j = info_json(r#"{"held":false}"#);
        assert_eq!(
            parse_backup_progress(&j),
            Some(BackupProgress {
                held: false,
                size_complete: None,
                size: None
            })
        );
    }

    #[test]
    fn parse_progress_inconclusive() {
        assert_eq!(parse_backup_progress("not json"), None);
        assert_eq!(parse_backup_progress("[]"), None);
        assert_eq!(
            parse_backup_progress(r#"[{"name":"main","status":{"code":0}}]"#),
            None
        );
        assert_eq!(
            parse_backup_progress(&info_json(r#"{"held":true}"#).replace("\"main\"", "\"other\"")),
            None
        );
    }

    #[test]
    fn window_is_floor_until_size_known_then_scales() {
        let c = cfg();
        assert_eq!(backup_stall_window(0, &c), 1800);
        // Progress granularity is 0.11%, so ordinary backups keep the floor.
        assert_eq!(backup_stall_window(112 * GIB, &c), 1800);
        // A stalled 1 TiB backup must not wait eight hours.
        assert_eq!(backup_stall_window(1024 * GIB, &c), 1800);
        assert_eq!(backup_stall_window(100 * 1024 * GIB, &c), 28835);
        // Small backups keep the floor.
        assert_eq!(backup_stall_window(GIB, &c), 1800);
    }

    #[test]
    fn frozen_progress_is_a_stall_after_the_window() {
        let c = cfg();
        let frozen = copying(10 * GIB, 100 * GIB);
        let window = backup_stall_window(100 * GIB, &c) as i64;
        let mut t = StallTracker::new(0);
        t.observe(60, frozen);
        let mut now = 60;
        while now + 60 < 60 + window {
            now += 60;
            t.observe(now, frozen);
            assert!(!t.is_stalled(now, &c), "stalled too early at {now}");
        }
        now = 60 + window;
        t.observe(now, frozen);
        assert!(t.is_stalled(now, &c));
        assert_eq!(t.stalled_for(now), window as u64);
    }

    #[test]
    fn hang_before_copy_phase_is_a_stall_after_the_floor() {
        // The observed failure shape: the backup takes its lock and never
        // reaches the copy phase, so no size is ever reported.
        let c = cfg();
        let held = Some(BackupProgress {
            held: true,
            size_complete: None,
            size: None,
        });
        let mut t = StallTracker::new(0);
        t.observe(60, held);
        t.observe(1799, held);
        assert!(!t.is_stalled(1799, &c));
        t.observe(1860, held);
        assert!(t.is_stalled(1860, &c));
    }

    #[test]
    fn progressing_backup_is_never_a_stall() {
        // A 2 TiB full copying at a slow 5 MiB/s, observed every minute for
        // ~5 days: reported bytes move in ~0.11 % steps,
        // yet it is never cut.
        let c = cfg();
        let size = 2048 * GIB;
        let rate = 5u64 << 20;
        let step = size / 10_000 * 11;
        let mut t = StallTracker::new(0);
        let mut now = 0i64;
        while (now as u64) * rate < size {
            now += 60;
            let reported = ((now as u64) * rate).min(size) / step * step;
            t.observe(now, copying(reported, size));
            assert!(!t.is_stalled(now, &c), "cut a progressing backup at {now}s");
        }
    }

    #[test]
    fn failed_probes_reset_the_observation_window() {
        let c = cfg();
        let mut t = StallTracker::new(0);
        t.observe(60, copying(1, 10));
        for now in (120..=1860).step_by(60) {
            t.observe(now, None);
        }
        assert!(!t.is_stalled(1860, &c));
        t.observe(1920, copying(1, 10));
        assert!(!t.is_stalled(3719, &c));
        t.observe(3720, copying(1, 10));
        assert!(t.is_stalled(3720, &c));
    }

    #[tokio::test]
    async fn expired_info_probe_is_killed_and_reaped() {
        let tmp = tempfile::tempdir().unwrap();
        let pidfile = tmp.path().join("pid");
        let mut command = tokio::process::Command::new("sh");
        command
            .args(["-c", "echo $$ > \"$1\"; exec sleep 30", "probe"])
            .arg(&pidfile);
        assert!(
            super::bounded_info_output(&mut command, Duration::from_millis(300))
                .await
                .is_none()
        );
        let pid: u32 = std::fs::read_to_string(pidfile)
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        assert!(!alive(pid), "expired info process survived timeout");
    }

    #[test]
    fn floor_zero_disables_the_watchdog() {
        let c = StallConfig {
            floor_seconds: 0,
            ..cfg()
        };
        let mut t = StallTracker::new(0);
        t.observe(60, copying(1, 10));
        assert!(!t.is_stalled(10_000_000, &c));
    }

    fn alive(pid: u32) -> bool {
        nix::sys::signal::kill(nix::unistd::Pid::from_raw(pid as i32), None).is_ok()
    }

    #[tokio::test]
    async fn kill_process_tree_escalates_and_reaps_children() {
        // A child that ignores SIGTERM and has a child of its own — the worst
        // case of a wedged pgbackrest with local worker processes.
        let dir = tempfile::tempdir().unwrap();
        let gc_file = dir.path().join("grandchild.pid");
        let mut child = tokio::process::Command::new("sh")
            .arg("-c")
            .arg(format!(
                "trap '' TERM; sleep 300 & echo $! > {}; wait",
                gc_file.display()
            ))
            .spawn()
            .unwrap();
        let pid = child.id().unwrap();
        let mut grandchild = None;
        for _ in 0..100 {
            if let Ok(s) = std::fs::read_to_string(&gc_file) {
                if let Ok(p) = s.trim().parse::<u32>() {
                    grandchild = Some(p);
                    break;
                }
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        let grandchild = grandchild.expect("grandchild pid");
        assert!(alive(grandchild));

        kill_process_tree(&mut child, Duration::from_secs(1)).await;
        let status = child.wait().await.unwrap();
        assert!(!status.success());
        assert!(!alive(pid));
        // The reparented grandchild is reaped by init; give it a moment.
        for _ in 0..100 {
            if !alive(grandchild) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert!(!alive(grandchild), "grandchild survived the kill");
    }
}
