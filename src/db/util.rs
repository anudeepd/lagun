//! SQL identifier quoting, literal escaping, and DDL value validation.

use std::sync::LazyLock;

use regex::Regex;
use serde_json::Value;

pub const SYSTEM_DBS: [&str; 4] = ["information_schema", "performance_schema", "sys", "mysql"];

const VALID_ENGINES: [&str; 9] = [
    "InnoDB",
    "MyISAM",
    "MEMORY",
    "CSV",
    "ARCHIVE",
    "BLACKHOLE",
    "MERGE",
    "FEDERATED",
    "NDB",
];
const VALID_INDEX_TYPES: [&str; 4] = ["BTREE", "HASH", "FULLTEXT", "SPATIAL"];

static CHARSET_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[a-zA-Z0-9_]+$").expect("charset regex"));
static COL_TYPE_FORBIDDEN: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"[;'\"\\]|--"#).expect("type forbidden regex"));
static COL_TYPE_DANGEROUS: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)\b(SELECT|INSERT|UPDATE|DELETE|DROP|ALTER|CREATE|UNION|INTO|FROM|WHERE|EXEC)\b",
    )
    .expect("type keyword regex")
});
static DEFAULT_EXPRESSION_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)^(?:(?:CURRENT_TIMESTAMP|CURRENT_DATE|CURRENT_TIME|LOCALTIME|LOCALTIMESTAMP)(?:\([0-6]?\))?|(?:UUID|RAND)\(\))$",
    )
    .expect("default expression regex")
});
static DEFAULT_TIMESTAMP_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)^CURRENT_TIMESTAMP(?:\([0-6]?\))?$").expect("timestamp regex")
});

/// Quote a MySQL identifier. A backtick is the only character that can escape
/// the quoting, so doubling it is injection-safe for any legal name.
pub fn quote_ident(name: &str) -> Result<String, ValueError> {
    if name.is_empty() || name.contains('\0') {
        return Err(ValueError::new(format!("Invalid identifier: {name:?}")));
    }
    Ok(format!("`{}`", name.replace('`', "``")))
}

#[derive(Debug, Clone)]
pub struct ValueError(String);

impl ValueError {
    pub fn new(message: impl Into<String>) -> Self {
        Self(message.into())
    }
}

impl std::fmt::Display for ValueError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.0)
    }
}

impl std::error::Error for ValueError {}

pub fn validate_engine(engine: &str) -> Result<String, ValueError> {
    VALID_ENGINES
        .iter()
        .find(|valid| valid.eq_ignore_ascii_case(engine))
        .map(|valid| valid.to_string())
        .ok_or_else(|| ValueError::new(format!("Unknown engine: {engine:?}")))
}

pub fn validate_index_type(index_type: &str) -> Result<String, ValueError> {
    VALID_INDEX_TYPES
        .iter()
        .find(|valid| valid.eq_ignore_ascii_case(index_type))
        .map(|valid| valid.to_string())
        .ok_or_else(|| ValueError::new(format!("Unknown index type: {index_type:?}")))
}

pub fn validate_charset(charset: &str) -> Result<String, ValueError> {
    if !CHARSET_RE.is_match(charset) {
        return Err(ValueError::new(format!("Invalid charset: {charset:?}")));
    }
    Ok(charset.to_string())
}

pub fn validate_collation(collation: &str) -> Result<String, ValueError> {
    if !CHARSET_RE.is_match(collation) {
        return Err(ValueError::new(format!("Invalid collation: {collation:?}")));
    }
    Ok(collation.to_string())
}

pub fn validate_col_type(column_type: &str) -> Result<String, ValueError> {
    if COL_TYPE_FORBIDDEN.is_match(column_type) || COL_TYPE_DANGEROUS.is_match(column_type) {
        return Err(ValueError::new(format!(
            "Invalid column type: {column_type:?}"
        )));
    }
    Ok(column_type.to_string())
}

/// Escape a string for inside a single-quoted SQL literal (without the quotes).
pub fn escape_string_literal(value: &str) -> Result<String, ValueError> {
    if value.contains(';') || value.contains("--") || value.contains("/*") {
        return Err(ValueError::new(format!(
            "Value contains disallowed characters: {value:?}"
        )));
    }
    Ok(value.replace('\\', "\\\\").replace('\'', "''"))
}

