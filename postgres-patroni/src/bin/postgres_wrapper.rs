//! Wrapper script for Patroni-enabled PostgreSQL startup
//!
//! Validates volume mounts, checks PGDATA configuration, generates SSL certificates
//! if missing or expired, handles permission setup, and decides between Patroni HA
//! mode or standalone PostgreSQL mode based on the PATRONI_ENABLED flag.

use anyhow::{anyhow, Context, Result};
use common::{init_logging, ConfigExt, RailwayEnv, Telemetry, TelemetryEvent};
use nix::sys::signal::{SigHandler, Signal};
use nix::sys::wait::{waitpid, WaitPidFlag, WaitStatus};
use nix::unistd::Pid;
use postgres_patroni::pgbackrest::read_wal_level;
use postgres_patroni::{
    cert_expires_within, cert_key_is_p384, ensure_image_preload_libraries,
    ensure_standalone_max_connections, initdb_started_marker, is_patroni_enabled,
    is_valid_x509v3_cert, major_upgrade, orphan_slots, otel_metrics, pgdata, read_only_credential,
    ssl_dir, standalone_collation, standalone_config_restore, standalone_old_datadir,
    standalone_pitr, standalone_post_upgrade, standalone_restore, sudo_command, volume_lock,
    volume_root, EXPECTED_VOLUME_MOUNT_PATH,
};
use std::env;
use std::io::Write;
use std::os::fd::AsFd;
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicI32, Ordering};
use std::time::{Duration, Instant};
use tokio::time::timeout;
use tracing::{error, info, warn};

const INIT_SSL_SCRIPT: &str = "/docker-entrypoint-initdb.d/init-ssl.sh";

