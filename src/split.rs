// lode/split: one buffer of text into the statements it holds.
//
// A SERVER-SIDE job on purpose. Splitting SQL is not splitting on `;`: a
// semicolon inside a string, a comment, a dollar-quoted body or a SQL Server
// batch is not a boundary, and each of those is a fact about a DIALECT. Doing
// it in a client means every client learns Postgres's `$func$` and SQL Server's
// `GO` separately and gets them differently wrong — and this engine already has
// two clients.
//
// What this is NOT: a parser. It does not know what a statement MEANS, only
// where one ends. That is the whole job, and anything more would be a second,
// worse copy of the server's own parser.

/// The statements in `text`, in order, with their surrounding blank space
/// removed and empty pieces dropped.
///
/// `driver` decides where the boundaries are, and there are three kinds of
/// answer:
///
///   * SQL: a `;` that is not inside a string, a comment or a `$$` body, plus
///     SQL Server's `GO` on a line of its own.
///   * DOCUMENTS (Mongo, DynamoDB): one balanced `{…}` is one command. A
///     semicolon inside one is not a boundary and neither is a newline — a
///     pretty-printed document spans twenty lines and is still one command.
///   * COMMAND LINES (Redis, S3, CloudWatch): one line is one command, blank
///     lines dropped. That is what those languages are: `GET a` then `DEL b`.
///
/// Anything else — Flux, where a pipeline spans lines and means nothing cut in
/// half — comes back as ONE statement. That is also the answer for a dialect
/// this function has never been taught: returning the text whole lets the
/// server say what it thinks, while a guessed cut sends it half a command.
pub fn split(driver: &str, text: &str) -> Vec<String> {
    if !is_sql(driver) {
        return match shape_of(driver) {
            NonSql::Documents => documents(text),
            NonSql::Lines => lines(text),
            NonSql::Whole => {
                let t = text.trim();
                if t.is_empty() {
                    Vec::new()
                } else {
                    vec![t.to_string()]
                }
            }
        };
    }
    sql(&Dialect::of(driver), text)
}

/// The lexical rules of one SQL dialect that decide where a statement ends.
///
/// Each one is a real difference, and each was a real bug when it was applied
/// to every dialect at once: a backslash is an escape in MySQL and an ordinary
/// character in standard SQL, so `'C:\'` in Postgres glued every statement
/// after it into one.
struct Dialect {
    /// SQL Server's `GO`, alone on its line, ends a batch.
    go: bool,
    /// `$$ … $$` and `$tag$ … $tag$` bodies (PostgreSQL and its wire kin).
    dollar: bool,
    /// A backslash escapes the next character inside `'…'` and `"…"`.
    backslash: bool,
    /// `E'…'` strings, where a backslash escapes (PostgreSQL).
    e_strings: bool,
    /// `/* /* */ */` nests (PostgreSQL).
    nested_comments: bool,
    /// `#` starts a line comment, `--` does only before a space, and the
    /// `DELIMITER` client command changes the terminator (MySQL, MariaDB).
    mysql: bool,
    /// `CREATE TRIGGER … BEGIN …; …; END;` is one statement (SQLite).
    trigger_bodies: bool,
}

impl Dialect {
    fn of(driver: &str) -> Dialect {
        let pg = matches!(driver, "postgres" | "cockroachdb" | "redshift");
        let mysql = matches!(driver, "mysql" | "mariadb");
        Dialect {
            // `sqlserver` is the driver's kind; `mssql` is what it was called
            // here first, and a client may still send it.
            go: matches!(driver, "sqlserver" | "mssql"),
            dollar: pg,
            backslash: mysql || driver == "clickhouse",
            e_strings: pg,
            nested_comments: pg,
            mysql,
            trigger_bodies: matches!(driver, "sqlite" | "libsql"),
        }
    }
}

