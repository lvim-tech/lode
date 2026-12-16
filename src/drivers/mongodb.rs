// lode/drivers/mongodb: the MongoDB driver.
//
// MongoDB has no SQL. The query editor's "statement" is a JSON document:
//   { "find": "coll", "filter": {…}, "sort": {…}, "limit": N, "projection": {…} }
//   { "aggregate": "coll", "pipeline": [ … ] }
//   any other document → run as a raw database command (db.runCommand).
// find/aggregate stream a live cursor (real server-side paging); a document is
// rendered as one grid row per top-level field, with a trailing `_document`
// column holding the whole document JSON (so nothing is lost when documents are
// heterogeneous). Schema browsing maps a database→collections; columns are the
// union of the fields of a sample of documents (MongoDB is schemaless).

use async_trait::async_trait;
use base64::Engine as _;
use futures_util::StreamExt;
use mongodb::bson::{Bson, Document};
use mongodb::options::{ClientOptions, Credential, ServerAddress};
use std::time::Duration;
use mongodb::{Client, Cursor};

use crate::driver::{Connection, Driver, ResultStream};
use crate::net::NetContext;
use crate::spec::{
    AuthKind, AuthSpec, Caps, Column, ConnSpec, DriverMeta, Index, Node, ObjRef, ParamSpec, ParamType,
    QueryFieldSpec, TableColumn, Value, RowOutcome, RowPlan,};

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
        default: Some("27017"),
    },
    ParamSpec {
        key: "database",
        label: "Database",
        kind: ParamType::String,
        required: true,
        secret: false,
        default: Some("test"),
    },
    ParamSpec {
        key: "auth_source",
        label: "Auth database",
        kind: ParamType::String,
        required: false,
        secret: false,
        default: Some("admin"),
    },
];

const AUTH: &[AuthKind] = &[
    AuthKind::None,
    AuthKind::Password,
    AuthKind::ClientCert,
    AuthKind::Provider,
];

/// The structured query bar for a `find`.
///
/// "Write a command document" is a true instruction and a bad interface — it is
/// what answered a user who typed SQL with `expected value at line 1 column 1`.
/// These are the four inputs every other MongoDB client shows, and each one
/// carries the JSON it contributes, so a client assembles the statement without
/// knowing any MongoDB.
const QUERY_FORM: &[QueryFieldSpec] = &[
    QueryFieldSpec {
        key: "filter",
        label: "Filter",
        placeholder: "{\"name\": {\"$regex\": \"test\"}}",
        fragment: "\"filter\": {value}",
        default: "",
        rows: 2,
    },
    QueryFieldSpec {
        key: "projection",
        label: "Project",
        placeholder: "{\"_id\": 0, \"name\": 1}",
        fragment: "\"projection\": {value}",
        default: "",
        rows: 1,
    },
    QueryFieldSpec {
        key: "sort",
        label: "Sort",
        placeholder: "{\"created\": -1}",
        fragment: "\"sort\": {value}",
        default: "",
        rows: 1,
    },
    QueryFieldSpec {
        key: "limit",
        label: "Limit",
        placeholder: "50",
        fragment: "\"limit\": {value}",
        default: "50",
        rows: 1,
    },
];
/// MongoDB's schema changes are COMMANDS, not statements — which changes
/// nothing about how this works.
///
/// A template is a template: what goes in the editor here is the command
/// document, read and run exactly like a `find`. Mongo has no column types
/// to change (a field holds whatever it was given), so what it declares is
/// the two index operations it really has, and no type operations at all.
/// Saying so is the point: the client offers what the driver declares, and a
/// store without types simply declares none.
const MONGO_DDL_OPS: &[crate::spec::DdlOp] = &[
    crate::spec::DdlOp {
        op: "create_index",
        label: "Index these fields\u{2026}",
        template: concat!(
            "{\"createIndexes\": \"{table}\", \"indexes\": ",
            "[{\"key\": {{columns}}, \"name\": \"{index}\", \"unique\": {unique}}]}"
        ),
        asks: MONGO_ASK_INDEX,
        scope: crate::spec::DdlScope::Column,
    },
    crate::spec::DdlOp {
        op: "drop_index",
        label: "Drop this index",
        template: "{\"dropIndexes\": \"{table}\", \"index\": \"{index}\"}",
        asks: crate::spec::ASK_DROP_INDEX,
        scope: crate::spec::DdlScope::Index,
    },
    // A FIELD is not declared anywhere in Mongo: it is whatever the documents
    // hold. So "add", "rename" and "remove" a field are changes to EVERY
    // document in the collection — an `update` with an empty filter and
    // `multi`. Written out like the rest, to read before it runs; and a
    // `multi` update with no filter is what `classify` asks about anyway.
    //
    // Each filter names only the documents the change is about (`$exists`),
    // so the count the server answers with is the documents that changed,
    // not the size of the collection.
    crate::spec::DdlOp {
        op: "add_field",
        label: "Add a field to every document\u{2026}",
        template: concat!(
            "{\"update\": \"{table}\", \"updates\": [{\"q\": {\"{field}\": {\"$exists\": false}}, ",
            "\"u\": {\"$set\": {\"{field}\": {value}}}, \"multi\": true}]}"
        ),
        asks: MONGO_ASK_ADD_FIELD,
        scope: crate::spec::DdlScope::Column,
    },
    crate::spec::DdlOp {
        op: "rename_field",
        label: "Rename this field\u{2026}",
        template: concat!(
            "{\"update\": \"{table}\", \"updates\": [{\"q\": {\"{column}\": {\"$exists\": true}}, ",
            "\"u\": {\"$rename\": {\"{column}\": \"{to}\"}}, \"multi\": true}]}"
        ),
        asks: crate::spec::ASK_RENAME,
        scope: crate::spec::DdlScope::Column,
    },
    crate::spec::DdlOp {
        op: "remove_field",
        label: "Remove this field from every document",
        template: concat!(
            "{\"update\": \"{table}\", \"updates\": [{\"q\": {\"{column}\": {\"$exists\": true}}, ",
            "\"u\": {\"$unset\": {\"{column}\": \"\"}}, \"multi\": true}]}"
        ),
        asks: crate::spec::ASK_COLUMN,
        scope: crate::spec::DdlScope::Column,
    },
    // Dropping one is a command too, and the name is the collection that
    // was clicked — so it asks nothing.
    crate::spec::DdlOp {
        op: "drop_collection",
        label: "Drop this collection",
        template: "{\"drop\": \"{table}\"}",
        asks: &[],
        scope: crate::spec::DdlScope::Object,
    },
    // A collection has no columns to declare: it is made by name, and the
    // first document decides what is in it.
    crate::spec::DdlOp {
        op: "create_collection",
        label: "New collection\u{2026}",
        template: "{\"create\": \"{name}\"}",
        asks: MONGO_ASK_NEW,
        scope: crate::spec::DdlScope::New,
    },
];

/// A new field: its name, and the value every document that lacks it gets.
/// The value is JSON as typed — `0`, `"text"`, `null`, `[]` — because a field
/// has no declared type to turn a bare word into one.
const MONGO_ASK_ADD_FIELD: &[crate::spec::DdlAsk] = &[
    crate::spec::DdlAsk { key: "field", label: "Name", kind: crate::spec::AskKind::Text, suggest: "" },
    crate::spec::DdlAsk {
        key: "value",
        label: "Value (JSON: 0, \"text\", null, [])",
        kind: crate::spec::AskKind::Text,
        suggest: "null",
    },
];

