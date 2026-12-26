//! MySQL value -> JSON serialization.
//!
//! The grid's contract is defined by what the Python driver produced:
//! integers beyond JavaScript's safe range become strings, DECIMAL stays an
//! exact string, binary values become `0x…`, and dates use MySQL's textual
//! forms (`YYYY-MM-DD HH:MM:SS[.ffffff]`).

use mysql_async::consts::ColumnType;
use mysql_async::{Column, Value};
use serde_json::{Number, Value as Json};

const JS_MAX_SAFE_INTEGER: i64 = 9_007_199_254_740_991;

pub fn columns_to_names(columns: &[Column]) -> Vec<String> {
    columns
        .iter()
        .map(|column| column.name_str().into_owned())
        .collect()
}

pub fn row_to_json(row: &mysql_async::Row) -> Vec<Json> {
    let columns = row.columns_ref();
    (0..row.len())
        .map(|index| match row.as_ref(index) {
            Some(value) => value_to_json(value, &columns[index]),
            None => Json::Null,
        })
        .collect()
}

pub fn value_to_json(value: &Value, column: &Column) -> Json {
    match value {
        Value::NULL => Json::Null,
        Value::Int(number) => {
            if number.unsigned_abs() > JS_MAX_SAFE_INTEGER as u64 {
                Json::String(number.to_string())
            } else {
                Json::Number(Number::from(*number))
            }
        }
        Value::UInt(number) => {
            if *number > JS_MAX_SAFE_INTEGER as u64 {
                Json::String(number.to_string())
            } else {
                Json::Number(Number::from(*number))
            }
        }
        Value::Float(number) => float_json(*number as f64),
        Value::Double(number) => float_json(*number),
        Value::Date(year, month, day, hour, minute, second, micros) => {
            if *year == 0 {
                return Json::Null;
            }
            if matches!(
                column.column_type(),
                ColumnType::MYSQL_TYPE_DATE | ColumnType::MYSQL_TYPE_NEWDATE
            ) {
                Json::String(format!("{year:04}-{month:02}-{day:02}"))
            } else {
                let base =
                    format!("{year:04}-{month:02}-{day:02} {hour:02}:{minute:02}:{second:02}");
                if *micros == 0 {
                    Json::String(base)
                } else {
                    Json::String(format!("{base}.{micros:06}"))
                }
            }
        }
        Value::Time(negative, days, hours, minutes, seconds, micros) => Json::String(
            format_mysql_time(*negative, *days, *hours, *minutes, *seconds, *micros),
        ),
        Value::Bytes(bytes) => bytes_to_json(bytes, column),
    }
}

fn float_json(number: f64) -> Json {
    Number::from_f64(number)
        .map(Json::Number)
        // MySQL cannot produce NaN or infinity, but a malformed server response
        // must not take the process down.
        .unwrap_or(Json::Null)
}

fn bytes_to_json(bytes: &[u8], column: &Column) -> Json {
    use ColumnType::*;
    let column_type = column.column_type();
    let is_binary = column.character_set() == 63;
    let unsigned = column
        .flags()
        .contains(mysql_async::consts::ColumnFlags::UNSIGNED_FLAG);
    match column_type {
        MYSQL_TYPE_TINY | MYSQL_TYPE_SHORT | MYSQL_TYPE_INT24 | MYSQL_TYPE_LONG
        | MYSQL_TYPE_LONGLONG | MYSQL_TYPE_YEAR => {
            let text = String::from_utf8_lossy(bytes);
            if let Ok(value) = text.parse::<i64>() {
                if value.unsigned_abs() > JS_MAX_SAFE_INTEGER as u64 {
                    return Json::String(text.into_owned());
                }
                return Json::Number(Number::from(value));
            }
            if text.parse::<u64>().is_ok() {
                // Reaching this point means the value is above i64::MAX, so it
                // is necessarily outside JavaScript's safe integer range.
                return Json::String(text.into_owned());
            }
            Json::String(text.into_owned())
        }
        MYSQL_TYPE_FLOAT | MYSQL_TYPE_DOUBLE => String::from_utf8_lossy(bytes)
            .parse::<f64>()
            .map(float_json)
            .unwrap_or_else(|_| Json::String(String::from_utf8_lossy(bytes).into_owned())),
        MYSQL_TYPE_BIT | MYSQL_TYPE_GEOMETRY => hex_json(bytes),
        MYSQL_TYPE_DECIMAL | MYSQL_TYPE_NEWDECIMAL => {
            Json::String(String::from_utf8_lossy(bytes).into_owned())
        }
        MYSQL_TYPE_TINY_BLOB
        | MYSQL_TYPE_MEDIUM_BLOB
        | MYSQL_TYPE_LONG_BLOB
        | MYSQL_TYPE_BLOB
        | MYSQL_TYPE_STRING
        | MYSQL_TYPE_VAR_STRING
        | MYSQL_TYPE_VARCHAR => {
            if is_binary {
                hex_json(bytes)
            } else {
                Json::String(String::from_utf8_lossy(bytes).into_owned())
            }
        }
        _ => {
            let _ = unsigned;
            Json::String(String::from_utf8_lossy(bytes).into_owned())
        }
    }
}