fn is_word_char(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

/// The words a statement has had so far, for the one rule that needs them:
/// SQLite's trigger body, where `;` ends a statement INSIDE `BEGIN … END`.
#[derive(Default)]
struct Words {
    /// The word being read.
    word: String,
    /// How many words this statement has had, and its first three.
    count: usize,
    head: Vec<String>,
    /// Inside a trigger body: `BEGIN` opens it, a `CASE` inside it nests, and
    /// `END` closes one of the two.
    depth: usize,
}

impl Words {
    fn push(&mut self, c: char) {
        self.word.push(c);
    }

    /// The word just ended.
    fn end(&mut self) {
        if self.word.is_empty() {
            return;
        }
        let w = std::mem::take(&mut self.word).to_ascii_uppercase();
        if self.head.len() < 3 {
            self.head.push(w.clone());
        }
        self.count += 1;
        if self.is_trigger() {
            match w.as_str() {
                "BEGIN" | "CASE" if self.depth > 0 || w == "BEGIN" => self.depth += 1,
                "END" => self.depth = self.depth.saturating_sub(1),
                _ => {}
            }
        }
    }

    /// `CREATE [TEMP|TEMPORARY] TRIGGER`.
    fn is_trigger(&self) -> bool {
        match self.head.as_slice() {
            [c, t, ..] if c == "CREATE" && t == "TRIGGER" => true,
            [c, tmp, t] if c == "CREATE" && (tmp == "TEMP" || tmp == "TEMPORARY") && t == "TRIGGER" => true,
            _ => false,
        }
    }

    fn reset(&mut self) {
        *self = Words::default();
    }
}

fn sql(d: &Dialect, text: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let mut cur = String::new();
    let bytes: Vec<char> = text.chars().collect();
    let mut i = 0;
    // The statement terminator. `;` everywhere, until a MySQL `DELIMITER`
    // line says otherwise — which is how every MySQL procedure body full of
    // semicolons is written.
    let mut delim: Vec<char> = vec![';'];
    let mut words = Words::default();
    while i < bytes.len() {
        let c = bytes[i];
        if !is_word_char(c) {
            words.end();
        }
        // MySQL's `DELIMITER //` — a command to the CLIENT, never sent. Only
        // where a statement could begin, and only as the first word on a line.
        if d.mysql && cur.trim().is_empty() && starts_with_word(&bytes, i, "delimiter") {
            let mut j = i + "delimiter".len();
            while j < bytes.len() && bytes[j] != '\n' {
                j += 1;
            }
            let new: String = bytes[i + "delimiter".len()..j].iter().collect();
            let new = new.trim();
            if !new.is_empty() {
                delim = new.chars().collect();
            }
            cur.clear();
            words.reset();
            i = j;
            continue;
        }
        match c {
            // A STRING. Everything to the closing quote is text, including a
            // semicolon, and a doubled quote inside is an escaped quote rather
            // than the end.
            '\'' | '"' | '`' => {
                let quote = c;
                // Whether a backslash escapes in THIS string: MySQL's quotes,
                // or Postgres's `E'…'` — whose `E` is the word just before.
                let escapes = (d.backslash && quote != '`')
                    || (d.e_strings
                        && quote == '\''
                        && i > 0
                        && matches!(bytes[i - 1], 'e' | 'E')
                        && (i < 2 || !is_word_char(bytes[i - 2])));
                cur.push(c);
                i += 1;
                while i < bytes.len() {
                    if bytes[i] == quote {
                        // `''` inside a string is one quote, not the end.
                        if bytes.get(i + 1) == Some(&quote) {
                            cur.push(quote);
                            cur.push(quote);
                            i += 2;
                            continue;
                        }
                        cur.push(quote);
                        i += 1;
                        break;
                    }
                    // A backslash escape, only where the dialect has one.
                    // Kept whole: a `\'` read as the end of the string makes
                    // everything after it a new statement — and a `\` read as
                    // an escape where it is not one (`'C:\'` in Postgres) makes
                    // everything after it part of this string.
                    if escapes && bytes[i] == '\\' && i + 1 < bytes.len() {
                        cur.push('\\');
                        cur.push(bytes[i + 1]);
                        i += 2;
                        continue;
                    }
                    cur.push(bytes[i]);
                    i += 1;
                }
            }
            // A LINE COMMENT, to the end of the line. In MySQL `--` is one
            // only before a space (`1--1` is arithmetic), and `#` is one too.
            '-' if bytes.get(i + 1) == Some(&'-')
                && (!d.mysql || bytes.get(i + 2).is_none_or(|c| c.is_whitespace())) =>
            {
                while i < bytes.len() && bytes[i] != '\n' {
                    cur.push(bytes[i]);
                    i += 1;
                }
            }
            '#' if d.mysql => {
                while i < bytes.len() && bytes[i] != '\n' {
                    cur.push(bytes[i]);
                    i += 1;
                }
            }
            // A BLOCK COMMENT. The standard says they do not nest, Postgres
            // says they do: there an inner `*/` does not end the outer one.
            '/' if bytes.get(i + 1) == Some(&'*') => {
                cur.push('/');
                cur.push('*');
                i += 2;
                let mut depth = 1usize;
                while i < bytes.len() {
                    if bytes[i] == '*' && bytes.get(i + 1) == Some(&'/') {
                        cur.push('*');
                        cur.push('/');
                        i += 2;
                        depth -= 1;
                        if depth == 0 {
                            break;
                        }
                        continue;
                    }
                    if d.nested_comments && bytes[i] == '/' && bytes.get(i + 1) == Some(&'*') {
                        cur.push('/');
                        cur.push('*');
                        i += 2;
                        depth += 1;
                        continue;
                    }
                    cur.push(bytes[i]);
                    i += 1;
                }
            }
            // A DOLLAR-QUOTED body: `$$ … $$` or `$tag$ … $tag$`, which is how
            // a function body full of semicolons is written in PostgreSQL.
            '$' if d.dollar => {
                match dollar_tag(&bytes, i) {
                    Some(tag) => {
                        cur.push_str(&tag);
                        i += tag.chars().count();
                        // Everything to the matching tag, whatever is in it.
                        let tag_chars: Vec<char> = tag.chars().collect();
                        while i < bytes.len() {
                            if bytes[i] == '$' && starts_with(&bytes, i, &tag_chars) {
                                cur.push_str(&tag);
                                i += tag_chars.len();
                                break;
                            }
                            cur.push(bytes[i]);
                            i += 1;
                        }
                    }
                    // A lone `$` — a parameter marker, or money. Not a quote.
                    None => {
                        cur.push('$');
                        i += 1;
                    }
                }
            }
            _ if starts_with(&bytes, i, &delim) && words.depth == 0 => {
                // THE BOUNDARY. The terminator itself is dropped: the client
                // sends each statement on its own and a trailing `;` is noise
                // that some drivers refuse.
                push(&mut out, &cur);
                cur.clear();
                words.reset();
                i += delim.len();
            }
            _ => {
                if d.trigger_bodies && is_word_char(c) {
                    words.push(c);
                }
                cur.push(c);
                i += 1;
            }
        }
        // SQL Server's batch separator. `GO` is not a statement and not a
        // keyword — it is a word the client tool understands, alone on its
        // line. Checked only once that line has ENDED: checked after every
        // character, the `go` of `goods` or `GOTO` was taken for one before
        // the rest of the word arrived.
        if d.go && c == '\n' && cur.ends_with('\n') {
            if let Some(cut) = trailing_go(&cur) {
                let before = cur[..cut].to_string();
                push(&mut out, &before);
                cur.clear();
            }
        }
    }
    words.end();
    if d.go {
        if let Some(cut) = trailing_go(&cur) {
            cur.truncate(cut);
        }
    }
    push(&mut out, &cur);
    out
}

/// Whether `word` (lowercase) starts at `i`, case-insensitively, as a whole
/// word that begins its line.
fn starts_with_word(chars: &[char], i: usize, word: &str) -> bool {
    let n = word.chars().count();
    if chars.len() < i + n {
        return false;
    }
    let line_start = chars[..i].iter().rev().take_while(|c| **c != '\n').all(|c| c.is_whitespace());
    line_start
        && chars[i..i + n].iter().zip(word.chars()).all(|(a, b)| a.to_ascii_lowercase() == b)
        && chars.get(i + n).is_none_or(|c| c.is_whitespace())
}

/// Whether this driver's statements are SQL at all.
///
/// By NAME, which is the one place in the engine where that is right: these
/// are the drivers' own kind strings, and `caps.sql` would be the better
/// question if this function had a driver to ask — `split` is given a name
/// because the client has a name and the registry is not needed to answer.
fn is_sql(driver: &str) -> bool {
    !matches!(driver, "mongodb" | "redis" | "dynamodb" | "s3" | "influxdb" | "cloudwatch")
}

/// What a non-SQL dialect's statements are SEPARATED by.
enum NonSql {
    /// One balanced `{…}` is one command.
    Documents,
    /// One line is one command.
    Lines,
    /// The text is one statement, whatever is in it.
    Whole,
}

/// Which of the three a non-SQL driver is.
///
/// Here rather than in a client for the reason the whole module is: a client
/// that learned "Mongo is documents, Redis is lines" learned it separately from
/// every other client, and there are two of them. It is also the thing that
/// decides whether a buffer of three Redis commands runs as three commands or
/// as one that no server accepts.
fn shape_of(driver: &str) -> NonSql {
    match driver {
        // A command document, which may be pretty-printed over many lines.
        "mongodb" | "dynamodb" => NonSql::Documents,
        // One command per line, the way both of these are written everywhere
        // they are written.
        "redis" | "s3" | "cloudwatch" => NonSql::Lines,
        // Flux: a pipeline spans lines and means nothing cut in half.
        _ => NonSql::Whole,
    }
}

/// One balanced `{…}` per statement, in order.
///
/// Depth counting, with strings skipped: a `{` or `}` inside `"a}b"` is a
/// character in a value, and a document cut at one is not JSON any more.
/// Anything between documents (a stray comma, a blank line) is dropped, and a
/// trailing UNBALANCED document is still returned — the server's parser says
/// what is wrong with it far better than this would.
fn documents(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let (mut depth, mut in_string, mut escaped) = (0usize, false, false);
    for c in text.chars() {
        if depth > 0 || c == '{' {
            cur.push(c);
        }
        if in_string {
            if escaped {
                escaped = false;
            } else if c == '\\' {
                escaped = true;
            } else if c == '"' {
                in_string = false;
            }
            continue;
        }
        match c {
            '"' => in_string = true,
            '{' => depth += 1,
            '}' => {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    push(&mut out, &cur);
                    cur.clear();
                }
            }
            _ => {}
        }
    }
    push(&mut out, &cur);
    out
}

