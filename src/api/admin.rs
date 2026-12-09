//! LDAP administrator API.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;

use axum::Json;
use axum::extract::{Extension, Path, RawQuery, State};
use chrono::{Duration, Utc};
use serde::Deserialize;

use crate::auth::{Identity, valid_username};
use crate::error::ApiError;
use crate::models::{
    AdminActivityResponse, AdminConnectionsResponse, AdminOverview, AdminPresenceResponse,
    AdminPurgeResult, AdminQueriesResponse, AdminRetention, AdminUser, AdminUserAddResult,
    AdminUserRemovalResult, AdminUsersResponse,
};
use crate::presence::epoch_seconds;
use crate::state::AppState;

const MIN_RETENTION_DAYS: i64 = 7;
const MAX_RETENTION_DAYS: i64 = 3650;

#[derive(Debug, Deserialize)]
pub struct PurgeRequest {
    older_than_days: i64,
    confirmation: String,
}

#[derive(Debug, Deserialize)]
pub struct AdminUserCreate {
    username: String,
    #[serde(default)]
    expected_fingerprint: Option<String>,
}

#[derive(Debug, Deserialize, Default)]
pub struct AdminUserMutation {
    #[serde(default)]
    expected_fingerprint: Option<String>,
}

pub async fn overview(
    State(state): State<Arc<AppState>>,
    Extension(identity): Extension<Identity>,
) -> Result<Json<AdminOverview>, ApiError> {
    identity.require_admin(state.ldap_enabled())?;
    let (total, managed, private) = state.store.count_admin_connections().await?;
    let day_ago =
        (Utc::now() - Duration::days(1)).to_rfc3339_opts(chrono::SecondsFormat::Micros, false);
    let (event_count, user_count) = state.store.audit_summary(Some(&day_ago)).await?;
    let presence = state.presence.list();
    let live_users: HashSet<&str> = presence
        .iter()
        .map(|entry| entry.username.as_str())
        .collect();
    Ok(Json(AdminOverview {
        connection_count: total,
        managed_connection_count: managed,
        private_connection_count: private,
        audit_event_count: event_count,
        audit_user_count: user_count,
        live_user_count: live_users.len(),
        active_query_count: state.queries.count(),
        window_hours: 24,
        observed_at: epoch_seconds(),
    }))
}

pub async fn connections(
    State(state): State<Arc<AppState>>,
    Extension(identity): Extension<Identity>,
    RawQuery(raw): RawQuery,
) -> Result<Json<AdminConnectionsResponse>, ApiError> {
    identity.require_admin(state.ldap_enabled())?;
    let params = parse_query(raw.as_deref());
    let limit = parse_range(&params, "limit", 100, 1, 500)?;
    let after = params
        .get("after")
        .and_then(|values| values.first())
        .cloned();
    let (items, next_cursor) = state
        .store
        .list_admin_connections(after.as_deref(), limit)
        .await
        .map_err(admin_store_error)?;
    Ok(Json(AdminConnectionsResponse {
        items,
        next_cursor,
        observed_at: epoch_seconds(),
    }))
}

pub async fn users(
    State(state): State<Arc<AppState>>,
    Extension(identity): Extension<Identity>,
) -> Result<Json<AdminUsersResponse>, ApiError> {
    identity.require_admin(state.ldap_enabled())?;
    let ldap = state
        .ldap
        .as_ref()
        .expect("administrator access implies an LDAP runtime");
    let policy = ldap.policy.clone();
    let snapshot = tokio::task::spawn_blocking(move || {
        injected_policy_panic();
        policy.snapshot()
    })
    .await
    .map_err(|error| ApiError::internal(error.to_string()))?
    .map_err(policy_error)?;
    let allowed: HashSet<String> = snapshot
        .allowed_users
        .iter()
        .map(|username| username.to_lowercase())
        .collect();
    let mut display_names: BTreeMap<String, String> = BTreeMap::new();
    for username in &snapshot.allowed_users {
        let trimmed = username.trim();
        display_names
            .entry(trimmed.to_lowercase())
            .or_insert_with(|| trimmed.to_string());
    }
    let mut stats: HashMap<String, (i64, i64)> = HashMap::new();
    for entry in state.presence.list() {
        let username = entry.username.trim();
        let key = username.to_lowercase();
        display_names
            .entry(key.clone())
            .or_insert_with(|| username.to_string());
        let stat = stats.entry(key).or_default();
        stat.0 += 1;
        stat.1 += entry.tabs.len() as i64;
    }
    let items = display_names
        .into_iter()
        .map(|(key, username)| {
            let (active_clients, active_tabs) = stats.get(&key).copied().unwrap_or((0, 0));
            AdminUser {
                username,
                active_clients,
                active_tabs,
                policy_state: if allowed.contains(&key) {
                    "allowed".to_string()
                } else {
                    "observed".to_string()
                },
            }
        })
        .collect();
    Ok(Json(AdminUsersResponse {
        items,
        fingerprint: snapshot.fingerprint,
        observed_at: epoch_seconds(),
    }))
}

