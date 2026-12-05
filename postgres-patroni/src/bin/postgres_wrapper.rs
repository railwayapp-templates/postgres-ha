//! Wrapper script for Patroni-enabled PostgreSQL startup
//!
//! Validates volume mounts, checks PGDATA configuration, generates SSL certificates
//! if missing or expired, handles permission setup, and decides between Patroni HA
//! mode or standalone PostgreSQL mode based on the PATRONI_ENABLED flag.

use anyhow::{anyhow, Context, Result};
use common::{init_logging, ConfigExt, RailwayEnv, Telemetry, TelemetryEvent};
use postgres_patroni::pgbackrest::read_wal_level;
use postgres_patroni::{
    cert_expires_within, cert_key_is_p384, initdb_started_marker, is_patroni_enabled,
    is_valid_x509v3_cert, major_upgrade, orphan_slots, pgdata, ssl_dir, sudo_command, volume_lock,
    volume_root, EXPECTED_VOLUME_MOUNT_PATH,
};
use std::env;
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::Duration;
use tokio::time::timeout;
use tracing::{error, info, warn};

const INIT_SSL_SCRIPT: &str = "/docker-entrypoint-initdb.d/init-ssl.sh";

/// The standalone entrypoint: wrapper.sh (postgres-patroni/standalone/)
/// under tini, the way the standalone Postgres image has always run it.
const STANDALONE_ENTRYPOINT: [&str; 4] = ["/usr/bin/tini", "-g", "--", "/usr/local/bin/wrapper.sh"];

/// argv[1] that turns postgres-wrapper into the orphan-slot reaper that runs
/// beside a standalone server on a volume a cluster left behind.
const ORPHAN_SLOT_REAPER_ARG: &str = "--reap-orphan-slots";

/// `# managed by pgbackrest-recovery (patroni-runner)`: the tail that tells
/// a recovery patroni-runner staged from one the standalone wrapper staged.
const PATRONI_STAGED_PITR_MARK: &str = "(patroni-runner)";

/// Standalone mode: everything but `PATRONI_ENABLED=true`.
///
/// One variable decides the mode, and standalone has one implementation:
/// wrapper.sh, the standalone Postgres image's entrypoint, which lives in
/// this repository (postgres-patroni/standalone/). The boot is handed to it
/// whole: archive, backups and restore, the major-upgrade guards and the
/// work after one, collation repair, the volume locks, log routing,
/// whatever the volume's history.
///
/// The only thing done here first is clearing what a CLUSTER left on the
/// volume and a standalone server has no reason to know about (a revert to
/// standalone boots exactly this way):
/// - a recovery patroni-runner staged and never finished is refused: its
///   restore_command points at configuration only patroni-runner renders;
/// - `standby.signal` is removed, so a reverted replica promotes instead of
///   waiting for a primary that no longer exists;
/// - the record of an interrupted first bootstrap is removed: what
///   standalone puts in PGDATA is data, and patroni-runner must not discard
///   it later on that record's word;
/// - `wal_level=logical` is kept when the cluster ran with it: Postgres
///   refuses to start while a logical slot is on disk below it;
/// - the members' replication slots are reaped by a process started beside
///   the server (see orphan_slots.rs).
///
/// On a volume no cluster touched, none of that finds anything to do.
fn exec_standalone() -> Result<()> {
    let pgdata = pgdata();
    let volume_root = volume_root();
    let was_patroni_managed = orphan_slots::pgdata_was_patroni_managed(&pgdata);

    if let Some(reason) = staged_pitr_refusal(&pgdata) {
        error!("{reason}");
        std::process::exit(1);
    }

    let standby_signal = format!("{pgdata}/standby.signal");
    let initdb_marker = initdb_started_marker(&volume_root);
    if Path::new(&standby_signal).exists() || Path::new(&initdb_marker).exists() {
        // Both files belong to a server that may still be shutting down in
        // the container this one replaces: wait for it the way every boot
        // does. Released before the handoff; wrapper.sh takes the same lock
        // again for the life of the server.
        let _runtime_volume_lock =
            match volume_lock::acquire_volume_runtime_lock(&volume_root, &pgdata) {
                Ok(lock) => lock,
                Err(e) => {
                    error!("{e:#}");
                    std::process::exit(1);
                }
            };
        for (path, what) in [
            (
                &standby_signal,
                "standby.signal (a reverted replica becomes a standalone primary)",
            ),
            (
                &initdb_marker,
                "the record of an interrupted first bootstrap",
            ),
        ] {
            match std::fs::remove_file(path) {
                Ok(()) => info!("Removed {what}"),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => {
                    error!("Failed to remove {path}: {e}");
                    std::process::exit(1);
                }
            }
        }
    }

    let mut args: Vec<String> = env::args().skip(1).collect();
    if was_patroni_managed {
        if keeps_logical_wal_level(&args, read_wal_level(&pgdata).as_deref()) {
            info!(
                "Data directory carries wal_level=logical; preserving it for standalone PostgreSQL"
            );
            args.push("-c".to_string());
            args.push("wal_level=logical".to_string());
        }
        // A child of PID 1: once this process execs, tini inherits and reaps
        // it. It only ever talks to the server over the local socket.
        let exe = env::current_exe()
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_else(|_| "/usr/local/bin/postgres-wrapper".to_string());
        if let Err(e) = Command::new(exe)
            .arg(ORPHAN_SLOT_REAPER_ARG)
            .stdin(Stdio::null())
            .spawn()
        {
            warn!("Failed to start the orphan-slot reaper: {e}; member slots stay until the next boot");
        }
    }

    info!("Standalone mode: running the standalone entrypoint (wrapper.sh)");
    let err = Command::new(STANDALONE_ENTRYPOINT[0])
        .args(&STANDALONE_ENTRYPOINT[1..])
        .args(&args)
        .exec();
    Err(anyhow!("Failed to exec the standalone entrypoint: {}", err))
}

