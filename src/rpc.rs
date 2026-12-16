// lode/rpc: the transport — newline-delimited JSON on stdio.
//
// One JSON object per line. The Lua side sends REQUESTS; the daemon sends a
// RESPONSE per request (correlated by `id`) plus unsolicited NOTIFICATIONS
// (no id) for query state and logs. This is a minimal, OURS-only protocol (the
// only clients are ours), so it stays deliberately small rather than full
// JSON-RPC 2.0 envelope machinery.
//
//   request       {"id":N,"method":"…","params":{…}}
//   response ok   {"id":N,"ok":true,"result":{…}}
//   response err  {"id":N,"ok":false,"error":"…"}
//   notification  {"method":"…","params":{…}}

use serde::Deserialize;
use serde_json::json;

/// The protocol version. A client accepts any engine reporting `proto >=` its
/// own minimum (the lvim-fuzzy ABI-min discipline applied to the RPC protocol),
/// so a newer engine stays compatible with an older client as long as this only
/// grows ADDITIVELY.
///
/// 1 — the original set: `rpc.hello`, `conn.*`, `schema.*`, `query.*`.
/// 2 — added the `store.*` family: the saved connections, saved queries and
///     history that used to live inside the client, moved into the engine so
///     two clients share one set. Nothing from 1 changed shape, so a client
///     written against 1 keeps working against a 2 engine.
/// 3 — added `hint`, `browse` and `browse_by_kind` to each `DriverMeta`, so a
///     client can show an empty editor the right LANGUAGE and turn a click on a
///     table into a statement that engine understands. A client that does not
///     read them is unaffected; one that does falls back where they are absent.
/// 4 — added `query.classify`: ask the ENGINE whether a statement is
///     destructive and why, before running it. A client cannot decide this —
///     what DROP means, whether an empty mongo filter deletes everything, and
///     whether FLUSHALL is a word are facts about the language.
/// 5 — added `row.write` and `DriverMeta.caps.edit`: change or remove ONE row
///     by its key. The client sends VALUES, never SQL, and the engine refuses
///     to write at all unless the key is exactly the object's identifying key
///     and the caller passed `confirm` — so a client that forgets to ask
///     cannot write anyway. Additive: an older client never calls it, and a
///     newer client against an older engine sees `edit: false` and offers
///     nothing.
/// 6 — added `instance.metrics` with `caps.metrics`, and `store.charts.*`.
///     The metrics are each driver asking its OWN system views, because what a
///     server will say about itself and what it calls it differ completely
///     between engines. The charts are in the engine's store rather than a
///     client's file, for the same reason saved queries are: a chart somebody
///     made is something they will want from the editor too. Additive — the
///     store's schema version is unchanged for the tables the Lua side knows.
/// 7 — added the AUDIT LOG: `store.audit.list`, and an optional `name` on a
///     ConnSpec so a record can say WHICH connection a statement ran on in the
///     word a person would search for. The log is written by the engine on the
///     paths that change data and on connect/disconnect, so a client cannot
///     leave itself out of it, and there is no method to delete from it. Each
///     row carries a fingerprint of the statement's shape and the statement
///     itself with the credential grammars redacted; `LODE_AUDIT_STATEMENTS`
///     turns the statement column down to the shape alone, or off. Additive: a
///     client that does not send `name` gets rows that name the driver and
///     leave the name empty, and a client that never asks for the log is
///     unaffected — the log is still written.
/// 8 — added DASHBOARDS: `store.dashboards.{list,get,save,remove}`, and
///     `DriverMeta.time_filter`. A dashboard is an arrangement of saved charts
///     on a grid of 12 columns, with dividers, text, and one time range they
///     all answer to; it lives in the engine's store for the same reason saved
///     charts do. Its tiles reference a chart BY NAME — an index would move the
///     moment a chart was renamed and the board would go on drawing the wrong
///     one under the old heading. The engine REFUSES a board whose tile names a
///     chart that does not exist, runs past the twelfth column, has no size, or
///     overlaps another, and a time range whose ends are not timestamps or that
///     runs backwards. `time_filter` is how each engine spells a time window,
///     as a template over `{col}`, `{from}` and `{to}`; empty where there is no
///     such thing (Redis). Additive: a client that never asks for a dashboard
///     is unaffected, and an older client simply sees a field it ignores.
/// 9 — added PROFILES and PROXIES: `store.profiles.{list,get,save,remove}`,
///     `ConnSpec.{tunnel_profile, proxy, proxy_profile}`, and a `proxy` stage
///     for `conn.test`. A profile is a reusable piece of network, by name — a
///     bastion is one machine and twenty connections go through it, and written
///     into twenty specs, rotating its key means editing twenty of them. A
///     connection that names a profile which is missing FAILS; it never falls
///     back to a direct link, because a connection whose author asked for a
///     bastion and got a direct link is the one outcome that must not happen.
///     A proxy (SOCKS5 or HTTP CONNECT) sits UNDER everything: the database's
///     dial and the SSH server's dial both go through it, since a proxy that is
///     sometimes bypassed is not a rule. Additive.
/// 10 — added HOOKS and SCRIPTS: `store.scripts.{list,save,remove}`,
///      `script.run`, `script.cancel`, `ConnSpec.hooks`, and the
///      `script.output` / `script.state` notifications. A hook is the person's
///      own code run at one of four moments; a PreConnect hook that fails STOPS
///      the connection, which is the only reason to have one before rather than
///      after, and the other three cannot undo what they come after. Every hook
///      and every script is in the audit log, worked or not. The environment a
///      child gets carries CONTEXT and never a credential — a child's
///      environment is readable from `ps` and `/proc`. Lua runs through the
///      interpreter rather than embedded: `mlua` is not in this lock file and
///      cannot be fetched here, and the difference (no sandbox, no API onto the
///      open connection) is real. Additive.
/// 11 — added ACCESS PROVIDERS: `access.{list,test,import}` and a third profile
///      kind, `access`. The engine reads `~/.aws/config` and
///      `~/.aws/credentials` and offers what it finds, saying of each entry what
///      KIND it is and whether it can actually be used — so a client shows the
///      whole list and marks the ones that will not work, rather than offering
///      eight of which three fail only when picked. Static keys, session tokens,
///      `credential_process` and `source_profile` chains resolve; SSO and
///      AssumeRole are REFUSED by name with what would have to happen instead,
///      because they need to talk to AWS and this engine does not. An import
///      stores the profile's NAME, never its key: the credential stays where
///      the AWS tools rotate it. Additive.
/// 12 — added the MCP SERVER and the APPROVAL QUEUE: `loded --mcp` speaks the
///      Model Context Protocol on stdio, and `approvals.{list,decide}` is the
///      human half. It is the SAME engine — same drivers, same store, same
///      `classify`, same connection policy, same audit log — and what differs
///      only ever restricts: a ROLE (`reader` by default) that cannot grant
///      what a connection refuses, `Policy::Open` read as `Confirm` because
///      "unrestricted" is a decision a person made about themselves, and an
///      agent that CANNOT confirm. A statement `classify` names is not run: it
///      is filed for a person, who answers in their own client. An approval is
///      spent on one statement, and a denial STANDS — otherwise "no" would mean
///      "not this second". Additive.
/// 13 — added EXTERNAL DRIVERS: a program that speaks a small protocol on its
///      stdio becomes a driver. It is registered as a `driver` profile holding
///      a command line, asked to describe itself once at startup, and then
///      appears in `rpc.hello` like any other — its own fields, its own hint,
///      its own form. `hello` also carries `external`: what became of each
///      registered program, so one that failed to describe itself has a reason
///      attached rather than being quietly absent.
///
///      It is believed about SHAPE and not about SAFETY. `classify` and
///      `writes` stay the engine's: a child can make nothing safe, cannot claim
///      `edit` (a promise about binding values that the engine cannot check),
///      cannot take a built-in driver's name, and is not handed the
///      credentials. Additive.
///
/// **14** — `store.profiles.users`: which connections point at a profile, asked
///      WITHOUT removing it. `store.profiles.remove` has always returned the
///      same list, but only once the profile was gone, which makes it a report
///      of damage rather than a warning. A client that wanted to ask first had
///      no way to. Additive: nothing else changed, and a client that does not
///      call it behaves exactly as before.
/// **15** — `store.connections.rename {from, to}` → `{renamed, moved: {queries,
///      charts, dashboards, scripts}}`. A rename used to be the client's own
///      save-under-the-new-name plus remove-the-old, and everything scoped to
///      the connection's NAME — saved queries, charts, dashboards, scripts —
///      stayed behind pointing at a name nothing answered to. One call, one
///      transaction. The audit is deliberately not rewritten: it records what
///      happened under the name in use at the time. Refuses a name already
///      taken, because `save` overwrites by name and would eat the other
///      connection. Additive: a client that does not call it behaves as before.
/// **16** — `store.connections.save` takes an optional `group`, and every
///      connection row carries one. A folder is where a client FILES a
///      connection, and it belongs in the shared store rather than in a
///      client's own file: two clients filing one connection in two places is
///      two answers to a question that has one.
///
///      `group` has THREE states, and all three are needed. Absent leaves the
///      folder alone, `null` takes the connection out of one, and a name files
///      it there. Without the first, a save from a client that knows nothing
///      about folders — an older build, or the Neovim client — would empty the
///      folder as a side effect of saving a password. Additive: a client that
///      never sends it behaves exactly as before, and one that never reads the
///      field sees a flat list.
/// 17. `vault.put {name, value}` stores a secret in the lvim-keyring wallet,
///     so a password typed into a form can be moved out of the store instead
///     of being kept in it. The value travels the engine's stdin pipe, which
///     is the same path a literal credential already takes on `conn.connect`;
///     it is never written to the store, the audit log or an error message.
/// 18. Every result `Column` carries `kind`: what its values ARE, as opposed
///     to what its driver calls them — `timestamp`, `integer`, `float`,
///     `text`, `bool`, `json`, `binary` or `unknown`. Eighteen drivers have
///     eighteen vocabularies for the same eight ideas, and a client deciding
///     whether a column can go on a time axis should not have to learn
///     `int8`, `BIGINT`, `Int64` and `NUMBER(38,0)`. Derived in ONE table from
///     the type name rather than filled in by each driver, so there is one
///     answer rather than eighteen; a driver that declares no type says
///     `unknown` rather than guessing. Additive — a client that ignores it
///     behaves exactly as before.
/// 19. `store.charts.save` takes `kind` and every chart row carries it: how
///     the chart is DRAWN — bars, line, area, scatter, pie. The words are the
///     client's and the engine neither draws nor interprets them, so a newer
///     client can save a kind this engine never heard of. Additive: a client
///     that sends none keeps the empty string, which means "the client's
///     default".
/// 20. Live views of a server. `DriverMeta.inspectors` declares them —
///     `pg_stat_activity`, `SHOW PROCESSLIST`, `currentOp`, `CLIENT LIST` —
///     `instance.inspect {conn_id, name}` returns one as `{columns, rows}`,
///     and `instance.action {conn_id, name, key, confirm}` acts on a row.
///     Declared per driver rather than guessed at, because the four
///     catalogues have nothing in common; empty where an engine has nothing
///     to show. The action is two-step like `row.write` and audited either
///     way: ending somebody's session rolls back what they were doing, and
///     "who ended that session" is the question asked straight afterwards.
/// 21. `query.split {driver, text}` → `{statements}`: one buffer into the
///     statements it holds. In the ENGINE because splitting SQL is a fact
///     about a dialect — a semicolon inside a string, a comment, a `$$` body
///     or a SQL Server batch is not a boundary — and two clients would learn
///     that twice and get it differently wrong. A driver whose statements are
///     not SQL gets its text back as one statement rather than cut up.
/// 22. `schema.columns` rows carry `references` where a column is a FOREIGN
///     KEY: `{ table, schema?, column }`. The one thing a client cannot work
///     out for itself — `customer_id` looks like a reference and `parent` does
///     not, and both guesses are wrong about half the schemas in the world.
///     Read from the server's own catalogue (PostgreSQL `pg_constraint`,
///     MySQL `key_column_usage`, SQLite `foreign_key_list`, SQL Server
///     `sys.foreign_key_columns`); absent where a driver has no way to ask,
///     because saying nothing is the honest answer rather than saying no. A
///     failure to read them is not a failure of the column list.
/// 25. `DdlOp.asks` and `DriverMeta.types`: an operation says WHAT IT NEEDS
///     filled in and the driver says which types its columns can have, so a
///     client builds the form from the declaration instead of knowing that
///     `add_column` wants a name and a type. A driver can add an operation
///     without a client being taught about it, and a store with no column
///     types declares none and is offered none.
/// 23. `DriverMeta.ddl_ops`: the schema changes a dialect can be asked to
///     WRITE OUT, as templates — `add_column`, `rename_column`,
///     `drop_column`, `create_index`, `drop_index`.
///
///     A template rather than a method, exactly as `browse` and `time_filter`
///     are, and for the same reason: the client holds every value, and a
///     round trip to format a string is a round trip to format a string. What
///     a client must not do is INVENT the words — standard SQL renames a
///     column one way, MySQL before 8 wanted `CHANGE`, and SQL Server wants
///     `sp_rename` with a quoted triple — and this is where the words come
///     from.
///
///     GENERATED, never run. The statement goes into the editor to be read
///     and changed first: a schema change that happens because somebody
///     picked a menu item is a schema change nobody reviewed.
/// 24. The wallet, in full: `vault.status`, `vault.unlock`, `vault.create` and
///     `vault.lock` beside the `vault.put` of 17.
///
///     It is the SAME wallet the Neovim client uses — one vault file, one
///     socket, one daemon program, one set of secret names. What was missing
///     was a way to open it from anything but an editor, which left a machine
///     with no editor on it with no wallet at all.
///
///     The engine now holds ONE connection to the agent for its whole life,
///     because the agent locks and exits when its last client disconnects: a
///     socket opened per question meant unlocking, reading one secret, and
///     watching the wallet shut behind you. It also starts the agent when
///     none is running — which is not a way round the gate, since a fresh
///     agent is locked and asks.
/// 26. `DdlOp.scope`, repeating groups in a form, and `schema_changed`.
///
///     `scope` says WHERE an operation belongs — on a column, on an index, on
///     the object, or making a new one — so a client filters a declared list
///     instead of recognising operations by name. `AskKind::Rows` is a
///     REPEATING group (a new table's columns, each written with the
///     dialect's own `DdlRow.template`) and `AskKind::Flag` is a word the
///     dialect spells (` NOT NULL`), so a form is still built entirely from
///     the declaration. `query.state` carries `schema_changed` where a
///     statement was one that changes the schema — the driver's own answer,
///     since `{"create": …}` is a schema change in mongo and
///     `{"find": …}` is not, and a client cannot tell from the text.
/// 27. `row.write` can ADD a row: `insert: true`, `key` empty, `set` holding
///     the whole of the new row.
///
///     The same door as the edit and the removal, minus the one rule that is
///     about hitting the right row: a new row is not any row yet. It is
///     refused if it carries a key, and the TABLE — its types, its NOT NULLs,
///     its own key — is what refuses the rest, exactly as on any other insert.
///     Everything else holds: nothing is written without `confirm`, the
///     statement is shown first, values are bound and never spliced, and the
///     write is in the audit log. Where a row cannot be added at all (a Redis
///     string key holds one value; a stream entry is not a grid row) the
///     driver says so in a sentence.
///
///     Additive: `insert` defaults to false, so a client that never sends it
///     is unaffected, and `caps.edit` covers all three — a driver that can
///     keep the promise for one keeps it for the others.
/// 28. `DriverMeta.count`, and `kind` on an object's columns.
///
///     `DriverMeta.count`: how to count what one object holds, as a template.
///
///     A browse is BOUNDED — it reads a page, or whatever limit a client put in
///     the template — so it can say how much it read and never how much there
///     is. "1–20 of 536" needs the 536 from somewhere, and that somewhere was
///     a client writing `SELECT COUNT(*) AS n FROM …` itself, per dialect —
///     the last thing of that shape left in one.
///
///     A template beside `browse` rather than a method, for the same reason:
///     the client holds every value. What it must not do is invent the words,
///     and the words differ — CQL's COUNT takes no alias, a document store
///     counts with a command, and a key/value store, an object listing, a log
///     stream and a time series have no cheap count at all. Those declare an
///     EMPTY template, which says "do not ask me": a client then shows no
///     total instead of paying for a full scan or, worse, showing an
///     approximation as a fact.
///
///     Additive: a client that never reads it behaves exactly as before, and
///     one that does falls back to "unknown" where it is absent or empty. An
///     external driver may declare its own, the same way it declares `browse`.
///
///     `schema.columns` rows now carry `kind` as well — the same eight words a
///     RESULT column has carried since 18, derived in the same one table. The
///     columns of an OBJECT are what a form for a NEW row is built over, and
///     there a client that guessed from the type name would send `"2"` to a
///     column that wanted `2`: `INTEGER`, `int8`, `Int64` and `NUMBER(38,0)`
///     are one answer written four ways, and the engine already knows which.
///     Additive: one more field on a row that had four.
/// 29. A line that is not a request but carries an integer `id` is ANSWERED:
///     `{ id, ok: false, error: "malformed request: …" }`. It used to be
///     dropped, and a client waiting on that id waited for ever. Additive: a
///     client that never sends one never sees one. Also new, all within the
///     existing shapes: a first-seen SSH host key is reported on `daemon.log`
///     (level `warn`, with its fingerprint) and in the audit log under the path
///     `ssh.host_key`; history and approvals are stored redacted; and a connect
///     gives up after `LODE_CONNECT_TIMEOUT` seconds (30 by default).
///
///     And on the call path: `query.page` answers carry `truncated` — `null`,
///     or the words saying a result was cut at `LODE_MAX_RESULT_MB` (512 by
///     default, 0 = off), in which case `total` is `null` too, because what
///     was read is not the size of the result. A page holds at most 50 000
///     rows however many were asked for. `LODE_STATEMENT_TIMEOUT` (seconds,
///     off by default) fails a statement that runs past it. `query.cancel` and
///     `conn.disconnect` now stop a statement on every driver that can be
///     stopped (sqlite and duckdb interrupt it; the HTTP and multiplexed ones
///     drop it), and a call cancelled while queued never reaches the
///     database. All additive: a client that ignores `truncated` shows the
///     rows it got, as before.
/// 30. `conn.parse_url {url}` → `{driver, spec: {params, auth, tls?}, notes,
///     has_password}`: a connection URL (postgres://, mysql://, mongodb://,
///     rediss://, sqlserver://, JDBC, sqlite:…) read into what the connection
///     form fills in. Pure — nothing is dialled or stored; what the URL had
///     that a spec cannot carry is said in `notes`. Additive.
pub const PROTO: u32 = 30;

