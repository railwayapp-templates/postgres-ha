//! What the standalone server finishes by itself after a major upgrade.
//!
//! The upgrade job swaps the data directory and leaves a completed marker
//! whose flags name the work the first boots of the new major still owe. The
//! standalone image's entrypoint does that work in the background once the
//! server answers; this is the same work, run in-process over the local
//! socket (the supervisor's `waitpid(-1)` loop would steal a child's status).
//!
//! `needsAnalyze`: pg_upgrade does not carry planner statistics across majors
//! before 18, so every plan starts blind. The statistics are rebuilt in the
//! three stages `vacuumdb --analyze-in-stages` uses, so usable estimates
//! exist within seconds and the full ones follow.
//!
//! `needsReindex`: pg_upgrade keeps index files as they are, so the new
//! major's collation library may differ from the one that built them. The
//! detect, rebuild, refresh core is the boot-time collation repair's, with
//! the two widenings an upgrade needs: a source before 15 leaves no version
//! baseline, so every versioned collation is suspect, and the predefined
//! collations were stamped current by the new cluster's initdb, so their
//! staleness is inferred per provider. While the flag is up the boot-time
//! repair stands down.

use crate::major_upgrade::{marker_flag, marker_path, set_marker_flag};
use crate::standalone_collation::{
    connect, databases, reindex_stale_collation_indexes, wait_for_staged_analyze, wait_ready, Login,
};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};
use tracing::info;

const PREFIX: &str = "post-upgrade";

/// The settings `vacuumdb --analyze-in-stages` applies before each pass:
/// minimal statistics first (one target, no cost delay), then ten targets,
/// then the server's own defaults.
pub const ANALYZE_STAGES: [&str; 3] = [
    "SET default_statistics_target=1; SET vacuum_cost_delay=0;",
    "SET default_statistics_target=10; RESET vacuum_cost_delay;",
    "RESET default_statistics_target;",
];

/// Set once this boot's statistics rebuild is no longer running, however it
/// ended. The collation reindex waits on it: the two deadlock when they run
/// together, and a rebuild that failed must not hold the reindex for hours.
static ANALYZE_ENDED: AtomicBool = AtomicBool::new(false);

pub fn analyze_ended() -> bool {
    ANALYZE_ENDED.load(Ordering::Relaxed)
}

struct EndedOnDrop;
impl Drop for EndedOnDrop {
    fn drop(&mut self) {
        ANALYZE_ENDED.store(true, Ordering::Relaxed);
    }
}

/// Every stage over every database, in `vacuumdb --all` order: a stage
/// finishes everywhere before the next one starts anywhere.
async fn analyze_in_stages() -> anyhow::Result<()> {
    let names = databases().await?;
    for stage in ANALYZE_STAGES {
        for db in &names {
            let client = connect(db).await?;
            client.batch_execute(stage).await?;
            client.batch_execute("ANALYZE").await?;
        }
    }
    Ok(())
}

/// The statistics rebuild, spawned beside the standalone server. One-shot
/// across restarts through the marker's `needsAnalyze`; a failure keeps the
/// flag, so the next boot tries again.
pub async fn analyze_after_upgrade(volume_root: String) {
    let _ended = EndedOnDrop;
    if !marker_flag(&volume_root, "needsAnalyze") {
        return;
    }
    let mut ready = false;
    for _ in 0..120 {
        if connect("postgres").await.is_ok() {
            ready = true;
            break;
        }
        tokio::time::sleep(Duration::from_secs(5)).await;
    }
    if !ready {
        return;
    }
    info!("{PREFIX}: rebuilding planner statistics in stages");
    match analyze_in_stages().await {
        Ok(()) => {
            if let Err(e) = set_marker_flag(&volume_root, "needsAnalyze", false) {
                info!("{PREFIX}: could not clear needsAnalyze ({e}); the rebuild runs again on next boot");
            }
            info!("{PREFIX}: statistics rebuild complete");
        }
        Err(e) => {
            info!("{PREFIX}: statistics rebuild failed; will retry on next boot");
            info!("{PREFIX}:   {e:#}");
        }
    }
}

