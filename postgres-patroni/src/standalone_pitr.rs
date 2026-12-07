//! WAL archiving + backups for the image's STANDALONE mode (postgres-wrapper
//! with `PATRONI_ENABLED` unset), as the standalone Postgres image runs them.
//!
//! - [`prepare`], in the root supervisor before Postgres starts: screen the
//!   `WAL_ARCHIVE_*` contract, size the WAL budgets, render
//!   `/etc/pgbackrest/pgbackrest.conf`, resolve the per-cluster repo-path
//!   marker, and switch archiving on in the data directory itself:
//!   `$PGDATA/conf.d/pgbackrest.conf`, included from postgresql.conf by
//!   `include_dir = 'conf.d'`. In the data directory, not on the command
//!   line, so archiving holds whatever the service's start command is, and
//!   a volume moves between this image and postgres-ssl with the same file
//!   in the same place. With `WAL_ARCHIVE_BUCKET` unset, the same step
//!   removes what archiving left behind (that file, the backup state, the
//!   spool), so `archive_mode` goes back to off.
//! - [`initdb_hook`], run by docker-entrypoint right after a standalone
//!   initdb (postgresql.conf does not exist before it): the same file, the
//!   repo-path marker, or the invalid-bucket sentinel.
//! - [`run_sidecar`], in a separate process running as `postgres`: stanza
//!   bootstrap once the server is up and primary, then the backup watcher in
//!   [`WatcherMode::Standalone`]. It is a separate process because the
//!   supervisor reaps with `waitpid(-1)` as PID 1, which would steal the exit
//!   status of every `psql` / `pgbackrest` child the watcher runs.
//!
//! Every step is best-effort: a bad archive setting may cost the service its
//! backups, never its database. Failures are logged and sent as telemetry,
//! and the server boots exactly as it did before.

use crate::patroni::{spawn_backup_watcher_with_mode, WatcherMode};
use crate::wal_archive::{
    bucket_invalid_reason, compute_volume_thresholds, render_pgbackrest_conf,
    spawn_bootstrap_stanza_create, translate_wal_env_to_pgbackrest, wal_archive_enabled,
    ARCHIVE_PUSH_COMMAND,
};
use crate::{pgbackrest::derive_pgbackrest_repo_path, Telemetry, TelemetryEvent};
use std::env;
use std::path::Path;
use std::time::Duration;
use tracing::{info, warn};

/// argv[1] that turns postgres-wrapper into the standalone PITR sidecar.
pub const SIDECAR_ARG: &str = "__standalone-pitr-sidecar";

/// argv[1] the initdb hook script runs postgres-wrapper with.
pub const INITDB_HOOK_ARG: &str = "--standalone-initdb-hook";

/// The archive settings file, relative to PGDATA.
const ARCHIVE_CONF: &str = "conf.d/pgbackrest.conf";

/// The sentinel the admin monitor reads for "PITR enabled but the bucket
/// variable is junk", relative to PGDATA (where the standalone image keeps
/// it).
const INVALID_BUCKET_SENTINEL: &str = ".pgbackrest_invalid_bucket";

/// Set for the initdb hook when the bucket was rejected before initdb, so
/// the hook writes the sentinel into the new data directory.
const INVALID_REASON_ENV: &str = "PGBACKREST_BUCKET_INVALID_REASON";

/// Backup bookkeeping archiving leaves in PGDATA, removed when it is off.
const ARCHIVE_STATE_FILES: [&str; 3] = [
    ".pgbackrest_backup_state",
    ".pgbackrest_gap_pending",
    ".pgbackrest_stanza_create_timeout",
];

/// Outcome of [`prepare`]: whether the supervisor starts the sidecar.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct StandalonePitr {
    /// Start [`run_sidecar`] beside the server.
    pub run_sidecar: bool,
}

/// `archive_timeout` from `POSTGRES_ARCHIVE_TIMEOUT`: an integer with an
/// optional ms/s/min/h/d unit, as postgresql.conf takes it; anything else
/// is 60 (a bad value must not stop the server from reading its config).
pub fn archive_timeout_setting(raw: Option<&str>) -> String {
    let Some(raw) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
        return "60".to_string();
    };
    let digits = raw.trim_end_matches(|c: char| c.is_ascii_alphabetic());
    let unit = &raw[digits.len()..];
    let valid = !digits.is_empty()
        && digits.chars().all(|c| c.is_ascii_digit())
        && ["", "ms", "s", "min", "h", "d"].contains(&unit);
    if valid {
        raw.to_string()
    } else {
        warn!(
            value = raw,
            "pgbackrest: POSTGRES_ARCHIVE_TIMEOUT is not a valid archive_timeout (integer with optional ms/s/min/h/d unit); using 60"
        );
        "60".to_string()
    }
}

