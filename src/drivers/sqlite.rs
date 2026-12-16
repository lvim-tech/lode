// lode/drivers/sqlite: the SQLite driver.
//
// SQLite is an embedded, SYNCHRONOUS engine (a C library), so every operation
// runs on `spawn_blocking` — off the async runtime's worker threads — while the
// same async trait the network drivers use is preserved. The connection is a
// file path (":memory:" for an in-memory database); there is no host/port/auth.
// Values come back through rusqlite's owned Value and render as text.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use base64::Engine as _;
use rusqlite::types::Value as SqlValue;
use rusqlite::Connection as SqliteConn;

use crate::driver::{CancelHandle, Connection, Driver, ResultStream};
use crate::net::NetContext;
use crate::spec::{
    AuthKind, Caps, Column, ConnSpec, DriverMeta, Index, Node, ObjRef, ParamSpec, ParamType,
    RowOutcome, RowPlan, TableColumn, Value,
};

const PARAMS: &[ParamSpec] = &[ParamSpec {
    key: "file",
    label: "Database file",
    kind: ParamType::File,
    required: true,
    secret: false,
    default: Some(":memory:"),
}];

const META: DriverMeta = DriverMeta {
    kind: "sqlite",
    display: "SQLite",
    default_port: None,
    params: PARAMS,
    auth: &[AuthKind::None],
    caps: Caps {
        sql: true,
        schemas: true,
        cancel: true, // sqlite3_interrupt, through the handle taken at open
        tls: false,
        tunnel: false,
        multi_db: false,
        kv: false,
        indexes: true, // PRAGMA index_list / index_info
        ddl: true,     // sqlite_master.sql — the ORIGINAL CREATE text, verbatim
        // sqlite binds every value and rolls back a write that was not one row.
        edit: true,
        // PRAGMAs, all of them reads.
        metrics: true,
    },
    hint: "SELECT * FROM table LIMIT 100",
    browse: "SELECT {columns} FROM {qualified} {clauses} LIMIT {limit};",
    browse_by_kind: &[],
    count: "SELECT COUNT(*) AS n FROM {qualified};",
    query_form: &[],
    query_template: "",
    browse_form: crate::spec::SQL_BROWSE_FORM,
    time_filter: crate::spec::SQL_TIME_FILTER,
    builder_ops: crate::spec::SQL_BUILDER_OPS,
    ddl_ops: SQLITE_DDL_OPS,
    types: crate::spec::SQLITE_TYPES,
    inspectors: &[],
};

/// SQLite's own spellings.
///
/// It has `ALTER TABLE … ADD COLUMN`, and since 3.25 `RENAME COLUMN`, and
/// since 3.35 `DROP COLUMN` — so the standard three are right. What it does
/// NOT have is a qualified index name in `DROP INDEX`: an index belongs to the
/// schema, not to the table, and `DROP INDEX t.i` is a syntax error.
///
/// `ADD COLUMN` also carries a warning worth its line: SQLite cannot add a
/// NOT NULL column without a default to a table that has rows. The template
/// does not try to say that — it is the server's objection and the server
/// phrases it better — but it is why the generated statement is for reading
/// rather than for running blind.
const SQLITE_DDL_OPS: &[crate::spec::DdlOp] = &[
    crate::spec::DdlOp {
        op: "add_column",
        label: "Add a column\u{2026}",
        template: "ALTER TABLE {qualified} ADD COLUMN {column} {type};",
        asks: crate::spec::ASK_NEW_COLUMN,
        scope: crate::spec::DdlScope::Column,
    },
    crate::spec::DdlOp {
        op: "rename_column",
        label: "Rename this column\u{2026}",
        template: "ALTER TABLE {qualified} RENAME COLUMN {column} TO {to};",
        asks: crate::spec::ASK_RENAME,
        scope: crate::spec::DdlScope::Column,
    },
    crate::spec::DdlOp {
        op: "drop_column",
        label: "Drop this column",
        template: "ALTER TABLE {qualified} DROP COLUMN {column};",
        asks: crate::spec::ASK_COLUMN,
        scope: crate::spec::DdlScope::Column,
    },
    // NO `alter_type`. SQLite has no statement for it: changing a column's
    // type means building a new table, copying the rows and swapping the
    // names. An operation offered here that always fails would be worse than
    // one that is missing, and a four-statement recipe is not something to
    // generate behind a menu item.
    crate::spec::DdlOp {
        op: "create_index",
        label: "Index these columns\u{2026}",
        template: "CREATE {unique} INDEX {index} ON {qualified} ({columns});",
        asks: crate::spec::ASK_UNIQUE_INDEX,
        scope: crate::spec::DdlScope::Column,
    },
    crate::spec::DdlOp {
        op: "drop_index",
        label: "Drop this index",
        template: "DROP INDEX {index};",
        asks: crate::spec::ASK_DROP_INDEX,
        scope: crate::spec::DdlScope::Index,
    },
    // The one opened on a SCHEMA rather than on a table that exists.
    crate::spec::SQL_DDL_COMMON[5],
    crate::spec::SQL_DDL_COMMON[6],
];

