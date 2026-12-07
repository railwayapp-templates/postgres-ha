//! Remove the pre-upgrade data directory once the upgraded database has run.
//!
//! The upgrade job keeps the old data directory beside the new one
//! (`<PGDATA>.old-<major>`) so an upgrade that turns out bad can be rolled
//! back. The standalone image's entrypoint removes it a day after the swap,
//! once the upgraded server answers; without that the volume holds two
//! copies of the database for good. This is the same work, run in-process
//! (the supervisor's `waitpid(-1)` loop would steal a child's status).
//!
//! Each directory is judged by its own modification time, set once by the
//! rename that created it: a chained upgrade leaves more than one, and one
//! upgrade's clock must not decide for another's.

use crate::major_upgrade::{marker_path, read_marker, set_marker_field};
use crate::standalone_collation::connect;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};
use tracing::info;

const PREFIX: &str = "post-upgrade";
const DEFAULT_RETENTION_SECS: u64 = 86_400;

/// `UPGRADE_OLD_DIR_RETENTION_SECONDS`, a day when unset or not a number.
pub fn retention(value: Option<&str>) -> Duration {
    Duration::from_secs(
        value
            .and_then(|v| v.trim().parse().ok())
            .unwrap_or(DEFAULT_RETENTION_SECS),
    )
}

/// The `<pgdata>.old-*` directories beside the data directory.
pub fn old_data_dirs(pgdata: &str) -> Vec<PathBuf> {
    let pgdata = Path::new(pgdata.trim_end_matches('/'));
    let (Some(parent), Some(name)) = (pgdata.parent(), pgdata.file_name()) else {
        return Vec::new();
    };
    let prefix = format!("{}.old-", name.to_string_lossy());
    let Ok(entries) = std::fs::read_dir(parent) else {
        return Vec::new();
    };
    entries
        .flatten()
        .filter(|e| e.file_name().to_string_lossy().starts_with(&prefix))
        .map(|e| e.path())
        .filter(|p| p.is_dir())
        .collect()
}

/// The directory whose retention ends first, with that moment.
pub fn next_due(dirs: &[PathBuf], retention: Duration) -> Option<(SystemTime, PathBuf)> {
    dirs.iter()
        .filter_map(|dir| {
            let modified = std::fs::metadata(dir).and_then(|m| m.modified()).ok()?;
            Some((modified + retention, dir.clone()))
        })
        .min()
}

/// `YYYY-MM-DDTHH:MM:SSZ`, the form the upgrade job writes its own times in.
pub fn utc_timestamp(at: SystemTime) -> String {
    let secs = at
        .duration_since(SystemTime::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let (days, rem) = (secs / 86_400, secs % 86_400);
    // Days since 1970-01-01 to a civil date (proleptic Gregorian).
    let z = days as i64 + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}Z",
        rem / 3600,
        rem % 3600 / 60,
        rem % 60
    )
}

async fn server_answers() -> bool {
    for _ in 0..120 {
        if connect("postgres").await.is_ok() {
            return true;
        }
        tokio::time::sleep(Duration::from_secs(5)).await;
    }
    false
}

fn removal_already_recorded(volume_root: &str) -> bool {
    std::fs::read_to_string(marker_path(volume_root))
        .ok()
        .and_then(|s| serde_json::from_str::<serde_json::Value>(&s).ok())
        .and_then(|v| {
            v.get("oldDataDirRemovedAt")
                .map(|t| !t.is_null() && t != "")
        })
        .unwrap_or(false)
}

