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
        Value::Number(number) => {
            if let Some(integer) = number.as_i64() {
                Ok(integer.to_string())
            } else if let Some(integer) = number.as_u64() {
                Ok(integer.to_string())
            } else if let Some(float) = number.as_f64() {
                if !float.is_finite() {
                    return Err(ValueError::new(format!(
                        "MySQL cannot represent non-finite float {float:?}"
                    )));
                }
                Ok(number.to_string())
            } else {
                Err(ValueError::new("unsupported number"))
            }
        }
        Value::String(text) => escape_string(text),
        other => escape_string(&serde_json::to_string(other).unwrap_or_default()),
    }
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
mod tests {
    use super::*;

    #[test]
    fn quotes_backticks() {
        assert_eq!(quote_ident("a`b").unwrap(), "`a``b`");
        assert!(quote_ident("").is_err());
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
    }

    #[test]
    fn validates_types() {
        assert!(validate_col_type("VARCHAR(255) UNSIGNED").is_ok());
        assert!(validate_col_type("INT; DROP TABLE x").is_err());
        assert!(validate_col_type("VARCHAR('x')").is_err());
    }
}