/// Run init-ssl.sh. It is idempotent: it keeps certificates that are right
/// for this boot and re-issues what is not, signing with the CA already on
/// the volume whenever that CA is usable. `certs_only` keeps it away from
/// postgresql.conf (it never touches the file in Patroni mode).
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
    // The standalone supervisor re-runs this binary (as postgres) for the
    // PITR sidecar; see standalone_pitr and spawn_pitr_sidecar below.
    if env::args().nth(1).as_deref() == Some(standalone_pitr::SIDECAR_ARG) {
        let _guard = init_logging("standalone-pitr");
        standalone_pitr::run_sidecar(pgdata()).await;
        return Ok(());
    }
    // docker-entrypoint runs this binary once, as postgres, right after a
    // standalone initdb (postgres-patroni/standalone-initdb-hook.sh).
    if env::args().nth(1).as_deref() == Some(standalone_pitr::INITDB_HOOK_ARG) {
        let _guard = init_logging("standalone-initdb");
        return standalone_pitr::initdb_hook(&pgdata());
    }

    let _guard = init_logging("postgres-wrapper");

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

    let postgres_conf_file = format!("{}/postgresql.conf", pgdata);

    if is_patroni_enabled() {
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
    } else {
        // Signal handlers go in before the lock wait. This process is PID 1,
        // and the kernel drops every signal PID 1 has no handler for: without
        // them a stop request during the wait below (up to five minutes on an
        // overlapping deploy), or during a restore, did nothing until the
        // grace period ran out. Until the server's process exists the
        // handler ends this process; after that it forwards to the server.
        for sig in [
            Signal::SIGTERM,
            Signal::SIGINT,
            Signal::SIGQUIT,
            Signal::SIGHUP,
        ] {
            // SAFETY: handler is async-signal-safe (atomic load, kill, write,
            // _exit).
            unsafe {
                let _ = nix::sys::signal::signal(sig, SigHandler::Handler(standalone_forward));
            }
        }

        // At most one node container runs against this volume at a time.
        // Patroni mode takes this exclusive runtime lock first thing in
        // patroni-runner (the exec above hands off to it); standalone mode
        // has no second binary, so take it HERE and hold it from this
        // resident supervisor for the life of standalone Postgres — the same
        // stay-alive design the shared upgrade lock above documents. Without
        // it, two overlapping containers (a redeploy, or an instance restart
        // during host maintenance) can run two postmasters against one
        // PGDATA: postmaster.pid's pid/shmem interlocks are namespace-local
        // and cannot see the other container's postmaster (see volume_lock's
        // module doc). Taken before anything below mutates PGDATA (ssl
        // re-apply, standby.signal removal). Timeout fails CLOSED — the
        // restart policy retries the boot; an unopenable lock file or the
        // legacy PGDATA-at-the-volume-root first-init layout degrades open
        // inside acquire_volume_runtime_lock itself.
        let _runtime_volume_lock =
            match volume_lock::acquire_volume_runtime_lock(&volume_root(), &pgdata) {
                Ok(lock) => lock,
                Err(e) => {
                    let reason = format!("{e:#}");
                    error!("{reason}");
                    telemetry.send(TelemetryEvent::ComponentError {
                        component: "postgres-wrapper".to_string(),
                        error: reason,
                        context: "standalone runtime volume lock".to_string(),
                    });
                    std::process::exit(1);
                }
            };

        // A postmaster.pid found now is from a container that was killed
        // before the server could remove it: nothing has been started in
        // this container, and the lock just taken means no other container
        // of this image runs on the volume. The server's own check for a
        // stale file is not enough here: it asks whether the recorded PID
        // is alive under its user, and in a new container that number
        // often belongs to a backup process, so the server takes the file
        // for a live postmaster and refuses to start. Only with the lock
        // held: without it another container cannot be ruled out.
        if matches!(
            _runtime_volume_lock,
            volume_lock::VolumeLockOutcome::Held(_)
        ) {
            let pid_file = format!("{pgdata}/postmaster.pid");
            match std::fs::remove_file(&pid_file) {
                Ok(()) => info!(
                    "wrapper: removing stale {pid_file} (no postgres running at container start)"
                ),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => warn!(error = %e, "could not remove the stale {pid_file}"),
            }
        }

        // Standalone Postgres owns PGDATA from here on. A record of an HA
        // bootstrap's initdb describes a directory patroni-runner would
        // discard, so it ends here: whatever this mode puts in PGDATA is data.
        if let Err(e) = std::fs::remove_file(initdb_started_marker(&volume_root())) {
            if e.kind() != std::io::ErrorKind::NotFound {
                let reason = format!("Failed to remove the initdb-started record: {e}");
                error!("{reason}");
                telemetry.send(TelemetryEvent::ComponentError {
                    component: "postgres-wrapper".to_string(),
                    error: reason,
                    context: "standalone boot".to_string(),
                });
                std::process::exit(1);
            }
        }

        // A staged point-in-time recovery must finish under the mode that
        // staged it. Fail-stop BEFORE any conf handling below so a
        // mid-staged-PITR volume is never touched, let alone blind-booted.
        if let Some(reason) = staged_pitr_refusal(&pgdata) {
            error!("{reason}");
            telemetry.send(TelemetryEvent::ComponentError {
                component: "postgres-wrapper".to_string(),
                error: reason,
                context: "standalone boot".to_string(),
            });
            std::process::exit(1);
        }

        // A restored service on an empty volume: pgbackrest restore fills
        // PGDATA from the source's repository before anything below reads
        // it (the certificates step keys on postgresql.conf). A failed
        // restore stops the boot: an initdb in its place would be a new,
        // empty database under the restored service's name.
        if let Err(e) = standalone_restore::restore_if_empty_volume(&pgdata) {
            let reason = format!("{e:#}");
            error!("{reason}");
            telemetry.send(TelemetryEvent::ComponentError {
                component: "postgres-wrapper".to_string(),
                error: reason,
                context: "standalone restore".to_string(),
            });
            std::process::exit(1);
        }

        let ssl_dir = ssl_dir();
        let server_crt = format!("{}/server.crt", ssl_dir);

        // Keep the certificates right for this boot: init-ssl.sh re-issues
        // a server certificate that is expiring, damaged, or does not name
        // the hostnames this service is reached by, and keeps the CA.
        // Certificates only: postgresql.conf is handled just below.
        if Path::new(&server_crt).exists() {
            run_init_ssl(true).await?;
        }

        if Path::new(&postgres_conf_file).exists() && !Path::new(&server_crt).exists() {
            if standalone_restore::restored_here(&pgdata) {
                // The restored postgresql.conf already carries the ssl block;
                // the certificates were not in the backup (they live outside
                // PGDATA).
                info!("Generating SSL certs after restore (cert files were not in pgbackrest backup)...");
                run_init_ssl(true).await?;
            } else {
                info!("Database missing certificate, generating...");
                run_init_ssl(false).await?;
            }
        }

        // Re-apply the ssl settings when the certificate exists but
        // postgresql.conf doesn't reference it. The checks above are keyed on
        // the CERTIFICATE, which lives outside PGDATA and therefore survives
        // anything that replaces the data directory — a major upgrade
        // promotes a freshly initdb'd PGDATA, so postgresql.conf loses
        // `ssl = on` while server.crt is still right there. The result is a
        // database that silently comes back with SSL off, rejecting every
        // sslmode=require client. Keying this on the CONFIG instead self-heals
        // that and any other path that resets postgresql.conf (mirrors
        // postgres-ssl's wrapper.sh fix for the same bug).
        if Path::new(&postgres_conf_file).exists() && Path::new(&server_crt).exists() {
            let has_ssl_directive = std::fs::read_to_string(&postgres_conf_file)
                .map(|contents| postgresql_conf_has_ssl_directive(&contents))
                .unwrap_or(false);

            if !has_ssl_directive {
                info!(
                    "postgresql.conf has no ssl directive but certificates exist, re-applying..."
                );
                let ssl_conf = format!(
                    "ssl = on\nssl_cert_file = '{ssl_dir}/server.crt'\nssl_key_file = '{ssl_dir}/server.key'\nssl_ca_file = '{ssl_dir}/root.crt'\n"
                );
                let append_result = std::fs::OpenOptions::new()
                    .append(true)
                    .open(&postgres_conf_file)
                    .and_then(|mut f| f.write_all(ssl_conf.as_bytes()));
                if let Err(e) = append_result {
                    error!(error = %e, "Failed to re-apply ssl settings to postgresql.conf");
                    std::process::exit(1);
                }
            }
        }

        // max_connections = 500 unless the data directory sets its own.
        if let Err(e) = ensure_standalone_max_connections(&pgdata) {
            warn!(error = %e, "Failed to set max_connections in postgresql.auto.conf");
        }

        // Ensure the image's preload libraries (pg_stat_statements, pgaudit,
        // pg_cron) are configured on volumes initialized before they were
        if let Err(e) = ensure_image_preload_libraries(&pgdata) {
            warn!(error = %e, "Failed to configure the image preload libraries");
        }

        // If this was a replica (standby), promote it to primary for standalone mode.
        // This handles the case where a user downgrades from HA to standalone -
        // the standby.signal file tells PostgreSQL to start as a replica, but
        // without Patroni there's no primary to replicate from.
        let standby_signal = format!("{}/standby.signal", pgdata);
        if Path::new(&standby_signal).exists() {
            info!("Removing standby.signal to promote replica to standalone primary...");
            if let Err(e) = std::fs::remove_file(&standby_signal) {
                error!(error = %e, "Failed to remove standby.signal");
                std::process::exit(1);
            }
        }

        // Client variables a service may carry for its own apps: the
        // server's helpers (stanza-create, the watcher's psql probes) must
        // reach the local server, not wherever these point.
        env::remove_var("PGHOST");
        env::remove_var("PGHOSTADDR");
        env::remove_var("PGPORT");

        let mut args: Vec<String> = env::args().skip(1).collect();

        // HA -> standalone is the reverse of the adoption path in
        // patroni_runner, and it carries the same contract: a cluster that ran
        // `wal_level=logical` must not come back as `replica`. Here the
        // contract is not merely about preserving logical decoding — Postgres
        // REFUSES TO START at all while a logical slot is on disk below
        // `logical` ("logical replication slot ... exists, but wal_level <
        // logical"). A reverted cluster carries exactly those slots until the
        // orphan-slot reaper drops them, and the reaper can only run AFTER
        // startup, so without this the database never comes up to be repaired.
        // A caller that pinned its own wal_level keeps it.
        let caller_pinned_wal_level = args.iter().any(|a| {
            a.starts_with("wal_level=")
                || a.starts_with("--wal-level=")
                || a.starts_with("--wal_level=")
        });
        if !caller_pinned_wal_level && read_wal_level(&pgdata).as_deref() == Some("logical") {
            info!(
                "Data directory carries wal_level=logical; preserving it for standalone PostgreSQL"
            );
            args.push("-c".to_string());
            args.push("wal_level=logical".to_string());
        }

        // pg_cron runs each job over a libpq connection to `cron.host`, by
        // default localhost over TCP with no password. A fresh standalone
        // volume trusts loopback, but one that was a Patroni member keeps the
        // cluster's pg_hba.conf, which asks TCP clients for scram and trusts
        // only the unix socket. The socket works on both, and it is what
        // Patroni mode renders (patroni/yaml.rs).
        if !args.iter().any(|a| a.starts_with("cron.host=")) {
            args.push("-c".to_string());
            args.push("cron.host=/var/run/postgresql".to_string());
        }

        let log_to_stdout = log_to_stdout_requested(env::var("LOG_TO_STDOUT").ok().as_deref());

        // WAL archiving + backups when WAL_ARCHIVE_BUCKET is set: the same
        // pgBackRest stack Patroni mode runs (see standalone_pitr). After the
        // staged-PITR refusal and the standby.signal promotion above, before
        // the server starts. Non-fatal by construction: on any problem it
        // returns no flags and no sidecar, and the boot is today's boot.
        let pitr = standalone_pitr::prepare(&pgdata, &volume_root(), &args, &telemetry);
        // Point-in-time recovery: stage the replay on a restored service,
        // retire it once it promoted, or clear what a restore left when
        // no restore source is configured any more.
        if standalone_restore::clear_recovery_state(&pgdata) {
            info!("pgbackrest: cleared stale archive/recovery state for the disabled role(s)");
        }
        if let Err(e) = standalone_restore::configure_recovery(&pgdata, &volume_root()) {
            let reason = format!("staging the point-in-time recovery failed: {e:#}");
            error!("{reason}");
            telemetry.send(TelemetryEvent::ComponentError {
                component: "postgres-wrapper".to_string(),
                error: reason,
                context: "standalone restore".to_string(),
            });
            std::process::exit(1);
        }

        // A replay boot (recovery.signal staged by a restore): restartpoints
        // reclaim pg_wal at the earliest source checkpoint instead of at
        // whatever cadence the restored configuration sets.
        args.extend(standalone_restore::replay_boot_args(&pgdata));

        info!("Starting standalone PostgreSQL...");

        let mut cmd = Command::new("/usr/local/bin/docker-entrypoint.sh");
        cmd.args(&args);
        // The server and every command it runs (archive_command,
        // restore_command) take the repository from the config files, as on
        // the standalone image: pgbackrest.conf for this service's own
        // repository (archive-push reads the repo path from the marker), the
        // recovery-source conf for a restore. The PGBACKREST_REPO1_*
        // variables exported for the sidecar would override both, since
        // pgBackRest ranks the environment above any config file: a restored
        // service that also archives fetched its replay WAL from its own,
        // empty bucket and never started.
        for (name, _) in env::vars() {
            if name.starts_with("PGBACKREST_REPO1_") {
                cmd.env_remove(&name);
            }
        }

        // LOG_TO_STDOUT moves the SERVER's log stream from stderr to stdout.
        // Postgres writes every level it has, LOG through PANIC, to one
        // stream, and the stream a line arrives on is what a log pipeline
        // reads its severity from: stdout is ingested as info, stderr as
        // error. A database that reports each checkpoint, connection and
        // authentication on stderr fills a severity-filtered log view with
        // lines that are not errors. The service sets the variable; nothing
        // in this repository or the platform does. Only the server's stream
        // moves: this wrapper's own warnings above still arrive as errors.
        if log_to_stdout {
            info!("LOG_TO_STDOUT is set: sending the Postgres server log to stdout");
            match std::io::stdout().as_fd().try_clone_to_owned() {
                Ok(stdout) => {
                    cmd.stderr(Stdio::from(stdout));
                }
                Err(e) => {
                    warn!(error = %e, "could not duplicate stdout; the server log stays on stderr")
                }
            }
        }

        // Spawn docker-entrypoint as a CHILD and stay resident — never exec.
        // The volume-upgrade lock's fd is O_CLOEXEC (std opens every fd that
        // way), so an exec here would release the flock at the moment of
        // handoff and leave the entire life of standalone Postgres
        // unprotected against an upgrade job. Holding it from a process that
        // stays alive is the same design postgres-ssl's wrapper.sh documents
        // ("opened by THIS shell, which stays alive as PID 1 —
        // docker-entrypoint.sh below is a child, not an exec").
        //
        // Staying resident makes this process the container's long-lived
        // PID 1, so it also inherits every orphaned descendant; the
        // waitpid(-1) loop reaps them. Blanket reaping is safe here for the
        // same reason patroni_runner's mini-init argues: this process never
        // runs a subprocess it awaits itself past this point (every earlier
        // one was awaited to completion above), so waitpid(-1) can only ever
        // collect this child, the PITR sidecar below (a std child the loop
        // owns), or orphans. Terminal signals forward raw to the child
        // (async-signal-safe: atomic load + kill), and the child's exit
        // status is propagated as ours.
        let child = cmd
            .spawn()
            .context("Failed to spawn docker-entrypoint.sh")?;
        STANDALONE_CHILD.store(child.id() as i32, Ordering::Relaxed);

        // The data directory a major upgrade replaced stays beside the new
        // one for rollback; remove it once its retention has passed and the
        // upgraded server answers. In-process, like the tasks below.
        tokio::spawn(standalone_old_datadir::reclaim_after_upgrade(
            pgdata.clone(),
            volume_root(),
        ));

        // A reverted HA cluster leaves the members' physical replication
        // slots behind on this (former leader's) data directory, and nothing
        // drops them once Patroni is gone: each pins WAL without bound until
        // the volume fills. Gated on Patroni's own footprint in PGDATA so a
        // standalone that was never HA is not touched; runs beside the server
        // and judges only after a grace window for legitimate consumers to
        // reconnect. In-process over the local socket — no child process, so
        // the waitpid(-1) loop below cannot steal an exit status it awaits.
        // See orphan_slots.rs.
        if orphan_slots::pgdata_was_patroni_managed(&pgdata) {
            tokio::spawn(orphan_slots::reap_after_boot(
                pgdata.clone(),
                telemetry.clone(),
            ));
        }

        // After a major upgrade the planner statistics start empty: rebuild
        // them in stages once the server answers. In-process, as above.
        tokio::spawn(standalone_post_upgrade::analyze_after_upgrade(volume_root()));

        // And its indexes were built by the previous major's collation
        // library: check them, rebuild what depends on a changed collation.
        tokio::spawn(standalone_post_upgrade::reindex_after_upgrade(
            pgdata.clone(),
            volume_root(),
        ));

        // Collation-version repair: rebuild indexes whose collation library
        // changed under this volume, then refresh the recorded versions.
        // In-process for the same reason as the reaper above.
        tokio::spawn(standalone_collation::refresh_after_boot(
            pgdata.clone(),
            volume_root(),
        ));

        // The read-only credential (READONLY_POSTGRES_PASSWORD) follows the service's
        // variables once the server accepts writes. In-process, as above.
        tokio::spawn(read_only_credential::reconcile_after_boot());

        // After a major upgrade the ALTER SYSTEM settings are in a stash
        // beside the data directory: re-apply them one at a time once the
        // server answers. In-process, as above.
        tokio::spawn(standalone_config_restore::restore_config_after_upgrade(
            volume_root(),
        ));

        // Postgres metrics over OTLP, when the service's variables ask for
        // them. In-process, as above.
        otel_metrics::spawn();

        // The PITR sidecar (stanza bootstrap + backup watcher) is a second
        // direct child. The loop below collects it like any orphan and
        // restarts it if it ever exits, so backups resume without a redeploy.
        let mut sidecar = if pitr.run_sidecar {
            spawn_pitr_sidecar(&telemetry)
        } else {
            None
        };

        let child_pid = Pid::from_raw(child.id() as i32);
        // When the sidecar is due back. While one is pending the loop polls
        // instead of blocking: sleeping the delay out here left the server's
        // exit unseen for up to 30 s, so a stop that followed a sidecar
        // death ran that long and started a new sidecar on the way out.
        let mut sidecar_restart_at: Option<Instant> = None;
        loop {
            let flags = sidecar_restart_at.map(|_| WaitPidFlag::WNOHANG);
            match waitpid(Pid::from_raw(-1), flags) {
                Ok(WaitStatus::StillAlive) => {
                    if STANDALONE_STOP_REQUESTED.load(Ordering::Relaxed) {
                        // The server is on its way out; block for its exit.
                        sidecar_restart_at = None;
                    } else if sidecar_restart_at.is_some_and(|at| Instant::now() >= at) {
                        sidecar_restart_at = None;
                        sidecar = spawn_pitr_sidecar(&telemetry);
                    } else {
                        std::thread::sleep(PITR_SIDECAR_RESTART_POLL);
                    }
                }
                Ok(WaitStatus::Exited(pid, code)) if pid == child_pid => {
                    stop_pitr_sidecar(sidecar);
                    std::process::exit(standalone_exit_code(
                        code,
                        STANDALONE_STOP_REQUESTED.load(Ordering::Relaxed),
                    ))
                }
                Ok(WaitStatus::Signaled(pid, sig, _)) if pid == child_pid => {
                    stop_pitr_sidecar(sidecar);
                    std::process::exit(128 + sig as i32)
                }
                Ok(status @ (WaitStatus::Exited(pid, _) | WaitStatus::Signaled(pid, _, _)))
                    if Some(pid) == sidecar =>
                {
                    warn!(
                        ?status,
                        "standalone PITR sidecar exited; restarting it in 30s"
                    );
                    sidecar = None;
                    sidecar_restart_at = Some(Instant::now() + PITR_SIDECAR_RESTART_DELAY);
                }
                // An orphan reaped — the point of standing here.
                Ok(_) => {}
                Err(nix::errno::Errno::EINTR) => {}
                // No children at all: the real child is gone without us
                // seeing its status (should not happen; don't spin on it).
                Err(nix::errno::Errno::ECHILD) => std::process::exit(0),
                Err(e) => {
                    error!("standalone supervisor: waitpid failed: {e}; exiting");
                    std::process::exit(1);
                }
            }
        }
    }
}

