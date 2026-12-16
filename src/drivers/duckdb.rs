// lode/drivers/duckdb: the DuckDB driver.
//
// DuckDB is DuckDB is the analytics sibling of SQLite: an embedded, synchronous
// engine, so — like sqlite.rs — every call runs on `spawn_blocking`. The
// connection is a file path (":memory:" for in-memory). DuckDB's richer type
// system is rendered text-first; the common scalar types map to typed cells and
// anything else (decimals, temporal, nested) falls back to its text form.

use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use base64::Engine as _;
use duckdb::types::{TimeUnit, Value as DuckValue};
use duckdb::Connection as DuckConn;

use crate::driver::{CancelHandle, Connection, Driver, ResultStream};
use crate::net::NetContext;
use crate::spec::{
    AuthKind, Caps, Column, ConnSpec, DriverMeta, Index, Node, ObjRef, ParamSpec, ParamType, RowOutcome, RowPlan,
    TableColumn, Value,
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
    kind: "duckdb",
    display: "DuckDB",
    default_port: None,
    params: PARAMS,
    auth: &[AuthKind::None],
    caps: Caps {
        sql: true,
        schemas: true,
        cancel: true, // the engine's interrupt handle, taken at open
        tls: false,
        tunnel: false,
        multi_db: false,
        kv: false,
        indexes: true,
        ddl: true, // duckdb_indexes() / duckdb_tables().sql
        edit: true,
        metrics: false,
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
    ddl_ops: crate::spec::SQL_DDL_OPS,
    types: crate::spec::PG_TYPES,
    inspectors: &[],
};

/// The DuckDB driver.
pub struct DuckdbDriver;

impl DuckdbDriver {
    pub fn new() -> Self {
        DuckdbDriver
    }
}

#[async_trait]
impl Driver for DuckdbDriver {
    fn meta(&self) -> &'static DriverMeta {
        &META
    }

    async fn connect(&self, spec: &ConnSpec, _net: NetContext) -> anyhow::Result<Box<dyn Connection>> {
        let file = spec.param_path("file")?;
        let conn = tokio::task::spawn_blocking(move || {
            if file.as_str() == ":memory:" {
                DuckConn::open_in_memory()
            } else {
                DuckConn::open(&file)
            }
        })
        .await?
        .map_err(|e| anyhow::anyhow!("duckdb open failed: {e}"))?;
        let interrupt = conn.interrupt_handle();
        Ok(Box::new(DuckdbConnection {
            conn: Arc::new(Mutex::new(conn)),
            interrupt,
        }))
    }
}

/// A (TimeUnit, raw count) → (whole seconds, sub-second nanos) since the unit's epoch. `div_euclid`/
/// `rem_euclid` keep it correct for negative (pre-1970) values.
fn duck_split(u: TimeUnit, v: i64) -> (i64, u32) {
    let (per_sec, nanos_per) = match u {
        TimeUnit::Second => (1i64, 1_000_000_000i64),
        TimeUnit::Millisecond => (1_000, 1_000_000),
        TimeUnit::Microsecond => (1_000_000, 1_000),
        TimeUnit::Nanosecond => (1_000_000_000, 1),
    };
    (v.div_euclid(per_sec), (v.rem_euclid(per_sec) * nanos_per) as u32)
}