/// The body of `$PGDATA/conf.d/pgbackrest.conf`. Same values Patroni mode
/// puts in its postgresql.parameters (see patroni/yaml.rs).
pub fn archive_conf_body(archive_timeout: &str) -> String {
    format!(
        "archive_mode = 'on'\n\
         archive_command = '{ARCHIVE_PUSH_COMMAND}'\n\
         archive_timeout = '{archive_timeout}'\n\
         track_commit_timestamp = 'on'\n"
    )
}

/// Whether postgresql.conf already includes conf.d.
pub fn includes_conf_d(postgresql_conf: &str) -> bool {
    postgresql_conf.lines().any(|line| {
        let line = line.trim();
        let Some(rest) = line.strip_prefix("include_dir") else {
            return false;
        };
        let Some(value) = rest.trim_start().strip_prefix('=') else {
            return false;
        };
        value.trim().trim_matches(['\'', '"']) == "conf.d"
    })
}

/// Normalize a GUC name the way the server does: case-insensitive, and
/// `--archive-mode` style long options map dashes to underscores.
fn normalize_guc(name: &str) -> String {
    name.trim().to_ascii_lowercase().replace('-', "_")
}

/// Every `name=value` setting in a postgres argument list, in order:
/// `-c name=value`, `-cname=value` and `--name=value`.
fn settings_in_args(args: &[String]) -> Vec<(String, String)> {
    let mut out = Vec::new();
    let mut i = 0;
    while i < args.len() {
        let arg = &args[i];
        let setting = if arg == "-c" {
            i += 1;
            args.get(i).map(String::as_str)
        } else {
            arg.strip_prefix("-c").or_else(|| arg.strip_prefix("--"))
        };
        if let Some((name, value)) = setting.and_then(|s| s.split_once('=')) {
            out.push((normalize_guc(name), value.trim().to_string()));
        }
        i += 1;
    }
    out
}

/// Last `wal_level` assignment in a postgresql.conf-format file, if any.
fn wal_level_in_conf(contents: &str) -> Option<String> {
    let mut found = None;
    for line in contents.lines() {
        let line = line.split('#').next().unwrap_or("").trim();
        let Some((name, value)) = line.split_once('=') else {
            continue;
        };
        if normalize_guc(name) == "wal_level" {
            let value = value.trim().trim_matches(['\'', '"']).trim();
            found = Some(value.to_ascii_lowercase());
        }
    }
    found
}

/// The `wal_level` the postmaster will run with, by the server's own
/// precedence: command line over postgresql.auto.conf over postgresql.conf.
/// `None` means none of them sets it (the server default, `replica`).
pub fn effective_wal_level(args: &[String], conf: &str, auto_conf: &str) -> Option<String> {
    settings_in_args(args)
        .into_iter()
        .rev()
        .find(|(name, _)| name == "wal_level")
        .map(|(_, v)| v.trim_matches(['\'', '"']).to_ascii_lowercase())
        .or_else(|| wal_level_in_conf(auto_conf))
        .or_else(|| wal_level_in_conf(conf))
}

fn report(telemetry: &Telemetry, error: String) {
    warn!("standalone PITR: {error}");
    telemetry.send(TelemetryEvent::ComponentError {
        component: "postgres-wrapper".to_string(),
        error: format!("{error}; the database boots without archiving"),
        context: "standalone PITR setup".to_string(),
    });
}

/// File helpers shared with standalone_restore: everything the supervisor
/// (root) writes into PGDATA or /etc/pgbackrest ends up owned by postgres,
/// which runs the server, archive_command and the sidecar.
pub mod files {
    use std::io::Write;
    use std::os::unix::fs::PermissionsExt;
    use std::path::Path;
    use tracing::{info, warn};

    /// Hand a file the supervisor (root) wrote to the `postgres` user, which is
    /// who runs `archive_command`, the sidecar, and the server that reads
    /// conf.d. No-op when not root or the file is absent.
    pub fn chown_to_postgres(path: &str) {
        if !nix::unistd::geteuid().is_root() || !Path::new(path).exists() {
            return;
        }
        let user = match nix::unistd::User::from_name("postgres") {
            Ok(Some(u)) => u,
            _ => {
                warn!(
                    path,
                    "standalone PITR: no postgres user to hand the file to"
                );
                return;
            }
        };
        if let Err(e) =
            std::os::unix::fs::chown(path, Some(user.uid.as_raw()), Some(user.gid.as_raw()))
        {
            warn!(path, error = %e, "standalone PITR: chown to postgres failed");
        }
    }

