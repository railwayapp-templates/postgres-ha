//! The image's preload libraries (`crate::IMAGE_PRELOAD_LIBRARIES`) as a
//! per-member setting, never a cluster-wide one.
//!
//! `shared_preload_libraries` is postmaster-scoped and a library it names must
//! exist in the image, or Postgres refuses to start. Members of one cluster do
//! not always run the same image: a redeploy rolls them one at a time, the
//! PITR enable flow redeploys the replicas, switches over and only then
//! redeploys the former leader, and a member can be pinned to an older tag.
//! Until 2026-12 every boot wrote the image list into DCS, so the first member
//! on a pgaudit image told every member to load pgaudit; the next in-place
//! restart of a member still on an older image (a demotion, a crash, an OOM)
//! failed with `could not access file "pgaudit"` and crash-looped until it was
//! redeployed onto a newer image.
//!
//! Now each member renders the list into its own `postgresql.parameters` in
//! patroni.yml, which Patroni gives precedence over DCS for this parameter
//! (`_build_effective_configuration`; it is not a CMDLINE_OPTION). The value
//! is the DCS list read at boot, which keeps the operator's own libraries, plus
//! whatever image library it lacks. A member on an older image renders
//! nothing of the kind and keeps loading exactly what DCS names, which no
//! longer gains a library it may not have.

use super::config::Config;
use super::etcd_kv::etcd_range;
use base64::{engine::general_purpose::STANDARD as BASE64, Engine};
use serde::Deserialize;
use serde_json::Value;
use std::time::Duration;
use tracing::{info, warn};

/// The cluster's config key in DCS, read once before Patroni starts.
#[derive(Debug, PartialEq)]
pub enum DcsConfig {
    /// The config key exists.
    Read(Value),
    /// etcd answered and has no config key.
    NoConfig,
    /// No etcd host answered within the wait.
    Unreachable,
}

impl DcsConfig {
    /// What DCS says about one `postgresql.parameters` entry.
    pub fn parameter(&self, name: &str) -> DcsPreload {
        match self {
            DcsConfig::Read(config) => DcsPreload::Set(
                config
                    .pointer(&format!("/postgresql/parameters/{name}"))
                    .and_then(Value::as_str)
                    .map(str::to_string),
            ),
            DcsConfig::NoConfig => DcsPreload::NoConfig,
            DcsConfig::Unreachable => DcsPreload::Unreachable,
        }
    }
}

/// What DCS says about one parameter (`shared_preload_libraries`, and
/// `ssl_groups` in `crate::ssl`), read before Patroni starts.
#[derive(Debug, PartialEq)]
pub enum DcsPreload {
    /// The cluster's config key exists; the parameter may still be unset.
    Set(Option<String>),
    /// etcd answered and has no config key: a cluster not bootstrapped yet
    /// (bootstrap.dcs seeds it) or one whose etcd state was lost.
    NoConfig,
    /// No etcd host answered within the wait.
    Unreachable,
}

/// The list this member loads: the DCS entries first, in their order, then
/// the image libraries DCS lacks. Quotes and spaces are stripped, so
/// `'pg_stat_statements', "timescaledb"` keeps both entries.
pub fn member_preload_libraries(dcs_value: Option<&str>) -> String {
    let mut libs: Vec<String> = dcs_value
        .unwrap_or("")
        .split(',')
        .map(|lib| {
            lib.trim()
                .trim_matches(|c| c == '\'' || c == '"')
                .to_string()
        })
        .filter(|lib| !lib.is_empty())
        .collect();
    for lib in crate::IMAGE_PRELOAD_LIBRARIES {
        if !libs.iter().any(|l| l == lib) {
            libs.push(lib.to_string());
        }
    }
    libs.join(",")
}

/// The value to render into this member's patroni.yml, or `None` when DCS
/// could not be read: rendering the image list alone would drop libraries
/// the operator put in DCS, so the member then starts on the DCS list as is
/// (without pgaudit if DCS lacks it, which `CREATE EXTENSION pgaudit`
/// reports; never a refused start).
pub fn local_preload_value(dcs: &DcsPreload) -> Option<String> {
    match dcs {
        DcsPreload::Set(value) => Some(member_preload_libraries(value.as_deref())),
        DcsPreload::NoConfig => Some(member_preload_libraries(None)),
        DcsPreload::Unreachable => None,
    }
}

#[derive(Deserialize)]
struct RangeResponse {
    #[serde(default)]
    kvs: Option<Vec<Kv>>,
}

#[derive(Deserialize)]
struct Kv {
    #[serde(default)]
    value: Option<String>,
}

/// The config key out of an etcd range response body. `None` when the body
/// is not a range response at all.
fn parse_config_body(body: &str) -> Option<DcsConfig> {
    let response: RangeResponse = serde_json::from_str(body).ok()?;
    let Some(kv) = response.kvs.and_then(|kvs| kvs.into_iter().next()) else {
        return Some(DcsConfig::NoConfig);
    };
    let raw = BASE64.decode(kv.value.unwrap_or_default()).ok()?;
    serde_json::from_slice(&raw).ok().map(DcsConfig::Read)
}