/// What the marker and the environment say about the post-upgrade reindex.
#[derive(Debug, PartialEq, Eq)]
pub enum ReindexGate {
    /// No marker, or the flag is not set: nothing owed.
    NotOwed,
    /// A marker from before the upgrade job stashed `postgresql.auto.conf`.
    /// On those volumes the flag belongs to the dashboard-driven flow, and an
    /// earlier image has already refreshed the version stamps blind: a check
    /// now would read "unchanged" and clear the flag with nothing rebuilt.
    LegacyMarker,
    /// `POST_UPGRADE_REINDEX_DISABLED=1`: no rebuild, no stamp refresh, and
    /// the flag stays.
    Disabled,
    /// Run it. `baseline_unknown` when the source major was before 15.
    Run {
        from: Option<String>,
        baseline_unknown: bool,
    },
}

/// Decide from the marker's text. Pure, so every shape is tested.
pub fn reindex_gate(marker: Option<&str>, disabled: Option<&str>) -> ReindexGate {
    let Some(marker) = marker.and_then(|m| serde_json::from_str::<serde_json::Value>(m).ok())
    else {
        return ReindexGate::NotOwed;
    };
    if marker
        .get("needsReindex")
        .and_then(serde_json::Value::as_bool)
        != Some(true)
    {
        return ReindexGate::NotOwed;
    }
    if marker.get("stashedAutoConf").is_none() {
        return ReindexGate::LegacyMarker;
    }
    if disabled == Some("1") {
        return ReindexGate::Disabled;
    }
    // The job writes the major as a string; another producer writes a number.
    let from = marker.get("from").and_then(|v| match v {
        serde_json::Value::String(s) if !s.is_empty() => Some(s.clone()),
        serde_json::Value::Number(n) => Some(n.to_string()),
        _ => None,
    });
    let baseline_unknown = from
        .as_deref()
        .and_then(|f| f.parse::<u32>().ok())
        .is_some_and(|f| f < 15);
    ReindexGate::Run {
        from,
        baseline_unknown,
    }
}