pub async fn add_user(
    State(state): State<Arc<AppState>>,
    Extension(identity): Extension<Identity>,
    Json(payload): Json<AdminUserCreate>,
) -> Result<Json<AdminUserAddResult>, ApiError> {
    identity.require_admin(state.ldap_enabled())?;
    let ldap = state
        .ldap
        .as_ref()
        .expect("administrator access implies an LDAP runtime");
    let username = normalize_username(&payload.username)?;
    if payload
        .expected_fingerprint
        .as_deref()
        .is_some_and(|value| value.len() > 128)
    {
        return Err(ApiError::unprocessable("expected_fingerprint is too long"));
    }
    let policy = ldap.policy.clone();
    let username_for_policy = username.clone();
    let expected = payload.expected_fingerprint.clone();
    let state_for_apply = Arc::clone(&state);
    let mutation = tokio::task::spawn_blocking(move || {
        injected_policy_panic();
        policy.mutate_with(&username_for_policy, true, expected.as_deref(), |allowed| {
            apply_live_allowlist(&state_for_apply, allowed)
        })
    })
    .await
    .map_err(|error| ApiError::internal(error.to_string()))?
    .map_err(policy_error)?;
    ldap.apply_mutation(mutation.allowed_users, mutation.fingerprint.clone());
    let state_for_restore = Arc::clone(&state);
    let username_for_restore = username.clone();
    tokio::task::spawn_blocking(move || state_for_restore.restore_ldap_user(&username_for_restore))
        .await
        .expect("restore LDAP user task");
    Ok(Json(AdminUserAddResult {
        ok: true,
        username,
        policy_state: "allowed".to_string(),
        restart_required: !state.ldap_embedded(),
        fingerprint: mutation.fingerprint,
    }))
}

pub async fn remove_user(
    State(state): State<Arc<AppState>>,
    Extension(identity): Extension<Identity>,
    Path(username): Path<String>,
    payload: Option<Json<AdminUserMutation>>,
) -> Result<Json<AdminUserRemovalResult>, ApiError> {
    identity.require_admin(state.ldap_enabled())?;
    let ldap = state
        .ldap
        .as_ref()
        .expect("administrator access implies an LDAP runtime");
    let username = normalize_username(&username)?;
    if ldap
        .config
        .admin_users
        .iter()
        .any(|admin| admin.to_lowercase() == username)
    {
        return Err(ApiError::conflict("Administrator users cannot be removed"));
    }
    let expected = payload
        .as_ref()
        .and_then(|Json(payload)| payload.expected_fingerprint.as_deref());
    let policy = ldap.policy.clone();
    let username_for_policy = username.clone();
    let expected = expected.map(str::to_string);
    let state_for_apply = Arc::clone(&state);
    let mutation = tokio::task::spawn_blocking(move || {
        injected_policy_panic();
        policy.mutate_with(
            &username_for_policy,
            false,
            expected.as_deref(),
            |allowed| apply_live_allowlist(&state_for_apply, allowed),
        )
    })
    .await
    .map_err(|error| ApiError::internal(error.to_string()))?
    .map_err(policy_error)?;
    ldap.apply_mutation(mutation.allowed_users, mutation.fingerprint.clone());
    let state_for_revoke = Arc::clone(&state);
    let username_for_revoke = username.clone();
    let revoked_sessions = tokio::task::spawn_blocking(move || {
        state_for_revoke.revoke_ldap_sessions(&username_for_revoke)
    })
    .await
    .expect("revoke LDAP sessions task");
    Ok(Json(AdminUserRemovalResult {
        ok: true,
        username,
        policy_state: "removed".to_string(),
        restart_required: !state.ldap_embedded(),
        revoked_sessions: revoked_sessions as i64,
        fingerprint: mutation.fingerprint,
    }))
}

#[cfg(feature = "ldap")]
fn apply_live_allowlist(
    state: &AppState,
    allowed: &[String],
) -> Result<(), crate::auth::PolicyError> {
    state.apply_ldap_allowlist(allowed).map_err(|error| {
        crate::auth::PolicyError::Unavailable(format!(
            "LDAP configuration could not be applied live: {error}"
        ))
    })
}