    pub fn mkdir_for_postgres(path: &str) -> std::io::Result<()> {
        std::fs::create_dir_all(path)?;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o750))?;
        chown_to_postgres(path);
        Ok(())
    }

    /// Write `contents` to `path` through a temporary file and a rename, fsynced:
    /// a snapshot of the volume must see the old file or the new one.
    pub fn write_for_postgres(path: &str, contents: &str, mode: u32) -> std::io::Result<()> {
        let tmp = format!("{path}.tmp");
        {
            let mut f = std::fs::File::create(&tmp)?;
            f.write_all(contents.as_bytes())?;
            f.sync_all()?;
        }
        std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(mode))?;
        chown_to_postgres(&tmp);
        std::fs::rename(&tmp, path)
    }

    /// `chown postgres` + `chmod mode` on a directory that exists.
    pub fn own_dir(path: &str, mode: u32) -> std::io::Result<()> {
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode))?;
        chown_to_postgres(path);
        Ok(())
    }

    /// Append `include_dir = 'conf.d'` to postgresql.conf unless it is
    /// already there; fsynced.
    pub fn ensure_include_conf_d(conf_path: &str) -> std::io::Result<()> {
        let conf = std::fs::read_to_string(conf_path)?;
        if super::includes_conf_d(&conf) {
            return Ok(());
        }
        let mut f = std::fs::OpenOptions::new().append(true).open(conf_path)?;
        let sep = if conf.is_empty() || conf.ends_with('\n') {
            ""
        } else {
            "\n"
        };
        f.write_all(format!("{sep}include_dir = 'conf.d'\n").as_bytes())?;
        f.sync_all()?;
        info!("pgbackrest: enabled include_dir 'conf.d' in postgresql.conf");
        Ok(())
    }
}
use files::{chown_to_postgres, mkdir_for_postgres, write_for_postgres};

/// Switch archiving on in the data directory: `include_dir = 'conf.d'` in
/// postgresql.conf (appended once, fsynced), the settings file, and the
/// spool directory.
pub fn write_archive_conf(pgdata: &str) -> std::io::Result<()> {
    files::ensure_include_conf_d(&format!("{pgdata}/postgresql.conf"))?;
    mkdir_for_postgres(&format!("{pgdata}/conf.d"))?;
    let timeout = archive_timeout_setting(env::var("POSTGRES_ARCHIVE_TIMEOUT").ok().as_deref());
    write_for_postgres(
        &format!("{pgdata}/{ARCHIVE_CONF}"),
        &archive_conf_body(&timeout),
        0o640,
    )?;
    mkdir_for_postgres(&format!("{pgdata}/pgbackrest-spool"))?;
    info!("pgbackrest: wrote {pgdata}/{ARCHIVE_CONF}");
    Ok(())
}

fn write_invalid_bucket_sentinel(pgdata: &str, reason: &str) {
    let path = format!("{pgdata}/{INVALID_BUCKET_SENTINEL}");
    match write_for_postgres(&path, &format!("{reason}\n"), 0o640) {
        Ok(()) => info!(reason, "pgbackrest: wrote invalid-bucket sentinel"),
        Err(e) => {
            warn!(path, error = %e, "pgbackrest: failed to write the invalid-bucket sentinel")
        }
    }
}

fn remove_if_present(path: &str) -> bool {
    match std::fs::remove_file(path) {
        Ok(()) => true,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => false,
        Err(e) => {
            warn!(path, error = %e, "pgbackrest: could not remove a file archiving left behind");
            false
        }
    }
}

/// Archiving is off this boot: remove what it left in the data directory
/// so `archive_mode` goes back to off and a later re-enable starts clean.
/// The pgBackRest config and the spool stay while a restore source is
/// still configured. Files of the operator's own in conf.d are not touched.
pub fn clear_archive_state(pgdata: &str) {
    let mut removed = remove_if_present(&format!("{pgdata}/{ARCHIVE_CONF}"));
    for name in ARCHIVE_STATE_FILES {
        removed |= remove_if_present(&format!("{pgdata}/{name}"));
    }
    let restore_configured = env::var("WAL_RECOVER_FROM_BUCKET")
        .ok()
        .is_some_and(|v| !v.is_empty());
    if !restore_configured {
        removed |= remove_if_present("/etc/pgbackrest/pgbackrest.conf");
        let spool = format!("{pgdata}/pgbackrest-spool");
        if Path::new(&spool).exists() {
            match std::fs::remove_dir_all(&spool) {
                Ok(()) => removed = true,
                Err(e) => warn!(spool, error = %e, "pgbackrest: could not remove the spool"),
            }
        }
    }
    if removed {
        info!("pgbackrest: cleared stale archive/recovery state for the disabled role(s)");
    }
}

