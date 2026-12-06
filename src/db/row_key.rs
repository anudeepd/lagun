//! Pick the columns that identify one row for grid writes.

use serde_json::Value;

type IndexColumns = (String, Vec<(Option<String>, String)>);

#[derive(Debug, Clone)]
pub struct RowKey {
    pub columns: Vec<String>,
    pub kind: String,
}

pub const ROW_KEY_SQL: &str = "SELECT INDEX_NAME, COLUMN_NAME, NULLABLE \
    FROM information_schema.STATISTICS \
    WHERE TABLE_SCHEMA = {database} AND TABLE_NAME = {table} AND NON_UNIQUE = 0 \
    ORDER BY INDEX_NAME, SEQ_IN_INDEX";

/// The shortest usable unique key, preferring the primary key.
pub fn select_row_key(rows: &[Vec<Value>]) -> Option<RowKey> {
    let mut indexes: Vec<IndexColumns> = Vec::new();
    for row in rows {
        let Some(name) = row.first().and_then(Value::as_str) else {
            continue;
        };
        let column = row.get(1).and_then(Value::as_str).map(str::to_string);
        let nullable = row
            .get(2)
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        if let Some((_, columns)) = indexes.iter_mut().find(|(index, _)| index == name) {
            columns.push((column, nullable));
        } else {
            indexes.push((name.to_string(), vec![(column, nullable)]));
        }
    }
    let mut candidates: Vec<(u8, usize, String, RowKey)> = Vec::new();
    for (name, columns) in indexes {
        if columns.iter().any(|(column, _)| column.is_none()) {
            continue;
        }
        if columns
            .iter()
            .any(|(_, nullable)| nullable.eq_ignore_ascii_case("YES"))
        {
            continue;
        }
        let names: Vec<String> = columns
            .into_iter()
            .map(|(column, _)| column.unwrap_or_default())
            .collect();
        let is_primary = name.eq_ignore_ascii_case("PRIMARY");
        candidates.push((
            if is_primary { 0 } else { 1 },
            names.len(),
            name,
            RowKey {
                columns: names,
                kind: if is_primary { "primary" } else { "unique" }.to_string(),
            },
        ));
    }
    candidates.sort_by(|left, right| {
        left.0
            .cmp(&right.0)
            .then(left.1.cmp(&right.1))
            .then(left.2.cmp(&right.2))
    });
    candidates.into_iter().next().map(|(_, _, _, key)| key)
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn picks_the_shortest_non_nullable_unique_key() {
        let rows = vec![
            vec![json!("PRIMARY"), json!("id"), json!("")],
            vec![json!("email"), json!("email"), json!("")],
            vec![json!("email"), json!("tenant"), json!("")],
            vec![json!("short"), json!("code"), json!("")],
        ];
        let key = select_row_key(&rows).expect("key");
        assert_eq!(key.kind, "primary");
        assert_eq!(key.columns, vec!["id"]);

        let rows = vec![
            vec![json!("b_index"), json!("b"), json!("")],
            vec![json!("a_index"), json!("a"), json!("")],
            vec![json!("longer"), json!("x"), json!("")],
            vec![json!("longer"), json!("y"), json!("")],
        ];
        let key = select_row_key(&rows).expect("key");
        assert_eq!(key.kind, "unique");
        assert_eq!(key.columns, vec!["a"]);

        // Equal length and no primary: name breaks the tie.
        let rows = vec![
            vec![json!("zeta"), json!("z"), json!("")],
            vec![json!("alpha"), json!("a"), json!("")],
        ];
        assert_eq!(select_row_key(&rows).unwrap().columns, vec!["a"]);
    }

    #[test]
    fn skips_nullable_incomplete_and_malformed_rows() {
        assert!(select_row_key(&[]).is_none());
        assert!(select_row_key(&[vec![json!(1)]]).is_none());
        assert!(select_row_key(&[vec![json!("idx"), json!(1), json!("")]]).is_none());
        // Missing nullable cell defaults to a non-nullable empty string.
        assert_eq!(
            select_row_key(&[vec![json!("idx"), json!("id")]])
                .unwrap()
                .columns,
            vec!["id"]
        );
        // Any nullable column disqualifies the index.
        assert!(
            select_row_key(&[
                vec![json!("idx"), json!("a"), json!("")],
                vec![json!("idx"), json!("b"), json!("YES")],
            ])
            .is_none()
        );
        // A row with a missing column name disqualifies the whole index.
        assert!(
            select_row_key(&[
                vec![json!("idx"), json!("a"), json!("")],
                vec![json!("idx"), json!(null), json!("")],
            ])
            .is_none()
        );
        // Non-string index names are ignored entirely.
        assert!(select_row_key(&[vec![json!(3), json!("id"), json!("")]]).is_none());
    }

    #[test]
    fn primary_wins_even_when_a_unique_key_is_shorter() {
        let rows = vec![
            vec![json!("uniq"), json!("u"), json!("")],
            vec![json!("PRIMARY"), json!("a"), json!("")],
            vec![json!("PRIMARY"), json!("b"), json!("")],
        ];
        let key = select_row_key(&rows).unwrap();
        assert_eq!(key.kind, "primary");
        assert_eq!(key.columns, vec!["a", "b"]);
    }
}
