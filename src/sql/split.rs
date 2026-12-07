//! Split a SQL script into statements, honouring quotes, comments, and the
//! client-side `DELIMITER` directive.

#[derive(Debug, Clone)]
pub struct SqlScriptError(pub String);

impl std::fmt::Display for SqlScriptError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.0)
    }
}

impl std::error::Error for SqlScriptError {}

#[derive(Clone, Copy, PartialEq, Eq)]
enum State {
    Normal,
    Single,
    Double,
    Backtick,
    LineComment,
    BlockComment,
}

pub fn split_sql_script(
    sql: &str,
    max_statement_bytes: usize,
) -> Result<Vec<String>, SqlScriptError> {
    let mut reader =
        SqlStatementReader::new(std::io::Cursor::new(sql.as_bytes()), max_statement_bytes);
    let mut statements = Vec::new();
    while let Some((statement, _line)) = reader.next_statement()? {
        statements.push(statement);
    }
    Ok(statements)
}

/// Streaming statement reader for large SQL dumps. It keeps only one statement
/// in memory and returns the 1-based line where that statement started.
pub struct SqlStatementReader<R: std::io::Read> {
    source: ByteSource<R>,
    delimiter: Vec<u8>,
    state: State,
    current: Vec<u8>,
    start_line: i64,
    line: i64,
    line_start: bool,
    max_statement_bytes: usize,
}

impl<R: std::io::Read> SqlStatementReader<R> {
    pub fn new(reader: R, max_statement_bytes: usize) -> Self {
        Self {
            source: ByteSource::new(reader),
            delimiter: b";".to_vec(),
            state: State::Normal,
            current: Vec::new(),
            start_line: 1,
            line: 1,
            line_start: true,
            max_statement_bytes,
        }
    }

    pub fn next_statement(&mut self) -> Result<Option<(String, i64)>, SqlScriptError> {
        loop {
            if self.state == State::Normal
                && self.line_start
                && self.current.iter().all(|byte| byte.is_ascii_whitespace())
                && let Some(directive) = self.take_delimiter_line()?
            {
                self.delimiter = directive.into_bytes();
                continue;
            }
            let Some(byte) = self.source.take() else {
                if matches!(self.state, State::Single | State::Double | State::Backtick) {
                    return Err(SqlScriptError(
                        "The SQL script ends inside an unterminated quote".to_string(),
                    ));
                }
                if self.state == State::BlockComment {
                    return Err(SqlScriptError(
                        "The SQL script ends inside an unterminated comment".to_string(),
                    ));
                }
                return self.emit();
            };
            if byte == b'\n' {
                self.line += 1;
            }
            if self.state == State::Normal
                && self.current.iter().all(|value| value.is_ascii_whitespace())
                && !byte.is_ascii_whitespace()
            {
                self.start_line = self.line;
            }
            if self.state == State::Normal
                && byte == self.delimiter[0]
                && self
                    .source
                    .peek(self.delimiter.len().saturating_sub(1))
                    .starts_with(&self.delimiter[1..])
            {
                for _ in 1..self.delimiter.len() {
                    let _ = self.source.take();
                }
                if let Some(statement) = self.emit()? {
                    return Ok(Some(statement));
                }
                continue;
            }
            match self.state {
                State::Normal => {
                    if byte == b'\'' {
                        self.state = State::Single;
                    } else if byte == b'"' {
                        self.state = State::Double;
                    } else if byte == b'`' {
                        self.state = State::Backtick;
                    } else if byte == b'#'
                        || (byte == b'-'
                            && self.source.peek(1) == b"-"
                            && self
                                .source
                                .peek(2)
                                .get(1)
                                .is_none_or(|next| next.is_ascii_whitespace() || *next < 32))
                    {
                        self.state = State::LineComment;
                    } else if byte == b'/' && self.source.peek(1) == b"*" {
                        self.state = State::BlockComment;
                    }
                }
                State::Single | State::Double => {
                    let quote = if self.state == State::Single {
                        b'\''
                    } else {
                        b'"'
                    };
                    if byte == b'\\' {
                        self.current.push(byte);
                        if let Some(escaped) = self.source.take() {
                            if escaped == b'\n' {
                                self.line += 1;
                            }
                            self.current.push(escaped);
                        }
                        self.line_start = false;
                        continue;
                    }
                    if byte == quote && self.source.peek(1) == [quote] {
                        let _ = self.source.take();
                        self.current.push(byte);
                        self.current.push(quote);
                        self.line_start = false;
                        continue;
                    }
                    if byte == quote {
                        self.state = State::Normal;
                    }
                }
                State::Backtick => {
                    if byte == b'`' && self.source.peek(1) == b"`" {
                        let _ = self.source.take();
                        self.current.push(byte);
                        self.current.push(b'`');
                        self.line_start = false;
                        continue;
                    }
                    if byte == b'`' {
                        self.state = State::Normal;
                    }
                }
                State::LineComment => {
                    if byte == b'\n' {
                        self.state = State::Normal;
                        self.line_start = true;
                    }
                }
                State::BlockComment => {
                    if byte == b'*' && self.source.peek(1) == b"/" {
                        let _ = self.source.take();
                        self.current.push(b'*');
                        self.current.push(b'/');
                        self.state = State::Normal;
                        self.line_start = false;
                        continue;
                    }
                }
            }
            self.current.push(byte);
            if self.state == State::Normal && byte == b'\n' {
                self.line_start = true;
            } else if !byte.is_ascii_whitespace() {
                self.line_start = false;
            }
            if self.current.len() > self.max_statement_bytes {
                return Err(SqlScriptError(format!(
                    "A statement exceeds the {} byte limit",
                    self.max_statement_bytes
                )));
            }
        }
    }

