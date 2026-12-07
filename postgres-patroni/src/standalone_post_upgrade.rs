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

use crate::major_upgrade::{marker_flag, set_marker_flag};
use crate::standalone_collation::{connect, databases};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;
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

#[cfg(test)]
mod tests {
    use super::*;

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
