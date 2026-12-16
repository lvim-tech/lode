// lode/drivers/clickhouse: the ClickHouse driver (HTTP interface).
//
// ClickHouse's native transport is columnar/typed; a database CLIENT needs
// DYNAMIC result columns for arbitrary SQL, which the HTTP interface gives
// directly: POST the statement with `default_format=JSONCompact` and parse the
// `{ meta:[{name,type}], data:[[…]] }` response. That is the root-cause-correct
// seam for this use (not the typed `clickhouse` crate, which is built around
// compile-time row structs). TLS (https) and the SSH tunnel apply to the HTTP
// endpoint like any other; wired in the remote/auth phase.

use async_trait::async_trait;
use serde::Deserialize;

use crate::driver::{Connection, Driver, ResultStream};
use crate::net::NetContext;
use crate::spec::{
    AuthKind, AuthSpec, Caps, Column, ConnSpec, DriverMeta, Index, Node, ObjRef, ParamSpec, ParamType, TableColumn,
    Value,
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
        label: "HTTP port",
        kind: ParamType::Int,
        required: false,
        secret: false,
        default: Some("8123"),
    },
    ParamSpec {
        key: "database",
        label: "Database",
        kind: ParamType::String,
        required: false,
        secret: false,
        default: Some("default"),
    },
];

/// ClickHouse's index is a DATA-SKIPPING index, and it is added and dropped
/// with `ALTER TABLE` rather than with `CREATE INDEX`.
///
/// The generic SQL spelling would have been accepted here and then failed at
/// the server, which is the thing the whole `ddl_ops` arrangement exists to
/// prevent: what a dialect is offered is what that dialect can do.
const CLICKHOUSE_DDL_OPS: &[crate::spec::DdlOp] = &[
    crate::spec::SQL_DDL_MODIFY[0],
    crate::spec::SQL_DDL_MODIFY[1],
    crate::spec::SQL_DDL_MODIFY[2],
    crate::spec::SQL_DDL_MODIFY[3],
    crate::spec::DdlOp {
        op: "create_index",
        label: "Index these columns\u{2026}",
        template: "ALTER TABLE {qualified} ADD INDEX {index} ({columns}) TYPE minmax GRANULARITY 1;",
        asks: crate::spec::ASK_INDEX,
        scope: crate::spec::DdlScope::Column,
    },
    crate::spec::DdlOp {
        op: "drop_index",
        label: "Drop this index",
        template: "ALTER TABLE {qualified} DROP INDEX {index};",
        asks: crate::spec::ASK_DROP_INDEX,
        scope: crate::spec::DdlScope::Index,
    },
    // ClickHouse's own: a table has an ENGINE, and MergeTree has to be told
    // what to order by. `tuple()` is how the documentation says "nothing".
    crate::spec::DdlOp {
        op: "create_table",
        label: "New table\u{2026}",
        template: "CREATE TABLE {qualified} ({columns}) ENGINE = MergeTree() ORDER BY {order};",
        asks: crate::spec::ASK_NEW_CLICKHOUSE_TABLE,
        scope: crate::spec::DdlScope::New,
    },
    crate::spec::SQL_DDL_COMMON[6],
];