    fn emit(&mut self) -> Result<Option<(String, i64)>, SqlScriptError> {
        self.state = State::Normal;
        let raw = std::mem::take(&mut self.current);
        let text = String::from_utf8_lossy(&raw).trim().to_string();
        self.line_start = false;
        if text.is_empty() {
            return Ok(None);
        }
        let unwrapped = crate::sql::unwrap_executable_comments(&text);
        if crate::sql::analysis::tokenize(&unwrapped).is_empty() {
            return Ok(None);
        }
        let line = self.start_line;
        self.start_line = self.line;
        Ok(Some((text, line)))
    }

    fn take_delimiter_line(&mut self) -> Result<Option<String>, SqlScriptError> {
        let peek = self.source.peek(10).to_vec();
        let keyword = b"DELIMITER";
        if peek.len() < keyword.len() || !peek[..keyword.len()].eq_ignore_ascii_case(keyword) {
            return Ok(None);
        }
        if !peek
            .get(keyword.len())
            .is_some_and(|byte| *byte == b' ' || *byte == b'\t')
        {
            return Ok(None);
        }
        let mut line = Vec::new();
        while let Some(byte) = self.source.take() {
            if byte == b'\n' {
                break;
            }
            if byte != b'\r' {
                line.push(byte);
            }
        }
        self.line += 1;
        self.line = self.line.max(1);
        self.current.clear();
        self.line_start = true;
        self.start_line = self.line;
        let text = String::from_utf8_lossy(&line);
        let value = text
            .split_once([' ', '\t'])
            .map(|(_, value)| value)
            .unwrap_or_default()
            .trim();
        if value.is_empty() {
            return Err(SqlScriptError(
                "DELIMITER requires a non-empty value".to_string(),
            ));
        }
        Ok(Some(value.to_string()))
    }
}

struct ByteSource<R: std::io::Read> {
    reader: R,
    buffer: Vec<u8>,
    position: usize,
    eof: bool,
}

impl<R: std::io::Read> ByteSource<R> {
    fn new(reader: R) -> Self {
        Self {
            reader,
            buffer: Vec::with_capacity(64 * 1024),
            position: 0,
            eof: false,
        }
    }

    fn ensure(&mut self, count: usize) {
        while self.buffer.len() - self.position < count && !self.eof {
            if self.position > 0 {
                self.buffer.drain(..self.position);
                self.position = 0;
            }
            let mut chunk = [0u8; 64 * 1024];
            match self.reader.read(&mut chunk) {
                Ok(0) => self.eof = true,
                Ok(read) => self.buffer.extend_from_slice(&chunk[..read]),
                Err(_) => self.eof = true,
            }
        }
    }

    fn peek(&mut self, count: usize) -> &[u8] {
        self.ensure(count);
        let available = (self.buffer.len() - self.position).min(count);
        &self.buffer[self.position..self.position + available]
    }

    fn take(&mut self) -> Option<u8> {
        self.ensure(1);
        if self.position < self.buffer.len() {
            let byte = self.buffer[self.position];
            self.position += 1;
            Some(byte)
        } else {
            None
        }
    }
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
    use super::*;

