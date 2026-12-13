//! Engine → JDBC connection mapping for the sidecar driver.
//!
//! catio sends the Java plugin a `connection_string` (JDBC URL) + a
//! `jdbc_driver_class`. The user supplies the engine's driver JAR (catio does
//! not redistribute proprietary drivers); the only exception is H2, which is
//! bundled in the plugin jar so `jdbc:h2:*` works out of the box.
//!
//! URL templates + driver classes follow each vendor's documented JDBC form.

use crate::db::DbError;

/// What the sidecar needs to open a connection for a given engine profile.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JdbcTarget {
    pub url: String,
    pub driver_class: String,
}

/// Build the JDBC URL + driver class for `profile`. `database` may be empty
/// (then the path segment is omitted where the URL form allows it).
///
/// Returns `Unsupported` for an unknown profile so the UI can surface a clear
/// "no JDBC mapping for X" rather than a cryptic driver error.
pub fn build(profile: &str, host: &str, port: u16, database: &str) -> Result<JdbcTarget, DbError> {
    let d = database.trim();
    // `/db` suffix, only when a database was given.
    let slash_db = if d.is_empty() { String::new() } else { format!("/{d}") };

    let (url, class) = match profile {
        // H2 — bundled in the plugin jar. `database` carries the full H2 spec
        // (e.g. "mem:test", "~/data/app", "tcp://host/~/app").
        "h2" => (format!("jdbc:h2:{}", if d.is_empty() { "mem:catio" } else { d }), "org.h2.Driver"),

        "oracle"      => (format!("jdbc:oracle:thin:@//{host}:{port}{slash_db}"), "oracle.jdbc.OracleDriver"),
        "db2"         => (format!("jdbc:db2://{host}:{port}{slash_db}"), "com.ibm.db2.jcc.DB2Driver"),
        "snowflake"   => (format!("jdbc:snowflake://{host}:{port}/{}", query_db(d)), "net.snowflake.client.jdbc.SnowflakeDriver"),
        "hive"        => (format!("jdbc:hive2://{host}:{port}{slash_db}"), "org.apache.hive.jdbc.HiveDriver"),
        "trino"       => (format!("jdbc:trino://{host}:{port}{slash_db}"), "io.trino.jdbc.TrinoDriver"),
        "cassandra"   => {
            let ks = d.trim_matches('/');
            let path = if ks.is_empty() { String::new() } else { format!("/{ks}") };
            (format!("jdbc:cassandra://{host}:{port}{path}"), "com.ing.data.cassandra.jdbc.CassandraDriver")
        }
        "neo4j"       => (format!("jdbc:neo4j://{host}:{port}?enableSQLTranslation=true"), "org.neo4j.jdbc.Neo4jDriver"),
        "dameng"      => (format!("jdbc:dm://{host}:{port}"), "dm.jdbc.driver.DmDriver"),
        "saphana"     => (format!("jdbc:sap://{host}:{port}/{}", if d.is_empty() { String::new() } else { format!("?databaseName={d}") }), "com.sap.db.jdbc.Driver"),
        "teradata"    => (format!("jdbc:teradata://{host}/{}", if d.is_empty() { String::new() } else { format!("DATABASE={d}") }), "com.teradata.jdbc.TeraDriver"),
        "vertica"     => (format!("jdbc:vertica://{host}:{port}{slash_db}"), "com.vertica.jdbc.Driver"),
        "firebird"    => (format!("jdbc:firebirdsql://{host}:{port}{slash_db}"), "org.firebirdsql.jdbc.FBDriver"),
        "exasol"      => (format!("jdbc:exa:{host}:{port}"), "com.exasol.jdbc.EXADriver"),
        "informix"    => (format!("jdbc:informix-sqli://{host}:{port}{slash_db}"), "com.informix.jdbc.IfxDriver"),
        "gbase8s"     => (format!("jdbc:gbasedbt-sqli://{host}:{port}{slash_db}"), "com.gbasedbt.jdbc.Driver"),
        "kingbase"    => (format!("jdbc:kingbase8://{host}:{port}{slash_db}"), "com.kingbase8.Driver"),
        "yashandb"    => (format!("jdbc:yasdb://{host}:{port}{slash_db}"), "com.yashandb.jdbc.Driver"),
        "bigquery"    => (format!("jdbc:bigquery://{host}:{port};ProjectId={d}"), "com.simba.googlebigquery.jdbc.Driver"),
        "iris"        => (format!("jdbc:IRIS://{host}:{port}{slash_db}"), "com.intersystems.jdbc.IRISDriver"),
        "tdengine"    => (format!("jdbc:TAOS-RS://{host}:{port}{slash_db}"), "com.taosdata.jdbc.rs.RestfulDriver"),
        "databricks"  => (format!("jdbc:databricks://{host}:{port}"), "com.databricks.client.jdbc.Driver"),
        "xugu"        => (format!("jdbc:xugu://{host}:{port}{slash_db}"), "com.xugu.cloudjdbc.Driver"),
        "iotdb"       => (format!("jdbc:iotdb://{host}:{port}/"), "org.apache.iotdb.jdbc.IoTDBDriver"),
        "kylin"       => (format!("jdbc:kylin://{host}:{port}{slash_db}"), "org.apache.kylin.jdbc.Driver"),
        "sundb"       => (format!("jdbc:sundb://{host}:{port}{slash_db}"), "sunje.sundb.jdbc.SundbDriver"),
        // Access is file-based: `database` is the .accdb/.mdb path.
        "access"      => (format!("jdbc:ucanaccess://{d}"), "net.ucanaccess.jdbc.UcanaccessDriver"),

        other => return Err(DbError::Unsupported(format!("no JDBC mapping for engine '{other}'"))),
    };
    Ok(JdbcTarget { url, driver_class: class.to_string() })
}

