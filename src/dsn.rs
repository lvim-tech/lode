//! A connection URL → the pieces of a connection spec.
//!
//! People carry connections around as URLs — `postgres://ann@db:5432/app?sslmode=require`, a JDBC string out
//! of a Java app's config, a `mongodb://` line from a README. Retyping one field by field is where the typos
//! come from. This turns one into what the connection form fills in: the driver, its parameters, the auth and
//! the TLS mode.
//!
//! It lives in the ENGINE, not in each client, because every scheme has its own spelling of the same things
//! (`sslmode=verify-full`, `ssl=true`, `tls=true`, `encrypt=true`, JDBC's `;key=value` tail) and two clients
//! that each learned half of them would fill the same URL in differently.
//!
//! Nothing here connects or resolves anything. It never guesses a value the URL does not have: an absent port
//! stays absent, so the driver's default applies — a filled-in 5432 would look like a choice somebody made.
//! What it could not use is said, in `notes`, rather than dropped without a word.

use serde_json::{json, Map, Value as Json};

/// What a URL said.
#[derive(Debug, Default, PartialEq)]
pub struct Parsed {
    pub driver: String,
    pub params: Map<String, Json>,
    /// `{ kind: "password", user, password }` or `{ kind: "none" }`.
    pub auth: Json,
    /// `{ mode, ca? }` when the URL says anything about TLS.
    pub tls: Option<Json>,
    /// What the URL had that the spec cannot carry, or that needs a person to look at it.
    pub notes: Vec<String>,
    /// The URL carried a password. A client should offer to move it into the wallet rather than store it
    /// as typed.
    pub has_password: bool,
}

impl Parsed {
    pub fn to_json(&self) -> Json {
        let mut spec = json!({ "params": self.params, "auth": self.auth });
        if let Some(t) = &self.tls {
            spec["tls"] = t.clone();
        }
        json!({
            "driver": self.driver,
            "spec": spec,
            "notes": self.notes,
            "has_password": self.has_password,
        })
    }
}

/// Decode `%XX` escapes. A malformed escape is kept as it is: a password may contain a literal `%`.
fn unescape(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' && i + 2 < b.len() {
            let hex = std::str::from_utf8(&b[i + 1..i + 3]).ok();
            if let Some(v) = hex.and_then(|h| u8::from_str_radix(h, 16).ok()) {
                out.push(v);
                i += 3;
                continue;
            }
        }
        out.push(b[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// The engine's TLS mode for what a URL says. `None` when the value is not one we know.
fn tls_mode(key: &str, value: &str) -> Option<&'static str> {
    let v = value.to_ascii_lowercase();
    match key {
        "sslmode" | "ssl-mode" | "ssl_mode" => match v.as_str() {
            "disable" | "disabled" => Some("disable"),
            // `allow` tries plaintext first; the engine has no such mode, and the nearest one that never
            // refuses is `prefer`.
            "allow" | "prefer" | "preferred" => Some("prefer"),
            "require" | "required" => Some("require"),
            "verify-ca" | "verify_ca" | "verify_identity_ca" => Some("verify_ca"),
            "verify-full" | "verify_full" | "verify_identity" => Some("verify_full"),
            _ => None,
        },
        "ssl" | "tls" | "encrypt" | "secure" | "usessl" | "use_ssl" => match v.as_str() {
            "true" | "1" | "yes" | "on" => Some("require"),
            "false" | "0" | "no" | "off" => Some("disable"),
            _ => None,
        },
        _ => None,
    }
}

/// The driver kind a scheme names, and whether the scheme itself means TLS (`rediss`).
fn driver_of(scheme: &str) -> Option<(&'static str, bool)> {
    Some(match scheme {
        "postgres" | "postgresql" | "pg" => ("postgres", false),
        "cockroach" | "cockroachdb" => ("cockroachdb", false),
        "mysql" => ("mysql", false),
        "mariadb" => ("mariadb", false),
        "mongodb" | "mongo" => ("mongodb", false),
        "redis" => ("redis", false),
        "rediss" => ("redis", true),
        "sqlserver" | "mssql" => ("sqlserver", false),
        "clickhouse" | "ch" => ("clickhouse", false),
        "cassandra" => ("cassandra", false),
        "scylla" | "scylladb" => ("scylla", false),
        "firebird" | "firebirdsql" => ("firebird", false),
        "sqlite" | "sqlite3" | "file" => ("sqlite", false),
        "duckdb" => ("duckdb", false),
        _ => return None,
    })
}

/// The parameter a driver keeps its database name in.
fn database_key(driver: &str) -> &'static str {
    match driver {
        "cassandra" | "scylla" => "keyspace",
        "redis" => "db",
        _ => "database",
    }
}