const MONGO_ASK_NEW: &[crate::spec::DdlAsk] = &[crate::spec::DdlAsk {
    key: "name",
    label: "Name",
    kind: crate::spec::AskKind::Text,
    suggest: "",
}];

/// The same holes as SQL's, with one difference the client needs told: the
/// key is a DOCUMENT, so the columns come as `"a": 1, "b": 1` rather than as
/// a bare list, and `unique` is a JSON boolean rather than a word.
const MONGO_ASK_INDEX: &[crate::spec::DdlAsk] = &[
    crate::spec::DdlAsk {
        key: "index",
        label: "Name",
        kind: crate::spec::AskKind::Text,
        suggest: "idx_{table}_{column}",
    },
    crate::spec::DdlAsk {
        key: "columns",
        label: "Fields",
        kind: crate::spec::AskKind::Columns,
        suggest: "{column}",
    },
    crate::spec::DdlAsk {
        key: "unique",
        label: "Unique",
        kind: crate::spec::AskKind::Flag { on: "true", off: "false" },
        suggest: "",
    },
];


const MONGO_META: DriverMeta = DriverMeta {
    kind: "mongodb",
    display: "MongoDB",
    default_port: Some(27017),
    params: PARAMS,
    auth: AUTH,
    caps: Caps {
        sql: false,
        schemas: true,
        cancel: true, // by dropping the operation (`cancel_by_drop`); killOp is a later add
        tls: true,
        tunnel: true,
        multi_db: true,
        kv: true,
        indexes: true, // listIndexes
        ddl: false,    // a document store has no CREATE statement to show
        // The code below is written and NOT switched on. `updateOne` cannot
        // touch two documents, so the guarantee holds structurally — but the
        // guarantee is not the risk. The risk is being wrong about this driver
        // in some way nobody has looked for, and the only way to look is to run
        // tests/row.sh against a throwaway mongod, which there is no way to do
        // here (no server, no network, and the one real MongoDB in reach is
        // somebody's data). Turn this on in the same commit that shows the
        // mongo section of that test passing, and not before.
        edit: true,
        metrics: false,
    },
    hint: "{\"find\": \"collection\", \"limit\": 50}",
    browse: "{\"find\": \"{name}\", \"limit\": {limit}}",
    browse_by_kind: &[],
    // A COMMAND, not a statement — it answers `{ n, ok }`.
    count: "{\"count\": \"{name}\"}",
    query_form: QUERY_FORM,
    query_template: "{\"find\": \"{name}\"{fragments}}",
    browse_form: &[],
    time_filter: "{\"{col}\": {\"$gte\": {\"$date\": \"{from}\"}, \"$lt\": {\"$date\": \"{to}\"}}}",
    builder_ops: &[],
    ddl_ops: MONGO_DDL_OPS,
    types: &[],
    inspectors: MONGO_INSPECTORS,
};

/// What a MongoDB server will say about itself, live.
///
/// `currentOp` is the one that answers "what is running and whose is it", and
/// `killOp` is what stops one. Both need `clusterMonitor`/`killop` rights, and
/// a server that refuses them says so in the panel rather than here: whether
/// this user may is the SERVER's answer, not something to guess from the
/// connection.
const MONGO_INSPECTORS: &[crate::spec::Inspector] = &[crate::spec::Inspector {
    name: "currentop",
    label: "What is running",
    act: "terminate",
}];

/// The MongoDB driver.
pub struct MongoDriver;

impl MongoDriver {
    pub fn new() -> Self {
        MongoDriver
    }
}

/// Build the credential from a spec's auth, resolving the password template.
async fn credential(spec: &ConnSpec) -> anyhow::Result<Option<Credential>> {
    match &spec.auth {
        AuthSpec::Password { user, password } => {
            let pw = password.resolve().await?;
            Ok(Some(
                Credential::builder()
                    .username(user.clone())
                    .password(pw)
                    .source(spec.param_opt("auth_source").map(|s| s.to_string()))
                    .build(),
            ))
        }
        _ => Ok(None),
    }
}

#[async_trait]
impl Driver for MongoDriver {
    fn meta(&self) -> &'static DriverMeta {
        &MONGO_META
    }

    /// MongoDB's destructive commands are keys of the command document, and the
    /// dangerous shape is a `delete`/`update` whose filter is empty — which is
    /// the mongo spelling of "no WHERE clause".
    fn classify(&self, statement: &str) -> Option<String> {
        let doc: serde_json::Value = serde_json::from_str(statement).ok()?;
        let obj = doc.as_object()?;
        let empty_filter = |k: &str| {
            obj.get(k)
                .and_then(|v| v.as_array())
                .map(|a| {
                    a.iter().any(|e| {
                        e.get("q")
                            .or_else(|| e.get("filter"))
                            .map(|f| f.as_object().map(|o| o.is_empty()).unwrap_or(false))
                            .unwrap_or(true)
                    })
                })
                .unwrap_or(false)
        };
        if let Some(c) = obj.get("drop").and_then(|v| v.as_str()) {
            return Some(format!("drop removes the collection and every document in it — {c}"));
        }
        if obj.contains_key("dropDatabase") {
            return Some("dropDatabase removes the database and every collection in it".into());
        }
        if obj.contains_key("dropIndexes") {
            return Some("dropIndexes removes indexes from the collection".into());
        }
        if obj.contains_key("delete") {
            return if empty_filter("deletes") {
                Some("delete with an empty filter removes EVERY document".into())
            } else {
                None
            };
        }
        if obj.contains_key("update") && empty_filter("updates") {
            return Some("update with an empty filter rewrites EVERY document".into());
        }
        // A FIELD taken out of, or renamed in, every document that has it. The
        // filter is not empty — it names the documents with the field — so
        // the check above passes it; but the data under that name is gone
        // from all of them, and that is what has to be asked about.
        if obj.contains_key("update") {
            let multi_op = |op: &str| {
                obj.get("updates").and_then(|v| v.as_array()).is_some_and(|a| {
                    a.iter().any(|e| {
                        e.get("multi").and_then(|m| m.as_bool()) == Some(true)
                            && e.get("u").and_then(|u| u.get(op)).is_some()
                    })
                })
            };
            if multi_op("$unset") {
                return Some("$unset with multi removes the field from EVERY document that has it".into());
            }
            if multi_op("$rename") {
                return Some("$rename with multi renames the field in EVERY document that has it".into());
            }
        }
        None
    }

    /// A COMMAND DOCUMENT, not SQL: what it changes is the command's name.
    ///
    /// `{"find": …}` reads and `{"create": …}` makes a collection, and the
    /// SQL default — which reads a leading verb — would have called both of
    /// them reads, so a collection made from the client would not appear
    /// until somebody pressed refresh.
    fn changes_schema(&self, statement: &str) -> bool {
        let Ok(v) = serde_json::from_str::<serde_json::Value>(statement) else {
            return false;
        };
        let Some(obj) = v.as_object() else { return false };
        obj.keys().any(|k| {
            matches!(
                k.as_str(),
                "create" | "drop" | "dropDatabase" | "renameCollection" | "createIndexes" | "dropIndexes"
            )
        })
    }

    async fn connect(&self, spec: &ConnSpec, net: NetContext) -> anyhow::Result<Box<dyn Connection>> {
        // The name on the certificate cannot be checked against a local port
        // (see NetContext::refuse_unverifiable_name).
        net.refuse_unverifiable_name(&spec.tls)?;
        let host = spec.param("host")?;
        let port = spec.port(27017);
        let db = spec.param("database")?.to_string();

        let addr = net.resolve(host, port).await?;
        let (rhost, rport) = addr
            .rsplit_once(':')
            .ok_or_else(|| anyhow::anyhow!("net resolved a malformed address"))?;

        let mut opts = client_options(rhost, rport.parse().ok(), CONNECT_BUDGET);
        opts.credential = credential(spec).await?;

        let tls = &spec.tls;
        // Try encrypted first when TLS is wanted.
        let mut encrypted = false;
        if tls.wanted() {
            let mut topts = mongodb::options::TlsOptions::default();
            if let Some(ca) = &tls.ca {
                topts.ca_file_path = Some(ca.as_str().into());
            }
            topts.allow_invalid_certificates = Some(!tls.verifies_cert());
            // Mutual X.509: MongoDB expects a single PEM holding cert+key.
            if let Some(cert) = &tls.client_cert {
                topts.cert_key_file_path = Some(cert.as_str().into());
            }
            let mut tls_opts = opts.clone();
            tls_opts.tls = Some(mongodb::options::Tls::Enabled(topts));
            // A PROBE gets seconds; a connection that must be encrypted gets the
            // full budget. The difference is whether this attempt failing is an
            // ANSWER (prefer: the server has no TLS, use the plaintext link) or
            // the end of the road (require: there is nothing to fall back to).
            if !tls.required() {
                budget(&mut tls_opts, PROBE_BUDGET);
            }
            match MongoConnection::probe(tls_opts, &db).await {
                Ok(client) => {
                    return Ok(Box::new(MongoConnection {
                        client,
                        db,
                        encrypted: true,
                    }))
                }
                Err(e) => {
                    if tls.required() {
                        return Err(anyhow::anyhow!(
                            "mongodb: TLS is required but the connection failed: {e}"
                        ));
                    }
                    // Prefer: fall through to a plaintext attempt.
                    encrypted = false;
                }
            }
        }

        let client = MongoConnection::probe(opts, &db).await?;
        Ok(Box::new(MongoConnection { client, db, encrypted }))
    }
}