/// Render one DuckDB value as CANONICAL text — the string a human reads and, for a scalar, the engine can
/// re-parse on a write-back. This replaces the old `format!("{:?}")` catch-all, which emitted Rust Debug
/// (`Decimal(...)`, `List([Int(1)])`, a struct-ish temporal) — neither the real value nor a valid literal.
/// Temporal types go through chrono (well-tested date math beats hand-rolled). Nested types recurse.
fn duck_text(v: &DuckValue) -> String {
    match v {
        DuckValue::Null => "NULL".to_string(),
        DuckValue::Boolean(b) => b.to_string(),
        DuckValue::TinyInt(i) => i.to_string(),
        DuckValue::SmallInt(i) => i.to_string(),
        DuckValue::Int(i) => i.to_string(),
        DuckValue::BigInt(i) => i.to_string(),
        DuckValue::HugeInt(i) => i.to_string(),
        DuckValue::UTinyInt(i) => i.to_string(),
        DuckValue::USmallInt(i) => i.to_string(),
        DuckValue::UInt(i) => i.to_string(),
        DuckValue::UBigInt(i) => i.to_string(),
        DuckValue::Float(f) => f.to_string(),
        DuckValue::Double(f) => f.to_string(),
        DuckValue::Decimal(d) => d.to_string(),
        DuckValue::Text(s) => s.clone(),
        DuckValue::Enum(s) => s.clone(),
        DuckValue::Timestamp(u, x) => {
            let (s, n) = duck_split(*u, *x);
            chrono::DateTime::from_timestamp(s, n)
                .map(|dt| dt.naive_utc().format("%Y-%m-%d %H:%M:%S%.f").to_string())
                .unwrap_or_else(|| x.to_string())
        }
        DuckValue::Date32(d) => chrono::NaiveDate::from_ymd_opt(1970, 1, 1)
            .and_then(|e| e.checked_add_signed(chrono::Duration::days(*d as i64)))
            .map(|dt| dt.format("%Y-%m-%d").to_string())
            .unwrap_or_else(|| d.to_string()),
        DuckValue::Time64(u, x) => {
            let (s, n) = duck_split(*u, *x);
            chrono::NaiveTime::from_num_seconds_from_midnight_opt(s.rem_euclid(86_400) as u32, n)
                .map(|t| t.format("%H:%M:%S%.f").to_string())
                .unwrap_or_else(|| x.to_string())
        }
        DuckValue::Interval { months, days, nanos } => {
            let mut parts = Vec::new();
            if *months != 0 {
                parts.push(format!("{} months", months));
            }
            if *days != 0 {
                parts.push(format!("{} days", days));
            }
            let secs = nanos / 1_000_000_000;
            let sub = (nanos % 1_000_000_000).abs();
            if *nanos != 0 || parts.is_empty() {
                let (h, m, s) = (secs / 3600, (secs % 3600) / 60, secs % 60);
                if sub != 0 {
                    parts.push(format!("{:02}:{:02}:{:02}.{:09}", h, m, s, sub));
                } else {
                    parts.push(format!("{:02}:{:02}:{:02}", h, m, s));
                }
            }
            parts.join(" ")
        }
        DuckValue::Blob(b) => format!("<{} bytes>", b.len()),
        DuckValue::List(xs) | DuckValue::Array(xs) => {
            format!("[{}]", xs.iter().map(duck_text).collect::<Vec<_>>().join(", "))
        }
        DuckValue::Struct(m) => format!(
            "{{{}}}",
            m.iter()
                .map(|(k, val)| format!("{}: {}", k, duck_text(val)))
                .collect::<Vec<_>>()
                .join(", ")
        ),
        DuckValue::Map(m) => format!(
            "{{{}}}",
            m.iter()
                .map(|(k, val)| format!("{}: {}", duck_text(k), duck_text(val)))
                .collect::<Vec<_>>()
                .join(", ")
        ),
        DuckValue::Union(b) => duck_text(b),
        // duckdb::types::Value is #[non_exhaustive]: a newer duckdb crate can add a variant this
        // match predates. Debug is not a re-parseable literal (the reason the arms above are
        // hand-written), but it is a safe, panic-free rendering for a variant that did not exist
        // when this was written — and the only place `cell`'s `ref other` catch-all can land.
        _ => format!("{:?}", v),
    }
}