#[cfg(not(feature = "ldap"))]
fn apply_live_allowlist(
    _state: &AppState,
    _allowed: &[String],
) -> Result<(), crate::auth::PolicyError> {
    Ok(())
}

pub async fn activity(
    State(state): State<Arc<AppState>>,
    Extension(identity): Extension<Identity>,
    RawQuery(raw): RawQuery,
) -> Result<Json<AdminActivityResponse>, ApiError> {
    identity.require_admin(state.ldap_enabled())?;
    let params = parse_query(raw.as_deref());
    let limit = parse_range(&params, "limit", 100, 1, 500)?;
    let before_id = parse_optional_range(&params, "before_id", 1, i64::MAX)?;
    let status_code = parse_optional_range(&params, "status_code", 100, 599)?;
    let username = trimmed_param(&params, "username");
    let path = trimmed_param(&params, "path");
    let search = trimmed_param(&params, "search");
    let since = params
        .get("since")
        .and_then(|values| values.first())
        .cloned();
    let items = state
        .store
        .list_audit(
            username.as_deref(),
            since.as_deref(),
            limit,
            path.as_deref(),
            status_code,
            search.as_deref(),
            before_id,
        )
        .await?;
    let next_before_id = if items.len() as i64 == limit {
        items.last().map(|event| event.id)
    } else {
        None
    };
    Ok(Json(AdminActivityResponse {
        items,
        next_before_id,
        observed_at: epoch_seconds(),
    }))
}

pub async fn queries(
    State(state): State<Arc<AppState>>,
    Extension(identity): Extension<Identity>,
) -> Result<Json<AdminQueriesResponse>, ApiError> {
    identity.require_admin(state.ldap_enabled())?;
    Ok(Json(AdminQueriesResponse {
        items: state.queries.list(),
        observed_at: epoch_seconds(),
    }))
}

pub async fn presence(
    State(state): State<Arc<AppState>>,
    Extension(identity): Extension<Identity>,
) -> Result<Json<AdminPresenceResponse>, ApiError> {
    identity.require_admin(state.ldap_enabled())?;
    Ok(Json(AdminPresenceResponse {
        items: state.presence.list(),
        stale_after_seconds: crate::presence::PRESENCE_TTL.as_secs() as i64,
        observed_at: epoch_seconds(),
    }))
}

pub async fn retention(
    State(state): State<Arc<AppState>>,
    Extension(identity): Extension<Identity>,
    RawQuery(raw): RawQuery,
) -> Result<Json<AdminRetention>, ApiError> {
    identity.require_admin(state.ldap_enabled())?;
    let params = parse_query(raw.as_deref());
    let older_than_days = parse_range(
        &params,
        "older_than_days",
        30,
        MIN_RETENTION_DAYS,
        MAX_RETENTION_DAYS,
    )?;
    let cutoff = (Utc::now() - Duration::days(older_than_days))
        .to_rfc3339_opts(chrono::SecondsFormat::Micros, false);
    let eligible = state.store.count_audit_before(&cutoff).await?;
    Ok(Json(AdminRetention {
        older_than_days,
        minimum_age_days: MIN_RETENTION_DAYS,
        eligible_count: eligible,
        observed_at: epoch_seconds(),
    }))
}

pub async fn purge(
    State(state): State<Arc<AppState>>,
    Extension(identity): Extension<Identity>,
    Json(payload): Json<PurgeRequest>,
) -> Result<Json<AdminPurgeResult>, ApiError> {
    identity.require_admin(state.ldap_enabled())?;
    if !(MIN_RETENTION_DAYS..=MAX_RETENTION_DAYS).contains(&payload.older_than_days) {
        return Err(crate::api::validation_error(
            "older_than_days",
            &format!("Input should be between {MIN_RETENTION_DAYS} and {MAX_RETENTION_DAYS}"),
        ));
    }
    if payload.confirmation != "PURGE" {
        return Err(ApiError::bad_request("Type PURGE to confirm audit cleanup"));
    }
    let cutoff = (Utc::now() - Duration::days(payload.older_than_days))
        .to_rfc3339_opts(chrono::SecondsFormat::Micros, false);
    let deleted = state.store.purge_audit(&cutoff).await?;
    Ok(Json(AdminPurgeResult {
        deleted,
        older_than_days: payload.older_than_days,
        observed_at: epoch_seconds(),
    }))
}

