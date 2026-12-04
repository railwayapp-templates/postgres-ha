//! SSL certificate utilities
//!
//! Functions for validating SSL certificates and checking expiration.
//! Uses the openssl crate for direct certificate parsing without subprocess calls.

use anyhow::{Context, Result};
use openssl::pkey::PKey;
use openssl::x509::{X509StoreContext, X509};
use std::fs;
use std::path::Path;

/// Validate SSL certificate setup in the given directory.
///
/// Checks that:
/// 1. server.crt, server.key, and root.crt all exist and are parseable
/// 2. The server certificate's public key matches the private key
/// 3. The server certificate is signed by the root CA
pub fn is_valid_x509v3_cert(cert_path: &str) -> Result<bool> {
    // Derive ssl_dir from cert_path (expects path like "{ssl_dir}/server.crt")
    let ssl_dir = Path::new(cert_path)
        .parent()
        .context("Invalid cert path: no parent directory")?;

    let server_crt_path = ssl_dir.join("server.crt");
    let server_key_path = ssl_dir.join("server.key");
    let root_crt_path = ssl_dir.join("root.crt");

    // Check all required files exist
    if !server_crt_path.exists() || !server_key_path.exists() || !root_crt_path.exists() {
        return Ok(false);
    }

    // Parse server certificate
    let server_crt_pem = fs::read(&server_crt_path).context("Failed to read server certificate")?;
    let server_cert =
        X509::from_pem(&server_crt_pem).context("Failed to parse server certificate as PEM")?;

    // Parse server private key
    let server_key_pem = fs::read(&server_key_path).context("Failed to read server private key")?;
    let server_key = PKey::private_key_from_pem(&server_key_pem)
        .context("Failed to parse server private key")?;

    // Parse root CA certificate
    let root_crt_pem = fs::read(&root_crt_path).context("Failed to read root CA certificate")?;
    let root_cert =
        X509::from_pem(&root_crt_pem).context("Failed to parse root CA certificate as PEM")?;

    // Verify cert/key pair match by comparing public keys
    let cert_pubkey = server_cert
        .public_key()
        .context("Failed to extract public key from certificate")?;
    if !cert_pubkey.public_eq(&server_key) {
        return Ok(false);
    }

    // Verify server cert is signed by root CA
    let mut store_builder =
        openssl::x509::store::X509StoreBuilder::new().context("Failed to create X509 store")?;
    store_builder
        .add_cert(root_cert)
        .context("Failed to add root CA to store")?;
    let store = store_builder.build();

    let mut store_ctx = X509StoreContext::new().context("Failed to create X509 store context")?;

    let chain = openssl::stack::Stack::new().context("Failed to create certificate chain")?;

    let is_valid = store_ctx
        .init(&store, &server_cert, &chain, |ctx| ctx.verify_cert())
        .context("Failed to verify certificate chain")?;

    Ok(is_valid)
}

/// Whether the certificate's key is ECDSA P-384, the key init-ssl.sh issues.
/// Certificates from earlier images carry an RSA-2048 key and are re-issued.
pub fn cert_key_is_p384(cert_path: &str) -> Result<bool> {
    let pem_data = fs::read(cert_path).context("Failed to read certificate file")?;
    let cert = X509::from_pem(&pem_data).context("Failed to parse certificate as PEM")?;
    let key = cert
        .public_key()
        .context("Failed to extract public key from certificate")?;
    Ok(key.ec_key().ok().and_then(|ec| ec.group().curve_name())
        == Some(openssl::nid::Nid::SECP384R1))
}