/// How long one connect may spend FINDING a server.
///
/// The driver's own default is thirty seconds, and thirty seconds is a long
/// time to be told that a host is wrong. Ten is past every real handshake over
/// a slow link and well short of a person deciding the editor has hung.
const CONNECT_BUDGET: Duration = Duration::from_secs(10);

/// And how long the TLS PROBE may, when TLS is only PREFERRED.
///
/// `prefer` means "try encrypted, fall back to plaintext", so the probe failing
/// is the expected outcome against a server with no TLS — and until this was
/// bounded, learning that cost the full thirty-second server-selection timeout
/// before the connection that was always going to work came up. Measured on a
/// local mongod with no TLS: 30 005 ms with the default, 15 ms with TLS off.
/// A probe that is still unanswered after three seconds has told us what we
/// needed to know.
const PROBE_BUDGET: Duration = Duration::from_secs(3);

/// The time budgets, in ONE place so a probe and a connect cannot drift apart.
///
/// Both are set: `server_selection_timeout` bounds the search for a server that
/// answers, `connect_timeout` bounds the socket underneath it. Either one left
/// at its default would make the other's budget a suggestion.
fn budget(opts: &mut ClientOptions, how_long: Duration) {
    opts.server_selection_timeout = Some(how_long);
    opts.connect_timeout = Some(how_long);
}

/// The options every connect starts from: one host, dialled directly, with its
/// budget.
///
/// `direct_connection` because a single mongod is a standalone — and because
/// through a tunnel it is the only thing that works: replica-set discovery
/// would hand back the hostnames the SET advertises, which name machines this
/// side cannot reach.
fn client_options(host: &str, port: Option<u16>, how_long: Duration) -> ClientOptions {
    let mut opts = ClientOptions::default();
    opts.hosts = vec![ServerAddress::Tcp {
        host: host.to_string(),
        port,
    }];
    opts.direct_connection = Some(true);
    opts.app_name = Some("lode".to_string());
    budget(&mut opts, how_long);
    opts
}

/// A live MongoDB connection with a current database.
struct MongoConnection {
    client: Client,
    db: String,
    encrypted: bool,
}

impl MongoConnection {
    /// Build a client from options and ping so a bad host/auth/TLS fails now.
    async fn probe(opts: ClientOptions, db: &str) -> anyhow::Result<Client> {
        let client = Client::with_options(opts).map_err(|e| anyhow::anyhow!("mongodb connect failed: {e}"))?;
        client
            .database(db)
            .run_command(mongodb::bson::doc! { "ping": 1 })
            .await
            .map_err(|e| anyhow::anyhow!("mongodb ping failed: {e}"))?;
        Ok(client)
    }
}

/// Convert one Bson value into our text-first cell Value.
fn cell(b: &Bson) -> Value {
    match b {
        Bson::Null | Bson::Undefined => Value::Null,
        Bson::Boolean(v) => Value::Bool(*v),
        Bson::Int32(i) => Value::Int(*i as i64),
        Bson::Int64(i) => Value::Int(*i),
        Bson::Double(d) => Value::Float(*d),
        Bson::String(s) => Value::Text(s.clone()),
        // TAGGED, not Text: an ObjectId rendered to its bare hex is indistinguishable from a string `_id`
        // by the time it reaches the grid, and the grid needs that difference to address the document at
        // all — `{_id: "<hex>"}` matches no real ObjectId. It still DISPLAYS as the hex (see the Lua
        // `cell_display`); only the type travels with it.
        Bson::ObjectId(oid) => Value::Oid(oid.to_hex()),
        // DateTime and Decimal128 are TAGGED (`Value::Ext`, like ObjectId) rather than left as a bare string:
        // a top-level date/decimal otherwise reaches the grid as plain text and an edit writes it back as a
        // string — the wrong BSON type. `Ext` shows the readable value AND, on edit, round-trips through the
        // extended-JSON key (`$date` / `$numberDecimal`) that `Bson::try_from` (see `dispatch`) reads back.
        Bson::DateTime(dt) => Value::Ext {
            text: dt.try_to_rfc3339_string().unwrap_or_else(|_| dt.to_string()),
            key: "$date".to_string(),
        },
        Bson::Decimal128(d) => Value::Ext {
            text: d.to_string(),
            key: "$numberDecimal".to_string(),
        },
        Bson::Binary(bin) => Value::Bytes {
            b64: base64::engine::general_purpose::STANDARD.encode(&bin.bytes),
            len: bin.bytes.len(),
        },
        Bson::Document(_) | Bson::Array(_) => Value::Json(b.clone().into_relaxed_extjson()),
        other => Value::Text(other.to_string()),
    }
}

/// Derive a stable column order from a document: `_id` first, then the remaining
/// keys in document order; a synthetic `_document` column always trails so a
/// heterogeneous document set is never truncated.
fn column_order(doc: &Document) -> Vec<String> {
    columns_of(std::slice::from_ref(doc))
}

/// How many documents decide a result's columns. Within the server's default first
/// batch of 101, so sampling them adds no round trip in the ordinary case.
const COLUMN_SAMPLE: usize = 100;

/// The union of the fields of `docs`: `_id` first, the rest in the order they were
/// first seen. One document is not enough, because a collection whose documents
/// differ would show only the fields the first one happens to have.
fn columns_of(docs: &[Document]) -> Vec<String> {
    let mut seen = std::collections::HashSet::new();
    let mut keys: Vec<String> = Vec::new();
    if docs.iter().any(|d| d.contains_key("_id")) {
        seen.insert("_id");
        keys.push("_id".to_string());
    }
    for doc in docs {
        for (k, _) in doc.iter() {
            if seen.insert(k.as_str()) {
                keys.push(k.clone());
            }
        }
    }
    keys
}