const META: DriverMeta = DriverMeta {
    kind: "clickhouse",
    display: "ClickHouse",
    default_port: Some(8123),
    params: PARAMS,
    auth: &[AuthKind::None, AuthKind::Password],
    caps: Caps {
        sql: true,
        schemas: true,
        cancel: true, // by dropping the HTTP request (`cancel_by_drop`); KILL QUERY by query_id is a later add
        tls: true,
        tunnel: true,
        multi_db: true,
        kv: false,
        indexes: true,
        ddl: true, // system.data_skipping_indices / SHOW CREATE TABLE
        // ClickHouse changes a row with a MUTATION (`ALTER TABLE … UPDATE`),
        // which is asynchronous, reports no count, and cannot be rolled back.
        // "one row was written" is exactly what it cannot say, so the
        // capability is not claimed. The editor is where a mutation belongs.
        edit: false,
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
    ddl_ops: CLICKHOUSE_DDL_OPS,
    types: crate::spec::CLICKHOUSE_TYPES,
    inspectors: &[],
};

/// The ClickHouse driver.
pub struct ClickhouseDriver;

impl ClickhouseDriver {
    pub fn new() -> Self {
        ClickhouseDriver
    }
}

#[async_trait]
impl Driver for ClickhouseDriver {
    fn meta(&self) -> &'static DriverMeta {
        &META
    }

    async fn connect(&self, spec: &ConnSpec, net: NetContext) -> anyhow::Result<Box<dyn Connection>> {
        // The name on the certificate cannot be checked against a local port
        // (see NetContext::refuse_unverifiable_name).
        net.refuse_unverifiable_name(&spec.tls)?;
        let host = spec.param("host")?;
        let port = spec.port(8123);
        let addr = net.resolve(host, port).await?;
        let (user, password) = match &spec.auth {
            AuthSpec::Password { user, password } => (user.clone(), password.resolve().await?),
            _ => (String::new(), String::new()),
        };
        let tls = &spec.tls;
        let database = spec.param_opt("database").unwrap_or("default").to_string();

        // HTTPS when TLS is wanted (ClickHouse's TLS is HTTPS on its secure port).
        let build = |encrypted: bool| -> anyhow::Result<ClickhouseConnection> {
            let mut cb = reqwest::Client::builder();
            if encrypted {
                if !tls.verifies_cert() {
                    cb = cb.danger_accept_invalid_certs(true);
                }
                if !tls.verifies_hostname() {
                    cb = cb.danger_accept_invalid_hostnames(true);
                }
                if let Some(ca) = &tls.ca {
                    let pem = std::fs::read(ca).map_err(|e| anyhow::anyhow!("cannot read CA '{ca}': {e}"))?;
                    let cert =
                        reqwest::Certificate::from_pem(&pem).map_err(|e| anyhow::anyhow!("bad CA certificate: {e}"))?;
                    cb = cb.add_root_certificate(cert);
                }
                if let (Some(cert), Some(key)) = (&tls.client_cert, &tls.client_key) {
                    let mut pem = std::fs::read(cert).map_err(|e| anyhow::anyhow!("cannot read cert: {e}"))?;
                    pem.extend_from_slice(&std::fs::read(key).map_err(|e| anyhow::anyhow!("cannot read key: {e}"))?);
                    let id =
                        reqwest::Identity::from_pem(&pem).map_err(|e| anyhow::anyhow!("bad client identity: {e}"))?;
                    cb = cb.identity(id);
                }
            }
            Ok(ClickhouseConnection {
                client: cb.build().map_err(|e| anyhow::anyhow!("http client: {e}"))?,
                base: format!("{}://{addr}", if encrypted { "https" } else { "http" }),
                user: user.clone(),
                password: password.clone(),
                database: database.clone(),
                encrypted,
            })
        };

        if !tls.wanted() {
            let conn = build(false)?;
            conn.query_json("SELECT 1").await?;
            return Ok(Box::new(conn));
        }
        let conn = build(true)?;
        match conn.query_json("SELECT 1").await {
            Ok(_) => Ok(Box::new(conn)),
            Err(e) => {
                if tls.required() {
                    Err(anyhow::anyhow!(
                        "clickhouse: TLS is required but the connection failed: {e}"
                    ))
                } else {
                    let plain = build(false)?;
                    plain.query_json("SELECT 1").await?;
                    Ok(Box::new(plain))
                }
            }
        }
    }
}

/// The shape of a ClickHouse JSONCompact response.
#[derive(Deserialize)]
struct JsonCompact {
    meta: Vec<Meta>,
    data: Vec<Vec<serde_json::Value>>,
}

#[derive(Deserialize)]
struct Meta {
    name: String,
    #[serde(rename = "type")]
    type_name: String,
}

