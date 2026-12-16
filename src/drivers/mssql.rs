// lode/drivers/mssql: the Microsoft SQL Server driver (TDS, tiberius).
//
// tiberius is runtime-agnostic; a tokio TcpStream is adapted to its futures-io
// with tokio-util's compat shim. Cells are rendered text-first by trying the
// common FromSql conversions in order (the generic, always-available `try_get`
// API), so any column shows without a per-type match on tiberius's internal
// ColumnData. NOTE: implemented and compile-checked, but NOT runtime-verified in
// this build environment (no SQL Server instance was available).

use async_trait::async_trait;
use base64::Engine as _;
use futures_util::TryStreamExt as _;
use tiberius::{AuthMethod, Client, Config, QueryItem};
use tokio::net::TcpStream;
use tokio_util::compat::{Compat, TokioAsyncWriteCompatExt};

use crate::driver::{Connection, Driver, ResultStream};
use crate::net::NetContext;
use crate::spec::{
    AuthKind, AuthSpec, Caps, Column, ConnSpec, DriverMeta, Index, Node, ObjRef, ParamSpec, ParamType, RowOutcome,
    RowPlan, TableColumn, Value,
};

const PARAMS: &[ParamSpec] = &[
    ParamSpec {
        key: "host",
        label: "Host",
        kind: ParamType::String,
        required: true,
        secret: false,
        default: Some("127.0.0.1"),
    },
    ParamSpec {
        key: "port",
        label: "Port",
        kind: ParamType::Int,
        required: false,
        secret: false,
        default: Some("1433"),
    },
    ParamSpec {
        key: "database",
        label: "Database",
        kind: ParamType::String,
        required: false,
        secret: false,
        default: Some("master"),
    },
];

const META: DriverMeta = DriverMeta {
    kind: "sqlserver",
    display: "SQL Server",
    default_port: Some(1433),
    params: PARAMS,
    auth: &[AuthKind::Password],
    caps: Caps {
        sql: true,
        schemas: true,
        cancel: false,
        tls: true,
        tunnel: true,
        multi_db: true,
        kv: false,
        indexes: true,
        ddl: false, // sys.indexes; SQL Server scripts CREATE client-side (SSMS), no server command
        edit: true,
        metrics: false,
    },
    hint: "SELECT TOP 100 * FROM table",
    browse: "SELECT TOP {limit} {columns} FROM {qualified} {clauses};",
    browse_by_kind: &[],
    count: "SELECT COUNT(*) AS n FROM {qualified};",
    query_form: &[],
    query_template: "",
    browse_form: crate::spec::SQL_BROWSE_FORM,
    time_filter: crate::spec::SQL_TIME_FILTER,
    builder_ops: crate::spec::SQL_BUILDER_OPS,
    ddl_ops: MSSQL_DDL_OPS,
    types: crate::spec::MSSQL_TYPES,
    inspectors: &[],
};