/// A safe DEFAULT clause for a column definition.
pub fn format_default_clause(value: Option<&str>, literal: bool) -> Result<String, ValueError> {
    let Some(value) = value else {
        return Ok(String::new());
    };
    let stripped = value.trim();
    if literal {
        return Ok(format!(" DEFAULT '{}'", escape_string_literal(value)?));
    }
    if stripped.eq_ignore_ascii_case("NULL") {
        return Ok(format!(" DEFAULT {stripped}"));
    }
    if DEFAULT_EXPRESSION_RE.is_match(stripped) {
        let expression = if DEFAULT_TIMESTAMP_RE.is_match(stripped) {
            stripped.to_string()
        } else {
            format!("({stripped})")
        };
        return Ok(format!(" DEFAULT {expression}"));
    }
    Ok(format!(" DEFAULT '{}'", escape_string_literal(value)?))
}

/// Serialize a JSON value as a lossless MySQL literal.
pub fn escape_json_value(value: &Value) -> Result<String, ValueError> {
    match value {
        Value::Null => Ok("NULL".to_string()),
        Value::Bool(flag) => Ok(if *flag { "1" } else { "0" }.to_string()),
        // serde_json numbers are always finite integers or floats.
        Value::Number(number) => Ok(number.to_string()),
        Value::String(text) => escape_string(text),
        other => escape_string(&serde_json::to_string(other).unwrap_or_default()),
    }
}

/// Escape a string for a JSON/MySQL text literal. String values cannot fail to
/// escape, unlike arbitrary JSON numbers.
pub fn escape_json_string(value: &str) -> String {
    if value.contains('\\') || value.contains('\0') || value.contains('\u{1a}') {
        let hex: String = value
            .as_bytes()
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect();
        return format!("CONVERT(0x{hex} USING utf8mb4)");
    }
    format!("'{}'", value.replace('\'', "''"))
}