fn normalize_username(username: &str) -> Result<String, ApiError> {
    let normalized = username.trim().to_lowercase();
    if !valid_username(&normalized) {
        return Err(ApiError::bad_request("Invalid LDAP username"));
    }
    Ok(normalized)
}

fn admin_store_error(error: crate::store::StoreError) -> ApiError {
    match error {
        crate::store::StoreError::BadCursor => ApiError::bad_request("Invalid cursor"),
        other => ApiError::from(other),
    }
}

#[cfg(feature = "test-faults")]
fn injected_policy_panic() {
    if std::env::var_os("LAGUN_TEST_POLICY_PANIC").is_some() {
        panic!("injected LDAP policy failure");
    }
}

#[cfg(not(feature = "test-faults"))]
fn injected_policy_panic() {}

fn policy_error(error: crate::auth::PolicyError) -> ApiError {
    match error {
        crate::auth::PolicyError::Conflict(message) => ApiError::conflict(message),
        crate::auth::PolicyError::Unavailable(message)
        | crate::auth::PolicyError::Invalid(message) => ApiError::service_unavailable(message),
    }
}

fn parse_query(raw: Option<&str>) -> HashMap<String, Vec<String>> {
    let mut params: HashMap<String, Vec<String>> = HashMap::new();
    if let Some(raw) = raw {
        for (key, value) in url::form_urlencoded::parse(raw.as_bytes()) {
            params
                .entry(key.into_owned())
                .or_default()
                .push(value.into_owned());
        }
    }
    params
}

fn trimmed_param(params: &HashMap<String, Vec<String>>, key: &str) -> Option<String> {
    params
        .get(key)
        .and_then(|values| values.first())
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
}

fn parse_range(
    params: &HashMap<String, Vec<String>>,
    key: &str,
    default: i64,
    minimum: i64,
    maximum: i64,
) -> Result<i64, ApiError> {
    let Some(value) = params.get(key).and_then(|values| values.first()) else {
        return Ok(default);
    };
    let parsed = value.parse::<i64>().map_err(|_| {
        crate::api::validation_error(
            key,
            &format!("Input should be between {minimum} and {maximum}"),
        )
    })?;
    if parsed < minimum || parsed > maximum {
        return Err(crate::api::validation_error(
            key,
            &format!("Input should be between {minimum} and {maximum}"),
        ));
    }
    Ok(parsed)
}