/// One line per statement, blank lines dropped.
fn lines(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    for line in text.lines() {
        push(&mut out, line);
    }
    out
}

fn push(out: &mut Vec<String>, s: &str) {
    let t = s.trim();
    if !t.is_empty() {
        out.push(t.to_string());
    }
}

/// The dollar-quote tag starting at `i`, including both `$`s, or `None` when
/// this is not one.
fn dollar_tag(chars: &[char], i: usize) -> Option<String> {
    let mut j = i + 1;
    let mut tag = String::from("$");
    while j < chars.len() {
        let c = chars[j];
        if c == '$' {
            tag.push('$');
            return Some(tag);
        }
        // A tag is a name: letters, digits and underscores. Anything else
        // means this `$` was not a quote.
        if !(c.is_alphanumeric() || c == '_') {
            return None;
        }
        tag.push(c);
        j += 1;
    }
    None
}

fn starts_with(chars: &[char], at: usize, needle: &[char]) -> bool {
    chars.len() >= at + needle.len() && chars[at..at + needle.len()] == *needle
}

/// Where to cut when what has just been written ends with a `GO` on its own
/// line. `None` when it does not.
fn trailing_go(cur: &str) -> Option<usize> {
    let trimmed = cur.trim_end();
    if trimmed.len() < 2 {
        return None;
    }
    let last_line_start = trimmed.rfind('\n').map(|p| p + 1).unwrap_or(0);
    let last = trimmed[last_line_start..].trim();
    if !last.eq_ignore_ascii_case("go") {
        return None;
    }
    // A `GO` on the FIRST line of the buffer with nothing before it is still a
    // separator; it just separates nothing.
    Some(last_line_start)
}