/// Whether to pin `wal_level=logical` on the server's command line: the
/// cluster ran with it, the command is the server's own (`postgres ...` or
/// bare flags, what docker-entrypoint turns into the server), and the caller
/// did not choose a level.
fn keeps_logical_wal_level(args: &[String], on_disk: Option<&str>) -> bool {
    let server_command = args
        .first()
        .is_some_and(|a| a == "postgres" || a.starts_with('-'));
    let caller_pinned = args.iter().any(|a| {
        a.starts_with("wal_level=")
            || a.starts_with("--wal-level=")
            || a.starts_with("--wal_level=")
    });
    on_disk == Some("logical") && server_command && !caller_pinned
}

async fn run_init_ssl(certs_only: bool) -> Result<()> {
    let mut cmd = tokio::process::Command::new("bash");
    cmd.arg(INIT_SSL_SCRIPT).env("SSL_DIR", ssl_dir());
    if certs_only {
        cmd.env("INIT_SSL_CERTS_ONLY", "1");
    }
    let status = cmd
        .status()
        .await
        .context("Failed to run init-ssl script")?;

    if status.success() {
        Ok(())
    } else {
        Err(anyhow!("init-ssl script failed"))
    }
}

/// Why the certificate on disk would be issued again, as far as this binary
/// can tell without init-ssl.sh: the label for the renewal telemetry event.
/// init-ssl.sh also re-issues when the certificate does not name the
/// hostnames this member is reached by, which is the remaining case.
/// "key" is a certificate from an earlier image, with an RSA key.
fn ssl_renewal_reason(server_crt: &str) -> &'static str {
    if !Path::new(server_crt).exists() {
        return "missing";
    }
    match is_valid_x509v3_cert(server_crt) {
        Ok(true) => {}
        Ok(false) => return "invalid",
        Err(e) => {
            warn!(error = %e, path = %server_crt, "Failed to validate certificate");
            return "invalid";
        }
    }
    match cert_expires_within(server_crt, 2592000) {
        Ok(false) if !cert_key_is_p384(server_crt).unwrap_or(false) => "key",
        Ok(false) => "names",
        Ok(true) => "expiring",
        Err(e) => {
            warn!(error = %e, path = %server_crt, "Failed to check certificate expiry");
            "expiring"
        }
    }
}

