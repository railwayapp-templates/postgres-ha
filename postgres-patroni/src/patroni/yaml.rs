//! Patroni YAML configuration generation

use super::Config;
use anyhow::Result;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use tracing::info;

/// Escape a value for interpolation inside a double-quoted YAML scalar.
///
/// The credentials and app-database name rendered into patroni.yml are
/// user-supplied; a `"` or `\` in a password spliced raw into `"{…}"` breaks
/// the YAML (Patroni refuses the whole config) or silently truncates the
/// value. Double-quoted YAML scalars take C-style escapes, so escaping the
/// backslash, the quote, and the line-breaking controls round-trips every
/// such value — `bootstrap::read_credentials` parses the same file back with
/// serde_yaml and sees the original bytes.
fn yaml_escape_double_quoted(s: &str) -> String {
    s.replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace('\n', "\\n")
        .replace('\r', "\\r")
        .replace('\t', "\\t")
}

/// Generate Patroni YAML configuration.
///
/// `wal_level` is the level seeded into `bootstrap.dcs.postgresql.parameters`.
/// Pass `logical` to preserve logical replication on an adopted cluster that
/// was already running it; otherwise `replica` (the HA default). The caller
/// resolves this from the on-disk cluster via `pgbackrest::read_wal_level`.
pub fn generate_patroni_config(config: &Config, wal_level: &str) -> String {
    // Opt-in pgBackRest archiving: adds archive_mode/archive_command/
    // archive_timeout to the cluster's postgresql.parameters when
    // WAL_ARCHIVE_BUCKET is set.
    //
    // archive_mode=on (industry-mainstream Patroni + WAL archiving setting):
    // every node carries the same config, but only the current Patroni
    // leader actually fires archive_command. Standbys hold the pgBackRest
    // binary and config so promotion instantly enables archiving with no
    // config change. Residual failover RPO under `on` is archive_timeout
    // (60s) plus failover-detection time.
    //
    // archive_command points at the never-halt wrapper rather than calling
    // pgbackrest directly. The wrapper measures pg_wal/ on archive failures
    // and drops segments past WAL_DROP_THRESHOLD_MB (default 5GiB, matching
    // pgBackRest's own archive-push-queue-max=5GiB in
    // /etc/pgbackrest/pgbackrest.conf, rendered by patroni-runner) to keep
    // Postgres running; only the two known no-recovery-possible errors
    // (bad creds, deleted bucket) bypass the threshold and drop immediately.
    // PITR window truncates on either path; DB stays up. This is the
    // explicit architectural reason we picked pgBackRest over wal-g.
    // track_commit_timestamp lets pg_last_committed_xact() return the
    // wall-clock time of the last commit. The PITR picker uses that as its
    // upper bound: `recovery_target_time` only matches commit record
    // timestamps, so on an idle DB the archive head keeps ticking with empty
    // WAL while the latest reachable target stays pinned at the last commit.
    // Without this GUC the picker falls back to lastArchivedAt and the user
    // can pick an unreachable target. Mirrors postgres-ssl PRs #52 + #58.
    // restore_command gives every standby an archive fallback: when streaming
    // breaks and the leader has already recycled the WAL a standby needs
    // (post-rewind catch-up, long clone, extended disconnect), recovery pulls
    // the missing segments from the stanza's own S3 archive instead of
    // wedging on "requested WAL segment has already been removed". Patroni
    // moves recovery parameters out of postgresql.parameters into the
    // recovery section it writes for standbys (_adjust_recovery_parameters →
    // build_recovery_params), so this reaches every standby and never the
    // primary. It goes through the archive-get wrapper because repo1-path
    // must be resolved at call time — volume marker first, Patroni DCS on a
    // miss (the marker can go stale on standbys after a leader-side path
    // migration): the env Postgres inherits from Patroni still holds the
    // pre-derivation base path, and pgBackRest prefers env over
    // pgbackrest.conf.
    let pgbackrest_archive_params = if config.wal_archive_bucket.is_some() {
        format!(
            "        archive_mode: \"on\"\n        archive_command: \"/usr/local/bin/pgbackrest-archive-push-wrapper.sh %p\"\n        archive_timeout: {}\n        track_commit_timestamp: \"on\"\n        restore_command: \"/usr/local/bin/pgbackrest-archive-get-wrapper.sh %f %p\"\n",
            config.archive_timeout_secs,
        )
    } else {
        String::new()
    };

    // Re-seed replicas from the S3 archive instead of the live leader:
    // pgbackrest restore downloads the base backup from object storage in
    // parallel and replays archived WAL via restore_command, placing zero
    // read load on the leader's volume. pg_basebackup — a single sequential
    // stream read directly off the leader, competing with production
    // queries for the same disk — stays as the fallback for fresh stanzas
    // (no backup in the catalog yet) and restore failures. The wrapper
    // resolves the per-cluster repo1-path at call time (DCS → volume
    // marker → env default): a wiped volume has neither pg_control nor the
    // marker, and the env Patroni inherited holds only the base path.
    let pgbackrest_replica_method = if config.wal_archive_bucket.is_some() {
        "  create_replica_methods:\n    - pgbackrest\n    - basebackup\n  pgbackrest:\n    command: \"/usr/local/bin/pgbackrest-replica-restore-wrapper.sh\"\n    keep_data: true\n    no_params: true\n".to_string()
    } else {
        String::new()
    };

    // archive_mode and track_commit_timestamp are PGC_POSTMASTER — they can
    // only be applied by restarting PostgreSQL, not via reload. Bootstrap.dcs
    // only seeds DCS on the very first cluster init; on existing clusters,
    // DCS might start empty (etcd reset, timing race with the DCS reconciler,
    // or first-time PITR enable on a running cluster). To guarantee Postgres
    // always starts with these params active — regardless of DCS state — also
    // place them in Patroni's local postgresql.parameters section. DCS takes
    // priority when both are present and agree; if DCS is empty at startup
    // the local value fills the gap and avoids the reload→pending_restart trap.
    // max_slot_wal_keep_size bounds what a lagging member's slot can pin on the
    // leader. It lives in the LOCAL parameters, not bootstrap.dcs: the value is
    // derived from this node's own volume, every member can become leader, and
    // bootstrap.dcs only seeds DCS at cluster genesis — existing clusters (the
    // ones already at risk) would never pick it up. NOTE the flip side: for a
    // non-CMDLINE_OPTIONS parameter like this one, Patroni's local config takes
    // precedence over DCS (`_build_effective_configuration`), so a DCS-side
    // value can never override this line — the supported override is
    // POSTGRES_MAX_SLOT_WAL_KEEP_SIZE, and live re-sizing happens via the
    // slot-recovery watcher's ALTER SYSTEM path (slot_recovery.rs), whose
    // auto.conf entry outranks this rendered value. PGC_SIGHUP, so a reload
    // applies it. See Config::resolve_max_slot_wal_keep_size for the sizing
    // and the failure it prevents.
    let pgbackrest_local_params = if config.wal_archive_bucket.is_some() {
        "    archive_mode: \"on\"\n    track_commit_timestamp: \"on\"\n    restore_command: \"/usr/local/bin/pgbackrest-archive-get-wrapper.sh %f %p\"\n".to_string()
    } else {
        String::new()
    };

    // The image libraries are this member's own setting, never DCS's: a
    // member still on an older image (rolling redeploy, PITR enable, a pinned
    // tag) must not be told to load a library its image lacks. DCS is seeded
    // with pg_stat_statements alone, which every image ships. See preload.rs.
    let member_preload_param = match &config.member_preload_libraries {
        Some(libs) => format!("    shared_preload_libraries: \"{}\"\n", yaml_quote(libs)),
        None => String::new(),
    };

    // pg_cron runs each job over a libpq connection to `cron.host`, by
    // default localhost over TCP, with no password. pg_hba below asks TCP
    // clients for scram and trusts only the unix socket, so the template
    // points cron.host at the socket directory. A member's own setting like
    // the preload list: only an image that ships pg_cron reads it.

    // The key exchange groups are this member's own setting for the same
    // reason: what its OpenSSL can offer is a property of its image.
    let ssl_groups_param = match &config.ssl_groups {
        Some((setting, value)) => format!("    {setting}: \"{}\"\n", yaml_quote(value)),
        None => String::new(),
    };

    // Throttle replica creation so a re-seed can never monopolize the
    // leader's volume: pg_basebackup is a single sequential stream read
    // directly off the live leader, and unthrottled it runs at the volume's
    // throughput ceiling, starving production queries for the entire copy.
    // The 20M default is well under the observed per-volume read ceiling,
    // leaving production the dominant share while a re-seed runs.
    // checkpoint: fast skips the spread-checkpoint wait (up to
    // checkpoint_timeout of apparent hang before the first byte lands).
    // config.basebackup_max_rate is the validated POSTGRES_BASEBACKUP_MAX_RATE
    // override for oversized emergencies, resolved in Config::from_env.
    // REST API credential. `restapi.authentication` both enforces on this
    // member's mutating endpoints and is what Patroni sends to other members;
    // `ctl.authentication` is only sent. A member not yet enforcing therefore
    // still authenticates against peers that already are.
    let restapi_auth_block = match (&config.restapi_auth, config.restapi_auth_enforced) {
        (Some(cred), true) => format!(
            "  authentication:\n    username: \"{}\"\n    password: \"{}\"\n",
            yaml_quote(&cred.username),
            yaml_quote(&cred.password)
        ),
        _ => String::new(),
    };
    let ctl_block = match (&config.restapi_auth, config.restapi_auth_enforced) {
        (Some(cred), false) => format!(
            "ctl:\n  authentication:\n    username: \"{}\"\n    password: \"{}\"\n\n",
            yaml_quote(&cred.username),
            yaml_quote(&cred.password)
        ),
        _ => String::new(),
    };
    // etcd credential: ignored by an etcd cluster without authentication,
    // required by one with it, so it is always emitted when known.
    let etcd_auth_block = match &config.etcd_auth {
        Some(cred) => format!(
            "  username: \"{}\"\n  password: \"{}\"\n",
            yaml_quote(&cred.username),
            yaml_quote(&cred.password)
        ),
        None => String::new(),
    };

    format!(
        r#"scope: {scope}
name: {name}

restapi:
  listen: ":::8008"
  connect_address: "{restapi_connect_address}"
{restapi_auth_block}
{ctl_block}etcd3:
  hosts: {etcd_hosts}
{etcd_auth_block}
bootstrap:
  dcs:
    ttl: {ttl}
    loop_wait: {loop_wait}
    retry_timeout: {retry_timeout}
    maximum_lag_on_failover: 1048576
    failsafe_mode: {failsafe_mode}
    synchronous_mode: {synchronous_mode}
    postgresql:
      use_pg_rewind: true
      use_slots: true
      remove_data_directory_on_rewind_failure: true
      remove_data_directory_on_diverged_timelines: true
      parameters:
        wal_level: {wal_level}
        hot_standby: "on"
        max_wal_senders: 10
        max_replication_slots: 10
        max_connections: 500
        password_encryption: scram-sha-256
        shared_preload_libraries: pg_stat_statements
{pgbackrest_archive_params}
  initdb:
    - encoding: UTF8
    - data-checksums
    - username: {superuser}

  pg_hba:
    - local all all trust
    - hostssl replication {repl_user} 0.0.0.0/0 scram-sha-256
    - hostssl replication {repl_user} ::/0 scram-sha-256
    - hostssl all all 0.0.0.0/0 scram-sha-256
    - hostssl all all ::/0 scram-sha-256
    - host replication {repl_user} 0.0.0.0/0 scram-sha-256
    - host replication {repl_user} ::/0 scram-sha-256
    - host all all 0.0.0.0/0 scram-sha-256
    - host all all ::/0 scram-sha-256

  post_bootstrap: /usr/local/bin/post-bootstrap

postgresql:
  listen: "*:5432"
  connect_address: {connect_address}:5432
  data_dir: {data_dir}
{pgbackrest_replica_method}  basebackup:
    max-rate: {basebackup_max_rate}
    checkpoint: fast
  pgpass: /tmp/pgpass
  bin_name:
    initdb: /usr/local/bin/patroni-initdb
  callbacks:
    on_role_change: /usr/local/bin/on-role-change
  authentication:
    replication:
      username: "{repl_user_dq}"
      password: "{repl_pass_dq}"
    superuser:
      username: "{superuser_dq}"
      password: "{superuser_pass_dq}"
    rewind:
      username: "{superuser_dq}"
      password: "{superuser_pass_dq}"
  app_user:
    username: "{app_user_dq}"
    password: "{app_pass_dq}"
    database: "{app_db_dq}"
  parameters:
    unix_socket_directories: /var/run/postgresql
    cron.host: /var/run/postgresql
    ssl: "on"
    ssl_cert_file: "{certs_dir}/server.crt"
    ssl_key_file: "{certs_dir}/server.key"
    ssl_ca_file: "{certs_dir}/root.crt"
{ssl_groups_param}    max_slot_wal_keep_size: {max_slot_wal_keep_size}
{pgbackrest_local_params}{member_preload_param}"#,
        scope = config.scope,
        name = config.name,
        connect_address = config.connect_address,
        restapi_connect_address = config.restapi_connect_address,
        etcd_hosts = config.etcd_hosts,
        ttl = config.ttl,
        loop_wait = config.loop_wait,
        retry_timeout = config.retry_timeout,
        // Raw occurrences (initdb username, pg_hba lines) are unquoted YAML
        // scalars / hba tokens with their own syntax; the `_dq` variants are
        // the ones rendered inside "…" and carry the double-quote escaping.
        superuser = config.superuser,
        repl_user = config.repl_user,
        superuser_dq = yaml_escape_double_quoted(&config.superuser),
        superuser_pass_dq = yaml_escape_double_quoted(&config.superuser_pass),
        repl_user_dq = yaml_escape_double_quoted(&config.repl_user),
        repl_pass_dq = yaml_escape_double_quoted(&config.repl_pass),
        app_user_dq = yaml_escape_double_quoted(&config.app_user),
        app_pass_dq = yaml_escape_double_quoted(&config.app_pass),
        app_db_dq = yaml_escape_double_quoted(&config.app_db),
        data_dir = config.data_dir,
        certs_dir = config.certs_dir,
        synchronous_mode = config.synchronous_mode,
        failsafe_mode = config.failsafe_mode,
        basebackup_max_rate = config.basebackup_max_rate,
        max_slot_wal_keep_size = config.max_slot_wal_keep_size,
        pgbackrest_archive_params = pgbackrest_archive_params,
        pgbackrest_local_params = pgbackrest_local_params,
        member_preload_param = member_preload_param,
        ssl_groups_param = ssl_groups_param,
        restapi_auth_block = restapi_auth_block,
        ctl_block = ctl_block,
        etcd_auth_block = etcd_auth_block,
    )
}

