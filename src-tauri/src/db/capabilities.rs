use serde::Serialize;
use crate::db::DatabaseType;

/// 引擎能力位。前端按此动态门控 tab / 按钮 / 弹窗能力（camelCase 序列化）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Capabilities {
    pub query_sessions: bool,
    pub writable: bool,
    pub transactions: bool,
    pub schemas: bool,       // 有 schema 命名空间概念（PG 有，MySQL 无）
    pub sql_console: bool,   // 支持任意 SQL 控制台（Redis 为 key glob 模式）
    pub er: bool,            // 支持 FK/ER 图
    pub structure_edit: bool,
    pub views: bool,         // 有"视图"概念（KV/文档/检索引擎无：Redis/Mongo/ES）
    pub functions: bool,     // 有"存储函数/过程"概念（SQLite/Rqlite/Mongo/ES/Redis 无）
    // ── Phase 0–2 声明式能力清单扩展（16 字段）──────────────────────────────
    pub mtls: bool,
    pub native_ddl: bool,
    pub table_designer: bool,
    pub sqlite_rebuild: bool,
    pub constraints: bool,
    pub partitions: bool,
    pub sequences: bool,
    pub materialized_views: bool,
    pub triggers: bool,
    pub schema_diff: bool,
    pub data_compare: bool,
    pub structure_transfer: bool,
    pub explain_plan: bool,
    pub streaming_export: bool,
    pub large_value_chunks: bool,
    pub row_identity: bool,
}