/// Convert an owned DuckDB Value to our text-first cell Value. Scalars map to typed cells; everything else
/// (decimals, temporal, enum, list/struct/map/union) renders to CANONICAL text via `duck_text`.
fn cell(v: DuckValue) -> Value {
    match v {
        DuckValue::Null => Value::Null,
        DuckValue::Boolean(b) => Value::Bool(b),
        DuckValue::TinyInt(i) => Value::Int(i as i64),
        DuckValue::SmallInt(i) => Value::Int(i as i64),
        DuckValue::Int(i) => Value::Int(i as i64),
        DuckValue::BigInt(i) => Value::Int(i),
        DuckValue::UTinyInt(i) => Value::Int(i as i64),
        DuckValue::USmallInt(i) => Value::Int(i as i64),
        DuckValue::UInt(i) => Value::Int(i as i64),
        DuckValue::UBigInt(i) => {
            if i <= i64::MAX as u64 {
                Value::Int(i as i64)
            } else {
                Value::Text(i.to_string())
            }
        }
        DuckValue::Float(f) => Value::Float(f as f64),
        DuckValue::Double(f) => Value::Float(f),
        DuckValue::Text(s) => Value::Text(s),
        DuckValue::Blob(b) => Value::Bytes {
            b64: base64::engine::general_purpose::STANDARD.encode(&b),
            len: b.len(),
        },
        // Decimals, temporal types, lists, structs, enums, … → canonical text (NOT Rust Debug).
        ref other => Value::Text(duck_text(other)),
    }
}

/// A live DuckDB connection.
/// One value, bound as a parameter.
///
/// TYPED, unlike the drivers that hand their values over as text: DuckDB is
/// strictly typed and casts a parameter rather than parsing it, so a number
/// that arrived as a number goes out as one.
fn bound(v: &Value) -> DuckValue {
    match v {
        Value::Null => DuckValue::Null,
        Value::Bool(b) => DuckValue::Boolean(*b),
        Value::Int(i) => DuckValue::BigInt(*i),
        Value::Float(f) => DuckValue::Double(*f),
        Value::Text(s) | Value::Timestamp(s) | Value::Oid(s) => DuckValue::Text(s.clone()),
        Value::Ext { text, .. } => DuckValue::Text(text.clone()),
        Value::Json(j) => DuckValue::Text(j.to_string()),
        Value::Bytes { b64, .. } => match base64::engine::general_purpose::STANDARD.decode(b64) {
            Ok(raw) => DuckValue::Blob(raw),
            Err(_) => DuckValue::Text(b64.clone()),
        },
    }
}

struct DuckdbConnection {
    conn: Arc<Mutex<DuckConn>>,
    /// DuckDB's interrupt for this connection, taken at open: the blocking
    /// thread running a statement holds the mutex, and this reaches past it.
    interrupt: Arc<duckdb::InterruptHandle>,
}

/// Stops the statement running on one DuckDB connection — an analytical
/// engine is exactly where a query runs for minutes.
struct DuckCancel(Arc<duckdb::InterruptHandle>);

#[async_trait]
impl CancelHandle for DuckCancel {
    async fn cancel(&self) -> anyhow::Result<()> {
        self.0.interrupt();
        Ok(())
    }
}

impl DuckdbConnection {
    async fn run(&self, sql: String) -> anyhow::Result<(Vec<Column>, Vec<Vec<Value>>, Option<u64>)> {
        let (columns, rows, affected, _) = self.run_within(sql, super::buffered::RowBudget::of_bytes(None)).await?;
        Ok((columns, rows, affected))
    }