#[cfg(test)]
fn parse_range_body(body: &str) -> Option<DcsPreload> {
    parse_config_body(body).map(|dcs| dcs.parameter("shared_preload_libraries"))
}

/// Read `/service/<scope>/config` from etcd, trying every host, for up to
/// about 30 s (etcd may still be coming up next to this member).
pub async fn read_dcs_config(config: &Config) -> DcsConfig {
    let client = match reqwest::Client::builder()
        .timeout(Duration::from_secs(5))
        .build()
    {
        Ok(client) => client,
        Err(e) => {
            warn!(error = %e, "preload: could not build the etcd client");
            return DcsConfig::Unreachable;
        }
    };
    let key = BASE64.encode(format!("/service/{}/config", config.scope).as_bytes());
    for _ in 0..15 {
        for host in config.etcd_hosts.split(',') {
            let Ok(response) = etcd_range(&client, host, &key, config.etcd_auth.as_ref()).await
            else {
                continue;
            };
            if !response.status().is_success() {
                continue;
            }
            if let Some(found) = parse_config_body(&response.text().await.unwrap_or_default()) {
                return found;
            }
        }
        tokio::time::sleep(Duration::from_secs(2)).await;
    }
    DcsConfig::Unreachable
}

/// Decide and log this member's local preload list.
pub fn resolve_member_preload(dcs: &DcsConfig) -> Option<String> {
    let dcs = dcs.parameter("shared_preload_libraries");
    let local = local_preload_value(&dcs);
    match (&dcs, &local) {
        (DcsPreload::Unreachable, _) => warn!(
            "preload: etcd did not answer; this member loads the DCS list as is, without adding the image libraries"
        ),
        (_, Some(libs)) => info!(
            dcs = ?dcs,
            local = %libs,
            "preload: image libraries set for this member only (DCS is left as it is)"
        ),
        _ => {}
    }
    local
}

#[cfg(test)]
mod tests {
    use super::*;

    fn body(config: &Value) -> String {
        json_body(&BASE64.encode(config.to_string()))
    }

    fn json_body(encoded: &str) -> String {
        format!(r#"{{"header":{{}},"kvs":[{{"key":"x","value":"{encoded}"}}],"count":"1"}}"#)
    }

    #[test]
    fn dcs_entries_come_first_and_image_libraries_are_appended() {
        assert_eq!(
            member_preload_libraries(Some("pg_stat_statements")),
            "pg_stat_statements,pgaudit,pg_cron"
        );
        assert_eq!(
            member_preload_libraries(Some("auto_explain")),
            "auto_explain,pg_stat_statements,pgaudit,pg_cron"
        );
        assert_eq!(
            member_preload_libraries(Some("'pg_stat_statements', \"timescaledb\"")),
            "pg_stat_statements,timescaledb,pgaudit,pg_cron"
        );
        assert_eq!(
            member_preload_libraries(Some("pg_cron, pgaudit, pg_stat_statements")),
            "pg_cron,pgaudit,pg_stat_statements",
            "already complete: order kept, nothing doubled"
        );
        assert_eq!(
            member_preload_libraries(None),
            "pg_stat_statements,pgaudit,pg_cron"
        );
        assert_eq!(
            member_preload_libraries(Some("")),
            "pg_stat_statements,pgaudit,pg_cron"
        );
    }

    #[test]
    fn unreadable_dcs_renders_nothing() {
        assert_eq!(local_preload_value(&DcsPreload::Unreachable), None);
        assert_eq!(
            local_preload_value(&DcsPreload::NoConfig).as_deref(),
            Some("pg_stat_statements,pgaudit,pg_cron")
        );
        assert_eq!(
            local_preload_value(&DcsPreload::Set(Some("auto_explain".into()))).as_deref(),
            Some("auto_explain,pg_stat_statements,pgaudit,pg_cron")
        );
    }

    #[test]
    fn the_config_key_is_read_from_the_range_response() {
        let set = serde_json::json!({"ttl": 45, "postgresql": {"parameters": {"shared_preload_libraries": "pg_stat_statements"}}});
        assert_eq!(
            parse_range_body(&body(&set)),
            Some(DcsPreload::Set(Some("pg_stat_statements".into())))
        );
        let unset = serde_json::json!({"ttl": 45, "postgresql": {"parameters": {}}});
        assert_eq!(parse_range_body(&body(&unset)), Some(DcsPreload::Set(None)));
        assert_eq!(
            parse_range_body(r#"{"header":{},"count":"0"}"#),
            Some(DcsPreload::NoConfig)
        );
        assert_eq!(parse_range_body("not json"), None);
        assert_eq!(parse_range_body(&json_body("%%%")), None);
    }
}