/// The SQLite driver.
pub struct SqliteDriver;

impl SqliteDriver {
    pub fn new() -> Self {
        SqliteDriver
    }
}

#[async_trait]
impl Driver for SqliteDriver {
    fn meta(&self) -> &'static DriverMeta {
        &META
    }

    async fn connect(&self, spec: &ConnSpec, _net: NetContext) -> anyhow::Result<Box<dyn Connection>> {
        let file = spec.param_path("file")?;
        let conn = tokio::task::spawn_blocking(move || {
            if file.as_str() == ":memory:" {
                SqliteConn::open_in_memory()
            } else {
                SqliteConn::open(&file)
            }
        })
        .await?
        .map_err(|e| anyhow::anyhow!("sqlite open failed: {e}"))?;
        let interrupt = Arc::new(conn.get_interrupt_handle());
        Ok(Box::new(SqliteConnection {
            conn: Arc::new(Mutex::new(conn)),
            interrupt,
            stopped: Arc::new(AtomicBool::new(false)),
        }))
    }
}

/// Convert an owned rusqlite Value to our text-first cell Value.
fn cell(v: SqlValue) -> Value {
    match v {
        SqlValue::Null => Value::Null,
        SqlValue::Integer(i) => Value::Int(i),
        SqlValue::Real(f) => Value::Float(f),
        SqlValue::Text(s) => Value::Text(s),
        SqlValue::Blob(b) => Value::Bytes {
            b64: base64::engine::general_purpose::STANDARD.encode(&b),
            len: b.len(),
        },
    }
}

/// Bytes as a person reads them. A page count times a page size is a number
/// nobody can hold; "4.0 MiB" is the same fact and can be acted on.
fn human_bytes(n: i64) -> String {
    const UNITS: [&str; 5] = ["B", "KiB", "MiB", "GiB", "TiB"];
    let mut v = n as f64;
    let mut u = 0;
    while v >= 1024.0 && u < UNITS.len() - 1 {
        v /= 1024.0;
        u += 1;
    }
    if u == 0 {
        format!("{n} B")
    } else {
        format!("{v:.1} {}", UNITS[u])
    }
}

fn display(v: &Value) -> String {
    match v {
        Value::Null => "NULL".into(),
        Value::Bool(b) => b.to_string(),
        Value::Int(i) => i.to_string(),
        Value::Float(f) => f.to_string(),
        Value::Text(s) => s.clone(),
        other => format!("{other:?}"),
    }
}

/// The statement for a row write, and the values to bind to it.
///
/// The SQL is `super::rowsql`'s, in every dialect's shared shape — this was
/// the only driver that could edit a row, so the building of it lived here
/// while fourteen others could not. The BINDS stay sqlite's own: it is
/// typed by affinity, so a number that arrived as a number goes out as one
/// rather than as text for the column to re-read.
fn row_statement(plan: &RowPlan) -> anyhow::Result<(String, Vec<SqlValue>)> {
    let (stmt, values) = super::rowsql::row_statement(plan, super::rowsql::ANSI)?;
    Ok((stmt, values.iter().map(bind).collect()))
}