const PITR_SIDECAR_RESTART_DELAY: Duration = Duration::from_secs(30);
const PITR_SIDECAR_RESTART_POLL: Duration = Duration::from_millis(200);

/// Start the standalone PITR sidecar: this binary again, as `postgres`, with
/// [`standalone_pitr::SIDECAR_ARG`]. A std (not tokio) child on purpose — the
/// supervisor's `waitpid(-1)` loop owns its exit status. Failure to start is
/// reported and leaves the server running without backups.
fn spawn_pitr_sidecar(telemetry: &Telemetry) -> Option<Pid> {
    let exe = env::current_exe()
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_else(|_| "/usr/local/bin/postgres-wrapper".to_string());
    let mut cmd = if nix::unistd::geteuid().is_root() {
        let mut c = Command::new("gosu");
        c.args(["postgres", exe.as_str()]);
        c
    } else {
        Command::new(&exe)
    };
    cmd.arg(standalone_pitr::SIDECAR_ARG).stdin(Stdio::null());
    match cmd.spawn() {
        Ok(child) => {
            info!(pid = child.id(), "standalone PITR sidecar started");
            Some(Pid::from_raw(child.id() as i32))
        }
        Err(e) => {
            let error =
                format!("failed to start the standalone PITR sidecar: {e}; no backups this boot");
            warn!("{error}");
            telemetry.send(TelemetryEvent::ComponentError {
                component: "postgres-wrapper".to_string(),
                error,
                context: "standalone PITR sidecar".to_string(),
            });
            None
        }
    }
}