/// The reclaim, spawned beside the standalone server. Only after a completed
/// upgrade, and only while the upgraded server answers: an upgrade that
/// crash-loops keeps every rollback copy.
pub async fn reclaim_after_upgrade(pgdata: String, volume_root: String) {
    if !read_marker(&volume_root).is_some_and(|m| m.is_completed()) {
        return;
    }
    let retention = retention(
        std::env::var("UPGRADE_OLD_DIR_RETENTION_SECONDS")
            .ok()
            .as_deref(),
    );
    let mut recorded = removal_already_recorded(&volume_root);
    while let Some((due, dir)) = next_due(&old_data_dirs(&pgdata), retention) {
        let shown = dir.display().to_string();
        if let Ok(wait) = due.duration_since(SystemTime::now()) {
            if !wait.is_zero() {
                info!(
                    "{PREFIX}: keeping {shown} for rollback; reclaiming in {}s",
                    wait.as_secs()
                );
                tokio::time::sleep(wait).await;
            }
        }
        if !server_answers().await {
            return;
        }
        info!("{PREFIX}: reclaiming the pre-upgrade data dir ({shown})");
        let target = dir.clone();
        let removed = tokio::task::spawn_blocking(move || std::fs::remove_dir_all(target)).await;
        if !matches!(removed, Ok(Ok(()))) {
            info!("{PREFIX}: could not remove {shown}; will retry on next boot");
            return;
        }
        if !recorded {
            let now = utc_timestamp(SystemTime::now());
            if set_marker_field(&volume_root, "oldDataDirRemovedAt", now.into()).is_err() {
                info!("{PREFIX}: could not stamp oldDataDirRemovedAt (reclaim already done; cosmetic)");
            }
            recorded = true;
        }
        info!("{PREFIX}: pre-upgrade data dir reclaimed ({shown})");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retention_is_a_day_unless_set_to_a_number() {
        assert_eq!(retention(None), Duration::from_secs(86_400));
        assert_eq!(retention(Some("abc")), Duration::from_secs(86_400));
        assert_eq!(retention(Some("1")), Duration::from_secs(1));
        assert_eq!(retention(Some(" 3600 ")), Duration::from_secs(3600));
    }

    #[test]
    fn times_are_written_the_way_the_upgrade_job_writes_them() {
        let at = |secs: u64| SystemTime::UNIX_EPOCH + Duration::from_secs(secs);
        assert_eq!(utc_timestamp(at(0)), "1970-01-01T00:00:00Z");
        assert_eq!(utc_timestamp(at(951_782_400)), "2000-02-29T00:00:00Z");
        assert_eq!(utc_timestamp(at(1_796_601_599)), "2026-12-06T23:59:59Z");
        assert_eq!(utc_timestamp(at(1_798_761_600)), "2027-01-01T00:00:00Z");
    }

    #[test]
    fn only_the_old_directories_of_this_data_directory_are_found() {
        let root = tempfile::tempdir().unwrap();
        let at = |name: &str| root.path().join(name);
        for dir in [
            "pgdata",
            "pgdata.old-15",
            "pgdata.old-16",
            "pgdata.upgrade-17",
            "other.old-16",
        ] {
            std::fs::create_dir(at(dir)).unwrap();
        }
        std::fs::write(at("pgdata.old-14"), "a file, not a directory").unwrap();
        let mut found = old_data_dirs(&format!("{}/", at("pgdata").display()));
        found.sort();
        assert_eq!(found, vec![at("pgdata.old-15"), at("pgdata.old-16")]);
    }

    #[test]
    fn the_directory_created_first_is_due_first() {
        let root = tempfile::tempdir().unwrap();
        let older = root.path().join("pgdata.old-15");
        let newer = root.path().join("pgdata.old-16");
        std::fs::create_dir(&older).unwrap();
        std::fs::create_dir(&newer).unwrap();
        let day = Duration::from_secs(86_400);
        let then = SystemTime::now() - Duration::from_secs(3600);
        std::fs::File::open(&older)
            .unwrap()
            .set_modified(then)
            .unwrap();
        let (due, dir) = next_due(&[newer.clone(), older.clone()], day).unwrap();
        assert_eq!(dir, older);
        assert_eq!(due, then + day);
        assert_eq!(next_due(&[], day), None);
    }
}