    /// `run`, reading no more of the result than `budget` allows: DuckDB
    /// streams its rows, so a result past the budget stops being READ, not
    /// merely kept. Hands the budget back so the caller can say it was cut.
    async fn run_within(
        &self,
        sql: String,
        mut budget: super::buffered::RowBudget,
    ) -> anyhow::Result<(Vec<Column>, Vec<Vec<Value>>, Option<u64>, super::buffered::RowBudget)> {
        let arc = self.conn.clone();
        tokio::task::spawn_blocking(move || -> anyhow::Result<_> {
            let conn = arc.lock().unwrap();
            let mut stmt = conn.prepare(&sql).map_err(|e| anyhow::anyhow!("{e}"))?;
            let mut rows = stmt.query([]).map_err(|e| anyhow::anyhow!("{e}"))?;

            // Column names are known after the statement is stepped once; pull the
            // first row, derive columns from it, then continue.
            let mut out: Vec<Vec<Value>> = Vec::new();
            let mut columns: Vec<Column> = Vec::new();
            let mut ncol = 0usize;
            let mut first = true;
            while let Some(r) = rows.next().map_err(|e| anyhow::anyhow!("{e}"))? {
                if first {
                    let stmt_ref = r.as_ref();
                    ncol = stmt_ref.column_count();
                    columns = (0..ncol)
                        .map(|i| Column {
                            name: stmt_ref.column_name(i).map(|s| s.to_string()).unwrap_or_default(),
                            type_name: String::new(),
                        })
                        .collect();
                    first = false;
                }
                let mut row = Vec::with_capacity(ncol);
                for i in 0..ncol {
                    let v: DuckValue = r.get(i).map_err(|e| anyhow::anyhow!("{e}"))?;
                    row.push(cell(v));
                }
                if !budget.take(&row) {
                    break;
                }
                out.push(row);
            }
            // No rows: derive columns from the prepared statement itself (a DDL/DML
            // statement has none — report it as an affected op instead).
            if columns.is_empty() {
                let cc = stmt.column_count();
                if cc == 0 {
                    return Ok((Vec::new(), Vec::new(), Some(0), budget));
                }
                columns = (0..cc)
                    .map(|i| Column {
                        name: stmt.column_name(i).map(|s| s.to_string()).unwrap_or_default(),
                        type_name: String::new(),
                    })
                    .collect();
            }
            // DuckDB returns a DML's affected count as a single-row `Count` RESULT (not an affected field), so
            // an UPDATE/DELETE/INSERT shows a `Count` grid instead of "N row(s) affected". Map that shape back
            // to `affected` for the mutation keywords only — a RETURNING clause yields real columns (unmatched),
            // and a plain SELECT is not a mutation, so a user's `SELECT … AS Count` is never misread.
            let is_mutation = {
                let up: String = sql.trim_start().chars().take(6).collect::<String>().to_ascii_uppercase();
                matches!(up.as_str(), "INSERT" | "UPDATE" | "DELETE" | "MERGE")
            };
            if is_mutation && columns.len() == 1 && columns[0].name == "Count" && out.len() == 1 {
                if let Value::Int(n) = &out[0][0] {
                    return Ok((Vec::new(), Vec::new(), Some((*n).max(0) as u64), budget));
                }
            }
            Ok((columns, out, None, budget))
        })
        .await?
    }
}

#[async_trait]
impl Connection for DuckdbConnection {
    fn cancel_token(&self) -> Option<Box<dyn CancelHandle>> {
        Some(Box::new(DuckCancel(self.interrupt.clone())))
    }

    async fn databases(&mut self) -> anyhow::Result<Vec<String>> {
        Ok(vec!["main".to_string()])
    }

    async fn switch_database(&mut self, _db: &str) -> anyhow::Result<()> {
        Err(anyhow::anyhow!("DuckDB has a single database per connection"))
    }

    async fn structure(&mut self) -> anyhow::Result<Vec<Node>> {
        let (_c, rows, _a) = self
            .run(
                "SELECT table_schema, table_name, table_type FROM information_schema.tables \
                 ORDER BY table_schema, table_name"
                    .to_string(),
            )
            .await?;
        let mut schemas: Vec<Node> = Vec::new();
        for r in rows {
            let get = |i: usize| match r.get(i) {
                Some(Value::Text(s)) => s.clone(),
                _ => String::new(),
            };
            let schema = get(0);
            let name = get(1);
            let ttype = get(2);
            let kind = if ttype.to_uppercase().contains("VIEW") {
                "view"
            } else {
                "table"
            };
            let node = Node {
                name,
                kind: kind.to_string(),
                schema: Some(schema.clone()),
                children: Vec::new(),
            };
            match schemas.iter_mut().find(|s| s.name == schema) {
                Some(s) => s.children.push(node),
                None => schemas.push(Node {
                    name: schema.clone(),
                    kind: "schema".to_string(),
                    schema: None,
                    children: vec![node],
                }),
            }
        }
        Ok(schemas)
    }