fn bind(v: &Value) -> SqlValue {
    match v {
        Value::Null => SqlValue::Null,
        Value::Bool(b) => SqlValue::Integer(*b as i64),
        Value::Int(i) => SqlValue::Integer(*i),
        Value::Float(f) => SqlValue::Real(*f),
        Value::Text(s) => SqlValue::Text(s.clone()),
        Value::Bytes { b64, .. } => match base64::engine::general_purpose::STANDARD.decode(b64) {
            Ok(bytes) => SqlValue::Blob(bytes),
            // Undecodable base64 is a bug upstream, not a reason to write
            // something else into the column.
            Err(_) => SqlValue::Null,
        },
        // Everything left is a shape SQLite has no column type for. It goes in
        // as the text it displays as, which is what SQLite would store anyway.
        Value::Json(j) => SqlValue::Text(j.to_string()),
        Value::Timestamp(s) | Value::Oid(s) => SqlValue::Text(s.clone()),
        Value::Ext { text, .. } => SqlValue::Text(text.clone()),
    }
}

/// A live SQLite connection. The engine is behind a mutex so blocking calls run
/// on spawn_blocking with a 'static handle.
struct SqliteConnection {
    conn: Arc<Mutex<SqliteConn>>,
    /// `sqlite3_interrupt` for this connection. Taken at open, because the
    /// handle is the one thing that can reach a statement while the mutex
    /// above is held by the blocking thread running it.
    interrupt: Arc<rusqlite::InterruptHandle>,
    /// Set by a cancel, read between the statements of a batch.
    /// `sqlite3_interrupt` only reaches a statement that is RUNNING: one that
    /// lands while the next statement of `a; b; c` is being prepared does
    /// nothing, and the rest of the batch — its writes included — ran on a
    /// thread nobody was waiting for any more.
    stopped: Arc<AtomicBool>,
}

/// Stops the statement running on one SQLite connection. "Embedded and fast"
/// is true of most statements and false of a cross join or a recursive CTE
/// over a big file, and those held the connection with nothing to stop them.
struct SqliteCancel(Arc<rusqlite::InterruptHandle>, Arc<AtomicBool>);

#[async_trait]
impl CancelHandle for SqliteCancel {
    async fn cancel(&self) -> anyhow::Result<()> {
        self.1.store(true, Ordering::SeqCst);
        self.0.interrupt();
        Ok(())
    }
}

impl SqliteConnection {
    /// Run the statements in `sql` on a blocking thread. When none returns
    /// columns (DDL/DML), their changed-row counts add up to `affected`.
    async fn run(&self, sql: String) -> anyhow::Result<(Vec<Column>, Vec<Vec<Value>>, Option<u64>)> {
        let (c, r, a, _) = self.run_within(sql, None).await?;
        Ok((c, r, a))
    }