/// Check if a certificate will expire within the given seconds
pub fn cert_expires_within(cert_path: &str, seconds: u64) -> Result<bool> {
    if !Path::new(cert_path).exists() {
        return Ok(true); // Treat missing cert as "needs renewal"
    }

    let pem_data = fs::read(cert_path).context("Failed to read certificate file")?;

    let cert = X509::from_pem(&pem_data).context("Failed to parse certificate as PEM")?;

    let not_after = cert.not_after();

    // Asn1TimeRef::diff(other) computes: other - self
    // We want: not_after - now = time remaining until expiry
    let now = openssl::asn1::Asn1Time::days_from_now(0).context("Failed to get current time")?;
    let diff = now
        .diff(&not_after)
        .context("Failed to compute time difference")?;

    // Convert diff to total seconds (time remaining until expiry)
    let total_seconds = (diff.days as i64 * 86400) + diff.secs as i64;

    // If total_seconds is negative, cert is already expired
    // If total_seconds < threshold, cert expires soon
    Ok(total_seconds < seconds as i64)
}

/// The key exchange groups a PostgreSQL 18+ member offers when `SSL_GROUPS`
/// does not say otherwise: the hybrid post-quantum group first, then the two
/// classical groups PostgreSQL offers by default. The `/` makes OpenSSL ask a
/// client for the hybrid group whenever the client supports it, also when
/// the client's first key share is a classical one.
pub const DEFAULT_SSL_GROUPS: &str = "X25519MLKEM768/X25519:prime256v1";

/// The `ssl_groups` value for this member, or `None` to leave the parameter
/// alone.
///
/// Traffic recorded today can be decrypted later by whoever breaks its key
/// exchange, and a quantum computer breaks every classical one, so a member
/// that can offer the hybrid group does. Three things decide:
/// - the major: `ssl_groups` exists from PostgreSQL 18. Older majors have
///   `ssl_ecdh_curve`, which takes one elliptic curve and nothing else;
/// - `SSL_GROUPS`, which replaces the list (`X25519:prime256v1` is the
///   previous behaviour);
/// - `accepts`: Postgres refuses to START on a list its OpenSSL rejects, so a
///   list is only used after OpenSSL accepted it. A rejected `SSL_GROUPS`
///   falls back to the default (a bad value must never stop the database);
///   a rejected default means this OpenSSL lacks the hybrid group.
pub fn choose_ssl_groups(
    image_major: Option<&str>,
    requested: Option<&str>,
    accepts: impl Fn(&str) -> bool,
) -> Option<String> {
    let major: u32 = image_major?.trim().parse().ok()?;
    if major < 18 {
        return None;
    }
    if let Some(requested) = requested.map(str::trim).filter(|s| !s.is_empty()) {
        if accepts(requested) {
            return Some(requested.to_string());
        }
        tracing::warn!(
            ssl_groups = %requested,
            "ignoring SSL_GROUPS: this OpenSSL does not accept it as a group list; using the default"
        );
    }
    accepts(DEFAULT_SSL_GROUPS).then(|| DEFAULT_SSL_GROUPS.to_string())
}

/// Whether the image's OpenSSL accepts `list` as a TLS group list.
///
/// `openssl s_client` hands `-groups` to the same parser Postgres hands
/// `ssl_groups` to, and reports a bad list before it dials anything (the
/// socket path does not exist). The character check keeps the value safe to
/// write into patroni.yml and postgresql.conf.
pub fn openssl_accepts_groups(list: &str) -> bool {
    let well_formed = !list.is_empty()
        && list
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "_:/?*.-".contains(c));
    if !well_formed {
        return false;
    }
    let output = std::process::Command::new("openssl")
        .args(["s_client", "-groups", list, "-unix", "/nonexistent"])
        .stdin(std::process::Stdio::null())
        .output();
    match output {
        Ok(out) => {
            let text = format!(
                "{}{}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            );
            !text.is_empty() && !text.contains("SSL_CONF_cmd") && !text.contains("nknown option")
        }
        Err(_) => false,
    }
}