#[cfg(test)]
mod tests {
    use super::split;

    /// The ordinary case: statements separated by semicolons, which are not
    /// kept.
    #[test]
    fn a_buffer_of_statements_comes_apart_at_the_semicolons() {
        let got = split("postgres", "SELECT 1; SELECT 2;\n\nSELECT 3");
        assert_eq!(got, vec!["SELECT 1", "SELECT 2", "SELECT 3"]);
        // Nothing is nothing, not one empty statement.
        assert!(split("postgres", "").is_empty());
        assert!(split("postgres", "   \n  ").is_empty());
        assert!(split("postgres", ";;;").is_empty());
        // One statement stays one, with or without its semicolon.
        assert_eq!(split("postgres", "SELECT 1"), vec!["SELECT 1"]);
        assert_eq!(split("postgres", "  SELECT 1 ;  "), vec!["SELECT 1"]);
    }

    /// A semicolon inside a STRING is not a boundary.
    ///
    /// This is the whole reason splitting is not `text.split(';')`: cutting
    /// here would send `INSERT INTO t VALUES ('a` to the server, which is
    /// either a syntax error or — worse — half a statement that parses.
    #[test]
    fn a_semicolon_inside_a_string_is_text() {
        let got = split("mysql", "INSERT INTO t VALUES ('a;b'); SELECT 1");
        assert_eq!(got, vec!["INSERT INTO t VALUES ('a;b')", "SELECT 1"]);
        // A doubled quote inside a string is an escaped quote, not the end.
        let got = split("postgres", "SELECT 'it''s; here'; SELECT 2");
        assert_eq!(got, vec!["SELECT 'it''s; here'", "SELECT 2"]);
        // A backslash escape, which MySQL has.
        let got = split("mysql", r"SELECT 'a\'; b'; SELECT 2");
        assert_eq!(got, vec![r"SELECT 'a\'; b'", "SELECT 2"]);
        // A quoted IDENTIFIER too — a column really can be called `a;b`.
        let got = split("postgres", "SELECT \"a;b\" FROM t; SELECT 2");
        assert_eq!(got, vec!["SELECT \"a;b\" FROM t", "SELECT 2"]);
        // And MySQL's backticks.
        let got = split("mysql", "SELECT `a;b` FROM t; SELECT 2");
        assert_eq!(got, vec!["SELECT `a;b` FROM t", "SELECT 2"]);
    }