    /// `run`, reading each result only while it fits in `limit` bytes (see
    /// `RowBudget`). The budget is PER RESULT: a statement before the last
    /// one that returned rows is not shown, so it must not spend the shown
    /// one's room. The budget of the result shown comes back, to say whether
    /// it was cut.
    async fn run_within(
        &self,
        sql: String,
        limit: Option<usize>,
    ) -> anyhow::Result<(Vec<Column>, Vec<Vec<Value>>, Option<u64>, RowBudget)> {
        let arc = self.conn.clone();
        let stopped = self.stopped.clone();
        tokio::task::spawn_blocking(move || -> anyhow::Result<_> {
            let conn = arc.lock().unwrap();
            // A new call: a cancel meant for the one before is not for this one.
            stopped.store(false, Ordering::SeqCst);
            // EVERY statement in the text, in order, each through SQLite's own
            // parser (`Batch` steps over the tail `prepare` leaves). The first
            // version prepared only the first: `SELECT …; DELETE …` ran the
            // SELECT and silently dropped the DELETE, and `UPDATE …; SELECT …`
            // went through `execute_batch`, which ran both and threw the rows
            // away. Now a statement that changes rows adds to `affected`, and
            // the LAST one that returns columns is the result shown.
            let mut result: Option<(Vec<Column>, Vec<Vec<Value>>, RowBudget)> = None;
            let mut changed: u64 = 0;
            let mut batch = rusqlite::Batch::new(&conn, &sql);
            loop {
                if stopped.load(Ordering::SeqCst) {
                    anyhow::bail!("interrupted");
                }
                let Some(mut stmt) = batch.next().map_err(|e| anyhow::anyhow!("{e}"))? else {
                    break;
                };
                let ncol = stmt.column_count();
                if ncol == 0 {
                    // `changes()` is the count of the last INSERT/UPDATE/DELETE, and DDL does not reset it:
                    // `INSERT … (3 rows); CREATE INDEX …` read 3 twice and said 6. Counted only when this
                    // statement moved the running total.
                    let before = conn.total_changes();
                    stmt.raw_execute().map_err(|e| anyhow::anyhow!("{e}"))?;
                    if conn.total_changes() != before {
                        changed += conn.changes();
                    }
                    continue;
                }
                let mut budget = RowBudget::of_bytes(limit);
                let (columns, out) = read_rows(&mut stmt, ncol, &mut budget)?;
                result = Some((columns, out, budget));
            }
            Ok(match result {
                Some((columns, out, budget)) => (columns, out, None, budget),
                None => (Vec::new(), Vec::new(), Some(changed), RowBudget::of_bytes(None)),
            })
        })
        .await?
    }
}

/// The columns and rows of one statement that returns some.
fn read_rows(
    stmt: &mut rusqlite::Statement<'_>,
    ncol: usize,
    budget: &mut RowBudget,
) -> anyhow::Result<(Vec<Column>, Vec<Vec<Value>>)> {
    // The DECLARED type, where SQLite has one.
    //
    // It said nothing at all before, which was defensible while the
    // type was only ever shown — SQLite's types are advisory, and a
    // column declared INTEGER can hold a string. It is not defensible
    // now that the engine derives a `kind` from it: saying nothing
    // means every column of every SQLite query reads as `unknown`,
    // and a client that could have put a declared INTEGER on a value
    // axis has to go back to guessing from the page.
    //
    // `decl_type` is None for an expression (`COUNT(*)`, `a + b`),
    // which is correct: that column has no declared type, and an
    // empty string is how this struct says so.
    let columns: Vec<Column> = stmt
        .columns()
        .iter()
        .map(|c| Column {
            name: c.name().to_string(),
            type_name: c.decl_type().unwrap_or_default().to_string(),
        })
        .collect();
    let mut out: Vec<Vec<Value>> = Vec::new();
    let mut rows = stmt.query([]).map_err(|e| anyhow::anyhow!("{e}"))?;
    while let Some(r) = rows.next().map_err(|e| anyhow::anyhow!("{e}"))? {
        let mut row = Vec::with_capacity(ncol);
        for i in 0..ncol {
            let v: SqlValue = r.get(i).map_err(|e| anyhow::anyhow!("{e}"))?;
            row.push(cell(v));
        }
        // Spent: stop STEPPING the statement, which is what keeps the
        // memory down — SQLite produces rows one at a time.
        if !budget.take(&row) {
            break;
        }
        out.push(row);
    }
    Ok((columns, out))
}

use super::buffered::RowBudget;

#[async_trait]
impl Connection for SqliteConnection {
    fn cancel_token(&self) -> Option<Box<dyn CancelHandle>> {
        Some(Box::new(SqliteCancel(self.interrupt.clone(), self.stopped.clone())))
    }

    async fn databases(&mut self) -> anyhow::Result<Vec<String>> {
        let (_c, rows, _a) = self.run("PRAGMA database_list".to_string()).await?;
        // PRAGMA database_list → (seq, name, file); the name is column 1.
        Ok(rows
            .into_iter()
            .filter_map(|r| match r.get(1) {
                Some(Value::Text(s)) => Some(s.clone()),
                _ => None,
            })
            .collect())
    }

    async fn switch_database(&mut self, _db: &str) -> anyhow::Result<()> {
        Err(anyhow::anyhow!("SQLite has a single database per connection"))
    }

