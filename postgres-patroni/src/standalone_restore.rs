//! Point-in-time restore for the image's STANDALONE mode, as the standalone
//! Postgres image does it.
//!
//! A restored service is created with `WAL_RECOVER_FROM_*` (the source
//! service's archive bucket) and `POSTGRES_RECOVERY_TARGET_TIME` (or
//! `POSTGRES_RECOVERY_TARGET_XID`):
//!
//! - [`restore_if_empty_volume`]: on an empty data directory, `pgbackrest
//!   restore` from the source repository, with `--target-action=promote`.
//!   Runs before anything else reads PGDATA (certificates, postgresql.conf):
//!   the restored directory is the one the rest of the boot works on.
//! - [`configure_recovery`]: on a data directory that exists but has not
//!   replayed yet, stage the replay: `$PGDATA/conf.d/pgbackrest-recovery.conf`
//!   (restore_command from the source repository, the target, promote) and
//!   `recovery.signal`.
//! - [`clear_recovery_state`]: with no restore source configured, remove
//!   what a restore left behind.
//!
//! Files, all in PGDATA unless noted, and what they mean (the standalone
//! image's names, so a volume moves between the images mid-restore):
//!   /etc/pgbackrest/pgbackrest-recovery-source.conf  the source repository
//!   conf.d/pgbackrest-recovery.conf     the staged replay settings
//!   conf.d/pgbackrest-restore-hot-standby.conf  hot_standby = off after a
//!                                       restore into an empty volume
//!   .pgbackrest_restored                an empty-volume restore ran here
//!   .pitr_staging                       a replay was handed to Postgres
//!   .pitr_configured                    the replay promoted: done, never
//!                                       again on this volume

use crate::major_upgrade;
use crate::standalone_pitr::files;
use anyhow::{bail, Context, Result};
use std::env;
use std::path::Path;
use std::process::Command;
use tracing::info;

pub const RECOVERY_SOURCE_CONF: &str = "/etc/pgbackrest/pgbackrest-recovery-source.conf";
const RECOVERY_CONF: &str = "conf.d/pgbackrest-recovery.conf";
const RESTORE_STANDBY_CONF: &str = "conf.d/pgbackrest-restore-hot-standby.conf";
const RESTORED_MARKER: &str = ".pgbackrest_restored";
const PITR_STAGING: &str = ".pitr_staging";
const PITR_DONE: &str = ".pitr_configured";

/// The line patroni-runner writes above the recovery settings it stages in
/// postgresql.auto.conf (its `PITR_MANAGED_MARKER`). The standalone boot
/// reads it as "a replay staged in HA mode is still pending here".
pub const HA_STAGED_RECOVERY_MARKER: &str = "# managed by pgbackrest-recovery (patroni-runner)";

fn var(name: &str) -> Option<String> {
    env::var(name).ok().filter(|v| !v.is_empty())
}

fn exists(pgdata: &str, name: &str) -> bool {
    Path::new(&format!("{pgdata}/{name}")).exists()
}

/// The recovery target from the environment: the xid when set (safe on an
/// idle source, where a target time past the last commit FATALs), else the
/// time. `None` when neither is set.
pub fn recovery_target(
    xid: Option<String>,
    time: Option<String>,
) -> Option<(&'static str, String)> {
    match (xid, time) {
        (Some(x), _) => Some(("xid", x)),
        (None, Some(t)) => Some(("time", t)),
        (None, None) => None,
    }
}

/// A value inside a single-quoted postgresql.conf string.
fn conf_quote(value: &str) -> String {
    value.replace('\'', "''")
}

/// The body of the recovery-source pgbackrest.conf: the source service's
/// repository as repo1, read only by restore and archive-get.
pub fn recovery_source_conf(pgdata: &str, get: impl Fn(&str) -> Option<String>) -> String {
    let v = |name: &str| get(name).unwrap_or_default();
    format!(
        "[global]\n\
         log-level-console=info\n\
         log-level-file=off\n\
         spool-path={pgdata}/pgbackrest-spool\n\
         repo1-type=s3\n\
         repo1-s3-bucket={}\n\
         repo1-s3-key={}\n\
         repo1-s3-key-secret={}\n\
         repo1-s3-region={}\n\
         repo1-s3-endpoint={}\n\
         repo1-s3-uri-style={}\n\
         repo1-path={}\n\
         \n\
         [main]\n\
         pg1-path={pgdata}\n\
         pg1-port=5432\n",
        v("WAL_RECOVER_FROM_BUCKET"),
        v("WAL_RECOVER_FROM_KEY"),
        v("WAL_RECOVER_FROM_SECRET"),
        v("WAL_RECOVER_FROM_REGION"),
        v("WAL_RECOVER_FROM_ENDPOINT"),
        get("WAL_RECOVER_FROM_S3_URI_STYLE").unwrap_or_else(|| "path".to_string()),
        get("WAL_RECOVER_FROM_PATH").unwrap_or_else(|| "/pgbackrest".to_string()),
    )
}

