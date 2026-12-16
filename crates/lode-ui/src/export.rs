//! Export a loaded page.
//!
//! What is exported is what is LOADED — the rows the grid actually has — and the
//! UI says so. An export that silently paged the whole table in the background
//! would be a different feature with a different cost, and offering it under the
//! same button would mean the user could not tell which one they got.

use std::fmt::Write as _;
use std::path::Path;

use lode_proto::{cell_text, Column};
use serde_json::Value;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Format {
    Csv,
    Tsv,
    Json,
}

impl Format {
    pub fn label(&self) -> &'static str {
        match self {
            Format::Csv => "CSV",
            Format::Tsv => "TSV",
            Format::Json => "JSON",
        }
    }

    pub fn extension(&self) -> &'static str {
        match self {
            Format::Csv => "csv",
            Format::Tsv => "tsv",
            Format::Json => "json",
        }
    }
}

/// RFC 4180 quoting: a field is quoted when it holds the delimiter, a quote or a
/// newline, and an inner quote is doubled. Without this a cell containing a
/// comma turns one row into two columns and the file is quietly wrong.
///
/// An EMPTY text is quoted too (`""`), so it is not the same field as a NULL,
/// which is written as nothing at all. They were indistinguishable, and they
/// are different answers.
fn csv_field(s: &str, delim: char) -> String {
    if s.is_empty() || s.contains(delim) || s.contains('"') || s.contains('\n') || s.contains('\r') {
        format!("\"{}\"", s.replace('"', "\"\""))
    } else {
        s.to_string()
    }
}

/// The byte-order mark a CSV starts with, so a spreadsheet reads it as UTF-8.
/// Without it Excel opened Cyrillic as mojibake.
const BOM: &str = "\u{feff}";

/// A TEXT cell that a spreadsheet would take for a formula.
///
/// `=HYPERLINK(…)` in a cell somebody exported is a formula the person who
/// opens the file runs; a leading `'` makes it text again. Only text: a
/// negative NUMBER also starts with `-`, and is a number.
fn defuse(v: &Value, text: String) -> String {
    match v {
        Value::String(_) if text.starts_with(['=', '+', '-', '@', '\t', '\r']) => format!("'{text}"),
        _ => text,
    }
}

/// One field of a row, as CSV or TSV.
fn cell(v: Option<&Value>, delim: char) -> String {
    match v {
        None | Some(Value::Null) => String::new(),
        Some(v) => {
            let text = cell_text(v).unwrap_or_default();
            let text = if delim == ',' { defuse(v, text) } else { text };
            csv_field(&text, delim)
        }
    }
}

/// The names a JSON object is keyed by: each column's own, and a second
/// `id` becomes `id_2`. `SELECT a.id, b.id` has two columns of one name, and an
/// object holds one of them — the other was silently dropped.
pub fn unique_names(columns: &[Column]) -> Vec<String> {
    let mut out: Vec<String> = Vec::with_capacity(columns.len());
    for c in columns {
        let mut name = c.name.clone();
        let mut n = 2;
        while out.contains(&name) {
            name = format!("{}_{n}", c.name);
            n += 1;
        }
        out.push(name);
    }
    out
}

fn object(names: &[String], r: &[Value]) -> Value {
    let mut m = serde_json::Map::new();
    for (i, n) in names.iter().enumerate() {
        m.insert(n.clone(), r.get(i).cloned().unwrap_or(Value::Null));
    }
    Value::Object(m)
}

/// Render the rows. A SQL NULL is an EMPTY field in CSV/TSV and a JSON `null` —
/// never the text "NULL", which is a value a column can legitimately hold.
pub fn render(columns: &[Column], rows: &[Vec<Value>], format: Format) -> String {
    match format {
        Format::Json => {
            let names = unique_names(columns);
            let objs: Vec<Value> = rows.iter().map(|r| object(&names, r)).collect();
            serde_json::to_string_pretty(&objs).unwrap_or_else(|_| "[]".into())
        }
        Format::Csv | Format::Tsv => {
            let delim = if format == Format::Csv { ',' } else { '\t' };
            let mut out = String::new();
            if format == Format::Csv {
                out.push_str(BOM);
            }
            let _ = writeln!(out, "{}", header(columns, delim));
            for r in rows {
                let _ = writeln!(out, "{}", line(columns, r, delim));
            }
            out
        }
    }
}