/// Build a custom JDBC target from user-supplied `custom_jdbc_url` and `custom_jdbc_class`.
pub fn build_custom(
    custom_url: Option<&str>,
    custom_class: Option<&str>,
) -> Result<JdbcTarget, DbError> {
    let url = custom_url
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| DbError::ConnectFailed("Custom JDBC requires a non-empty jdbc: URL".into()))?;
    if !url.to_ascii_lowercase().starts_with("jdbc:") {
        return Err(DbError::ConnectFailed(
            "Custom JDBC URL must start with 'jdbc:'".into(),
        ));
    }
    let inferred = if url.to_ascii_lowercase().starts_with("jdbc:h2:") {
        Some("org.h2.Driver")
    } else {
        None
    };
    let driver_class = custom_class
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or(inferred)
        .ok_or_else(|| {
            DbError::ConnectFailed("Custom JDBC requires a driver class name (e.g. org.h2.Driver)".into())
        })?;
    Ok(JdbcTarget {
        url: url.to_string(),
        driver_class: driver_class.to_string(),
    })
}

fn query_db(d: &str) -> String {
    if d.is_empty() { String::new() } else { format!("?db={d}") }
}

/// True for JDBC engine profiles that have no SQL schema/namespace qualifier
/// (e.g. Firebird `.fdb` and MS Access `.accdb`/`.mdb`).
pub fn is_schemaless_profile(profile: Option<&str>) -> bool {
    let Some(p) = profile.map(str::trim).filter(|s| !s.is_empty()) else {
        return false;
    };
    matches!(
        p.to_ascii_lowercase().as_str(),
        "firebird" | "access" | "ucanaccess"
    )
}

/// True for JDBC URLs whose engine has no SQL schema qualifier.
pub fn is_schemaless_url(url: &str) -> bool {
    let lower = url.trim().to_ascii_lowercase();
    lower.starts_with("jdbc:firebirdsql:")
        || lower.starts_with("jdbc:firebird:")
        || lower.starts_with("jdbc:ucanaccess:")
}

/// True for JDBC engine profiles whose UI namespace selector represents catalogs/databases
/// (requiring `setCatalog` / `USE <db>` in addition to `setSchema`).
pub fn is_catalog_namespace_profile(profile: Option<&str>) -> bool {
    let Some(p) = profile.map(str::trim).filter(|s| !s.is_empty()) else {
        return false;
    };
    matches!(
        p.to_ascii_lowercase().as_str(),
        "hive" | "tdengine" | "mysql" | "mariadb" | "starrocks" | "doris" | "kyuubi" | "cassandra"
    )
}