fn restore_command() -> String {
    format!("pgbackrest --config={RECOVERY_SOURCE_CONF} --stanza=main archive-get %f %p")
}

/// The staged replay settings: archive-get from the source repository, the
/// target, promote at the target, no read-only connections while replaying.
pub fn recovery_conf_body(target_kind: &str, target: &str) -> String {
    format!(
        "restore_command = '{}'\n\
         recovery_target_{target_kind} = '{}'\n\
         recovery_target_action = 'promote'\n\
         hot_standby = off\n",
        conf_quote(&restore_command()),
        conf_quote(target),
    )
}

fn write_recovery_source_conf(pgdata: &str) -> Result<()> {
    std::fs::create_dir_all("/etc/pgbackrest").context("creating /etc/pgbackrest")?;
    files::write_for_postgres(
        RECOVERY_SOURCE_CONF,
        &recovery_source_conf(pgdata, var),
        0o640,
    )
    .context("writing the recovery-source pgbackrest.conf")
}

/// Restore an empty data directory from the source repository. Runs when
/// a restore source and a target are configured, nothing was restored here
/// yet, and PGDATA holds no cluster. An `Err` must stop the boot: the
/// service is a restore, and a fresh initdb in its place would be a new,
/// empty database under the restored service's name.
pub fn restore_if_empty_volume(pgdata: &str) -> Result<()> {
    if var("WAL_RECOVER_FROM_BUCKET").is_none() {
        return Ok(());
    }
    let present = |name: &str| {
        if exists(pgdata, name) {
            "present"
        } else {
            "missing"
        }
    };
    info!(
        "pgbackrest: restore-gate POSTGRES_RECOVERY_TARGET_TIME={} PG_VERSION={} PG_CONTROL={} RESTORED_MARKER={} PGDATA={pgdata}",
        if var("POSTGRES_RECOVERY_TARGET_TIME").is_some() { "set" } else { "" },
        present("PG_VERSION"),
        present("global/pg_control"),
        present(RESTORED_MARKER),
    );
    let Some(time) = var("POSTGRES_RECOVERY_TARGET_TIME") else {
        return Ok(());
    };
    if exists(pgdata, RESTORED_MARKER) {
        return Ok(());
    }
    if exists(pgdata, "PG_VERSION") && exists(pgdata, "global/pg_control") {
        return Ok(());
    }
    info!(
        "pgbackrest: empty PGDATA + recovery target — restoring from source bucket (target={time})"
    );
    std::fs::create_dir_all(pgdata).context("creating PGDATA")?;
    files::own_dir(pgdata, 0o700)?;
    write_recovery_source_conf(pgdata)?;
    let Some((kind, target)) =
        recovery_target(var("POSTGRES_RECOVERY_TARGET_XID"), Some(time.clone()))
    else {
        return Ok(());
    };
    if kind == "xid" {
        info!("pgbackrest: using recovery_target_xid={target} (idle-source-safe; target-time fallback would FATAL on no-record-after-target)");
    }
    let status = Command::new("gosu")
        .args(["postgres", "pgbackrest"])
        .arg(format!("--config={RECOVERY_SOURCE_CONF}"))
        .arg("--stanza=main")
        .arg(format!("--pg1-path={pgdata}"))
        .arg(format!(
            "--recovery-option=restore_command={}",
            restore_command()
        ))
        .args(["restore", "--delta"])
        .arg(format!("--type={kind}"))
        .arg(format!("--target={target}"))
        .arg("--target-action=promote")
        .env_remove("PGHOST")
        .env_remove("PGPORT")
        .status()
        .context("running pgbackrest restore")?;
    if !status.success() {
        bail!(
            "pgbackrest: The point-in-time restore couldn't read the archive. Check the source bucket still exists, then redeploy. If it keeps failing, contact support."
        );
    }
    let conf_path = format!("{pgdata}/postgresql.conf");
    files::ensure_include_conf_d(&conf_path)?;
    files::mkdir_for_postgres(&format!("{pgdata}/conf.d"))?;
    files::write_for_postgres(
        &format!("{pgdata}/{RESTORE_STANDBY_CONF}"),
        "hot_standby = off\n",
        0o640,
    )?;
    drop_source_ha_marker(pgdata)?;
    files::write_for_postgres(&format!("{pgdata}/{RESTORED_MARKER}"), "", 0o640)?;
    for name in [".pgbackrest_backup_state", ".pgbackrest_gap_pending"] {
        let _ = std::fs::remove_file(format!("{pgdata}/{name}"));
    }
    info!("pgbackrest: restore complete; postgres will replay forward to {time} and promote on first start");
    Ok(())
}

