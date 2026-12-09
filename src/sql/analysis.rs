//! Token-based SQL analysis.

use std::collections::BTreeSet;

const RESULT_PRODUCING_KINDS: [&str; 4] = ["SELECT", "WITH", "TABLE", "VALUES"];
const WRITE_KINDS: [&str; 5] = ["INSERT", "UPDATE", "DELETE", "REPLACE", "MERGE"];
const TARGET_VERBS: [&str; 10] = [
    "INSERT", "UPDATE", "DELETE", "REPLACE", "MERGE", "CREATE", "DROP", "ALTER", "TRUNCATE",
    "RENAME",
];
const TABLE_REF_KEYWORDS: [&str; 19] = [
    "FROM",
    "JOIN",
    "INTO",
    "UPDATE",
    "TABLE",
    "TABLES",
    "VIEW",
    "TRIGGER",
    "PROCEDURE",
    "FUNCTION",
    "EVENT",
    "STRAIGHT_JOIN",
    "TO",
    "LOCK",
    "LOAD",
    "ON",
    "LIKE",
    "REFERENCES",
    "USING",
];
const INDEX_STATEMENT_WORDS: [&str; 2] = ["DROP", "CREATE"];
const EXEMPT_SCHEMAS: [&str; 3] = ["information_schema", "performance_schema", "sys"];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TokenKind {
    Word,
    Identifier,
    String,
    Number,
    Symbol(char),
}

#[derive(Debug, Clone)]
pub struct AnalysisToken {
    pub text: String,
    pub kind: TokenKind,
    pub start: usize,
    pub end: usize,
    pub depth: usize,
}

impl AnalysisToken {
    fn is_word(&self, expected: &str) -> bool {
        self.kind == TokenKind::Word && self.text.eq_ignore_ascii_case(expected)
    }

    fn is_symbol(&self, expected: char) -> bool {
        self.kind == TokenKind::Symbol(expected)
    }
}

/// One lexical pass over a statement. Comments are skipped; executable
/// comments have already been unwrapped by the caller.
pub fn tokenize(sql: &str) -> Vec<AnalysisToken> {
    let bytes = sql.as_bytes();
    let mut tokens = Vec::new();
    let mut index = 0usize;
    let mut depth = 0usize;
    while index < bytes.len() {
        let byte = bytes[index];
        if byte.is_ascii_whitespace() {
            index += 1;
            continue;
        }
        // Comments (ordinary and MySQL's `-- ` form).
        if byte == b'#' {
            while index < bytes.len() && bytes[index] != b'\n' {
                index += 1;
            }
            continue;
        }
        // MySQL only treats `--` as a comment when whitespace, a control byte,
        // or the end of input follows it.
        let line_comment = matches!(
            (
                byte,
                bytes.get(index + 1).copied(),
                bytes.get(index + 2).copied()
            ),
            (b'-', Some(b'-'), None | Some(0..=b' '))
        );
        if line_comment {
            while index < bytes.len() && bytes[index] != b'\n' {
                index += 1;
            }
            continue;
        }
        if byte == b'/' && index + 1 < bytes.len() && bytes[index + 1] == b'*' {
            index += 2;
            while index + 1 < bytes.len() && !(bytes[index] == b'*' && bytes[index + 1] == b'/') {
                index += 1;
            }
            index = (index + 2).min(bytes.len());
            continue;
        }
        if byte == b'\'' || byte == b'"' {
            let quote = byte;
            let start = index;
            index += 1;
            while index < bytes.len() {
                if bytes[index] == b'\\' {
                    index += 2;
                    continue;
                }
                if bytes[index] == quote {
                    if index + 1 < bytes.len() && bytes[index + 1] == quote {
                        index += 2;
                        continue;
                    }
                    index += 1;
                    break;
                }
                index += 1;
            }
            tokens.push(AnalysisToken {
                text: sql[start..index.min(bytes.len())].to_string(),
                kind: TokenKind::String,
                start,
                end: index.min(bytes.len()),
                depth,
            });
            continue;
        }
        if byte == b'`' {
            let start = index;
            index += 1;
            let mut value = String::new();
            while index < bytes.len() {
                if bytes[index] == b'`' {
                    if index + 1 < bytes.len() && bytes[index + 1] == b'`' {
                        value.push('`');
                        index += 2;
                        continue;
                    }
                    index += 1;
                    break;
                }
                let character = sql[index..].chars().next().unwrap_or('`');
                value.push(character);
                index += character.len_utf8();
            }
            tokens.push(AnalysisToken {
                text: value,
                kind: TokenKind::Identifier,
                start,
                end: index.min(bytes.len()),
                depth,
            });
            continue;
        }
        if byte.is_ascii_digit() {
            let start = index;
            while index < bytes.len()
                && (bytes[index].is_ascii_digit()
                    || bytes[index] == b'.'
                    || bytes[index] == b'e'
                    || bytes[index] == b'E'
                    || bytes[index] == b'+'
                    || bytes[index] == b'-')
            {
                index += 1;
            }
            tokens.push(AnalysisToken {
                text: sql[start..index].to_string(),
                kind: TokenKind::Number,
                start,
                end: index,
                depth,
            });
            continue;
        }
        if byte.is_ascii_alphabetic() || byte == b'_' || byte == b'$' || byte >= 0x80 {
            let start = index;
            while index < bytes.len() {
                let current = bytes[index];
                if current.is_ascii_alphanumeric()
                    || current == b'_'
                    || current == b'$'
                    || current >= 0x80
                {
                    index += 1;
                } else {
                    break;
                }
            }
            tokens.push(AnalysisToken {
                text: sql[start..index].to_string(),
                kind: TokenKind::Word,
                start,
                end: index,
                depth,
            });
            continue;
        }
        let start = index;
        index += 1;
        let character = byte as char;
        let token_depth = if character == ')' {
            depth = depth.saturating_sub(1);
            depth
        } else {
            depth
        };
        if character == '(' {
            depth += 1;
        }
        tokens.push(AnalysisToken {
            text: character.to_string(),
            kind: TokenKind::Symbol(character),
            start,
            end: index,
            depth: token_depth,
        });
    }
    tokens
}

