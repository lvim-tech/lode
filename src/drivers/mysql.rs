// lode/drivers/mysql: the MySQL / MariaDB driver.
//
// One impl serves both the `mariadb` and `mysql` registry kinds — the wire
// protocol is the same; they differ only in display/defaults. Values come back
// through mysql_async's typed Value and are rendered as text (bytes decoded as
// UTF-8 when they are, else base64) so every column shows in the grid. Query
// cancellation is a `KILL QUERY <conn-id>` issued on a SEPARATE connection, so a
// running statement can be stopped while its own connection is busy.

use async_trait::async_trait;
use base64::Engine as _;
use mysql_async::prelude::*;
use mysql_async::{Conn, Opts, OptsBuilder, Row};

use crate::driver::{CancelHandle, Connection, Driver, ResultStream};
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
        default: Some("3306"),
    },
    ParamSpec {
        key: "database",
        label: "Database",
        kind: ParamType::String,
        required: false,
        secret: false,
        default: None,
    },
];

const AUTH: &[AuthKind] = &[AuthKind::None, AuthKind::Password, AuthKind::ClientCert];

const CAPS: Caps = Caps {
    sql: true,
    schemas: true,
    cancel: true,
    tls: true,
    tunnel: true,
    multi_db: true,
    kv: false,
    indexes: true,
    ddl: true, // information_schema.STATISTICS / SHOW CREATE TABLE
    edit: true,
    metrics: false,
};

const MARIADB_META: DriverMeta = DriverMeta {
    kind: "mariadb",
    display: "MariaDB",
    default_port: Some(3306),
    params: PARAMS,
    auth: AUTH,
    caps: CAPS,
    hint: "SELECT * FROM table LIMIT 100",
    browse: "SELECT {columns} FROM {qualified} {clauses} LIMIT {limit};",
    browse_by_kind: &[],
    count: "SELECT COUNT(*) AS n FROM {qualified};",
    query_form: &[],
    query_template: "",
    browse_form: crate::spec::SQL_BROWSE_FORM,
    time_filter: crate::spec::SQL_TIME_FILTER,
    builder_ops: crate::spec::SQL_BUILDER_OPS,
    ddl_ops: crate::spec::SQL_DDL_MODIFY,
    types: crate::spec::MYSQL_TYPES,
    inspectors: MY_INSPECTORS,
};

const MYSQL_META: DriverMeta = DriverMeta {
    kind: "mysql",
    display: "MySQL",
    default_port: Some(3306),
    params: PARAMS,
    auth: AUTH,
    caps: CAPS,
    hint: "SELECT * FROM table LIMIT 100",
    browse: "SELECT {columns} FROM {qualified} {clauses} LIMIT {limit};",
    browse_by_kind: &[],
    count: "SELECT COUNT(*) AS n FROM {qualified};",
    query_form: &[],
    query_template: "",
    browse_form: crate::spec::SQL_BROWSE_FORM,
    time_filter: crate::spec::SQL_TIME_FILTER,
    builder_ops: crate::spec::SQL_BUILDER_OPS,
    ddl_ops: crate::spec::SQL_DDL_MODIFY,
    types: crate::spec::MYSQL_TYPES,
    inspectors: MY_INSPECTORS,
};

/// What a MySQL or MariaDB server will say about itself, live.
///
/// One view, not two: `information_schema.processlist` already carries the
/// state and what each connection is waiting on, and MySQL has no lock view
/// readable without `performance_schema` being turned on — offering a page
/// that is empty on most servers would be offering a page that looks broken.
const MY_INSPECTORS: &[crate::spec::Inspector] = &[crate::spec::Inspector {
    name: "processlist",
    label: "Who is connected",
    act: "terminate",
}];

/// The MySQL-wire driver, serving both the `mariadb` and `mysql` kinds.
pub struct MysqlDriver {
    meta: &'static DriverMeta,
}

impl MysqlDriver {
    #[cfg(feature = "mariadb")]
    pub fn mariadb() -> Self {
        Self { meta: &MARIADB_META }
    }

    #[cfg(feature = "mysql")]
    pub fn mysql() -> Self {
        Self { meta: &MYSQL_META }
    }
}

/// Derive (user, password) from a spec's auth, resolving the password template.
async fn credentials(spec: &ConnSpec) -> anyhow::Result<(String, Option<String>)> {
    match &spec.auth {
        AuthSpec::Password { user, password } => Ok((user.clone(), Some(password.resolve().await?))),
        AuthSpec::ClientCert { user, .. } => Ok((user.clone(), None)),
        _ => Ok((spec.param_opt("user").unwrap_or("root").to_string(), None)),
    }
}

