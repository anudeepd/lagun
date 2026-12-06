//! Opportunistic AST enrichment for schema-reference checks.
//!
//! Script splitting and statement classification stay on the token scanner.
//! This module only tries to add table references that the scanner can miss,
//! such as `DELETE ... USING` sources. A parse failure, or a statement over the
//! size cap, returns `None` and leaves the token result untouched.

use std::collections::BTreeSet;
use std::ops::ControlFlow;

use sqlparser::ast::{ObjectName, ObjectNamePart, Statement, Visit, Visitor};
use sqlparser::dialect::MySqlDialect;
use sqlparser::parser::Parser;

/// Parsing is a scope-check hardening pass, not part of executing the query.
/// Large bulk statements keep the token result instead of paying for a full
/// grammar parse on every request.
const MAX_AST_BYTES: usize = 16 * 1024;

#[cfg(test)]
thread_local! {
    static PARSER_PANIC: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

#[cfg(test)]
fn set_parser_panic(value: bool) {
    PARSER_PANIC.with(|flag| flag.set(value));
}

/// Schema-qualified table references found by the MySQL grammar.
///
/// Returns `None` when the statement is too large or `sqlparser` rejects it.
/// Callers union the result with the token scanner, so a parser gap can never
/// hide a reference the scanner already found.
pub(super) fn referenced_schemas(statement: &str) -> Option<BTreeSet<String>> {
    if statement.len() > MAX_AST_BYTES {
        return None;
    }
    let unwrapped = super::unwrap_executable_comments(statement);
    // A parser bug must not take down a request. If it panics, the token
    // scanner result is still used, exactly as for a syntax error.
    let statements = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        #[cfg(test)]
        if PARSER_PANIC.with(|value| value.get()) {
            panic!("injected parser panic");
        }
        Parser::parse_sql(&MySqlDialect {}, &unwrapped)
    }))
    .ok()?
    .ok()?;
    let mut visitor = SchemaVisitor::default();
    for statement in &statements {
        let _ = statement.visit(&mut visitor);
    }
    Some(visitor.schemas)
}

#[derive(Default)]
struct SchemaVisitor {
    schemas: BTreeSet<String>,
}

impl SchemaVisitor {
    fn add(&mut self, name: &ObjectName) {
        if name.0.len() < 2 {
            return;
        }
        self.schemas.extend(
            name.0
                .first()
                .and_then(ObjectNamePart::as_ident)
                .map(|part| part.value.clone()),
        );
    }
}

impl Visitor for SchemaVisitor {
    type Break = ();

    fn pre_visit_relation(&mut self, relation: &ObjectName) -> ControlFlow<()> {
        self.add(relation);
        ControlFlow::Continue(())
    }

    fn pre_visit_statement(&mut self, statement: &Statement) -> ControlFlow<()> {
        // CALL is a function name rather than a table factor, but its schema
        // still belongs to the statement's read scope.
        if let Statement::Call(function) = statement {
            self.add(&function.name);
        }
        ControlFlow::Continue(())
    }
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
    use super::*;

    fn ast_schemas(sql: &str) -> Option<Vec<String>> {
        referenced_schemas(sql).map(|schemas| schemas.into_iter().collect())
    }

    #[test]
    fn finds_delete_using_sources_and_describe_targets() {
        assert_eq!(
            ast_schemas("DELETE FROM items USING items JOIN outside.audit ON items.id = audit.id"),
            Some(vec!["outside".to_string()])
        );
        assert_eq!(
            ast_schemas("DESCRIBE outside.audit"),
            Some(vec!["outside".to_string()])
        );
        assert_eq!(
            ast_schemas("CALL outside.refresh_items()"),
            Some(vec!["outside".to_string()])
        );
    }

    #[test]
    fn keeps_cte_bodies_and_ignores_aliases() {
        let schemas = ast_schemas(
            "WITH recent AS (SELECT id FROM outside.audit) SELECT * FROM recent AS alias",
        )
        .expect("parsed");
        assert_eq!(schemas, vec!["outside".to_string()]);
        assert_eq!(
            ast_schemas("SELECT * FROM dev.items AS outside"),
            Some(vec!["dev".to_string()])
        );
    }