/// Escape a value for a double-quoted YAML scalar.
fn yaml_quote(v: &str) -> String {
    v.replace('\\', "\\\\").replace('"', "\\\"")
}

/// Ensure pg_hba.conf allows `config.repl_user` to make a physical
/// replication connection from ANY node address, regardless of how this
/// data directory came to exist.
///
/// Runs on EVERY boot of every node — not just a node adopting a pre-existing
/// vanilla Postgres data directory. pg_hba.conf lives on the volume, not the
/// image, so a rule written once (at `initdb`, or by an earlier version of
/// this function gated to the adoption path) is never revisited again on its
/// own: a replica clones it byte-for-byte via `pg_basebackup`, and nothing
/// else in the wrapper ever edits it after that. On a cluster whose members
/// get replaced over its lifetime — a redeploy, a self-heal reclone, a
/// failover promoting a node that was never the one adoption/bootstrap ran
/// on — the CURRENT leader is whichever member happens to be enforcing
/// connections right now, and that member's on-disk file may predate this
/// rule, or may carry an even OLDER, narrower one (e.g. a fixed peer IP or
/// CIDR that Railway's private network — dynamic per-container-boot address
/// — has long since moved past). Self-heal that only fires "if adopting"
/// leaves every such cluster to rot the moment the fix-carrying node stops
/// being the one that matters.
///
/// Observed 2026-09-11 on a customer cluster whose replicas had been unable
/// to (re)join the leader for 2+ days: both non-leader members retried
/// `pg_basebackup` every ~5s, wiping their empty data directory each time,
/// while the LEADER's own postgres log recorded, continuously,
/// `FATAL: no pg_hba.conf entry for replication connection from host
/// "<railway-private-ipv6>", user "postgres"` (both SSL and plaintext) — for
/// a `repl_user` confirmed identical to what the leader itself was
/// configured with. The leader was never the node the adoption/bootstrap
/// path had patched.
///
/// Idempotency is keyed on the WIDE-OPEN form specifically
/// (`replication {repl_user} 0.0.0.0/0` / `::/0`), not merely on any
/// occurrence of `replication {repl_user}` — a substring match on the
/// user name alone is satisfied by a narrower, stale rule (a specific old
/// peer address) just as easily as by the wide one, and would then skip
/// ever widening it. New entries are prepended (see below), so even when an
/// old narrower rule for the same user is already present further down the
/// file, the fresh wildcard lines are matched FIRST by pg_hba's own
/// first-match-wins semantics and the connection succeeds regardless of
/// what stale rule follows.
pub fn update_pg_hba_for_replication(config: &Config) -> Result<()> {
    let pg_hba_path = format!("{}/pg_hba.conf", config.data_dir);

    // Nothing to patch before the first initdb has run.
    if !Path::new(&pg_hba_path).exists() {
        return Ok(());
    }

    info!(user = %config.repl_user, "Checking pg_hba.conf for wide-open replication access");

    let content = fs::read_to_string(&pg_hba_path)?;

    let has_wildcard = |cidr: &str| {
        content.contains(&format!("replication {} {cidr}", config.repl_user))
            || content.contains(&format!("replication\t{}\t{cidr}", config.repl_user))
    };
    if has_wildcard("0.0.0.0/0") && has_wildcard("::/0") {
        info!("Wide-open replication entries already exist");
        return Ok(());
    }

    info!("Adding wide-open replication entries to pg_hba.conf");

    let new_entries = format!(
        r#"# Replication entries for {}
hostssl replication {} 0.0.0.0/0 scram-sha-256
hostssl replication {} ::/0 scram-sha-256
host replication {} 0.0.0.0/0 scram-sha-256
host replication {} ::/0 scram-sha-256

"#,
        config.repl_user, config.repl_user, config.repl_user, config.repl_user, config.repl_user
    );

    let new_content = format!("{}{}", new_entries, content);
    fs::write(&pg_hba_path, new_content)?;
    fs::set_permissions(&pg_hba_path, std::fs::Permissions::from_mode(0o600))?;

    info!("pg_hba.conf updated");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::patroni::RestapiAddressSource;

    fn test_config(wal_archive_bucket: Option<&str>) -> Config {
        Config {
            scope: "test-scope".into(),
            name: "test-node".into(),
            connect_address: "test-node".into(),
            restapi_connect_address: "[fd12:8fe4:c66b:1:3000:43:ed49:ddbf]:8008".into(),
            restapi_address_source: RestapiAddressSource::ContainerInterface,
            etcd_hosts: "etcd-1:2379".into(),
            etcd_auth: None,
            restapi_auth: None,
            restapi_auth_enforced: false,
            superuser: "postgres".into(),
            superuser_pass: "pw".into(),
            repl_user: "repl".into(),
            repl_pass: "pw".into(),
            app_user: "app".into(),
            app_pass: "pw".into(),
            app_db: "app".into(),
            data_dir: "/var/lib/postgresql/data/pgdata".into(),
            certs_dir: "/certs".into(),
            ttl: "30".into(),
            loop_wait: "10".into(),
            retry_timeout: "10".into(),
            health_check_interval: 5,
            health_check_timeout: 3,
            max_failures: 3,
            startup_grace_period: 30,
            max_startup_timeout: 1800,
            adopt_existing_data: false,
            wait_for_leader: false,
            synchronous_mode: false,
            failsafe_mode: true,
            member_preload_libraries: None,
            ssl_groups: None,
            wal_archive_bucket: wal_archive_bucket.map(String::from),
            wal_recover_from_bucket: None,
            pitr_target_time: None,
            pitr_target_xid: None,
            archive_timeout_secs: 60,
            basebackup_max_rate: "20M".into(),
            max_slot_wal_keep_size: "512000MB".into(),
        }
    }

    fn test_config_with_timeout(
        wal_archive_bucket: Option<&str>,
        archive_timeout_secs: i64,
    ) -> Config {
        Config {
            archive_timeout_secs,
            ..test_config(wal_archive_bucket)
        }
    }

    #[test]
    fn the_image_preload_list_is_a_local_parameter_and_dcs_is_seeded_with_what_every_image_ships() {
        let parse = |cfg: &Config| -> serde_yaml::Value {
            serde_yaml::from_str(&generate_patroni_config(cfg, "replica"))
                .expect("rendered patroni.yml must stay parseable")
        };
        let parsed = parse(&Config {
            member_preload_libraries: Some(
                "auto_explain,pg_stat_statements,pgaudit,pg_cron".into(),
            ),
            ..test_config(Some("bucket"))
        });
        assert_eq!(
            parsed["postgresql"]["parameters"]["shared_preload_libraries"].as_str(),
            Some("auto_explain,pg_stat_statements,pgaudit,pg_cron")
        );
        // pg_cron's jobs connect where pg_hba trusts them: the unix socket.
        assert_eq!(
            parsed["postgresql"]["parameters"]["cron.host"].as_str(),
            parsed["postgresql"]["parameters"]["unix_socket_directories"].as_str()
        );
        assert!(generate_patroni_config(&test_config(None), "replica")
            .contains("    - local all all trust\n"));
        // An older image reading this DCS value must find every library in it.
        assert_eq!(
            parsed["bootstrap"]["dcs"]["postgresql"]["parameters"]["shared_preload_libraries"]
                .as_str(),
            Some("pg_stat_statements")
        );
        assert_eq!(
            parsed["postgresql"]["parameters"]["archive_mode"].as_str(),
            Some("on"),
            "the archive local params still render next to it"
        );

        let unresolved = parse(&test_config(None));
        assert!(unresolved["postgresql"]["parameters"]["shared_preload_libraries"].is_null());
    }

    #[test]
    fn ssl_groups_is_a_local_parameter_only_when_the_member_has_a_list() {
        let mut config = test_config(None);
        let without = generate_patroni_config(&config, "replica");
        assert!(!without.contains("ssl_groups"), "{without}");

        config.ssl_groups = Some(("ssl_groups", crate::DEFAULT_SSL_GROUPS.into()));
        let with = generate_patroni_config(&config, "replica");
        let local = with.split("\npostgresql:\n").nth(1).expect("local section");
        assert!(
            local.contains(&format!(
                "    ssl_groups: \"{}\"\n",
                crate::DEFAULT_SSL_GROUPS
            )),
            "{local}"
        );
        // Never through DCS: a member on an older image must not be handed it.
        let dcs = with.split("\npostgresql:\n").next().unwrap();
        assert!(!dcs.contains("ssl_groups"), "{dcs}");
        let parsed: serde_yaml::Value = serde_yaml::from_str(&with).expect("valid yaml");
        assert_eq!(
            parsed["postgresql"]["parameters"]["ssl_groups"].as_str(),
            Some(crate::DEFAULT_SSL_GROUPS)
        );

        // An older member's single curve renders as ssl_ecdh_curve.
        config.ssl_groups = Some(("ssl_ecdh_curve", "secp384r1".into()));
        let with = generate_patroni_config(&config, "replica");
        let parsed: serde_yaml::Value = serde_yaml::from_str(&with).expect("valid yaml");
        assert_eq!(
            parsed["postgresql"]["parameters"]["ssl_ecdh_curve"].as_str(),
            Some("secp384r1")
        );
        assert!(!with.contains("ssl_groups"), "{with}");
    }

    #[test]
    fn restapi_advertises_the_container_ipv6_while_postgresql_keeps_the_domain() {
        let yaml = generate_patroni_config(&test_config(None), "replica");
        // The api_url other members dial for switchover/failover checks is the
        // address literal (nothing for Patroni's 600 s resolver cache to go
        // stale on) ...
        assert!(
            yaml.contains("restapi:\n  listen: \":::8008\"\n  connect_address: \"[fd12:8fe4:c66b:1:3000:43:ed49:ddbf]:8008\"\n"),
            "restapi block:\n{yaml}"
        );
        // ... while replication keeps dialing the private domain through libpq.
        assert!(
            yaml.contains("postgresql:\n  listen: \"*:5432\"\n  connect_address: test-node:5432\n"),
            "postgresql block:\n{yaml}"
        );
        // A bracketed IPv6 literal starts with `[`, which bare YAML reads as a
        // flow sequence: the value must stay quoted so Patroni parses the file
        // and gets the literal back verbatim.
        let parsed: serde_yaml::Value =
            serde_yaml::from_str(&yaml).expect("rendered patroni.yml must stay parseable");
        assert_eq!(
            parsed["restapi"]["connect_address"].as_str(),
            Some("[fd12:8fe4:c66b:1:3000:43:ed49:ddbf]:8008")
        );
        assert_eq!(
            parsed["postgresql"]["connect_address"].as_str(),
            Some("test-node:5432")
        );
    }

    #[test]
    fn restore_command_is_independent_of_archive_timeout_value() {
        // restore_command is a fixed wrapper invocation with no interpolated
        // fields — unlike archive_command's archive_timeout, a custom
        // POSTGRES_ARCHIVE_TIMEOUT must not change its rendered line, and
        // both occurrences (bootstrap DCS + local params) must stay
        // byte-identical to each other regardless of the timeout value.
        for timeout in [60, 120, 5] {
            let yaml = generate_patroni_config(
                &test_config_with_timeout(Some("bucket"), timeout),
                "replica",
            );
            let expected =
                "restore_command: \"/usr/local/bin/pgbackrest-archive-get-wrapper.sh %f %p\"\n";
            let occurrences = yaml.matches(expected).count();
            assert_eq!(
                occurrences, 2,
                "expected exactly 2 identical restore_command lines (bootstrap DCS + local) at timeout={timeout}, found {occurrences}"
            );
            // The archive_timeout line right next to it DOES vary with the value.
            assert!(yaml.contains(&format!("archive_timeout: {timeout}\n")));
        }
    }

    #[test]
    fn max_slot_wal_keep_size_renders_locally_and_regardless_of_archiving() {
        // Local parameters, NOT bootstrap.dcs: the cap is derived from this
        // node's own volume and must reach clusters that already bootstrapped
        // (exactly the ones at risk), which bootstrap.dcs never would.
        for bucket in [Some("bucket"), None] {
            let yaml = generate_patroni_config(&test_config(bucket), "replica");
            let occurrences = yaml.matches("max_slot_wal_keep_size: 512000MB").count();
            assert_eq!(
                occurrences, 1,
                "expected exactly 1 local max_slot_wal_keep_size line (archiving={bucket:?}), found {occurrences}"
            );
        }

        // It must sit under the local `postgresql:` section, after the ssl
        // params — not inside bootstrap.dcs.
        let yaml = generate_patroni_config(&test_config(None), "replica");
        let bootstrap_end = yaml
            .find("postgresql:\n  listen:")
            .expect("local postgresql section");
        let cap_at = yaml.find("max_slot_wal_keep_size:").expect("cap rendered");
        assert!(
            cap_at > bootstrap_end,
            "max_slot_wal_keep_size must render in the local section, not bootstrap.dcs"
        );
    }

    #[test]
    fn archiving_enabled_seeds_replica_method_and_restore_command() {
        let yaml = generate_patroni_config(&test_config(Some("bucket")), "replica");

        // Replica re-seed method ahead of basebackup, via the call-time
        // repo-path-resolving wrapper.
        assert!(yaml.contains("  create_replica_methods:\n    - pgbackrest\n    - basebackup\n"));
        assert!(yaml.contains("command: \"/usr/local/bin/pgbackrest-replica-restore-wrapper.sh\""));
        assert!(yaml.contains("keep_data: true"));
        assert!(yaml.contains("no_params: true"));

        // Archive fallback for standbys, in both bootstrap DCS seed (8-space
        // indent) and local postgresql.parameters (4-space indent).
        assert!(yaml.contains(
            "        restore_command: \"/usr/local/bin/pgbackrest-archive-get-wrapper.sh %f %p\"\n"
        ));
        assert!(yaml.contains(
            "    restore_command: \"/usr/local/bin/pgbackrest-archive-get-wrapper.sh %f %p\"\n"
        ));
    }

    #[test]
    fn archiving_disabled_omits_replica_method_and_restore_command() {
        let yaml = generate_patroni_config(&test_config(None), "replica");

        assert!(!yaml.contains("create_replica_methods"));
        assert!(!yaml.contains("restore_command"));
        assert!(!yaml.contains("pgbackrest"));
        // The interpolation site must still render valid YAML: with no
        // replica-method block, data_dir is directly followed by the
        // basebackup throttle options.
        assert!(yaml.contains("  data_dir: /var/lib/postgresql/data/pgdata\n  basebackup:"));
    }

    #[test]
    fn replica_method_block_renders_between_data_dir_and_basebackup_options() {
        let yaml = generate_patroni_config(&test_config(Some("bucket")), "replica");
        assert!(
            yaml.contains("  data_dir: /var/lib/postgresql/data/pgdata\n  create_replica_methods:")
        );
        assert!(yaml.contains("    no_params: true\n  basebackup:"));
    }

    #[test]
    fn basebackup_is_throttled_with_and_without_archiving() {
        // No data_dir adjacency here: with archiving enabled the
        // replica-method block sits between data_dir and this options
        // block. The throttle itself must render either way.
        for cfg in [test_config(Some("bucket")), test_config(None)] {
            let yaml = generate_patroni_config(&cfg, "replica");
            assert!(yaml.contains(
                "  basebackup:\n    max-rate: 20M\n    checkpoint: fast\n  pgpass: /tmp/pgpass\n"
            ));
        }
    }

    #[test]
    fn basebackup_max_rate_renders_from_config() {
        let mut cfg = test_config(None);
        cfg.basebackup_max_rate = "64M".into();
        let yaml = generate_patroni_config(&cfg, "replica");
        assert!(yaml.contains("  basebackup:\n    max-rate: 64M\n    checkpoint: fast\n"));
    }

    #[test]
    fn patroni_runs_initdb_through_the_launcher_that_records_it() {
        let yaml = generate_patroni_config(&test_config(None), "replica");
        let doc: serde_yaml::Value = serde_yaml::from_str(&yaml).unwrap();
        assert_eq!(
            doc["postgresql"]["bin_name"]["initdb"].as_str(),
            Some("/usr/local/bin/patroni-initdb")
        );
    }

    #[test]
    fn yaml_escape_handles_quotes_backslashes_and_controls() {
        assert_eq!(yaml_escape_double_quoted("plain"), "plain");
        assert_eq!(yaml_escape_double_quoted("pa\"ss"), "pa\\\"ss");
        assert_eq!(yaml_escape_double_quoted(r"back\slash"), r"back\\slash");
        // Backslash escaped first, so an already-escaped-looking input
        // doesn't collapse: \" becomes \\\" (literal backslash + quote).
        assert_eq!(yaml_escape_double_quoted("a\\\"b"), "a\\\\\\\"b");
        assert_eq!(yaml_escape_double_quoted("li\nne"), "li\\nne");
        assert_eq!(yaml_escape_double_quoted("ta\tb\rcr"), "ta\\tb\\rcr");
    }

    #[test]
    fn hostile_credentials_round_trip_through_the_rendered_yaml() {
        // The exact failure mode being fixed: a password with a `"` or `\`
        // spliced raw into the double-quoted scalar broke patroni.yml (or
        // truncated the value). The rendered YAML must parse, and
        // serde_yaml — the same parser bootstrap::read_credentials uses on
        // this very file — must hand back the original bytes.
        let mut cfg = test_config(Some("bucket"));
        cfg.superuser_pass = r#"su"per\pass"#.into();
        cfg.repl_pass = r#"re"pl\\pass'"#.into();
        cfg.app_user = r#"app"user"#.into();
        cfg.app_pass = "app\\pass\"with$all'of\\\"it".into();
        cfg.app_db = r#"my"db"#.into();

        let yaml = generate_patroni_config(&cfg, "replica");
        let parsed: serde_yaml::Value =
            serde_yaml::from_str(&yaml).expect("rendered patroni.yml must stay parseable");

        let get = |path: &[&str]| -> String {
            let mut v = &parsed;
            for key in path {
                v = v.get(key).unwrap_or_else(|| panic!("missing key {key}"));
            }
            v.as_str().expect("scalar").to_string()
        };
        assert_eq!(
            get(&["postgresql", "authentication", "superuser", "password"]),
            cfg.superuser_pass
        );
        assert_eq!(
            get(&["postgresql", "authentication", "rewind", "password"]),
            cfg.superuser_pass
        );
        assert_eq!(
            get(&["postgresql", "authentication", "replication", "password"]),
            cfg.repl_pass
        );
        assert_eq!(get(&["postgresql", "app_user", "username"]), cfg.app_user);
        assert_eq!(get(&["postgresql", "app_user", "password"]), cfg.app_pass);
        assert_eq!(get(&["postgresql", "app_user", "database"]), cfg.app_db);
    }

    fn cred(u: &str, p: &str) -> crate::patroni::Credential {
        crate::patroni::Credential {
            username: u.into(),
            password: p.into(),
        }
    }

    #[test]
    fn restapi_auth_enforced_emits_restapi_authentication_only() {
        let mut cfg = test_config(None);
        cfg.restapi_auth = Some(cred("postgres", "rest-pw"));
        cfg.restapi_auth_enforced = true;
        let yaml = generate_patroni_config(&cfg, "replica");
        let parsed: serde_yaml::Value = serde_yaml::from_str(&yaml).unwrap();
        assert_eq!(parsed["restapi"]["authentication"]["username"], "postgres");
        assert_eq!(parsed["restapi"]["authentication"]["password"], "rest-pw");
        assert!(parsed.get("ctl").is_none());
    }

    #[test]
    fn restapi_auth_not_enforced_emits_ctl_authentication_only() {
        let mut cfg = test_config(None);
        cfg.restapi_auth = Some(cred("postgres", "su-pw"));
        cfg.restapi_auth_enforced = false;
        let yaml = generate_patroni_config(&cfg, "replica");
        let parsed: serde_yaml::Value = serde_yaml::from_str(&yaml).unwrap();
        assert!(parsed["restapi"].get("authentication").is_none());
        assert_eq!(parsed["ctl"]["authentication"]["password"], "su-pw");
    }

    #[test]
    fn no_credential_leaves_restapi_ctl_and_etcd3_untouched() {
        let yaml = generate_patroni_config(&test_config(None), "replica");
        let parsed: serde_yaml::Value = serde_yaml::from_str(&yaml).unwrap();
        assert!(parsed["restapi"].get("authentication").is_none());
        assert!(parsed.get("ctl").is_none());
        assert!(parsed["etcd3"].get("username").is_none());
        assert_eq!(parsed["etcd3"]["hosts"], "etcd-1:2379");
    }

    #[test]
    fn etcd_credential_is_emitted_under_etcd3() {
        let mut cfg = test_config(None);
        cfg.etcd_auth = Some(cred("root", "su-pw"));
        let yaml = generate_patroni_config(&cfg, "replica");
        let parsed: serde_yaml::Value = serde_yaml::from_str(&yaml).unwrap();
        assert_eq!(parsed["etcd3"]["hosts"], "etcd-1:2379");
        assert_eq!(parsed["etcd3"]["username"], "root");
        assert_eq!(parsed["etcd3"]["password"], "su-pw");
    }

    #[test]
    fn credentials_with_quotes_and_backslashes_survive_yaml() {
        let mut cfg = test_config(None);
        cfg.etcd_auth = Some(cred("root", r#"a"b\c"#));
        let yaml = generate_patroni_config(&cfg, "replica");
        let parsed: serde_yaml::Value = serde_yaml::from_str(&yaml).unwrap();
        assert_eq!(parsed["etcd3"]["password"], r#"a"b\c"#);
    }

    mod update_pg_hba_for_replication {
        use super::*;
        use std::os::unix::fs::PermissionsExt;

        fn config_with_data_dir(data_dir: &std::path::Path, repl_user: &str) -> Config {
            Config {
                repl_user: repl_user.into(),
                data_dir: data_dir.to_string_lossy().into_owned(),
                ..test_config(None)
            }
        }

        fn write_hba(dir: &std::path::Path, contents: &str) -> std::path::PathBuf {
            let path = dir.join("pg_hba.conf");
            fs::write(&path, contents).unwrap();
            path
        }

        #[test]
        fn no_ops_before_the_first_initdb() {
            // Fresh volume: pg_hba.conf does not exist yet. Must not create it —
            // that is Patroni's own bootstrap job, and doing it here would race
            // whatever initdb is about to write.
            let dir = tempfile::tempdir().unwrap();
            let cfg = config_with_data_dir(dir.path(), "postgres");
            update_pg_hba_for_replication(&cfg).unwrap();
            assert!(!dir.path().join("pg_hba.conf").exists());
        }

        #[test]
        fn adds_wide_open_entries_when_none_exist() {
            let dir = tempfile::tempdir().unwrap();
            let path = write_hba(dir.path(), "local all all trust\n");
            let cfg = config_with_data_dir(dir.path(), "postgres");

            update_pg_hba_for_replication(&cfg).unwrap();

            let content = fs::read_to_string(&path).unwrap();
            assert!(content.contains("hostssl replication postgres 0.0.0.0/0 scram-sha-256"));
            assert!(content.contains("hostssl replication postgres ::/0 scram-sha-256"));
            assert!(content.contains("host replication postgres 0.0.0.0/0 scram-sha-256"));
            assert!(content.contains("host replication postgres ::/0 scram-sha-256"));
            // The original line survives.
            assert!(content.contains("local all all trust"));
        }

        /// Regression test for the 2026-09-11 production incident: a stale,
        /// narrower replication rule for the SAME user (the shape a rule
        /// written against an old, now-rotated peer address leaves behind)
        /// must not be mistaken for "already wide open". The prior
        /// implementation's check (`content.contains("replication {user}")`)
        /// matched this narrower line's text too and skipped adding the
        /// wildcard — leaving a replica that no longer has that exact address
        /// permanently unable to reconnect.
        #[test]
        fn widens_a_stale_narrow_rule_for_the_same_user_instead_of_treating_it_as_sufficient() {
            let dir = tempfile::tempdir().unwrap();
            let stale = "local all all trust\n\
                hostssl replication postgres 10.0.0.5/32 scram-sha-256\n";
            let path = write_hba(dir.path(), stale);
            let cfg = config_with_data_dir(dir.path(), "postgres");

            update_pg_hba_for_replication(&cfg).unwrap();

            let content = fs::read_to_string(&path).unwrap();
            assert!(
                content.contains("hostssl replication postgres 0.0.0.0/0 scram-sha-256"),
                "must widen even though a narrower same-user rule already exists:\n{content}"
            );
            assert!(content.contains("hostssl replication postgres ::/0 scram-sha-256"));
            // The wide-open lines are prepended, so pg_hba's first-match-wins
            // semantics pick them before the stale narrow rule is ever reached.
            let wide_pos = content.find("0.0.0.0/0").unwrap();
            let stale_pos = content.find("10.0.0.5/32").unwrap();
            assert!(
                wide_pos < stale_pos,
                "wide-open entries must precede the stale rule"
            );
            // The stale rule itself is left in place, not rewritten in place —
            // harmless once shadowed, and simplest to reason about.
            assert!(content.contains("10.0.0.5/32"));
        }

        #[test]
        fn is_idempotent_once_wide_open_entries_exist() {
            let dir = tempfile::tempdir().unwrap();
            let path = write_hba(dir.path(), "local all all trust\n");
            let cfg = config_with_data_dir(dir.path(), "postgres");

            update_pg_hba_for_replication(&cfg).unwrap();
            let once = fs::read_to_string(&path).unwrap();
            update_pg_hba_for_replication(&cfg).unwrap();
            let twice = fs::read_to_string(&path).unwrap();

            assert_eq!(once, twice, "a second boot must not duplicate the entries");
            assert_eq!(
                twice
                    .matches("hostssl replication postgres 0.0.0.0/0")
                    .count(),
                1
            );
        }

        #[test]
        fn scopes_to_the_configured_repl_user_only() {
            // A wide-open rule for a DIFFERENT user (e.g. a cluster whose
            // PATRONI_REPLICATION_USERNAME was rotated away from "replicator")
            // must not be read as covering "postgres".
            let dir = tempfile::tempdir().unwrap();
            let path = write_hba(
                dir.path(),
                "hostssl replication replicator 0.0.0.0/0 scram-sha-256\n\
                 hostssl replication replicator ::/0 scram-sha-256\n",
            );
            let cfg = config_with_data_dir(dir.path(), "postgres");

            update_pg_hba_for_replication(&cfg).unwrap();

            let content = fs::read_to_string(&path).unwrap();
            assert!(content.contains("hostssl replication postgres 0.0.0.0/0 scram-sha-256"));
        }

        #[test]
        fn writes_restrictive_permissions() {
            let dir = tempfile::tempdir().unwrap();
            let path = write_hba(dir.path(), "local all all trust\n");
            let cfg = config_with_data_dir(dir.path(), "postgres");

            update_pg_hba_for_replication(&cfg).unwrap();

            let mode = fs::metadata(&path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }
    }
}
