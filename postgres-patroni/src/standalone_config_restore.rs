//! Bring a volume's ALTER SYSTEM settings back after a major upgrade.
//!
//! The upgrade job does not carry postgresql.auto.conf into the new
//! cluster: the file can hold a setting the new major removed, and an
//! unrecognized parameter there refuses the whole boot. It stashes the
//! file beside the data directory instead and sets `needsConfigReview` in
//! its completed marker. The standalone image's entrypoint then re-applies
//! the stash one setting at a time with ALTER SYSTEM, so a setting the new
//! major rejects fails only its own statement. This is the same work, run
//! in-process over the local socket (the supervisor's `waitpid(-1)` loop
//! would steal a child's status).
//!
//! Settings the image manages are never re-applied: archiving and recovery
//! belong to the PITR machinery, connection and certificate paths to the
//! boot, and the preload lists are checked only when a library loads, so a
//! value naming a library the new image lacks would pass here and refuse
//! every later boot.

use crate::major_upgrade::{marker_path, set_marker_flag};
use crate::standalone_collation::connect;
use std::time::Duration;
use tracing::{info, warn};

const PREFIX: &str = "post-upgrade";

/// Settings the image manages; a stashed value for one is never re-applied.
pub const IMAGE_MANAGED_SETTINGS: [&str; 33] = [
    "archive_mode",
    "archive_command",
    "archive_timeout",
    "archive_library",
    "archive_cleanup_command",
    "restore_command",
    "recovery_end_command",
    "recovery_target",
    "recovery_target_name",
    "recovery_target_time",
    "recovery_target_xid",
    "recovery_target_lsn",
    "recovery_target_inclusive",
    "recovery_target_timeline",
    "recovery_target_action",
    "primary_conninfo",
    "primary_slot_name",
    "listen_addresses",
    "port",
    "unix_socket_directories",
    "data_directory",
    "hba_file",
    "ident_file",
    "external_pid_file",
    "ssl",
    "ssl_cert_file",
    "ssl_key_file",
    "ssl_ca_file",
    "ssl_crl_file",
    "shared_preload_libraries",
    "session_preload_libraries",
    "local_preload_libraries",
    "dynamic_library_path",
];

/// What the marker asks of this boot.
#[derive(Debug, PartialEq, Eq)]
pub enum Gate {
    /// No marker, or no review owed.
    NotOwed,
    /// A marker from before the upgrade job stashed the file: its flag
    /// belongs to the dashboard-driven flow and stays.
    LegacyMarker,
    /// The marker says a stash was written, and it is not there.
    StashMissing(String),
    /// Nothing was stashed: there were no settings to bring back.
    NothingStashed,
    /// Re-apply this stash.
    Run(String),
}

/// A marker field that is a JSON boolean on current markers and the string
/// form on older ones.
fn truthy(value: Option<&serde_json::Value>) -> bool {
    match value {
        Some(serde_json::Value::Bool(b)) => *b,
        Some(serde_json::Value::String(s)) => s == "true",
        _ => false,
    }
}

pub fn gate(marker: Option<&str>, volume_root: &str, exists: impl Fn(&str) -> bool) -> Gate {
    let Some(marker) = marker.and_then(|m| serde_json::from_str::<serde_json::Value>(m).ok())
    else {
        return Gate::NotOwed;
    };
    if !truthy(marker.get("needsConfigReview")) {
        return Gate::NotOwed;
    }
    let Some(stashed) = marker.get("stashedAutoConf") else {
        return Gate::LegacyMarker;
    };
    let from = match marker.get("from") {
        Some(serde_json::Value::String(s)) => s.clone(),
        Some(serde_json::Value::Number(n)) => n.to_string(),
        _ => String::new(),
    };
    let stash = format!(
        "{}/.pre-upgrade-{from}-postgresql.auto.conf",
        volume_root.trim_end_matches('/')
    );
    if from.is_empty() || !exists(&stash) {
        return if truthy(Some(stashed)) {
            Gate::StashMissing(stash)
        } else {
            Gate::NothingStashed
        };
    }
    Gate::Run(stash)
}

/// The settings in a stashed postgresql.auto.conf: the name, and the value
/// exactly as written. The file quotes values the way SQL does, so the
/// right-hand side goes into ALTER SYSTEM as it is.
pub fn stashed_settings(stash: &str) -> Vec<(String, String)> {
    stash
        .lines()
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
        .filter_map(|line| line.split_once('='))
        .map(|(key, value)| {
            (
                key.chars()
                    .filter(|c| !c.is_whitespace())
                    .collect::<String>(),
                value.trim_start().to_string(),
            )
        })
        .filter(|(key, _)| !key.is_empty())
        .collect()
}