fn hex_json(bytes: &[u8]) -> Json {
    let mut value = String::with_capacity(2 + bytes.len() * 2);
    value.push_str("0x");
    for byte in bytes {
        use std::fmt::Write;
        let _ = write!(value, "{byte:02x}");
    }
    Json::String(value)
}

/// Render a TIME value the way MySQL does: `±HHH:MM:SS[.ffffff]`.
pub fn format_mysql_time(
    negative: bool,
    days: u32,
    hours: u8,
    minutes: u8,
    seconds: u8,
    micros: u32,
) -> String {
    let total_hours = days as u64 * 24 + hours as u64;
    let sign = if negative { "-" } else { "" };
    let base = format!("{sign}{total_hours:02}:{minutes:02}:{seconds:02}");
    if micros == 0 {
        base
    } else {
        format!("{base}.{micros:06}")
    }
}

/// Render a driver value as a lossless MySQL literal, matching the Python
/// export path (integers raw, strings quoted, binary as `0x…`, dates quoted).
pub fn value_to_sql_literal(value: &Value, column: &Column) -> String {
    use ColumnType::*;
    let column_type = column.column_type();
    let is_binary = column.character_set() == 63;
    match value {
        Value::NULL => "NULL".to_string(),
        Value::Int(number) => number.to_string(),
        Value::UInt(number) => number.to_string(),
        Value::Float(number) => number_json(*number as f64),
        Value::Double(number) => number_json(*number),
        Value::Date(year, month, day, hour, minute, second, micros) => {
            if *year == 0 {
                return "NULL".to_string();
            }
            let text = if matches!(column_type, MYSQL_TYPE_DATE | MYSQL_TYPE_NEWDATE) {
                format!("{year:04}-{month:02}-{day:02}")
            } else if *micros == 0 {
                format!("{year:04}-{month:02}-{day:02} {hour:02}:{minute:02}:{second:02}")
            } else {
                format!(
                    "{year:04}-{month:02}-{day:02} {hour:02}:{minute:02}:{second:02}.{micros:06}"
                )
            };
            quote_text(&text)
        }
        Value::Time(negative, days, hours, minutes, seconds, micros) => quote_text(
            &format_mysql_time(*negative, *days, *hours, *minutes, *seconds, *micros),
        ),
        Value::Bytes(bytes) => match column_type {
            MYSQL_TYPE_TINY | MYSQL_TYPE_SHORT | MYSQL_TYPE_INT24 | MYSQL_TYPE_LONG
            | MYSQL_TYPE_LONGLONG | MYSQL_TYPE_YEAR => String::from_utf8_lossy(bytes).into_owned(),
            MYSQL_TYPE_FLOAT | MYSQL_TYPE_DOUBLE => String::from_utf8_lossy(bytes)
                .parse::<f64>()
                .map(number_json)
                .unwrap_or_else(|_| quote_text(&String::from_utf8_lossy(bytes))),
            MYSQL_TYPE_DECIMAL | MYSQL_TYPE_NEWDECIMAL => {
                quote_text(&String::from_utf8_lossy(bytes))
            }
            MYSQL_TYPE_BIT | MYSQL_TYPE_GEOMETRY => hex_literal(bytes),
            MYSQL_TYPE_TINY_BLOB
            | MYSQL_TYPE_MEDIUM_BLOB
            | MYSQL_TYPE_LONG_BLOB
            | MYSQL_TYPE_BLOB
            | MYSQL_TYPE_STRING
            | MYSQL_TYPE_VAR_STRING
            | MYSQL_TYPE_VARCHAR => {
                if is_binary {
                    hex_literal(bytes)
                } else {
                    quote_text(&String::from_utf8_lossy(bytes))
                }
            }
            _ => quote_text(&String::from_utf8_lossy(bytes)),
        },
    }
}