/// The post-upgrade reindex, spawned beside the standalone server. One-shot
/// across restarts through the marker's `needsReindex`; any failure keeps the
/// flag, so the next boot tries again.
pub async fn reindex_after_upgrade(pgdata: String, volume_root: String) {
    let marker = std::fs::read_to_string(marker_path(&volume_root)).ok();
    let disabled = std::env::var("POST_UPGRADE_REINDEX_DISABLED").ok();
    let (from, baseline_unknown) = match reindex_gate(marker.as_deref(), disabled.as_deref()) {
        ReindexGate::NotOwed => return,
        ReindexGate::LegacyMarker => {
            info!("{PREFIX}: legacy upgrade marker (no stashedAutoConf field) — reindex self-heal skipped; needsReindex stays set for the dashboard-driven flow");
            return;
        }
        ReindexGate::Disabled => {
            info!("{PREFIX}: reindex skipped by operator request (POST_UPGRADE_REINDEX_DISABLED=1); needsReindex stays set and no version stamps are refreshed");
            return;
        }
        ReindexGate::Run {
            from,
            baseline_unknown,
        } => (from, baseline_unknown),
    };
    let login = Login::from_env();
    if !wait_ready(&login, Instant::now() + Duration::from_secs(600)).await {
        return;
    }
    wait_for_staged_analyze(PREFIX, &volume_root).await;
    let pg_major: u32 = std::fs::read_to_string(Path::new(&pgdata).join("PG_VERSION"))
        .ok()
        .and_then(|s| s.trim().parse().ok())
        .unwrap_or(0);
    // The upgrade job never lands below 15, and before 15 there is no
    // version tracking to drive this.
    if pg_major < 15 {
        return;
    }
    if baseline_unknown {
        info!(
            "{PREFIX}: upgraded from PG{} — no collation-version baseline survives pg_upgrade from a pre-15 source, so every collation-dependent index is treated as suspect",
            from.as_deref().unwrap_or("?")
        );
    }
    let rebuild =
        match reindex_stale_collation_indexes(&login, PREFIX, baseline_unknown, false, pg_major)
            .await
        {
            Ok(rebuild) => rebuild,
            Err(_) => {
                info!("{PREFIX}: reindex check could not list databases; will retry on next boot");
                return;
            }
        };
    if rebuild.failed_dbs > 0 {
        return;
    }
    if let Err(e) = set_marker_flag(&volume_root, "needsReindex", false) {
        info!("{PREFIX}: could not clear needsReindex ({e}); the check runs again on next boot");
    }
    if rebuild.reindexed > 0 {
        info!(
            "{PREFIX}: reindexed {} collation-dependent index(es)",
            rebuild.reindexed
        );
    } else if baseline_unknown {
        info!("{PREFIX}: no collation-dependent indexes to rebuild");
    } else {
        info!("{PREFIX}: collation library unchanged — no reindex needed");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const JOB_MARKER: &str = r#"{"phase":"completed","from":"16","to":"17","stashedAutoConf":false,"needsAnalyze":true,"needsReindex":true}"#;

    #[test]
    fn nothing_is_owed_without_a_marker_or_the_flag() {
        assert_eq!(reindex_gate(None, None), ReindexGate::NotOwed);
        assert_eq!(reindex_gate(Some("not json"), None), ReindexGate::NotOwed);
        assert_eq!(
            reindex_gate(
                Some(&JOB_MARKER.replace("\"needsReindex\":true", "\"needsReindex\":false")),
                None
            ),
            ReindexGate::NotOwed
        );
    }

    #[test]
    fn the_upgrade_jobs_marker_runs_the_reindex_with_a_baseline_from_15() {
        assert_eq!(
            reindex_gate(Some(JOB_MARKER), None),
            ReindexGate::Run {
                from: Some("16".into()),
                baseline_unknown: false
            }
        );
    }

    #[test]
    fn a_source_before_15_has_no_baseline_whether_written_as_text_or_number() {
        for from in ["\"14\"", "14"] {
            let marker = JOB_MARKER.replace("\"from\":\"16\"", &format!("\"from\":{from}"));
            assert_eq!(
                reindex_gate(Some(&marker), None),
                ReindexGate::Run {
                    from: Some("14".into()),
                    baseline_unknown: true
                }
            );
        }
    }

    #[test]
    fn a_marker_without_the_stash_field_keeps_its_flag_for_the_dashboard_flow() {
        let legacy = JOB_MARKER.replace("\"stashedAutoConf\":false,", "");
        assert_eq!(reindex_gate(Some(&legacy), None), ReindexGate::LegacyMarker);
        // The legacy check comes before the kill switch, as in the image.
        assert_eq!(
            reindex_gate(Some(&legacy), Some("1")),
            ReindexGate::LegacyMarker
        );
    }

    #[test]
    fn the_kill_switch_takes_exactly_one() {
        assert_eq!(
            reindex_gate(Some(JOB_MARKER), Some("1")),
            ReindexGate::Disabled
        );
        assert!(matches!(
            reindex_gate(Some(JOB_MARKER), Some("true")),
            ReindexGate::Run { .. }
        ));
        assert!(matches!(
            reindex_gate(Some(JOB_MARKER), Some("0")),
            ReindexGate::Run { .. }
        ));
    }

    #[test]
    fn the_latch_is_set_when_the_task_ends_whatever_the_outcome() {
        ANALYZE_ENDED.store(false, Ordering::Relaxed);
        {
            let _ended = EndedOnDrop;
            assert!(!analyze_ended());
        }
        assert!(analyze_ended());
    }
}