/// What to do with one stashed setting.
#[derive(Debug, PartialEq, Eq)]
pub enum Verdict {
    Apply,
    ImageManaged,
    /// With archiving on, `wal_level = minimal` would refuse the next boot.
    WalLevelMinimal,
}

pub fn verdict(key: &str, value: &str, archiving: bool) -> Verdict {
    if key == "wal_level" && archiving && value == "'minimal'" {
        return Verdict::WalLevelMinimal;
    }
    if IMAGE_MANAGED_SETTINGS.contains(&key) {
        return Verdict::ImageManaged;
    }
    Verdict::Apply
}

enum Outcome {
    Applied,
    /// The server answered and refused this statement: the expected shape
    /// for a setting the new major removed.
    Rejected(String),
    /// No answer from the server: not a verdict on the setting.
    Unreachable(String),
}

async fn apply(key: &str, value: &str) -> Outcome {
    if key.contains('"') {
        return Outcome::Rejected("not a setting name".to_string());
    }
    let client = match connect("postgres").await {
        Ok(client) => client,
        Err(e) => return Outcome::Unreachable(format!("{e:#}")),
    };
    match client
        .batch_execute(&format!("ALTER SYSTEM SET \"{key}\" = {value}"))
        .await
    {
        Ok(()) => Outcome::Applied,
        Err(e) => match e.as_db_error() {
            Some(db) => Outcome::Rejected(db.message().to_string()),
            None => Outcome::Unreachable(e.to_string()),
        },
    }
}

/// The settings restore, spawned beside the standalone server. One-shot
/// across restarts through the marker's `needsConfigReview`; the flag stays
/// while any setting got no answer from the server, so the next boot tries
/// again (re-applying is idempotent).
pub async fn restore_config_after_upgrade(volume_root: String) {
    let marker = std::fs::read_to_string(marker_path(&volume_root)).ok();
    let stash = match gate(marker.as_deref(), &volume_root, |p| {
        std::path::Path::new(p).is_file()
    }) {
        Gate::NotOwed => return,
        Gate::LegacyMarker => {
            info!("{PREFIX}: legacy upgrade marker (no stashedAutoConf field) — config-restore self-heal skipped; needsConfigReview stays set for the dashboard-driven flow");
            return;
        }
        Gate::StashMissing(stash) => {
            warn!("{PREFIX}: the upgrade marker expects a stashed postgresql.auto.conf, but {stash} is missing; keeping needsConfigReview set — recover the stash (a copy survives in the kept old data dir) or clear the flag manually");
            return;
        }
        Gate::NothingStashed => {
            let _ = set_marker_flag(&volume_root, "needsConfigReview", false);
            return;
        }
        Gate::Run(stash) => stash,
    };
    let Ok(contents) = std::fs::read_to_string(&stash) else {
        warn!("{PREFIX}: could not read {stash}; keeping needsConfigReview set");
        return;
    };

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

    let name = stash.rsplit('/').next().unwrap_or(&stash);
    info!("{PREFIX}: re-applying ALTER SYSTEM settings from {name}");
    let archiving = std::env::var("WAL_ARCHIVE_BUCKET").is_ok_and(|v| !v.is_empty());
    let (mut applied, mut skipped, mut rejected, mut unreachable) = (0, 0, 0, 0);
    for (key, value) in stashed_settings(&contents) {
        match verdict(&key, &value, archiving) {
            Verdict::WalLevelMinimal => {
                info!("{PREFIX}:   wal_level=minimal: not re-applied (archiving requires replica or logical)");
                skipped += 1;
            }
            Verdict::ImageManaged => {
                info!("{PREFIX}:   {key}: image-managed, not re-applied");
                skipped += 1;
            }
            Verdict::Apply => match apply(&key, &value).await {
                Outcome::Applied => applied += 1,
                Outcome::Rejected(why) => {
                    info!("{PREFIX}:   {key}: not re-applied ({why})");
                    rejected += 1;
                }
                Outcome::Unreachable(why) => {
                    info!("{PREFIX}:   {key}: could not reach postgres ({why})");
                    unreachable += 1;
                }
            },
        }
    }
    if unreachable > 0 {
        info!("{PREFIX}: ALTER SYSTEM restore could not reach postgres for {unreachable} setting(s); will retry on next boot");
        return;
    }
    if let Ok(client) = connect("postgres").await {
        let _ = client.batch_execute("SELECT pg_reload_conf()").await;
    }
    if let Err(e) = set_marker_flag(&volume_root, "needsConfigReview", false) {
        info!("{PREFIX}: could not clear needsConfigReview ({e}); the restore runs again on next boot");
    }
    info!("{PREFIX}: ALTER SYSTEM restore complete ({applied} applied, {skipped} image-managed, {rejected} rejected by the new major; restart-scoped settings apply on the next restart)");
}

