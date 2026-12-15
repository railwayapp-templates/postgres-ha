//! The read-only credential: a second login role that can read every table,
//! view and sequence of every database and is given no way to change them.
//! The platform hands it out next to the main credential
//! (`READONLY_DATABASE_URL`), for a dashboard, a report job or an agent that
//! only has to look. The standalone Postgres image does the same in
//! `wrapper.sh` (`fork_read_only_credential`); the rules here are its rules.
//!
//! The service's variables are the source of truth and the role follows them:
//!
//! - `READONLY_POSTGRES_PASSWORD` set: the role exists, can log in, has this password;
//! - `READONLY_POSTGRES_PASSWORD` unset: a role this image created can no longer log in;
//! - `READONLY_POSTGRES_USER` names it (`railway_readonly` when unset).
//!
//! The names these two had first, `READ_ONLY_USER` and `READ_ONLY_PASSWORD`,
//! are read where the new one is unset or empty, so a database set up under
//! them keeps its role.
//!
//! A cluster member applies its own variables when it is the primary: at
//! boot, and on promotion (`on-role-change`). Replicas receive the role
//! through WAL. The members of a cluster are meant to carry the same two
//! variables; while a rolling redeploy leaves them different, the member
//! that became primary last decides, and the last member to redeploy leaves
//! a primary that carries the new values. A standalone server applies them
//! on every boot.
//!
//! What "read-only" rests on: the role is a member of `pg_read_all_data` and
//! holds nothing else, and its sessions start with
//! `default_transaction_read_only` on. A session can turn that setting off,
//! so the privileges are the guard: the role can still do whatever PUBLIC
//! can, which on a cluster created before PostgreSQL 15 includes creating
//! tables of its own in schema public.
//!
//! `pg_read_all_data` reads `pg_authid` as well, so the role sees every
//! role's password verifier. A SCRAM verifier cannot be used to log in; an
//! MD5 one can, wherever `pg_hba.conf` still accepts md5 (a volume first
//! created on PostgreSQL 13 or older and adopted later). An MD5 password of
//! a role whose password this service was given (the superuser; in a cluster
//! the replication and application users too) is stored again as SCRAM here:
//! the same password, so nothing that logs in with it changes. Any other
//! role's password is known only to whoever set it, so while one that can
//! log in still has an MD5 password the credential is not set up.
//!
//! A role of that name this image did not create (no marker comment) is left
//! exactly as it is: it is somebody's role. PostgreSQL 13 has no
//! `pg_read_all_data`; there the credential is not set up.
//!
//! In-process (tokio-postgres over the local socket): the standalone
//! supervisor reaps every child with waitpid(-1), so a psql child's exit
//! status would be stolen. A failure is logged and never takes the database
//! down with it. The passwords travel inside `ALTER ROLE`, so statement
//! logging is off for the session and a failure logs the server's own
//! message, never the statement.

use crate::bootstrap::{quote_ident, quote_literal, read_credentials};
use crate::standalone_collation::{connect_named, wait_ready, Login};
use std::time::{Duration, Instant};
use tokio_postgres::Client;
use tracing::{info, warn};

/// The comment that marks a role as created here. The platform reads it too.
pub const ROLE_COMMENT: &str = "Railway read-only credential";
const DEFAULT_ROLE: &str = "railway_readonly";
const APPLICATION_NAME: &str = "railway read-only credential";
const ATTEMPTS: u32 = 10;

/// Transaction advisory lock key ("RWro" + 1): a boot pass and a promotion's
/// callback can start within seconds of each other, and two transactions
/// altering one role fail with "tuple concurrently updated".
const PASS_LOCK_KEY: i64 = 0x5257_726F_0000_0001;

/// What the service's variables ask for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Wanted {
    pub role: String,
    /// Empty when no read-only credential is asked for.
    pub password: String,
}

impl Wanted {
    pub fn from_env() -> Self {
        Self::from_variables(|name| std::env::var(name).ok())
    }

    fn from_variables(get: impl Fn(&str) -> Option<String>) -> Self {
        let first_set = |names: [&str; 2]| {
            names
                .into_iter()
                .find_map(|name| get(name).filter(|value| !value.is_empty()))
        };
        Self::from_values(
            first_set(["READONLY_POSTGRES_USER", "READ_ONLY_USER"]),
            first_set(["READONLY_POSTGRES_PASSWORD", "READ_ONLY_PASSWORD"]),
        )
    }