/// 照搬 dbx database_capabilities.rs 的判定语义，覆盖全部 11 协议族。
pub fn capabilities_for(db: DatabaseType) -> Capabilities {
    use DatabaseType::*;
    match db {
        Postgres => Capabilities {
            query_sessions: true,
            writable: true,
            transactions: true,
            schemas: true,
            sql_console: true,
            er: true,
            structure_edit: true,
            views: true,
            functions: true,
            mtls: true,
            native_ddl: true,
            table_designer: true,
            sqlite_rebuild: false,
            constraints: true,
            partitions: true,
            sequences: true,
            materialized_views: true,
            triggers: true,
            schema_diff: true,
            data_compare: true,
            structure_transfer: true,
            explain_plan: true,
            streaming_export: true,
            large_value_chunks: true,
            row_identity: true,
        },
        // SQL Server (`tiberius 0.12.3`) 不支持客户端证书，显式 `mtls: false`。
        Sqlserver => Capabilities {
            query_sessions: true,
            writable: true,
            transactions: true,
            schemas: true,
            sql_console: true,
            er: true,
            structure_edit: true,
            views: true,
            functions: true,
            mtls: false,
            native_ddl: true,
            table_designer: true,
            sqlite_rebuild: false,
            constraints: true,
            partitions: true,
            sequences: true,
            materialized_views: false,
            triggers: true,
            schema_diff: true,
            data_compare: true,
            structure_transfer: true,
            explain_plan: true,
            streaming_export: true,
            large_value_chunks: true,
            row_identity: false,
        },
        Mysql => Capabilities {
            query_sessions: true,
            writable: true,
            transactions: true,
            schemas: false,
            sql_console: true,
            er: true,
            structure_edit: true,
            views: true,
            functions: true,
            mtls: true,
            native_ddl: true,
            table_designer: true,
            sqlite_rebuild: false,
            constraints: true,
            partitions: true,
            sequences: false,
            materialized_views: false,
            triggers: true,
            schema_diff: true,
            data_compare: true,
            structure_transfer: true,
            explain_plan: true,
            streaming_export: true,
            large_value_chunks: true,
            row_identity: false,
        },
        // SQLite 有视图但无存储函数/过程；唯一启用 `sqlite_rebuild` 安全表重建流水线。
        Sqlite => Capabilities {
            query_sessions: true,
            writable: true,
            transactions: true,
            schemas: false,
            sql_console: true,
            er: true,
            structure_edit: true,
            views: true,
            functions: false,
            mtls: false,
            native_ddl: true,
            table_designer: true,
            sqlite_rebuild: true,
            constraints: true,
            partitions: false,
            sequences: false,
            materialized_views: false,
            triggers: true,
            schema_diff: true,
            data_compare: true,
            structure_transfer: true,
            explain_plan: true,
            streaming_export: true,
            large_value_chunks: true,
            row_identity: true,
        },
        Duckdb => Capabilities {
            query_sessions: true,
            writable: true,
            transactions: true,
            schemas: true,
            sql_console: true,
            er: true,
            structure_edit: true,
            views: true,
            functions: true,
            mtls: false,
            native_ddl: true,
            table_designer: true,
            sqlite_rebuild: false,
            constraints: true,
            partitions: false,
            sequences: true,
            materialized_views: false,
            triggers: false,
            schema_diff: true,
            data_compare: true,
            structure_transfer: true,
            explain_plan: true,
            streaming_export: true,
            large_value_chunks: true,
            row_identity: false,
        },
        Rqlite => Capabilities {
            query_sessions: false,
            writable: true,
            transactions: true,
            schemas: false,
            sql_console: true,
            er: false,
            structure_edit: false,
            views: true,
            functions: false,
            mtls: true,
            native_ddl: true,
            table_designer: false,
            sqlite_rebuild: false,
            constraints: true,
            partitions: false,
            sequences: false,
            materialized_views: false,
            triggers: true,
            schema_diff: false,
            data_compare: true,
            structure_transfer: false,
            explain_plan: true,
            streaming_export: true,
            large_value_chunks: true,
            row_identity: false,
        },
        Clickhouse => Capabilities {
            query_sessions: false,
            writable: true,
            transactions: false,
            schemas: false,
            sql_console: true,
            er: false,
            structure_edit: false,
            views: true,
            functions: true,
            mtls: true,
            native_ddl: true,
            table_designer: false,
            sqlite_rebuild: false,
            constraints: false,
            partitions: true,
            sequences: false,
            materialized_views: true,
            triggers: false,
            schema_diff: false,
            data_compare: true,
            structure_transfer: false,
            explain_plan: true,
            streaming_export: true,
            large_value_chunks: true,
            row_identity: false,
        },
        // Mongo 用 mongo shell 语法、ES 用 REST/SELECT(见各 driver 的 query()),
        // 控制台可用 → sql_console = true。文档库/检索引擎无 SQL 视图/函数/DDL 概念。
        Elasticsearch | Mongodb => Capabilities {
            query_sessions: false,
            writable: true,
            transactions: false,
            schemas: db == Mongodb,
            sql_console: true,
            er: false,
            structure_edit: false,
            views: false,
            functions: false,
            mtls: true,
            native_ddl: false,
            table_designer: false,
            sqlite_rebuild: false,
            constraints: false,
            partitions: false,
            sequences: false,
            materialized_views: false,
            triggers: false,
            schema_diff: false,
            data_compare: false,
            structure_transfer: false,
            explain_plan: false,
            streaming_export: false,
            large_value_chunks: true,
            row_identity: false,
        },
        // KV 存储：无表/视图/函数/DDL 概念，查询控制台走 key glob SCAN。
        Redis => Capabilities {
            query_sessions: false,
            writable: true,
            transactions: false,
            schemas: true,
            sql_console: true,
            er: false,
            structure_edit: false,
            views: false,
            functions: false,
            mtls: true,
            native_ddl: false,
            table_designer: false,
            sqlite_rebuild: false,
            constraints: false,
            partitions: false,
            sequences: false,
            materialized_views: false,
            triggers: false,
            schema_diff: false,
            data_compare: false,
            structure_transfer: false,
            explain_plan: false,
            streaming_export: false,
            large_value_chunks: true,
            row_identity: false,
        },
        // JDBC sidecar：多数为关系型引擎，支持 DDL/视图/函数/约束/序列/触发器/导出/迁移。
        Jdbc => Capabilities {
            query_sessions: false,
            writable: true,
            transactions: false,
            schemas: true,
            sql_console: true,
            er: false,
            structure_edit: false,
            views: true,
            functions: true,
            mtls: true,
            native_ddl: true,
            table_designer: false,
            sqlite_rebuild: false,
            constraints: true,
            partitions: false,
            sequences: true,
            materialized_views: false,
            triggers: true,
            schema_diff: false,
            data_compare: true,
            structure_transfer: true,
            explain_plan: false,
            streaming_export: true,
            large_value_chunks: true,
            row_identity: false,
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ALL_11_FAMILIES: [DatabaseType; 11] = [
        DatabaseType::Postgres,
        DatabaseType::Mysql,
        DatabaseType::Sqlite,
        DatabaseType::Duckdb,
        DatabaseType::Sqlserver,
        DatabaseType::Clickhouse,
        DatabaseType::Elasticsearch,
        DatabaseType::Rqlite,
        DatabaseType::Mongodb,
        DatabaseType::Redis,
        DatabaseType::Jdbc,
    ];

    #[test]
    fn postgres_is_full_featured() {
        let c = capabilities_for(DatabaseType::Postgres);
        assert!(c.schemas && c.er && c.sql_console && c.writable);
        assert!(c.mtls && c.native_ddl && c.table_designer && !c.sqlite_rebuild);
        assert!(c.constraints && c.partitions && c.sequences && c.materialized_views && c.triggers);
        assert!(c.schema_diff && c.data_compare && c.structure_transfer && c.explain_plan);
        assert!(c.streaming_export && c.large_value_chunks && c.row_identity);
    }

    #[test]
    fn redis_has_query_console_but_no_er() {
        let c = capabilities_for(DatabaseType::Redis);
        assert!(c.sql_console && !c.er && !c.native_ddl);
    }

    #[test]
    fn non_relational_stores_have_no_views_functions_or_ddl() {
        for db in [DatabaseType::Redis, DatabaseType::Mongodb, DatabaseType::Elasticsearch] {
            let c = capabilities_for(db);
            assert!(
                !c.views && !c.functions && !c.native_ddl && !c.table_designer && !c.triggers
                    && !c.schema_diff && !c.data_compare && !c.structure_transfer
                    && !c.streaming_export,
                "{db:?} 不应暴露关系型 DDL/对比/迁移能力"
            );
            assert!(c.large_value_chunks);
        }
    }

    #[test]
    fn sqlite_has_views_no_functions_and_exclusive_sqlite_rebuild() {
        let c = capabilities_for(DatabaseType::Sqlite);
        assert!(c.views && !c.functions && c.sqlite_rebuild && c.row_identity && !c.mtls);
        for db in ALL_11_FAMILIES {
            if db != DatabaseType::Sqlite {
                assert!(
                    !capabilities_for(db).sqlite_rebuild,
                    "{db:?} must never advertise sqlite_rebuild"
                );
            }
        }
    }

    #[test]
    fn sqlserver_explicitly_disables_mtls() {
        let c = capabilities_for(DatabaseType::Sqlserver);
        assert!(!c.mtls, "SQL Server (tiberius 0.12.3) must explicitly set mtls = false");
        assert!(c.native_ddl && c.table_designer && c.constraints && c.partitions && c.sequences && c.triggers);
    }

    #[test]
    fn mysql_has_no_schema_namespace_or_sequences() {
        let c = capabilities_for(DatabaseType::Mysql);
        assert!(!c.schemas && !c.sequences && !c.materialized_views);
        assert!(c.mtls && c.native_ddl && c.partitions && c.triggers);
    }

    #[test]
    fn mongodb_and_es_have_sql_console() {
        assert!(capabilities_for(DatabaseType::Mongodb).sql_console);
        assert!(capabilities_for(DatabaseType::Elasticsearch).sql_console);
    }

    #[test]
    fn all_11_protocol_families_serialize_all_25_camel_case_fields() {
        let expected_keys = [
            "querySessions",
            "writable",
            "transactions",
            "schemas",
            "sqlConsole",
            "er",
            "structureEdit",
            "views",
            "functions",
            "mtls",
            "nativeDdl",
            "tableDesigner",
            "sqliteRebuild",
            "constraints",
            "partitions",
            "sequences",
            "materializedViews",
            "triggers",
            "schemaDiff",
            "dataCompare",
            "structureTransfer",
            "explainPlan",
            "streamingExport",
            "largeValueChunks",
            "rowIdentity",
        ];

        for db in ALL_11_FAMILIES {
            let v = serde_json::to_value(capabilities_for(db)).expect("serialize Capabilities");
            let obj = v.as_object().expect("Capabilities must serialize as JSON object");
            assert_eq!(obj.len(), expected_keys.len(), "field count mismatch for {db:?}");
            for key in expected_keys {
                assert!(
                    obj.get(key).is_some_and(|val| val.is_boolean()),
                    "missing or non-bool camelCase field `{key}` for {db:?}"
                );
            }
        }

        // Snapshot invariant check across the remaining families (DuckDB, ClickHouse, Rqlite, JDBC)
        let duck = capabilities_for(DatabaseType::Duckdb);
        assert!(duck.schemas && duck.sequences && !duck.triggers && !duck.mtls && duck.schema_diff);

        let ch = capabilities_for(DatabaseType::Clickhouse);
        assert!(ch.native_ddl && ch.partitions && ch.materialized_views && !ch.constraints && !ch.triggers);

        let rq = capabilities_for(DatabaseType::Rqlite);
        assert!(rq.native_ddl && rq.transactions && rq.triggers && !rq.query_sessions && !rq.sqlite_rebuild);

        let jdbc = capabilities_for(DatabaseType::Jdbc);
        assert!(jdbc.native_ddl && jdbc.schemas && jdbc.sequences && jdbc.triggers && jdbc.structure_transfer && !jdbc.explain_plan);
    }
}