async fn check_and_generate_ssl(telemetry: &Telemetry) -> Result<()> {
    let ssl_dir = ssl_dir();
    let server_crt = format!("{}/server.crt", ssl_dir);

    let reason = ssl_renewal_reason(&server_crt);
    let before = std::fs::read(&server_crt).ok();

    // Every boot: the hostnames this member is reached by can change between
    // boots (a TCP proxy attached or replaced), and init-ssl.sh is what
    // compares them with the certificate.
    run_init_ssl(false).await?;

    if std::fs::read(&server_crt).ok() != before {
        info!(reason, "SSL server certificate issued");
        telemetry.send(TelemetryEvent::SslRenewed {
            node: String::env_or("PATRONI_NAME", "unknown"),
            reason: reason.to_string(),
        });
    }

    Ok(())
}

#[tokio::main]
async fn main() -> Result<()> {
    // exec_standalone starts this binary again beside a standalone server
    // on a volume a cluster left behind.
    if env::args().nth(1).as_deref() == Some(ORPHAN_SLOT_REAPER_ARG) {
        let _guard = init_logging("orphan-slots");
        orphan_slots::reap_after_boot(pgdata(), Telemetry::from_env("postgres-ha")).await;
        return Ok(());
    }

    let _guard = init_logging("postgres-wrapper");

    // One variable decides the mode. Before anything touches the volume or
    // takes a lock: wrapper.sh checks the mount, takes the same locks and
    // applies the same major-upgrade guards itself.
    if !is_patroni_enabled() {
        return exec_standalone();
    }

    let telemetry = Telemetry::from_env("postgres-ha");
    let pgdata = pgdata();
    let data_dir = EXPECTED_VOLUME_MOUNT_PATH;

    // Check if the Railway volume is mounted correctly
    if RailwayEnv::is_railway() {
        let volume_mount_path = RailwayEnv::volume_mount_path().unwrap_or_default();

        if volume_mount_path != EXPECTED_VOLUME_MOUNT_PATH {
            error!(
                expected = EXPECTED_VOLUME_MOUNT_PATH,
                got = %volume_mount_path,
                "Volume mount path mismatch"
            );
            telemetry.send(TelemetryEvent::ComponentError {
                component: "postgres-wrapper".to_string(),
                error: format!(
                    "Volume mounted to {} instead of {}",
                    volume_mount_path, EXPECTED_VOLUME_MOUNT_PATH
                ),
                context: "startup".to_string(),
            });
            std::process::exit(1);
        }
    }

    if !pgdata.starts_with(EXPECTED_VOLUME_MOUNT_PATH) {
        error!(
            expected = EXPECTED_VOLUME_MOUNT_PATH,
            pgdata = %pgdata,
            "PGDATA not in expected volume"
        );
        std::process::exit(1);
    }

    // Shared flock on the SAME lock file upgrade-job.sh takes exclusively for
    // its own run (see major_upgrade::take_volume_upgrade_lock). The fd — like
    // every fd Rust's std opens — is O_CLOEXEC, so this lock does NOT survive
    // an exec; what it buys each mode differs:
    //
    // - Patroni mode execs into patroni-runner below, releasing this lock at
    //   the handoff. That is fine BY DESIGN: the runner re-takes it first
    //   thing in async_main and holds it for the container's lifetime, and a
    //   job that wins the race in the gap makes the runner refuse boot —
    //   fail-stop in the safe direction.
    // - Standalone mode has no second binary: the branch below stays resident
    //   as the lock holder for as long as Postgres runs (it spawns
    //   docker-entrypoint as a CHILD, never execs — see the comment there).
    //
    // Taken before the mode fork, like the version guard below, so a job
    // holding the volume right now refuses BOTH modes with the same message.
    let _upgrade_volume_lock =
        match major_upgrade::take_volume_upgrade_lock(&volume_root(), &pgdata) {
            Ok(lock) => lock,
            Err(reason) => {
                error!("{reason}");
                telemetry.send(TelemetryEvent::MajorUpgradeBootRefused {
                    node: String::env_or("PATRONI_NAME", "unknown"),
                    reason,
                });
                std::process::exit(1);
            }
        };

    // Major-upgrade boot guard, before the mode fork so BOTH modes are
    // covered. Patroni mode re-checks in patroni-runner, but the standalone
    // branch below execs straight into docker-entrypoint, which would initdb
    // an ABSENT data directory — exactly the mid-swap state an in-flight
    // marker describes — and boot the wrong major without it. Fail-stop and
    // loud; a `reseed` marker passes (boot allowed by contract; patroni-runner
    // consumes it, and standalone Postgres refuses a cross-major data dir on
    // its own without touching the files). The image's major comes from the
    // installed server tree (see major_upgrade::image_major), so a stray
    // user-set PG_MAJOR service variable can't refuse a healthy boot.
    let image_major = major_upgrade::image_major();
    if let Some(reason) =
        major_upgrade::boot_refusal_reason(&volume_root(), &pgdata, image_major.as_deref())
    {
        error!("{reason}");
        telemetry.send(TelemetryEvent::MajorUpgradeBootRefused {
            node: String::env_or("PATRONI_NAME", "unknown"),
            reason,
        });
        std::process::exit(1);
    }

    {
        info!("=== Patroni mode enabled ===");

        telemetry.send(TelemetryEvent::ComponentStarted {
            component: "postgres-wrapper".to_string(),
            version: env!("CARGO_PKG_VERSION").to_string(),
        });

        if !Path::new(data_dir).exists() {
            info!("Creating data directory...");
            sudo_command(&["mkdir", "-p", data_dir]).await?;
        }

        info!("Setting data directory ownership...");
        let chown_result = timeout(
            Duration::from_secs(120),
            sudo_command(&["chown", "-R", "postgres:postgres", data_dir]),
        )
        .await;

        match chown_result {
            Ok(Ok(())) => {}
            Ok(Err(e)) => {
                error!(error = %e, "Failed to set ownership");
                std::process::exit(1);
            }
            Err(_) => {
                error!("chown timed out after 120s");
                std::process::exit(1);
            }
        }

        sudo_command(&["chmod", "700", data_dir]).await?;

        // Check for required passwords on fresh installs
        let pg_version_file = format!("{}/PG_VERSION", data_dir);
        if !Path::new(&pg_version_file).exists() {
            if env::var("POSTGRES_PASSWORD").is_err() || env::var("POSTGRES_PASSWORD")?.is_empty() {
                error!("POSTGRES_PASSWORD required for new database");
                std::process::exit(1);
            }
            if env::var("PATRONI_REPLICATION_PASSWORD").is_err()
                || env::var("PATRONI_REPLICATION_PASSWORD")?.is_empty()
            {
                error!("PATRONI_REPLICATION_PASSWORD required for HA mode");
                std::process::exit(1);
            }
        }

        check_and_generate_ssl(&telemetry).await?;

        info!("Starting Patroni runner...");
        let err = Command::new("gosu")
            .args(["postgres", "/usr/local/bin/patroni-runner"])
            .exec();

        Err(anyhow!("Failed to exec patroni-runner: {}", err))
    }
}