    async fn structure(&mut self) -> anyhow::Result<Vec<Node>> {
        let (_c, rows, _a) = self
            .run(
                "SELECT name, type FROM sqlite_master WHERE type IN ('table','view') \
                 AND name NOT LIKE 'sqlite_%' ORDER BY name"
                    .to_string(),
            )
            .await?;
        let children = rows
            .into_iter()
            .map(|r| {
                let name = match r.first() {
                    Some(Value::Text(s)) => s.clone(),
                    _ => String::new(),
                };
                let kind = match r.get(1) {
                    Some(Value::Text(s)) if s == "view" => "view",
                    _ => "table",
                };
                Node {
                    name,
                    kind: kind.to_string(),
                    schema: Some("main".to_string()),
                    children: Vec::new(),
                }
            })
            .collect();
        Ok(vec![Node {
            name: "main".to_string(),
            kind: "schema".to_string(),
            schema: None,
            children,
        }])
    }

    async fn columns(&mut self, obj: &ObjRef) -> anyhow::Result<Vec<TableColumn>> {
        let esc = obj.name.replace('\'', "''");
        // WHAT POINTS WHERE, first. `foreign_key_list` → (id, seq, table,
        // from, to, on_update, on_delete, match); `from` is the column here
        // and `to` the column there — and `to` is NULL when the reference is
        // written without one, which means "the other table's primary key".
        // Left as None in that case rather than filled in with a guess: the
        // key would have to be read from the other table, and a reference
        // naming the wrong column is worse than one naming none.
        let mut refs: std::collections::HashMap<String, crate::spec::Ref> = Default::default();
        if let Ok((_c, fks, _a)) = self.run(format!("PRAGMA foreign_key_list('{esc}')")).await {
            for r in fks {
                let text = |i: usize| match r.get(i) {
                    Some(Value::Text(s)) => Some(s.clone()),
                    _ => None,
                };
                if let (Some(table), Some(from), Some(to)) = (text(2), text(3), text(4)) {
                    refs.insert(from, crate::spec::Ref { table, schema: None, column: to });
                }
            }
        }
        let sql = format!("PRAGMA table_info('{esc}')");
        let (_c, rows, _a) = self.run(sql).await?;
        // table_info → (cid, name, type, notnull, dflt, pk); name=1, type=2, pk=5.
        // `pk` is the 1-based position within the primary key (0 = not in it), which is ALSO how an
        // `INTEGER PRIMARY KEY` reports — and that column has no index at all (it is the rowid alias), so
        // this PRAGMA is the only place sqlite admits to having a key.
        Ok(rows
            .into_iter()
            .map(|r| TableColumn {
                name: match r.get(1) {
                    Some(Value::Text(s)) => s.clone(),
                    _ => String::new(),
                },
                type_name: match r.get(2) {
                    Some(Value::Text(s)) => s.clone(),
                    _ => String::new(),
                },
                primary: matches!(r.get(5), Some(Value::Int(i)) if *i > 0),
                references: match r.get(1) {
                    Some(Value::Text(s)) => refs.get(s).cloned(),
                    _ => None,
                },
            })
            .collect())
    }
    async fn indexes(&mut self, obj: &ObjRef) -> anyhow::Result<Vec<Index>> {
        let esc = obj.name.replace('\'', "''");
        // index_list → (seq, name, unique, origin, partial). `origin` is 'pk' for the implicit primary-key
        // index, 'u' for a UNIQUE constraint, 'c' for a plain CREATE INDEX.
        let (_c, rows, _a) = self.run(format!("PRAGMA index_list('{esc}')")).await?;
        let mut out = Vec::new();
        for r in rows {
            let name = match r.get(1) {
                Some(Value::Text(s)) => s.clone(),
                _ => continue,
            };
            let unique = matches!(r.get(2), Some(Value::Int(1)));
            let primary = matches!(r.get(3), Some(Value::Text(s)) if s == "pk");
            // index_info → (seqno, cid, name); a name of NULL marks an expression index's computed column,
            // which has no column to name — skip it rather than showing an empty row.
            let iesc = name.replace('\'', "''");
            let (_c2, irows, _a2) = self.run(format!("PRAGMA index_info('{iesc}')")).await?;
            let columns = irows
                .into_iter()
                .filter_map(|ir| match ir.get(2) {
                    Some(Value::Text(s)) => Some(s.clone()),
                    _ => None,
                })
                .collect();
            out.push(Index {
                name,
                columns,
                unique,
                primary,
            });
        }
        Ok(out)
    }