    #[test]
    fn splits_simple_scripts() {
        let statements = split_sql_script("SELECT 1; SELECT ';'; -- x\nSELECT 3", 1000).unwrap();
        assert_eq!(statements.len(), 3);
        assert_eq!(statements[0], "SELECT 1");
        assert_eq!(statements[1], "SELECT ';'");
        assert!(statements[2].ends_with("SELECT 3"));
    }

    #[test]
    fn keeps_comments_inside_statements() {
        let statements = split_sql_script("SELECT 1 -- trailing\n; SELECT 2", 1000).unwrap();
        assert_eq!(statements.len(), 2);
        assert!(statements[0].contains("-- trailing"));
    }

    #[test]
    fn honours_delimiters() {
        let script = "DELIMITER $$\nCREATE PROCEDURE p() BEGIN SELECT 1; SELECT 2; END$$\nDELIMITER ;\nSELECT 3;";
        let statements = split_sql_script(script, 10_000).unwrap();
        assert_eq!(statements.len(), 2);
        assert!(statements[0].starts_with("CREATE PROCEDURE"));
        assert_eq!(statements[1], "SELECT 3");
    }

    #[test]
    fn rejects_unterminated_quotes() {
        assert!(split_sql_script("SELECT 'x", 1000).is_err());
    }

    #[test]
    fn a_partial_custom_delimiter_stays_in_the_statement() {
        assert_eq!(
            split_sql_script("DELIMITER $$\nSELECT 1 $x", 1000).unwrap(),
            vec!["SELECT 1 $x"]
        );
    }

    #[test]
    fn streaming_reader_matches_the_batch_splitter() {
        let script = "SELECT 1; SELECT ';';\n-- x\nSELECT 3;\nDELIMITER $$\nCREATE PROCEDURE p() BEGIN SELECT 1; SELECT 2; END$$\nDELIMITER ;\nSELECT 4;";
        let batch = split_sql_script(script, 100_000).unwrap();
        let mut reader = SqlStatementReader::new(std::io::Cursor::new(script.as_bytes()), 100_000);
        let mut streamed = Vec::new();
        while let Some((statement, _line)) = reader.next_statement().unwrap() {
            streamed.push(statement);
        }
        assert_eq!(batch, streamed);
    }

    #[test]
    fn streaming_reader_reports_start_lines() {
        let script = "SELECT 1;\n\n-- c\nSELECT 2;";
        let mut reader = SqlStatementReader::new(std::io::Cursor::new(script.as_bytes()), 10_000);
        let (_, line) = reader.next_statement().unwrap().expect("first");
        assert_eq!(line, 1);
        let (_, line) = reader.next_statement().unwrap().expect("second");
        assert_eq!(line, 3);
    }

    #[test]
    fn skips_comment_only_chunks() {
        let statements = split_sql_script("-- hello\n/* world */", 1000).unwrap();
        assert!(statements.is_empty());
    }

    #[test]
    fn honours_quoted_escapes_and_doubled_quotes() {
        let script = "SELECT 'it''s', \"a\"\"b\", `c``d`; SELECT 'a\\'b'; SELECT \"x\\ny\";";
        let statements = split_sql_script(script, 10_000).unwrap();
        assert_eq!(statements.len(), 3, "{statements:?}");
        assert!(statements[0].contains("it''s"));
        assert!(statements[1].contains("a\\'b"));
        assert!(statements[2].contains("x\\ny"));

        // A backslash at the very end of the input leaves no escaped byte.
        let mut reader =
            SqlStatementReader::new(std::io::Cursor::new(b"SELECT 'a\\".to_vec()), 100);
        assert!(reader.next_statement().is_err());
    }

    #[test]
    fn distinguishes_comment_forms() {
        assert_eq!(
            split_sql_script("SELECT 1 # trailing\n; SELECT 2;", 1000)
                .unwrap()
                .len(),
            2
        );
        assert_eq!(
            split_sql_script("SELECT 1-- x\n; SELECT 2;", 1000)
                .unwrap()
                .len(),
            2
        );
        // `--` without a following space/control byte is arithmetic, not a comment.
        assert_eq!(
            split_sql_script("SELECT 1--2;", 1000).unwrap(),
            vec!["SELECT 1--2".to_string()]
        );
        assert_eq!(
            split_sql_script("SELECT 1--\tcomment\n;", 1000).unwrap(),
            vec!["SELECT 1--\tcomment".to_string()]
        );
        assert_eq!(
            split_sql_script("SELECT /* a ; b */ 1; SELECT /*!50000 2 */;", 1000)
                .unwrap()
                .len(),
            2
        );
        assert!(split_sql_script("SELECT 1 /* unterminated", 1000).is_err());
        assert!(split_sql_script("SELECT \"unterminated", 1000).is_err());
        assert!(split_sql_script("SELECT `unterminated", 1000).is_err());
    }