/// `ssl_groups` for this member, from the image's major and `SSL_GROUPS`.
pub fn ssl_groups_from_env() -> Option<String> {
    let major = crate::major_upgrade::image_major();
    let requested = std::env::var("SSL_GROUPS").ok();
    choose_ssl_groups(
        major.as_deref(),
        requested.as_deref(),
        openssl_accepts_groups,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hybrid_key_exchange_is_offered_first_from_postgres_18() {
        let all = |_: &str| true;
        assert_eq!(
            choose_ssl_groups(Some("18"), None, all).as_deref(),
            Some(DEFAULT_SSL_GROUPS)
        );
        assert_eq!(
            choose_ssl_groups(Some("19"), Some("  "), all).as_deref(),
            Some(DEFAULT_SSL_GROUPS)
        );
        assert!(DEFAULT_SSL_GROUPS.starts_with("X25519MLKEM768/"));
    }

    #[test]
    fn older_majors_have_no_group_list_to_set() {
        // ssl_ecdh_curve takes one elliptic curve; SSL_GROUPS must not reach it.
        let all = |_: &str| true;
        assert_eq!(choose_ssl_groups(Some("17"), None, all), None);
        assert_eq!(choose_ssl_groups(Some("17"), Some("X25519"), all), None);
        assert_eq!(choose_ssl_groups(None, None, all), None);
        assert_eq!(choose_ssl_groups(Some("eighteen"), None, all), None);
    }

    #[test]
    fn ssl_groups_variable_replaces_the_list_when_openssl_accepts_it() {
        let all = |_: &str| true;
        assert_eq!(
            choose_ssl_groups(Some("18"), Some(" X25519:prime256v1 "), all).as_deref(),
            Some("X25519:prime256v1")
        );
    }

    #[test]
    fn a_list_openssl_rejects_never_reaches_postgres() {
        // Postgres refuses to start on such a list.
        let only_default = |l: &str| l == DEFAULT_SSL_GROUPS;
        assert_eq!(
            choose_ssl_groups(Some("18"), Some("NOPE768:X25519"), only_default).as_deref(),
            Some(DEFAULT_SSL_GROUPS)
        );
        let none = |_: &str| false;
        assert_eq!(choose_ssl_groups(Some("18"), None, none), None);
        assert_eq!(choose_ssl_groups(Some("18"), Some("X25519"), none), None);
    }

    #[test]
    fn group_lists_with_unsafe_characters_are_rejected_before_openssl_runs() {
        assert!(!openssl_accepts_groups(""));
        assert!(!openssl_accepts_groups("X25519'; DROP"));
        assert!(!openssl_accepts_groups("X25519\"\n  evil: 1"));
    }
    use openssl::asn1::Asn1Time;
    use openssl::bn::BigNum;
    use openssl::hash::MessageDigest;
    use openssl::pkey::PKey;
    use openssl::rsa::Rsa;
    use openssl::x509::{X509Builder, X509NameBuilder};
    use std::io::Write;
    use tempfile::NamedTempFile;

    fn self_signed_pem(pkey: &PKey<openssl::pkey::Private>) -> NamedTempFile {
        let mut name_builder = X509NameBuilder::new().unwrap();
        name_builder.append_entry_by_text("CN", "test").unwrap();
        let name = name_builder.build();
        let mut builder = X509Builder::new().unwrap();
        builder.set_version(2).unwrap();
        builder.set_subject_name(&name).unwrap();
        builder.set_issuer_name(&name).unwrap();
        builder.set_pubkey(pkey).unwrap();
        builder
            .set_not_before(&Asn1Time::days_from_now(0).unwrap())
            .unwrap();
        builder
            .set_not_after(&Asn1Time::days_from_now(30).unwrap())
            .unwrap();
        builder.sign(pkey, MessageDigest::sha384()).unwrap();
        let mut file = NamedTempFile::new().unwrap();
        file.write_all(&builder.build().to_pem().unwrap()).unwrap();
        file
    }

    #[test]
    fn only_p384_keys_count_as_current() {
        use openssl::ec::{EcGroup, EcKey};
        use openssl::nid::Nid;
        let ec = |nid| {
            let group = EcGroup::from_curve_name(nid).unwrap();
            PKey::from_ec_key(EcKey::generate(&group).unwrap()).unwrap()
        };
        let p384 = self_signed_pem(&ec(Nid::SECP384R1));
        assert!(cert_key_is_p384(p384.path().to_str().unwrap()).unwrap());
        let p256 = self_signed_pem(&ec(Nid::X9_62_PRIME256V1));
        assert!(!cert_key_is_p384(p256.path().to_str().unwrap()).unwrap());
        let rsa = self_signed_pem(&PKey::from_rsa(Rsa::generate(2048).unwrap()).unwrap());
        assert!(!cert_key_is_p384(rsa.path().to_str().unwrap()).unwrap());
    }

    /// Create a self-signed certificate that expires in `days` days
    fn create_test_cert(days: u32) -> NamedTempFile {
        let rsa = Rsa::generate(2048).unwrap();
        let pkey = PKey::from_rsa(rsa).unwrap();

        let mut name_builder = X509NameBuilder::new().unwrap();
        name_builder.append_entry_by_text("CN", "test").unwrap();
        let name = name_builder.build();

        let mut builder = X509Builder::new().unwrap();
        builder.set_version(2).unwrap();
        builder.set_subject_name(&name).unwrap();
        builder.set_issuer_name(&name).unwrap();
        builder.set_pubkey(&pkey).unwrap();

        let serial = BigNum::from_u32(1).unwrap();
        builder
            .set_serial_number(&serial.to_asn1_integer().unwrap())
            .unwrap();

        let not_before = Asn1Time::days_from_now(0).unwrap();
        let not_after = Asn1Time::days_from_now(days).unwrap();
        builder.set_not_before(&not_before).unwrap();
        builder.set_not_after(&not_after).unwrap();

        builder.sign(&pkey, MessageDigest::sha256()).unwrap();
        let cert = builder.build();

        let mut file = NamedTempFile::new().unwrap();
        file.write_all(&cert.to_pem().unwrap()).unwrap();
        file.flush().unwrap();
        file
    }

    #[test]
    fn test_missing_cert_is_invalid() {
        assert!(!is_valid_x509v3_cert("/nonexistent/cert.pem").unwrap());
    }

    #[test]
    fn test_missing_cert_expires_soon() {
        assert!(cert_expires_within("/nonexistent/cert.pem", 86400).unwrap());
    }

    #[test]
    fn test_cert_expires_within_one_year_not_expiring_soon() {
        // Cert valid for 365 days should NOT be flagged as expiring within 30 days
        let cert_file = create_test_cert(365);
        let thirty_days_secs = 30 * 24 * 60 * 60;

        let result = cert_expires_within(cert_file.path().to_str().unwrap(), thirty_days_secs);
        assert!(
            !result.unwrap(),
            "Cert valid for 365 days should NOT be expiring within 30 days"
        );
    }

    #[test]
    fn test_cert_expires_within_10_days_is_expiring_soon() {
        // Cert valid for only 10 days SHOULD be flagged as expiring within 30 days
        let cert_file = create_test_cert(10);
        let thirty_days_secs = 30 * 24 * 60 * 60;

        let result = cert_expires_within(cert_file.path().to_str().unwrap(), thirty_days_secs);
        assert!(
            result.unwrap(),
            "Cert valid for 10 days SHOULD be expiring within 30 days"
        );
    }

    #[test]
    fn test_cert_expires_within_boundary() {
        // Cert valid for exactly 31 days should NOT be flagged as expiring within 30 days
        let cert_file = create_test_cert(31);
        let thirty_days_secs = 30 * 24 * 60 * 60;

        let result = cert_expires_within(cert_file.path().to_str().unwrap(), thirty_days_secs);
        assert!(
            !result.unwrap(),
            "Cert valid for 31 days should NOT be expiring within 30 days"
        );
    }

    #[test]
    fn test_cert_expires_within_820_days_not_expiring() {
        // Regression test: 820-day cert (our default) must NOT trigger expiry renewal
        let cert_file = create_test_cert(820);
        let thirty_days_secs = 30 * 24 * 60 * 60;

        let result = cert_expires_within(cert_file.path().to_str().unwrap(), thirty_days_secs);
        assert!(
            !result.unwrap(),
            "Cert valid for 820 days (default SSL_CERT_DAYS) should NOT be expiring within 30 days"
        );
    }
}