/// `auto_conf` without the HA staging marker lines; `None` when it has none.
fn without_ha_marker(auto_conf: &str) -> Option<String> {
    if !auto_conf
        .lines()
        .any(|l| l.trim() == HA_STAGED_RECOVERY_MARKER)
    {
        return None;
    }
    Some(
        auto_conf
            .lines()
            .filter(|l| l.trim() != HA_STAGED_RECOVERY_MARKER)
            .map(|l| format!("{l}\n"))
            .collect(),
    )
}

/// Remove the HA staging marker a restored postgresql.auto.conf carries
/// when the backup comes from an HA cluster that once replayed to a point
/// in time itself: patroni-runner removes its block only on a later boot,
/// so backups taken in between hold it. Here it describes the source's
/// past, not this volume, and the settings under it are already replaced
/// by pgBackRest's own. Left in, the next boot before the replay promotes
/// takes this restore for a replay staged in HA mode and refuses to start.
fn drop_source_ha_marker(pgdata: &str) -> Result<()> {
    let path = format!("{pgdata}/postgresql.auto.conf");
    let Ok(auto_conf) = std::fs::read_to_string(&path) else {
        return Ok(());
    };
    if let Some(cleaned) = without_ha_marker(&auto_conf) {
        files::write_for_postgres(&path, &cleaned, 0o600)
            .context("removing the source's HA staging marker from postgresql.auto.conf")?;
        info!("pgbackrest: removed the source's HA staging marker from the restored postgresql.auto.conf");
    }
    Ok(())
}

/// Server arguments for a boot that replays WAL from the source repository
/// (recovery.signal present and a restore source configured): tighter
/// checkpoint_timeout / max_wal_size, so restartpoints reclaim pg_wal at the
/// earliest eligible source checkpoint. Triggers, not limits; overridable
/// with PITR_RECOVERY_CHECKPOINT_TIMEOUT / PITR_RECOVERY_MAX_WAL_SIZE.
pub fn replay_boot_args(pgdata: &str) -> Vec<String> {
    if !exists(pgdata, "recovery.signal") || var("WAL_RECOVER_FROM_BUCKET").is_none() {
        return Vec::new();
    }
    let timeout = var("PITR_RECOVERY_CHECKPOINT_TIMEOUT").unwrap_or_else(|| "30s".to_string());
    let max_wal = var("PITR_RECOVERY_MAX_WAL_SIZE").unwrap_or_else(|| "512MB".to_string());
    info!(
        "pgbackrest: requesting tighter restartpoints with checkpoint_timeout={timeout} max_wal_size={max_wal} for this replay boot (best effort; retain one source checkpoint cycle of disk headroom)"
    );
    vec![
        "-c".to_string(),
        format!("checkpoint_timeout={timeout}"),
        "-c".to_string(),
        format!("max_wal_size={max_wal}"),
    ]
}

/// Whether an empty-volume restore ran on this data directory.
pub fn restored_here(pgdata: &str) -> bool {
    exists(pgdata, RESTORED_MARKER)
}

/// Stage (or retire) the replay for a data directory that exists.
pub fn configure_recovery(pgdata: &str, volume_root: &str) -> Result<()> {
    if var("WAL_RECOVER_FROM_BUCKET").is_none() {
        return Ok(());
    }
    let Some(time) = var("POSTGRES_RECOVERY_TARGET_TIME") else {
        return Ok(());
    };
    let conf_path = format!("{pgdata}/postgresql.conf");
    if !Path::new(&conf_path).exists() {
        return Ok(());
    }
    // A completed major upgrade is proof recovery already promoted here.
    let upgrade_completed =
        major_upgrade::read_marker(volume_root).is_some_and(|m| m.is_completed());
    let recovery_done = exists(pgdata, PITR_DONE)
        || upgrade_completed
        || (exists(pgdata, RESTORED_MARKER) && !exists(pgdata, "recovery.signal"));
    if !recovery_done {
        write_recovery_source_conf(pgdata)?;
    } else {
        let _ = std::fs::remove_file(format!("{pgdata}/{RESTORE_STANDBY_CONF}"));
    }
    if exists(pgdata, RESTORED_MARKER) || exists(pgdata, PITR_DONE) || upgrade_completed {
        if exists(pgdata, PITR_DONE) {
            let _ = std::fs::remove_file(format!("{pgdata}/{PITR_STAGING}"));
            let _ = std::fs::remove_file(format!("{pgdata}/{RECOVERY_CONF}"));
        }
        return Ok(());
    }
    if exists(pgdata, PITR_STAGING) && !exists(pgdata, "recovery.signal") {
        files::write_for_postgres(&format!("{pgdata}/{PITR_DONE}"), "", 0o640)?;
        let _ = std::fs::remove_file(format!("{pgdata}/{PITR_STAGING}"));
        let _ = std::fs::remove_file(format!("{pgdata}/{RECOVERY_CONF}"));
        info!("pgbackrest: previous PITR replay completed; marker written");
        return Ok(());
    }
    files::ensure_include_conf_d(&conf_path)?;
    files::mkdir_for_postgres(&format!("{pgdata}/conf.d"))?;
    let Some((kind, target)) =
        recovery_target(var("POSTGRES_RECOVERY_TARGET_XID"), Some(time.clone()))
    else {
        return Ok(());
    };
    files::write_for_postgres(
        &format!("{pgdata}/{RECOVERY_CONF}"),
        &recovery_conf_body(kind, &target),
        0o640,
    )?;
    files::write_for_postgres(&format!("{pgdata}/recovery.signal"), "", 0o600)?;
    files::write_for_postgres(&format!("{pgdata}/{PITR_STAGING}"), "", 0o640)?;
    info!("pgbackrest: PITR replay staged (target={time})");
    Ok(())
}