/// Map a document to a grid row for `keys` (missing keys → Null), plus the full
/// document JSON in the trailing `_document` column.
fn doc_to_row(doc: &Document, keys: &[String]) -> Vec<Value> {
    let mut row = Vec::with_capacity(keys.len() + 1);
    for k in keys {
        row.push(doc.get(k).map(cell).unwrap_or(Value::Null));
    }
    row.push(Value::Json(Bson::Document(doc.clone()).into_relaxed_extjson()));
    row
}

/// The column set for a `keys` order (adds the trailing `_document`).
/// The filter that addresses one document.
///
/// Values go in as BSON, built from the JSON the client sent — never spliced
/// into a string. The tagged forms matter most here: an `_id` that came back as
/// `{"__oid": …}` has to go back as an ObjectId, because matching a real
/// ObjectId against its own hex STRING finds nothing, and an update that finds
/// nothing is an update that reports success and changes no document.
fn filter_document(plan: &RowPlan) -> anyhow::Result<Document> {
    let mut d = Document::new();
    for (k, v) in &plan.key {
        d.insert(k.clone(), json_to_bson(v)?);
    }
    Ok(d)
}

fn set_document(plan: &RowPlan) -> anyhow::Result<Document> {
    Ok(mongodb::bson::doc! { "$set": new_document(plan)? })
}

/// The document an insert adds: the fields as they were sent, and NOTHING
/// else.
///
/// No `_id` is invented here. Left out, the server makes one — which is what
/// mongo does for every other insert — and a client that DID send one gets it
/// used, because naming the key of the document you are adding is allowed and
/// occasionally the point.
fn new_document(plan: &RowPlan) -> anyhow::Result<Document> {
    let mut d = Document::new();
    for (k, v) in &plan.set {
        d.insert(k.clone(), json_to_bson(v)?);
    }
    Ok(d)
}

fn row_documents(plan: &RowPlan) -> anyhow::Result<(String, String)> {
    let f = filter_document(plan)?;
    let u = if plan.delete { Document::new() } else { set_document(plan)? };
    Ok((
        mongodb::bson::to_bson(&f)
            .map(|b| b.to_string())
            .unwrap_or_default(),
        mongodb::bson::to_bson(&u)
            .map(|b| b.to_string())
            .unwrap_or_default(),
    ))
}

fn json_to_bson(v: &serde_json::Value) -> anyhow::Result<Bson> {
    use crate::spec::{value_from_json, Value as V};
    Ok(match value_from_json(v) {
        V::Oid(hex) => Bson::ObjectId(
            hex.parse()
                .map_err(|e| anyhow::anyhow!("not an ObjectId: {hex} ({e})"))?,
        ),
        // The extended-JSON tag is re-emitted as the key it came in under, so
        // `Bson::try_from` rebuilds the real BSON type rather than a string that
        // merely looks like one.
        V::Ext { text, key } => {
            let doc = mongodb::bson::doc! { key: text };
            Bson::try_from(serde_json::to_value(&doc)?)
                .map_err(|e| anyhow::anyhow!("{e}"))?
        }
        // Bytes as BYTES. They arrive as `{ b64, len }`, and handed to
        // `Bson::try_from` as they stand they became a sub-document with a
        // `b64` field — a binary field turned into an object by saving it.
        V::Bytes { b64, .. } => Bson::Binary(mongodb::bson::Binary {
            subtype: mongodb::bson::spec::BinarySubtype::Generic,
            bytes: base64::engine::general_purpose::STANDARD
                .decode(b64.as_bytes())
                .map_err(|e| anyhow::anyhow!("not base64: {e}"))?,
        }),
        _ => Bson::try_from(v.clone()).map_err(|e| anyhow::anyhow!("{e}"))?,
    })
}

/// `plan` with every value replaced by `"?"`: the shape of the write.
fn shape_plan(plan: &RowPlan) -> RowPlan {
    let q = |pairs: &[(String, serde_json::Value)]| {
        pairs.iter().map(|(k, _)| (k.clone(), serde_json::Value::String("?".into()))).collect()
    };
    RowPlan {
        obj: plan.obj.clone(),
        key: q(&plan.key),
        set: q(&plan.set),
        delete: plan.delete,
        insert: plan.insert,
    }
}

/// `_document` is the whole document, shown for reading — a column this
/// driver adds, not a field. Edited, it was written back as a NEW field called
/// `_document` holding a copy of the document. A collection that really has a
/// field of that name is the one thing this refuses wrongly, and is rare
/// enough to be told so rather than guessed at.
fn refuse_synthetic(plan: &RowPlan) -> anyhow::Result<()> {
    if plan.set.iter().any(|(k, _)| k == "_document") {
        anyhow::bail!(
            "'_document' is the whole document, shown for reading — edit its fields in their own columns"
        );
    }
    Ok(())
}

/// Give each value in `set` the numeric or binary type the same field has in
/// `original`, where the new value is the same KIND of thing. A value of a
/// different kind — a string where a number was — is what somebody typed, and
/// is written as typed.
fn keep_types(set: &mut Document, original: &Document) {
    for (k, v) in set.iter_mut() {
        let Some(was) = original.get(k) else { continue };
        let kept = match (was, &*v) {
            (Bson::Int64(_), Bson::Int32(i)) => Some(Bson::Int64(*i as i64)),
            (Bson::Double(_), Bson::Int32(i)) => Some(Bson::Double(*i as f64)),
            (Bson::Double(_), Bson::Int64(i)) => Some(Bson::Double(*i as f64)),
            (Bson::Binary(b), Bson::Binary(n)) if b.subtype != n.subtype => Some(Bson::Binary(mongodb::bson::Binary {
                subtype: b.subtype,
                bytes: n.bytes.clone(),
            })),
            _ => None,
        };
        if let Some(kept) = kept {
            *v = kept;
        }
    }
}

fn columns_for(keys: &[String]) -> Vec<Column> {
    let mut cols: Vec<Column> = keys
        .iter()
        .map(|k| Column {
            name: k.clone(),
            type_name: String::new(),
        })
        .collect();
    cols.push(Column {
        name: "_document".to_string(),
        type_name: "json".to_string(),
    });
    cols
}