/// The repository settings standalone mode adds to pgbackrest.conf's
/// `[global]`, from the translated `PGBACKREST_REPO1_*` variables.
///
/// Patroni mode keeps them in its processes' environment only. Standalone
/// writes them into the file, as the standalone image always has, so
/// `pgbackrest` run from a shell in the container (an operator's
/// `docker exec`, `railway ssh`) reaches the repository with no setup. The
/// file is the container's, not the volume's, and readable by postgres only.
/// `repo1-path` is the configured base path; the per-cluster path is the
/// marker's, which every helper passes itself.
pub fn repo_settings_lines(get: impl Fn(&str) -> Option<String>) -> String {
    let mut out = String::new();
    for (option, var) in [
        ("repo1-s3-bucket", "PGBACKREST_REPO1_S3_BUCKET"),
        ("repo1-s3-key", "PGBACKREST_REPO1_S3_KEY"),
        ("repo1-s3-key-secret", "PGBACKREST_REPO1_S3_KEY_SECRET"),
        ("repo1-s3-region", "PGBACKREST_REPO1_S3_REGION"),
        ("repo1-s3-endpoint", "PGBACKREST_REPO1_S3_ENDPOINT"),
    ] {
        if let Some(v) = get(var).filter(|v| !v.is_empty() && !v.contains(['\n', '\r'])) {
            out.push_str(&format!("{option}={v}\n"));
        }
    }
    let uri_style = get("PGBACKREST_REPO1_S3_URI_STYLE")
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| "path".to_string());
    out.push_str(&format!("repo1-s3-uri-style={uri_style}\n"));
    let base = get("WAL_ARCHIVE_PATH")
        .filter(|v| crate::pgbackrest::repo_path_is_usable(v))
        .unwrap_or_else(|| "/pgbackrest".to_string());
    out.push_str(&format!("repo1-path={base}\n"));
    out
}

/// The connection settings standalone mode adds to the stanza section:
/// pgBackRest connects as the OS user's name (`postgres`) to the `postgres`
/// database unless told otherwise, and a cluster initialised with another
/// `POSTGRES_USER` has no such role. The standalone image has always written
/// both lines, from the same two variables.
pub fn stanza_connection_lines(get: impl Fn(&str) -> Option<String>) -> String {
    let value = |var: &str| common::config::non_empty_or(get(var), "postgres");
    format!(
        "pg1-user={}\npg1-database={}\n",
        value("PGUSER"),
        value("PGDATABASE")
    )
}

fn add_repo_settings(conf_path: &str) -> std::io::Result<()> {
    let conf = std::fs::read_to_string(conf_path)?;
    let lines = repo_settings_lines(|var| env::var(var).ok());
    let mut updated = conf.replacen("repo1-type=s3\n", &format!("repo1-type=s3\n{lines}"), 1);
    // `[main]` is the file's last section, so these land in it.
    if !updated.ends_with('\n') {
        updated.push('\n');
    }
    updated.push_str(&stanza_connection_lines(|var| env::var(var).ok()));
    write_for_postgres(conf_path, &updated, 0o640)
}

/// The repo path's anchor, next to the marker: the identity
/// (`sysid=`, `pg_version=`) of the cluster the marker's path was derived
/// for. The marker is a bare path that wins over derivation on every boot,
/// so it cannot tell when the cluster under it was REPLACED (pg_upgrade
/// initdb's a new cluster: new system identifier, new PG_VERSION); without
/// this, archiving kept pushing into the previous cluster's repository and
/// failed against its archive.info forever. Holds no path on purpose: the
/// marker is the only authority on the active path.
const REPO_ANCHOR: &str = ".pgbackrest_repo_anchor";

/// `(sysid, pg_version)` of the cluster on disk.
fn live_identity(pgdata: &str) -> Option<(String, String)> {
    let sysid = crate::pgbackrest::read_postgres_sysid(pgdata)?;
    let major = std::fs::read_to_string(format!("{pgdata}/PG_VERSION"))
        .ok()?
        .trim()
        .to_string();
    (!sysid.is_empty() && !major.is_empty()).then_some((sysid, major))
}

/// `(sysid, pg_version)` the anchor records, when it records both.
pub fn read_anchor(pgdata: &str) -> Option<(String, String)> {
    let text = std::fs::read_to_string(format!("{pgdata}/{REPO_ANCHOR}")).ok()?;
    let field = |name: &str| {
        text.lines()
            .find_map(|l| l.strip_prefix(&format!("{name}=")))
            .map(|v| v.trim().to_string())
            .filter(|v| !v.is_empty())
    };
    Some((field("sysid")?, field("pg_version")?))
}

fn write_anchor(pgdata: &str, sysid: &str, major: &str) -> std::io::Result<()> {
    write_for_postgres(
        &format!("{pgdata}/{REPO_ANCHOR}"),
        &format!("sysid={sysid}\npg_version={major}\n"),
        0o640,
    )
}