/// One decoded incoming request.
#[derive(Debug, Deserialize)]
pub struct Request {
    pub id: u64,
    pub method: String,
    #[serde(default)]
    pub params: serde_json::Value,
}

/// Serialize a successful response line.
pub fn response_ok(id: u64, result: serde_json::Value) -> String {
    json!({ "id": id, "ok": true, "result": result }).to_string()
}

/// Serialize an error response line.
pub fn response_err(id: u64, error: &str) -> String {
    json!({ "id": id, "ok": false, "error": error }).to_string()
}

/// The answer to a line that did not decode as a `Request`, if it has one.
///
/// A client that sent `{"id":7,"method":…}` with a wrong-typed field waits for
/// id 7 forever if the line is just dropped. So when an integer `id` can be
/// pulled out of the line, it gets an error naming what was wrong; a line with
/// no usable id has nobody to answer and stays unanswered.
pub fn reject_malformed(line: &str, why: &str) -> Option<String> {
    let v: serde_json::Value = serde_json::from_str(line).ok()?;
    let id = v.get("id")?.as_u64()?;
    Some(response_err(id, &format!("malformed request: {why}")))
}

/// Serialize a notification line (no id).
pub fn notification(method: &str, params: serde_json::Value) -> String {
    json!({ "method": method, "params": params }).to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_malformed_request_with_an_id_is_answered() {
        // `method` is a number: the line is JSON, the request is not.
        let line = r#"{"id":7,"method":3}"#;
        let why = serde_json::from_str::<Request>(line).unwrap_err().to_string();
        let reply: serde_json::Value =
            serde_json::from_str(&reject_malformed(line, &why).unwrap()).unwrap();
        assert_eq!(reply["id"], 7);
        assert_eq!(reply["ok"], false);
        assert!(reply["error"].as_str().unwrap().starts_with("malformed request"));
    }

    #[test]
    fn a_line_without_an_id_has_nobody_to_answer() {
        assert!(reject_malformed("not json", "x").is_none());
        assert!(reject_malformed(r#"{"method":"ping"}"#, "x").is_none());
        assert!(reject_malformed(r#"{"id":"7"}"#, "x").is_none());
        assert!(reject_malformed(r#"{"id":-1}"#, "x").is_none());
    }
}