/// Mask ordinary comments with spaces while keeping executable-comment bodies.
/// Byte offsets are preserved, so the result can be sliced alongside the input.
pub fn unwrap_executable_comments(sql: &str) -> String {
    let bytes = sql.as_bytes();
    let mut output = bytes.to_vec();
    let mut index = 0usize;
    while index < bytes.len() {
        let byte = bytes[index];
        if byte == b'\'' || byte == b'"' || byte == b'`' {
            index = skip_quoted(bytes, index, byte);
            continue;
        }
        if byte == b'#' {
            let start = index;
            while index < bytes.len() && bytes[index] != b'\n' {
                index += 1;
            }
            blank(&mut output, start, index);
            continue;
        }
        if byte == b'-' && index + 1 < bytes.len() && bytes[index + 1] == b'-' {
            let after = bytes.get(index + 2).copied();
            if after.is_none()
                || after.is_some_and(|value| value.is_ascii_whitespace() || value < 32)
            {
                let start = index;
                while index < bytes.len() && bytes[index] != b'\n' {
                    index += 1;
                }
                blank(&mut output, start, index);
                continue;
            }
        }
        if byte == b'/' && index + 1 < bytes.len() && bytes[index + 1] == b'*' {
            let start = index;
            let executable = bytes.get(index + 2) == Some(&b'!');
            let mut end = index + 2;
            while end + 1 < bytes.len() && !(bytes[end] == b'*' && bytes[end + 1] == b'/') {
                end += 1;
            }
            let closed = end + 1 < bytes.len();
            end = if closed { end + 2 } else { bytes.len() };
            if executable {
                // Blank `/*!` plus the optional version number, keep the body,
                // and blank the closing `*/` when present.
                let mut body = (index + 3).min(end);
                while body < end && (bytes[body].is_ascii_digit() || bytes[body] == b' ') {
                    body += 1;
                }
                blank(&mut output, start, body);
                if closed {
                    let close = end.saturating_sub(2);
                    blank(&mut output, close, end);
                }
            } else {
                blank(&mut output, start, end);
            }
            index = end;
            continue;
        }
        index += 1;
    }
    String::from_utf8_lossy(&output).into_owned()
}

fn skip_quoted(bytes: &[u8], mut index: usize, quote: u8) -> usize {
    index += 1;
    while index < bytes.len() {
        if bytes[index] == b'\\' && quote != b'`' {
            index += 2;
            continue;
        }
        if bytes[index] == quote {
            if index + 1 < bytes.len() && bytes[index + 1] == quote {
                index += 2;
                continue;
            }
            return index + 1;
        }
        index += 1;
    }
    index
}

fn blank(output: &mut [u8], start: usize, end: usize) {
    for byte in output.iter_mut().take(end).skip(start) {
        if *byte != b'\n' {
            *byte = b' ';
        }
    }
}

pub fn statement_kind(statement: &str) -> Option<String> {
    let unwrapped = unwrap_executable_comments(statement);
    tokenize(&unwrapped)
        .into_iter()
        .find(|token| token.depth == 0 && token.kind == TokenKind::Word)
        .map(|token| token.text.to_ascii_uppercase())
}

pub fn top_level_keywords(statement: &str) -> Vec<String> {
    let unwrapped = unwrap_executable_comments(statement);
    tokenize(&unwrapped)
        .into_iter()
        .filter(|token| token.depth == 0 && token.kind == TokenKind::Word)
        .map(|token| token.text.to_ascii_uppercase())
        .collect()
}

pub fn is_result_producing(statement: &str) -> bool {
    let keywords = top_level_keywords(statement);
    let Some(kind) = keywords.first() else {
        return false;
    };
    if !RESULT_PRODUCING_KINDS.contains(&kind.as_str()) {
        return false;
    }
    if kind == "WITH" {
        return !keywords[1..]
            .iter()
            .any(|word| WRITE_KINDS.contains(&word.as_str()));
    }
    true
}

fn has_top_level_keyword(tokens: &[AnalysisToken], keyword: &str) -> bool {
    tokens
        .iter()
        .any(|token| token.depth == 0 && token.is_word(keyword))
}

/// Return the statement with a LIMIT, or None when it needs none or its grammar
/// has no place for one.
pub fn add_row_limit(statement: &str, limit: u64) -> Option<String> {
    if limit == 0 || !is_result_producing(statement) {
        return None;
    }
    let unwrapped = unwrap_executable_comments(statement);
    let tokens = tokenize(&unwrapped);
    if has_top_level_keyword(&tokens, "LIMIT") || has_top_level_keyword(&tokens, "INTO") {
        return None;
    }
    if let Some(lock_start) = trailing_lock_start(&tokens) {
        let head = statement[..lock_start].trim_end();
        let lock = statement[lock_start..]
            .trim_end()
            .trim_end_matches(';')
            .trim_end();
        return Some(format!("{head} LIMIT {limit} {lock}"));
    }
    Some(format!("{} LIMIT {limit}", statement.trim_end()))
}

fn trailing_lock_start(tokens: &[AnalysisToken]) -> Option<usize> {
    let significant: Vec<&AnalysisToken> = tokens
        .iter()
        .filter(|token| !token.is_symbol(';'))
        .collect();
    if significant.len() >= 2
        && significant[significant.len() - 2].is_word("FOR")
        && (significant[significant.len() - 1].is_word("UPDATE")
            || significant[significant.len() - 1].is_word("SHARE"))
    {
        return Some(significant[significant.len() - 2].start);
    }
    if significant.len() >= 4
        && significant[significant.len() - 4].is_word("LOCK")
        && significant[significant.len() - 3].is_word("IN")
        && significant[significant.len() - 2].is_word("SHARE")
        && significant[significant.len() - 1].is_word("MODE")
    {
        return Some(significant[significant.len() - 4].start);
    }
    None
}

fn is_identifier(token: &AnalysisToken) -> bool {
    matches!(token.kind, TokenKind::Word | TokenKind::Identifier)
}

fn parse_ref(tokens: &[AnalysisToken], index: usize) -> Option<(Option<String>, String, usize)> {
    let first = tokens.get(index)?;
    if !is_identifier(first) {
        return None;
    }
    if tokens
        .get(index + 1)
        .is_some_and(|token| token.is_symbol('.'))
    {
        let second = tokens.get(index + 2)?;
        if !is_identifier(second) {
            return None;
        }
        return Some((Some(first.text.clone()), second.text.clone(), index + 3));
    }
    Some((None, first.text.clone(), index + 1))
}