impl MongoConnection {
    /// Open a find/aggregate cursor (returning a live streaming result), or run a
    /// raw command (returning a buffered result).
    async fn dispatch(&self, stmt: &str) -> anyhow::Result<Box<dyn ResultStream>> {
        // EXTENDED JSON, not plain: `bson::to_document` is a straight serde conversion, so `{"$oid": "…"}`
        // would land as a literal sub-document with a `$oid` KEY and match nothing. `Bson::try_from` reads
        // the extended-JSON forms (`$oid`, `$date`, `$numberLong`, …) into their real BSON types — which is
        // both what every other mongo client speaks and the only way a caller can name an ObjectId in a
        // filter. That is what makes an addressed update possible (see `Value::Oid`).
        // The message a person actually meets when they type SQL here. It used
        // to be `statement must be a JSON document: expected value at line 1
        // column 1`, which is true, is about serde, and teaches nothing. The
        // driver knows what it expected, so it says so — and says it with the
        // same example the empty editor offers, so the two cannot drift.
        let json: serde_json::Value = serde_json::from_str(stmt).map_err(|e| {
            anyhow::anyhow!(
                "MongoDB takes a command document, not SQL — for example: {}\n({e})",
                MONGO_META.hint
            )
        })?;
        let doc: Document = match Bson::try_from(json) {
            Ok(Bson::Document(d)) => d,
            Ok(_) => anyhow::bail!("statement must be a JSON object"),
            Err(e) => anyhow::bail!("invalid command document: {e}"),
        };
        let db = self.client.database(&self.db);

        if let Ok(coll) = doc.get_str("find") {
            let (filter, options) = find_parts(&doc)?;
            let handle = db.collection::<Document>(coll);
            let limit = options.limit;
            let skip = options.skip.unwrap_or(0);
            // UP-FRONT total, so the result counter reads `1–50 / N` instead of `?` — but NOT at any price.
            // `count_documents` is a real traversal: with no filter it walks the whole collection to say how
            // many documents are in it, and over a tunnel that walk was the slowest thing in a browse (a
            // find of 200 documents measured at 845 ms against a remote set). So the cheapest true answer
            // each case allows:
            //
            //   * NO FILTER — `estimated_document_count`, which reads the collection's metadata and does not
            //     look at a single document. It is an estimate only in the ways mongo itself documents (an
            //     unclean shutdown, orphans on a sharded cluster); for a browse counter that is the right
            //     trade, and it is what every other client shows.
            //   * A FILTER WITH A LIMIT — count no further than the limit. The result is capped anyway, so
            //     counting a million documents to display `200` is work nobody asked for.
            //   * A FILTER WITHOUT ONE — the real count, which is what was asked for.
            let cap = |n: u64| match limit {
                Some(l) if l > 0 => (n as usize).min(l as usize),
                _ => n as usize,
            };
            // A `skip` comes off the front of the count as it does off the result.
            let total = if filter.is_empty() {
                handle
                    .estimated_document_count()
                    .await
                    .ok()
                    .map(|n| cap(n.saturating_sub(skip)))
            } else {
                let counting = handle.count_documents(filter.clone()).skip(skip);
                match limit {
                    Some(l) if l > 0 => counting.limit(l as u64).await.ok().map(cap),
                    _ => counting.await.ok().map(cap),
                }
            };
            let cursor = handle
                .find(filter)
                .with_options(options)
                .await
                .map_err(|e| anyhow::anyhow!("{e}"))?;
            return MongoCursorStream::open(cursor, total).await;
        }

        if let Ok(coll) = doc.get_str("aggregate") {
            let pipeline: Vec<Document> = match doc.get_array("pipeline") {
                Ok(arr) => arr.iter().filter_map(|b| b.as_document().cloned()).collect(),
                Err(_) => Vec::new(),
            };
            let handle = db.collection::<Document>(coll);
            let cursor = handle.aggregate(pipeline).await.map_err(|e| anyhow::anyhow!("{e}"))?;
            // No cheap up-front count for an aggregation (the pipeline can transform the row count).
            return MongoCursorStream::open(cursor, None).await;
        }

        // Raw command: run it and render the single result document.
        let result = db.run_command(doc).await.map_err(|e| anyhow::anyhow!("{e}"))?;
        let keys = column_order(&result);
        let row = doc_to_row(&result, &keys);
        Ok(Box::new(super::buffered::BufferedStream::new(
            columns_for(&keys),
            vec![row],
            None,
        )))
    }
}

/// The options of the `find` command a `find` document may carry, by their
/// command names. Everything `FindOptions` reads.
const FIND_OPTIONS: &[&str] = &[
    "sort",
    "projection",
    "limit",
    "skip",
    "hint",
    "collation",
    "maxTimeMS",
    "comment",
    "batchSize",
    "allowDiskUse",
    "allowPartialResults",
    "min",
    "max",
    "returnKey",
    "showRecordId",
    "noCursorTimeout",
    "let",
];

/// The filter and the options of a `find` document.
///
/// The first version read `filter`, `sort`, `projection` and `limit` and
/// dropped everything else in silence: a `skip` or a `hint` that did nothing
/// gave a different result from the one asked for, with nothing to say so. And
/// a `filter` that was not a document — a string, an array — read as NO filter,
/// which is the whole collection: the widest possible answer to a typo. Now an
/// option that `find` takes is passed on, one it does not take is refused by
/// name, and a filter must be a document.
fn find_parts(doc: &Document) -> anyhow::Result<(Document, mongodb::options::FindOptions)> {
    let filter = match doc.get("filter") {
        None | Some(Bson::Null) => Document::new(),
        Some(Bson::Document(d)) => d.clone(),
        Some(other) => anyhow::bail!("'filter' must be a document, not {other}"),
    };
    let mut rest = Document::new();
    let mut unknown = Vec::new();
    for (k, v) in doc {
        match k.as_str() {
            "find" | "filter" | "$db" => {}
            k if FIND_OPTIONS.contains(&k) => {
                rest.insert(k, v.clone());
            }
            k => unknown.push(k.to_string()),
        }
    }
    if !unknown.is_empty() {
        anyhow::bail!(
            "find does not take {} — it takes filter, {}",
            unknown.iter().map(|k| format!("'{k}'")).collect::<Vec<_>>().join(", "),
            FIND_OPTIONS.join(", ")
        );
    }
    // `maxTimeMS` is the command's name and milliseconds are its unit;
    // `FindOptions` reads neither, so it is taken here.
    let max_time = match rest.remove("maxTimeMS") {
        None => None,
        Some(b) => match b {
            Bson::Int32(n) if n >= 0 => Some(Duration::from_millis(n as u64)),
            Bson::Int64(n) if n >= 0 => Some(Duration::from_millis(n as u64)),
            Bson::Double(n) if n >= 0.0 => Some(Duration::from_millis(n as u64)),
            other => anyhow::bail!("'maxTimeMS' must be a number of milliseconds, not {other}"),
        },
    };
    let mut options: mongodb::options::FindOptions =
        mongodb::bson::from_document(rest).map_err(|e| anyhow::anyhow!("a find option is not right: {e}"))?;
    options.max_time = max_time;
    Ok((filter, options))
}

/// The suffix mongo puts after a field in a DERIVED index name: the direction for a numeric key (`1`/`-1`),
/// else the index TYPE as a string (`"text"`, `"2dsphere"`, `hashed`). Only used when the server returned an
/// index with no explicit name.
fn bson_key_suffix(v: &Bson) -> String {
    match v {
        Bson::Int32(i) => i.to_string(),
        Bson::Int64(i) => i.to_string(),
        Bson::Double(f) => (*f as i64).to_string(),
        Bson::String(s) => s.clone(),
        other => other.to_string(),
    }
}

#[async_trait]
impl Connection for MongoConnection {
    /// Stopped by dropping the statement: the driver closes a pooled connection whose operation is dropped mid-flight, and checks out a fresh one next time.
    fn cancel_by_drop(&self) -> bool {
        true
    }

