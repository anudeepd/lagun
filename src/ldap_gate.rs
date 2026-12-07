//! Embedded LDAP authentication via the shared `ldapgate` crate.
//!
//! Compiled only with the `ldap` feature. LDAPGate serves the login and logout
//! routes, issues signed session cookies, and injects `ldapgate::AuthUser`
//! before Lagun handlers run. The standalone reverse-proxy header mode stays
//! available through `LAGUN_LDAP_PROXY_MODE`.

use std::sync::Arc;

use crate::config::LdapConfig;

const PUBLIC_PATHS: [&str; 5] = [
    "/healthz",
    "/readyz",
    "/favicon.svg",
    "/favicon.ico",
    "/THIRD_PARTY_LICENSES.txt",
];

pub fn build_auth(config: &LdapConfig) -> anyhow::Result<ldapgate::AuthState> {
    let gate = ldapgate::Config::from_path(&config.config_path)
        .map_err(|error| anyhow::anyhow!("loading LDAP config: {error}"))?;

    #[cfg(feature = "test-faults")]
    if let Some(directory) = static_directory() {
        return build_auth_with(gate, Arc::new(directory));
    }

    let directory = ldapgate::LdapDirectory::new(gate.ldap.clone())
        .map_err(|error| anyhow::anyhow!("building the LDAP directory: {error}"))?;
    build_auth_with(gate, Arc::new(directory))
}

fn build_auth_with(
    mut config: ldapgate::Config,
    directory: Arc<dyn ldapgate::Directory>,
) -> anyhow::Result<ldapgate::AuthState> {
    augment(&mut config);
    ldapgate::AuthState::new(config, directory)
        .map_err(|error| anyhow::anyhow!("building embedded LDAP authentication: {error}"))
}

fn augment(config: &mut ldapgate::Config) {
    for path in PUBLIC_PATHS {
        if !config
            .proxy
            .static_paths
            .iter()
            .any(|existing| existing == path)
        {
            config.proxy.static_paths.push(path.to_string());
        }
    }
    if config.proxy.session_cookie_name == ldapgate::DEFAULT_COOKIE_NAME {
        config.proxy.session_cookie_name = "lagun_session".to_string();
    }
    if config.proxy.app_name == "ldapgate" {
        config.proxy.app_name = "Lagun".to_string();
    }
    if let Ok(value) = std::env::var("LAGUN_LDAP_IDLE_TIMEOUT")
        && let Ok(seconds) = value.trim().parse::<u64>()
    {
        config.proxy.idle_timeout = seconds.min(config.proxy.session_ttl);
    }
}

#[cfg(feature = "test-faults")]
fn static_directory() -> Option<ldapgate::StaticDirectory> {
    let raw = std::env::var("LAGUN_TEST_LDAP_STATIC_USERS").ok()?;
    let mut directory = ldapgate::StaticDirectory::new();
    for entry in raw.split(',') {
        let Some((username, password)) = entry.split_once(':') else {
            continue;
        };
        directory = directory.with_user(username.trim(), password);
    }
    Some(directory)
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
    use super::*;

    const YAML: &str = r#"
ldap:
  url: ldaps://ldap.example.com:636
  bind_dn: cn=svc,dc=example,dc=com
  bind_password: secret
  base_dn: dc=example,dc=com
  user_filter: "(uid={username})"
  allowed_users: [alice]
proxy:
  secret_key: "p8Kq2vN7xR4mT9wY6cJ3hF5sD1aL0zB8"
  secure_cookies: false
  idle_timeout: 900
  static_paths: ["/healthz"]
"#;

    #[test]
    fn augment_adds_lagun_defaults_without_duplicates() {
        let mut config = ldapgate::Config::from_yaml(YAML).unwrap();
        augment(&mut config);
        augment(&mut config);
        assert_eq!(
            config.proxy.static_paths,
            vec![
                "/healthz",
                "/readyz",
                "/favicon.svg",
                "/favicon.ico",
                "/THIRD_PARTY_LICENSES.txt"
            ]
        );
        assert_eq!(config.proxy.session_cookie_name, "lagun_session");
        assert_eq!(config.proxy.app_name, "Lagun");
    }

    #[test]
    fn custom_values_are_preserved() {
        let mut config = ldapgate::Config::from_yaml(YAML).unwrap();
        config.proxy.app_name = "Custom".into();
        config.proxy.session_cookie_name = "custom_session".into();
        augment(&mut config);
        assert_eq!(config.proxy.app_name, "Custom");
        assert_eq!(config.proxy.session_cookie_name, "custom_session");
    }

    #[test]
    fn build_auth_loads_a_full_standalone_config() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("ldapgate.yaml");
        std::fs::write(&path, YAML).unwrap();
        let config = crate::config::LdapConfig {
            config_path: path,
            trusted_proxies: vec![],
            user_header: "x-forwarded-user".into(),
            admin_users: vec!["alice".into()],
            connections_config: None,
            proxy_mode: false,
        };
        let auth = build_auth(&config).unwrap();
        assert_eq!(auth.config().proxy.app_name, "Lagun");
        assert_eq!(auth.config().proxy.session_cookie_name, "lagun_session");
    }

    #[test]
    fn a_static_directory_can_issue_and_revoke_sessions() {
        let config = ldapgate::Config::from_yaml(YAML).unwrap();
        let directory = ldapgate::StaticDirectory::new().with_user("alice", "secret");
        let auth = build_auth_with(config, Arc::new(directory)).unwrap();
        let grant = auth.sessions().issue("alice", "127.0.0.1|test").unwrap();
        assert!(
            auth.sessions()
                .verify(&grant.token, "127.0.0.1|test")
                .is_ok()
        );
        assert_eq!(auth.sessions().revoke_user("alice"), 1);
        assert!(
            auth.sessions()
                .verify(&grant.token, "127.0.0.1|test")
                .is_err()
        );
    }
}