    /// A semicolon inside a COMMENT is not a boundary either.
    #[test]
    fn a_semicolon_inside_a_comment_is_a_comment() {
        let got = split("postgres", "SELECT 1; -- and then; not this\nSELECT 2");
        assert_eq!(got, vec!["SELECT 1", "-- and then; not this\nSELECT 2"]);
        let got = split("postgres", "SELECT 1 /* a; b */ + 2; SELECT 3");
        assert_eq!(got, vec!["SELECT 1 /* a; b */ + 2", "SELECT 3"]);
        // An UNCLOSED comment swallows the rest rather than splitting inside
        // it: the server will say what is wrong with it, and cutting it into
        // pieces would mean a different error about a different thing.
        let got = split("postgres", "SELECT 1; /* never closed; SELECT 2");
        assert_eq!(got, vec!["SELECT 1", "/* never closed; SELECT 2"]);
    }

    /// A dollar-quoted body is one piece, semicolons and all.
    ///
    /// This is how every PL/pgSQL function is written, and splitting inside
    /// one would cut a function body into four statements that mean nothing.
    #[test]
    fn a_function_body_is_not_several_statements() {
        let sql = "CREATE FUNCTION f() RETURNS int AS $$ BEGIN RETURN 1; END; $$ LANGUAGE plpgsql; SELECT f()";
        let got = split("postgres", sql);
        assert_eq!(got.len(), 2, "{got:?}");
        assert!(got[0].contains("RETURN 1; END;"), "{:?}", got[0]);
        assert_eq!(got[1], "SELECT f()");
        // A TAGGED body, which is what you use when the body itself has `$$`.
        let sql = "CREATE FUNCTION f() AS $body$ SELECT 'a;b'; $body$ LANGUAGE sql; SELECT 2";
        let got = split("postgres", sql);
        assert_eq!(got.len(), 2, "{got:?}");
        assert!(got[0].contains("SELECT 'a;b';"), "{:?}", got[0]);
        // A LONE dollar is not a quote: a parameter marker and a money column
        // both carry one, and treating it as a quote would swallow the file.
        let got = split("postgres", "SELECT $1; SELECT 2");
        assert_eq!(got, vec!["SELECT $1", "SELECT 2"]);
        // Dollar quoting is POSTGRES's. In MySQL `$$` is not a quote.
        let got = split("mysql", "SELECT 1; SELECT $$; SELECT 3");
        assert_eq!(got.len(), 3, "{got:?}");
    }