    #[test]
    fn does_not_treat_aliases_columns_or_literals_as_schemas() {
        assert_eq!(
            ast_schemas("SELECT outside.id FROM dev.t AS outside"),
            Some(vec!["dev".to_string()])
        );
        assert_eq!(
            ast_schemas("SELECT 'outside.audit' FROM dev.t"),
            Some(vec!["dev".to_string()])
        );
        assert_eq!(
            ast_schemas("SELECT * FROM (SELECT * FROM dev.t) AS outside"),
            Some(vec!["dev".to_string()])
        );
        assert_eq!(
            ast_schemas("SELECT * FROM `dev`.`t`"),
            Some(vec!["dev".to_string()])
        );
    }

    #[test]
    fn finds_sources_in_joins_and_insert_selects() {
        assert_eq!(
            ast_schemas(
                "UPDATE dev.items JOIN outside.audit ON items.id = audit.id SET items.id = 1"
            ),
            Some(vec!["dev".to_string(), "outside".to_string()])
        );
        assert_eq!(
            ast_schemas("INSERT INTO dev.items SELECT id FROM outside.audit"),
            Some(vec!["dev".to_string(), "outside".to_string()])
        );
    }

    #[test]
    fn exposes_executable_comments_to_the_grammar() {
        assert_eq!(
            ast_schemas("/*!50000 SELECT * FROM outside.audit */"),
            Some(vec!["outside".to_string()])
        );
    }

    #[test]
    fn returns_none_when_the_grammar_cannot_parse_the_statement() {
        assert!(ast_schemas("SELECT * FROM outside.audit WHERE (").is_none());
        assert!(ast_schemas("DELIMITER $$\nSELECT 1$$").is_none());
    }

    #[test]
    fn falls_back_above_the_size_cap() {
        let padding = "x".repeat(MAX_AST_BYTES);
        let sql = format!("SELECT '{padding}' FROM outside.audit");
        assert!(ast_schemas(&sql).is_none());
        let token = super::super::analysis::token_referenced_schemas(&sql);
        assert!(token.contains("outside"), "{token:?}");
        assert_eq!(super::super::analysis::referenced_schemas(&sql), token);
    }

    #[test]
    fn parse_failures_preserve_the_token_result_exactly() {
        for sql in [
            "SELECT * FROM other_db.t WHERE (",
            "DELIMITER $$\nSELECT 1$$",
            "SELECT * FROM other_db.t /* unterminated",
        ] {
            let token = super::super::analysis::token_referenced_schemas(sql);
            let combined = super::super::analysis::referenced_schemas(sql);
            assert_eq!(combined, token, "{sql}");
        }
    }

    #[test]
    fn never_drops_a_reference_the_token_scanner_found() {
        let fixtures = [
            "SELECT * FROM other.t JOIN x ON x.id = other.t.id",
            "USE other_db",
            "SELECT * FROM t JOIN u ON a.b = c.d",
            "DROP VIEW IF EXISTS other_db.v",
            "CREATE TABLE t LIKE other_db.source",
            "CREATE TABLE t (id INT, FOREIGN KEY (id) REFERENCES other_db.source(id))",
            "SELECT 1--(SELECT COUNT(*) FROM other_db.users)",
            "SELECT `view`.id FROM t",
            "/*!50000 SELECT * FROM other_db.t */",
            "DELETE FROM items USING items JOIN other_db.audit ON items.id = audit.id",
        ];
        for sql in fixtures {
            let token = super::super::analysis::token_referenced_schemas(sql);
            let combined = super::super::analysis::referenced_schemas(sql);
            assert!(
                token.is_subset(&combined),
                "{sql}: token {token:?} vs combined {combined:?}"
            );
        }
    }

    #[test]
    fn parser_panics_fall_back_to_the_token_scanner() {
        set_parser_panic(true);
        assert_eq!(referenced_schemas("SELECT 1"), None);
        set_parser_panic(false);
        assert!(referenced_schemas("SELECT 1").is_some());
    }
}