/// SQL Server's own spellings, which differ in three of the five.
///
/// There is no `ADD COLUMN` — the keyword is just `ADD`. There is no
/// `RENAME COLUMN` at all: renaming goes through `sp_rename` with a quoted
/// `table.column` triple and the word `'COLUMN'`, which is the kind of thing a
/// client must not invent. And `DROP INDEX` wants the table, because an index
/// name is only unique within one.
const MSSQL_DDL_OPS: &[crate::spec::DdlOp] = &[
    crate::spec::DdlOp {
        op: "add_column",
        label: "Add a column\u{2026}",
        template: "ALTER TABLE {qualified} ADD {column} {type};",
        asks: crate::spec::ASK_NEW_COLUMN,
        scope: crate::spec::DdlScope::Column,
    },
    crate::spec::DdlOp {
        op: "rename_column",
        label: "Rename this column\u{2026}",
        template: "EXEC sp_rename '{table}.{column}', '{to}', 'COLUMN';",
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
    // SQL Server's own spelling: no `TYPE` word, and the type goes where the
    // whole definition would.
    crate::spec::DdlOp {
        op: "alter_type",
        label: "Change this column\u{2019}s type\u{2026}",
        template: "ALTER TABLE {qualified} ALTER COLUMN {column} {type};",
        asks: crate::spec::ASK_RETYPE,
        scope: crate::spec::DdlScope::Column,
    },
    crate::spec::DdlOp {
        op: "create_index",
        label: "Index these columns\u{2026}",
        template: "CREATE {unique} INDEX {index} ON {qualified} ({columns});",
        asks: crate::spec::ASK_UNIQUE_INDEX,
        scope: crate::spec::DdlScope::Column,
    },
    crate::spec::DdlOp {
        op: "drop_index",
        // SQL Server wants the table: an index name alone is ambiguous,
        // because two tables may each have one of that name.
        label: "Drop this index",
        template: "DROP INDEX {index} ON {qualified};",
        asks: crate::spec::ASK_DROP_INDEX,
        scope: crate::spec::DdlScope::Index,
    },
    // The one opened on a SCHEMA rather than on a table that exists.
    crate::spec::SQL_DDL_COMMON[5],
    crate::spec::SQL_DDL_COMMON[6],
];

/// The SQL Server driver.
pub struct MssqlDriver;

impl MssqlDriver {
    pub fn new() -> Self {
        MssqlDriver
    }
}

#[async_trait]
impl Driver for MssqlDriver {
    fn meta(&self) -> &'static DriverMeta {
        &META
    }

    async fn connect(&self, spec: &ConnSpec, net: NetContext) -> anyhow::Result<Box<dyn Connection>> {
        // The name on the certificate cannot be checked against a local port
        // (see NetContext::refuse_unverifiable_name).
        net.refuse_unverifiable_name(&spec.tls)?;
        let host = spec.param("host")?;
        let port = spec.port(1433);
        let addr = net.resolve(host, port).await?;
        let (rhost, rport) = addr
            .rsplit_once(':')
            .ok_or_else(|| anyhow::anyhow!("net resolved a malformed address"))?;

        let (user, password) = match &spec.auth {
            AuthSpec::Password { user, password } => (user.clone(), password.resolve().await?),
            _ => return Err(anyhow::anyhow!("SQL Server requires password authentication")),
        };

        let mut config = Config::new();
        config.host(rhost);
        config.port(rport.parse().unwrap_or(port));
        config.authentication(AuthMethod::sql_server(&user, &password));
        if let Some(db) = spec.param_opt("database") {
            config.database(db);
        }
        // Encryption posture (tiberius/rustls). Required modes mandate it;
        // Disable turns it off; the verify modes pin a CA (else trust-any).
        let tls = &spec.tls;
        config.encryption(match tls.mode {
            crate::spec::TlsMode::Disable => tiberius::EncryptionLevel::Off,
            crate::spec::TlsMode::Prefer => tiberius::EncryptionLevel::On,
            _ => tiberius::EncryptionLevel::Required,
        });
        if tls.verifies_cert() {
            if let Some(ca) = &tls.ca {
                config.trust_cert_ca(ca);
            }
        } else {
            config.trust_cert();
        }
        // Report the padlock HONESTLY: only a Required-family mode guarantees the link is encrypted (connect
        // fails otherwise). Prefer/On may come up unencrypted while still succeeding — tiberius exposes no
        // negotiated-state getter, so we must not claim a lock we can't verify.
        let encrypted = !matches!(tls.mode, crate::spec::TlsMode::Disable | crate::spec::TlsMode::Prefer);

        let tcp = TcpStream::connect(config.get_addr())
            .await
            .map_err(|e| anyhow::anyhow!("sqlserver tcp connect failed: {e}"))?;
        tcp.set_nodelay(true).ok();
        let client = Client::connect(config, tcp.compat_write())
            .await
            .map_err(|e| anyhow::anyhow!("sqlserver connect failed: {e}"))?;
        Ok(Box::new(MssqlConnection { client, encrypted }))
    }
}