/// With no restore source configured, remove what a restore left in the
/// data directory.
pub fn clear_recovery_state(pgdata: &str) -> bool {
    if var("WAL_RECOVER_FROM_BUCKET").is_some() {
        return false;
    }
    let mut removed = false;
    for path in [
        RECOVERY_SOURCE_CONF.to_string(),
        format!("{pgdata}/{RECOVERY_CONF}"),
        format!("{pgdata}/{PITR_STAGING}"),
        format!("{pgdata}/{PITR_DONE}"),
        format!("{pgdata}/{RESTORED_MARKER}"),
        format!("{pgdata}/{RESTORE_STANDBY_CONF}"),
    ] {
        if std::fs::remove_file(&path).is_ok() {
            removed = true;
        }
    }
    removed
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_ha_marker_goes_and_every_other_line_stays() {
        let restored = format!(
            "# Do not edit this file manually!\nwork_mem = '8MB'\n\n{HA_STAGED_RECOVERY_MARKER}\n\
             # Removed by pgBackRest restore on 2026-12-07 # restore_command = 'old'\n\
             restore_command = 'new'\n"
        );
        assert_eq!(
            without_ha_marker(&restored).as_deref(),
            Some(
                "# Do not edit this file manually!\nwork_mem = '8MB'\n\n\
                 # Removed by pgBackRest restore on 2026-12-07 # restore_command = 'old'\n\
                 restore_command = 'new'\n"
            )
        );
    }

    #[test]
    fn a_file_without_the_ha_marker_is_not_rewritten() {
        assert_eq!(without_ha_marker("work_mem = '8MB'\n"), None);
        assert_eq!(without_ha_marker(""), None);
    }

    #[test]
    fn xid_wins_over_time_and_neither_means_no_target() {
        assert_eq!(
            recovery_target(Some("123".into()), Some("2026-01-01".into())),
            Some(("xid", "123".to_string()))
        );
        assert_eq!(
            recovery_target(None, Some("2026-01-01 00:00:00+00".into())),
            Some(("time", "2026-01-01 00:00:00+00".to_string()))
        );
        assert_eq!(recovery_target(None, None), None);
    }

    #[test]
    fn recovery_conf_quotes_the_target_and_promotes() {
        let body = recovery_conf_body("time", "2026-01-01 00:00:00+00'; DROP");
        assert!(body.contains("recovery_target_time = '2026-01-01 00:00:00+00''; DROP'\n"));
        assert!(body.contains("recovery_target_action = 'promote'\n"));
        assert!(body.contains("hot_standby = off\n"));
        assert!(body.contains(&format!("--config={RECOVERY_SOURCE_CONF}")));
    }

    #[test]
    fn recovery_source_conf_points_repo1_at_the_source_bucket() {
        let get = |name: &str| {
            match name {
                "WAL_RECOVER_FROM_BUCKET" => Some("src"),
                "WAL_RECOVER_FROM_PATH" => Some("/pgbackrest/cluster-9"),
                _ => None,
            }
            .map(str::to_string)
        };
        let conf = recovery_source_conf("/data/pgdata", get);
        assert!(conf.contains("repo1-s3-bucket=src\n"));
        assert!(conf.contains("repo1-path=/pgbackrest/cluster-9\n"));
        assert!(conf.contains("repo1-s3-uri-style=path\n"));
        assert!(conf.contains("pg1-path=/data/pgdata\n"));
    }
}