/// Build mysql_async SslOpts from a TlsSpec (rustls under the hood): root CA /
/// accept-any + hostname skip per mode, and a client identity for mutual X.509.
fn ssl_opts_for(tls: &crate::spec::TlsSpec) -> mysql_async::SslOpts {
    let mut ssl = mysql_async::SslOpts::default()
        .with_danger_accept_invalid_certs(!tls.verifies_cert())
        .with_danger_skip_domain_validation(!tls.verifies_hostname());
    if let Some(ca) = &tls.ca {
        ssl = ssl.with_root_certs(vec![std::path::PathBuf::from(ca.as_str()).into()]);
    }
    if let (Some(cert), Some(key)) = (&tls.client_cert, &tls.client_key) {
        ssl = ssl.with_client_identity(Some(mysql_async::ClientIdentity::new(
            std::path::PathBuf::from(cert.as_str()).into(),
            std::path::PathBuf::from(key.as_str()).into(),
        )));
    }
    ssl
}

/// Build mysql_async Opts for `spec`, dialing through `net`. `with_tls` decides
/// whether the built opts negotiate TLS (used for the prefer/require attempts).
async fn build_opts(spec: &ConnSpec, net: &NetContext, with_tls: bool) -> anyhow::Result<Opts> {
    // The name on the certificate cannot be checked against a local port
    // (see NetContext::refuse_unverifiable_name).
    net.refuse_unverifiable_name(&spec.tls)?;
    let host = spec.param("host")?;
    let port = spec.port(3306);
    let (user, password) = credentials(spec).await?;

    let addr = net.resolve(host, port).await?;
    let (rhost, rport) = addr
        .rsplit_once(':')
        .ok_or_else(|| anyhow::anyhow!("net resolved a malformed address"))?;

    let mut b = OptsBuilder::default()
        .ip_or_hostname(rhost.to_string())
        .tcp_port(rport.parse().unwrap_or(port))
        .user(if user.is_empty() { None } else { Some(user) })
        .pass(password)
        // "Affected" means MATCHED, not CHANGED. Without it MySQL counts only
        // rows whose value actually changed, so saving a cell unchanged — or to
        // the value it already had — reports 0 rows, and `write_row` takes that
        // for a row that is not there any more and rolls the save back.
        .client_found_rows(true);
    if let Some(db) = spec.param_opt("database") {
        b = b.db_name(Some(db.to_string()));
    }
    b = b.ssl_opts(if with_tls { Some(ssl_opts_for(&spec.tls)) } else { None });
    Ok(Opts::from(b))
}

/// Convert one mysql_async Value into our text-first cell Value.
fn cell(v: &mysql_async::Value) -> Value {
    use mysql_async::Value as V;
    match v {
        V::NULL => Value::Null,
        V::Int(i) => Value::Int(*i),
        V::UInt(u) => {
            if *u <= i64::MAX as u64 {
                Value::Int(*u as i64)
            } else {
                Value::Text(u.to_string())
            }
        }
        V::Float(f) => Value::Float(*f as f64),
        V::Double(d) => Value::Float(*d),
        V::Bytes(b) => match std::str::from_utf8(b) {
            Ok(s) => Value::Text(s.to_string()),
            Err(_) => Value::Bytes {
                b64: base64::engine::general_purpose::STANDARD.encode(b),
                len: b.len(),
            },
        },
        // Dates/times come back as their MySQL text form.
        other => Value::Text(other.as_sql(true).trim_matches('\'').to_string()),
    }
}

#[async_trait]
impl Driver for MysqlDriver {
    fn meta(&self) -> &'static DriverMeta {
        self.meta
    }

    async fn connect(&self, spec: &ConnSpec, net: NetContext) -> anyhow::Result<Box<dyn Connection>> {
        let tls = &spec.tls;
        // Explicit opt-out → plaintext.
        if !tls.wanted() {
            let opts = build_opts(spec, &net, false).await?;
            let conn = Conn::new(opts.clone())
                .await
                .map_err(|e| anyhow::anyhow!("mysql connect failed: {e}"))?;
            return Ok(Box::new(MysqlConnection {
                conn,
                opts,
                encrypted: false,
            }));
        }
        // Encrypted attempt.
        let opts = build_opts(spec, &net, true).await?;
        match Conn::new(opts.clone()).await {
            Ok(conn) => Ok(Box::new(MysqlConnection {
                conn,
                opts,
                encrypted: true,
            })),
            Err(e) => {
                if tls.required() {
                    Err(anyhow::anyhow!(
                        "mysql: TLS is required but the server did not accept it: {e}"
                    ))
                } else {
                    // Prefer: fall back to plaintext (surfaced via encrypted=false).
                    let opts = build_opts(spec, &net, false).await?;
                    let conn = Conn::new(opts.clone())
                        .await
                        .map_err(|e| anyhow::anyhow!("mysql connect failed: {e}"))?;
                    Ok(Box::new(MysqlConnection {
                        conn,
                        opts,
                        encrypted: false,
                    }))
                }
            }
        }
    }
}