/// One value, bound as a parameter.
///
/// Text and NULL, not a Rust type: SQL Server converts a string to the
/// column's own type on assignment, and this driver does not know what that
/// type is. tiberius has no `ToSql` for `Option`, so NULL is spelled out here
/// as an absent string — the one thing that cannot be left to a `None` of
/// something else.
struct MsParam(super::rowsql::Bind);

impl tiberius::ToSql for MsParam {
    fn to_sql(&self) -> tiberius::ColumnData<'_> {
        use std::borrow::Cow;
        match &self.0 {
            super::rowsql::Bind::Null => tiberius::ColumnData::String(None),
            super::rowsql::Bind::Text(s) => tiberius::ColumnData::String(Some(Cow::Borrowed(s.as_str()))),
            super::rowsql::Bind::Bytes(raw) => tiberius::ColumnData::Binary(Some(Cow::Borrowed(raw.as_slice()))),
        }
    }
}

/// A live SQL Server connection.
struct MssqlConnection {
    client: Client<Compat<TcpStream>>,
    encrypted: bool,
}

/// Render one cell by trying the common FromSql conversions in order.
/// A SQL Server DECIMAL/NUMERIC/MONEY as its EXACT decimal string. tiberius `Numeric` is i128-backed (≤38
/// digits), but its own `Display` delegates to `Debug` (numeric.rs:197 `write!("{:?}")`) — so it prints the
/// struct, not the number. Reconstruct from int/dec/scale (all exact in i128).
fn numeric_text(n: tiberius::numeric::Numeric) -> String {
    let scale = n.scale() as usize;
    if scale == 0 {
        return n.int_part().to_string();
    }
    let ip = n.int_part();
    let frac = n.dec_part().unsigned_abs();
    let neg = ip < 0 || (ip == 0 && n.dec_part() < 0);
    format!(
        "{}{}.{:0>width$}",
        if neg { "-" } else { "" },
        ip.abs(),
        frac,
        width = scale
    )
}

/// Render one SQL Server cell. A TRY-LADDER (tiberius decodes by asking for a concrete Rust type): the FIRST
/// type that matches wins. The ladder must cover every common column type — anything it misses falls through
/// to the final `Value::Null`, which is INDISTINGUISHABLE from a real NULL: the grid would then show a real
/// DECIMAL/UUID/DATE value as an empty NULL cell (and an edit would write NULL over it). So the ladder
/// includes the narrow ints, real(f32), Numeric (decimal/numeric/money), uniqueidentifier, and the date/time
/// families — each rendered to canonical text — not just i32/i64/f64/bool/str/datetime/bytes.
fn render_cell(row: &tiberius::Row, i: usize) -> Value {
    // integers: SQL Server int/bigint AND tinyint(u8)/smallint(i16), which do NOT decode as i32/i64
    if let Ok(Some(v)) = row.try_get::<i32, _>(i) {
        return Value::Int(v as i64);
    }
    if let Ok(Some(v)) = row.try_get::<i64, _>(i) {
        return Value::Int(v);
    }
    if let Ok(Some(v)) = row.try_get::<u8, _>(i) {
        return Value::Int(v as i64);
    }
    if let Ok(Some(v)) = row.try_get::<i16, _>(i) {
        return Value::Int(v as i64);
    }
    // floats: float(f64) and real(f32)
    if let Ok(Some(v)) = row.try_get::<f64, _>(i) {
        return Value::Float(v);
    }
    if let Ok(Some(v)) = row.try_get::<f32, _>(i) {
        return Value::Float(v as f64);
    }
    if let Ok(Some(v)) = row.try_get::<bool, _>(i) {
        return Value::Bool(v);
    }
    // decimal / numeric / money → exact decimal text (see numeric_text)
    if let Ok(Some(v)) = row.try_get::<tiberius::numeric::Numeric, _>(i) {
        return Value::Text(numeric_text(v));
    }
    // uniqueidentifier
    if let Ok(Some(v)) = row.try_get::<tiberius::Uuid, _>(i) {
        return Value::Text(v.to_string());
    }
    if let Ok(Some(v)) = row.try_get::<&str, _>(i) {
        return Value::Text(v.to_string());
    }
    // date/time families: DATETIME/DATETIME2 (NaiveDateTime), DATE (NaiveDate), TIME (NaiveTime),
    // DATETIMEOFFSET (DateTime<Utc>)
    if let Ok(Some(v)) = row.try_get::<chrono::NaiveDateTime, _>(i) {
        return Value::Timestamp(v.to_string());
    }
    if let Ok(Some(v)) = row.try_get::<chrono::NaiveDate, _>(i) {
        return Value::Text(v.to_string());
    }
    if let Ok(Some(v)) = row.try_get::<chrono::NaiveTime, _>(i) {
        return Value::Text(v.to_string());
    }
    if let Ok(Some(v)) = row.try_get::<chrono::DateTime<chrono::Utc>, _>(i) {
        return Value::Timestamp(v.to_string());
    }
    if let Ok(Some(v)) = row.try_get::<&[u8], _>(i) {
        return Value::Bytes {
            b64: base64::engine::general_purpose::STANDARD.encode(v),
            len: v.len(),
        };
    }
    Value::Null
}