    async fn columns(&mut self, obj: &ObjRef) -> anyhow::Result<Vec<TableColumn>> {
        // DuckDB implements sqlite's PRAGMA table_info, which is the only one of its catalogs that reports
        // the primary key per column (duckdb_columns() does not).
        let qname = match &obj.schema {
            Some(s) => format!("\"{}\".\"{}\"", s.replace('"', "\"\""), obj.name.replace('"', "\"\"")),
            None => format!("\"{}\"", obj.name.replace('"', "\"\"")),
        };
        let (_c, rows, _a) = self.run(format!("PRAGMA table_info({qname})")).await?;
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
                primary: match r.get(5) {
                    Some(Value::Bool(b)) => *b,
                    Some(Value::Int(i)) => *i > 0,
                    _ => false,
                },
                references: None,
            })
            .collect())
    }
    async fn indexes(&mut self, obj: &ObjRef) -> anyhow::Result<Vec<Index>> {
        // duckdb_indexes() is the catalog view; it exposes the index's SQL rather than a column vector, so
        // the column list is not reconstructed here — `expressions` is a duckdb-internal rendering, and
        // guessing columns out of it would be parsing, not reading. Name + unique/primary are exact.
        let schema_pred = match &obj.schema {
            Some(sc) => format!("AND schema_name = '{}'", sc.replace('\'', "''")),
            None => String::new(),
        };
        let sql = format!(
            "SELECT index_name, is_unique, is_primary, NULL FROM duckdb_indexes() \
             WHERE table_name = '{}' {} ORDER BY index_name",
            obj.name.replace('\'', "''"),
            schema_pred
        );
        let (_c, rows, _a) = self.run(sql).await?;
        Ok(super::group_indexes(rows))
    }

    async fn ddl(&mut self, obj: &ObjRef) -> anyhow::Result<Option<String>> {
        // duckdb_tables()/duckdb_views() carry the engine's own CREATE text in `sql`.
        let esc = obj.name.replace('\'', "''");
        let sql = format!(
            "SELECT sql FROM duckdb_tables() WHERE table_name = '{esc}' \
             UNION ALL SELECT sql FROM duckdb_views() WHERE view_name = '{esc}'"
        );
        let (_c, rows, _a) = self.run(sql).await?;
        Ok(rows.first().and_then(|r| match r.first() {
            Some(Value::Text(s)) => Some(s.clone()),
            _ => None,
        }))
    }

    async fn plan_row(&mut self, plan: &RowPlan) -> anyhow::Result<String> {
        Ok(super::rowsql::row_statement(plan, super::rowsql::ANSI)?.0)
    }

    async fn write_row(&mut self, plan: &RowPlan) -> anyhow::Result<RowOutcome> {
        let mode = plan.mode()?;
        let (statement, binds) = super::rowsql::row_statement(plan, super::rowsql::ANSI)?;
        let params: Vec<DuckValue> = binds.iter().map(bound).collect();
        let arc = self.conn.clone();
        let sql = statement.clone();
        let affected = tokio::task::spawn_blocking(move || -> anyhow::Result<u64> {
            let mut conn = arc.lock().unwrap();
            // A TRANSACTION, not because two statements run, but because one
            // can still turn out to be wrong about how many rows it hits.
            // Dropped without a commit, it is rolled back.
            let tx = conn.transaction().map_err(|e| anyhow::anyhow!("{e}"))?;
            let n = tx
                .execute(&sql, duckdb::params_from_iter(params.iter()))
                .map_err(|e| anyhow::anyhow!("{e}"))?;
            if n != 1 {
                return Err(super::rowsql::wrong_count(mode, n as u64));
            }
            tx.commit().map_err(|e| anyhow::anyhow!("{e}"))?;
            Ok(n as u64)
        })
        .await??;
        Ok(RowOutcome { statement, affected })
    }

    async fn execute(&mut self, stmt: &str) -> anyhow::Result<Box<dyn ResultStream>> {
        let (columns, rows, affected, budget) =
            self.run_within(stmt.to_string(), super::buffered::RowBudget::new()).await?;
        Ok(Box::new(super::buffered::BufferedStream::new(columns, rows, affected).cut(&budget)))
    }

    async fn close(self: Box<Self>) -> anyhow::Result<()> {
        Ok(())
    }
}
