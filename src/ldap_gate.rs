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

pub(crate) fn build_auth_with(
    mut config: ldapgate::Config,
    directory: Arc<dyn ldapgate::Directory>,
) -> anyhow::Result<ldapgate::AuthState> {
    augment(&mut config);
    let auth = create_auth_state(config, directory)?;
    Ok(auth.with_login_renderer(Arc::new(render_login_page)))
}

const LOGIN_TEMPLATE: &str = include_str!("../assets/templates/login.html");

const ERROR_BLOCK_PREFIX: &str = r#"
      <div class="error" id="login-error" role="alert" tabindex="-1">
        <svg class="error-icon" aria-hidden="true" width="14" height="14" viewBox="0 0 15 15" fill="none">
          <path d="M7.5 1a6.5 6.5 0 1 0 0 13A6.5 6.5 0 0 0 7.5 1ZM7 4.5a.5.5 0 0 1 1 0v4a.5.5 0 0 1-1 0v-4Zm.5 6.5a.75.75 0 1 1 0-1.5.75.75 0 0 1 0 1.5Z" fill="currentColor"/>
        </svg>
        <span>"#;

const ERROR_BLOCK_SUFFIX: &str = r#"</span>
      </div>
    "#;

fn escape_html(value: &str) -> String {
    let mut escaped = String::with_capacity(value.len());
    for ch in value.chars() {
        match ch {
            '&' => escaped.push_str("&amp;"),
            '<' => escaped.push_str("&lt;"),
            '>' => escaped.push_str("&gt;"),
            '"' => escaped.push_str("&quot;"),
            '\'' => escaped.push_str("&#39;"),
            _ => escaped.push(ch),
        }
    }
    escaped
}

fn login_error_code(message: &str) -> &'static str {
    match message {
        "Invalid username or password." | "Invalid username or password" => "invalid",
        "Enter a username and password." | "Username and password required." => "required",
        "Too many attempts. Try again later."
        | "Too many failed attempts. Please try again later." => "locked",
        _ => "",
    }
}

fn login_error_display(message: &str) -> &str {
    match message {
        "Invalid form submission" => "Your sign-in page expired. Please try again.",
        other => other,
    }
}

pub fn render_login_page(context: &ldapgate::LoginRender<'_>) -> String {
    let error_block = match context.error {
        Some(message) => format!(
            "{ERROR_BLOCK_PREFIX}{}{ERROR_BLOCK_SUFFIX}",
            escape_html(login_error_display(message))
        ),
        None => String::new(),
    };
    let redirect_input = if context.redirect.is_empty() {
        String::new()
    } else {
        format!(
            "<input type=\"hidden\" name=\"redirect\" value=\"{}\">",
            escape_html(context.redirect)
        )
    };
    let (username_attrs, password_attrs, has_error) = if context.error.is_some() {
        (
            " aria-describedby=\"login-error\" aria-invalid=\"true\"",
            " aria-describedby=\"login-error\" aria-invalid=\"true\"",
            "true",
        )
    } else {
        (" autofocus", "", "false")
    };
    LOGIN_TEMPLATE
        .replace("__CSRF_NONCE__", &escape_html(context.nonce))
        .replace("__ERROR_BLOCK__", &error_block)
        .replace("__LOGIN_PATH__", &escape_html(context.action))
        .replace("__REDIRECT_INPUT__", &redirect_input)
        .replace(
            "__ERROR_CODE__",
            login_error_code(context.error.unwrap_or("")),
        )
        .replace("__CSRF_TOKEN__", &escape_html(context.csrf))
        .replace("__USERNAME_ATTRS__", username_attrs)
        .replace("__PASSWORD_ATTRS__", password_attrs)
        .replace("__HAS_ERROR__", has_error)
}