impl MssqlConnection {
    /// Undo the transaction a row write opened. Nothing is reported from
    /// here: the caller is already returning the reason the write did not
    /// happen, and a rollback that itself failed would bury it.
    async fn rollback(&mut self) {
        if let Ok(stream) = self.client.simple_query("ROLLBACK").await {
            let _ = stream.into_results().await;
        }
    }

    async fn run(&mut self, sql: &str) -> anyhow::Result<(Vec<Column>, Vec<Vec<Value>>)> {
        let (columns, rows, _) = self.run_within(sql, super::buffered::RowBudget::of_bytes(None)).await?;
        Ok((columns, rows))
    }

    /// `run`, keeping no more of a result set than `budget` allows.
    ///
    /// Rows are converted as they ARRIVE: `into_results` held every result set
    /// in full before a single cell was rendered, with no limit. The stream is
    /// still read to its end — TDS needs it consumed before the connection can
    /// be used again — but rows past the budget are not kept.
    ///
    /// A multi-statement buffer produces several result sets (all statements
    /// DO run); the LAST non-empty one is what is shown, so a trailing SELECT
    /// after some DML is what the grid displays. Each set gets its own budget,
    /// and the one shown carries its own.
    async fn run_within(
        &mut self,
        sql: &str,
        budget: super::buffered::RowBudget,
    ) -> anyhow::Result<(Vec<Column>, Vec<Vec<Value>>, super::buffered::RowBudget)> {
        let limit = budget.bytes();
        let mut stream = self.client.query(sql, &[]).await.map_err(|e| anyhow::anyhow!("{e}"))?;
        let mut shown: (Vec<Column>, Vec<Vec<Value>>, super::buffered::RowBudget) = (Vec::new(), Vec::new(), budget);
        let mut cols: Vec<Column> = Vec::new();
        let mut rows: Vec<Vec<Value>> = Vec::new();
        let mut cur = super::buffered::RowBudget::of_bytes(limit);
        while let Some(item) = stream.try_next().await.map_err(|e| anyhow::anyhow!("{e}"))? {
            match item {
                QueryItem::Metadata(meta) => {
                    if !rows.is_empty() {
                        shown = (std::mem::take(&mut cols), std::mem::take(&mut rows), cur);
                    }
                    cur = super::buffered::RowBudget::of_bytes(limit);
                    cols = meta
                        .columns()
                        .iter()
                        .map(|c| Column {
                            name: c.name().to_string(),
                            type_name: format!("{:?}", c.column_type()),
                        })
                        .collect();
                }
                QueryItem::Row(r) => {
                    if cur.is_cut() {
                        continue;
                    }
                    let row: Vec<Value> = (0..cols.len()).map(|i| render_cell(&r, i)).collect();
                    if cur.take(&row) {
                        rows.push(row);
                    }
                }
            }
        }
        if !rows.is_empty() {
            shown = (cols, rows, cur);
        }
        Ok(shown)
    }
}