#[cfg(test)]
mod tests {
    use super::*;

    const ROOT: &str = "/var/lib/postgresql/data";
    const STASH: &str = "/var/lib/postgresql/data/.pre-upgrade-16-postgresql.auto.conf";

    #[test]
    fn nothing_is_owed_without_a_marker_or_the_flag() {
        assert_eq!(gate(None, ROOT, |_| true), Gate::NotOwed);
        assert_eq!(gate(Some("not json"), ROOT, |_| true), Gate::NotOwed);
        assert_eq!(
            gate(
                Some(r#"{"needsConfigReview":false,"stashedAutoConf":true,"from":"16"}"#),
                ROOT,
                |_| true
            ),
            Gate::NotOwed
        );
    }

    #[test]
    fn the_upgrade_jobs_marker_runs_the_stash_named_after_the_source_major() {
        for from in [r#""16""#, "16"] {
            let marker =
                format!(r#"{{"needsConfigReview":true,"stashedAutoConf":true,"from":{from}}}"#);
            assert_eq!(
                gate(Some(&marker), ROOT, |p| p == STASH),
                Gate::Run(STASH.to_string())
            );
        }
    }

    #[test]
    fn a_marker_without_the_stash_field_keeps_its_flag_for_the_dashboard_flow() {
        assert_eq!(
            gate(
                Some(r#"{"needsConfigReview":true,"from":"16"}"#),
                ROOT,
                |_| true
            ),
            Gate::LegacyMarker
        );
    }

    #[test]
    fn a_stash_the_marker_promised_and_that_is_gone_keeps_the_flag() {
        for stashed in ["true", r#""true""#] {
            let marker =
                format!(r#"{{"needsConfigReview":true,"stashedAutoConf":{stashed},"from":"16"}}"#);
            assert_eq!(
                gate(Some(&marker), ROOT, |_| false),
                Gate::StashMissing(STASH.to_string())
            );
        }
    }

    #[test]
    fn a_volume_that_had_no_settings_completes_the_review_at_once() {
        for stashed in ["false", r#""false""#] {
            let marker =
                format!(r#"{{"needsConfigReview":true,"stashedAutoConf":{stashed},"from":"16"}}"#);
            assert_eq!(gate(Some(&marker), ROOT, |_| false), Gate::NothingStashed);
        }
    }

    #[test]
    fn settings_are_read_with_their_values_as_written() {
        let stash = "# Do not edit this file manually!\n\
                     # It will be overwritten by the ALTER SYSTEM command.\n\
                     work_mem = '7654kB'\n\
                     \n\
                     search_path = '\"$user\", public'\n\
                     application_name = 'a = b'\n\
                     not a setting\n";
        assert_eq!(
            stashed_settings(stash),
            vec![
                ("work_mem".to_string(), "'7654kB'".to_string()),
                ("search_path".to_string(), "'\"$user\", public'".to_string()),
                ("application_name".to_string(), "'a = b'".to_string()),
            ]
        );
    }

    #[test]
    fn image_managed_settings_are_never_applied() {
        for key in [
            "archive_command",
            "restore_command",
            "ssl_cert_file",
            "shared_preload_libraries",
            "session_preload_libraries",
            "dynamic_library_path",
            "port",
        ] {
            assert_eq!(verdict(key, "'x'", false), Verdict::ImageManaged, "{key}");
        }
        assert_eq!(verdict("work_mem", "'7654kB'", true), Verdict::Apply);
    }

    #[test]
    fn wal_level_minimal_is_dropped_only_when_archiving() {
        assert_eq!(
            verdict("wal_level", "'minimal'", true),
            Verdict::WalLevelMinimal
        );
        assert_eq!(verdict("wal_level", "'minimal'", false), Verdict::Apply);
        assert_eq!(verdict("wal_level", "'logical'", true), Verdict::Apply);
    }
}