/// Point archiving at the re-identified cluster's own path: a migration
/// gate in the watcher's state (so a crash half-way is finished by the
/// watcher), the marker, the conf's repo1-path; then the async spool's
/// status files and the gap marker of the old path go, and the gate is
/// cleared.
fn reanchor_repo_path(pgdata: &str, current: &str, new: &str) -> std::io::Result<()> {
    let state = format!("{pgdata}/.pgbackrest_backup_state");
    if current != new {
        write_for_postgres(
            &state,
            &format!("archive_migration_pending_new_path={new}\n"),
            0o640,
        )?;
        crate::pgbackrest::write_pgbackrest_repo_path_marker(
            &format!("{pgdata}/.pgbackrest_repo_path"),
            new,
        );
        let conf = "/etc/pgbackrest/pgbackrest.conf";
        if let Ok(text) = std::fs::read_to_string(conf) {
            let updated: Vec<String> = text
                .lines()
                .map(|l| {
                    if l.starts_with("repo1-path=") {
                        format!("repo1-path={new}")
                    } else {
                        l.to_string()
                    }
                })
                .collect();
            if write_for_postgres(conf, &(updated.join("\n") + "\n"), 0o640).is_err() {
                warn!("pgbackrest: could not rewrite repo1-path in {conf} (the marker is authoritative)");
            }
        }
    }
    if let Ok(entries) = std::fs::read_dir(format!("{pgdata}/pgbackrest-spool/archive/main/out")) {
        for entry in entries.flatten() {
            let path = entry.path();
            if matches!(
                path.extension().and_then(|e| e.to_str()),
                Some("ok" | "error")
            ) {
                let _ = std::fs::remove_file(path);
            }
        }
    }
    let _ = std::fs::remove_file(format!("{pgdata}/.pgbackrest_gap_pending"));
    if let Ok(text) = std::fs::read_to_string(&state) {
        let kept: Vec<&str> = text
            .lines()
            .filter(|l| !l.starts_with("archive_migration_pending_new_path="))
            .collect();
        let body = if kept.is_empty() {
            String::new()
        } else {
            kept.join("\n") + "\n"
        };
        if write_for_postgres(&state, &body, 0o640).is_err() {
            warn!(
                "pgbackrest: could not clear the pending-migration gate; the watcher will retry it"
            );
        }
    }
    Ok(())
}

/// On every boot with archiving on: compare the anchor with the cluster on
/// disk. No anchor next to an existing marker (a volume from before
/// anchors): adopt the live identity. A different identity: the cluster
/// was replaced, so move archiving to `<base>/cluster-<new sysid>`, where
/// stanza-create and an immediate full follow; the previous cluster's
/// archive stays untouched.
pub fn reanchor_if_reidentified(pgdata: &str) {
    if !Path::new(&format!("{pgdata}/global/pg_control")).exists() {
        return;
    }
    let marker = format!("{pgdata}/.pgbackrest_repo_path");
    if !Path::new(&marker).exists() {
        return;
    }
    let Some((live_sysid, live_major)) = live_identity(pgdata) else {
        warn!("pgbackrest: could not read the cluster identity; leaving the archive path as-is");
        return;
    };
    let Some((anchor_sysid, anchor_major)) = read_anchor(pgdata) else {
        match write_anchor(pgdata, &live_sysid, &live_major) {
            Ok(()) => info!(
                "pgbackrest: adopted repo-path anchor (sysid={live_sysid}, pg={live_major}) for the existing archive path"
            ),
            Err(_) => warn!(
                "pgbackrest: could not write the repo-path anchor; cluster re-identification stays undetectable until it succeeds"
            ),
        }
        return;
    };
    if anchor_sysid == live_sysid && anchor_major == live_major {
        return;
    }
    let current = std::fs::read_to_string(&marker)
        .unwrap_or_default()
        .trim()
        .to_string();
    let base = env::var("WAL_ARCHIVE_PATH")
        .ok()
        .filter(|v| crate::pgbackrest::repo_path_is_usable(v))
        .unwrap_or_else(|| "/pgbackrest".to_string());
    let new = format!("{}/cluster-{live_sysid}", base.trim_end_matches('/'));
    info!(
        "pgbackrest: cluster re-identified (anchored sysid={anchor_sysid} pg={anchor_major}, on disk sysid={live_sysid} pg={live_major}); re-anchoring archiving from {current} to {new}"
    );
    if reanchor_repo_path(pgdata, &current, &new).is_err() {
        warn!("pgbackrest: re-anchor to {new} did not complete; the backup watcher retries it. Archiving stays degraded until then — the database is starting regardless.");
        return;
    }
    if write_anchor(pgdata, &live_sysid, &live_major).is_err() {
        warn!("pgbackrest: re-anchored to {new} but could not write the anchor; the next boot re-runs this (idempotent)");
        return;
    }
    info!(
        "pgbackrest: re-anchored to {new}; stanza-create and an immediate full backup follow there. The previous cluster's archive is untouched at {current}."
    );
}

