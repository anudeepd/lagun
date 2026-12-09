//! Ephemeral browser workspace presence.

use std::sync::Arc;

use axum::Json;
use axum::extract::{Extension, Path, State};

use crate::auth::Identity;
use crate::error::ApiError;
use crate::models::{PresenceAck, PresenceRemovalResult, PresenceUpdate};
use crate::state::AppState;

use super::validation_error;

pub async fn update_presence(
    State(state): State<Arc<AppState>>,
    Extension(identity): Extension<Identity>,
    Json(payload): Json<PresenceUpdate>,
) -> Result<Json<PresenceAck>, ApiError> {
    validate(&payload, state.config.query_max_result_rows)?;
    let username = identity.username.as_deref().unwrap_or("local");
    let seen_at = state.presence.update(username, payload);
    Ok(Json(PresenceAck { ok: true, seen_at }))
}

pub async fn delete_presence(
    State(state): State<Arc<AppState>>,
    Extension(identity): Extension<Identity>,
    Path(client_id): Path<String>,
) -> Json<PresenceRemovalResult> {
    let username = identity.username.as_deref().unwrap_or("local");
    state.presence.remove(username, &client_id);
    Json(PresenceRemovalResult { ok: true })
}

fn validate(payload: &PresenceUpdate, max_rows: u64) -> Result<(), ApiError> {
    if payload.client_id.is_empty() || payload.client_id.chars().count() > 128 {
        return Err(validation_error(
            "client_id",
            "String should have between 1 and 128 characters",
        ));
    }
    if payload
        .active_tab_id
        .as_ref()
        .is_some_and(|value| value.chars().count() > 128)
    {
        return Err(validation_error(
            "active_tab_id",
            "String should have at most 128 characters",
        ));
    }
    if payload.tabs.len() > 100 {
        return Err(validation_error(
            "tabs",
            "List should have at most 100 items",
        ));
    }
    for tab in &payload.tabs {
        for (field, value, minimum, maximum) in [
            ("id", &tab.id, 1usize, 128usize),
            ("type", &tab.kind, 1, 32),
            ("label", &tab.label, 0, 200),
            ("session_id", &tab.session_id, 1, 128),
        ] {
            let length = value.chars().count();
            if length < minimum || length > maximum {
                return Err(validation_error(field, "Invalid length"));
            }
        }
        for (field, value) in [
            ("database", tab.database.as_ref()),
            ("table", tab.table.as_ref()),
            ("view", tab.view.as_ref()),
        ] {
            if value.is_some_and(|value| value.chars().count() > 128) {
                return Err(validation_error(
                    field,
                    "String should have at most 128 characters",
                ));
            }
        }
        if tab
            .global_search
            .as_ref()
            .is_some_and(|value| value.chars().count() > 1000)
        {
            return Err(validation_error(
                "global_search",
                "String should have at most 1000 characters",
            ));
        }
        if tab
            .where_filter
            .as_ref()
            .is_some_and(|value| value.chars().count() > 32000)
        {
            return Err(validation_error(
                "where_filter",
                "String should have at most 32000 characters",
            ));
        }
        if let Some(row_limit) = tab.row_limit
            && (row_limit < 1 || row_limit as u64 > max_rows)
        {
            return Err(validation_error(
                "row_limit",
                &format!("Input should be between 1 and {max_rows}"),
            ));
        }
    }
    Ok(())
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
    use super::*;

    fn payload() -> PresenceUpdate {
        PresenceUpdate {
            client_id: "c1".into(),
            active_tab_id: Some("t1".into()),
            tabs: vec![crate::models::PresenceTab {
                id: "t1".into(),
                kind: "query".into(),
                label: "Query".into(),
                session_id: "s1".into(),
                database: Some("app".into()),
                table: None,
                view: None,
                global_search: None,
                where_filter: None,
                row_limit: Some(10),
            }],
        }
    }

    #[test]
    fn valid_presence_passes_validation() {
        assert!(validate(&payload(), 100).is_ok());
    }

    #[test]
    fn client_and_active_tab_bounds_are_enforced() {
        let mut value = payload();
        value.client_id.clear();
        assert!(validate(&value, 100).is_err());
        value.client_id = "x".repeat(129);
        assert!(validate(&value, 100).is_err());
        value.client_id = "c1".into();
        value.active_tab_id = Some("x".repeat(129));
        assert!(validate(&value, 100).is_err());
        value.active_tab_id = None;
        assert!(validate(&value, 100).is_ok());
    }

    #[test]
    fn tab_count_and_field_lengths_are_bounded() {
        let mut value = payload();
        value.tabs = (0..101)
            .map(|index| crate::models::PresenceTab {
                id: format!("t{index}"),
                kind: "query".into(),
                label: "Q".into(),
                session_id: "s".into(),
                database: None,
                table: None,
                view: None,
                global_search: None,
                where_filter: None,
                row_limit: None,
            })
            .collect();
        assert!(validate(&value, 100).is_err());

        let mutations: Vec<fn(&mut crate::models::PresenceTab)> = vec![
            |tab| tab.id.clear(),
            |tab| tab.id = "x".repeat(129),
            |tab| tab.kind.clear(),
            |tab| tab.kind = "x".repeat(33),
            |tab| tab.label = "x".repeat(201),
            |tab| tab.session_id.clear(),
            |tab| tab.session_id = "x".repeat(129),
            |tab| tab.database = Some("x".repeat(129)),
            |tab| tab.table = Some("x".repeat(129)),
            |tab| tab.view = Some("x".repeat(129)),
            |tab| tab.global_search = Some("x".repeat(1001)),
            |tab| tab.where_filter = Some("x".repeat(32_001)),
            |tab| tab.row_limit = Some(0),
            |tab| tab.row_limit = Some(101),
        ];
        for (index, mutate) in mutations.into_iter().enumerate() {
            let mut value = payload();
            mutate(&mut value.tabs[0]);
            assert!(validate(&value, 100).is_err(), "case {index}");
        }
        let mut value = payload();
        value.tabs[0].row_limit = Some(100);
        assert!(validate(&value, 100).is_ok());
        let mut value = payload();
        value.tabs[0].row_limit = None;
        assert!(validate(&value, 100).is_ok());
    }
}