/// Where a path typed into the export row points.
///
/// `~/x.csv` is in the home folder, as everywhere else on this machine; it
/// used to create a directory called `~` in whatever folder the window was
/// started from. A RELATIVE path is in the home folder too, rather than in
/// that folder, which for a desktop launcher is `/`. `~user` is refused rather
/// than guessed at.
///
/// The error is a CATALOGUE KEY, not a sentence: this module draws nothing and
/// knows no language, and the window that shows the refusal does.
pub fn resolve_path(typed: &str, home: Option<&Path>) -> Result<std::path::PathBuf, &'static str> {
    let t = typed.trim();
    if t.is_empty() {
        return Err("toast.name_file");
    }
    let home = || home.map(Path::to_path_buf).ok_or("export.no_home");
    if t == "~" {
        return Err("export.is_home");
    }
    if let Some(rest) = t.strip_prefix("~/") {
        return Ok(home()?.join(rest));
    }
    if t.starts_with('~') {
        return Err("path.other_home");
    }
    let p = Path::new(t);
    if p.is_absolute() {
        Ok(p.to_path_buf())
    } else {
        Ok(home()?.join(p))
    }
}

/// The file written while an export is in progress, renamed over the real one
/// only once it is complete — so a failure leaves the old file, or none, and
/// never half of one.
fn partial(path: &Path) -> std::path::PathBuf {
    let mut name = path.file_name().map(|n| n.to_os_string()).unwrap_or_default();
    name.push(".part");
    path.with_file_name(name)
}

/// One line of CSV or TSV: the column NAMES.
fn header(columns: &[Column], delim: char) -> String {
    columns
        .iter()
        .map(|c| csv_field(&c.name, delim))
        .collect::<Vec<_>>()
        .join(&delim.to_string())
}

/// One line of CSV or TSV: a row's cells, in the columns' order.
///
/// By POSITION against the column list, not by whatever the row happens to
/// hold: a row shorter than the header gets empty cells rather than a line with
/// fewer separators, which would move every column after it.
fn line(columns: &[Column], row: &[Value], delim: char) -> String {
    (0..columns.len())
        .map(|i| cell(row.get(i), delim))
        .collect::<Vec<_>>()
        .join(&delim.to_string())
}

/// Write the rendered rows to `path`, creating parent directories.
/// A file being written a page at a time.
///
/// WHY IT IS NOT ONE CALL. `write` renders every row into one string and then
/// writes it: fine for the two hundred rows a page holds, and not fine for a
/// table of two million, where it would want the whole table in memory twice —
/// once as rows and once as text — to produce a file that is written in one go
/// at the end. This holds a `BufWriter` open and takes the rows as they arrive.
///
/// The FORMATS differ in what a file needs around its rows, which is the whole
/// reason this is a type and not a loop: CSV and TSV need a header once, JSON
/// needs brackets and a comma between every pair but not after the last. A
/// writer that forgot the last bracket would produce a file that parses as
/// nothing.
pub struct Streaming {
    out: std::io::BufWriter<std::fs::File>,
    format: Format,
    columns: Vec<Column>,
    /// The JSON keys — see `unique_names`.
    names: Vec<String>,
    written: usize,
    path: std::path::PathBuf,
    /// Set by `finish`. A writer dropped without it is an export that failed,
    /// and its `.part` file is removed.
    done: bool,
}

impl Streaming {
    /// Open the file and write whatever comes BEFORE the rows.
    pub fn new(path: &Path, columns: &[Column], format: Format) -> anyhow::Result<Self> {
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent)?;
            }
        }
        let file = std::fs::File::create(partial(path))?;
        let mut out = std::io::BufWriter::new(file);
        use std::io::Write;
        match format {
            Format::Json => write!(out, "[")?,
            Format::Csv => writeln!(out, "{BOM}{}", header(columns, ','))?,
            Format::Tsv => writeln!(out, "{}", header(columns, '\t'))?,
        }
        Ok(Streaming {
            out,
            format,
            columns: columns.to_vec(),
            names: unique_names(columns),
            written: 0,
            path: path.to_path_buf(),
            done: false,
        })
    }

    pub fn written(&self) -> usize {
        self.written
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// One page of rows.
    pub fn push(&mut self, rows: &[Vec<Value>]) -> anyhow::Result<()> {
        use std::io::Write;
        for row in rows {
            match self.format {
                Format::Json => {
                    // The comma goes BEFORE every row but the first, so there
                    // is never a trailing one — a file ending in `,]` parses as
                    // nothing, and the alternative is knowing in advance which
                    // row is last, which a stream does not.
                    if self.written > 0 {
                        write!(self.out, ",")?;
                    }
                    write!(self.out, "{}", object(&self.names, row))?;
                }
                Format::Csv => writeln!(self.out, "{}", line(&self.columns, row, ','))?,
                Format::Tsv => writeln!(self.out, "{}", line(&self.columns, row, '\t'))?,
            }
            self.written += 1;
        }
        Ok(())
    }

    /// Write whatever comes AFTER the rows, and flush.
    pub fn finish(mut self) -> anyhow::Result<usize> {
        use std::io::Write;
        if self.format == Format::Json {
            write!(self.out, "]")?;
        }
        self.out.flush()?;
        self.out.get_ref().sync_all()?;
        std::fs::rename(partial(&self.path), &self.path)?;
        self.done = true;
        Ok(self.written)
    }
}