fn parse_optional_range(
    params: &HashMap<String, Vec<String>>,
    key: &str,
    minimum: i64,
    maximum: i64,
) -> Result<Option<i64>, ApiError> {
    let Some(value) = params.get(key).and_then(|values| values.first()) else {
        return Ok(None);
    };
    let parsed = value.parse::<i64>().map_err(|_| {
        crate::api::validation_error(
            key,
            &format!("Input should be between {minimum} and {maximum}"),
        )
    })?;
    if parsed < minimum || parsed > maximum {
        return Err(crate::api::validation_error(
            key,
            &format!("Input should be between {minimum} and {maximum}"),
        ));
    }
    Ok(Some(parsed))
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
    use super::*;

    #[test]
    fn store_errors_map_bad_cursors_and_other_failures() {
        let cursor = admin_store_error(crate::store::StoreError::BadCursor);
        assert_eq!(cursor.status, axum::http::StatusCode::BAD_REQUEST);
        let other = admin_store_error(crate::store::StoreError::Other("boom".into()));
        assert_eq!(other.status, axum::http::StatusCode::INTERNAL_SERVER_ERROR);
    }

    #[test]
    fn usernames_are_trimmed_lowercased_and_validated() {
        assert_eq!(normalize_username("  Alice ").unwrap(), "alice");
        assert!(normalize_username("").is_err());
        assert!(normalize_username("   ").is_err());
        assert!(normalize_username(&"x".repeat(129)).is_err());
        assert!(normalize_username("bad\0name").is_err());
    }

    #[test]
    fn policy_errors_map_to_conflict_or_unavailable() {
        let conflict = policy_error(crate::auth::PolicyError::Conflict("changed".into()));
        assert_eq!(conflict.status, axum::http::StatusCode::CONFLICT);
        assert_eq!(conflict.to_string(), "changed");
        for error in [
            crate::auth::PolicyError::Unavailable("unavailable".into()),
            crate::auth::PolicyError::Invalid("invalid".into()),
        ] {
            let api = policy_error(error);
            assert_eq!(api.status, axum::http::StatusCode::SERVICE_UNAVAILABLE);
        }
    }

    #[test]
    fn query_parameters_are_parsed_and_trimmed() {
        assert!(parse_query(None).is_empty());
        let params = parse_query(Some("limit=10&user=alice&user=bob&empty=&space=+x+"));
        assert_eq!(params["limit"], vec!["10".to_string()]);
        assert_eq!(params["user"], vec!["alice".to_string(), "bob".to_string()]);
        assert_eq!(trimmed_param(&params, "user").as_deref(), Some("alice"));
        assert_eq!(trimmed_param(&params, "empty"), None);
        assert_eq!(trimmed_param(&params, "space").as_deref(), Some("x"));
        assert_eq!(trimmed_param(&params, "missing"), None);
    }

    #[test]
    fn ranges_default_and_reject_bad_values() {
        let params = parse_query(Some(
            "limit=50&bad=x&low=0&high=1000&optional=5&optional_bad=x",
        ));
        assert_eq!(parse_range(&params, "limit", 100, 1, 500).unwrap(), 50);
        assert_eq!(parse_range(&params, "missing", 100, 1, 500).unwrap(), 100);
        assert!(parse_range(&params, "bad", 100, 1, 500).is_err());
        assert!(parse_range(&params, "low", 100, 1, 500).is_err());
        assert!(parse_range(&params, "high", 100, 1, 500).is_err());
        assert_eq!(
            parse_optional_range(&params, "optional", 1, 10).unwrap(),
            Some(5)
        );
        assert_eq!(
            parse_optional_range(&params, "missing", 1, 10).unwrap(),
            None
        );
        assert!(parse_optional_range(&params, "optional_bad", 1, 10).is_err());
        assert!(parse_optional_range(&params, "high", 1, 10).is_err());
    }

    #[cfg(feature = "ldap")]
    #[tokio::test]
    async fn remove_last_allowed_user_fails_closed_and_rolls_back() {
        let directory = tempfile::tempdir().unwrap();
        let policy_path = directory.path().join("ldapgate.yaml");
        std::fs::write(&policy_path, include_str!("../../tests/fixtures/ldap.yaml")).unwrap();
        let config = Arc::new(crate::config::Config {
            db_path: directory.path().join("lagun.db"),
            sqlite_busy: std::time::Duration::from_millis(10),
            sqlite_pool_size: 1,
            audit_warning_interval: std::time::Duration::from_secs(60),
            pool_max_size: 1,
            global_connection_limit: 1,
            acquire_timeout: std::time::Duration::from_secs(1),
            pool_idle: std::time::Duration::from_secs(1),
            pool_reap_interval: std::time::Duration::from_secs(1),
            pool_close_grace: std::time::Duration::from_secs(1),
            db_healthcheck_interval: std::time::Duration::from_secs(1),
            query_max_runtime: std::time::Duration::from_secs(1),
            query_max_result_rows: 10,
            export_max_runtime: std::time::Duration::from_secs(1),
            export_max_concurrency: 1,
            export_queue_timeout: std::time::Duration::from_secs(1),
            bulk_max_statements: 1,
            bulk_max_body_bytes: 1024,
            bulk_max_statement_bytes: 1024,
            bulk_lock_wait_timeout: 1,
            bulk_max_runtime: std::time::Duration::from_secs(1),
            import_max_file_bytes: 1024,
            import_max_runtime: std::time::Duration::from_secs(1),
            import_max_batch_bytes: 1024,
            import_max_statement_bytes: 1024,
            allowed_db_hosts: Vec::new(),
            ldap: Some(crate::config::LdapConfig {
                proxy_mode: false,
                config_path: policy_path,
                trusted_proxies: vec![],
                user_header: "x-forwarded-user".into(),
                admin_users: vec!["bob".into()],
                connections_config: None,
            }),
            log_file: None,
            dev: false,
            static_dir: None,
            crypto: crate::config::CryptoConfig {
                keyring_service: "lagun-admin-test".into(),
                keyring_account: "unused".into(),
                fallback_key_path: directory.path().join("master.key"),
                disable_keyring: true,
            },
        });
        let state = AppState::new(config).await.unwrap();
        let admin = Identity {
            username: Some("bob".into()),
            admin: true,
        };
        let error = remove_user(
            State(state.clone()),
            Extension(admin),
            Path("alice".to_string()),
            None,
        )
        .await
        .unwrap_err();
        assert_eq!(error.status, axum::http::StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(
            state.ldap.as_ref().unwrap().allowed_users(),
            vec!["alice".to_string()]
        );
        state.shutdown().await;
    }
}