/// One value, bound as a parameter.
///
/// Text, and not a Rust type: MySQL coerces a string to the column's own type
/// on assignment, and this driver does not know what that type is. Guessing it
/// is how a date becomes a string in a DATETIME column.
fn bound(v: &Value) -> mysql_async::Value {
    match super::rowsql::bind_of(v) {
        super::rowsql::Bind::Null => mysql_async::Value::NULL,
        super::rowsql::Bind::Text(s) => mysql_async::Value::Bytes(s.into_bytes()),
        super::rowsql::Bind::Bytes(raw) => mysql_async::Value::Bytes(raw),
    }
}

/// A live MySQL/MariaDB connection. Keeps its Opts so the cancel handle can open
/// a second connection to KILL the running query.
struct MysqlConnection {
    conn: Conn,
    opts: Opts,
    encrypted: bool,
}

impl MysqlConnection {
    /// Run a statement, collecting text-rendered rows + columns + affected count.
    async fn run(&mut self, sql: &str) -> anyhow::Result<(Vec<Column>, Vec<Vec<Value>>, Option<u64>)> {
        let mut whole = super::buffered::RowBudget::of_bytes(None);
        self.run_within(sql, &mut whole).await
    }

    /// `run`, keeping no more of the result than `budget` allows.
    ///
    /// The rows are converted as they are READ (a fold), not collected first:
    /// `collect` held every `Row` and then every converted row beside it, twice
    /// the result at the peak, with no limit on either. Rows past the budget
    /// are still read off the wire — the protocol needs the result consumed
    /// before the connection can be used again — but they are not kept.
    async fn run_within(
        &mut self,
        sql: &str,
        budget: &mut super::buffered::RowBudget,
    ) -> anyhow::Result<(Vec<Column>, Vec<Vec<Value>>, Option<u64>)> {
        let mut result = self.conn.query_iter(sql).await.map_err(|e| anyhow::anyhow!("{e}"))?;

        let mut columns: Vec<Column> = Vec::new();
        if let Some(cols) = result.columns() {
            columns = cols
                .iter()
                .map(|c| Column {
                    name: c.name_str().to_string(),
                    type_name: format!("{:?}", c.column_type()),
                })
                .collect();
        }
        let out: Vec<Vec<Value>> = result
            .reduce(Vec::new(), |mut out: Vec<Vec<Value>>, row: Row| {
                if !budget.is_cut() {
                    let mut r = Vec::with_capacity(row.len());
                    for i in 0..row.len() {
                        let v = row.as_ref(i).cloned().unwrap_or(mysql_async::Value::NULL);
                        r.push(cell(&v));
                    }
                    if budget.take(&r) {
                        out.push(r);
                    }
                }
                out
            })
            .await
            .map_err(|e| anyhow::anyhow!("{e}"))?;
        let affected = result.affected_rows();
        let affected = if out.is_empty() { Some(affected) } else { None };
        Ok((columns, out, affected))
    }
}

#[async_trait]
impl Connection for MysqlConnection {
    /// `information_schema.processlist`, as a table.
    ///
    /// UNVERIFIED against a server: written from the documented shape of the
    /// view. It is a read, and a wrong column name shows as an error in the
    /// panel rather than as wrong numbers.
    async fn inspect(
        &mut self,
        name: &str,
    ) -> anyhow::Result<crate::driver::Inspected> {
        if name != "processlist" {
            anyhow::bail!("this driver has no live view called '{name}'");
        }
        // `ID` first, because that is the key `act` is handed.
        let (columns, rows, _) = self
            .run(
                "SELECT ID, USER AS user, HOST AS host, DB AS db, COMMAND AS command, \
                 TIME AS seconds, STATE AS state, LEFT(COALESCE(INFO, ''), 200) AS query \
                 FROM information_schema.processlist ORDER BY TIME DESC",
            )
            .await?;
        // Every row of the processlist is a connection.
        Ok(crate::driver::Inspected::all(columns, rows))
    }