// AuthState::new re-validates a config that build_auth already validated, so
// this error arm needs a future ldapgate change to become reachable.
#[cfg_attr(coverage_nightly, coverage(off))]
fn create_auth_state(
    config: ldapgate::Config,
    directory: Arc<dyn ldapgate::Directory>,
) -> anyhow::Result<ldapgate::AuthState> {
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

    const YAML: &str = include_str!("../tests/fixtures/ldap.yaml");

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
        assert_eq!(auth.revoke_user("alice"), 1);
        assert!(
            auth.sessions()
                .verify(&grant.token, "127.0.0.1|test")
                .is_err()
        );
    }

    #[test]
    fn login_page_renders_custom_theme_and_escapes_context() {
        let initial = render_login_page(&ldapgate::LoginRender {
            app_name: "Internal Apps",
            action: "/_auth/login",
            csrf: "csrf-token",
            redirect: "",
            error: None,
            nonce: "nonce-1",
        });
        assert!(initial.contains("<title>Sign in — Lagun</title>"));
        assert!(initial.contains("<h1 class=\"logo-text\">Lagun</h1>"));
        assert!(!initial.contains("Internal Apps"));
        assert!(initial.contains("const hasError = false;"));
        assert!(initial.contains("lagun:login:username"));
        assert!(initial.contains("autofocus required"));
        assert!(!initial.contains("<input type=\"hidden\" name=\"redirect\""));
        assert!(!initial.contains("id=\"login-error\""));

        let failed = render_login_page(&ldapgate::LoginRender {
            app_name: "Lagun <Ops>",
            action: "/_auth/login?a=1&b=2",
            csrf: "tok'\"<>",
            redirect: "/?tab=1&x=\"2\"",
            error: Some("Bad <creds> & 'quote'"),
            nonce: "nonce-2",
        });
        assert!(failed.contains("<title>Sign in — Lagun</title>"));
        assert!(failed.contains("action=\"/_auth/login?a=1&amp;b=2\""));
        assert!(failed.contains("value=\"/?tab=1&amp;x=&quot;2&quot;\""));
        assert!(failed.contains("value=\"tok&#39;&quot;&lt;&gt;\""));
        assert!(failed.contains("Bad &lt;creds&gt; &amp; &#39;quote&#39;"));
        assert!(failed.contains("const hasError = true;"));
        assert!(!failed.contains("autofocus required"));
    }

    #[test]
    fn render_login_page_maps_failures_to_reloadable_query_codes() {
        let render = |error: Option<&str>| {
            render_login_page(&ldapgate::LoginRender {
                app_name: "Lagun",
                action: "/_auth/login",
                csrf: "csrf",
                redirect: "/",
                error,
                nonce: "nonce",
            })
        };
        for (message, code) in [
            ("Invalid username or password.", "invalid"),
            ("Invalid username or password", "invalid"),
            ("Enter a username and password.", "required"),
            ("Username and password required.", "required"),
            ("Too many attempts. Try again later.", "locked"),
            (
                "Too many failed attempts. Please try again later.",
                "locked",
            ),
            ("Invalid form submission", ""),
            ("Something else", ""),
        ] {
            assert!(
                render(Some(message)).contains(&format!("const errorCode = '{code}';")),
                "{message}"
            );
        }
        assert!(render(None).contains("const errorCode = '';"));
    }

    #[test]
    fn render_login_page_replaces_internal_csrf_error_with_retry_message() {
        let page = render_login_page(&ldapgate::LoginRender {
            app_name: "Lagun",
            action: "/_auth/login",
            csrf: "csrf",
            redirect: "/",
            error: Some("Invalid form submission"),
            nonce: "nonce",
        });
        assert!(page.contains("Your sign-in page expired. Please try again."));
        assert!(!page.contains("Invalid form submission"));
        assert!(page.contains("const hasError = true;"));
        assert!(page.contains("const errorCode = '';"));
    }

    fn ldap_config(path: std::path::PathBuf) -> crate::config::LdapConfig {
        crate::config::LdapConfig {
            config_path: path,
            trusted_proxies: vec![],
            user_header: "x-forwarded-user".into(),
            admin_users: vec!["alice".into()],
            connections_config: None,
            proxy_mode: false,
        }
    }

    #[test]
    fn missing_config_is_reported() {
        let directory = tempfile::tempdir().unwrap();
        let error = build_auth(&ldap_config(directory.path().join("missing.yaml")))
            .err()
            .expect("missing config must fail")
            .to_string();
        assert!(error.contains("loading LDAP config"), "{error}");
    }

    #[test]
    fn unreadable_ca_contents_are_reported() {
        let directory = tempfile::tempdir().unwrap();
        let ca = directory.path().join("ca.pem");
        std::fs::write(
            &ca,
            "-----BEGIN CERTIFICATE-----\nnot-base64\n-----END CERTIFICATE-----\n",
        )
        .unwrap();
        let yaml = YAML.replace(
            "  user_filter:",
            &format!("  tls_ca_cert_file: {}\n  user_filter:", ca.display()),
        );
        let path = directory.path().join("ldapgate.yaml");
        std::fs::write(&path, yaml).unwrap();
        let error = build_auth(&ldap_config(path))
            .err()
            .expect("invalid CA must fail")
            .to_string();
        assert!(error.contains("building the LDAP directory"), "{error}");
    }

    struct EnvGuard(Vec<(&'static str, Option<std::ffi::OsString>)>);

    impl EnvGuard {
        fn new() -> Self {
            Self(Vec::new())
        }

        fn set(&mut self, key: &'static str, value: impl AsRef<std::ffi::OsStr>) {
            self.0.push((key, std::env::var_os(key)));
            unsafe { std::env::set_var(key, value) };
        }

        fn unset(&mut self, key: &'static str) {
            self.0.push((key, std::env::var_os(key)));
            unsafe { std::env::remove_var(key) };
        }
    }

    impl Drop for EnvGuard {
        fn drop(&mut self) {
            for (key, value) in self.0.drain(..) {
                match value {
                    Some(value) => unsafe { std::env::set_var(key, value) },
                    None => unsafe { std::env::remove_var(key) },
                }
            }
        }
    }

    #[test]
    #[serial_test::serial]
    fn idle_timeout_override_is_read_and_clamped() {
        let mut guard = EnvGuard::new();
        let mut config = ldapgate::Config::from_yaml(YAML).unwrap();
        guard.set("LAGUN_LDAP_IDLE_TIMEOUT", "15");
        augment(&mut config);
        assert_eq!(config.proxy.idle_timeout, 15);

        guard.set("LAGUN_LDAP_IDLE_TIMEOUT", "999999");
        augment(&mut config);
        assert_eq!(config.proxy.idle_timeout, config.proxy.session_ttl);

        let mut invalid = ldapgate::Config::from_yaml(YAML).unwrap();
        guard.set("LAGUN_LDAP_IDLE_TIMEOUT", "not-a-number");
        augment(&mut invalid);
        assert_eq!(invalid.proxy.idle_timeout, 900);

        let mut unset = ldapgate::Config::from_yaml(YAML).unwrap();
        guard.unset("LAGUN_LDAP_IDLE_TIMEOUT");
        augment(&mut unset);
        assert_eq!(unset.proxy.idle_timeout, 900);
    }

    #[cfg(feature = "test-faults")]
    #[test]
    #[serial_test::serial]
    fn static_directory_skips_entries_without_a_colon() {
        let mut guard = EnvGuard::new();
        guard.set("LAGUN_TEST_LDAP_STATIC_USERS", "alice:pw,bad,bob:pw");
        assert!(static_directory().is_some());
    }
}