#[async_trait]
impl Connection for MssqlConnection {
    async fn databases(&mut self) -> anyhow::Result<Vec<String>> {
        let (_c, rows) = self.run("SELECT name FROM sys.databases ORDER BY name").await?;
        Ok(rows
            .into_iter()
            .filter_map(|r| match r.into_iter().next() {
                Some(Value::Text(s)) => Some(s),
                _ => None,
            })
            .collect())
    }

    async fn switch_database(&mut self, db: &str) -> anyhow::Result<()> {
        self.client
            .execute(format!("USE [{}]", db.replace(']', "]]")), &[])
            .await
            .map(|_| ())
            .map_err(|e| anyhow::anyhow!("{e}"))
    }

    async fn structure(&mut self) -> anyhow::Result<Vec<Node>> {
        let (_c, rows) = self
            .run(
                "SELECT TABLE_SCHEMA, TABLE_NAME, TABLE_TYPE FROM INFORMATION_SCHEMA.TABLES \
                 ORDER BY TABLE_SCHEMA, TABLE_NAME",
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
        // The primary flag comes from sys.indexes/index_columns: INFORMATION_SCHEMA.COLUMNS has no key info.
        let schema_pred = match &obj.schema {
            Some(s) => format!("AND s.name = '{}'", s.replace('\'', "''")),
            None => String::new(),
        };
        let sql = format!(
            "SELECT c.name, TYPE_NAME(c.user_type_id), \
                    CASE WHEN pk.column_id IS NULL THEN 0 ELSE 1 END \
             FROM sys.columns c \
             JOIN sys.tables t ON t.object_id = c.object_id \
             JOIN sys.schemas s ON s.schema_id = t.schema_id \
             LEFT JOIN ( \
               SELECT ic.object_id, ic.column_id FROM sys.index_columns ic \
               JOIN sys.indexes i ON i.object_id = ic.object_id AND i.index_id = ic.index_id \
               WHERE i.is_primary_key = 1 \
             ) pk ON pk.object_id = c.object_id AND pk.column_id = c.column_id \
             WHERE t.name = '{}' {} ORDER BY c.column_id",
            obj.name.replace('\'', "''"),
            schema_pred
        );
        let (_c, rows) = self.run(&sql).await?;
        // WHAT POINTS WHERE. `sys.foreign_key_columns` carries the two object
        // ids and the two column ids, so both ends need a join back to
        // `sys.columns` — SQL Server keeps names in one place and references
        // in another.
        let fk_sql = format!(
            "SELECT pc.name AS col, rs.name AS fschema, rt.name AS ftable, rc.name AS fcol \
             FROM sys.foreign_key_columns k \
             JOIN sys.tables t ON t.object_id = k.parent_object_id \
             JOIN sys.schemas s ON s.schema_id = t.schema_id \
             JOIN sys.columns pc ON pc.object_id = k.parent_object_id \
               AND pc.column_id = k.parent_column_id \
             JOIN sys.tables rt ON rt.object_id = k.referenced_object_id \
             JOIN sys.schemas rs ON rs.schema_id = rt.schema_id \
             JOIN sys.columns rc ON rc.object_id = k.referenced_object_id \
               AND rc.column_id = k.referenced_column_id \
             WHERE t.name = '{}' {}",
            obj.name.replace('\'', "''"),
            schema_pred
        );
        let mut refs: std::collections::HashMap<String, crate::spec::Ref> = Default::default();
        // A failure here is not a failure of the column list.
        if let Ok((_c, fks)) = self.run(&fk_sql).await {
            for r in fks {
                let text = |i: usize| match r.get(i) {
                    Some(Value::Text(s)) => Some(s.clone()),
                    _ => None,
                };
                if let (Some(col), Some(table), Some(fcol)) = (text(0), text(2), text(3)) {
                    refs.insert(
                        col,
                        crate::spec::Ref {
                            schema: text(1).filter(|f| Some(f.as_str()) != obj.schema.as_deref()),
                            table,
                            column: fcol,
                        },
                    );
                }
            }
        }
        Ok(rows
            .into_iter()
            .map(|r| TableColumn {
                name: match r.first() {
                    Some(Value::Text(s)) => s.clone(),
                    _ => String::new(),
                },
                type_name: match r.get(1) {
                    Some(Value::Text(s)) => s.clone(),
                    _ => String::new(),
                },
                primary: matches!(r.get(2), Some(Value::Int(i)) if *i != 0),
                references: match r.first() {
                    Some(Value::Text(s)) => refs.get(s).cloned(),
                    _ => None,
                },
            })
            .collect())
    }
    async fn indexes(&mut self, obj: &ObjRef) -> anyhow::Result<Vec<Index>> {
        // sys.index_columns is the per-column table, ordered by key_ordinal — the fold shape. A heap has an
        // unnamed index_id 0 row, which is not an index and is excluded.
        let schema_pred = match &obj.schema {
            Some(sc) => format!("AND s.name = '{}'", sc.replace('\'', "''")),
            None => String::new(),
        };
        let sql = format!(
            "SELECT i.name, CAST(i.is_unique AS INT), CAST(i.is_primary_key AS INT), c.name \
             FROM sys.indexes i \
             JOIN sys.tables t ON t.object_id = i.object_id \
             JOIN sys.schemas s ON s.schema_id = t.schema_id \
             LEFT JOIN sys.index_columns ic ON ic.object_id = i.object_id AND ic.index_id = i.index_id \
             LEFT JOIN sys.columns c ON c.object_id = i.object_id AND c.column_id = ic.column_id \
             WHERE t.name = '{}' {} AND i.name IS NOT NULL \
             ORDER BY i.name, ic.key_ordinal",
            obj.name.replace('\'', "''"),
            schema_pred
        );
        let (_c, rows) = self.run(&sql).await?;
        Ok(super::group_indexes(rows))
    }

    async fn plan_row(&mut self, plan: &RowPlan) -> anyhow::Result<String> {
        Ok(super::rowsql::row_statement(plan, super::rowsql::MSSQL)?.0)
    }

    async fn write_row(&mut self, plan: &RowPlan) -> anyhow::Result<RowOutcome> {
        let mode = plan.mode()?;
        let (statement, binds) = super::rowsql::row_statement(plan, super::rowsql::MSSQL)?;
        let owned: Vec<MsParam> = binds.iter().map(|v| MsParam(super::rowsql::bind_of(v))).collect();
        let params: Vec<&dyn tiberius::ToSql> = owned.iter().map(|p| p as &dyn tiberius::ToSql).collect();
        // A TRANSACTION, not because two statements run, but because one can
        // still turn out to be wrong about how many rows it hits. tiberius has
        // no transaction object, so these are the server's own words — and the
        // rollback is explicit for the same reason.
        self.client
            .simple_query("BEGIN TRANSACTION")
            .await
            .map_err(|e| anyhow::anyhow!("cannot begin: {e}"))?
            .into_results()
            .await
            .map_err(|e| anyhow::anyhow!("cannot begin: {e}"))?;
        let done = self.client.execute(statement.as_str(), &params).await;
        let affected = match done {
            Ok(r) => r.rows_affected().iter().sum::<u64>(),
            Err(e) => {
                self.rollback().await;
                return Err(anyhow::anyhow!("{e}"));
            }
        };
        if affected != 1 {
            self.rollback().await;
            return Err(super::rowsql::wrong_count(mode, affected));
        }
        self.client
            .simple_query("COMMIT")
            .await
            .map_err(|e| anyhow::anyhow!("cannot commit: {e}"))?
            .into_results()
            .await
            .map_err(|e| anyhow::anyhow!("cannot commit: {e}"))?;
        Ok(RowOutcome { statement, affected })
    }

    async fn execute(&mut self, stmt: &str) -> anyhow::Result<Box<dyn ResultStream>> {
        let (columns, rows, budget) = self.run_within(stmt, super::buffered::RowBudget::new()).await?;
        Ok(Box::new(super::buffered::BufferedStream::new(columns, rows, None).cut(&budget)))
    }

    fn encrypted(&self) -> bool {
        self.encrypted
    }

    async fn close(self: Box<Self>) -> anyhow::Result<()> {
        Ok(())
    }
}