    /// SQL Server's `GO` ends a batch, and it is not a statement.
    #[test]
    fn go_separates_a_batch_in_sql_server() {
        let got = split("mssql", "SELECT 1\nGO\nSELECT 2\nGO");
        assert_eq!(got, vec!["SELECT 1", "SELECT 2"]);
        // Case does not matter, and neither does trailing space.
        let got = split("mssql", "SELECT 1\ngo  \nSELECT 2");
        assert_eq!(got, vec!["SELECT 1", "SELECT 2"]);
        // A `GO` that is NOT alone on its line is not a separator — `SELECT
        // go FROM t` is a column called go.
        let got = split("mssql", "SELECT go FROM t");
        assert_eq!(got, vec!["SELECT go FROM t"]);
        let got = split("mssql", "SELECT 1 go");
        assert_eq!(got, vec!["SELECT 1 go"], "a trailing word is not a separator");
        // And it is SQL SERVER's: in Postgres `GO` is just a word.
        let got = split("postgres", "SELECT 1\nGO\nSELECT 2");
        assert_eq!(got.len(), 1, "{got:?}");
    }

    /// `GO` is a separator only as a whole LINE: a line that begins with
    /// `go` and goes on is a statement, and the real driver's kind is
    /// `sqlserver`.
    #[test]
    fn go_is_a_whole_line_not_the_start_of_one() {
        let got = split("sqlserver", "SELECT 1\nGO\nSELECT 2");
        assert_eq!(got, vec!["SELECT 1", "SELECT 2"]);
        let got = split("sqlserver", "SELECT *\nFROM t\ngoods\nWHERE 1 = 1");
        assert_eq!(got.len(), 1, "{got:?}");
        let got = split("sqlserver", "WHILE 1 = 1\nGOTO done\ndone:\nSELECT 1");
        assert_eq!(got.len(), 1, "{got:?}");
        // A GO that ends the text, with no newline after it.
        assert_eq!(split("sqlserver", "SELECT 1\nGO"), vec!["SELECT 1"]);
    }