    fn from_values(role: Option<String>, password: Option<String>) -> Self {
        Wanted {
            role: role
                .filter(|r| !r.is_empty())
                .unwrap_or_else(|| DEFAULT_ROLE.to_string()),
            password: password.unwrap_or_default(),
        }
    }
}

/// A role whose password this service was given.
pub struct Known {
    pub role: String,
    pub password: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    /// No password asked for: no role this image created can log in.
    Off,
    Ready,
    /// A role of that name exists and this image did not create it.
    Foreign,
    /// A role that can log in still has an MD5 password.
    Md5,
    /// Before PostgreSQL 14.
    Unsupported,
}

/// How one pass ended, and the roles whose MD5 password it stored as SCRAM.
#[derive(Debug)]
pub struct Pass {
    pub outcome: Outcome,
    pub rehashed: Vec<String>,
}

fn store_password_sql(role: &str, password: &str) -> String {
    format!(
        "SET LOCAL password_encryption = 'scram-sha-256'; ALTER ROLE {} PASSWORD {}",
        quote_ident(role),
        quote_literal(password)
    )
}

fn create_role_sql(role: &str) -> String {
    let role = quote_ident(role);
    format!(
        "CREATE ROLE {role}; COMMENT ON ROLE {role} IS {}",
        quote_literal(ROLE_COMMENT)
    )
}

fn grant_role_sql(role: &str, password: &str) -> String {
    let role = quote_ident(role);
    format!(
        "SET LOCAL password_encryption = 'scram-sha-256'; \
         ALTER ROLE {role} WITH LOGIN NOSUPERUSER NOCREATEDB NOCREATEROLE NOREPLICATION NOBYPASSRLS PASSWORD {}; \
         ALTER ROLE {role} SET default_transaction_read_only = on; \
         GRANT pg_read_all_data TO {role}",
        quote_literal(password)
    )
}

/// Bring the role in line with `wanted`, in one transaction. Fails on a
/// server in recovery.
pub async fn reconcile(
    client: &mut Client,
    wanted: &Wanted,
    known: &[Known],
) -> anyhow::Result<Pass> {
    client
        .batch_execute(
            "SET log_statement = 'none'; \
             SET log_min_duration_statement = -1; \
             SET log_min_error_statement = 'panic'; \
             SET pg_stat_statements.track_utility = off",
        )
        .await?;
    let tx = client.transaction().await?;
    anyhow::ensure!(
        !tx.query_one("SELECT pg_is_in_recovery()", &[])
            .await?
            .get::<_, bool>(0),
        "not primary"
    );
    // quote_literal doubles quotes and leaves backslashes alone.
    tx.batch_execute("SET LOCAL standard_conforming_strings = on")
        .await?;
    tx.execute("SELECT pg_advisory_xact_lock($1)", &[&PASS_LOCK_KEY])
        .await?;
    let mut pass = Pass {
        outcome: Outcome::Off,
        rehashed: Vec::new(),
    };
    let asked = !wanted.password.is_empty();

    // A role this image created under another name (READONLY_POSTGRES_USER changed),
    // or every one of them when the password is gone, stops being a way in.
    for row in tx
        .query(
            "SELECT rolname::text FROM pg_catalog.pg_roles \
             WHERE rolcanlogin \
               AND pg_catalog.shobj_description(oid, 'pg_authid') = $1 \
               AND (NOT $2 OR rolname::text <> $3)",
            &[&ROLE_COMMENT, &asked, &wanted.role],
        )
        .await?
    {
        let role: String = row.get(0);
        tx.batch_execute(&format!("ALTER ROLE {} NOLOGIN", quote_ident(&role)))
            .await?;
    }
    if !asked {
        tx.commit().await?;
        return Ok(pass);
    }

    let row = tx
        .query_one(
            "SELECT current_setting('server_version_num')::int >= 140000, \
                    EXISTS (SELECT 1 FROM pg_catalog.pg_roles WHERE rolname::text = $1), \
                    EXISTS (SELECT 1 FROM pg_catalog.pg_roles \
                            WHERE rolname::text = $1 \
                              AND pg_catalog.shobj_description(oid, 'pg_authid') IS DISTINCT FROM $2)",
            &[&wanted.role, &ROLE_COMMENT],
        )
        .await?;
    let (supported, present, foreign): (bool, bool, bool) = (row.get(0), row.get(1), row.get(2));
    if !supported || foreign {
        tx.commit().await?;
        pass.outcome = if supported {
            Outcome::Foreign
        } else {
            Outcome::Unsupported
        };
        return Ok(pass);
    }

    // An MD5 verifier is 'md5' || md5(password || name): when it is the one
    // for the password this service was given, that same password is stored
    // again, as SCRAM.
    for role in known.iter().filter(|k| !k.password.is_empty()) {
        let md5: bool = tx
            .query_one(
                "SELECT EXISTS (SELECT 1 FROM pg_catalog.pg_authid \
                                WHERE rolname::text = $1 \
                                  AND rolpassword = 'md5' || pg_catalog.md5($2::text || rolname::text))",
                &[&role.role, &role.password],
            )
            .await?
            .get(0);
        if md5 {
            tx.batch_execute(&store_password_sql(&role.role, &role.password))
                .await?;
            pass.rehashed.push(role.role.clone());
        }
    }

    let md5_logins: bool = tx
        .query_one(
            "SELECT EXISTS (SELECT 1 FROM pg_catalog.pg_authid \
                            WHERE rolcanlogin AND rolpassword LIKE 'md5%')",
            &[],
        )
        .await?
        .get(0);
    if md5_logins {
        // A role this image created earlier must not keep reading them.
        if present {
            tx.batch_execute(&format!("ALTER ROLE {} NOLOGIN", quote_ident(&wanted.role)))
                .await?;
        }
        tx.commit().await?;
        pass.outcome = Outcome::Md5;
        return Ok(pass);
    }

    if !present {
        tx.batch_execute(&create_role_sql(&wanted.role)).await?;
    }
    tx.batch_execute(&grant_role_sql(&wanted.role, &wanted.password))
        .await?;
    tx.commit().await?;
    pass.outcome = Outcome::Ready;
    Ok(pass)
}