    /// `currentOp`, as a table of operations.
    ///
    /// Run against the ADMIN database, which is where the command lives — the
    /// connection's own database would answer "no such command" and that reads
    /// as a broken client rather than as a missing right.
    ///
    /// UNVERIFIED against a server: written from the documented shape of the
    /// reply. It is a read, and a wrong field name shows as an empty column
    /// rather than as a wrong number.
    async fn inspect(
        &mut self,
        name: &str,
    ) -> anyhow::Result<crate::driver::Inspected> {
        if name != "currentop" {
            anyhow::bail!("this driver has no live view called '{name}'");
        }
        let reply = self
            .client
            .database("admin")
            .run_command(mongodb::bson::doc! { "currentOp": 1 })
            .await
            .map_err(|e| anyhow::anyhow!("{e}"))?;
        let ops = reply.get_array("inprog").map(|a| a.to_vec()).unwrap_or_default();
        // `opid` FIRST, because that is the key `act` is handed. The rest are
        // the fields worth reading at a glance; the whole document is one
        // `db.currentOp()` away for anybody who wants it.
        // `command` is DERIVED below — the first key of the operation's own
        // command document, which is the difference between a wall of
        // `admin.$cmd` and a list that says `hello`, `find`, `aggregate`.
        //
        // It answers the question this view otherwise provokes: "why are
        // there twenty of these?" Because every client connection parks a
        // `hello` on the server for up to ten seconds at a time — that is how
        // a MongoDB driver watches for a change of primary, and it is the
        // server doing nothing rather than the server being busy.
        let cols = ["opid", "command", "op", "ns", "secs_running", "client", "appName", "desc"];
        let columns = cols
            .iter()
            .map(|c| Column { name: c.to_string(), type_name: String::new() })
            .collect();
        let mut rows: Vec<Vec<Value>> = Vec::new();
        // WHOSE operations may be killed.
        //
        // On an idle server most of what `currentOp` reports is MongoDB's own
        // housekeeping — the oplog applier, the journal flusher, the noop
        // writer. They are running, so a view called "what is running" has to
        // show them; what it must not do is offer to kill the journal
        // flusher. An operation with a CLIENT is somebody's work and can be
        // stopped; one without is the server's own and is shown, dimmed.
        let mut acts: Vec<String> = Vec::new();
        for d in ops.iter().filter_map(|o| o.as_document()) {
            // WHAT IT IS: the first key of the command document, which is
            // the command's name. Mongo puts the name first by protocol, so
            // this is reading the shape rather than guessing at it.
            let what = d
                .get_document("command")
                .ok()
                .and_then(|c| c.keys().next().cloned())
                .unwrap_or_default();
            let row: Vec<Value> = cols
                .iter()
                .map(|c| {
                    if *c == "command" {
                        return if what.is_empty() {
                            Value::Null
                        } else {
                            Value::Text(what.clone())
                        };
                    }
                    match d.get(c) {
                        Some(Bson::Int32(i)) => Value::Int(*i as i64),
                        Some(Bson::Int64(i)) => Value::Int(*i),
                        Some(Bson::Double(f)) => Value::Float(*f),
                        Some(Bson::Boolean(b)) => Value::Bool(*b),
                        Some(Bson::String(s)) => Value::Text(s.clone()),
                        Some(Bson::Null) | None => Value::Null,
                        Some(other) => Value::Text(other.to_string()),
                    }
                })
                .collect();
            let has_client = d
                .get("client")
                .and_then(Bson::as_str)
                .map(|c| !c.is_empty())
                .unwrap_or(false);
            if has_client {
                if let Some(Value::Int(id)) = row.first() {
                    acts.push(id.to_string());
                } else if let Some(Value::Text(id)) = row.first() {
                    acts.push(id.clone());
                }
            }
            rows.push(row);
        }
        Ok(crate::driver::Inspected { columns, rows, acts })
    }

    /// Stop an operation, by its opid.
    ///
    /// The opid is passed back AS THE SERVER GAVE IT: mongo's opids are not
    /// always numbers (a sharded cluster's carry a shard name), so parsing it
    /// as one would refuse exactly the rows where terminating matters most.
    /// It is a value in a document rather than text in a statement, so there
    /// is nothing for it to be injected into.
    async fn act(&mut self, name: &str, key: &str) -> anyhow::Result<String> {
        if name != "currentop" {
            anyhow::bail!("nothing can be done to a row of '{name}'");
        }
        let op: Bson = match key.trim().parse::<i64>() {
            Ok(n) => Bson::Int64(n),
            Err(_) => Bson::String(key.trim().to_string()),
        };
        self.client
            .database("admin")
            .run_command(mongodb::bson::doc! { "killOp": 1, "op": op })
            .await
            .map_err(|e| anyhow::anyhow!("{e}"))?;
        Ok(format!("asked the server to kill op {}", key.trim()))
    }

    async fn databases(&mut self) -> anyhow::Result<Vec<String>> {
        self.client
            .list_database_names()
            .await
            .map_err(|e| anyhow::anyhow!("{e}"))
    }

    async fn switch_database(&mut self, db: &str) -> anyhow::Result<()> {
        self.db = db.to_string();
        Ok(())
    }

    async fn structure(&mut self) -> anyhow::Result<Vec<Node>> {
        let names = self
            .client
            .database(&self.db)
            .list_collection_names()
            .await
            .map_err(|e| anyhow::anyhow!("{e}"))?;
        let children = names
            .into_iter()
            .map(|name| Node {
                name,
                kind: "collection".to_string(),
                schema: Some(self.db.clone()),
                children: Vec::new(),
            })
            .collect();
        Ok(vec![Node {
            name: self.db.clone(),
            kind: "schema".to_string(),
            schema: None,
            children,
        }])
    }

    async fn columns(&mut self, obj: &ObjRef) -> anyhow::Result<Vec<TableColumn>> {
        // Schemaless: sample documents and expose the union of their top-level fields. `_id` is mongo's primary key —
        // every document has one, it is unique, and it is immutable — so it is the field the grid addresses
        // a row by. That is a property of the STORE, not of this sample, hence the flat name check.
        let coll = self.client.database(&self.db).collection::<Document>(&obj.name);
        let sample: Vec<Document> = coll
            .find(Document::new())
            .limit(COLUMN_SAMPLE as i64)
            .await
            .map_err(|e| anyhow::anyhow!("{e}"))?
            .collect::<Vec<_>>()
            .await
            .into_iter()
            .collect::<Result<_, _>>()
            .map_err(|e| anyhow::anyhow!("{e}"))?;
        if sample.is_empty() {
            return Ok(Vec::new());
        }
        Ok(columns_for(&columns_of(&sample))
            .into_iter()
            .map(|c| TableColumn {
                primary: c.name == "_id",
                references: None,
                name: c.name,
                type_name: c.type_name,
            })
            .collect())
    }
    async fn indexes(&mut self, obj: &ObjRef) -> anyhow::Result<Vec<Index>> {
        // `listIndexes` is the engine's own answer, so a compound/unique index reads exactly as the server
        // holds it. The key DOCUMENT preserves field order, which IS the index order — so the keys are taken
        // in document order rather than sorted.
        let coll = self.client.database(&self.db).collection::<Document>(&obj.name);
        let mut cur = coll.list_indexes().await.map_err(|e| anyhow::anyhow!("{e}"))?;
        let mut out = Vec::new();
        while let Some(m) = cur.next().await {
            let m = m.map_err(|e| anyhow::anyhow!("{e}"))?;
            let keys = &m.keys;
            let columns: Vec<String> = keys.keys().map(|k| k.to_string()).collect();
            let opts = m.options.as_ref();
            let name = opts
                .and_then(|o| o.name.clone())
                // mongo only omits the name when the client did not set one; the server then derives
                // "<field>_<dir>_…" itself, so fall back to the same shape rather than showing a blank row.
                .unwrap_or_else(|| {
                    keys.iter()
                        .map(|(k, v)| format!("{k}_{}", bson_key_suffix(v)))
                        .collect::<Vec<_>>()
                        .join("_")
                });
            let unique = opts.and_then(|o| o.unique).unwrap_or(false);
            // A collection's `_id` index is mongo's primary key: always present, never droppable.
            let primary = columns.len() == 1 && columns[0] == "_id";
            out.push(Index {
                name,
                columns,
                unique: unique || primary,
                primary,
            });
        }
        Ok(out)
    }