/// Stop the sidecar when the server is gone, so it never outlives the
/// supervisor when this is not the container's PID 1.
fn stop_pitr_sidecar(sidecar: Option<Pid>) {
    if let Some(pid) = sidecar {
        let _ = nix::sys::signal::kill(pid, Signal::SIGTERM);
    }
}

/// PID of the spawned docker-entrypoint child, for the standalone
/// supervisor's signal-forwarding handler. Written exactly once, before the
/// handlers are installed. Mirrors patroni_runner's MINI_INIT_CHILD.
static STANDALONE_CHILD: AtomicI32 = AtomicI32::new(0);

/// Set once a TERM or INT reached this supervisor: the platform (or an
/// operator) asked the server to stop. A one-shot latch, like the shell
/// wrapper it replaces: a stop signal that never culminates in a stop still
/// reclassifies a later unasked clean exit as requested. On Railway a stop
/// signal is always followed by container removal, so the latch never
/// coexists with a live server for long.
static STANDALONE_STOP_REQUESTED: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// `LOG_TO_STDOUT`: `true` in any case, or `1`.
fn log_to_stdout_requested(value: Option<&str>) -> bool {
    value.is_some_and(|v| v.eq_ignore_ascii_case("true") || v == "1")
}

/// The container's exit code once the server's process is gone.
///
/// A failure code passes through: it already makes the restart policy act.
/// A clean exit after a stop request is a clean exit. A clean exit nobody
/// asked for (the server shut itself down because something unlinked its
/// postmaster.pid, for one) must not read as success: with exit 0 an
/// ON_FAILURE restart policy leaves the database down forever, so it
/// becomes 1.
fn standalone_exit_code(child_code: i32, stop_requested: bool) -> i32 {
    if child_code != 0 || stop_requested {
        return child_code;
    }
    warn!(
        "postgres exited cleanly but no stop was requested; exiting nonzero so the restart policy can recover the database"
    );
    1
}