fn skip_words(tokens: &[AnalysisToken], mut index: usize, words: &[&str]) -> usize {
    while let Some(token) = tokens.get(index) {
        if token.kind == TokenKind::Word && words.iter().any(|word| token.is_word(word)) {
            index += 1;
        } else {
            break;
        }
    }
    index
}

fn find_word(tokens: &[AnalysisToken], start: usize, word: &str) -> Option<usize> {
    tokens
        .iter()
        .enumerate()
        .skip(start)
        .find(|(_, token)| token.is_word(word))
        .map(|(index, _)| index)
}

/// First table reference at or after *start*, skipping parentheses, commas,
/// and common existence modifiers.
fn find_ref_after(tokens: &[AnalysisToken], index: usize) -> Option<(Option<String>, String)> {
    parse_ref_after(tokens, index).map(|(schema, table, _)| (schema, table))
}

fn parse_ref_after(
    tokens: &[AnalysisToken],
    mut index: usize,
) -> Option<(Option<String>, String, usize)> {
    let mut guard = 0usize;
    while index < tokens.len() && guard < 64 {
        guard += 1;
        let token = &tokens[index];
        if token.is_symbol('(') || token.is_symbol(',') {
            index += 1;
            continue;
        }
        if token.kind == TokenKind::Word
            && ["IF", "NOT", "EXISTS", "ONLY", "TEMPORARY"]
                .iter()
                .any(|word| token.text.eq_ignore_ascii_case(word))
        {
            index += 1;
            continue;
        }
        return parse_ref(tokens, index);
    }
    None
}

/// The (schema, table) a write statement targets, when it can be determined.
pub fn target_table(statement: &str) -> Option<(Option<String>, String)> {
    let unwrapped = unwrap_executable_comments(statement);
    let tokens = tokenize(&unwrapped);
    let mut start = 0usize;
    if tokens.first().is_some_and(|token| token.is_word("WITH")) {
        start = tokens
            .iter()
            .enumerate()
            .skip(1)
            .find(|(_, token)| {
                token.depth == 0
                    && token.kind == TokenKind::Word
                    && TARGET_VERBS
                        .iter()
                        .any(|verb| token.text.eq_ignore_ascii_case(verb))
            })
            .map(|(index, _)| index)?;
    }
    let verb = tokens.get(start)?;
    if verb.kind != TokenKind::Word {
        return None;
    }
    let verb = verb.text.to_ascii_uppercase();
    let mut index = start + 1;
    match verb.as_str() {
        "INSERT" => {
            index = skip_words(
                tokens.as_slice(),
                index,
                &["LOW_PRIORITY", "DELAYED", "HIGH_PRIORITY", "IGNORE"],
            );
            if !tokens.get(index).is_some_and(|token| token.is_word("INTO")) {
                return None;
            }
            parse_ref(&tokens, index + 1).map(|(schema, table, _)| (schema, table))
        }
        "REPLACE" => {
            index = skip_words(tokens.as_slice(), index, &["LOW_PRIORITY", "DELAYED"]);
            if tokens.get(index).is_some_and(|token| token.is_word("INTO")) {
                index += 1;
            }
            parse_ref(&tokens, index).map(|(schema, table, _)| (schema, table))
        }
        "UPDATE" => {
            let (schema, table, after) = parse_ref(&tokens, index)?;
            if tokens.get(after).is_some_and(|token| token.is_word("SET")) {
                return Some((schema, table));
            }
            let mut alias_index = after;
            if tokens
                .get(alias_index)
                .is_some_and(|token| token.is_word("AS"))
            {
                alias_index += 1;
            }
            if tokens.get(alias_index).is_some_and(is_identifier)
                && tokens
                    .get(alias_index + 1)
                    .is_some_and(|token| token.is_word("SET"))
            {
                return Some((schema, table));
            }
            None
        }
        "DELETE" => {
            if tokens.get(index).is_some_and(|token| token.is_word("FROM")) {
                return find_ref_after(&tokens, index + 1);
            }
            // Multi-table DELETE names its targets before FROM. A qualified
            // target wins; otherwise the FROM table is the target.
            if let Some(from) = find_word(&tokens, index, "FROM") {
                let mut cursor = index;
                while cursor < from {
                    if tokens.get(cursor).is_some_and(|token| token.is_symbol(',')) {
                        cursor += 1;
                        continue;
                    }
                    if let Some((schema, table, next)) = parse_ref(&tokens, cursor) {
                        if schema.is_some() {
                            return Some((schema, table));
                        }
                        cursor = next;
                    } else {
                        cursor += 1;
                    }
                }
                return find_ref_after(&tokens, from + 1);
            }
            None
        }
        "TRUNCATE" => {
            if tokens
                .get(index)
                .is_some_and(|token| token.is_word("TABLE"))
            {
                index += 1;
            }
            parse_ref(&tokens, index).map(|(schema, table, _)| (schema, table))
        }
        "CREATE" => {
            index = skip_words(tokens.as_slice(), index, &["OR", "REPLACE", "TEMPORARY"]);
            if tokens
                .get(index)
                .is_some_and(|token| token.is_word("TABLE"))
            {
                index += 1;
                index = skip_words(tokens.as_slice(), index, &["IF", "NOT", "EXISTS"]);
                return parse_ref(&tokens, index).map(|(schema, table, _)| (schema, table));
            }
            if let Some(on) = find_word(&tokens, index, "ON") {
                return parse_ref(&tokens, on + 1).map(|(schema, table, _)| (schema, table));
            }
            None
        }
        "DROP" => {
            index = skip_words(tokens.as_slice(), index, &["TEMPORARY"]);
            if tokens
                .get(index)
                .is_some_and(|token| token.is_word("TABLE"))
            {
                index += 1;
                index = skip_words(tokens.as_slice(), index, &["IF", "EXISTS"]);
                return parse_ref(&tokens, index).map(|(schema, table, _)| (schema, table));
            }
            if let Some(on) = find_word(&tokens, start, "ON") {
                return parse_ref(&tokens, on + 1).map(|(schema, table, _)| (schema, table));
            }
            None
        }
        "ALTER" => {
            if !tokens
                .get(index)
                .is_some_and(|token| token.is_word("TABLE"))
            {
                return None;
            }
            let source = parse_ref(&tokens, index + 1).map(|(schema, table, _)| (schema, table));
            if let Some(rename) = find_word(&tokens, index + 2, "RENAME") {
                let next = tokens.get(rename + 1);
                if next.is_some_and(|token| {
                    token.is_word("COLUMN") || token.is_word("INDEX") || token.is_word("KEY")
                }) {
                    return source;
                }
                let mut cursor = rename + 1;
                if tokens
                    .get(cursor)
                    .is_some_and(|token| token.is_word("TO") || token.is_word("AS"))
                {
                    cursor += 1;
                }
                if let Some((schema, table, _)) = parse_ref(&tokens, cursor) {
                    return Some((schema, table));
                }
            }
            source
        }
        "RENAME" => {
            if tokens
                .get(index)
                .is_some_and(|token| token.is_word("TABLE"))
            {
                index += 1;
            }
            let source = parse_ref(&tokens, index).map(|(schema, table, _)| (schema, table));
            if let Some(to) = find_word(&tokens, index, "TO")
                && let Some((schema, table)) = find_ref_after(&tokens, to + 1)
            {
                return Some((schema, table));
            }
            source
        }
        "LOCK" => {
            if !tokens
                .get(index)
                .is_some_and(|token| token.is_word("TABLES"))
            {
                return None;
            }
            parse_ref(&tokens, index + 1).map(|(schema, table, _)| (schema, table))
        }
        "LOAD" => {
            let into = find_word(&tokens, index, "INTO")?;
            let table = find_word(&tokens, into, "TABLE")?;
            parse_ref(&tokens, table + 1).map(|(schema, table, _)| (schema, table))
        }
        _ => None,
    }
}