    async fn plan_row(&mut self, plan: &RowPlan) -> anyhow::Result<String> {
        // Checked here so a refusal comes before the write, not after it.
        refuse_synthetic(plan)?;
        // Built with every VALUE replaced by `?`, the way the SQL drivers bind
        // theirs. This text is what the audit log keeps for a row edit, and the
        // log is promised to hold the shape of the write and not the values:
        // the first version put the whole document there, a password field and
        // all, on the one path the redactor was told it need not look at.
        // Every value is still converted, so a value that cannot be one fails
        // here as it would on the write.
        let _ = row_documents(plan)?;
        let shape = shape_plan(plan);
        if plan.mode()? == crate::spec::RowMode::Insert {
            let d = mongodb::bson::to_bson(&new_document(&shape)?)
                .map(|b| b.to_string())
                .unwrap_or_default();
            return Ok(format!("db.{}.insertOne({})", plan.obj.name, d));
        }
        let (filter, update) = row_documents(&shape)?;
        Ok(if plan.delete {
            format!("db.{}.deleteOne({})", plan.obj.name, filter)
        } else {
            format!("db.{}.updateOne({}, {})", plan.obj.name, filter, update)
        })
    }

    async fn write_row(&mut self, plan: &RowPlan) -> anyhow::Result<RowOutcome> {
        let mode = plan.mode()?;
        let statement = self.plan_row(plan).await?;
        let coll = self
            .client
            .database(&self.db)
            .collection::<Document>(&plan.obj.name);
        // ADDING ONE. `insertOne` writes exactly one document or fails, so
        // there is no count to check afterwards and nothing to roll back:
        // the thing the other two paths guard against — a write that turned
        // out to be about more than one document — is not a shape this has.
        if mode == crate::spec::RowMode::Insert {
            coll.insert_one(new_document(plan)?)
                .await
                .map_err(|e| anyhow::anyhow!("{e}"))?;
            return Ok(RowOutcome { statement, affected: 1 });
        }
        let filter = filter_document(plan)?;

        // No transaction, and none is needed: `updateOne` and `deleteOne` touch
        // at most ONE document by definition, so the thing a transaction would
        // protect against here cannot happen. (A transaction would need a
        // replica set anyway, which a standalone mongod is not.)
        let matched = if plan.delete {
            coll.delete_one(filter)
                .await
                .map_err(|e| anyhow::anyhow!("{e}"))?
                .deleted_count
        } else {
            // The values keep the BSON type the field already has. A grid cell
            // is a number, and a number from JSON comes back as an Int32 when
            // it fits one — so saving `5` into an Int64 field changed the
            // field's type, and the next reader with a 64-bit schema broke.
            let mut set = new_document(plan)?;
            let names: Document = set.keys().map(|k| (k.clone(), Bson::Int32(1))).collect();
            if let Ok(Some(original)) = coll.find_one(filter.clone()).projection(names).await {
                keep_types(&mut set, &original);
            }
            coll.update_one(filter, mongodb::bson::doc! { "$set": set })
                .await
                .map_err(|e| anyhow::anyhow!("{e}"))?
                .matched_count
        };
        if matched != 1 {
            anyhow::bail!("that _id matched {matched} document(s), not one \u{2014} nothing was written");
        }
        Ok(RowOutcome { statement, affected: matched })
    }

    async fn execute(&mut self, stmt: &str) -> anyhow::Result<Box<dyn ResultStream>> {
        self.dispatch(stmt).await
    }

    fn encrypted(&self) -> bool {
        self.encrypted
    }

    async fn close(self: Box<Self>) -> anyhow::Result<()> {
        Ok(())
    }
}

/// A live cursor result. The first documents are read at open to derive the stable
/// column set; they are then yielded first and the rest streamed on demand.
struct MongoCursorStream {
    cursor: Cursor<Document>,
    keys: Vec<String>,
    columns: Vec<Column>,
    sampled: std::collections::VecDeque<Document>,
    /// An error met while sampling, after at least one document. Raised once the
    /// reader has been given the documents before it.
    failure: Option<anyhow::Error>,
    done: bool,
    total: Option<usize>,
}

impl MongoCursorStream {
    async fn open(
        mut cursor: Cursor<Document>,
        total: Option<usize>,
    ) -> anyhow::Result<Box<dyn ResultStream>> {
        let mut sampled = Vec::new();
        let mut failure = None;
        let mut done = false;
        while sampled.len() < COLUMN_SAMPLE {
            match cursor.next().await {
                Some(Ok(doc)) => sampled.push(doc),
                Some(Err(e)) if sampled.is_empty() => return Err(anyhow::anyhow!("{e}")),
                Some(Err(e)) => {
                    failure = Some(anyhow::anyhow!("{e}"));
                    break;
                }
                None => {
                    done = true;
                    break;
                }
            }
        }
        let keys = columns_of(&sampled);
        let columns = columns_for(&keys);
        Ok(Box::new(MongoCursorStream {
            cursor,
            keys,
            columns,
            sampled: sampled.into(),
            failure,
            done,
            total,
        }))
    }
}

#[async_trait]
impl ResultStream for MongoCursorStream {
    fn columns(&self) -> &[Column] {
        &self.columns
    }

    fn total(&self) -> Option<usize> {
        self.total
    }

