//! SQL text analysis and script splitting.
//!
//! Both are pure string functions. The scanner knows MySQL's comments, quoted
//! identifiers, strings, executable comments, and parentheses, which is enough
//! to answer the questions the HTTP layer asks without running the statement.

pub mod split;

mod analysis;
mod ast;

pub use analysis::{
    AnalysisToken, TokenKind, add_row_limit, is_exempt_schema, is_result_producing,
    referenced_schemas, statement_kind, target_database, target_table, tokenize,
    top_level_keywords, unwrap_executable_comments,
};

#[derive(Debug, Clone)]
pub struct SqlError(pub String);

impl std::fmt::Display for SqlError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.0)
    }
}

impl std::error::Error for SqlError {}

pub fn require_scope(
    statement: &str,
    current_database: Option<&str>,
    scope: Option<&std::collections::HashSet<String>>,
    default_db_allowed: bool,
) -> Result<(), SqlError> {
    let Some(scope) = scope else {
        return Ok(());
    };
    for schema in referenced_schemas(statement) {
        if analysis::is_exempt_schema(&schema) {
            continue;
        }
        if !scope.contains(&schema) {
            return Err(SqlError(format!(
                "Database '{schema}' is not in this connection's allowed databases."
            )));
        }
    }
    if !default_db_allowed
        && let Some(database) = current_database
        && !database.is_empty()
        && !scope.contains(database)
    {
        return Err(SqlError(format!(
            "Database '{database}' is not in this connection's allowed databases."
        )));
    }
    Ok(())
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
    use super::*;
    use std::collections::HashSet;

    fn scope(databases: &[&str]) -> HashSet<String> {
        databases.iter().map(|value| value.to_string()).collect()
    }

    #[test]
    fn errors_display_their_message() {
        assert_eq!(SqlError("bad".into()).to_string(), "bad");
        assert!(std::error::Error::source(&SqlError("bad".into())).is_none());
    }

    #[test]
    fn require_scope_checks_references_and_current_database() {
        // No scope means no restrictions.
        assert!(require_scope("SELECT * FROM other.t", None, None, false).is_ok());

        let allowed = scope(&["dev"]);
        assert!(require_scope("SELECT * FROM dev.t", Some("dev"), Some(&allowed), false).is_ok());
        assert!(
            require_scope(
                "SELECT * FROM information_schema.tables",
                Some("dev"),
                Some(&allowed),
                false
            )
            .is_ok()
        );
        assert!(
            require_scope("SELECT * FROM other.t", Some("dev"), Some(&allowed), false)
                .unwrap_err()
                .to_string()
                .contains("other")
        );

        // Unqualified statements still check the current database.
        assert!(require_scope("SELECT 1", Some("other"), Some(&allowed), false).is_err());
        assert!(require_scope("SELECT 1", Some("other"), Some(&allowed), true).is_ok());
        assert!(require_scope("SELECT 1", Some(""), Some(&allowed), false).is_ok());
        assert!(require_scope("SELECT 1", None, Some(&allowed), false).is_ok());
        assert!(require_scope("SELECT 1", Some("dev"), Some(&allowed), false).is_ok());
        assert!(
            require_scope("SELECT * FROM sys.x", Some("other"), Some(&allowed), false).is_err()
        );
    }
}