/// Refuse to boot standalone over a point-in-time recovery that
/// patroni-runner staged and that has not finished.
///
/// patroni-runner stages PITR by writing `{pgdata}/recovery.signal` plus a
/// managed recovery block in postgresql.auto.conf; Postgres removes the
/// signal only when the replay reaches its target and promotes. If the
/// signal is still present when the service is reverted to standalone, the
/// replay never finished, and its restore_command points at a
/// recovery-source conf only patroni-runner renders: a mid-restore database
/// at best and a boot loop at worst. Which way out is right is the
/// OPERATOR's call, so fail-stop naming the file, never silently delete it.
///
/// A `recovery.signal` WITHOUT patroni-runner's block is a standalone
/// restore in progress, and wrapper.sh finishes it: no refusal.
fn staged_pitr_refusal(pgdata: &str) -> Option<String> {
    let recovery_signal = format!("{pgdata}/recovery.signal");
    if !Path::new(&recovery_signal).exists() {
        return None;
    }
    let auto_conf = std::fs::read_to_string(format!("{pgdata}/postgresql.auto.conf")).ok()?;
    if !auto_conf.contains(PATRONI_STAGED_PITR_MARK) {
        return None;
    }
    Some(format!(
        "{recovery_signal} exists: a point-in-time recovery staged in HA mode has not completed \
         on this volume. Refusing to boot standalone over it. Either (1) re-enable HA \
         (PATRONI_ENABLED=true) and let the PITR replay finish and promote, or (2) if you are \
         certain the recovery should be abandoned, remove {recovery_signal} (and the \
         '# managed by pgbackrest-recovery' block in postgresql.auto.conf) yourself, then \
         redeploy."
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(list: &[&str]) -> Vec<String> {
        list.iter().map(|a| a.to_string()).collect()
    }

    #[test]
    fn logical_wal_level_is_kept_for_the_servers_own_command_only() {
        let server = args(&["postgres", "-p", "5432"]);
        assert!(keeps_logical_wal_level(&server, Some("logical")));
        assert!(keeps_logical_wal_level(
            &args(&["-c", "x=1"]),
            Some("logical")
        ));
        // Not logical on disk, or unknown: nothing to keep.
        assert!(!keeps_logical_wal_level(&server, Some("replica")));
        assert!(!keeps_logical_wal_level(&server, None));
        // The caller chose a level.
        assert!(!keeps_logical_wal_level(
            &args(&["postgres", "-c", "wal_level=replica"]),
            Some("logical")
        ));
        // A start command of the customer's own is not the server's argv.
        assert!(!keeps_logical_wal_level(
            &args(&["/bin/sh", "-c", "exec docker-entrypoint.sh postgres"]),
            Some("logical")
        ));
        assert!(!keeps_logical_wal_level(&[], Some("logical")));
    }

    #[test]
    fn no_recovery_signal_means_no_refusal() {
        let dir = tempfile::tempdir().unwrap();
        // A reverted replica's standby.signal alone must NOT refuse the boot —
        // removing it is the wrapper's intended promotion path.
        std::fs::write(dir.path().join("standby.signal"), "").unwrap();
        std::fs::write(
            dir.path().join("postgresql.auto.conf"),
            "# managed by pgbackrest-recovery (patroni-runner)\n",
        )
        .unwrap();

        assert!(staged_pitr_refusal(dir.path().to_str().unwrap()).is_none());
    }

    #[test]
    fn a_standalone_restore_in_progress_is_not_refused() {
        // recovery.signal without patroni-runner's block: wrapper.sh staged
        // it and finishes it.
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("recovery.signal"), "").unwrap();
        assert!(staged_pitr_refusal(dir.path().to_str().unwrap()).is_none());
        std::fs::write(
            dir.path().join("postgresql.auto.conf"),
            "restore_command = 'pgbackrest --stanza=main archive-get %f \"%p\"'\n",
        )
        .unwrap();
        assert!(staged_pitr_refusal(dir.path().to_str().unwrap()).is_none());
    }

    #[test]
    fn a_recovery_patroni_runner_staged_refuses_and_names_the_file_and_both_ways_out() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("recovery.signal"), "").unwrap();
        std::fs::write(
            dir.path().join("postgresql.auto.conf"),
            "# managed by pgbackrest-recovery (patroni-runner)\nrestore_command = 'x'\n",
        )
        .unwrap();

        let reason = staged_pitr_refusal(dir.path().to_str().unwrap())
            .expect("a recovery patroni-runner staged must refuse the standalone boot");
        assert!(reason.contains("recovery.signal"));
        assert!(reason.contains("PATRONI_ENABLED=true"));
        assert!(reason.contains("remove"));
        // The signal file must survive the refusal — never silently deleted.
        assert!(dir.path().join("recovery.signal").exists());
    }
}