/// The server's own words for a failure: SQLSTATE and message. Never the
/// statement, which can carry a password.
fn describe(error: &anyhow::Error) -> String {
    match error
        .downcast_ref::<tokio_postgres::Error>()
        .and_then(|e| e.as_db_error())
    {
        Some(db) => format!("{}: {}", db.code().code(), db.message()),
        None => error.to_string(),
    }
}

fn report(wanted: &Wanted, pass: &Pass) {
    let role = &wanted.role;
    for rehashed in &pass.rehashed {
        info!("read-only: the password of \"{rehashed}\" was stored as MD5; the same password is stored as SCRAM now");
    }
    match pass.outcome {
        Outcome::Off => {}
        Outcome::Ready => info!("read-only: role \"{role}\" is ready (reads every database, password from READONLY_POSTGRES_PASSWORD)"),
        Outcome::Foreign => warn!("read-only: a role named \"{role}\" already exists and this image did not create it; it is left as it is and the read-only credential is not set up. Set READONLY_POSTGRES_USER to another name"),
        Outcome::Md5 => warn!("read-only: a role that can log in still has an MD5 password, which a reader of the catalogs could use to log in as that role; the read-only credential is not set up. Set those passwords again (the server stores them as SCRAM) and redeploy"),
        Outcome::Unsupported => warn!("read-only: the read-only credential needs PostgreSQL 14 or newer; it is not set up"),
    }
}

/// Up to `ATTEMPTS` passes. With `ready_by`, each one first waits for a
/// server that accepts writes: on a first start a pass can reach the
/// temporary server initdb's scripts run on and lose it mid-transaction.
async fn run(login: &Login, known: &[Known], ready_by: Option<Instant>, retried_on: &str) {
    let wanted = Wanted::from_env();
    let mut last = String::new();
    for _ in 0..ATTEMPTS {
        if let Some(deadline) = ready_by {
            if !wait_ready(login, deadline).await {
                return;
            }
        }
        let attempt = async {
            let mut client = connect_named(login, "postgres", APPLICATION_NAME).await?;
            reconcile(&mut client, &wanted, known).await
        };
        match attempt.await {
            Ok(pass) => return report(&wanted, &pass),
            Err(e) => last = describe(&e),
        }
        tokio::time::sleep(Duration::from_secs(2)).await;
    }
    warn!("read-only: could not set up the read-only credential ({last}); {retried_on} retries it");
}