    async fn ddl(&mut self, obj: &ObjRef) -> anyhow::Result<Option<String>> {
        // sqlite stores the ORIGINAL text of each CREATE, so this is the engine's own answer verbatim.
        // `sql` is NULL for the implicit indexes sqlite creates itself — not reachable here (we only ask for
        // tables/views), but the Text match below leaves any such row as None rather than an empty string.
        let esc = obj.name.replace('\'', "''");
        let (_c, rows, _a) = self
            .run(format!(
                "SELECT sql FROM sqlite_master WHERE name = '{esc}' AND type IN ('table','view')"
            ))
            .await?;
        Ok(rows.first().and_then(|r| match r.first() {
            Some(Value::Text(s)) => Some(s.clone()),
            _ => None,
        }))
    }

    async fn metrics(&mut self) -> anyhow::Result<Vec<crate::spec::Metric>> {
        use crate::spec::Metric;
        // SQLite's system views are PRAGMAs. Every one of these is a read.
        let mut out = Vec::new();
        let one = |rows: Vec<Vec<Value>>| -> Option<Value> { rows.into_iter().next()?.into_iter().next() };
        let num = |v: Option<Value>| -> Option<i64> {
            match v {
                Some(Value::Int(i)) => Some(i),
                Some(Value::Float(f)) => Some(f as i64),
                Some(Value::Text(s)) => s.parse().ok(),
                _ => None,
            }
        };

        let (_, r, _) = self.run("PRAGMA page_count".into()).await?;
        let pages = num(one(r));
        let (_, r, _) = self.run("PRAGMA page_size".into()).await?;
        let page_size = num(one(r));
        if let (Some(p), Some(s)) = (pages, page_size) {
            out.push(Metric { group: "storage", name: "size", value: human_bytes(p * s) });
            out.push(Metric { group: "storage", name: "pages", value: p.to_string() });
            out.push(Metric { group: "storage", name: "page size", value: human_bytes(s) });
        }
        let (_, r, _) = self.run("PRAGMA freelist_count".into()).await?;
        if let Some(f) = num(one(r)) {
            // Free pages are space the file is holding and not using — the
            // number that says whether a VACUUM would give anything back.
            out.push(Metric { group: "storage", name: "free pages", value: f.to_string() });
        }
        for (pragma, name, group) in [
            ("PRAGMA journal_mode", "journal mode", "settings"),
            ("PRAGMA synchronous", "synchronous", "settings"),
            ("PRAGMA encoding", "encoding", "settings"),
            ("PRAGMA foreign_keys", "foreign keys", "settings"),
            ("PRAGMA user_version", "user version", "settings"),
        ] {
            let (_, r, _) = self.run(pragma.into()).await?;
            if let Some(v) = one(r) {
                out.push(Metric { group, name, value: display(&v) });
            }
        }
        let (_, r, _) = self
            .run("SELECT count(*) FROM sqlite_master WHERE type='table'".into())
            .await?;
        if let Some(n) = num(one(r)) {
            out.push(Metric { group: "contents", name: "tables", value: n.to_string() });
        }
        let (_, r, _) = self
            .run("SELECT count(*) FROM sqlite_master WHERE type='index'".into())
            .await?;
        if let Some(n) = num(one(r)) {
            out.push(Metric { group: "contents", name: "indexes", value: n.to_string() });
        }
        Ok(out)
    }

    async fn plan_row(&mut self, plan: &RowPlan) -> anyhow::Result<String> {
        Ok(row_statement(plan)?.0)
    }