/// Default JDBC driver-class for a profile without building a URL (for UI hints).
pub fn driver_class(profile: &str) -> Option<String> {
    build(profile, "h", 1, "").ok().map(|t| t.driver_class)
}

/// A one-click-downloadable driver JAR (Maven Central), DBeaver-style.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DriverDownload {
    pub url: String,
    pub file_name: String,
}

/// Build a Maven Central URL + filename for `group:artifact:version` (+ optional
/// classifier). Returns `(url, file_name)`.
fn maven(group: &str, artifact: &str, version: &str, classifier: Option<&str>) -> DriverDownload {
    let gpath = group.replace('.', "/");
    let suffix = classifier.map(|c| format!("-{c}")).unwrap_or_default();
    let file_name = format!("{artifact}-{version}{suffix}.jar");
    DriverDownload {
        url: format!("https://repo1.maven.org/maven2/{gpath}/{artifact}/{version}/{file_name}"),
        file_name,
    }
}

/// Where to fetch the JDBC driver JAR for `profile`, or `None` when the engine's
/// driver is proprietary / not on Maven Central (the user must supply the JAR).
///
/// Only self-contained jars (or vendor "bundle"/"standalone" uber-jars) are
/// listed, so a single download yields a working driver. Versions are pinned and
/// verified to resolve on Maven Central.
pub fn download_spec(profile: &str) -> Option<DriverDownload> {
    Some(match profile {
        "oracle"     => maven("com.oracle.database.jdbc", "ojdbc11", "23.5.0.24.07", None),
        "db2"        => maven("com.ibm.db2", "jcc", "11.5.9.0", None),
        "snowflake"  => maven("net.snowflake", "snowflake-jdbc", "3.19.0", None),
        "trino"      => maven("io.trino", "trino-jdbc", "457", None),
        "hive"       => maven("org.apache.hive", "hive-jdbc", "4.0.1", Some("standalone")),
        "neo4j"      => maven("org.neo4j", "neo4j-jdbc-full-bundle", "6.2.1", None),
        "saphana"    => maven("com.sap.cloud.db.jdbc", "ngdbc", "2.28.8", None),
        "teradata"   => maven("com.teradata.jdbc", "terajdbc", "20.00.00.42", None),
        "vertica"    => maven("com.vertica.jdbc", "vertica-jdbc", "24.3.0-0", None),
        "firebird"   => maven("org.firebirdsql.jdbc", "jaybird", "5.0.6.java11", None),
        "exasol"     => maven("com.exasol", "exasol-jdbc", "24.2.0", None),
        "informix"   => maven("com.ibm.informix", "jdbc", "4.50.10.1", None),
        "gbase8s"    => maven("com.gbasedbt", "jdbc", "3.6.5.218", None),
        "iris"       => maven("com.intersystems", "intersystems-jdbc", "3.11.0", None),
        "databricks" => maven("com.databricks", "databricks-jdbc", "2.6.40", None),
        "tdengine"   => maven("com.taosdata.jdbc", "taos-jdbcdriver", "3.4.0", Some("dist")),
        "kylin"      => maven("org.apache.kylin", "kylin-jdbc", "5.0.5", None),
        "iotdb"      => maven("org.apache.iotdb", "iotdb-jdbc", "1.3.3", Some("jar-with-dependencies")),
        "yashandb"   => maven("com.yashandb", "yashandb-jdbc", "1.10.19", None),
        "xugu"       => maven("com.xugudb", "xugu-jdbc", "12.3.4", None),
        "dameng"     => maven("com.dameng", "DmJdbcDriver18", "8.1.3.140", None),
        "kingbase"   => maven("cn.com.kingbase", "kingbase8", "9.0.1", None),
        // Not a clean single-jar download → user supplies the JAR:
        //   cassandra (needs the driver + deps; no published uber-jar),
        //   sundb/bigquery/access (proprietary / not on Maven Central).
        //   h2 is bundled in the plugin.
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn oracle_service_name_url() {
        let t = build("oracle", "db.example.com", 1521, "ORCLPDB1").unwrap();
        assert_eq!(t.url, "jdbc:oracle:thin:@//db.example.com:1521/ORCLPDB1");
        assert_eq!(t.driver_class, "oracle.jdbc.OracleDriver");
    }

    #[test]
    fn db2_url() {
        let t = build("db2", "10.0.0.5", 50000, "SAMPLE").unwrap();
        assert_eq!(t.url, "jdbc:db2://10.0.0.5:50000/SAMPLE");
        assert_eq!(t.driver_class, "com.ibm.db2.jcc.DB2Driver");
    }

    #[test]
    fn h2_uses_database_as_full_spec_and_defaults_to_mem() {
        assert_eq!(build("h2", "", 0, "mem:test").unwrap().url, "jdbc:h2:mem:test");
        assert_eq!(build("h2", "", 0, "").unwrap().url, "jdbc:h2:mem:catio");
    }

    #[test]
    fn omits_database_segment_when_empty() {
        assert_eq!(build("hive", "h", 10000, "").unwrap().url, "jdbc:hive2://h:10000");
        assert_eq!(build("vertica", "h", 5433, "").unwrap().url, "jdbc:vertica://h:5433");
    }

    #[test]
    fn snowflake_db_is_a_query_param() {
        assert_eq!(build("snowflake", "acct.snowflakecomputing.com", 443, "WH").unwrap().url,
            "jdbc:snowflake://acct.snowflakecomputing.com:443/?db=WH");
    }

    #[test]
    fn unknown_profile_is_unsupported() {
        let e = build("totally-made-up", "h", 1, "").unwrap_err();
        assert!(matches!(e, DbError::Unsupported(_)));
    }

    #[test]
    fn download_spec_builds_maven_central_urls() {
        let o = download_spec("oracle").unwrap();
        assert_eq!(o.file_name, "ojdbc11-23.5.0.24.07.jar");
        assert_eq!(o.url, "https://repo1.maven.org/maven2/com/oracle/database/jdbc/ojdbc11/23.5.0.24.07/ojdbc11-23.5.0.24.07.jar");
        // classifier (hive standalone uber-jar)
        let h = download_spec("hive").unwrap();
        assert_eq!(h.file_name, "hive-jdbc-4.0.1-standalone.jar");
        assert!(h.url.ends_with("/hive-jdbc/4.0.1/hive-jdbc-4.0.1-standalone.jar"));
    }

    #[test]
    fn proprietary_engines_have_no_download() {
        // 仍无 Maven Central 自包含 jar 的引擎保持手动。
        for p in ["sundb", "bigquery", "access", "cassandra", "h2"] {
            assert!(download_spec(p).is_none(), "{p} should be manual");
        }
    }

    #[test]
    fn schemaless_profiles_identified() {
        assert!(is_schemaless_profile(Some("firebird")));
        assert!(is_schemaless_profile(Some("Firebird")));
        assert!(is_schemaless_profile(Some("access")));
        assert!(is_schemaless_profile(Some("ucanaccess")));
        assert!(!is_schemaless_profile(Some("oracle")));
        assert!(!is_schemaless_profile(None));
        assert!(is_schemaless_url("jdbc:firebirdsql://127.0.0.1:3050//data/a.fdb"));
        assert!(is_schemaless_url("jdbc:ucanaccess:///tmp/a.accdb"));
        assert!(!is_schemaless_url("jdbc:h2:mem:test"));
    }

    #[test]
    fn chinese_db_downloads_resolve_maven_central() {
        let dm = download_spec("dameng").unwrap();
        assert_eq!(dm.file_name, "DmJdbcDriver18-8.1.3.140.jar");
        assert_eq!(dm.url, "https://repo1.maven.org/maven2/com/dameng/DmJdbcDriver18/8.1.3.140/DmJdbcDriver18-8.1.3.140.jar");
        let kb = download_spec("kingbase").unwrap();
        assert_eq!(kb.file_name, "kingbase8-9.0.1.jar");
        assert_eq!(kb.url, "https://repo1.maven.org/maven2/cn/com/kingbase/kingbase8/9.0.1/kingbase8-9.0.1.jar");
    }

    #[test]
    fn known_engines_all_resolve_a_driver_class() {
        for p in ["oracle","db2","snowflake","hive","trino","cassandra","neo4j","dameng",
                  "saphana","teradata","vertica","firebird","exasol","informix","gbase8s","kingbase",
                  "yashandb","bigquery","iris","tdengine","databricks","xugu","iotdb","kylin","access","h2"] {
            assert!(driver_class(p).is_some(), "missing driver class for {p}");
        }
    }

    #[test]
    fn neo4j_uses_v6_driver_class_and_sql_translation_url() {
        let t = build("neo4j", "127.0.0.1", 7687, "").unwrap();
        assert_eq!(t.driver_class, "org.neo4j.jdbc.Neo4jDriver");
        assert_eq!(t.url, "jdbc:neo4j://127.0.0.1:7687?enableSQLTranslation=true");
    }

    #[test]
    fn cassandra_omits_trailing_slash_when_database_empty() {
        assert_eq!(
            build("cassandra", "127.0.0.1", 9042, "").unwrap().url,
            "jdbc:cassandra://127.0.0.1:9042"
        );
        assert_eq!(
            build("cassandra", "127.0.0.1", 9042, "/").unwrap().url,
            "jdbc:cassandra://127.0.0.1:9042"
        );
        assert_eq!(
            build("cassandra", "127.0.0.1", 9042, "ks1").unwrap().url,
            "jdbc:cassandra://127.0.0.1:9042/ks1"
        );
    }

    #[test]
    fn tdengine_kylin_iotdb_yashandb_xugu_maven_downloads() {
        let td = download_spec("tdengine").expect("tdengine downloadable");
        assert_eq!(td.file_name, "taos-jdbcdriver-3.4.0-dist.jar");
        assert!(td.url.ends_with("/com/taosdata/jdbc/taos-jdbcdriver/3.4.0/taos-jdbcdriver-3.4.0-dist.jar"));

        let ky = download_spec("kylin").expect("kylin downloadable");
        assert_eq!(ky.file_name, "kylin-jdbc-5.0.5.jar");
        assert!(ky.url.ends_with("/org/apache/kylin/kylin-jdbc/5.0.5/kylin-jdbc-5.0.5.jar"));

        let iot = download_spec("iotdb").expect("iotdb downloadable");
        assert_eq!(iot.file_name, "iotdb-jdbc-1.3.3-jar-with-dependencies.jar");
        assert!(iot.url.ends_with("/org/apache/iotdb/iotdb-jdbc/1.3.3/iotdb-jdbc-1.3.3-jar-with-dependencies.jar"));

        let yas = download_spec("yashandb").expect("yashandb downloadable");
        assert_eq!(yas.file_name, "yashandb-jdbc-1.10.19.jar");
        assert!(yas.url.ends_with("/com/yashandb/yashandb-jdbc/1.10.19/yashandb-jdbc-1.10.19.jar"));

        let xg = download_spec("xugu").expect("xugu downloadable");
        assert_eq!(xg.file_name, "xugu-jdbc-12.3.4.jar");
        assert!(xg.url.ends_with("/com/xugudb/xugu-jdbc/12.3.4/xugu-jdbc-12.3.4.jar"));
    }

    #[test]
    fn gbase8s_uses_official_driver_class_and_maven_download() {
        let target = build("gbase8s", "127.0.0.1", 9088, "testdb").unwrap();
        assert_eq!(target.url, "jdbc:gbasedbt-sqli://127.0.0.1:9088/testdb");
        assert_eq!(target.driver_class, "com.gbasedbt.jdbc.Driver");

        let dl = download_spec("gbase8s").expect("gbase8s must be downloadable from Maven Central");
        assert_eq!(dl.file_name, "jdbc-3.6.5.218.jar");
        assert_eq!(
            dl.url,
            "https://repo1.maven.org/maven2/com/gbasedbt/jdbc/3.6.5.218/jdbc-3.6.5.218.jar"
        );
    }
}