impl Drop for Streaming {
    fn drop(&mut self) {
        if !self.done {
            let _ = std::fs::remove_file(partial(&self.path));
        }
    }
}

pub fn write(path: &Path, columns: &[Column], rows: &[Vec<Value>], format: Format) -> anyhow::Result<usize> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)?;
        }
    }
    let body = render(columns, rows, format);
    // Whole or not at all: see `partial`.
    let part = partial(path);
    if let Err(e) = std::fs::write(&part, body.as_bytes()).and_then(|_| std::fs::rename(&part, path)) {
        let _ = std::fs::remove_file(&part);
        return Err(e.into());
    }
    Ok(rows.len())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn named(names: &[&str]) -> Vec<Column> {
        names
            .iter()
            .map(|n| Column { name: n.to_string(), type_name: String::new(), kind: String::new() })
            .collect()
    }

    /// A streamed file is the same file, page by page.
    ///
    /// The thing that goes wrong in a streaming writer is the EDGES — a header
    /// written twice, a trailing comma, a missing bracket — and every one of
    /// them produces a file that parses as nothing while looking roughly right.
    #[test]
    fn a_streamed_file_is_whole() {
        let dir = std::env::temp_dir().join(format!("lode-export-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let c = named(&["a", "b"]);
        let page1 = vec![vec![json!(1), json!("x")], vec![json!(2), json!("y")]];
        let page2 = vec![vec![json!(3), json!("z")]];

        for (fmt, name) in [(Format::Json, "j.json"), (Format::Csv, "c.csv"), (Format::Tsv, "t.tsv")] {
            let path = dir.join(name);
            let mut w = Streaming::new(&path, &c, fmt).expect("opens");
            w.push(&page1).expect("first page");
            w.push(&page2).expect("second page");
            let n = w.finish().expect("closes");
            assert_eq!(n, 3, "{name}");
            let text = std::fs::read_to_string(&path).expect("reads back");
            match fmt {
                Format::Json => {
                    // It PARSES, which is the only thing that matters about a
                    // JSON file, and holds all three rows in order.
                    let v: Value = serde_json::from_str(&text).expect("valid JSON");
                    let arr = v.as_array().expect("an array");
                    assert_eq!(arr.len(), 3);
                    assert_eq!(arr[0]["a"], json!(1));
                    assert_eq!(arr[2]["b"], json!("z"));
                    assert!(!text.contains(",]"), "a trailing comma: {text}");
                }
                _ => {
                    let lines: Vec<&str> = text.lines().collect();
                    assert_eq!(lines.len(), 4, "a header and three rows: {text}");
                    assert_eq!(lines[0].matches(if fmt == Format::Csv { ',' } else { '\t' }).count(), 1);
                    assert!(lines[1].starts_with('1'));
                    assert!(lines[3].starts_with('3'));
                }
            }
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Nothing pushed at all still leaves a file that parses.
    #[test]
    fn an_empty_export_is_still_a_file() {
        let dir = std::env::temp_dir().join(format!("lode-export-empty-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let c = named(&["a"]);
        let path = dir.join("e.json");
        let w = Streaming::new(&path, &c, Format::Json).expect("opens");
        assert_eq!(w.finish().expect("closes"), 0);
        let text = std::fs::read_to_string(&path).expect("reads");
        let v: Value = serde_json::from_str(&text).expect("valid JSON");
        assert_eq!(v.as_array().map(Vec::len), Some(0));

        let path = dir.join("e.csv");
        let w = Streaming::new(&path, &c, Format::Csv).expect("opens");
        assert_eq!(w.finish().expect("closes"), 0);
        let text = std::fs::read_to_string(&path).expect("reads");
        assert_eq!(text.lines().count(), 1, "the header, and nothing else");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A row shorter than the header does not move the columns after it.
    #[test]
    fn a_short_row_keeps_its_separators() {
        let c = named(&["a", "b", "c"]);
        assert_eq!(super::line(&c, &[json!(1)], ','), "1,,");
        assert_eq!(super::line(&c, &[], '\t'), "\t\t");
    }

    fn cols() -> Vec<Column> {
        vec![
            Column { name: "id".into(), type_name: "INTEGER".into(), kind: "integer".into() },
            Column { name: "note".into(), type_name: "TEXT".into(), kind: "text".into() },
        ]
    }

    #[test]
    fn csv_quotes_what_it_must_and_leaves_null_empty() {
        let rows = vec![
            vec![json!(1), json!("plain")],
            vec![json!(2), json!("has, comma")],
            vec![json!(3), json!("has \"quote\"")],
            vec![json!(4), Value::Null],
            // A string that READS like NULL must survive as that string.
            vec![json!(5), json!("NULL")],
        ];
        let out = render(&cols(), &rows, Format::Csv);
        let lines: Vec<&str> = out.lines().collect();
        assert_eq!(lines[0], "\u{feff}id,note", "a CSV says it is UTF-8");
        assert_eq!(lines[1], "1,plain");
        assert_eq!(lines[2], "2,\"has, comma\"");
        assert_eq!(lines[3], "3,\"has \"\"quote\"\"\"");
        assert_eq!(lines[4], "4,", "a NULL is an empty field");
        assert_eq!(lines[5], "5,NULL", "the STRING \"NULL\" is not a null");
    }

    /// An empty text is not a NULL, a formula is defused but a negative number
    /// is not, and two columns of one name are both kept.
    #[test]
    fn a_spreadsheet_reads_back_what_was_there() {
        let rows = vec![
            vec![json!(1), json!("")],
            vec![json!(-2), json!("=HYPERLINK(1)")],
        ];
        let out = render(&cols(), &rows, Format::Csv);
        let lines: Vec<&str> = out.lines().collect();
        assert_eq!(lines[1], "1,\"\"", "empty text is quoted, NULL is not");
        assert_eq!(lines[2], "-2,'=HYPERLINK(1)");
        let dup = vec![
            Column { name: "id".into(), type_name: String::new(), kind: String::new() },
            Column { name: "id".into(), type_name: String::new(), kind: String::new() },
        ];
        let j: Vec<serde_json::Map<String, Value>> =
            serde_json::from_str(&render(&dup, &[vec![json!(1), json!(2)]], Format::Json)).unwrap();
        assert_eq!((j[0]["id"].clone(), j[0]["id_2"].clone()), (json!(1), json!(2)));
    }

    /// `~/` is home, a relative path is under home, `~user` is refused.
    #[test]
    fn an_export_path_means_what_it_says() {
        let h = Path::new("/home/me");
        assert_eq!(resolve_path("~/x.csv", Some(h)).unwrap(), Path::new("/home/me/x.csv"));
        assert_eq!(resolve_path("out/x.csv", Some(h)).unwrap(), Path::new("/home/me/out/x.csv"));
        assert_eq!(resolve_path("/tmp/x.csv", Some(h)).unwrap(), Path::new("/tmp/x.csv"));
        assert!(resolve_path("~bob/x.csv", Some(h)).is_err());
        assert!(resolve_path("  ", Some(h)).is_err());
        assert!(resolve_path("x.csv", None).is_err());
    }

    /// A failed export leaves no half file behind.
    #[test]
    fn an_unfinished_export_leaves_nothing() {
        let dir = std::env::temp_dir().join(format!("lode-export-part-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join("x.csv");
        let _ = std::fs::remove_file(&path);
        {
            let mut w = Streaming::new(&path, &cols(), Format::Csv).unwrap();
            w.push(&[vec![json!(1), json!("a")]]).unwrap();
            // dropped without `finish`
        }
        assert!(!path.exists());
        assert!(!partial(&path).exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn tsv_uses_tabs() {
        let rows = vec![vec![json!(1), json!("a,b")]];
        let out = render(&cols(), &rows, Format::Tsv);
        assert_eq!(out.lines().nth(1), Some("1\ta,b"), "a comma needs no quoting in TSV");
    }

    #[test]
    fn json_keeps_null_as_null() {
        let rows = vec![vec![json!(1), Value::Null]];
        let out = render(&cols(), &rows, Format::Json);
        let back: Vec<serde_json::Map<String, Value>> = serde_json::from_str(&out).unwrap();
        assert_eq!(back[0]["id"], json!(1));
        assert_eq!(back[0]["note"], Value::Null);
    }

    #[test]
    fn a_short_row_pads_rather_than_shifting() {
        // A driver that returns fewer cells than columns must not make the file
        // misaligned; the missing cell is empty, in its own position.
        let rows = vec![vec![json!(1)]];
        let out = render(&cols(), &rows, Format::Csv);
        assert_eq!(out.lines().nth(1), Some("1,"));
    }
}