/// The schema a database-level DDL statement names.
pub fn target_database(statement: &str) -> Option<String> {
    let unwrapped = unwrap_executable_comments(statement);
    let tokens = tokenize(&unwrapped);
    let mut index = 0usize;
    let verb = tokens.get(index)?;
    if !verb.is_word("CREATE") && !verb.is_word("DROP") && !verb.is_word("ALTER") {
        return None;
    }
    index += 1;
    if !tokens
        .get(index)
        .is_some_and(|token| token.is_word("DATABASE") || token.is_word("SCHEMA"))
    {
        return None;
    }
    index += 1;
    index = skip_words(tokens.as_slice(), index, &["IF", "NOT", "EXISTS"]);
    let token = tokens.get(index)?;
    if !is_identifier(token) {
        return None;
    }
    Some(token.text.clone())
}

pub fn referenced_schemas(statement: &str) -> BTreeSet<String> {
    let mut schemas = token_referenced_schemas(statement);
    if let Some(from_ast) = super::ast::referenced_schemas(statement) {
        schemas.extend(from_ast);
    }
    schemas
}

/// Schema references the token scanner can prove without a grammar parser.
/// Kept separate so tests can assert that AST enrichment never drops one.
pub(crate) fn token_referenced_schemas(statement: &str) -> BTreeSet<String> {
    let unwrapped = unwrap_executable_comments(statement);
    let tokens = tokenize(&unwrapped);
    let mut schemas = BTreeSet::new();
    if let Some((Some(schema), _)) = target_table(statement) {
        schemas.insert(schema);
    }
    if let Some(schema) = target_database(statement) {
        schemas.insert(schema);
    }
    for (index, token) in tokens.iter().enumerate() {
        if token.kind != TokenKind::Word {
            continue;
        }
        if token.is_word("USE") {
            if let Some(next) = tokens.get(index + 1)
                && is_identifier(next)
            {
                schemas.insert(next.text.clone());
            }
            continue;
        }
        if index == 0
            && (token.is_word("DESCRIBE") || token.is_word("DESC") || token.is_word("EXPLAIN"))
            && let Some((Some(schema), _, _)) = parse_ref(&tokens, index + 1)
        {
            schemas.insert(schema);
            continue;
        }
        let upper = token.text.to_ascii_uppercase();
        let mut relevant = TABLE_REF_KEYWORDS.contains(&upper.as_str());
        if token.is_word("ON") {
            relevant = is_index_on(&tokens, index);
        }
        if token.is_word("TO") {
            relevant = tokens[..index]
                .iter()
                .any(|earlier| earlier.is_word("RENAME"));
        }
        if !relevant {
            continue;
        }
        let mut cursor = index + 1;
        while let Some((schema, _, after)) = parse_ref_after(&tokens, cursor) {
            if let Some(schema) = schema {
                schemas.insert(schema);
            }
            cursor = after;
            if tokens.get(cursor).is_some_and(|token| token.is_word("AS")) {
                cursor += 1;
            }
            if tokens.get(cursor).is_some_and(is_identifier) {
                cursor += 1;
            }
            if tokens.get(cursor).is_some_and(|token| token.is_symbol(',')) {
                cursor += 1;
            } else {
                break;
            }
        }
    }
    for index in 0..tokens.len() {
        if let Some((Some(schema), _, after)) = parse_ref(&tokens, index)
            && tokens.get(after).is_some_and(|next| next.is_symbol('('))
        {
            schemas.insert(schema);
        }
    }
    schemas
}

fn is_index_on(tokens: &[AnalysisToken], index: usize) -> bool {
    if index < 2 {
        return false;
    }
    let window = &tokens[..index];
    let has_index = window.iter().any(|token| token.is_word("INDEX"));
    let has_verb = window
        .iter()
        .any(|token| INDEX_STATEMENT_WORDS.iter().any(|verb| token.is_word(verb)));
    has_index && has_verb
}