/// After deriving a fresh marker: record the identity it was derived for.
fn anchor_fresh_marker(pgdata: &str) {
    if read_anchor(pgdata).is_some() {
        return;
    }
    if let Some((sysid, major)) = live_identity(pgdata) {
        if write_anchor(pgdata, &sysid, &major).is_err() {
            warn!("pgbackrest: could not write the repo-path anchor for cluster {sysid}");
        }
    }
}

/// Screen `WAL_ARCHIVE_BUCKET`. A value that cannot name a bucket turns
/// archiving off for this boot: the `WAL_ARCHIVE_*` variables are unset so
/// nothing downstream uses them, and the sentinel records why. Returns
/// whether archiving can go ahead.
fn screen_bucket(pgdata: &str, volume_root: &str) -> bool {
    let sentinel = format!("{pgdata}/{INVALID_BUCKET_SENTINEL}");
    // Patroni mode keeps its sentinel at the volume root; a reverted
    // cluster's is stale here either way.
    if volume_root.trim_end_matches('/') != pgdata.trim_end_matches('/') {
        remove_if_present(&format!("{volume_root}/{INVALID_BUCKET_SENTINEL}"));
    }
    let Some(val) = env::var("WAL_ARCHIVE_BUCKET")
        .ok()
        .filter(|v| !v.is_empty())
    else {
        remove_if_present(&sentinel);
        return false;
    };
    let allow_uuid = env::var("WAL_ARCHIVE_BUCKET_ALLOW_UUID").ok().as_deref() == Some("1");
    let Some(reason) = bucket_invalid_reason(&val, allow_uuid) else {
        remove_if_present(&sentinel);
        return true;
    };
    if reason == "uuid-shape" {
        warn!(
            "pgbackrest: WAL archiving is off this boot: WAL_ARCHIVE_BUCKET=\"{val}\" doesn't resolve to a bucket name (uuid-shape). Disable and re-enable point-in-time recovery, or contact support. If this UUID really is your bucket's name, set WAL_ARCHIVE_BUCKET_ALLOW_UUID=1 and redeploy."
        );
    } else {
        warn!(
            "pgbackrest: WAL archiving is off this boot: WAL_ARCHIVE_BUCKET=\"{val}\" doesn't resolve to a bucket name ({reason}). Disable and re-enable point-in-time recovery, or contact support."
        );
    }
    // Before initdb the sentinel cannot go into PGDATA (docker-entrypoint
    // skips initdb on a non-empty directory): the initdb hook writes it.
    if Path::new(&format!("{pgdata}/PG_VERSION")).exists() {
        write_invalid_bucket_sentinel(pgdata, reason);
    } else {
        env::set_var(INVALID_REASON_ENV, reason);
    }
    for key in [
        "WAL_ARCHIVE_BUCKET",
        "WAL_ARCHIVE_KEY",
        "WAL_ARCHIVE_SECRET",
        "WAL_ARCHIVE_REGION",
        "WAL_ARCHIVE_ENDPOINT",
    ] {
        env::remove_var(key);
    }
    false
}