/// A live ClickHouse connection (HTTP; stateless per request, plus a current db).
struct ClickhouseConnection {
    client: reqwest::Client,
    base: String,
    user: String,
    password: String,
    database: String,
    encrypted: bool,
}

/// Map a JSON scalar (as ClickHouse emits it in JSONCompact) to a cell.
fn cell(v: &serde_json::Value) -> Value {
    match v {
        serde_json::Value::Null => Value::Null,
        serde_json::Value::Bool(b) => Value::Bool(*b),
        serde_json::Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                Value::Int(i)
            } else {
                Value::Float(n.as_f64().unwrap_or(0.0))
            }
        }
        serde_json::Value::String(s) => Value::Text(s.clone()),
        other => Value::Json(other.clone()),
    }
}

impl ClickhouseConnection {
    /// Run a query, requesting JSONCompact, and parse the columns + rows.
    async fn query_json(&self, sql: &str) -> anyhow::Result<(Vec<Column>, Vec<Vec<Value>>)> {
        self.query_json_within(sql, None).await
    }

    /// `query_json`, asking the SERVER to stop at `cap` bytes of result
    /// (`max_result_bytes` with `result_overflow_mode=break`): the whole body
    /// is read into memory before it is parsed, so the only way to bound it is
    /// for the server not to send it.
    async fn query_json_within(
        &self,
        sql: &str,
        cap: Option<usize>,
    ) -> anyhow::Result<(Vec<Column>, Vec<Vec<Value>>)> {
        let cap = cap.map(|c| c.to_string());
        let mut q: Vec<(&str, &str)> = vec![("database", self.database.as_str()), ("default_format", "JSONCompact")];
        if let Some(c) = cap.as_deref() {
            q.push(("max_result_bytes", c));
            q.push(("result_overflow_mode", "break"));
        }
        let resp = self
            .client
            .post(&self.base)
            .query(&q)
            .header("X-ClickHouse-User", &self.user)
            .header("X-ClickHouse-Key", &self.password)
            .body(sql.to_string())
            .send()
            .await
            .map_err(|e| anyhow::anyhow!("clickhouse request failed: {e}"))?;

        let status = resp.status();
        let text = resp.text().await.map_err(|e| anyhow::anyhow!("{e}"))?;
        if !status.is_success() {
            return Err(anyhow::anyhow!(text.trim().to_string()));
        }
        // A statement with no result set (DDL/INSERT) returns an empty body.
        if text.trim().is_empty() {
            return Ok((Vec::new(), Vec::new()));
        }
        let parsed: JsonCompact =
            serde_json::from_str(&text).map_err(|e| anyhow::anyhow!("bad clickhouse response: {e}"))?;
        let columns = parsed
            .meta
            .into_iter()
            .map(|m| Column {
                name: m.name,
                type_name: m.type_name,
            })
            .collect();
        let rows = parsed.data.iter().map(|r| r.iter().map(cell).collect()).collect();
        Ok((columns, rows))
    }

    /// Run a statement returning a single scalar column of strings.
    async fn string_column(&self, sql: &str) -> anyhow::Result<Vec<String>> {
        let (_c, rows) = self.query_json(sql).await?;
        Ok(rows
            .into_iter()
            .filter_map(|r| match r.into_iter().next() {
                Some(Value::Text(s)) => Some(s),
                _ => None,
            })
            .collect())
    }
}

#[async_trait]
impl Connection for ClickhouseConnection {
    /// Stopped by dropping the statement: an HTTP request: dropping it closes that request and no other.
    fn cancel_by_drop(&self) -> bool {
        true
    }

    async fn databases(&mut self) -> anyhow::Result<Vec<String>> {
        self.string_column("SELECT name FROM system.databases ORDER BY name")
            .await
    }

    async fn switch_database(&mut self, db: &str) -> anyhow::Result<()> {
        self.database = db.to_string();
        Ok(())
    }