/// On a Patroni member that is the primary: at boot and on promotion.
pub async fn reconcile_on_leader() {
    let c = match read_credentials() {
        Ok(c) => c,
        Err(e) => {
            warn!(error = %e, "read-only: could not read credentials");
            return;
        }
    };
    let login = Login {
        user: c.superuser.clone(),
        password: c.superuser_pass.clone(),
    };
    let known = [
        (c.superuser, c.superuser_pass),
        (c.repl_user, c.repl_pass),
        (c.app_user, c.app_pass),
    ]
    .map(|(role, password)| Known { role, password });
    run(&login, &known, None, "the next boot or promotion").await;
}

/// On a standalone server, once it accepts writes.
pub async fn reconcile_after_boot() {
    let wait = std::env::var("READ_ONLY_WAIT_SECONDS")
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
        .unwrap_or(86400);
    let login = Login::from_env();
    let known = [Known {
        role: login.user.clone(),
        password: login.password.clone(),
    }];
    let ready_by = Instant::now() + Duration::from_secs(wait);
    run(&login, &known, Some(ready_by), "the next start").await;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_role_is_named_by_the_user_variable_or_the_default() {
        let wanted = Wanted::from_values(None, Some("p".into()));
        assert_eq!(wanted.role, "railway_readonly");
        assert_eq!(wanted.password, "p");
        assert_eq!(
            Wanted::from_values(Some(String::new()), None).role,
            "railway_readonly"
        );
        assert_eq!(
            Wanted::from_values(Some("reporting".into()), None).role,
            "reporting"
        );
    }

    #[test]
    fn the_earlier_variable_names_are_read_where_the_new_one_is_unset_or_empty() {
        let variables = |set: &'static [(&'static str, &'static str)]| {
            move |name: &str| {
                set.iter()
                    .find(|(key, _)| *key == name)
                    .map(|(_, value)| value.to_string())
            }
        };
        let earlier = Wanted::from_variables(variables(&[
            ("READ_ONLY_USER", "reporting"),
            ("READ_ONLY_PASSWORD", "earlier"),
        ]));
        assert_eq!(earlier.role, "reporting");
        assert_eq!(earlier.password, "earlier");

        let both = Wanted::from_variables(variables(&[
            ("READ_ONLY_USER", "reporting"),
            ("READ_ONLY_PASSWORD", "earlier"),
            ("READONLY_POSTGRES_USER", "reader"),
            ("READONLY_POSTGRES_PASSWORD", "new"),
        ]));
        assert_eq!(both.role, "reader");
        assert_eq!(both.password, "new");

        let empty_new = Wanted::from_variables(variables(&[
            ("READ_ONLY_PASSWORD", "earlier"),
            ("READONLY_POSTGRES_PASSWORD", ""),
        ]));
        assert_eq!(empty_new.role, "railway_readonly");
        assert_eq!(empty_new.password, "earlier");

        assert_eq!(Wanted::from_variables(variables(&[])).password, "");
    }

    #[test]
    fn no_password_asks_for_no_credential() {
        assert_eq!(
            Wanted::from_values(Some("reporting".into()), None).password,
            ""
        );
    }

    #[test]
    fn names_and_passwords_are_quoted_not_interpolated() {
        let sql = grant_role_sql("re\"ader", "it's \\ $1; DROP");
        assert!(sql.contains("ALTER ROLE \"re\"\"ader\" WITH LOGIN"));
        assert!(sql.contains("PASSWORD 'it''s \\ $1; DROP';"));
        assert!(sql.ends_with("GRANT pg_read_all_data TO \"re\"\"ader\""));
        assert_eq!(
            store_password_sql("post\"gres", "a'b"),
            "SET LOCAL password_encryption = 'scram-sha-256'; ALTER ROLE \"post\"\"gres\" PASSWORD 'a''b'"
        );
    }

    #[test]
    fn a_new_role_carries_the_marker_and_no_attribute_beyond_login() {
        assert_eq!(
            create_role_sql("railway_readonly"),
            "CREATE ROLE \"railway_readonly\"; COMMENT ON ROLE \"railway_readonly\" IS 'Railway read-only credential'"
        );
        let sql = grant_role_sql("railway_readonly", "p");
        assert!(sql.contains("NOSUPERUSER NOCREATEDB NOCREATEROLE NOREPLICATION NOBYPASSRLS"));
        assert!(sql.contains("SET default_transaction_read_only = on"));
    }
}