    #[test]
    fn delimiter_directives_handle_whitespace_and_errors() {
        let script = "DELIMITER $$\r\nSELECT 1$$\r\nDELIMITER ;\r\nSELECT 2;";
        let statements = split_sql_script(script, 1000).unwrap();
        assert_eq!(statements, vec!["SELECT 1", "SELECT 2"]);

        let script = "delimiter\t//\nSELECT 1//\nDELIMITER ;\nSELECT 2";
        assert_eq!(split_sql_script(script, 1000).unwrap().len(), 2);

        assert!(split_sql_script("DELIMITER \t\nSELECT 1", 1000).is_err());
        // Not a directive: no separating whitespace after the keyword.
        assert_eq!(
            split_sql_script("DELIMITER;", 1000).unwrap(),
            vec!["DELIMITER"]
        );
        assert_eq!(
            split_sql_script("DELIMITER\nSELECT 1", 1000).unwrap(),
            vec!["DELIMITER\nSELECT 1"]
        );
        // A leading delimiter line is allowed only at the start of a statement.
        assert_eq!(
            split_sql_script("SELECT 1;\nDELIMITER $$\nSELECT 2$$", 1000)
                .unwrap()
                .len(),
            2
        );
    }

    #[test]
    fn comment_and_delimiter_boundaries_are_exercised() {
        for sql in [
            "SELECT 1--",
            "SELECT 1--x",
            "SELECT 1 / 2",
            "SELECT 'a\\\nb'",
            "DELIMITER $$",
            "DELIMITER $$ SELECT 1",
            "SELECT 1 /*",
            "SELECT 1 /",
        ] {
            let _ = split_sql_script(sql, 1000);
        }
        assert_eq!(
            split_sql_script("SELECT 'a\\\nb'", 100).unwrap()[0],
            "SELECT 'a\\\nb'"
        );
        assert_eq!(
            split_sql_script("SELECT 1 / 2", 100).unwrap(),
            vec!["SELECT 1 / 2"]
        );
    }

    #[test]
    fn enforces_statement_size_and_handles_io_errors() {
        let error = split_sql_script("SELECT 1234567890", 5).unwrap_err();
        assert!(error.to_string().contains("5 byte limit"));

        struct FailingReader;
        impl std::io::Read for FailingReader {
            fn read(&mut self, _buffer: &mut [u8]) -> std::io::Result<usize> {
                Err(std::io::Error::other("boom"))
            }
        }
        let mut reader = SqlStatementReader::new(FailingReader, 100);
        assert!(reader.next_statement().unwrap().is_none());
    }

    #[test]
    fn skips_empty_statements_and_handles_large_input() {
        assert!(split_sql_script(";;; \n\t ;", 10).unwrap().is_empty());
        assert_eq!(
            split_sql_script(";SELECT 1;;SELECT 2;", 10).unwrap(),
            vec!["SELECT 1", "SELECT 2"]
        );
        let large = format!("SELECT '{}';", "x".repeat(70_000));
        let statements = split_sql_script(&large, 100_000).unwrap();
        assert_eq!(statements.len(), 1);
        assert_eq!(statements[0].len(), large.len() - 1);
    }
    #[test]
    fn double_dash_edges_follow_mysql_rules() {
        assert_eq!(
            split_sql_script("SELECT 1--", 1000).unwrap(),
            vec!["SELECT 1--"]
        );
        assert_eq!(
            split_sql_script("SELECT 1--x", 1000).unwrap(),
            vec!["SELECT 1--x"]
        );
        // A semicolon inside a `--` comment does not end the statement.
        assert_eq!(
            split_sql_script("SELECT 1 -- x;\nSELECT 2", 1000).unwrap(),
            vec!["SELECT 1 -- x;\nSELECT 2"]
        );
        assert_eq!(
            split_sql_script("SELECT 1 --\t; SELECT 2;", 1000).unwrap(),
            vec!["SELECT 1 --\t; SELECT 2;"]
        );
        // Three dashes followed by a digit are arithmetic, so the semicolon
        // still splits. A `--` pair inside them would need a following space.
        assert_eq!(
            split_sql_script("SELECT 1---2; SELECT 3;", 1000).unwrap(),
            vec!["SELECT 1---2", "SELECT 3"]
        );
    }
}