    /// Terminate a connection, by its id.
    ///
    /// `KILL CONNECTION` rather than `KILL QUERY`: the view offers "terminate",
    /// and stopping the statement while leaving the connection open is a
    /// different act with its own name.
    async fn act(&mut self, name: &str, key: &str) -> anyhow::Result<String> {
        if name != "processlist" {
            anyhow::bail!("nothing can be done to a row of '{name}'");
        }
        // Checked rather than trusted, because it goes into a statement.
        let id: u64 = key
            .trim()
            .parse()
            .map_err(|_| anyhow::anyhow!("a connection id is a number, not {key:?}"))?;
        // MySQL FAILS the statement when the id is gone rather than answering
        // false, so there is nothing to read back — the error is the answer.
        self.run(&format!("KILL CONNECTION {id}")).await?;
        Ok(format!("terminated connection {id}"))
    }

    async fn databases(&mut self) -> anyhow::Result<Vec<String>> {
        let (_c, rows, _a) = self
            .run("SELECT schema_name FROM information_schema.schemata ORDER BY schema_name")
            .await?;
        Ok(rows
            .into_iter()
            .filter_map(|r| match r.into_iter().next() {
                Some(Value::Text(s)) => Some(s),
                _ => None,
            })
            .collect())
    }

    async fn switch_database(&mut self, db: &str) -> anyhow::Result<()> {
        self.conn
            .query_drop(format!("USE `{}`", db.replace('`', "``")))
            .await
            .map_err(|e| anyhow::anyhow!("{e}"))
    }