extern "C" fn standalone_forward(sig: nix::libc::c_int) {
    if sig == nix::libc::SIGTERM || sig == nix::libc::SIGINT {
        // Async-signal-safe: an atomic store.
        STANDALONE_STOP_REQUESTED.store(true, Ordering::Relaxed);
    }
    let pid = STANDALONE_CHILD.load(Ordering::Relaxed);
    if pid > 0 {
        // Async-signal-safe: raw kill only.
        unsafe { nix::libc::kill(pid, sig) };
    } else if let Some(code) = exit_code_before_server(sig) {
        const MSG: &[u8] = b"postgres-wrapper: stop requested before the server started; exiting\n";
        // Async-signal-safe: write and _exit only.
        unsafe {
            nix::libc::write(2, MSG.as_ptr().cast(), MSG.len());
            nix::libc::_exit(code);
        }
    }
}

/// What a signal does while there is no server process to forward it to
/// (the volume-lock wait, a restore, the certificate step): a stop signal
/// ends this process with the shell's code for it, as the standalone
/// image's wrapper does; a reload request has nothing to reload.
fn exit_code_before_server(sig: nix::libc::c_int) -> Option<i32> {
    match sig {
        nix::libc::SIGTERM | nix::libc::SIGINT | nix::libc::SIGQUIT => Some(128 + sig),
        _ => None,
    }
}