/// Standalone archive setup, run by the supervisor before it starts
/// Postgres. `args` is the service's postgres argument list. Never fails:
/// every problem is logged + reported and leaves archiving off.
pub fn prepare(
    pgdata: &str,
    volume_root: &str,
    args: &[String],
    telemetry: &Telemetry,
) -> StandalonePitr {
    let initialized = Path::new(&format!("{pgdata}/PG_VERSION")).exists();
    if !screen_bucket(pgdata, volume_root) || !wal_archive_enabled() {
        if initialized {
            clear_archive_state(pgdata);
        }
        return StandalonePitr::default();
    }

    let read = |name: &str| std::fs::read_to_string(format!("{pgdata}/{name}")).unwrap_or_default();
    if effective_wal_level(
        args,
        &read("postgresql.conf"),
        &read("postgresql.auto.conf"),
    )
    .as_deref()
        == Some("minimal")
    {
        report(
            telemetry,
            "WAL_ARCHIVE_BUCKET is set but wal_level=minimal is in effect, which cannot \
             archive; archiving stays off (set wal_level to replica or logical to enable it)"
                .to_string(),
        );
        if initialized {
            clear_archive_state(pgdata);
        }
        return StandalonePitr::default();
    }

    translate_wal_env_to_pgbackrest();

    // The archive_command wrapper reads WAL_DROP_THRESHOLD_MB from its
    // environment, inherited from here through docker-entrypoint.
    let (wal_drop_mib, queue_max_mib) = compute_volume_thresholds(volume_root);
    if env::var("WAL_DROP_THRESHOLD_MB")
        .ok()
        .filter(|s| !s.is_empty())
        .is_none()
    {
        env::set_var("WAL_DROP_THRESHOLD_MB", wal_drop_mib.to_string());
    }

    if let Err(e) = render_pgbackrest_conf(pgdata, queue_max_mib) {
        report(
            telemetry,
            format!("rendering pgbackrest.conf failed: {e:#}"),
        );
        return StandalonePitr::default();
    }
    if let Err(e) = add_repo_settings("/etc/pgbackrest/pgbackrest.conf") {
        report(
            telemetry,
            format!("writing the repository settings failed: {e}"),
        );
        return StandalonePitr::default();
    }

    // Per-cluster repo path: an existing marker wins (a reverted leader
    // keeps archiving where it always has), otherwise cluster-<sysid>. On a
    // fresh volume pg_control appears only after initdb; the initdb hook
    // writes the marker then.
    if Path::new(&format!("{pgdata}/global/pg_control")).exists() {
        reanchor_if_reidentified(pgdata);
        let repo_path = derive_pgbackrest_repo_path(pgdata);
        anchor_fresh_marker(pgdata);
        chown_to_postgres(&format!("{pgdata}/.pgbackrest_repo_path"));
        env::set_var("PGBACKREST_REPO1_PATH", &repo_path);
        info!(repo_path = %repo_path, "standalone PITR: using per-cluster repo1-path");
    }

    // On a fresh volume postgresql.conf is initdb's to create; the initdb
    // hook writes the archive settings right after it.
    if Path::new(&format!("{pgdata}/postgresql.conf")).exists() {
        if let Err(e) = write_archive_conf(pgdata) {
            report(
                telemetry,
                format!("writing the archive settings failed: {e}"),
            );
            return StandalonePitr::default();
        }
    }

    info!("standalone PITR: archiving enabled for this server");
    StandalonePitr { run_sidecar: true }
}

/// Run by docker-entrypoint (as `postgres`) right after a standalone initdb,
/// through the initdb hook script: the archive settings and the repo-path
/// marker for the new data directory, or the invalid-bucket sentinel when
/// the supervisor rejected the bucket before initdb.
pub fn initdb_hook(pgdata: &str) -> anyhow::Result<()> {
    if !wal_archive_enabled() {
        if let Some(reason) = env::var(INVALID_REASON_ENV).ok().filter(|r| !r.is_empty()) {
            write_invalid_bucket_sentinel(pgdata, &reason);
        }
        return Ok(());
    }
    write_archive_conf(pgdata)?;
    info!("pgbackrest: archive config written to {pgdata}/{ARCHIVE_CONF} during initdb");
    if Path::new(&format!("{pgdata}/global/pg_control")).exists() {
        let repo_path = derive_pgbackrest_repo_path(pgdata);
        anchor_fresh_marker(pgdata);
        info!("pgbackrest: per-cluster repo path = {repo_path}");
    }
    Ok(())
}