    /// A backslash is an escape only where the dialect says so. In standard
    /// SQL `'C:\'` is a complete string, and reading `\'` as an escaped quote
    /// glued every statement after it into this one.
    #[test]
    fn a_backslash_is_an_escape_only_in_its_dialects() {
        let got = split("postgres", r"SELECT 'C:\'; SELECT 2");
        assert_eq!(got, vec![r"SELECT 'C:\'", "SELECT 2"]);
        let got = split("sqlite", r"INSERT INTO t VALUES ('a\'); SELECT 2");
        assert_eq!(got, vec![r"INSERT INTO t VALUES ('a\')", "SELECT 2"]);
        // Postgres's E-strings do escape.
        let got = split("postgres", r"SELECT E'a\'; b'; SELECT 2");
        assert_eq!(got, vec![r"SELECT E'a\'; b'", "SELECT 2"]);
        // ...but a word that merely ENDS in e does not make one.
        let got = split("postgres", r"SELECT name'x\'; SELECT 2");
        assert_eq!(got.len(), 2, "{got:?}");
        // MySQL escapes in both of its string quotes.
        let got = split("mariadb", r#"SELECT "a\"; b"; SELECT 2"#);
        assert_eq!(got, vec![r#"SELECT "a\"; b""#, "SELECT 2"]);
    }

    /// MySQL's own comment rules: `#` is a line comment, and `--` is one only
    /// when a space follows.
    #[test]
    fn mysql_comments_are_mysql_comments() {
        let got = split("mysql", "SELECT 1; # and then; not this\nSELECT 2");
        assert_eq!(got, vec!["SELECT 1", "# and then; not this\nSELECT 2"]);
        let got = split("mysql", "SELECT 1--1; SELECT 2");
        assert_eq!(got, vec!["SELECT 1--1", "SELECT 2"]);
        // `#` is not a comment in Postgres: there it is an operator.
        let got = split("postgres", "SELECT 1 # 2; SELECT 3");
        assert_eq!(got, vec!["SELECT 1 # 2", "SELECT 3"]);
    }

    /// `DELIMITER` changes the terminator until it is changed back, and the
    /// line itself is a client command, not a statement.
    #[test]
    fn mysql_delimiter_changes_the_terminator() {
        let text = "DELIMITER //\nCREATE PROCEDURE p() BEGIN SELECT 1; SELECT 2; END//\nDELIMITER ;\nCALL p();\nSELECT 3";
        let got = split("mysql", text);
        assert_eq!(
            got,
            vec!["CREATE PROCEDURE p() BEGIN SELECT 1; SELECT 2; END", "CALL p()", "SELECT 3"]
        );
        // A column called delimiter is a column.
        let got = split("mysql", "SELECT delimiter FROM t; SELECT 2");
        assert_eq!(got, vec!["SELECT delimiter FROM t", "SELECT 2"]);
    }

    /// A SQLite trigger is ONE statement, semicolons in its body and all, and
    /// a CASE inside it does not end the body early.
    #[test]
    fn a_sqlite_trigger_body_is_one_statement() {
        let text = "CREATE TRIGGER t AFTER INSERT ON a BEGIN \
                    UPDATE b SET n = CASE WHEN n > 0 THEN n ELSE 0 END; \
                    INSERT INTO log VALUES (1); END; SELECT 1";
        let got = split("sqlite", text);
        assert_eq!(got.len(), 2, "{got:?}");
        assert!(got[0].ends_with("END"), "{:?}", got[0]);
        assert_eq!(got[1], "SELECT 1");
        let got = split("sqlite", "CREATE TEMP TRIGGER t BEFORE DELETE ON a BEGIN SELECT 1; END;\nSELECT 2");
        assert_eq!(got.len(), 2, "{got:?}");
        // A statement that is not a trigger still splits at every semicolon,
        // and an `end` column is a column.
        let got = split("sqlite", "BEGIN; SELECT end FROM t; COMMIT");
        assert_eq!(got, vec!["BEGIN", "SELECT end FROM t", "COMMIT"]);
    }

    /// Postgres block comments nest: the inner `*/` does not end the outer.
    #[test]
    fn postgres_block_comments_nest() {
        let got = split("postgres", "SELECT 1 /* a /* b */ c; */; SELECT 2");
        assert_eq!(got, vec!["SELECT 1 /* a /* b */ c; */", "SELECT 2"]);
        // In MySQL they do not.
        let got = split("mysql", "SELECT 1 /* a /* b */; SELECT 2");
        assert_eq!(got, vec!["SELECT 1 /* a /* b */", "SELECT 2"]);
    }

    /// An engine whose statements are not SQL gets its text back whole.
    ///
    /// A Mongo command document is JSON, and a JSON object with semicolons in
    /// its strings is one command. Splitting it would destroy it.
    #[test]
    fn a_document_is_one_statement_however_many_semicolons_it_has() {
        let doc = "{ \"find\": \"t\", \"filter\": { \"a\": \"x;y\" } }";
        assert_eq!(split("mongodb", doc), vec![doc]);
        assert_eq!(split("redis", "SET a \"x;y\""), vec!["SET a \"x;y\""]);
        // Still nothing from nothing.
        assert!(split("mongodb", "  ").is_empty());
    }

    /// Two documents are two commands. They cannot be sent as one — a server
    /// that is handed `{…}{…}` answers about trailing characters — and a client
    /// is not the place that learns this: the GUI's box and the editor's buffer
    /// both hold several, and both used to send them as one.
    #[test]
    fn two_documents_are_two_statements() {
        let text = "{\"find\": \"a\"}\n{\"find\": \"b\"}";
        assert_eq!(split("mongodb", text), vec!["{\"find\": \"a\"}", "{\"find\": \"b\"}"]);
        assert_eq!(split("dynamodb", text).len(), 2, "a document store is a document store");
    }

    /// A document written out over many lines is still ONE, and a brace inside
    /// a string is a character rather than a boundary.
    #[test]
    fn a_pretty_printed_document_is_still_one_statement() {
        let text = "{\n  \"find\": \"t\",\n  \"filter\": { \"a\": \"}{\" }\n}\n";
        let out = split("mongodb", text);
        assert_eq!(out.len(), 1, "{out:?}");
        assert!(out[0].ends_with('}'));
        assert!(out[0].contains("\"}{\""), "the braces in the value survived");
    }

    /// An escaped quote does not end the string it is in, so the braces after
    /// it are still inside the value.
    #[test]
    fn an_escaped_quote_does_not_end_a_string() {
        let text = r#"{"a": "x\"} {"} {"b": 1}"#;
        assert_eq!(split("mongodb", text).len(), 2, "{text}");
    }

    /// A command language is written one per line, and that is how it runs.
    #[test]
    fn a_command_language_splits_by_line() {
        assert_eq!(split("redis", "GET a\n\nDEL b\n"), vec!["GET a", "DEL b"]);
        assert_eq!(split("s3", "ls one\nls two"), vec!["ls one", "ls two"]);
        assert_eq!(split("cloudwatch", "tail x"), vec!["tail x"]);
    }

    /// And a pipeline is not cut at all: a Flux query spans lines and means
    /// nothing in halves. The same answer covers a dialect this module has
    /// never been taught — the server says what it thinks of the whole text.
    #[test]
    fn a_pipeline_is_one_statement() {
        let flux = "from(bucket: \"b\")\n  |> range(start: -1h)\n  |> count()";
        assert_eq!(split("influxdb", flux), vec![flux]);
        assert_eq!(split("something-new", "a\nb").len(), 1);
    }
}
