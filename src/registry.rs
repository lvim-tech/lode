// lode/registry: the driver registry.
//
// Every compiled-in driver registers here, gated by its cargo feature. `hello()`
// serves the list of `DriverMeta` to the Lua side; `get(kind)` resolves a driver
// for a connect. ADDING A DB TYPE is: a new `drivers/<kind>.rs`, one `dep:` +
// feature line in Cargo.toml, and one `add()` line below — no other change.

use std::collections::BTreeMap;
use std::sync::Arc;

use crate::driver::Driver;
use crate::spec::DriverMeta;

/// The set of drivers this daemon was built with.
pub struct Registry {
    drivers: BTreeMap<&'static str, Arc<dyn Driver>>,
}

impl Registry {
    /// Build the registry from every feature-enabled driver.
    pub fn new() -> Self {
        let mut reg = Registry {
            drivers: BTreeMap::new(),
        };

        #[cfg(feature = "postgres")]
        {
            reg.add(Arc::new(crate::drivers::postgres::PostgresDriver::postgres()));
            #[cfg(feature = "cockroachdb")]
            reg.add(Arc::new(crate::drivers::postgres::PostgresDriver::cockroachdb()));
            #[cfg(feature = "redshift")]
            reg.add(Arc::new(crate::drivers::postgres::PostgresDriver::redshift()));
        }

        #[cfg(feature = "mariadb")]
        reg.add(Arc::new(crate::drivers::mysql::MysqlDriver::mariadb()));
        #[cfg(feature = "mysql")]
        reg.add(Arc::new(crate::drivers::mysql::MysqlDriver::mysql()));

        #[cfg(feature = "mongodb")]
        reg.add(Arc::new(crate::drivers::mongodb::MongoDriver::new()));

        #[cfg(feature = "sqlite")]
        reg.add(Arc::new(crate::drivers::sqlite::SqliteDriver::new()));

        #[cfg(feature = "duckdb")]
        reg.add(Arc::new(crate::drivers::duckdb::DuckdbDriver::new()));

        #[cfg(feature = "dynamodb")]
        reg.add(Arc::new(crate::drivers::dynamodb::DynamoDriver::new()));

        #[cfg(feature = "cloudwatch")]
        reg.add(Arc::new(crate::drivers::cloudwatch::CloudwatchDriver::new()));

        #[cfg(feature = "influxdb")]
        reg.add(Arc::new(crate::drivers::influxdb::InfluxDriver::new()));

        #[cfg(feature = "libsql")]
        reg.add(Arc::new(crate::drivers::libsql::LibsqlDriver::new()));

        #[cfg(feature = "s3")]
        reg.add(Arc::new(crate::drivers::s3::S3Driver::new()));

        #[cfg(feature = "redis")]
        reg.add(Arc::new(crate::drivers::redis::RedisDriver::new()));

        #[cfg(feature = "clickhouse")]
        reg.add(Arc::new(crate::drivers::clickhouse::ClickhouseDriver::new()));

        #[cfg(feature = "sqlserver")]
        reg.add(Arc::new(crate::drivers::mssql::MssqlDriver::new()));

        #[cfg(feature = "cassandra")]
        reg.add(Arc::new(crate::drivers::cql::CqlDriver::cassandra()));
        #[cfg(feature = "scylla")]
        reg.add(Arc::new(crate::drivers::cql::CqlDriver::scylla()));

        #[cfg(feature = "firebird")]
        reg.add(Arc::new(crate::drivers::firebird::FirebirdDriver::new()));

        #[cfg(feature = "snowflake")]
        reg.add(Arc::new(crate::drivers::snowflake::SnowflakeDriver::new()));

        reg
    }

    fn add(&mut self, driver: Arc<dyn Driver>) {
        self.drivers.insert(driver.meta().kind, driver);
    }

    /// Add a driver that is somebody else's program.
    ///
    /// A built-in driver WINS a clash, and is not replaced. An external driver
    /// called `postgres` would otherwise take over every saved postgres
    /// connection in the store the moment somebody registered it — a thing
    /// nobody asked for and which would look like the real driver breaking.
    /// The refusal names both, because the fix is to rename one.
    pub fn add_external(&mut self, driver: Arc<dyn Driver>, built_in: &[&str]) -> anyhow::Result<()> {
        let kind = driver.meta().kind;
        if built_in.contains(&kind) {
            anyhow::bail!(
                "the driver program calls itself '{kind}', which is a driver this engine already \
                 has built in — give it another name"
            );
        }
        if self.drivers.contains_key(kind) {
            anyhow::bail!("two driver programs both call themselves '{kind}'");
        }
        self.drivers.insert(kind, driver);
        Ok(())
    }

    /// The kinds registered right now.
    pub fn kinds(&self) -> Vec<&'static str> {
        self.drivers.keys().copied().collect()
    }

    /// The metadata of every registered driver (for `rpc.hello`).
    pub fn metas(&self) -> Vec<&'static DriverMeta> {
        self.drivers.values().map(|d| d.meta()).collect()
    }

    /// Resolve a driver by its `kind`, or an error if this build lacks it.
    pub fn get(&self, kind: &str) -> anyhow::Result<Arc<dyn Driver>> {
        self.drivers
            .get(kind)
            .cloned()
            .ok_or_else(|| anyhow::anyhow!("unknown or not-compiled driver kind '{kind}'"))
    }
}

impl Default for Registry {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn postgres_is_registered_and_resolvable() {
        let reg = Registry::new();
        assert!(!reg.metas().is_empty());
        assert!(reg.metas().iter().any(|m| m.kind == "postgres"));
        assert!(reg.get("postgres").is_ok());
        assert!(reg.get("does-not-exist").is_err());
    }

    /// A SQL engine can always be asked how many rows an object holds, so every
    /// one of them declares the words for it — and the words are checked to be
    /// that engine's, not a shared guess: a template without the object in it
    /// counts the wrong thing.
    ///
    /// An engine that CANNOT be asked cheaply declares an empty template, which
    /// is an answer rather than an omission. The pair is the test: nobody is left
    /// with a count a client would have to invent, and nobody is given one that
    /// means a full scan.
    #[test]
    fn every_dialect_either_says_how_to_count_or_says_it_cannot() {
        // The engines with no cheap total: a key is not a table, a listing is
        // paged by the service, a log stream is still being written to, and a
        // time series is counted within a window.
        const NO_COUNT: [&str; 5] = ["redis", "s3", "cloudwatch", "influxdb", "dynamodb"];
        for m in Registry::new().metas() {
            if NO_COUNT.contains(&m.kind) {
                assert_eq!(m.count, "", "{} declares a count it cannot deliver cheaply", m.kind);
                continue;
            }
            assert!(!m.count.is_empty(), "{} declares no way to count an object", m.kind);
            assert!(
                m.count.contains("{qualified}") || m.count.contains("{name}"),
                "{}'s count does not name the object it counts: {}",
                m.kind,
                m.count
            );
        }
    }

    /// CQL has no column alias in a `COUNT`, and that is exactly the kind of word
    /// a client must not be left to work out: the two dialects that share the
    /// browse template do not share this one.
    #[test]
    fn cql_counts_without_an_alias_and_sql_counts_with_one() {
        let reg = Registry::new();
        for kind in ["cassandra", "scylla"] {
            let m = reg.get(kind).unwrap().meta();
            assert!(!m.count.contains(" AS "), "{kind} must not alias its count: {}", m.count);
        }
        assert!(reg.get("postgres").unwrap().meta().count.contains(" AS n"));
    }
}