fn escape_string(value: &str) -> Result<String, ValueError> {
    if value.contains('\\') || value.contains('\0') || value.contains('\u{1a}') {
        let hex: String = value
            .as_bytes()
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect();
        return Ok(format!("CONVERT(0x{hex} USING utf8mb4)"));
    }
    Ok(format!("'{}'", value.replace('\'', "''")))
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
    use super::*;

    #[test]
    fn quotes_backticks() {
        assert_eq!(quote_ident("a`b").unwrap(), "`a``b`");
        assert!(quote_ident("").is_err());
        assert!(quote_ident("bad\0name").is_err());
        assert!(quote_ident("plain name").unwrap().starts_with('`'));
    }

    #[test]
    fn escapes_values() {
        assert_eq!(escape_json_value(&Value::Null).unwrap(), "NULL");
        assert_eq!(
            escape_json_value(&Value::String("O'Brien".into())).unwrap(),
            "'O''Brien'"
        );
        assert_eq!(
            escape_json_value(&Value::String("C:\\x".into())).unwrap(),
            "CONVERT(0x433a5c78 USING utf8mb4)"
        );
        assert_eq!(escape_json_string("O'Brien"), "'O''Brien'");
        assert_eq!(
            escape_json_string("a\0b"),
            "CONVERT(0x610062 USING utf8mb4)"
        );
        assert_eq!(
            escape_json_string("C:\\x"),
            "CONVERT(0x433a5c78 USING utf8mb4)"
        );
        assert_eq!(
            escape_json_string("a\u{1a}b"),
            "CONVERT(0x611a62 USING utf8mb4)"
        );
        assert_eq!(
            escape_string("a\0b").unwrap(),
            "CONVERT(0x610062 USING utf8mb4)"
        );
        assert_eq!(
            escape_string("a\u{1a}b").unwrap(),
            "CONVERT(0x611a62 USING utf8mb4)"
        );
        assert_eq!(escape_string("plain").unwrap(), "'plain'");
    }

    #[test]
    fn validates_types() {
        assert!(validate_col_type("VARCHAR(255) UNSIGNED").is_ok());
        assert!(validate_col_type("INT; DROP TABLE x").is_err());
        assert!(validate_col_type("VARCHAR('x')").is_err());
    }

    #[test]
    fn validates_engines_indexes_and_charsets() {
        assert_eq!(validate_engine("innodb").expect("engine"), "InnoDB");
        assert!(validate_engine("rocket").is_err());
        assert_eq!(validate_index_type("hash").expect("index"), "HASH");
        assert!(validate_index_type("btree-ish").is_err());
        assert_eq!(validate_charset("utf8mb4").expect("charset"), "utf8mb4");
        assert!(validate_charset("utf8 mb4").is_err());
        assert_eq!(
            validate_collation("utf8mb4_unicode_ci").expect("collation"),
            "utf8mb4_unicode_ci"
        );
        assert!(validate_collation("bad-collation").is_err());
        assert!(validate_col_type("SELECT * FROM t").is_err());
        assert!(validate_col_type("INT--x").is_err());
        assert!(validate_col_type("INT UNION SELECT").is_err());
        assert!(validate_col_type("DECIMAL(10,2)").is_ok());
    }

    #[test]
    fn escapes_literals_and_defaults() {
        assert_eq!(
            escape_string_literal("O'Brien").expect("literal"),
            "O''Brien"
        );
        assert_eq!(escape_string_literal("a\\b").expect("backslash"), "a\\\\b");
        assert!(escape_string_literal("a;b").is_err());
        assert!(escape_string_literal("a--b").is_err());
        assert!(escape_string_literal("a/*b").is_err());

        assert_eq!(format_default_clause(None, false).expect("none"), "");
        assert_eq!(
            format_default_clause(Some("x"), true).expect("literal"),
            " DEFAULT 'x'"
        );
        assert_eq!(
            format_default_clause(Some("NULL"), false).expect("null"),
            " DEFAULT NULL"
        );
        assert_eq!(
            format_default_clause(Some("CURRENT_TIMESTAMP"), false).expect("timestamp"),
            " DEFAULT CURRENT_TIMESTAMP"
        );
        assert_eq!(
            format_default_clause(Some("CURRENT_TIMESTAMP(6)"), false).expect("precision"),
            " DEFAULT CURRENT_TIMESTAMP(6)"
        );
        assert_eq!(
            format_default_clause(Some("UUID()"), false).expect("uuid"),
            " DEFAULT (UUID())"
        );
        assert_eq!(
            format_default_clause(Some("RAND()"), false).expect("rand"),
            " DEFAULT (RAND())"
        );
        assert_eq!(
            format_default_clause(Some("plain"), false).expect("plain"),
            " DEFAULT 'plain'"
        );
        assert_eq!(
            format_default_clause(Some(" CURRENT_DATE "), false).expect("date"),
            " DEFAULT (CURRENT_DATE)"
        );
        assert_eq!(
            format_default_clause(Some("localtime"), false).expect("localtime"),
            " DEFAULT (localtime)"
        );
        assert!(format_default_clause(Some("a;b"), false).is_err());
        assert_eq!(
            format_default_clause(Some("O'Brien"), true).expect("literal quote"),
            " DEFAULT 'O''Brien'"
        );
        assert!(format_default_clause(Some("a;b"), true).is_err());
    }

    #[test]
    fn escapes_json_scalars_and_structures() {
        assert_eq!(escape_json_value(&Value::Bool(true)).expect("bool"), "1");
        assert_eq!(escape_json_value(&Value::Bool(false)).expect("bool"), "0");
        assert_eq!(escape_json_value(&Value::from(42)).expect("int"), "42");
        assert_eq!(
            escape_json_value(&Value::from(u64::MAX)).expect("uint"),
            u64::MAX.to_string()
        );
        assert_eq!(escape_json_value(&Value::from(1.5)).expect("float"), "1.5");
        assert_eq!(
            escape_json_value(&Value::String("a\0b".into())).expect("nul"),
            "CONVERT(0x610062 USING utf8mb4)"
        );
        assert_eq!(
            escape_json_value(&serde_json::json!({"a": 1})).expect("object"),
            "'{\"a\":1}'"
        );
        let error = ValueError::new("bad");
        assert_eq!(error.to_string(), "bad");
        assert!(std::error::Error::source(&error).is_none());
    }
}