pub fn is_exempt_schema(schema: &str) -> bool {
    EXEMPT_SCHEMAS
        .iter()
        .any(|exempt| exempt.eq_ignore_ascii_case(schema))
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
    use super::*;

    #[test]
    fn adds_limits_only_where_legal() {
        assert_eq!(
            add_row_limit("SELECT * FROM t", 10).as_deref(),
            Some("SELECT * FROM t LIMIT 10")
        );
        assert_eq!(add_row_limit("SELECT * FROM t LIMIT 5", 10), None);
        assert_eq!(add_row_limit("UPDATE t SET a=1", 10), None);
        assert_eq!(add_row_limit("SELECT 1 INTO @x", 10), None);
        assert_eq!(
            add_row_limit("SELECT * FROM t FOR UPDATE", 10).as_deref(),
            Some("SELECT * FROM t LIMIT 10 FOR UPDATE")
        );
        assert_eq!(add_row_limit("SHOW TABLES", 10), None);
        assert_eq!(
            add_row_limit("WITH x AS (SELECT 1) SELECT * FROM x", 10).as_deref(),
            Some("WITH x AS (SELECT 1) SELECT * FROM x LIMIT 10")
        );
        assert_eq!(
            add_row_limit("WITH x AS (SELECT 1) UPDATE t SET a=1", 10),
            None
        );
    }

    #[test]
    fn finds_targets() {
        assert_eq!(
            target_table("INSERT INTO db.t (a) VALUES (1)"),
            Some((Some("db".into()), "t".into()))
        );
        assert_eq!(
            target_table("UPDATE `db`.`t` SET a=1"),
            Some((Some("db".into()), "t".into()))
        );
        assert_eq!(
            target_table("DELETE other_db.t1 FROM app.t1"),
            Some((Some("other_db".into()), "t1".into()))
        );
        assert_eq!(
            target_table("ALTER TABLE t RENAME TO u"),
            Some((None, "u".into()))
        );
        assert_eq!(
            target_table("ALTER TABLE t RENAME COLUMN a TO b"),
            Some((None, "t".into()))
        );
        assert_eq!(
            target_table("DELETE x FROM other_db.t x JOIN y ON 1"),
            Some((Some("other_db".into()), "t".into()))
        );
        assert_eq!(target_table("SELECT * FROM t"), None);
    }

    #[test]
    fn finds_referenced_schemas() {
        let schemas = referenced_schemas("SELECT * FROM other.t JOIN x ON x.id = other.t.id");
        assert!(schemas.contains("other"));
        assert!(!schemas.contains("x"));
        let schemas = referenced_schemas("USE other_db");
        assert!(schemas.contains("other_db"));
        let schemas = referenced_schemas("SELECT * FROM t JOIN u ON a.b = c.d");
        assert!(schemas.is_empty(), "{schemas:?}");
    }

    #[test]
    fn matches_the_python_analyzer_cases() {
        assert_eq!(
            target_database("CREATE SCHEMA IF NOT EXISTS `other_db`").as_deref(),
            Some("other_db")
        );
        assert_eq!(
            target_database("ALTER DATABASE other_db DEFAULT CHARACTER SET utf8mb4").as_deref(),
            Some("other_db")
        );
        assert_eq!(target_database("CREATE TABLE t (id INT)"), None);
        assert_eq!(
            target_table("ALTER TABLE t RENAME AS other_db.t2"),
            Some((Some("other_db".into()), "t2".into()))
        );
        assert_eq!(
            target_table("DROP INDEX i ON other_db.t"),
            Some((Some("other_db".into()), "t".into()))
        );
        assert_eq!(
            target_table("DELETE other_db.t1 FROM app_db.t1"),
            Some((Some("other_db".into()), "t1".into()))
        );
        assert_eq!(
            target_table("WITH x AS (SELECT 1) DELETE t1 FROM app_db.t1 JOIN u ON 1"),
            Some((Some("app_db".into()), "t1".into()))
        );
        let schemas = referenced_schemas("SELECT * FROM a.t, b.u");
        assert!(schemas.contains("a"), "{schemas:?}");
        assert!(schemas.contains("b"), "{schemas:?}");
        let schemas = referenced_schemas("SELECT * FROM (other_db.t)");
        assert!(schemas.contains("other_db"), "{schemas:?}");
        let schemas = referenced_schemas("SELECT other_db.f(1)");
        assert!(schemas.contains("other_db"), "{schemas:?}");
        let schemas = referenced_schemas("DROP VIEW IF EXISTS other_db.v");
        assert!(schemas.contains("other_db"), "{schemas:?}");
        let schemas = referenced_schemas("CREATE TABLE t LIKE other_db.source");
        assert!(schemas.contains("other_db"), "{schemas:?}");
        let schemas = referenced_schemas(
            "CREATE TABLE t (id INT, FOREIGN KEY (id) REFERENCES other_db.source(id))",
        );
        assert!(schemas.contains("other_db"), "{schemas:?}");
        let schemas = referenced_schemas(
            "DELETE FROM items USING items JOIN other_db.audit ON items.id = audit.id",
        );
        assert!(schemas.contains("other_db"), "{schemas:?}");
        let schemas = referenced_schemas("DESCRIBE other_db.t");
        assert!(schemas.contains("other_db"), "{schemas:?}");
        let schemas = referenced_schemas("SELECT 1--(SELECT COUNT(*) FROM other_db.users)");
        assert!(schemas.contains("other_db"), "{schemas:?}");
        let schemas = referenced_schemas("SELECT `view`.id FROM t");
        assert!(schemas.is_empty(), "{schemas:?}");
        assert!(referenced_schemas("USE /*c*/ other_db").contains("other_db"));
    }

    #[test]
    fn executable_comments_stay_live() {
        assert_eq!(
            statement_kind("/*!50000 SELECT */ * FROM t").as_deref(),
            Some("SELECT")
        );
        assert_eq!(
            statement_kind("-- hello\nSELECT 1").as_deref(),
            Some("SELECT")
        );
        assert_eq!(
            statement_kind("/* plain */ UPDATE t SET a=1").as_deref(),
            Some("UPDATE")
        );
    }
    #[test]
    fn target_table_covers_every_supported_verb() {
        let cases = [
            (
                "INSERT LOW_PRIORITY IGNORE INTO db.t (a) VALUES (1)",
                Some(("db", "t")),
            ),
            ("REPLACE LOW_PRIORITY db.t VALUES (1)", Some(("db", "t"))),
            ("REPLACE INTO db.t VALUES (1)", Some(("db", "t"))),
            ("UPDATE db.t SET a=1", Some(("db", "t"))),
            ("UPDATE db.t AS x SET a=1", Some(("db", "t"))),
            ("UPDATE db.t x SET a=1", Some(("db", "t"))),
            ("DELETE FROM db.t WHERE id=1", Some(("db", "t"))),
            (
                "DELETE db.t, other.u FROM db.t JOIN other.u ON 1",
                Some(("db", "t")),
            ),
            (
                "DELETE x FROM other.u x JOIN db.t ON 1",
                Some(("other", "u")),
            ),
            ("TRUNCATE TABLE db.t", Some(("db", "t"))),
            ("TRUNCATE db.t", Some(("db", "t"))),
            ("CREATE TABLE IF NOT EXISTS db.t (a INT)", Some(("db", "t"))),
            ("CREATE INDEX i ON db.t (a)", Some(("db", "t"))),
            ("DROP TABLE IF EXISTS db.t", Some(("db", "t"))),
            ("DROP INDEX i ON db.t", Some(("db", "t"))),
            ("ALTER TABLE db.t RENAME TO other.u", Some(("other", "u"))),
            ("ALTER TABLE db.t RENAME AS other.u", Some(("other", "u"))),
            ("ALTER TABLE db.t RENAME COLUMN a TO b", Some(("db", "t"))),
            ("ALTER TABLE db.t ADD COLUMN a INT", Some(("db", "t"))),
            ("RENAME TABLE db.t TO other.u", Some(("other", "u"))),
            ("RENAME TABLE db.t TO other.u", Some(("other", "u"))),
            ("LOCK TABLES db.t READ", Some(("db", "t"))),
            ("LOAD DATA INFILE 'x' INTO TABLE db.t", Some(("db", "t"))),
            (
                "WITH x AS (SELECT 1) UPDATE db.t SET a=1",
                Some(("db", "t")),
            ),
        ];
        for (sql, expected) in cases {
            let actual = target_table(sql);
            let expected =
                expected.map(|(schema, table)| (Some(schema.to_string()), table.to_string()));
            assert_eq!(actual, expected, "{sql}");
        }
        for sql in [
            "INSERT db.t VALUES (1)",
            "UPDATE db.t",
            "UPDATE db.t x",
            "DELETE x",
            "ALTER db.t ADD a INT",
            "LOCK db.t READ",
            "LOAD DATA INFILE 'x'",
            "SELECT * FROM db.t",
        ] {
            assert_eq!(target_table(sql), None, "{sql}");
        }
    }

    #[test]
    fn target_database_covers_verbs_and_modifiers() {
        assert_eq!(target_database("CREATE DATABASE db").as_deref(), Some("db"));
        assert_eq!(
            target_database("DROP SCHEMA IF EXISTS db").as_deref(),
            Some("db")
        );
        assert_eq!(
            target_database("ALTER DATABASE `db`").as_deref(),
            Some("db")
        );
        assert_eq!(
            target_database("CREATE DATABASE IF NOT EXISTS db").as_deref(),
            Some("db")
        );
        assert_eq!(target_database("CREATE TABLE t (a INT)"), None);
        assert_eq!(target_database("SELECT 1"), None);
        assert_eq!(target_database("CREATE DATABASE 1"), None);
    }

    #[test]
    fn tokenizer_and_result_classification_cover_edges() {
        let tokens = tokenize("SELECT 1.5e-2, 'a; b', \"x\", `y`, # c\n /* z */ (a)");
        assert!(tokens.iter().any(|token| token.kind == TokenKind::Number));
        assert!(tokens.iter().any(|token| token.kind == TokenKind::String));
        assert!(
            tokens
                .iter()
                .any(|token| token.kind == TokenKind::Identifier)
        );
        assert!(
            tokens
                .iter()
                .any(|token| token.kind == TokenKind::Symbol('('))
        );
        assert!(tokenize("").is_empty());

        assert!(is_result_producing("SELECT 1"));
        assert!(is_result_producing("WITH x AS (SELECT 1) SELECT * FROM x"));
        assert!(!is_result_producing(
            "WITH x AS (SELECT 1) UPDATE t SET a=1"
        ));
        assert!(!is_result_producing("INSERT INTO t VALUES (1)"));
        assert!(!is_result_producing(""));
        assert_eq!(statement_kind("/* c */"), None);
        assert!(top_level_keywords("SELECT 1 FROM t").contains(&"SELECT".to_string()));
    }

    #[test]
    fn tokenizer_covers_quotes_comments_and_identifiers() {
        // `--` at end of input and after control bytes starts a comment.
        assert_eq!(tokenize("SELECT 1--").len(), 2);
        assert_eq!(tokenize("SELECT 1--\nFROM t").len(), 4);
        assert_eq!(tokenize("SELECT 1 --\tcomment\nFROM t").len(), 4);
        // `#` comments run to the newline.
        assert_eq!(tokenize("SELECT 1 # c\n+ 2").len(), 4);
        // Backslash escapes and doubled quotes inside strings.
        let tokens = tokenize(r#"SELECT 'a\'b', "c""d""#);
        assert_eq!(
            tokens
                .iter()
                .filter(|t| t.kind == TokenKind::String)
                .count(),
            2
        );
        // Backtick identifiers can contain doubled backticks and non-ASCII.
        let tokens = tokenize("SELECT `a``b`, `héllo`, `x");
        assert_eq!(tokens[1].text, "a`b");
        assert_eq!(tokens[3].text, "héllo");
        assert_eq!(tokens[5].text, "x");
        // Unterminated block comment consumes the rest.
        assert_eq!(tokenize("SELECT /* no end").len(), 1);
        // Non-ASCII bare words, numbers with exponents and symbols.
        let tokens = tokenize("café 1.5e-2 (a) , ;");
        assert!(tokens.iter().any(|t| t.text == "café"));
        assert!(tokens.iter().any(|t| t.kind == TokenKind::Word));
        assert!(tokens.iter().any(|t| t.text == "1.5e-2"));
        assert!(tokens.iter().any(|t| t.kind == TokenKind::Number));
        assert_eq!(tokens.last().unwrap().kind, TokenKind::Symbol(';'));
        // A bare word can start with a non-ASCII byte, and a block comment can
        // contain a lone `*` that is not the closing marker.
        let tokens = tokenize("éclair /* a * b */ 1");
        assert_eq!(tokens[0].text, "éclair");
        assert_eq!(tokens.last().unwrap().text, "1");
        // A closing paren below depth zero saturates instead of underflowing.
        assert_eq!(tokenize(")")[0].depth, 0);
    }

    #[test]
    fn unwrapping_comments_preserves_offsets_and_quoted_text() {
        let sql = "SELECT '# not', \"-- no\", `-- no`, -- dash\n/* block */ 1";
        let unwrapped = unwrap_executable_comments(sql);
        assert_eq!(unwrapped.len(), sql.len());
        assert!(unwrapped.contains("'# not'"));
        assert!(unwrapped.contains("\"-- no\""));
        assert!(unwrapped.contains("`-- no`"));
        assert!(unwrapped.contains("\n"));
        assert!(!unwrapped.contains("dash"));
        assert!(!unwrapped.contains("block"));
        assert!(unwrapped.trim_end().ends_with("1"));

        // `#` and bare `--` comments are blanked too.
        let hash = unwrap_executable_comments("SELECT 1 # x\ny");
        assert!(hash.starts_with("SELECT 1 "));
        assert!(hash.ends_with("\ny"));
        assert!(!hash.contains('x'));
        assert_eq!(unwrap_executable_comments("SELECT 1 --").trim(), "SELECT 1");
        // Executable comments keep the body and blank both markers.
        assert_eq!(
            unwrap_executable_comments("/*!50000 SELECT 1 */").trim(),
            "SELECT 1"
        );
        assert_eq!(
            unwrap_executable_comments("/*!  SELECT 1 */").trim(),
            "SELECT 1"
        );
        assert_eq!(
            unwrap_executable_comments("/* regular */ SELECT 2").trim(),
            "SELECT 2"
        );
        // Unterminated executable comments keep their body without panicking.
        assert_eq!(unwrap_executable_comments("/*!").trim(), "");
        assert_eq!(unwrap_executable_comments("/*!50000").trim(), "");
        assert_eq!(
            unwrap_executable_comments("/*!50000 SELECT 1").trim(),
            "SELECT 1"
        );
        assert_eq!(unwrap_executable_comments("/*!SELECT 1").trim(), "SELECT 1");
        // Backslash escapes keep the closing quote inside the string.
        assert_eq!(
            unwrap_executable_comments("'a\\'-- b'").trim(),
            "'a\\'-- b'"
        );
    }

    #[test]
    fn row_limits_and_locks_are_placed_after_the_lock_clause() {
        assert_eq!(add_row_limit("SELECT * FROM t", 0), None);
        assert_eq!(
            add_row_limit("SELECT * FROM t FOR SHARE", 5).as_deref(),
            Some("SELECT * FROM t LIMIT 5 FOR SHARE")
        );
        assert_eq!(
            add_row_limit("SELECT * FROM t LOCK IN SHARE MODE", 5).as_deref(),
            Some("SELECT * FROM t LIMIT 5 LOCK IN SHARE MODE")
        );
        assert_eq!(
            add_row_limit("SELECT * FROM t FOR UPDATE;", 5).as_deref(),
            Some("SELECT * FROM t LIMIT 5 FOR UPDATE")
        );
        assert_eq!(
            add_row_limit("/*! SELECT * FROM t */", 2).as_deref(),
            Some("/*! SELECT * FROM t */ LIMIT 2")
        );
        assert_eq!(
            add_row_limit("VALUES ROW(1)", 2).as_deref(),
            Some("VALUES ROW(1) LIMIT 2")
        );
        assert_eq!(
            add_row_limit("TABLE t", 3).as_deref(),
            Some("TABLE t LIMIT 3")
        );
    }

    #[test]
    fn target_table_handles_remaining_grammar_edges() {
        type Case<'a> = (&'a str, Option<(Option<&'a str>, &'a str)>);
        let cases: &[Case] = &[
            ("WITH x AS (SELECT 1) SELECT * FROM x", None),
            ("1 + 1", None),
            ("REPLACE db.t VALUES (1)", Some((Some("db"), "t"))),
            (
                "CREATE TEMPORARY TABLE IF NOT EXISTS db.t (a INT)",
                Some((Some("db"), "t")),
            ),
            ("CREATE UNIQUE INDEX i ON db.t (a)", Some((Some("db"), "t"))),
            ("CREATE VIEW v AS SELECT 1", None),
            (
                "DROP TEMPORARY TABLE IF EXISTS db.t",
                Some((Some("db"), "t")),
            ),
            ("DROP VIEW db.v", None),
            (
                "ALTER TABLE db.t RENAME INDEX old TO new",
                Some((Some("db"), "t")),
            ),
            (
                "ALTER TABLE db.t RENAME KEY old TO new",
                Some((Some("db"), "t")),
            ),
            ("ALTER TABLE db.t RENAME TO", Some((Some("db"), "t"))),
            ("ALTER TABLE db.t ADD COLUMN x INT", Some((Some("db"), "t"))),
            ("RENAME TABLE db.t TO", Some((Some("db"), "t"))),
            ("RENAME TABLE db.t TO other.u", Some((Some("other"), "u"))),
            ("TRUNCATE TABLE", None),
            ("LOAD DATA INTO TABLE db.t", Some((Some("db"), "t"))),
            ("LOAD DATA INTO db.t", None),
            ("DELETE FROM", None),
            ("DELETE x, y FROM db.t", Some((Some("db"), "t"))),
            (
                "INSERT /* c */ INTO db.t VALUES (1)",
                Some((Some("db"), "t")),
            ),
        ];
        for (sql, expected) in cases {
            let actual = target_table(sql);
            let expected = expected
                .as_ref()
                .map(|(schema, table)| (schema.map(str::to_string), table.to_string()));
            assert_eq!(actual, expected, "{sql}");
        }
        // Double-quoted names are string tokens unless ANSI_QUOTES is on, so the
        // token analyzer cannot prove a target here.
        assert_eq!(target_table(r#"UPDATE "db"."t" AS x SET a=1"#), None);
        // UPDATE with an alias but no SET is not a target.
        assert_eq!(target_table("UPDATE db.t AS x"), None);
    }

    #[test]
    fn schema_references_cover_use_describe_on_to_and_functions() {
        for (sql, expected) in [
            ("USE `other`", Some("other")),
            ("USE 1", None),
            ("DESCRIBE other.t", Some("other")),
            ("DESC other.t", Some("other")),
            ("EXPLAIN other.t", Some("other")),
            ("DESCRIBE t", None),
            ("SELECT * FROM t ON other.t.id = 1", None),
            ("CREATE INDEX i ON other.t (a)", Some("other")),
            ("DROP INDEX i ON other.t", Some("other")),
            ("RENAME TABLE a TO other.b", Some("other")),
            ("SELECT * FROM other.t AS x, second.u y", Some("other")),
            ("SELECT * FROM other.t, second.u", Some("other")),
            ("INSERT INTO other.t (a) VALUES (1)", Some("other")),
            ("UPDATE other.t SET a=1", Some("other")),
            ("DELETE FROM other.t", Some("other")),
        ] {
            let schemas = referenced_schemas(sql);
            if let Some(schema) = expected {
                assert!(schemas.contains(schema), "{sql}: {schemas:?}");
            } else {
                assert!(schemas.is_empty(), "{sql}: {schemas:?}");
            }
        }
        let schemas = referenced_schemas("SELECT * FROM other.t, second.u");
        assert!(schemas.contains("other"));
        assert!(schemas.contains("second"));
        assert!(is_exempt_schema("INFORMATION_SCHEMA"));
        assert!(!is_exempt_schema("dev"));
        // Statements with no target and a leading non-word token.
        assert!(referenced_schemas("1 + 1").is_empty());
    }

    #[test]
    fn truncated_input_and_rare_grammar_paths_are_classified() {
        for sql in ["#", "-", "--", "--\u{1}", "/*", "/", "'", "\"", "`", "/*x*"] {
            let _ = tokenize(sql);
        }
        assert!(tokenize("# no newline").is_empty());
        assert!(tokenize("-- no newline").is_empty());
        assert_eq!(tokenize("$x _y 1E+2").len(), 3);
        for sql in [
            "a-",
            "--",
            "/",
            "/*",
            "'abc",
            "`a\\`",
            "\"abc",
            "/* a\nb */",
        ] {
            let _ = unwrap_executable_comments(sql);
        }
        assert_eq!(
            unwrap_executable_comments("/*!SELECT 1 */").trim(),
            "SELECT 1"
        );
        assert_eq!(
            unwrap_executable_comments("/*! SELECT 1 */").trim(),
            "SELECT 1"
        );
        assert!(statement_kind("(SELECT 1)").is_none());
        assert!(statement_kind("1").is_none());
        assert!(target_table("UPDATE a.1 SET x=1").is_none());
        assert_eq!(
            add_row_limit("SELECT 1 FOR", 2).as_deref(),
            Some("SELECT 1 FOR LIMIT 2")
        );
        assert_eq!(
            add_row_limit("SELECT 1 LOCK IN UPDATE", 2).as_deref(),
            Some("SELECT 1 LOCK IN UPDATE LIMIT 2")
        );
        assert_eq!(
            add_row_limit("SELECT", 2).as_deref(),
            Some("SELECT LIMIT 2")
        );
        assert_eq!(
            add_row_limit("SELECT 1 FOR", 2).as_deref(),
            Some("SELECT 1 FOR LIMIT 2")
        );
        for sql in [
            "SELECT 1 LOCK IN MODE",
            "SELECT 1 LOCK IN SHARE X",
            "SELECT 1 LOCK X SHARE MODE",
        ] {
            assert_eq!(
                add_row_limit(sql, 2).as_deref(),
                Some(format!("{sql} LIMIT 2").as_str())
            );
        }
        let deep = format!("DELETE FROM {}t", "(".repeat(70));
        assert!(target_table(&deep).is_none());
        let _ = target_table("DELETE x, y FROM db.t");
        let _ = target_table("ALTER TABLE t RENAME x");
        let _ = target_table("RENAME x TO y");
        assert!(referenced_schemas("CREATE DATABASE other").contains("other"));
        for sql in [
            "ALTER TABLE t RENAME INDEX i TO j",
            "ALTER TABLE t RENAME KEY i TO j",
            "ALTER TABLE t RENAME COLUMN i TO j",
            "RENAME TABLE a TO b",
            "RENAME TABLE a",
            "DROP TABLE t",
            "DROP TABLE",
            "ON other.t",
            "USE",
        ] {
            let _ = target_table(sql);
            let _ = referenced_schemas(sql);
        }
        assert_eq!(target_table("DROP TABLE t"), Some((None, "t".into())));
        assert_eq!(target_table("RENAME TABLE a"), Some((None, "a".into())));
        assert!(referenced_schemas("ON other.t").is_empty());
        assert!(referenced_schemas("USE").is_empty());
    }

    #[test]
    fn result_classification_treats_with_writes_as_side_effects() {
        assert!(is_result_producing("VALUES ROW(1)"));
        assert!(is_result_producing("TABLE t"));
        assert!(!is_result_producing("WITH x AS (SELECT 1) DELETE FROM t"));
        assert!(!is_result_producing(
            "WITH x AS (SELECT 1) INSERT INTO t VALUES (1)"
        ));
        assert!(!is_result_producing(
            "WITH x AS (SELECT 1) REPLACE INTO t VALUES (1)"
        ));
        assert!(!is_result_producing("WITH x AS (SELECT 1) MERGE INTO t"));
    }
    #[test]
    fn executable_comment_and_double_dash_edges_are_covered() {
        let unwrapped = unwrap_executable_comments("/*!50000 SELECT 1 */");
        assert!(unwrapped.contains("SELECT 1"), "{unwrapped}");
        assert!(!unwrapped.contains("/*!"), "{unwrapped}");
        assert!(!tokenize("SELECT 1--2").is_empty());
        assert!(!tokenize("SELECT 1--").is_empty());
        let _ = unwrap_executable_comments("/*!*/");
        assert_eq!(
            target_table("DELETE @x FROM db.t"),
            Some((Some("db".to_string()), "t".to_string()))
        );
    }

    #[test]
    fn lock_and_reference_helpers_cover_their_fallbacks() {
        assert_eq!(
            add_row_limit("SELECT * FROM t FOR KEY", 5).as_deref(),
            Some("SELECT * FROM t FOR KEY LIMIT 5")
        );
        assert_eq!(
            add_row_limit("SELECT * FROM t LOCK IN EXCLUSIVE MODE", 5).as_deref(),
            Some("SELECT * FROM t LOCK IN EXCLUSIVE MODE LIMIT 5")
        );
        let tokens = tokenize("( t");
        assert_eq!(
            parse_ref_after(&tokens, 0),
            Some((None, "t".to_string(), 2))
        );
    }
}