    async fn structure(&mut self) -> anyhow::Result<Vec<Node>> {
        // Group tables/views under their schema (database), excluding the system schemas.
        let (_c, rows, _a) = self
            .run(
                "SELECT table_schema, table_name, table_type \
                 FROM information_schema.tables \
                 WHERE table_schema NOT IN ('mysql','information_schema','performance_schema','sys') \
                 ORDER BY table_schema, table_name",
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
        // COLUMN_KEY = 'PRI' is mysql's own per-column primary-key marker.
        let schema_pred = match &obj.schema {
            Some(s) => format!("AND table_schema = '{}'", s.replace('\'', "''")),
            None => String::new(),
        };
        let sql = format!(
            "SELECT column_name, column_type, IF(column_key = 'PRI', 1, 0) \
             FROM information_schema.columns \
             WHERE table_name = '{}' {} ORDER BY ordinal_position",
            obj.name.replace('\'', "''"),
            schema_pred
        );
        let (_c, rows, _a) = self.run(&sql).await?;
        // WHAT POINTS WHERE. `key_column_usage` carries the referenced table
        // and column on the row itself, so no join is needed; the rows where
        // `referenced_table_name` is NULL are the primary and unique keys,
        // which is why it is tested rather than assumed.
        let fk_sql = format!(
            "SELECT column_name, referenced_table_schema, referenced_table_name, \
               referenced_column_name \
             FROM information_schema.key_column_usage \
             WHERE table_name = '{}' AND referenced_table_name IS NOT NULL {}",
            obj.name.replace('\'', "''"),
            schema_pred
        );
        let mut refs: std::collections::HashMap<String, crate::spec::Ref> = Default::default();
        // A failure here is not a failure of the column list: the columns are
        // still the columns, and they are worth more than the references.
        if let Ok((_c, fks, _a)) = self.run(&fk_sql).await {
            for r in fks {
                let text = |i: usize| match r.get(i) {
                    Some(Value::Text(s)) => Some(s.clone()),
                    _ => None,
                };
                if let (Some(col), Some(table), Some(fcol)) = (text(0), text(2), text(3)) {
                    refs.insert(
                        col,
                        crate::spec::Ref {
                            // The schema only when the reference LEAVES this
                            // one: in MySQL a schema IS a database, so a
                            // reference that crosses one matters and one that
                            // does not is noise.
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
                primary: match r.get(2) {
                    Some(Value::Int(i)) => *i != 0,
                    Some(Value::Text(s)) => s == "1",
                    _ => false,
                },
                references: match r.first() {
                    Some(Value::Text(s)) => refs.get(s).cloned(),
                    _ => None,
                },
            })
            .collect())
    }
    async fn indexes(&mut self, obj: &ObjRef) -> anyhow::Result<Vec<Index>> {
        // information_schema.STATISTICS yields one row per index COLUMN in SEQ_IN_INDEX order — the shape
        // `group_indexes` folds. NON_UNIQUE is inverted (0 = unique), and mysql has no is_primary column:
        // the primary-key index is the one it always names "PRIMARY".
        let schema_pred = match &obj.schema {
            Some(sc) => format!(" AND TABLE_SCHEMA = '{}'", sc.replace('\'', "''")),
            None => String::new(),
        };
        let sql = format!(
            "SELECT INDEX_NAME, IF(NON_UNIQUE = 0, 1, 0), IF(INDEX_NAME = 'PRIMARY', 1, 0), COLUMN_NAME \
             FROM information_schema.STATISTICS \
             WHERE TABLE_NAME = '{}'{} ORDER BY INDEX_NAME, SEQ_IN_INDEX",
            obj.name.replace('\'', "''"),
            schema_pred
        );
        let (_c, rows, _a) = self.run(&sql).await?;
        Ok(super::group_indexes(rows))
    }

    async fn ddl(&mut self, obj: &ObjRef) -> anyhow::Result<Option<String>> {
        // SHOW CREATE is the server's own answer; the statement is column 1. A view answers only to
        // SHOW CREATE VIEW, so both are tried rather than assuming the object's kind.
        let qname = match &obj.schema {
            Some(sc) => format!("`{}`.`{}`", sc.replace('`', "``"), obj.name.replace('`', "``")),
            None => format!("`{}`", obj.name.replace('`', "``")),
        };
        for kind in ["TABLE", "VIEW"] {
            if let Ok((_c, rows, _a)) = self.run(&format!("SHOW CREATE {kind} {qname}")).await {
                if let Some(Value::Text(s)) = rows.first().and_then(|r| r.get(1)) {
                    return Ok(Some(s.clone()));
                }
            }
        }
        Ok(None)
    }

    async fn plan_row(&mut self, plan: &RowPlan) -> anyhow::Result<String> {
        Ok(super::rowsql::row_statement(plan, super::rowsql::MYSQL)?.0)
    }

    async fn write_row(&mut self, plan: &RowPlan) -> anyhow::Result<RowOutcome> {
        use mysql_async::TxOpts;
        let mode = plan.mode()?;
        let (statement, binds) = super::rowsql::row_statement(plan, super::rowsql::MYSQL)?;
        let params: Vec<mysql_async::Value> = binds.iter().map(bound).collect();
        // A TRANSACTION, not because two statements run, but because one can
        // still turn out to be wrong about how many rows it hits. Dropped
        // uncommitted, mysql_async rolls it back.
        let mut tx = self
            .conn
            .start_transaction(TxOpts::default())
            .await
            .map_err(|e| anyhow::anyhow!("cannot begin: {e}"))?;
        tx.exec_drop(statement.as_str(), params)
            .await
            .map_err(|e| anyhow::anyhow!("{e}"))?;
        let affected = tx.affected_rows();
        if affected != 1 {
            tx.rollback().await.map_err(|e| anyhow::anyhow!("{e}"))?;
            return Err(super::rowsql::wrong_count(mode, affected));
        }
        tx.commit().await.map_err(|e| anyhow::anyhow!("cannot commit: {e}"))?;
        Ok(RowOutcome { statement, affected })
    }

    async fn execute(&mut self, stmt: &str) -> anyhow::Result<Box<dyn ResultStream>> {
        let mut budget = super::buffered::RowBudget::new();
        let (columns, rows, affected) = self.run_within(stmt, &mut budget).await?;
        Ok(Box::new(super::buffered::BufferedStream::new(columns, rows, affected).cut(&budget)))
    }

    fn cancel_token(&self) -> Option<Box<dyn CancelHandle>> {
        Some(Box::new(MysqlCancel {
            opts: self.opts.clone(),
            conn_id: self.conn.id(),
        }))
    }

    fn encrypted(&self) -> bool {
        self.encrypted
    }

    async fn close(self: Box<Self>) -> anyhow::Result<()> {
        let _ = self.conn.disconnect().await;
        Ok(())
    }
}

/// MySQL cancel: `KILL QUERY <id>` on a fresh connection (the busy one can't take it).
struct MysqlCancel {
    opts: Opts,
    conn_id: u32,
}

#[async_trait]
impl CancelHandle for MysqlCancel {
    async fn cancel(&self) -> anyhow::Result<()> {
        let mut c = Conn::new(self.opts.clone())
            .await
            .map_err(|e| anyhow::anyhow!("cancel connect failed: {e}"))?;
        let r = c
            .query_drop(format!("KILL QUERY {}", self.conn_id))
            .await
            .map_err(|e| anyhow::anyhow!("cancel failed: {e}"));
        let _ = c.disconnect().await;
        r
    }
}