    async fn structure(&mut self) -> anyhow::Result<Vec<Node>> {
        let (_c, rows) = self
            .query_json(
                "SELECT database, name, engine FROM system.tables \
                 WHERE database NOT IN ('system','INFORMATION_SCHEMA','information_schema') \
                 ORDER BY database, name",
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
            let engine = get(2);
            let kind = if engine.contains("View") { "view" } else { "table" };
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
        // system.columns.is_in_primary_key marks the MergeTree ORDER BY / primary key columns — the closest
        // thing ClickHouse has to a row key (it has no unique constraint, so this identifies a row only if
        // the table's key happens to be unique; the grid gates on that separately).
        let db = obj.schema.clone().unwrap_or_else(|| self.database.clone());
        let sql = format!(
            "SELECT name, type, is_in_primary_key FROM system.columns \
             WHERE table = '{}' AND database = '{}' ORDER BY position",
            obj.name.replace('\'', "''"),
            db.replace('\'', "''")
        );
        let (_c, rows) = self.query_json(&sql).await?;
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
                primary: match r.get(2) {
                    Some(Value::Int(i)) => *i != 0,
                    Some(Value::Text(s)) => s == "1",
                    Some(Value::Bool(b)) => *b,
                    _ => false,
                },
                references: None,
            })
            .collect())
    }
    async fn indexes(&mut self, obj: &ObjRef) -> anyhow::Result<Vec<Index>> {
        // ClickHouse has no b-tree indexes: what it calls an index is a DATA-SKIPPING index, in
        // system.data_skipping_indices. `expr` is the indexed EXPRESSION, not a column vector, so it is shown
        // whole rather than parsed apart. A MergeTree's real access path is its ORDER BY / primary key, which
        // lives in the CREATE statement — that is what the DDL facet is for. Nothing here claims unique or
        // primary, because a skipping index is neither.
        let db = match &obj.schema {
            Some(sc) => sc.replace('\'', "''"),
            None => self.database.replace('\'', "''"),
        };
        let sql = format!(
            "SELECT name, 0, 0, expr FROM system.data_skipping_indices \
             WHERE table = '{}' AND database = '{}' ORDER BY name",
            obj.name.replace('\'', "''"),
            db
        );
        let (_c, rows) = self.query_json(&sql).await?;
        Ok(super::group_indexes(rows))
    }

    async fn ddl(&mut self, obj: &ObjRef) -> anyhow::Result<Option<String>> {
        // SHOW CREATE TABLE is the server's own text, and on ClickHouse it is the only place the engine,
        // ORDER BY and partitioning appear — the parts that actually define how the table behaves.
        let qname = match &obj.schema {
            Some(sc) => format!("`{}`.`{}`", sc.replace('`', "``"), obj.name.replace('`', "``")),
            None => format!("`{}`", obj.name.replace('`', "``")),
        };
        let (_c, rows) = self.query_json(&format!("SHOW CREATE TABLE {qname}")).await?;
        Ok(rows.first().and_then(|r| match r.first() {
            Some(Value::Text(s)) => Some(s.clone()),
            _ => None,
        }))
    }

    async fn execute(&mut self, stmt: &str) -> anyhow::Result<Box<dyn ResultStream>> {
        let mut budget = super::buffered::RowBudget::new();
        // Twice the engine's budget from the server: its byte count is of the
        // result as ClickHouse holds it, not as the engine does, and a cap
        // that cut BEFORE the engine's own would cut silently. Past it, the
        // engine's budget has always cut first, and says so.
        let cap = budget.bytes().map(|b| b.saturating_mul(2));
        let (columns, rows) = self.query_json_within(stmt, cap).await?;
        let rows = budget.keep(rows);
        Ok(Box::new(super::buffered::BufferedStream::new(columns, rows, None).cut(&budget)))
    }

    fn encrypted(&self) -> bool {
        self.encrypted
    }

    async fn close(self: Box<Self>) -> anyhow::Result<()> {
        Ok(())
    }
}