fn number_json(number: f64) -> String {
    Number::from_f64(number)
        .map(|value| value.to_string())
        .unwrap_or_else(|| "NULL".to_string())
}

fn hex_literal(bytes: &[u8]) -> String {
    let mut rendered = String::with_capacity(2 + bytes.len() * 2);
    rendered.push_str("0x");
    for byte in bytes {
        use std::fmt::Write;
        let _ = write!(rendered, "{byte:02x}");
    }
    rendered
}

fn quote_text(value: &str) -> String {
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

/// Decode the grid's `0x…` text for a binary column back into bytes.
pub fn decode_hex_literal(value: &str) -> Option<Vec<u8>> {
    let rest = value
        .strip_prefix("0x")
        .or_else(|| value.strip_prefix("0X"))?;
    if rest.len() % 2 != 0 {
        return None;
    }
    let mut bytes = Vec::with_capacity(rest.len() / 2);
    for index in (0..rest.len()).step_by(2) {
        let byte = u8::from_str_radix(&rest[index..index + 2], 16).ok()?;
        bytes.push(byte);
    }
    Some(bytes)
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
    use super::*;

    #[test]
    fn formats_time_values() {
        assert_eq!(format_mysql_time(false, 0, 12, 34, 56, 0), "12:34:56");
        assert_eq!(format_mysql_time(true, 1, 2, 3, 4, 5), "-26:03:04.000005");
    }

    #[test]
    fn decodes_grid_hex() {
        assert_eq!(decode_hex_literal("0x00ff"), Some(vec![0, 255]));
        assert_eq!(decode_hex_literal("0x1"), None);
        assert_eq!(decode_hex_literal("plain"), None);
    }

    #[test]
    fn row_to_json_treats_a_taken_value_as_null() {
        use std::sync::Arc;

        use mysql_common::row::new_row_raw;

        let columns = vec![
            Column::new(ColumnType::MYSQL_TYPE_LONG).with_name(b"a"),
            Column::new(ColumnType::MYSQL_TYPE_LONG).with_name(b"b"),
        ];
        let row = new_row_raw(vec![None, Some(Value::Int(2))], Arc::from(columns));
        assert_eq!(row_to_json(&row), vec![Json::Null, Json::Number(2.into())]);
    }

    fn column(kind: ColumnType) -> Column {
        Column::new(kind)
    }

    fn binary_column(kind: ColumnType) -> Column {
        Column::new(kind).with_character_set(63)
    }

    #[test]
    fn columns_and_scalar_values_serialize() {
        let columns = vec![
            Column::new(ColumnType::MYSQL_TYPE_LONG).with_name(b"a"),
            Column::new(ColumnType::MYSQL_TYPE_VARCHAR).with_name(b"b"),
        ];
        assert_eq!(columns_to_names(&columns), vec!["a", "b"]);

        let plain = column(ColumnType::MYSQL_TYPE_LONG);
        assert_eq!(value_to_json(&Value::NULL, &plain), Json::Null);
        assert_eq!(
            value_to_json(&Value::Int(42), &plain),
            Json::Number(42.into())
        );
        assert_eq!(
            value_to_json(&Value::Int(JS_MAX_SAFE_INTEGER + 1), &plain),
            Json::String((JS_MAX_SAFE_INTEGER + 1).to_string())
        );
        assert_eq!(
            value_to_json(&Value::Int(-(JS_MAX_SAFE_INTEGER + 1)), &plain),
            Json::String((-(JS_MAX_SAFE_INTEGER + 1)).to_string())
        );
        assert_eq!(
            value_to_json(&Value::UInt(7), &plain),
            Json::Number(7.into())
        );
        assert_eq!(
            value_to_json(&Value::UInt(u64::MAX), &plain),
            Json::String(u64::MAX.to_string())
        );
        assert_eq!(
            value_to_json(&Value::Float(1.5), &plain),
            Json::Number(Number::from_f64(1.5).unwrap())
        );
        assert_eq!(value_to_json(&Value::Float(f32::NAN), &plain), Json::Null);
        assert_eq!(
            value_to_json(&Value::Double(2.5), &plain),
            Json::Number(Number::from_f64(2.5).unwrap())
        );

        assert_eq!(
            value_to_json(&Value::Date(0, 1, 1, 0, 0, 0, 0), &plain),
            Json::Null
        );
        assert_eq!(
            value_to_json(
                &Value::Date(2024, 2, 3, 4, 5, 6, 0),
                &column(ColumnType::MYSQL_TYPE_DATE)
            ),
            Json::String("2024-02-03".into())
        );
        assert_eq!(
            value_to_json(
                &Value::Date(2024, 2, 3, 4, 5, 6, 0),
                &column(ColumnType::MYSQL_TYPE_DATETIME)
            ),
            Json::String("2024-02-03 04:05:06".into())
        );
        assert_eq!(
            value_to_json(
                &Value::Date(2024, 2, 3, 4, 5, 6, 123),
                &column(ColumnType::MYSQL_TYPE_DATETIME)
            ),
            Json::String("2024-02-03 04:05:06.000123".into())
        );
        assert_eq!(
            value_to_json(&Value::Time(true, 1, 2, 3, 4, 5), &plain),
            Json::String("-26:03:04.000005".into())
        );
    }

    #[test]
    fn bytes_serialize_by_column_type() {
        let int = column(ColumnType::MYSQL_TYPE_LONG);
        assert_eq!(
            value_to_json(&Value::Bytes(b"42".to_vec()), &int),
            Json::Number(42.into())
        );
        assert_eq!(
            value_to_json(
                &Value::Bytes((JS_MAX_SAFE_INTEGER + 1).to_string().into_bytes()),
                &int
            ),
            Json::String((JS_MAX_SAFE_INTEGER + 1).to_string())
        );
        assert_eq!(
            value_to_json(&Value::Bytes(u64::MAX.to_string().into_bytes()), &int),
            Json::String(u64::MAX.to_string())
        );
        assert_eq!(
            value_to_json(&Value::Bytes(b"not-a-number".to_vec()), &int),
            Json::String("not-a-number".into())
        );
        assert_eq!(
            value_to_json(
                &Value::Bytes(b"42".to_vec()),
                &column(ColumnType::MYSQL_TYPE_YEAR)
            ),
            Json::Number(42.into())
        );

        let float = column(ColumnType::MYSQL_TYPE_DOUBLE);
        assert_eq!(
            value_to_json(&Value::Bytes(b"1.25".to_vec()), &float),
            Json::Number(Number::from_f64(1.25).unwrap())
        );
        assert_eq!(
            value_to_json(&Value::Bytes(b"bad".to_vec()), &float),
            Json::String("bad".into())
        );
        assert_eq!(
            value_to_json(
                &Value::Bytes(b"1.25".to_vec()),
                &column(ColumnType::MYSQL_TYPE_FLOAT)
            ),
            Json::Number(Number::from_f64(1.25).unwrap())
        );
        assert_eq!(
            value_to_json(
                &Value::Bytes(vec![0, 255]),
                &column(ColumnType::MYSQL_TYPE_BIT)
            ),
            Json::String("0x00ff".into())
        );
        assert_eq!(
            value_to_json(
                &Value::Bytes(vec![1, 2]),
                &column(ColumnType::MYSQL_TYPE_GEOMETRY)
            ),
            Json::String("0x0102".into())
        );
        assert_eq!(
            value_to_json(
                &Value::Bytes(b"12.30".to_vec()),
                &column(ColumnType::MYSQL_TYPE_DECIMAL)
            ),
            Json::String("12.30".into())
        );
        assert_eq!(
            value_to_json(
                &Value::Bytes(b"12.30".to_vec()),
                &column(ColumnType::MYSQL_TYPE_NEWDECIMAL)
            ),
            Json::String("12.30".into())
        );
        for kind in [
            ColumnType::MYSQL_TYPE_TINY_BLOB,
            ColumnType::MYSQL_TYPE_MEDIUM_BLOB,
            ColumnType::MYSQL_TYPE_LONG_BLOB,
            ColumnType::MYSQL_TYPE_BLOB,
        ] {
            assert_eq!(
                value_to_json(&Value::Bytes(vec![0, 255]), &binary_column(kind)),
                Json::String("0x00ff".into())
            );
        }
        assert_eq!(
            value_to_json(
                &Value::Bytes(b"text".to_vec()),
                &column(ColumnType::MYSQL_TYPE_BLOB)
            ),
            Json::String("text".into())
        );
        for kind in [
            ColumnType::MYSQL_TYPE_STRING,
            ColumnType::MYSQL_TYPE_VAR_STRING,
            ColumnType::MYSQL_TYPE_VARCHAR,
        ] {
            assert_eq!(
                value_to_json(&Value::Bytes(vec![0, 255]), &binary_column(kind)),
                Json::String("0x00ff".into())
            );
            assert_eq!(
                value_to_json(&Value::Bytes(b"text".to_vec()), &column(kind)),
                Json::String("text".into())
            );
        }
    }

    #[test]
    fn sql_literals_quote_and_hex_escape() {
        let plain = column(ColumnType::MYSQL_TYPE_LONG);
        assert_eq!(value_to_sql_literal(&Value::NULL, &plain), "NULL");
        assert_eq!(value_to_sql_literal(&Value::Int(-1), &plain), "-1");
        assert_eq!(value_to_sql_literal(&Value::UInt(1), &plain), "1");
        assert_eq!(value_to_sql_literal(&Value::Float(1.5), &plain), "1.5");
        assert_eq!(value_to_sql_literal(&Value::Double(2.5), &plain), "2.5");
        assert_eq!(
            value_to_sql_literal(&Value::Float(f32::NAN), &plain),
            "NULL"
        );
        assert_eq!(
            value_to_sql_literal(&Value::Date(0, 1, 1, 0, 0, 0, 0), &plain),
            "NULL"
        );
        assert_eq!(
            value_to_sql_literal(
                &Value::Date(2024, 1, 2, 3, 4, 5, 0),
                &column(ColumnType::MYSQL_TYPE_DATE)
            ),
            "'2024-01-02'"
        );
        assert_eq!(
            value_to_sql_literal(
                &Value::Date(2024, 1, 2, 3, 4, 5, 0),
                &column(ColumnType::MYSQL_TYPE_DATETIME)
            ),
            "'2024-01-02 03:04:05'"
        );
        assert_eq!(
            value_to_sql_literal(
                &Value::Date(2024, 1, 2, 3, 4, 5, 6),
                &column(ColumnType::MYSQL_TYPE_DATETIME)
            ),
            "'2024-01-02 03:04:05.000006'"
        );
        assert_eq!(
            value_to_sql_literal(&Value::Time(false, 0, 1, 2, 3, 0), &plain),
            "'01:02:03'"
        );
        assert_eq!(
            value_to_sql_literal(&Value::Bytes(b"42".to_vec()), &plain),
            "42"
        );
        assert_eq!(
            value_to_sql_literal(
                &Value::Bytes(b"1.5".to_vec()),
                &column(ColumnType::MYSQL_TYPE_DOUBLE)
            ),
            "1.5"
        );
        assert_eq!(
            value_to_sql_literal(
                &Value::Bytes(b"bad".to_vec()),
                &column(ColumnType::MYSQL_TYPE_DOUBLE)
            ),
            "'bad'"
        );
        assert_eq!(
            value_to_sql_literal(
                &Value::Bytes(b"12.30".to_vec()),
                &column(ColumnType::MYSQL_TYPE_DECIMAL)
            ),
            "'12.30'"
        );
        assert_eq!(
            value_to_sql_literal(
                &Value::Bytes(vec![0, 255]),
                &column(ColumnType::MYSQL_TYPE_BIT)
            ),
            "0x00ff"
        );
        for kind in [
            ColumnType::MYSQL_TYPE_TINY_BLOB,
            ColumnType::MYSQL_TYPE_MEDIUM_BLOB,
            ColumnType::MYSQL_TYPE_LONG_BLOB,
            ColumnType::MYSQL_TYPE_BLOB,
            ColumnType::MYSQL_TYPE_STRING,
            ColumnType::MYSQL_TYPE_VAR_STRING,
            ColumnType::MYSQL_TYPE_VARCHAR,
        ] {
            assert_eq!(
                value_to_sql_literal(&Value::Bytes(vec![0, 255]), &binary_column(kind)),
                "0x00ff",
                "{kind:?}"
            );
        }
        assert_eq!(
            value_to_sql_literal(
                &Value::Bytes(b"text".to_vec()),
                &column(ColumnType::MYSQL_TYPE_BLOB)
            ),
            "'text'"
        );

        assert_eq!(quote_text("plain"), "'plain'");
        assert_eq!(quote_text("O'Brien"), "'O''Brien'");
        assert_eq!(quote_text("a\\b"), "CONVERT(0x615c62 USING utf8mb4)");
        assert_eq!(quote_text("a\0b"), "CONVERT(0x610062 USING utf8mb4)");
        assert_eq!(quote_text("a\u{1a}b"), "CONVERT(0x611a62 USING utf8mb4)");
    }

    #[test]
    fn hex_decoding_handles_prefix_case_and_invalid_digits() {
        assert_eq!(decode_hex_literal("0X00fF"), Some(vec![0, 255]));
        assert_eq!(decode_hex_literal("0x"), Some(Vec::new()));
        assert_eq!(decode_hex_literal("0xzz"), None);
        assert_eq!(decode_hex_literal("0x0g"), None);
    }
}