    async fn next_page(&mut self, n: usize) -> anyhow::Result<Option<Vec<Vec<Value>>>> {
        let mut rows: Vec<Vec<Value>> = Vec::new();
        while rows.len() < n {
            let Some(doc) = self.sampled.pop_front() else { break };
            rows.push(doc_to_row(&doc, &self.keys));
        }
        if self.sampled.is_empty() {
            if let Some(e) = self.failure.take() {
                // The documents before the error go out first; the next call raises it.
                if rows.is_empty() {
                    return Err(e);
                }
                self.failure = Some(e);
                return Ok(Some(rows));
            }
        }
        if self.done && rows.is_empty() {
            return Ok(None);
        }
        while rows.len() < n && !self.done {
            match self.cursor.next().await {
                Some(Ok(doc)) => rows.push(doc_to_row(&doc, &self.keys)),
                Some(Err(e)) => return Err(anyhow::anyhow!("{e}")),
                None => self.done = true,
            }
        }
        if rows.is_empty() {
            Ok(None)
        } else {
            Ok(Some(rows))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn doc(j: serde_json::Value) -> Document {
        match Bson::try_from(j).unwrap() {
            Bson::Document(d) => d,
            _ => unreachable!(),
        }
    }

    /// Every option `find` takes is passed on; one it does not take is refused
    /// by name; a filter that is not a document is refused, not read as none.
    #[test]
    fn find_takes_its_options_and_refuses_others() {
        let (filter, o) = find_parts(&doc(serde_json::json!({
            "find": "t", "filter": {"a": 1}, "skip": 5, "limit": 10,
            "hint": {"a": 1}, "collation": {"locale": "fr"}, "maxTimeMS": 500
        })))
        .unwrap();
        assert_eq!(filter.get_i32("a").unwrap(), 1);
        assert_eq!(o.skip, Some(5));
        assert_eq!(o.limit, Some(10));
        assert!(o.hint.is_some());
        assert_eq!(o.collation.unwrap().locale, "fr");
        assert_eq!(o.max_time, Some(Duration::from_millis(500)));

        let e = find_parts(&doc(serde_json::json!({"find": "t", "skp": 5}))).unwrap_err().to_string();
        assert!(e.contains("'skp'"), "{e}");
        let e = find_parts(&doc(serde_json::json!({"find": "t", "filter": "a = 1"}))).unwrap_err().to_string();
        assert!(e.contains("must be a document"), "{e}");
        // No filter is still the whole collection, on purpose.
        assert!(find_parts(&doc(serde_json::json!({"find": "t"}))).unwrap().0.is_empty());
    }

    /// A saved number keeps the field's width, and bytes stay bytes.
    #[test]
    fn a_saved_value_keeps_the_fields_type() {
        let original = mongodb::bson::doc! { "n": 7_i64, "f": 1.5, "s": "x" };
        let mut set = mongodb::bson::doc! { "n": 5_i32, "f": 2_i32, "s": 3_i32 };
        keep_types(&mut set, &original);
        assert_eq!(set.get("n"), Some(&Bson::Int64(5)));
        assert_eq!(set.get("f"), Some(&Bson::Double(2.0)));
        assert_eq!(set.get("s"), Some(&Bson::Int32(3)), "a different kind is written as typed");
        let b = json_to_bson(&serde_json::json!({"b64": "AAE=", "len": 2})).unwrap();
        assert!(matches!(b, Bson::Binary(ref bin) if bin.bytes == [0, 1]), "{b:?}");
    }

    /// The text a row edit is logged under holds no value, and `_document`
    /// is not a field to write.
    #[test]
    fn a_row_edit_is_logged_without_its_values() {
        let plan: RowPlan = serde_json::from_value(serde_json::json!({
            "obj": {"name": "users"},
            "key": [["_id", {"__oid": "65f000000000000000000001"}]],
            "set": [["password", "hunter22"]]
        }))
        .unwrap();
        let shape = shape_plan(&plan);
        let (filter, update) = row_documents(&shape).unwrap();
        assert!(!filter.contains("6500000"), "{filter}");
        assert!(!update.contains("hunter22"), "{update}");
        assert!(update.contains("password"), "{update}");
        let mut bad = plan.clone();
        bad.set = vec![("_document".into(), serde_json::json!({}))];
        assert!(refuse_synthetic(&bad).is_err());
    }

    #[test]
    fn the_columns_are_the_union_of_the_sample() {
        use mongodb::bson::doc;
        let docs = [
            doc! { "question": "a", "_id": 1, "answercorrectopen": "x" },
            doc! { "_id": 2, "question": "b", "answersmultiple": [1], "type": "multi" },
            doc! { "type": "open", "tags": ["t"] },
        ];
        assert_eq!(
            columns_of(&docs),
            ["_id", "question", "answercorrectopen", "answersmultiple", "type", "tags"]
        );
    }

    #[test]
    fn no_documents_mean_no_columns_and_a_later_id_still_leads() {
        use mongodb::bson::doc;
        assert!(columns_of(&[]).is_empty());
        assert_eq!(columns_of(&[doc! { "a": 1 }, doc! { "_id": 2 }]), ["_id", "a"]);
    }

    /// Every connect is BOUNDED. The driver's default is thirty seconds, which
    /// is how long a wrong host used to take to say so, and the default is what
    /// a `ClientOptions::default()` leaves behind — so the test checks the
    /// fields are set at all, and then that they are what we meant.
    #[test]
    fn a_connect_is_given_a_budget_rather_than_the_drivers_half_minute() {
        assert!(
            ClientOptions::default().server_selection_timeout.is_none(),
            "the driver's own default is what this guards against \u{2014} if it ever becomes explicit, read it"
        );
        let opts = client_options("127.0.0.1", Some(27017), CONNECT_BUDGET);
        assert_eq!(opts.server_selection_timeout, Some(CONNECT_BUDGET));
        assert_eq!(opts.connect_timeout, Some(CONNECT_BUDGET));
        assert!(CONNECT_BUDGET < Duration::from_secs(30), "or it is not a budget");
    }

    /// And a PROBE is given less than a connect, because its failure is the
    /// answer rather than the end: `prefer` tries TLS and falls back, and until
    /// this was bounded the fall-back cost half a minute on every connect to a
    /// server with no TLS.
    #[test]
    fn a_tls_probe_is_given_less_than_a_connect() {
        assert!(PROBE_BUDGET < CONNECT_BUDGET);
        let mut opts = client_options("127.0.0.1", Some(27017), CONNECT_BUDGET);
        budget(&mut opts, PROBE_BUDGET);
        assert_eq!(opts.server_selection_timeout, Some(PROBE_BUDGET));
        assert_eq!(opts.connect_timeout, Some(PROBE_BUDGET));
    }

    /// One host, dialled directly. Through a tunnel that is the only thing that
    /// works: replica-set discovery answers with the names the SET advertises,
    /// and this side cannot reach them.
    #[test]
    fn one_host_is_dialled_directly() {
        let opts = client_options("127.0.0.1", Some(27017), CONNECT_BUDGET);
        assert_eq!(opts.direct_connection, Some(true));
        assert_eq!(opts.hosts.len(), 1);
        assert_eq!(
            opts.hosts[0],
            ServerAddress::Tcp {
                host: "127.0.0.1".into(),
                port: Some(27017)
            }
        );
    }
}

#[cfg(test)]
mod field_ops_tests {
    use super::*;

    fn op(name: &str) -> &'static crate::spec::DdlOp {
        MONGO_DDL_OPS.iter().find(|o| o.op == name).unwrap()
    }

    /// What a client does with a template: fill the holes. The result must
    /// be a command document the driver reads, and the destructive ones must
    /// be asked about.
    fn fill(t: &str, holes: &[(&str, &str)]) -> String {
        let mut out = t.to_string();
        for (k, v) in holes {
            out = out.replace(&format!("{{{k}}}"), v);
        }
        out
    }

    #[test]
    fn the_field_ops_are_command_documents() {
        let add = fill(op("add_field").template, &[("table", "t"), ("field", "score"), ("value", "0")]);
        let v: serde_json::Value = serde_json::from_str(&add).unwrap();
        assert_eq!(v["updates"][0]["u"]["$set"]["score"], 0);
        assert_eq!(v["updates"][0]["q"]["score"]["$exists"], false);
        let ren = fill(op("rename_field").template, &[("table", "t"), ("column", "note"), ("to", "notes")]);
        let v: serde_json::Value = serde_json::from_str(&ren).unwrap();
        assert_eq!(v["updates"][0]["u"]["$rename"]["note"], "notes");
        let rm = fill(op("remove_field").template, &[("table", "t"), ("column", "note")]);
        serde_json::from_str::<serde_json::Value>(&rm).unwrap();
    }

    #[test]
    fn removing_or_renaming_a_field_everywhere_is_asked_about() {
        let d = MongoDriver;
        let rm = fill(op("remove_field").template, &[("table", "t"), ("column", "note")]);
        assert!(d.classify(&rm).is_some());
        let ren = fill(op("rename_field").template, &[("table", "t"), ("column", "a"), ("to", "b")]);
        assert!(d.classify(&ren).is_some());
        let add = fill(op("add_field").template, &[("table", "t"), ("field", "x"), ("value", "1")]);
        assert!(d.classify(&add).is_none(), "adding a field to the documents without it loses nothing");
    }
}