    async fn write_row(&mut self, plan: &RowPlan) -> anyhow::Result<RowOutcome> {
        let mode = plan.mode()?;
        let (statement, binds) = row_statement(plan)?;
        let arc = self.conn.clone();
        let sql = statement.clone();
        let affected = tokio::task::spawn_blocking(move || -> anyhow::Result<u64> {
            let mut conn = arc.lock().unwrap();
            // A TRANSACTION, not because two statements run, but because one
            // might turn out to be wrong about how many rows it hits. rusqlite
            // rolls this back on drop unless it is committed.
            let tx = conn.transaction().map_err(|e| anyhow::anyhow!("{e}"))?;
            let n = tx
                .execute(&sql, rusqlite::params_from_iter(binds.iter()))
                .map_err(|e| anyhow::anyhow!("{e}"))?;
            if n != 1 {
                // Dropping `tx` rolls it back. Say what happened and leave the
                // table as it was: a write that hit three rows is not a write
                // that succeeded with a surprising number.
                return Err(super::rowsql::wrong_count(mode, n as u64));
            }
            tx.commit().map_err(|e| anyhow::anyhow!("{e}"))?;
            Ok(n as u64)
        })
        .await??;
        Ok(RowOutcome { statement, affected })
    }

    async fn execute(&mut self, stmt: &str) -> anyhow::Result<Box<dyn ResultStream>> {
        let limit = RowBudget::new().bytes();
        let (columns, rows, affected, budget) = self.run_within(stmt.to_string(), limit).await?;
        Ok(Box::new(super::buffered::BufferedStream::new(columns, rows, affected).cut(&budget)))
    }

    async fn close(self: Box<Self>) -> anyhow::Result<()> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mem() -> SqliteConnection {
        let conn = SqliteConn::open_in_memory().unwrap();
        let interrupt = Arc::new(conn.get_interrupt_handle());
        SqliteConnection { conn: Arc::new(Mutex::new(conn)), interrupt, stopped: Arc::new(AtomicBool::new(false)) }
    }

    /// Every statement in the text runs — the second one is not dropped
    /// because the first returned rows — and the rows shown are the last
    /// query's.
    /// DDL does not reset `sqlite3_changes`, so a batch that ends in one used
    /// to count the last INSERT again.
    #[tokio::test]
    async fn ddl_adds_nothing_to_affected() {
        let c = mem();
        let (_, _, a) = c
            .run("CREATE TABLE t (n INTEGER); INSERT INTO t VALUES (1), (2), (3); CREATE INDEX i ON t (n)".into())
            .await
            .unwrap();
        assert_eq!(a, Some(3));
        let (_, _, a) = c.run("CREATE TABLE u (b); CREATE TABLE v (c)".into()).await.unwrap();
        assert_eq!(a, Some(0), "a DDL-only batch changed no rows");
    }

    /// The between-statements flag a cancel sets is for THAT call: the next
    /// one starts clean rather than failing at once.
    #[tokio::test]
    async fn a_new_call_starts_with_the_flag_clear() {
        let c = mem();
        c.stopped.store(true, Ordering::SeqCst);
        let (_, rows, _) = c.run("SELECT 1".into()).await.unwrap();
        assert_eq!(serde_json::to_value(&rows).unwrap(), serde_json::json!([[1]]));
    }

    #[tokio::test]
    async fn every_statement_in_the_text_runs() {
        let c = mem();
        c.run("CREATE TABLE t (n INTEGER); INSERT INTO t VALUES (1), (2), (3)".into()).await.unwrap();
        let (cols, rows, affected) = c.run("SELECT n FROM t; DELETE FROM t WHERE n = 1".into()).await.unwrap();
        assert_eq!(cols[0].name, "n");
        assert_eq!(rows.len(), 3);
        assert_eq!(affected, None);
        let (_, rows, _) = c.run("UPDATE t SET n = n * 10; SELECT n FROM t ORDER BY n".into()).await.unwrap();
        assert_eq!(serde_json::to_value(&rows).unwrap(), serde_json::json!([[20], [30]]));
        let (_, _, affected) = c.run("DELETE FROM t WHERE n = 20; DELETE FROM t".into()).await.unwrap();
        assert_eq!(affected, Some(2), "the counts of both statements");
    }
}