/// Refuse to boot standalone over a mid-staged point-in-time recovery.
///
/// patroni-runner stages PITR by writing `{pgdata}/recovery.signal` plus a
/// managed recovery block in postgresql.auto.conf; Postgres removes the
/// signal only when the replay reaches its target and promotes. If the
/// signal is still present when the service is reverted to standalone, the
/// replay never finished — booting docker-entrypoint over it would start
/// Postgres in archive recovery against half-configured recovery state (the
/// staged restore_command points at a recovery-source conf only
/// patroni-runner renders), a mid-restore database at best and a boot loop
/// at worst. Which way out is right is the OPERATOR's call, not this
/// wrapper's — so fail-stop naming the file, never silently delete it.
///
/// Returns the refusal message when `recovery.signal` exists, `None`
/// otherwise. (`standby.signal` stays wrapper-handled below: removing it is
/// the safe, intended promotion of a reverted replica.)
fn staged_pitr_refusal(pgdata: &str) -> Option<String> {
    let recovery_signal = format!("{pgdata}/recovery.signal");
    if !Path::new(&recovery_signal).exists() {
        return None;
    }
    // A recovery.signal without patroni-runner's managed block is a
    // standalone restore in progress (standalone_restore stages it with its
    // own files), and standalone finishes it.
    let auto_conf =
        std::fs::read_to_string(format!("{pgdata}/postgresql.auto.conf")).unwrap_or_default();
    if !auto_conf.contains(standalone_restore::HA_STAGED_RECOVERY_MARKER) {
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

/// True if `contents` has a top-level `ssl = ...` directive (any whitespace,
/// with or without the `=` spaced out). Deliberately does NOT match
/// `ssl_cert_file` / `ssl_key_file` / `ssl_ca_file` — a promoted, freshly
/// initdb'd postgresql.conf has none of the `ssl_*` lines either, but the
/// discriminating one for "did SSL survive" is the top-level toggle.
fn postgresql_conf_has_ssl_directive(contents: &str) -> bool {
    contents.lines().any(|line| {
        line.trim_start()
            .strip_prefix("ssl")
            .is_some_and(|rest| rest.trim_start().starts_with('='))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_stop_signal_before_the_server_exists_ends_the_process_with_its_code() {
        assert_eq!(exit_code_before_server(nix::libc::SIGTERM), Some(143));
        assert_eq!(exit_code_before_server(nix::libc::SIGINT), Some(130));
        assert_eq!(exit_code_before_server(nix::libc::SIGQUIT), Some(131));
        assert_eq!(exit_code_before_server(nix::libc::SIGHUP), None);
    }

    #[test]
    fn ssl_directive_detected_when_present() {
        assert!(postgresql_conf_has_ssl_directive("ssl = on\nport = 5432"));
    }

    #[test]
    fn ssl_directive_detected_regardless_of_spacing() {
        assert!(postgresql_conf_has_ssl_directive("ssl=on"));
        assert!(postgresql_conf_has_ssl_directive("  ssl   =   on  "));
    }

    #[test]
    fn ssl_directive_absent_on_freshly_initdbd_conf() {
        assert!(!postgresql_conf_has_ssl_directive(
            "port = 5432\nmax_connections = 100\n"
        ));
    }

    #[test]
    fn ssl_cert_file_alone_does_not_count_as_the_toggle() {
        // A config could in principle carry ssl_cert_file/ssl_key_file
        // without the top-level `ssl = on` toggle actually being set —
        // that's not "SSL survived", it's SSL still off with stale paths.
        assert!(!postgresql_conf_has_ssl_directive(
            "ssl_cert_file = '/etc/ssl/server.crt'"
        ));
    }

    #[test]
    fn log_to_stdout_takes_true_in_any_case_or_one() {
        for on in ["true", "TRUE", "True", "1"] {
            assert!(log_to_stdout_requested(Some(on)), "{on}");
        }
        for off in ["", "false", "0", "yes", "on", " true"] {
            assert!(!log_to_stdout_requested(Some(off)), "{off:?}");
        }
        assert!(!log_to_stdout_requested(None));
    }

    #[test]
    fn a_clean_exit_nobody_asked_for_is_a_failure() {
        // Unasked clean exit: nonzero, so the restart policy recovers it.
        assert_eq!(standalone_exit_code(0, false), 1);
        // A requested stop stays a clean exit.
        assert_eq!(standalone_exit_code(0, true), 0);
        // Failure codes pass through either way.
        assert_eq!(standalone_exit_code(137, false), 137);
        assert_eq!(standalone_exit_code(2, true), 2);
    }

    #[test]
    fn no_recovery_signal_means_no_refusal() {
        let dir = std::env::temp_dir().join(format!("pitr_refusal_none_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        // A reverted replica's standby.signal alone must NOT refuse the boot —
        // removing it is the wrapper's intended promotion path.
        std::fs::write(dir.join("standby.signal"), "").unwrap();

        assert!(staged_pitr_refusal(dir.to_str().unwrap()).is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn recovery_signal_refuses_and_names_the_file_and_both_ways_out() {
        let dir = std::env::temp_dir().join(format!("pitr_refusal_some_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("recovery.signal"), "").unwrap();
        // A standalone restore's own recovery.signal is not refused.
        assert!(staged_pitr_refusal(dir.to_str().unwrap()).is_none());
        std::fs::write(
            dir.join("postgresql.auto.conf"),
            "# managed by pgbackrest-recovery (patroni-runner)\nrestore_command = 'x'\n",
        )
        .unwrap();

        let reason = staged_pitr_refusal(dir.to_str().unwrap())
            .expect("a recovery patroni-runner staged must refuse the standalone boot");
        assert!(reason.contains("recovery.signal"));
        assert!(reason.contains("PATRONI_ENABLED=true"));
        assert!(reason.contains("remove"));
        // The signal file must survive the refusal — never silently deleted.
        assert!(dir.join("recovery.signal").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
