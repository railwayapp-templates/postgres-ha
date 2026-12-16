//! A failover pause that arrived inside the volume.
//!
//! Patroni keeps a copy of the cluster's dynamic config in
//! `$PGDATA/patroni.dynamic.json` and runs on that copy whenever DCS has no
//! `/config` key (`Config._load_cache`, then `global_config.update(None,
//! dynamic_configuration)` at start, and `GlobalConfig.update` keeping the
//! last config on every later cycle that finds none in DCS). `pause` is one
//! of its keys, so a volume snapshot taken while failover was paused carries
//! the pause with it. So does one taken in the seconds after the resume:
//! Patroni rewrites the copy within one HA cycle but does not fsync it
//! (`Config.save_cache`), and a block-level snapshot of the volume keeps the
//! old file until the filesystem commits the rename (about 5 s on ext4,
//! measured).
//!
//! Railway's restore copies one snapshot onto every member and gives etcd new
//! empty volumes. Every member then reads `pause: true` from its own data
//! directory against a DCS that knows nothing: a paused Patroni does not
//! initialize the cluster, does not take the leader lock and does not start a
//! stopped Postgres (`PAUSE: postgres is not running`), only the lock holder
//! writes the copy back to `/config`, and `PATCH /config` answers 503 while
//! `/config` does not exist. The cluster stays down until someone starts
//! Postgres by hand (2026-12-16: the post-upgrade backup of a 17 to 18
//! upgrade, restored seven minutes later, had no primary for 17 minutes).
//!
//! A pause is a statement about one live cluster's failover, held in that
//! cluster's DCS. So before Patroni starts, a member whose copy is paused asks
//! etcd, and when etcd has no `/config` for the scope it removes the key from
//! the copy and keeps every other setting. While DCS has `/config`, the copy
//! is left alone: DCS decides, and a member that restarts inside a real
//! paused window (the upgrade workflow redeploys all of them) stays paused.
//!
//! `/config` alone decides, not `/initialize`: Patroni never deletes
//! `/config`, so its absence already means the DCS was lost or is new, and
//! members of one restore do not boot at the same instant. A member that
//! boots after the first one claimed `/initialize`, and before any leader
//! wrote `/config`, must drop the pause as well, or it stays paused for good
//! if that first member then fails to start.

use super::config::Config;
use super::credential_pin::write_private;
use super::preload::{read_dcs_config, DcsConfig};
use serde_json::Value;
use std::path::{Path, PathBuf};
use tracing::{info, warn};

/// Patroni's `Config.__CACHE_FILENAME`.
pub const DYNAMIC_CONFIG_CACHE: &str = "patroni.dynamic.json";

fn cache_path(data_dir: &str) -> PathBuf {
    Path::new(data_dir).join(DYNAMIC_CONFIG_CACHE)
}

/// Patroni's `parse_bool` for the truthy side: what `check_mode('pause')`
/// reads as paused.
fn reads_as_paused(value: &Value) -> bool {
    let text = match value {
        Value::Bool(b) => b.to_string(),
        Value::Number(n) => n.to_string(),
        Value::String(s) => s.to_lowercase(),
        _ => return false,
    };
    matches!(text.as_str(), "on" | "true" | "yes" | "1")
}

/// The cached dynamic config without its pause, every other key kept.
/// `None` when it holds no pause, or is not a JSON object (Patroni ignores
/// such a file itself).
pub fn without_pause(cached: &str) -> Option<String> {
    let mut config: Value = serde_json::from_str(cached).ok()?;
    let object = config.as_object_mut()?;
    if !object.get("pause").is_some_and(reads_as_paused) {
        return None;
    }
    object.remove("pause");
    Some(config.to_string())
}

/// Whether the copy on this volume is paused.
fn cache_is_paused(data_dir: &str) -> bool {
    std::fs::read_to_string(cache_path(data_dir))
        .ok()
        .is_some_and(|cached| without_pause(&cached).is_some())
}