/// Body of the sidecar process: stanza bootstrap once the server is up and
/// primary, then the standalone backup watcher. Runs until the container
/// stops; both tasks retry on their own.
pub async fn run_sidecar(pgdata: String) {
    info!("standalone PITR sidecar: starting stanza bootstrap and backup watcher");
    spawn_bootstrap_stanza_create();
    spawn_backup_watcher_with_mode(pgdata, WatcherMode::Standalone);
    loop {
        tokio::time::sleep(Duration::from_secs(3600)).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_stanza_connects_as_the_service_user_and_database() {
        let env = |var: &str| match var {
            "PGUSER" => Some("app".to_string()),
            "PGDATABASE" => Some("railway".to_string()),
            _ => None,
        };
        assert_eq!(
            stanza_connection_lines(env),
            "pg1-user=app\npg1-database=railway\n"
        );
    }

    #[test]
    fn the_stanza_defaults_to_postgres_when_unset_or_empty() {
        assert_eq!(
            stanza_connection_lines(|_| None),
            "pg1-user=postgres\npg1-database=postgres\n"
        );
        assert_eq!(
            stanza_connection_lines(|_| Some(String::new())),
            "pg1-user=postgres\npg1-database=postgres\n"
        );
    }

    #[test]
    fn archive_conf_switches_archiving_on_through_the_shared_wrapper() {
        let body = archive_conf_body("60");
        assert!(body.contains("archive_mode = 'on'\n"));
        assert!(body.contains(&format!("archive_command = '{ARCHIVE_PUSH_COMMAND}'\n")));
        assert!(body.contains("archive_timeout = '60'\n"));
        assert!(body.contains("track_commit_timestamp = 'on'\n"));
    }

    #[test]
    fn archive_timeout_takes_postgres_units_and_falls_back_to_60() {
        for ok in ["60", "120s", "5min", "500ms", "1h", "1d"] {
            assert_eq!(archive_timeout_setting(Some(ok)), ok);
        }
        for bad in ["", "abc", "10 s", "1w", "-5", "s"] {
            assert_eq!(archive_timeout_setting(Some(bad)), "60", "{bad:?}");
        }
        assert_eq!(archive_timeout_setting(None), "60");
    }

    #[test]
    fn include_dir_conf_d_is_recognized_in_its_spellings() {
        assert!(includes_conf_d("include_dir = 'conf.d'\n"));
        assert!(includes_conf_d("x = 1\n  include_dir='conf.d'\n"));
        assert!(includes_conf_d("include_dir = \"conf.d\"\n"));
        assert!(!includes_conf_d("#include_dir = 'conf.d'\n"));
        assert!(!includes_conf_d("include_dir = 'other.d'\n"));
        assert!(!includes_conf_d(""));
    }

    #[test]
    fn write_archive_conf_appends_include_dir_once_and_writes_the_file() {
        let dir = tempfile::tempdir().unwrap();
        let d = dir.path().to_str().unwrap();
        std::fs::write(dir.path().join("postgresql.conf"), "port = 5432").unwrap();
        write_archive_conf(d).unwrap();
        write_archive_conf(d).unwrap();
        let conf = std::fs::read_to_string(dir.path().join("postgresql.conf")).unwrap();
        assert_eq!(conf.matches("include_dir = 'conf.d'").count(), 1);
        assert!(conf.starts_with("port = 5432\ninclude_dir"));
        let archive = std::fs::read_to_string(dir.path().join(ARCHIVE_CONF)).unwrap();
        assert!(archive.contains("archive_mode = 'on'"));
        assert!(dir.path().join("pgbackrest-spool").is_dir());
    }

    #[test]
    fn clearing_archive_state_keeps_the_operators_own_conf_d_files() {
        let dir = tempfile::tempdir().unwrap();
        let d = dir.path().to_str().unwrap();
        std::fs::create_dir_all(dir.path().join("conf.d")).unwrap();
        std::fs::write(dir.path().join(ARCHIVE_CONF), "archive_mode = 'on'\n").unwrap();
        std::fs::write(dir.path().join("conf.d/user.conf"), "# user\n").unwrap();
        for name in ARCHIVE_STATE_FILES {
            std::fs::write(dir.path().join(name), "x").unwrap();
        }
        clear_archive_state(d);
        assert!(!dir.path().join(ARCHIVE_CONF).exists());
        assert!(dir.path().join("conf.d/user.conf").exists());
        for name in ARCHIVE_STATE_FILES {
            assert!(!dir.path().join(name).exists(), "{name}");
        }
    }

    #[test]
    fn repo_settings_carry_the_repository_and_skip_what_is_unset() {
        let vars = |var: &str| {
            match var {
                "PGBACKREST_REPO1_S3_BUCKET" => Some("bkt"),
                "PGBACKREST_REPO1_S3_KEY" => Some("k"),
                "PGBACKREST_REPO1_S3_KEY_SECRET" => Some("s"),
                "PGBACKREST_REPO1_S3_ENDPOINT" => Some("http://minio:9000"),
                "PGBACKREST_REPO1_S3_REGION" => Some(""),
                "WAL_ARCHIVE_PATH" => Some("relative/bad"),
                _ => None,
            }
            .map(str::to_string)
        };
        let lines = repo_settings_lines(vars);
        assert!(lines.contains("repo1-s3-bucket=bkt\n"));
        assert!(lines.contains("repo1-s3-key=k\n"));
        assert!(lines.contains("repo1-s3-key-secret=s\n"));
        assert!(lines.contains("repo1-s3-endpoint=http://minio:9000\n"));
        assert!(!lines.contains("repo1-s3-region"));
        assert!(lines.contains("repo1-s3-uri-style=path\n"));
        assert!(lines.contains("repo1-path=/pgbackrest\n"));
    }

    #[test]
    fn wal_level_precedence_is_command_line_then_auto_conf_then_conf() {
        let args = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert_eq!(
            effective_wal_level(
                &args(&["postgres", "-c", "wal_level=minimal"]),
                "wal_level = replica",
                ""
            ),
            Some("minimal".into())
        );
        assert_eq!(
            effective_wal_level(
                &args(&["postgres"]),
                "wal_level = replica",
                "wal_level = 'minimal'"
            ),
            Some("minimal".into())
        );
        assert_eq!(
            effective_wal_level(&args(&["postgres"]), "wal_level = logical # x", ""),
            Some("logical".into())
        );
        assert_eq!(effective_wal_level(&args(&["postgres"]), "", ""), None);
    }
}