/// Parse one URL.
pub fn parse(input: &str) -> Result<Parsed, String> {
    let url = input.trim();
    if url.is_empty() {
        return Err("the URL is empty".into());
    }
    // JDBC wraps an ordinary URL in `jdbc:`; SQL Server's own form is the exception, handled apart.
    let url = url.strip_prefix("jdbc:").unwrap_or(url);
    let (scheme, rest) = url
        .split_once(':')
        .ok_or_else(|| "this does not look like a URL — expected scheme://…".to_string())?;
    let scheme = scheme.to_ascii_lowercase();
    if scheme == "mongodb+srv" {
        return Err("mongodb+srv:// needs a DNS SRV lookup, which lode does not do — \
                    paste the plain mongodb://host:port form (Atlas shows it under \"standard connection string\")"
            .into());
    }
    let (driver, scheme_tls) = driver_of(&scheme).ok_or_else(|| format!("no lode driver speaks '{scheme}://'"))?;
    let mut p = Parsed { driver: driver.to_string(), auth: json!({ "kind": "none" }), ..Default::default() };
    if scheme_tls {
        p.tls = Some(json!({ "mode": "require" }));
    }

    // A file engine: everything after the scheme is the path.
    if driver == "sqlite" || driver == "duckdb" {
        let path = rest.strip_prefix("//").unwrap_or(rest);
        let path = path.split(['?', '#']).next().unwrap_or("");
        if path.is_empty() {
            return Err("the URL names no file".into());
        }
        p.params.insert("file".into(), Json::String(unescape(path)));
        return Ok(p);
    }

    let rest = rest.strip_prefix("//").ok_or_else(|| format!("expected {scheme}://host…"))?;

    // SQL Server's JDBC form: `sqlserver://host:port;databaseName=x;user=u;password=p`.
    let (rest, semis) = match rest.split_once(';') {
        Some((a, b)) if driver == "sqlserver" => (a, Some(b)),
        _ => (rest, None),
    };
    let (rest, query) = match rest.split_once('?') {
        Some((a, q)) => (a, Some(q)),
        None => (rest, None),
    };
    let rest = rest.split('#').next().unwrap_or("");
    let (authority, path) = match rest.find('/') {
        Some(i) => (&rest[..i], &rest[i + 1..]),
        None => (rest, ""),
    };
    // The LAST `@`: a password may hold an unescaped one.
    let (userinfo, hostport) = match authority.rfind('@') {
        Some(i) => (Some(&authority[..i]), &authority[i + 1..]),
        None => (None, authority),
    };

    let mut user = String::new();
    let mut password: Option<String> = None;
    if let Some(ui) = userinfo {
        match ui.split_once(':') {
            Some((u, pw)) => {
                user = unescape(u);
                password = Some(unescape(pw));
            }
            None => user = unescape(ui),
        }
    }

    if hostport.contains(',') {
        p.notes.push("several hosts were given; the first is used — lode connects to one".into());
    }
    let first = hostport.split(',').next().unwrap_or("");
    let (host, port) = if let Some(r) = first.strip_prefix('[') {
        // IPv6: [::1]:5432
        match r.split_once(']') {
            Some((h, tail)) => (h.to_string(), tail.strip_prefix(':').map(str::to_string)),
            None => return Err("an IPv6 address is missing its closing ]".into()),
        }
    } else {
        match first.rsplit_once(':') {
            Some((h, pt)) => (h.to_string(), Some(pt.to_string())),
            None => (first.to_string(), None),
        }
    };
    if !host.is_empty() {
        p.params.insert("host".into(), Json::String(unescape(&host)));
    }
    if let Some(pt) = port.filter(|s| !s.is_empty()) {
        if pt.parse::<u16>().is_err() {
            return Err(format!("'{pt}' is not a port"));
        }
        p.params.insert("port".into(), Json::String(pt));
    }
    let db = unescape(path.trim_end_matches('/'));
    if !db.is_empty() {
        p.params.insert(database_key(driver).into(), Json::String(db));
    }

    // Options: the query string, and SQL Server's `;k=v` tail, read the same way.
    let mut opts: Vec<(String, String)> = Vec::new();
    for part in query.into_iter().flat_map(|q| q.split('&')) {
        if let Some((k, v)) = part.split_once('=') {
            opts.push((unescape(k), unescape(v)));
        } else if !part.is_empty() {
            opts.push((unescape(part), String::new()));
        }
    }
    for part in semis.into_iter().flat_map(|q| q.split(';')) {
        if let Some((k, v)) = part.split_once('=') {
            opts.push((k.trim().to_string(), v.trim().to_string()));
        }
    }
    let mut ignored = Vec::new();
    for (k, v) in opts {
        let key = k.to_ascii_lowercase();
        if let Some(mode) = tls_mode(&key, &v) {
            let mut t = p.tls.take().unwrap_or_else(|| json!({}));
            t["mode"] = json!(mode);
            p.tls = Some(t);
            continue;
        }
        match key.as_str() {
            "sslrootcert" | "tlscafile" | "ssl-ca" | "sslca" => {
                let mut t = p.tls.take().unwrap_or_else(|| json!({ "mode": "verify_ca" }));
                t["ca"] = json!(v);
                p.tls = Some(t);
            }
            "sslcert" | "tlscertificatekeyfile" | "ssl-cert" => {
                let mut t = p.tls.take().unwrap_or_else(|| json!({ "mode": "require" }));
                t["client_cert"] = json!(v);
                p.tls = Some(t);
            }
            "sslkey" | "ssl-key" => {
                let mut t = p.tls.take().unwrap_or_else(|| json!({ "mode": "require" }));
                t["client_key"] = json!(v);
                p.tls = Some(t);
            }
            "authsource" if driver == "mongodb" => {
                p.params.insert("auth_source".into(), Json::String(v));
            }
            "databasename" | "database" | "dbname" if !v.is_empty() => {
                p.params.insert(database_key(driver).into(), Json::String(v));
            }
            "user" | "username" | "uid" if !v.is_empty() => user = v,
            "password" | "pwd" if !v.is_empty() => password = Some(v),
            // Says only that the server certificate is not checked; the mode already says that.
            "trustservercertificate" => {}
            _ => ignored.push(k),
        }
    }
    if !ignored.is_empty() {
        p.notes.push(format!("not carried over (set them in the form, if they matter): {}", ignored.join(", ")));
    }
    if !user.is_empty() || password.is_some() {
        p.has_password = password.as_deref().is_some_and(|s| !s.is_empty());
        p.auth = json!({ "kind": "password", "user": user, "password": password.unwrap_or_default() });
    }
    Ok(p)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ok(u: &str) -> Parsed {
        parse(u).unwrap_or_else(|e| panic!("{u}: {e}"))
    }

    #[test]
    fn postgres_with_everything() {
        let p = ok("postgres://ann:p%40ss@db.example:6432/app?sslmode=verify-full&sslrootcert=/ca.pem&application_name=x");
        assert_eq!(p.driver, "postgres");
        assert_eq!(p.params["host"], "db.example");
        assert_eq!(p.params["port"], "6432");
        assert_eq!(p.params["database"], "app");
        assert_eq!(p.auth, json!({ "kind": "password", "user": "ann", "password": "p@ss" }));
        assert_eq!(p.tls, Some(json!({ "mode": "verify_full", "ca": "/ca.pem" })));
        assert!(p.has_password);
        assert_eq!(p.notes.len(), 1, "application_name is said, not silently dropped");
    }

    #[test]
    fn an_absent_port_stays_absent() {
        let p = ok("mysql://root@localhost/shop");
        assert!(!p.params.contains_key("port"));
        assert!(!p.has_password);
        assert_eq!(p.auth["user"], "root");
    }

    #[test]
    fn jdbc_and_sqlserver() {
        let p = ok("jdbc:sqlserver://sql.local:1433;databaseName=erp;user=sa;password=x;encrypt=true");
        assert_eq!(p.driver, "sqlserver");
        assert_eq!(p.params["database"], "erp");
        assert_eq!(p.auth["user"], "sa");
        assert_eq!(p.tls, Some(json!({ "mode": "require" })));
        let p = ok("jdbc:postgresql://h/d");
        assert_eq!(p.driver, "postgres");
    }

    #[test]
    fn rediss_means_tls_and_the_path_is_the_db_number() {
        let p = ok("rediss://:secret@cache:6380/2");
        assert_eq!(p.driver, "redis");
        assert_eq!(p.params["db"], "2");
        assert_eq!(p.tls, Some(json!({ "mode": "require" })));
        assert_eq!(p.auth["password"], "secret");
    }

    #[test]
    fn ipv6_and_several_hosts() {
        let p = ok("postgres://[::1]:5432,[::2]:5432/x");
        assert_eq!(p.params["host"], "::1");
        assert_eq!(p.params["port"], "5432");
        assert!(p.notes.iter().any(|n| n.contains("first")));
    }

    #[test]
    fn files() {
        assert_eq!(ok("sqlite:///tmp/a.db").params["file"], "/tmp/a.db");
        assert_eq!(ok("duckdb:data/x.duckdb").params["file"], "data/x.duckdb");
    }

    #[test]
    fn what_it_refuses() {
        assert!(parse("").is_err());
        assert!(parse("oracle://h/x").unwrap_err().contains("oracle"));
        assert!(parse("mongodb+srv://c.mongodb.net/x").unwrap_err().contains("SRV"));
        assert!(parse("postgres://h:99999/x").is_err());
        assert!(parse("localhost:5432").is_err());
    }

    #[test]
    fn mongo_auth_source_and_cassandra_keyspace() {
        let p = ok("mongodb://u:p@m1:27017/app?authSource=admin&tls=true");
        assert_eq!(p.params["auth_source"], "admin");
        assert_eq!(p.tls, Some(json!({ "mode": "require" })));
        assert_eq!(ok("cassandra://c1:9042/ks").params["keyspace"], "ks");
    }

    #[test]
    fn a_bad_escape_is_kept() {
        let p = ok("postgres://u:100%zz@h/d");
        assert_eq!(p.auth["password"], "100%zz");
    }
}