/// Rewrite the copy without its pause: a temporary file renamed over it, as
/// Patroni writes it, and synced, so the next snapshot of this volume cannot
/// bring the pause back. `Ok(false)` when there was no pause to drop.
fn drop_cached_pause(data_dir: &str) -> anyhow::Result<bool> {
    let path = cache_path(data_dir);
    let Some(unpaused) = without_pause(&std::fs::read_to_string(&path)?) else {
        return Ok(false);
    };
    write_private(&path.to_string_lossy(), unpaused.as_bytes())?;
    Ok(true)
}

/// What a boot did with a paused copy.
#[derive(Debug, PartialEq)]
enum Outcome {
    /// etcd has no config for the cluster: the pause came with the volume.
    Dropped,
    /// etcd holds the cluster's config, which decides.
    Kept,
    /// The pause should have gone and the copy could not be rewritten.
    Failed,
}

fn settle(data_dir: &str, scope: &str, dcs: &DcsConfig) -> Outcome {
    match dcs {
        DcsConfig::NoConfig => {}
        DcsConfig::Read(_) => {
            info!(
                "failover is paused in the cluster config cached in this data directory and \
                 etcd holds this cluster's config; the pause is the cluster's and is left as it is"
            );
            return Outcome::Kept;
        }
        // `resolve` waits for an answer first; without one nothing is known
        // about the cluster and nothing is touched.
        DcsConfig::Unreachable => return Outcome::Kept,
    }
    match drop_cached_pause(data_dir) {
        Ok(_) => {
            warn!(
                scope,
                "the cluster config cached in this data directory ({DYNAMIC_CONFIG_CACHE}) pauses \
                 failover, and etcd has no config for this cluster: the pause came with the \
                 volume (a restored backup, or lost etcd data), not from this cluster. dropping \
                 the pause so a primary can be elected; every other cached setting is kept"
            );
            Outcome::Dropped
        }
        Err(e) => {
            warn!(
                error = %e,
                "could not drop the failover pause cached in {DYNAMIC_CONFIG_CACHE} although \
                 etcd has no config for this cluster; Patroni will start paused and will not \
                 start Postgres. Remove the pause key from that file and redeploy this member"
            );
            Outcome::Failed
        }
    }
}

/// Runs between the boot's read of the cluster's DCS config and Patroni's
/// start. Returns the DCS config to go on with: the one passed in, or a later
/// answer when the copy is paused and etcd had not answered yet.
///
/// A paused copy with etcd silent waits for etcd: Patroni does the same before
/// it does anything else (`ensure_dcs_access` retries forever), and the copy
/// is read once, at Patroni's start, so there is no later moment to decide.
pub async fn resolve(config: &Config, mut dcs: DcsConfig) -> DcsConfig {
    if !cache_is_paused(&config.data_dir) {
        return dcs;
    }
    while dcs == DcsConfig::Unreachable {
        warn!(
            "the cluster config cached in this data directory ({DYNAMIC_CONFIG_CACHE}) pauses \
             failover and etcd has not answered whether it still holds this cluster; asking \
             again before starting Patroni"
        );
        dcs = read_dcs_config(config).await;
    }
    settle(&config.data_dir, &config.scope, &dcs);
    dcs
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parsed(text: &str) -> Value {
        serde_json::from_str(text).unwrap()
    }

    #[test]
    fn a_paused_copy_loses_the_pause_and_nothing_else() {
        let cached = r#"{"ttl":30,"loop_wait":10,"pause":true,"postgresql":{"use_pg_rewind":true,"parameters":{"max_connections":200,"shared_preload_libraries":"pg_stat_statements"}},"slots":{"keep":{"type":"physical"}}}"#;
        let unpaused = without_pause(cached).expect("a paused copy is rewritten");
        let mut expected = parsed(cached);
        expected.as_object_mut().unwrap().remove("pause");
        assert_eq!(parsed(&unpaused), expected);
        assert!(parsed(&unpaused).get("pause").is_none());
    }

    #[test]
    fn every_spelling_patroni_reads_as_paused_is_dropped() {
        for pause in [
            "true",
            "1",
            r#""on""#,
            r#""true""#,
            r#""Yes""#,
            r#""1""#,
            r#""ON""#,
        ] {
            let cached = format!(r#"{{"pause":{pause},"ttl":30}}"#);
            assert_eq!(
                without_pause(&cached).map(|c| parsed(&c)),
                Some(parsed(r#"{"ttl":30}"#)),
                "pause: {pause}"
            );
        }
    }

    #[test]
    fn a_copy_that_is_not_paused_is_left_as_it_is() {
        for cached in [
            r#"{"ttl":30}"#,
            r#"{"pause":false,"ttl":30}"#,
            r#"{"pause":"off","ttl":30}"#,
            r#"{"pause":0,"ttl":30}"#,
            r#"{"pause":null,"ttl":30}"#,
            // A pause nested anywhere else is not the cluster's pause.
            r#"{"postgresql":{"parameters":{"pause":true}}}"#,
        ] {
            assert_eq!(without_pause(cached), None, "{cached}");
        }
    }

    #[test]
    fn a_copy_patroni_would_not_load_is_left_as_it_is() {
        for cached in ["", "not json", r#"["pause"]"#, r#"{"pause":true"#, "true"] {
            assert_eq!(without_pause(cached), None, "{cached:?}");
        }
    }

    #[test]
    fn the_file_is_rewritten_in_place_once() {
        let dir = tempfile::tempdir().unwrap();
        let data_dir = dir.path().to_str().unwrap();
        let path = cache_path(data_dir);
        std::fs::write(&path, r#"{"pause":true,"ttl":30,"loop_wait":10}"#).unwrap();

        assert!(cache_is_paused(data_dir));
        assert!(drop_cached_pause(data_dir).unwrap());
        assert_eq!(
            parsed(&std::fs::read_to_string(&path).unwrap()),
            parsed(r#"{"ttl":30,"loop_wait":10}"#)
        );
        assert!(!cache_is_paused(data_dir));
        // Nothing left to drop, and no temporary file left behind.
        assert!(!drop_cached_pause(data_dir).unwrap());
        let names: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(names, vec![std::ffi::OsString::from(DYNAMIC_CONFIG_CACHE)]);
    }

    #[test]
    fn a_data_directory_without_the_copy_is_not_paused() {
        let dir = tempfile::tempdir().unwrap();
        let data_dir = dir.path().to_str().unwrap();
        assert!(!cache_is_paused(data_dir));
        assert!(drop_cached_pause(data_dir).is_err());
    }

    #[test]
    fn the_pause_goes_only_when_etcd_has_no_config_for_the_cluster() {
        let dir = tempfile::tempdir().unwrap();
        let data_dir = dir.path().to_str().unwrap();
        let path = cache_path(data_dir);
        let paused = r#"{"pause":true,"ttl":30}"#;

        // DCS holds the cluster's config (a member restarting inside a paused
        // upgrade window), or did not answer: the copy is left alone.
        std::fs::write(&path, paused).unwrap();
        for dcs in [DcsConfig::Read(parsed(paused)), DcsConfig::Unreachable] {
            assert_eq!(settle(data_dir, "scope", &dcs), Outcome::Kept);
            assert_eq!(std::fs::read_to_string(&path).unwrap(), paused);
        }

        // etcd answers and has none: the pause came with the volume.
        assert_eq!(
            settle(data_dir, "scope", &DcsConfig::NoConfig),
            Outcome::Dropped
        );
        assert_eq!(
            parsed(&std::fs::read_to_string(&path).unwrap()),
            parsed(r#"{"ttl":30}"#)
        );
    }

    #[test]
    fn a_copy_that_cannot_be_rewritten_is_reported_not_fatal() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("gone");
        assert_eq!(
            settle(missing.to_str().unwrap(), "scope", &DcsConfig::NoConfig),
            Outcome::Failed
        );
    }
}
