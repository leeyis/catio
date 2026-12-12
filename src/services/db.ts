import { DATA } from './mockData'
import { isNativeFileDatabase } from './dbConnectionPolicy'
import { invalidateSchemaCache } from './dbMetadata'
import { classifyAiSqlExecution } from './aiSqlExecutionPolicy'
export { getSchema, loadSchemaNamespace, loadExtendedObjects, preferredNamespace, searchSchemaObjects, cancelMetadataSearch, schemaColumnCatalog, invalidateSchemaCache, SCHEMA_INVALIDATED_EVENT } from './dbMetadata'
export type { MetadataSearchResult } from './dbMetadata'
import type { ErRelation, ExtendedObjects, HistoryItem, NativeDdlResult, ObjectDependency, QueryResult, ResultColumn, Snippet, StructConstraint, StructIndexColumn, StructPartition, StructTableOptions, TableStats, TableStructure } from './types'
import type { AuthMethod, JumpConfig } from './ssh'
import type { DbTunnelProfile } from '../state/dbTunnelProfiles'
import type { RedisEdit } from '../components/dbviews/redisEdit'

// Transport: rpc() routes to Tauri invoke (desktop) or POST /api/invoke (server head);
// isServer() lets the mock guard stay `if (!isTauri() && !isServer())` so vitest/dev (which
// set neither flag) keep their mock path unchanged.
import { rpc, isTauri, isServer, subscribe, ensureSubscription } from './transport'

export { dbErrMsg, parseDbError, dbErrKind, dbErrDetails, type StructuredDbError } from './dbError'

// ---- DB engine types ----

export type DbType =
  | 'postgres' | 'mysql' | 'sqlite' | 'duckdb' | 'sqlserver'
  | 'clickhouse' | 'elasticsearch' | 'rqlite' | 'mongodb' | 'redis'
  // Generic JDBC family (Oracle/DB2/Snowflake/…), served by the Java sidecar.
  | 'jdbc'

export type DbTransportConfig =
  | { mode: 'direct' }
  | {
      mode: 'sshTunnel'
      sshHostId?: string
      host: string
      port: number
      user: string
      auth: AuthMethod
      secret?: string
      secondFactor?: string
      privateKey?: string
      jump?: JumpConfig
      proxyCommand?: string
      localPort?: number
      trustHostKey?: string
      trustJumpHostKey?: string
    }
  | {
      mode: 'socks5'
      host: string
      port: number
      username?: string
      password?: string
      localPort?: number
    }
  | {
      mode: 'httpProxy'
      host: string
      port: number
      username?: string
      password?: string
      localPort?: number
    }

export interface TransportTestResult {
  ok: boolean
  latencyMs: number
  mode: string
  localEndpoint?: string
  targetEndpoint: string
  hostKeyFingerprint?: string
}

export interface DbConnectArgs {
  dbType: DbType
  host: string
  port: number
  user: string
  database?: string
  driverProfile?: string
  /** Advanced connection params as a URL query string (e.g.
   *  "authSource=admin&directConnection=true"). Appended by the driver to its
   *  connection URL. Non-secret; persisted in the profile. */
  options?: string
  /** 启用 SSL/TLS。默认关闭(保留无 TLS 路径)。 */
  ssl?: boolean
  /** SSL 模式细化:require / prefer / verify-ca / verify-full / disable。 */
  sslMode?: string
  /** 自定义 CA 证书 PEM 文件路径(校验私有/自签 CA 颁发的服务器证书)。非敏感,可入档案。 */
  caCertPath?: string
  /** 客户端证书 PEM 路径（mTLS，仅 Desktop）。 */
  clientCertPath?: string
  /** 客户端私钥 PEM 路径（mTLS，仅 Desktop）。 */
  clientKeyPath?: string
  /** 是否校验服务器证书。缺省/true=校验;false=接受无效证书(内网/测试)。 */
  sslRejectUnauthorized?: boolean
  /** 可选传输层配置（SSH 隧道 / SOCKS5 / HTTP CONNECT）。 */
  transport?: DbTransportConfig
  /** 内部逻辑 TLS SNI 主机名（隧道重写 host=127.0.0.1 前保留原域名）。 */
  tlsServerName?: string
  /** 默认只读保护（后端 GuardedDriver 强制拦截写操作）。 */
  readOnly?: boolean
  /** 生产环境标记（Vault PROD 标 + 可选画布水印）。 */
  isProduction?: boolean
  /** 生产数据库名单（命中该库名时强制只读）。 */
  productionDatabases?: string[]
  /** 是否允许保存密码到凭据库（false 时必询密码、不写 Keychain）。 */
  savePassword?: boolean
  /** 连接建立超时（秒）。 */
  connectTimeoutSecs?: number
  /** 查询超时（秒，仅透传给支持原生取消的引擎）。 */
  queryTimeoutSecs?: number
  /** 写入超时（秒，超时返 WriteTimeoutUnknownOutcome）。 */
  writeTimeoutSecs?: number
  /** 手动事务超时（秒，默认 300s，不受 ping 刷新，超时自动 ROLLBACK）。 */
  manualTransactionTimeoutSecs?: number
  /** 空闲自动断连时间（秒，排除有活跃会话的连接）。 */
  idleDisconnectSecs?: number
  /** 保活探测周期（秒）。 */
  keepaliveIntervalSecs?: number
  /** 连接建立后自动执行的初始化 SQL。 */
  initScript?: string
  /** 连接级可见数据库/Schema 白名单正则。 */
  visibleDatabasePatterns?: string[]
  /** 自定义 JDBC URL（仅 Desktop）。 */
  customJdbcUrl?: string
  /** 自定义 JDBC 驱动类名（仅 Desktop）。 */
  customJdbcClass?: string
  /** 自定义 JDBC JAR 路径列表（仅 Desktop）。 */
  customJdbcJars?: string[]
  secret?: string
}

export interface WriteUnlockState {
  connId: string
  readOnly: boolean
  isProduction: boolean
  unlocked: boolean
  remainingSecs: number
  expiresAtUnixMs: number | null
  reason: string | null
  auditId: string | null
}

export interface ConnectionParameterItem {
  name: string
  value: string
}

export interface ConnectionParametersInfo {
  connId: string
  dbType: DbType
  driverProfile?: string | null
  host: string
  port: number
  user: string
  database?: string | null
  ssl: boolean
  sslMode?: string | null
  readOnly: boolean
  isProduction: boolean
  productionDatabases: string[]
  connectTimeoutSecs?: number | null
  queryTimeoutSecs?: number | null
  writeTimeoutSecs?: number | null
  manualTransactionTimeoutSecs?: number | null
  idleDisconnectSecs?: number | null
  keepaliveIntervalSecs?: number | null
  visibleDatabasePatterns: string[]
  serverParameters: ConnectionParameterItem[]
}

export interface ConnectionTestInfoEntry {
  key: string
  value: string
}

export interface ConnectionTestInfo {
  version: string
  latencyMs: number
  dbType: DbType
  capabilities: DbCapabilities
  readOnly: boolean
  isProduction: boolean
  tlsActive: boolean
  mtlsConfigured: boolean
  serverInfo: ConnectionTestInfoEntry[]
}

export interface DbCapabilities {
  querySessions?: boolean
  writable: boolean
  transactions: boolean
  schemas: boolean
  sqlConsole: boolean
  er: boolean
  structureEdit: boolean
  /** 引擎是否有"视图"概念 — 无则在 schema 树中隐藏 Views 节点（Redis/Mongo/ES 为 false）。 */
  views: boolean
  /** 引擎是否有"存储函数/过程"概念 — 无则隐藏 Functions 节点（SQLite/Rqlite/Mongo/ES/Redis 为 false）。 */
  functions: boolean
  /** 客户端证书 mTLS 支持（SQL Server tiberius 为 false）。 */
  mtls?: boolean
  /** 是否支持原生/关系型 DDL 内省（Mongo/ES/Redis 为 false）。 */
  nativeDdl?: boolean
  /** 是否支持多变更表结构设计器。 */
  tableDesigner?: boolean
  /** 是否支持 SQLite 安全表重建流水线（仅 SQLite 为 true）。 */
  sqliteRebuild?: boolean
  /** 是否支持表级约束与可靠主键（CHECK/UNIQUE/PK）。 */
  constraints?: boolean
  /** 是否支持分区元数据。 */
  partitions?: boolean
  /** 是否支持序列对象。 */
  sequences?: boolean
  /** 是否支持物化视图。 */
  materializedViews?: boolean
  /** 是否支持触发器。 */
  triggers?: boolean
  /** 是否支持跨库 Schema Diff。 */
  schemaDiff?: boolean
  /** 是否支持批量 Data Compare。 */
  dataCompare?: boolean
  /** 是否支持多对象结构+数据迁移。 */
  structureTransfer?: boolean
  /** 是否支持执行计划 EXPLAIN。 */
  explainPlan?: boolean
  /** 是否支持流式导出。 */
  streamingExport?: boolean
  /** 是否支持大字段流式分块读写。 */
  largeValueChunks?: boolean
  /** 是否支持无主键表的物理行标识（PG ctid / SQLite _rowid_ 等）。 */
  rowIdentity?: boolean
}

export interface DbConnectResult {
  connId: string
  version: string
  capabilities: DbCapabilities
}

// ---- Connection lifecycle ----

// `name` is the profile display name, threaded through as a top-level sibling of `args` so the
// server head can label the connection (for the per-user MCP tools' list_connections). Additive:
// desktop ignores the extra kwarg; callers (sidebar/home/modal connect) pass the display name.
export async function dbConnect(args: DbConnectArgs, name?: string): Promise<DbConnectResult> {
  if (!isTauri() && !isServer()) throw new Error('dbConnect requires the Tauri runtime')
  const result=await rpc<DbConnectResult>('db_connect', { args, name })
  invalidateSchemaCache(result.connId,{announce:false});return result
}

/** The non-secret subset of DbConnectArgs a saved profile carries (id/name etc. omitted). */
export type DbConnectProfileLike = Omit<DbConnectArgs, 'secret' | 'transport' | 'tlsServerName'> & {
  transport?: DbTunnelProfile | DbTransportConfig
}

function normalizeTransportForConnect(
  raw?: DbTunnelProfile | DbTransportConfig,
): DbTransportConfig | undefined {
  if (!raw || raw.mode === 'direct') return undefined
  if (raw.mode === 'sshTunnel') {
    const r = raw as Record<string, unknown>
    const host = typeof r.host === 'string' ? r.host : ''
    const port = typeof r.port === 'number' && r.port > 0 ? r.port : 22
    const user = typeof r.user === 'string' ? r.user : ''
    const auth = (r.auth as AuthMethod | undefined) ?? { method: 'password' }
    if (!host && !r.sshHostId) return undefined
    return {
      mode: 'sshTunnel',
      ...(typeof r.sshHostId === 'string' && r.sshHostId ? { sshHostId: r.sshHostId } : {}),
      host,
      port,
      user,
      auth,
      ...(typeof r.secret === 'string' && r.secret ? { secret: r.secret } : {}),
      ...(typeof r.secondFactor === 'string' && r.secondFactor ? { secondFactor: r.secondFactor } : {}),
      ...(r.jump ? { jump: r.jump as JumpConfig } : {}),
      ...(typeof r.proxyCommand === 'string' && r.proxyCommand ? { proxyCommand: r.proxyCommand } : {}),
      ...(typeof r.localPort === 'number' && r.localPort > 0 ? { localPort: r.localPort } : {}),
      ...(typeof r.trustHostKey === 'string' && r.trustHostKey ? { trustHostKey: r.trustHostKey } : {}),
      ...(typeof r.trustJumpHostKey === 'string' && r.trustJumpHostKey ? { trustJumpHostKey: r.trustJumpHostKey } : {}),
    }
  }
  const r = raw as Record<string, unknown>
  const host = typeof r.host === 'string' ? r.host : typeof r.proxyHost === 'string' ? r.proxyHost : ''
  const defaultPort = raw.mode === 'socks5' ? 1080 : 8080
  const port =
    typeof r.port === 'number' && r.port > 0
      ? r.port
      : typeof r.proxyPort === 'number' && r.proxyPort > 0
        ? r.proxyPort
        : defaultPort
  const username =
    typeof r.username === 'string' && r.username
      ? r.username
      : typeof r.proxyUsername === 'string' && r.proxyUsername
        ? r.proxyUsername
        : undefined
  const password = typeof r.password === 'string' && r.password ? r.password : undefined
  const localPort = typeof r.localPort === 'number' && r.localPort > 0 ? r.localPort : undefined
  if (!host) return undefined
  return {
    mode: raw.mode,
    host,
    port,
    ...(username ? { username } : {}),
    ...(password ? { password } : {}),
    ...(localPort ? { localPort } : {}),
  }
}

/**
 * Build the `dbConnect` args from a saved profile + an in-memory secret (+ optional
 * runtime transport with resolved Vault host / transient secrets). Centralises
 * the field threading so EVERY connect path (sidebar/home direct-connect AND the
 * modal) carries the SAME fields — driverProfile/options, SSL/TLS, AND transport.
 */
export function dbConnectArgsFromProfile(
  profile: DbConnectProfileLike,
  secret?: string,
  runtimeTransport?: DbTransportConfig,
): DbConnectArgs {
  const sharedSafety: Partial<DbConnectArgs> = {
    ...(profile.readOnly ? { readOnly: true } : {}),
    ...(profile.isProduction ? { isProduction: true } : {}),
    ...(profile.productionDatabases?.length ? { productionDatabases: profile.productionDatabases } : {}),
    ...(profile.savePassword === false ? { savePassword: false } : {}),
    ...(profile.connectTimeoutSecs ? { connectTimeoutSecs: profile.connectTimeoutSecs } : {}),
    ...(profile.queryTimeoutSecs ? { queryTimeoutSecs: profile.queryTimeoutSecs } : {}),
    ...(profile.writeTimeoutSecs ? { writeTimeoutSecs: profile.writeTimeoutSecs } : {}),
    ...(profile.manualTransactionTimeoutSecs ? { manualTransactionTimeoutSecs: profile.manualTransactionTimeoutSecs } : {}),
    ...(profile.idleDisconnectSecs ? { idleDisconnectSecs: profile.idleDisconnectSecs } : {}),
    ...(profile.keepaliveIntervalSecs ? { keepaliveIntervalSecs: profile.keepaliveIntervalSecs } : {}),
    ...(profile.initScript?.trim() ? { initScript: profile.initScript } : {}),
    ...(profile.visibleDatabasePatterns?.length ? { visibleDatabasePatterns: profile.visibleDatabasePatterns } : {}),
  }
  if (isNativeFileDatabase(profile.dbType)) {
    return { dbType: profile.dbType, host: profile.host, port: 0, user: '', ...sharedSafety }
  }
  const transport = runtimeTransport && runtimeTransport.mode !== 'direct'
    ? runtimeTransport
    : normalizeTransportForConnect(profile.transport)
  return {
    dbType: profile.dbType,
    ...(profile.driverProfile ? { driverProfile: profile.driverProfile } : {}),
    ...(profile.options ? { options: profile.options } : {}),
    host: profile.host,
    port: profile.port,
    user: profile.user,
    ...(profile.database ? { database: profile.database } : {}),
    ...(profile.ssl ? { ssl: true } : {}),
    ...(profile.sslMode ? { sslMode: profile.sslMode } : {}),
    ...(profile.caCertPath ? { caCertPath: profile.caCertPath } : {}),
    ...(profile.clientCertPath ? { clientCertPath: profile.clientCertPath } : {}),
    ...(profile.clientKeyPath ? { clientKeyPath: profile.clientKeyPath } : {}),
    ...(profile.sslRejectUnauthorized === false ? { sslRejectUnauthorized: false } : {}),
    ...(profile.customJdbcUrl ? { customJdbcUrl: profile.customJdbcUrl } : {}),
    ...(profile.customJdbcClass ? { customJdbcClass: profile.customJdbcClass } : {}),
    ...(profile.customJdbcJars?.length ? { customJdbcJars: profile.customJdbcJars } : {}),
    ...sharedSafety,
    ...(transport ? { transport } : {}),
    ...(secret ? { secret } : {}),
  }
}

/** Result of an ephemeral connectivity test — mirrors Rust `TestConnResult` (camelCase). */
export interface TestConnResult {
  version: string
  latencyMs: number
}

/**
 * Run a real, ephemeral connection test against the given args. Builds a driver,
 * pings the server for its version, and reports round-trip latency. Requires the
 * Tauri runtime; throws outside it (there is no meaningful mock for a live test).
 */
export async function testConnection(args: DbConnectArgs): Promise<TestConnResult> {
  if (!isTauri() && !isServer()) throw new Error('测试连接需要 Tauri 运行时')
  return rpc<TestConnResult>('db_test_connection', { args })
}

/**
 * Run an ephemeral transport connectivity test (SSH tunnel / SOCKS5 / HTTP CONNECT)
 * to `targetHost:targetPort` without creating a DB connection or leaving any port bound.
 */
export async function testTransport(
  transport: DbTransportConfig,
  targetHost: string,
  targetPort: number,
): Promise<TransportTestResult> {
  if (!isTauri() && !isServer()) throw new Error('测试传输需要 Tauri 运行时')
  return rpc<TransportTestResult>('db_test_transport', { transport, targetHost, targetPort })
}

export async function dbDisconnect(connId: string): Promise<void> {
  if (!isTauri() && !isServer()) throw new Error('dbDisconnect requires the Tauri runtime')
  try {return await rpc('db_disconnect', { connId })} finally {invalidateSchemaCache(connId)}
}

// ---- Query ----

function mockQueryResult(): QueryResult {
  const columns: ResultColumn[] = DATA.ordersColumns.map(c => ({
    name: c.name, type: c.type, pk: c.pk, fk: c.fk, icon: c.icon,
  }))
  const keys = DATA.ordersColumns.map(c => c.name)
  const rows: unknown[][] = DATA.ordersRows.map(
    r => keys.map(k => (r as unknown as Record<string, unknown>)[k]),
  )
  return { columns, rows }
}

/** Connection metadata recorded alongside a query's history entry. Lets the
 *  history panel show a friendly name and filter by database type even after the
 *  connection is closed. */
export interface QueryHistoryMeta {
  name?: string
  engine?: string
  profileId?: string
}

export async function runQuery(connId: string, sql: string, defaultNamespace?: string, meta?: QueryHistoryMeta, maxRows?: number, execution?: { executionId: string; timeoutMs?: number; querySessionId?: string }): Promise<QueryResult> {
  if (!isTauri() && !isServer()) return mockQueryResult()
  const args: Record<string, unknown> = { connId, sql }
  if (defaultNamespace) args.defaultNamespace = defaultNamespace
  if (meta?.name) args.connName = meta.name
  if (meta?.engine) args.engine = meta.engine
  if (meta?.profileId) args.profileId = meta.profileId
  if (maxRows != null) args.maxRows = maxRows
  if (execution?.querySessionId) args.querySessionId = execution.querySessionId
  if (execution) { args.executionId = execution.executionId; if (execution.timeoutMs != null) args.timeoutMs = execution.timeoutMs }
  const result=await rpc<QueryResult>('db_query', args)
  if(['schema_change','dangerous'].includes(classifyAiSqlExecution(sql).category))invalidateSchemaCache(connId)
  return result
}

/** Split using the backend's tested dialect parser (quotes, comments, dollar bodies). */
export async function splitQuery(connId: string, sql: string): Promise<string[]> {
  if (!isTauri() && !isServer()) return [sql]
  return rpc<string[]>('db_split_query', { connId, sql })
}

/** Request a real, execution-scoped interrupt. The runQuery promise is the terminal result. */
export async function cancelQuery(connId: string, executionId: string, querySessionId?: string): Promise<void> {
  if (!isTauri() && !isServer()) return
  return rpc('db_cancel_query', { connId, executionId, ...(querySessionId ? {querySessionId} : {}) })
}

/**
 * Execute a batch of statements (e.g. Data Compare's sync SQL) on `connId` inside one
 * transaction — any error rolls the whole batch back. Returns rows affected. Throws outside
 * Tauri and for engines without transactional batch support (Unsupported).
 */
export async function execSyncBatch(connId: string, statements: string[]): Promise<number> {
  if (!isTauri() && !isServer()) throw new Error('执行需要 Tauri 运行时')
  return rpc<number>('db_exec_batch', { connId, statements })
}

/**
 * Return a non-executing plan in the same selected namespace/physical session.
 * PG/MySQL/DuckDB return JSON; SQLite/rqlite return QUERY PLAN rows. The backend
 * rejects scripts and mutating sources before building the dialect-specific SQL.
 * Throws outside Tauri/server (no meaningful mock for a real plan).
 */
export async function runExplain(connId: string, sql: string, defaultNamespace?: string, querySessionId?: string): Promise<QueryResult> {
  if (!isTauri() && !isServer()) throw new Error('执行计划需要 Tauri 运行时')
  const args: Record<string, unknown> = { connId, sql }
  // 沿用选中的 schema/库执行 EXPLAIN,否则后端落连接默认库,对未限定库名的查询报表不存在。
  if (defaultNamespace) args.defaultNamespace = defaultNamespace
  if (querySessionId) args.querySessionId=querySessionId
  return rpc<QueryResult>('db_explain', args)
}

// ---- Edits (DML preview / apply) ----

/** A single row mutation. Mirrors the Rust `EditRequest` (camelCase via serde). */
export interface EditRequest {
  schema?: string
  table: string
  kind: 'update' | 'insert' | 'delete'
  /** Primary-key columns → values, used to key the WHERE clause. */
  pk: [string, unknown][]
  /** Edited columns → new values (the SET / VALUES payload). */
  cells: [string, unknown][]
  binaryColumns?: string[]
  binaryPkColumns?: string[]
  /** Original cell values captured before editing for transactional optimistic locking. */
  originalCells?: [string, unknown][]
  /** Column names in `originalCells` whose values are binary (0x-hex). */
  binaryOriginalColumns?: string[]
}

/**
 * Render (but do not run) the SQL for a single edit — the preview "gate" the UI
 * shows before applying. Requires the Tauri runtime; outside Tauri returns a
 * stub string so the editing UI stays demoable in the browser.
 */
export async function previewDml(connId: string, req: EditRequest): Promise<string> {
  if (!isTauri() && !isServer()) return '-- preview requires the Tauri runtime'
  return rpc<string>('db_preview_dml', { connId, req })
}

/**
 * Apply a batch of edits in one shot, returning the number of rows affected.
 * Requires the Tauri runtime; outside Tauri it is a no-op returning 0 so the
 * mock/demo flow does not crash.
 */
export async function applyEdits(connId: string, reqs: EditRequest[]): Promise<number> {
  if (!isTauri() && !isServer()) return 0
  return rpc<number>('db_apply_edits', { connId, reqs })
}

// ---- Object administration (drop / rename / truncate / duplicate) ----

/** Top-level database object kinds that can be dropped/renamed (mirrors Rust `DatabaseObjectType`). */
export type DbObjectType = 'TABLE' | 'VIEW' | 'PROCEDURE' | 'FUNCTION' | 'MATERIALIZED_VIEW' | 'SEQUENCE'

/**
 * Drop a database object (table/view/procedure/function/materialized view/sequence). The backend generates
 * dialect-correct `DROP <kind>` SQL and executes it, returning rows affected.
 * Destructive — the UI gates this behind a typed confirmation. Throws outside Tauri.
 */
export async function dropObject(connId: string, objectType: DbObjectType, schema: string | undefined, name: string): Promise<number> {
  if (!isTauri() && !isServer()) throw new Error('删除对象需要 Tauri 运行时')
  return rpc<number>('db_drop_object', { connId, objectType, schema, name })
}

/** Table child-object kinds that can be dropped (mirrors Rust `TableChildObjectType`). */
export type TableChildObjectKind = 'COLUMN' | 'INDEX' | 'FOREIGN_KEY' | 'TRIGGER' | 'CONSTRAINT' | 'PARTITION'

/**
 * Drop a table's child object (index/foreign key/trigger; columns go through the
 * structure-tab DDL flow). The backend generates dialect-correct DROP/ALTER SQL and
 * executes it, returning rows affected. Destructive — the UI gates this behind a
 * typed confirmation. Throws outside Tauri.
 */
export async function dropTableChildObject(connId: string, objectType: TableChildObjectKind, schema: string | undefined, table: string, name: string): Promise<number> {
  if (!isTauri() && !isServer()) throw new Error('删除子对象需要 Tauri 运行时')
  return rpc<number>('db_drop_table_child_object', { connId, objectType, schema, table, name })
}

/**
 * Rename a database object (table/view; procedures/functions only on engines that
 * support it). The backend rejects unsupported engine/kind combinations. Throws
 * outside Tauri.
 */
export async function renameObject(connId: string, objectType: DbObjectType, schema: string | undefined, oldName: string, newName: string): Promise<number> {
  if (!isTauri() && !isServer()) throw new Error('重命名对象需要 Tauri 运行时')
  return rpc<number>('db_rename_object', { connId, objectType, schema, oldName, newName })
}

/**
 * Truncate a table (delete all rows). SQLite/Rqlite/DuckDB degrade to DELETE FROM.
 * Destructive — gated behind a typed confirmation in the UI. Throws outside Tauri.
 */
export async function truncateTable(connId: string, schema: string | undefined, table: string): Promise<number> {
  if (!isTauri() && !isServer()) throw new Error('清空表需要 Tauri 运行时')
  return rpc<number>('db_truncate_table', { connId, schema, table })
}

/**
 * Duplicate a table's structure (no data) into a new empty table. Throws outside Tauri.
 */
export async function duplicateTableStructure(connId: string, schema: string | undefined, source: string, target: string): Promise<number> {
  if (!isTauri() && !isServer()) throw new Error('复制表结构需要 Tauri 运行时')
  return rpc<number>('db_duplicate_table_structure', { connId, schema, source, target })
}

/** Paginated query — same shape as runQuery but with limit/offset windowing. */
export async function queryPage(connId: string, sql: string, limit: number, offset: number, defaultNamespace?: string, querySessionId?: string): Promise<QueryResult> {
  if (!isTauri() && !isServer()) return mockQueryResult()
  const args: Record<string, unknown> = { connId, sql, limit, offset }
  if (defaultNamespace) args.defaultNamespace = defaultNamespace
  if (querySessionId) args.querySessionId=querySessionId
  return rpc<QueryResult>('db_query_page', args)
}

/**
 * Dialect-correct paginated table preview. The backend builds a
 * `SELECT * FROM <qualified table>` with engine-aware identifier quoting and
 * pagination (so MySQL/SQLite/SQLServer/ClickHouse etc. work, not just PG).
 * `schema` is dropped server-side when the engine has no schema namespace.
 * Falls back to mock outside Tauri.
 */
export async function tablePreview(
  connId: string, schema: string | undefined, table: string, limit: number, offset: number,
): Promise<QueryResult> {
  if (!isTauri() && !isServer()) return mockQueryResult()
  return rpc<QueryResult>('db_table_preview', { connId, schema, table, limit, offset })
}

/**
 * 服务端 WHERE / ORDER BY 的表数据查询（对齐 dbx 网格的 whereFilterInput/orderByInput）。
 * 后端用 `build_table_query_sql` 拼方言正确的 `SELECT * FROM <qualified> [WHERE] [ORDER BY]`
 * + 分页后执行（仅 SQL 引擎；非 SQL 引擎后端拒绝）。`whereClause`/`orderBy` 为用户输入的
 * SQL 片段，空白片段后端不拼对应子句。非 Tauri 回落 mock。
 */
export async function tableQuery(
  connId: string, schema: string | undefined, table: string,
  whereClause: string | undefined, orderBy: string | undefined,
  limit: number, offset: number,
): Promise<QueryResult> {
  if (!isTauri() && !isServer()) return mockQueryResult()
  return rpc<QueryResult>('db_table_query', {
    connId, schema, table, whereClause, orderBy, limit, offset,
  })
}

/**
 * Write `contents` to an absolute `path` on disk via the backend. Used by the
 * grid's CSV/JSON export (the webview `<a download>` is a no-op inside Tauri).
 * No-op outside Tauri — the caller keeps the Blob-download fallback for the demo.
 */
// Desktop-only: writes to the user's local disk. Over web the caller keeps its Blob-download
// fallback (the file belongs on the user's machine, not the server), so server mode no-ops here.
export async function exportFile(path: string, contents: string): Promise<void> {
  if (!isTauri()) return
  return rpc('export_file', { path, contents })
}

/**
 * 把列 + 行导出为 .xlsx。二进制在后端构建并直接写盘(不把字节当字符串过 IPC):
 * 前端选好路径后把列名/行(JSON 值)传给后端 db_export_xlsx(纯函数已单测)。
 */
export async function exportXlsx(args: {
  columns: string[]; rows: unknown[][]; sheetName?: string; path: string
}): Promise<void> {
  if (!isTauri()) throw new Error('exportXlsx requires the Tauri runtime')
  return rpc('db_export_xlsx', {
    columns: args.columns, rows: args.rows, sheetName: args.sheetName, path: args.path,
  })
}

/**
 * Server mode: build the .xlsx server-side and return its bytes (base64-decoded) so the browser
 * can save it via a Blob download — the desktop path writes to a server-side path, which is
 * meaningless for a remote browser.
 */
export async function exportXlsxBytes(args: { columns: string[]; rows: unknown[][]; sheetName?: string }): Promise<Uint8Array> {
  const b64 = await rpc<string>('db_export_xlsx_bytes', { columns: args.columns, rows: args.rows, sheetName: args.sheetName })
  const bin = atob(b64)
  const bytes = new Uint8Array(bin.length)
  for (let i = 0; i < bin.length; i++) bytes[i] = bin.charCodeAt(i)
  return bytes
}

/**
 * Whole-database SQL export: DDL (supplied per table) + data INSERT batches.
 * The frontend gathers the per-table DDL (its structure-panel logic) and passes
 * it as `tableDdls`; the backend pages through rows and assembles the script.
 */
export async function exportDatabaseSql(args: {
  connId: string; database: string; schema: string; selectedTables: string[];
  tableDdls: Record<string, string>; includeStructure: boolean; includeData: boolean;
  batchSize?: number; rowLimit?: number;
}): Promise<string> {
  if (!isTauri() && !isServer()) throw new Error('exportDatabaseSql requires the Tauri runtime')
  return rpc<string>('db_export_database', args)
}

// ---- 表数据导入（CSV/TSV/JSON → 批量 INSERT）----

/** 一对源列→目标列映射（目标为空串=跳过该列）。 */
export interface ImportColumnMapping { sourceColumn: string; targetColumn: string }

export type ImportEncoding = 'utf-8' | 'gbk' | 'gb18030' | 'utf-16le' | 'shift_jis'
export type ImportTargetMode = 'existing' | 'createNewTable'
export type ImportConflictStrategy = 'abort' | 'skip' | 'upsert'

export interface InferredColumn {
  name: string
  inferredType: string
  sqlType: string
  nullable: boolean
}

export interface ImportErrorRow {
  rowNumber: number
  error: string
  values: unknown[]
}

export interface ImportParseOptions {
  delimiter?: string
  headerRow: number
  dataStartRow: number
  trimValues: boolean
  emptyStringAsNull: boolean
  encoding?: ImportEncoding | string
  sheetName?: string
  endRow?: number
}

/** 导入文件预览：列 + 样本行（后端按 50 行截断）+ 总行数 + Excel Sheet 清单 + 自动推断列。 */
export interface ImportPreview {
  /** SHA-256 of source bytes, format and canonical parsing options; not a saved job. */
  sourceFingerprint?: string
  parseOptions?: ImportParseOptions | null
  binaryCells?: import('./types').BinaryCell[] | null
  fileName: string
  fileType: string
  sizeBytes: number
  columns: string[]
  rows: unknown[][]
  totalRows: number
  truncated: boolean
  sheetNames?: string[]
  activeSheet?: string
  inferredColumns?: InferredColumn[]
}

export interface ImportSummary {
  rowsImported: number
  totalRows: number
  rowsFailed?: number
  rowsSkipped?: number
  errorRows?: ImportErrorRow[]
  errorRowsTruncated?: boolean
  errorCsvDownloadToken?: string
  errorCsvDownloadUrl?: string
  errorCsvContent?: string
  operationId?: string
  usedCopy?: boolean
  createdTable?: boolean
}

/** 读取并预览导入文件（解析在后端 table_import，纯函数已单测）。 */
export async function importPreview(
  filePath: string,
  parseOptions?: ImportParseOptions,
  dbType?: string,
): Promise<ImportPreview> {
  if (!isTauri()) throw new Error('importPreview requires the Tauri runtime')
  return rpc<ImportPreview>('db_import_preview', {
    filePath,
    parseOptions,
    ...(dbType ? { dbType } : {}),
  })
}

/** 按列映射把文件导入目标表。mode: 'append' | 'truncate'。 */
export async function importTable(args: {
  connId: string; schema?: string; table: string; filePath: string;
  mappings: ImportColumnMapping[]; mode: 'append' | 'truncate'; batchSize?: number;
  allowDestructive?: boolean; parseOptions?: ImportParseOptions; sourceFingerprint?: string;
  targetMode?: ImportTargetMode; createColumns?: InferredColumn[];
  conflictStrategy?: ImportConflictStrategy; conflictKeys?: string[];
  continueOnError?: boolean; operationId?: string;
}): Promise<ImportSummary> {
  if (!isTauri()) throw new Error('importTable requires the Tauri runtime')
  return rpc<ImportSummary>('db_import_table', args)
}

/** Browser import sends bounded file bytes to the current authenticated server, never a server path. */
export interface BrowserImportFile { fileName: string; dataBase64: string }
export async function importPreviewBytes(
  file: BrowserImportFile,
  parseOptions?: ImportParseOptions,
  dbType?: string,
): Promise<ImportPreview> {
  if (!isServer()) throw new Error('Browser import requires server mode')
  return rpc<ImportPreview>('db_import_preview_bytes', {
    ...file,
    parseOptions,
    ...(dbType ? { dbType } : {}),
  })
}
export async function importTableBytes(args: BrowserImportFile & {
  connId: string; schema?: string; table: string; mappings: ImportColumnMapping[];
  mode: 'append' | 'truncate'; batchSize?: number; allowDestructive?: boolean;
  parseOptions?: ImportParseOptions; sourceFingerprint?: string;
  targetMode?: ImportTargetMode; createColumns?: InferredColumn[];
  conflictStrategy?: ImportConflictStrategy; conflictKeys?: string[];
  continueOnError?: boolean; operationId?: string;
}): Promise<ImportSummary> {
  if (!isServer()) throw new Error('Browser import requires server mode')
  return rpc<ImportSummary>('db_import_table_bytes', { ...args })
}

// ---- 跨库/跨表数据迁移（源表 → 列映射 → 按模式写目标表）----

/** 迁移写入模式：追加 / 先清空再写 / 按键 upsert。与后端 TransferMode 一致（camelCase）。 */
export type TransferMode = 'append' | 'overwrite' | 'upsert'

/** 一对源列→目标列映射（目标为空串=跳过该列，不迁移）。 */
export interface TransferColumnMapping { sourceColumn: string; targetColumn: string }

export interface TransferSummary { rowsTransferred: number }

/**
 * 把源连接的一张表按列映射迁移到目标连接的目标表。
 * 映射 / 模式 / 写 SQL 生成在后端纯函数（transfer.rs，已单测）；编排逐批读写走驱动 I/O。
 */
export async function transferTable(args: {
  sourceConnId: string; sourceSchema?: string; sourceTable: string
  targetConnId: string; targetSchema?: string; targetTable: string
  mappings: TransferColumnMapping[]; mode: TransferMode
  upsertKeys?: string[]; batchSize?: number
  /** Overwrite（破坏性，会清空目标表）须显式确认后置 true，否则后端拒绝执行。 */
  allowDestructive?: boolean
}): Promise<TransferSummary> {
  if (!isTauri() && !isServer()) throw new Error('transferTable requires the Tauri runtime')
  return rpc<TransferSummary>('db_transfer_table', args)
}

// ---- SQL 文件批量执行（选文件 → 后端按方言切分 → 逐句执行 + 进度/错误恢复 + 取消）----

import type { SqlFileProgress } from '../components/dbviews/sqlFileRun'

/** SQL 文件预览：文件名 / 大小 / 按目标方言切分后的语句数。 */
export interface SqlFilePreview {
  fileName: string
  sizeBytes: number
  statementCount: number
  fingerprint?: string
  encoding?: string
  includedFiles?: string[]
}
export interface SqlFileBytes { fileName: string; dataBase64: string }
export async function sqlFilePreviewBytes(connId: string, file: SqlFileBytes): Promise<SqlFilePreview> {
  if (!isServer()) throw new Error("SQL byte uploads require server mode")
  return rpc<SqlFilePreview>("db_sql_file_preview_bytes", {connId,...file})
}

/** 读 SQL 文件并按目标连接方言切分，返回预览（文件名/大小/语句数）。 */
export async function sqlFilePreview(connId: string, filePath: string): Promise<SqlFilePreview> {
  if (!isTauri()) throw new Error('sqlFilePreview requires the Tauri runtime')
  return rpc<SqlFilePreview>('db_sql_file_preview', { connId, filePath })
}

/**
 * 执行整个 SQL 文件。进度经 `db://sql-file-progress` 事件推送（见 onSqlFileProgress）。
 * continueOnError=true 时单句失败继续，否则中止。executionId 由调用方生成，用于取消。
 */
export async function runSqlFile(args: {
  executionId: string; connId: string; filePath: string; continueOnError: boolean;
  expectedFingerprint?: string; webFile?: SqlFileBytes;
  selectedTables?: string[]; operationId?: string;
}): Promise<SqlFileProgress> {
  const {webFile,filePath,...request}=args
  if(isServer()&&!isTauri()) {
    if(!webFile)throw new Error('Choose and preview a browser SQL file before running')
    return rpc<SqlFileProgress>('db_run_sql_file_bytes', {...request,...webFile}).finally(()=>invalidateSchemaCache(args.connId))
  }
  if (!isTauri()) throw new Error('runSqlFile requires the Tauri runtime')
  return rpc<SqlFileProgress>('db_run_sql_file', { req: {...request,filePath} }).finally(()=>invalidateSchemaCache(args.connId))
}

/** 取消正在执行的 SQL 文件批量任务。 */
export async function cancelSqlFile(executionId: string, connId: string): Promise<void> {
  if (!isTauri() && !isServer()) return
  return rpc<void>('db_cancel_sql_file', { executionId, connId })
}

/**
 * 监听 SQL 文件执行进度。Web 先等待服务端订阅回执；事件由后端按登录用户隔离。
 * 最终 RPC 也返回实际终态，事件丢失不能被误称成功或触发自动重放。
 */
export async function onSqlFileProgress(cb: (p: SqlFileProgress) => void): Promise<() => void> {
  if (!isTauri() && !isServer()) return () => {}
  const off=await subscribe('db://sql-file-progress', payload=>cb(payload as SqlFileProgress))
  try { if(isServer()&&!isTauri())await ensureSubscription('db://sql-file-progress'); return off }
  catch(error){off();throw error}
}

// ---- History & saved snippets ----

export interface HistoryFilter {
  status?: 'all' | 'success' | 'failed'
  activityKind?: 'all' | 'query' | 'data_change' | 'schema_change' | 'import' | 'transfer'
  sinceTs?: number
  untilTs?: number
  keyword?: string
  profileId?: string
  engine?: string
}

/** Execution history for a connection (most-recent first). Falls back to mock outside Tauri. */
export async function getHistory(connId: string, filter?: HistoryFilter): Promise<HistoryItem[]> {
  if (!isTauri() && !isServer()) return DATA.history
  // The backend stores `when` as unix-epoch seconds (a string). Convert it to a
  // sortable `ts` and a readable time-of-day so DB rows interleave with the SSH
  // command history in the unified panel.
  const raw = await rpc<HistoryItem[]>('db_history', {
    connId,
    ...(filter ? { filter } : {}),
  })
  return raw.map(h => {
    const secs = Number(h.when)
    return Number.isFinite(secs) && secs > 0
      ? { ...h, ts: secs, when: new Date(secs * 1000).toLocaleTimeString() }
      : h
  })
}

/** Clear the persisted DB query history. No-op outside Tauri. */
export async function clearDbHistory(): Promise<void> {
  if (!isTauri() && !isServer()) return
  return rpc('db_clear_history')
}

/** Delete a single persisted DB history entry by id. No-op outside Tauri. */
export async function deleteDbHistory(id: string): Promise<void> {
  if (!isTauri() && !isServer()) return
  return rpc('db_delete_history', { id })
}

/** Delete all persisted DB history for a saved profile (on profile delete). No-op outside Tauri. */
export async function deleteDbHistoryForProfile(profileId: string): Promise<void> {
  if (!isTauri() && !isServer()) return
  return rpc('db_delete_history_for_profile', { profileId })
}

/** Saved SQL snippets. Falls back to mock outside Tauri. */
export async function getSnippets(): Promise<Snippet[]> {
  if (!isTauri() && !isServer()) return DATA.snippets
  return rpc<Snippet[]>('db_snippets')
}

/** Persist a snippet (append, or update by id). No-op outside Tauri. */
export async function saveSnippet(snippet: Snippet): Promise<void> {
  if (!isTauri() && !isServer()) return
  return rpc('db_save_snippet', { snippet })
}

// ---- Schema introspection ----


/**
 * Real structure of a single table: columns, indexes, foreign keys (and a
 * comment) — used by the Structure tab. Mirrors the Rust `TableStructure`
 * (camelCase via serde). Outside Tauri falls back to the seeded mock structure
 * so the demo stays pixel-identical.
 */
export async function tableStructure(connId: string, schema: string, table: string): Promise<TableStructure> {
  if (!isTauri() && !isServer()) return DATA.tableStructures[table] ?? DATA.tableStructures['orders']
  // The Rust db_table_structure returns a slightly different shape (typeName, index
  // `columns`, fk `column`/`references`) — map it onto the frontend TableStructure
  // so StructureView renders the real data. The backend now carries column- and
  // table-level `comment` (empty for engines without native comments); thread it
  // through so the 备注 column and table comment actually show real values.
  const raw = await rpc<{
    comment?: string
    columns: { name: string; typeName: string; nullable: boolean; default: string | null; key: string; comment?: string }[]
    indexes: { name: string; columns: string; unique: boolean; method: string; columnDefs?: StructIndexColumn[]; predicate?: string | null }[]
    fks: { column: string; references: string; onDelete: string; onUpdate: string; constraintName?: string | null }[]
    triggers?: { name: string; timing?: string | null; event?: string | null }[]
    constraints?: StructConstraint[]
    partitions?: StructPartition[]
    options?: StructTableOptions | null
  }>('db_table_structure', { connId, schema, table })
  return {
    comment: raw.comment ?? '',
    columns: (raw.columns ?? []).map(c => ({
      name: c.name, type: c.typeName, nullable: c.nullable, default: c.default ?? null,
      key: (c.key === 'PK' || c.key === 'FK' || c.key === 'UNI' ? c.key : ''), extra: '', comment: c.comment ?? '',
    })),
    indexes: (raw.indexes ?? []).map(i => ({
      name: i.name,
      cols: i.columns,
      unique: i.unique,
      method: i.method,
      ...(i.columnDefs ? { columnDefs: i.columnDefs } : {}),
      ...(i.predicate !== undefined ? { predicate: i.predicate } : {}),
    })),
    fks: (raw.fks ?? []).map(f => ({
      col: f.column, ref: f.references, onDelete: f.onDelete, onUpdate: f.onUpdate,
      name: f.constraintName ?? undefined,
    })),
    triggers: (raw.triggers ?? []).map(t => ({ name: t.name, timing: t.timing ?? undefined, event: t.event ?? undefined })),
    constraints: raw.constraints ?? [],
    partitions: raw.partitions ?? [],
    options: raw.options ?? null,
  }
}

/**
 * Bulk column names for a schema: `[table, columns][]`, used to feed live
 * column-name autocomplete in the SQL editor. Outside Tauri returns `[]`
 * (the mock path derives columns from DATA.tableStructures instead).
 */
export async function schemaColumns(connId: string, schema: string): Promise<[string, string[]][]> {
  if (!isTauri() && !isServer()) return []
  return rpc<[string, string[]][]>('db_schema_columns', { connId, schema })
}

/**
 * Stored function/procedure names in a schema, used to populate the schema
 * browser's "Functions" section. Outside Tauri returns `[]`.
 */
export async function schemaFunctions(connId: string, schema: string): Promise<string[]> {
  if (!isTauri() && !isServer()) return []
  return rpc<string[]>('db_schema_functions', { connId, schema })
}

/** One key-type bucket in a Redis keyspace overview (mirrors Rust KeyspaceType). */
export interface KeyspaceType { name: string; count: number }
/** Redis keyspace overview shown in the structure panel (mirrors Rust KeyspaceInfo). */
export interface KeyspaceInfo { totalKeys: number; sampled: number; types: KeyspaceType[] }

/**
 * Keyspace overview (DBSIZE + sampled key-type distribution) for KV engines
 * (Redis), shown in the structure panel instead of a table structure. Outside
 * Tauri returns an empty overview.
 */
export async function keyspaceInfo(connId: string, schema: string): Promise<KeyspaceInfo> {
  if (!isTauri() && !isServer()) return { totalKeys: 0, sampled: 0, types: [] }
  return rpc<KeyspaceInfo>('db_keyspace_info', { connId, schema })
}

/**
 * 对 Redis key 执行一次原生类型编辑(string/hash/list/set/zset 增删改 + TTL)。
 * `edit` 与后端 RedisEdit(tag=kind, camelCase)对齐。返回受影响计数(尽力)。
 * `confirm` 是不可逆操作(DEL 整个 key)的确认门禁:删 key 时必须传 true,
 * 后端未确认会拒绝执行(与 dbx 的 Confirm 档对齐)。非 Tauri(mock/demo)环境下
 * 抛错——编辑需要真实连接。
 */
export async function redisEdit(connId: string, edit: RedisEdit, confirm = false): Promise<number> {
  if (!isTauri() && !isServer()) throw new Error('Redis 编辑仅在桌面应用内可用')
  return rpc<number>('db_redis_edit', { connId, edit, confirm })
}

/**
 * Source/DDL of a view, function, or procedure — used by the definition viewer.
 * `kind` is one of 'view' | 'function' | 'procedure'. Outside Tauri returns ''
 * (the viewer shows a "no definition" state on the mock/demo path).
 */
export async function objectSource(connId: string, schema: string, name: string, kind: 'view' | 'function' | 'procedure'): Promise<string> {
  if (!isTauri() && !isServer()) return ''
  return rpc<string>('db_object_source', { connId, schema, name, kind })
}

/**
 * Save an edited object (view/function/procedure) source. The backend builds the
 * dialect-correct CREATE OR REPLACE / CREATE OR ALTER statement and executes it.
 * `kind` is one of 'view' | 'function' | 'procedure'. Returns rows affected (0 for
 * most DDL). Throws outside Tauri (save needs a live connection).
 */
export async function saveObjectSource(connId: string, schema: string, name: string, kind: 'view' | 'function' | 'procedure', source: string): Promise<number> {
  if (!isTauri() && !isServer()) throw new Error('保存对象源码需要 Tauri 运行时')
  return rpc<number>('db_save_object_source', { connId, schema, name, kind, source })
}

/**
 * Foreign-key relations of a schema, used to draw the ER diagram's edges.
 * Each relation is `{ from, fromCol, to, toCol }` (table + column names).
 * Outside Tauri falls back to the seeded mock ER relations so the demo stays
 * pixel-identical.
 */
export async function erRelations(connId: string, schema: string): Promise<ErRelation[]> {
  if (!isTauri() && !isServer()) return DATA.erModel.relations
  return rpc<ErRelation[]>('db_er_model', { connId, schema })
}

// Independent, leased SQL sessions. IDs are runtime-only and never saved in profiles.
export type TransactionState = 'idle' | 'active' | 'manual' | 'failed' | 'autoRolledBack' | 'unknown'
export type TransactionAction = 'begin' | 'commit' | 'rollback'
export interface QuerySessionInfo { id: string; transactionState: TransactionState; busy: boolean; canCancel: boolean; supportsTransactions?: boolean; leaseSeconds: number }
export async function openQuerySession(connId: string): Promise<QuerySessionInfo> {
  if (!isTauri() && !isServer()) throw new Error('Independent SQL sessions require an active backend')
  return rpc('db_open_query_session',{connId})
}
export async function closeQuerySession(connId: string, querySessionId: string): Promise<void> {
  return rpc('db_close_query_session',{connId,querySessionId})
}
export async function querySessionStatus(connId: string, querySessionId: string): Promise<QuerySessionInfo> {
  return rpc('db_query_session_status',{connId,querySessionId})
}
export async function pingQuerySession(connId: string, querySessionId: string): Promise<void> {
  return rpc('db_query_session_ping',{connId,querySessionId})
}
export async function querySessionTransaction(connId: string, querySessionId: string, action: TransactionAction): Promise<QuerySessionInfo> {
  const result=await rpc<QuerySessionInfo>('db_query_session_transaction',{connId,querySessionId,action})
  if(action!=='begin')invalidateSchemaCache(connId)
  return result
}

// ---- Read-only temporary write unlock & connection diagnostics (WU-02) ----

export async function unlockWrites(
  connId: string,
  durationSecs: number,
  reason?: string,
  password?: string,
): Promise<WriteUnlockState> {
  if (!isTauri() && !isServer()) {
    return {
      connId,
      readOnly: true,
      isProduction: true,
      unlocked: true,
      remainingSecs: durationSecs,
      expiresAtUnixMs: Date.now() + durationSecs * 1000,
      reason: reason ?? null,
      auditId: 'mock-unlock',
    }
  }
  return rpc<WriteUnlockState>('db_unlock_writes', {
    connId,
    durationSecs,
    ...(reason ? { reason } : {}),
    ...(password !== undefined ? { password } : {}),
  })
}

export async function lockWrites(connId: string): Promise<WriteUnlockState> {
  if (!isTauri() && !isServer()) {
    return {
      connId,
      readOnly: true,
      isProduction: true,
      unlocked: false,
      remainingSecs: 0,
      expiresAtUnixMs: null,
      reason: null,
      auditId: null,
    }
  }
  return rpc<WriteUnlockState>('db_lock_writes', { connId })
}

export async function getWriteUnlockState(connId: string): Promise<WriteUnlockState> {
  if (!isTauri() && !isServer()) {
    return {
      connId,
      readOnly: false,
      isProduction: false,
      unlocked: false,
      remainingSecs: 0,
      expiresAtUnixMs: null,
      reason: null,
      auditId: null,
    }
  }
  return rpc<WriteUnlockState>('db_write_unlock_state', { connId })
}

export async function getConnectionParameters(connId: string): Promise<ConnectionParametersInfo> {
  if (!isTauri() && !isServer()) throw new Error('Connection parameters require an active backend')
  return rpc<ConnectionParametersInfo>('db_connection_parameters', { connId })
}

export async function changeExpiredPassword(args: DbConnectArgs, newPassword: string): Promise<string> {
  if (!isTauri() && !isServer()) throw new Error('Changing expired password requires an active backend')
  return rpc<string>('db_change_expired_password', { args, newPassword })
}

export async function testConnectionInfo(args: DbConnectArgs): Promise<ConnectionTestInfo> {
  if (!isTauri() && !isServer()) throw new Error('Connection diagnostics require an active backend')
  return rpc<ConnectionTestInfo>('db_test_connection_info', { args })
}

// ---- Large-value chunked streaming & download (WU-04) ----

export interface LargeValueChunk {
  handleId: string
  offset: number
  length: number
  totalBytes: number
  isBinary: boolean
  mimeHint: string
  hasMore: boolean
  dataBase64: string
  text?: string
}

export interface LargeValueDownloadResult {
  byteLength: number
  mimeHint: string
  path?: string
  downloadToken?: string
  downloadUrl?: string
}

export async function readLargeValueChunk(
  connId: string,
  handleId: string,
  offset: number,
  length: number,
): Promise<LargeValueChunk> {
  if (!isTauri() && !isServer()) {
    throw new Error('Reading large value chunks requires an active backend')
  }
  return rpc<LargeValueChunk>('db_read_large_value_chunk', {
    connId,
    handleId,
    offset,
    length,
  })
}

export async function downloadLargeValue(
  connId: string,
  handleId: string,
  path?: string,
): Promise<LargeValueDownloadResult> {
  if (!isTauri() && !isServer()) {
    throw new Error('Downloading large values requires an active backend')
  }
  const args: Record<string, unknown> = { connId, handleId }
  if (path !== undefined) args.path = path
  return rpc<LargeValueDownloadResult>('db_download_large_value', args)
}

export async function releaseLargeValue(
  connId: string,
  handleId: string,
): Promise<void> {
  if (!isTauri() && !isServer()) return
  await rpc<void>('db_release_large_value', { connId, handleId })
}

// ---- Query editability & parameterized conditional batch update (WU-05) ----

export interface EditableTableTarget {
  alias: string
  schema?: string | null
  table: string
  pkColumns: string[]
  pkResultIndexes: number[]
  rowIdColumn?: string | null
  rowIdResultIndex?: number | null
  editable: boolean
  reason?: string | null
}

export interface EditableColumnMapping {
  resultIndex: number
  outputName: string
  tableAlias?: string | null
  schema?: string | null
  table?: string | null
  columnName?: string | null
  editable: boolean
  isPk: boolean
  reason?: string | null
}

export interface QueryEditabilityAnalysis {
  editable: boolean
  isJoin: boolean
  reason?: string | null
  tables: EditableTableTarget[]
  columns: EditableColumnMapping[]
}

export type ConditionalFilterOperator =
  | 'eq'
  | 'neq'
  | 'gt'
  | 'gte'
  | 'lt'
  | 'lte'
  | 'like'
  | 'not_like'
  | 'is_null'
  | 'is_not_null'
  | 'in'

export interface ConditionalFilterClause {
  column: string
  operator: ConditionalFilterOperator
  value?: unknown
  values?: unknown[]
}

export interface ConditionalUpdateRequest {
  schema?: string
  table: string
  updates: [string, unknown][]
  binaryColumns?: string[]
  filters?: ConditionalFilterClause[]
  conjunction?: 'AND' | 'OR'
  whereClause?: string
  dryRun?: boolean
  expectedMaxRows?: number
  allowUnfiltered?: boolean
}

export interface ConditionalUpdateResult {
  sql: string
  dryRun: boolean
  matchedRows: number
  affectedRows: number
}

export async function analyzeQueryEditability(
  connId: string,
  sql: string,
): Promise<QueryEditabilityAnalysis> {
  if (!isTauri() && !isServer()) {
    return { editable: false, isJoin: false, reason: 'Requires backend runtime', tables: [], columns: [] }
  }
  return rpc<QueryEditabilityAnalysis>('db_analyze_query_editability', { connId, sql })
}

export async function executeConditionalUpdate(
  connId: string,
  req: ConditionalUpdateRequest,
): Promise<ConditionalUpdateResult> {
  if (!isTauri() && !isServer()) {
    throw new Error('Conditional update requires an active backend')
  }
  return rpc<ConditionalUpdateResult>('db_execute_conditional_update', { connId, req })
}

// ---- WU-07: DML change preview & SELECT * wildcard expansion ----

export interface DmlChangePreviewResult {
  operation: 'UPDATE' | 'DELETE' | string
  targetTable: string
  previewSql: string
  estimatedRows: number
  sample: QueryResult
  warnings: string[]
}

export interface ExpandWildcardResult {
  schema?: string | null
  table: string
  columns: string[]
  columnListSql: string
}

export async function previewDmlChanges(
  connId: string,
  sql: string,
  defaultNamespace?: string,
  maxRows = 100,
): Promise<DmlChangePreviewResult> {
  if (!isTauri() && !isServer()) {
    throw new Error('DML change preview requires an active backend')
  }
  return rpc<DmlChangePreviewResult>('db_preview_dml_changes', {
    connId,
    sql,
    ...(defaultNamespace ? { defaultNamespace } : {}),
    maxRows,
  })
}

export async function expandWildcard(
  connId: string,
  schema: string | undefined,
  table: string,
  tableAlias?: string,
): Promise<ExpandWildcardResult> {
  if (!isTauri() && !isServer()) {
    throw new Error('Expanding SELECT * requires an active backend')
  }
  return rpc<ExpandWildcardResult>('db_expand_wildcard', {
    connId,
    ...(schema ? { schema } : {}),
    table,
    ...(tableAlias ? { tableAlias } : {}),
  })
}

// ---- WU-08: Sandboxed SQL file library & dual-mode full-DB search ----

export interface SqlLibraryFile {
  path: string
  name: string
  folder: string
  snippet: string
  content?: string
  sizeBytes: number
  updatedAt: number
  connectionId?: string
  connectionName?: string
  schema?: string
}

export interface SqlLibraryFolder {
  path: string
  name: string
  fileCount: number
}

export interface SqlLibraryListing {
  root: string
  files: SqlLibraryFile[]
  folders: SqlLibraryFolder[]
}

export interface SqlLibrarySearchHit {
  path: string
  name: string
  folder: string
  line: number
  snippet: string
  connectionName?: string
  schema?: string
}

export interface SqlLibraryWatchStatus {
  watching: boolean
  dir: string
}

export interface DbSearchError {
  schema: string
  message: string
}

export interface DbDataSearchHit {
  schema: string
  table: string
  matchedColumns: string[]
  matchedRows: number
  columns: string[]
  sampleRows: unknown[][]
}

export interface DbDataSearchResult {
  keyword: string
  schema?: string | null
  hits: DbDataSearchHit[]
  scannedTables: number
  totalMatchedRows: number
  truncated: boolean
  cancelled: boolean
  errors: DbSearchError[]
}

export interface DbStructureSearchHit {
  schema: string
  objectName: string
  objectKind: 'table' | 'view' | 'function' | 'column' | string
  columnName?: string | null
  dataType?: string | null
  detail?: string | null
}

export interface DbStructureSearchResult {
  keyword: string
  items: DbStructureSearchHit[]
  truncated: boolean
  cancelled: boolean
  errors: DbSearchError[]
}

export async function sqlLibList(dir?: string): Promise<SqlLibraryListing> {
  if (!isTauri() && !isServer()) {
    return { root: '', files: [], folders: [] }
  }
  return rpc<SqlLibraryListing>('db_sql_lib_list', dir ? { dir } : {})
}

export async function sqlLibSaveFile(req: {
  dir?: string
  path: string
  content: string
  connectionId?: string
  connectionName?: string
  schema?: string
  expectedUpdatedAt?: number
}): Promise<SqlLibraryFile> {
  if (!isTauri() && !isServer()) {
    throw new Error('SQL library persistence requires an active backend')
  }
  return rpc<SqlLibraryFile>('db_sql_lib_save_file', {
    ...(req.dir ? { dir: req.dir } : {}),
    path: req.path,
    content: req.content,
    ...(req.connectionId ? { connectionId: req.connectionId } : {}),
    ...(req.connectionName ? { connectionName: req.connectionName } : {}),
    ...(req.schema ? { schema: req.schema } : {}),
    ...(req.expectedUpdatedAt !== undefined ? { expectedUpdatedAt: req.expectedUpdatedAt } : {}),
  })
}

export async function sqlLibDeleteFile(path: string, dir?: string): Promise<boolean> {
  if (!isTauri() && !isServer()) {
    throw new Error('SQL library persistence requires an active backend')
  }
  return rpc<boolean>('db_sql_lib_delete_file', {
    path,
    ...(dir ? { dir } : {}),
  })
}

export async function sqlLibSaveFolder(path: string, dir?: string): Promise<SqlLibraryFolder> {
  if (!isTauri() && !isServer()) {
    throw new Error('SQL library persistence requires an active backend')
  }
  return rpc<SqlLibraryFolder>('db_sql_lib_save_folder', {
    path,
    ...(dir ? { dir } : {}),
  })
}

export async function sqlLibSearchContent(
  keyword: string,
  maxResults = 100,
  dir?: string,
): Promise<SqlLibrarySearchHit[]> {
  if (!isTauri() && !isServer()) return []
  return rpc<SqlLibrarySearchHit[]>('db_sql_lib_search_content', {
    keyword,
    maxResults,
    ...(dir ? { dir } : {}),
  })
}

export async function sqlLibWatchDir(opts?: {
  dir?: string
  stop?: boolean
}): Promise<SqlLibraryWatchStatus> {
  if (!isTauri() && !isServer()) {
    return { watching: false, dir: '' }
  }
  return rpc<SqlLibraryWatchStatus>('db_sql_lib_watch_dir', {
    ...(opts?.dir ? { dir: opts.dir } : {}),
    ...(opts?.stop !== undefined ? { stop: opts.stop } : {}),
  })
}

export async function searchDatabaseData(req: {
  connId: string
  schema?: string
  keyword: string
  tables?: string[]
  limitPerTable?: number
  executionId?: string
}): Promise<DbDataSearchResult> {
  if (!isTauri() && !isServer()) {
    throw new Error('Database data search requires an active backend')
  }
  return rpc<DbDataSearchResult>('db_search_data', {
    connId: req.connId,
    ...(req.schema ? { schema: req.schema } : {}),
    keyword: req.keyword,
    ...(req.tables && req.tables.length > 0 ? { tables: req.tables } : {}),
    limitPerTable: req.limitPerTable ?? 50,
    ...(req.executionId ? { executionId: req.executionId } : {}),
  })
}

export async function searchDatabaseStructure(req: {
  connId: string
  schema?: string
  keyword: string
  executionId?: string
}): Promise<DbStructureSearchResult> {
  if (!isTauri() && !isServer()) {
    throw new Error('Database structure search requires an active backend')
  }
  return rpc<DbStructureSearchResult>('db_search_structure', {
    connId: req.connId,
    ...(req.schema ? { schema: req.schema } : {}),
    keyword: req.keyword,
    ...(req.executionId ? { executionId: req.executionId } : {}),
  })
}

// ---- WU-06: DataGrid distinct values & foreign-key inline preview ----

export interface DistinctValueBucket {
  value: unknown
  count: number
}

export interface ColumnDistinctValuesResult {
  column: string
  items: DistinctValueBucket[]
  truncated: boolean
  limit: number
}

export async function columnDistinctValues(
  connId: string,
  schema: string | undefined,
  table: string,
  column: string,
  whereClause?: string,
  limit = 200,
): Promise<ColumnDistinctValuesResult> {
  if (!isTauri() && !isServer()) {
    throw new Error('Column distinct values require an active backend')
  }
  return rpc<ColumnDistinctValuesResult>('db_column_distinct_values', {
    connId,
    ...(schema ? { schema } : {}),
    table,
    column,
    ...(whereClause && whereClause.trim() ? { whereClause: whereClause.trim() } : {}),
    limit,
  })
}

export async function fetchFkPreview(
  connId: string,
  refSchema: string | undefined,
  refTable: string,
  keyPairs: [string, unknown][],
): Promise<QueryResult> {
  if (!isTauri() && !isServer()) {
    throw new Error('Foreign key preview requires an active backend')
  }
  return rpc<QueryResult>('db_fetch_fk_preview', {
    connId,
    ...(refSchema ? { refSchema } : {}),
    refTable,
    keyPairs,
  })
}

// ---- WU-09: Native DDL, extended objects, dependencies, stats & 11 management ops ----

export interface ProcedureParamValue {
  name?: string
  value: unknown
  sqlType?: string
}

export async function tableDdl(
  connId: string,
  schema: string,
  table: string,
  includeStorage = true,
): Promise<NativeDdlResult> {
  if (!isTauri() && !isServer()) {
    return {
      source: 'reconstructed',
      ddl: `CREATE TABLE ${schema ? `${schema}.${table}` : table} (...);`,
      warnings: ['Mock mode reconstructed DDL'],
      engineDetail: null,
    }
  }
  return rpc<NativeDdlResult>('db_table_ddl', { connId, schema, table, includeStorage })
}

export async function listExtendedObjects(connId: string, schema: string): Promise<ExtendedObjects> {
  if (!isTauri() && !isServer()) {
    return {
      materializedViews: [],
      sequences: [],
      customTypes: [],
      extensions: [],
      rules: [],
      events: [],
      synonyms: [],
    }
  }
  return rpc<ExtendedObjects>('db_list_extended_objects', { connId, schema })
}

export async function objectDependencies(
  connId: string,
  schema: string,
  name: string,
  objectType?: string,
): Promise<ObjectDependency[]> {
  if (!isTauri() && !isServer()) return []
  return rpc<ObjectDependency[]>('db_object_dependencies', {
    connId,
    schema,
    name,
    ...(objectType ? { objectType } : {}),
  })
}

export async function tableStats(connId: string, schema: string, table: string): Promise<TableStats> {
  if (!isTauri() && !isServer()) {
    return { schema, table, rowCountEstimate: null, extra: [] }
  }
  return rpc<TableStats>('db_table_stats', { connId, schema, table })
}

export async function createDatabase(
  connId: string,
  opts: { name: string; charset?: string; collation?: string; owner?: string },
): Promise<number> {
  if (!isTauri() && !isServer()) throw new Error('Creating a database requires an active backend')
  const res = await rpc<number>('db_create_database', { connId, ...opts })
  invalidateSchemaCache(connId)
  return res
}

export async function dropDatabase(connId: string, name: string, ifExists = false): Promise<number> {
  if (!isTauri() && !isServer()) throw new Error('Dropping a database requires an active backend')
  const res = await rpc<number>('db_drop_database', { connId, name, ifExists })
  invalidateSchemaCache(connId)
  return res
}

export async function alterDatabase(
  connId: string,
  opts: { name: string; newName?: string; charset?: string; collation?: string; owner?: string },
): Promise<number> {
  if (!isTauri() && !isServer()) throw new Error('Altering a database requires an active backend')
  const res = await rpc<number>('db_alter_database', { connId, ...opts })
  invalidateSchemaCache(connId)
  return res
}

export async function attachDatabase(
  connId: string,
  opts: { path: string; alias: string; readOnly?: boolean },
): Promise<number> {
  if (!isTauri() && !isServer()) throw new Error('Attaching a database requires an active backend')
  const res = await rpc<number>('db_attach_database', { connId, ...opts })
  invalidateSchemaCache(connId)
  return res
}

export async function createSchema(
  connId: string,
  opts: { name: string; ifNotExists?: boolean; authorization?: string },
): Promise<number> {
  if (!isTauri() && !isServer()) throw new Error('Creating a schema requires an active backend')
  const res = await rpc<number>('db_create_schema', { connId, ...opts })
  invalidateSchemaCache(connId)
  return res
}

export async function dropSchema(
  connId: string,
  opts: { name: string; ifExists?: boolean; cascade?: boolean },
): Promise<number> {
  if (!isTauri() && !isServer()) throw new Error('Dropping a schema requires an active backend')
  const res = await rpc<number>('db_drop_schema', { connId, ...opts })
  invalidateSchemaCache(connId)
  return res
}

export async function emptyTable(
  connId: string,
  schema: string | undefined,
  table: string,
): Promise<number> {
  if (!isTauri() && !isServer()) throw new Error('Emptying a table requires an active backend')
  return rpc<number>('db_empty_table', { connId, ...(schema ? { schema } : {}), table })
}

export async function duplicateTableWithData(
  connId: string,
  schema: string | undefined,
  source: string,
  target: string,
): Promise<number> {
  if (!isTauri() && !isServer()) throw new Error('Duplicating table with data requires an active backend')
  const res = await rpc<number>('db_duplicate_table_with_data', {
    connId,
    ...(schema ? { schema } : {}),
    source,
    target,
  })
  invalidateSchemaCache(connId, schema ? { schema } : {})
  return res
}

export async function refreshMaterializedView(
  connId: string,
  schema: string | undefined,
  name: string,
  concurrently = false,
): Promise<number> {
  if (!isTauri() && !isServer()) throw new Error('Refreshing materialized views requires an active backend')
  return rpc<number>('db_refresh_materialized_view', {
    connId,
    ...(schema ? { schema } : {}),
    name,
    concurrently,
  })
}

export async function vacuumTable(
  connId: string,
  opts: { schema?: string; table?: string; full?: boolean; analyze?: boolean },
): Promise<number> {
  if (!isTauri() && !isServer()) throw new Error('Vacuum/Optimize requires an active backend')
  return rpc<number>('db_vacuum_table', {
    connId,
    ...(opts.schema ? { schema: opts.schema } : {}),
    ...(opts.table ? { table: opts.table } : {}),
    full: opts.full ?? false,
    analyze: opts.analyze ?? false,
  })
}

export async function executeProcedure(
  connId: string,
  opts: {
    schema?: string
    name: string
    kind?: 'procedure' | 'function'
    params: ProcedureParamValue[]
    maxRows?: number
  },
): Promise<QueryResult> {
  if (!isTauri() && !isServer()) throw new Error('Executing a routine requires an active backend')
  return rpc<QueryResult>('db_execute_procedure', {
    connId,
    ...(opts.schema ? { schema: opts.schema } : {}),
    name: opts.name,
    ...(opts.kind ? { kind: opts.kind } : {}),
    params: opts.params,
    maxRows: opts.maxRows ?? 1000,
  })
}

// ── WU-11: Cross-connection Schema Diff & tamper-proof plan deploy ─────────

export type DiffObjectKind =
  | 'sequence'
  | 'table'
  | 'foreign_key'
  | 'constraint'
  | 'index'
  | 'view'
  | 'function'
  | 'trigger'

export type DiffChangeKind = 'added' | 'removed' | 'modified'

export interface SchemaDiffOptions {
  tableFilterRegex?: string
  tableMappings?: Record<string, string>
  ignoreComments?: boolean
  ignoreAutoIncrement?: boolean
  ignoreColumnOrder?: boolean
  ignoreCase?: boolean
  includeViews?: boolean
  includeTriggers?: boolean
  includeSequences?: boolean
  includeFunctions?: boolean
  swapDirection?: boolean
}

export interface SchemaDiffObject {
  id: string
  objectType: DiffObjectKind
  schema: string
  name: string
  parentTable?: string
  sourceName?: string
  targetName?: string
  changeKind: DiffChangeKind
  destructive: boolean
  destructiveReasons: string[]
  sourceDdl: string
  targetDdl: string
  summary: string
  dependencies: string[]
}

export interface SchemaDiffSummary {
  added: number
  removed: number
  modified: number
  total: number
  destructive: number
}

export interface SchemaDiffImpactItem {
  objectId: string
  objectType: DiffObjectKind
  name: string
  changeKind: DiffChangeKind
  destructive: boolean
  reasons: string[]
  warnings: string[]
}

export interface SchemaDiffImpactReport {
  totalObjects: number
  destructiveCount: number
  hasDestructive: boolean
  items: SchemaDiffImpactItem[]
}

export interface MissingRollbackObject {
  objectId: string
  objectType: DiffObjectKind
  name: string
  reason: string
}

export interface SchemaDiffSnapshot {
  diffId: string
  sourceConnId: string
  sourceSchema: string
  sourceDialect: string
  targetConnId: string
  targetSchema: string
  targetDialect: string
  targetFingerprint: string
  objects: SchemaDiffObject[]
  summary: SchemaDiffSummary
  impactReport: SchemaDiffImpactReport
  warnings: string[]
}

export interface SchemaSyncPlan {
  planId: string
  diffId: string
  orderedStatements: string[]
  rollbackStatements: string[]
  missingRollbackObjects: MissingRollbackObject[]
  impactReport: SchemaDiffImpactReport
  targetFingerprint: string
  transactionalDdl: boolean
  warnings: string[]
}

export interface SchemaSyncDeployResult {
  diffId: string
  planId: string
  executedStatements: number
  transactionalDdl: boolean
  newTargetFingerprint: string
  warnings: string[]
}

export async function prepareSchemaDiff(
  sourceConnId: string,
  sourceSchema: string,
  targetConnId: string,
  targetSchema: string,
  options?: SchemaDiffOptions,
): Promise<SchemaDiffSnapshot> {
  if (!isTauri() && !isServer()) throw new Error('Schema Diff requires an active backend')
  return rpc<SchemaDiffSnapshot>('db_prepare_schema_diff', {
    sourceConnId,
    sourceSchema,
    targetConnId,
    targetSchema,
    ...(options ? { options } : {}),
  })
}

export async function buildSchemaSyncPlan(
  diffId: string,
  selectedObjectIds: string[],
  enableRollback = true,
): Promise<SchemaSyncPlan> {
  if (!isTauri() && !isServer()) throw new Error('Building a Schema Sync plan requires an active backend')
  return rpc<SchemaSyncPlan>('db_build_schema_sync_plan', {
    diffId,
    selectedObjectIds,
    enableRollback,
  })
}

export async function deploySchemaSync(
  diffId: string,
  planId: string,
  expectedTargetFingerprint: string,
): Promise<SchemaSyncDeployResult> {
  if (!isTauri() && !isServer()) throw new Error('Deploying a Schema Sync plan requires an active backend')
  const res = await rpc<SchemaSyncDeployResult>('db_deploy_schema_sync', {
    diffId,
    planId,
    expectedTargetFingerprint,
  })
  return res
}

// ---- WU-13: Unified Data Jobs (OperationRegistry) & Streaming Export ----

export type StreamingExportFormat = 'csv' | 'tsv' | 'json' | 'ndjson' | 'sql' | 'xlsx'

export interface TaskHistoryEntry {
  operationId: string
  kind: 'export' | 'import' | 'sql_file' | 'compare' | 'transfer'
  status: 'running' | 'done' | 'cancelled' | 'failed'
  title: string
  connId?: string | null
  phase?: string | null
  processedRows: number
  totalRows?: number | null
  bytesWritten?: number | null
  fileName?: string | null
  error?: string | null
  startedAt: number
  updatedAt: number
  durationMs: number
}

export interface StreamingExportRpcRequest {
  connId: string
  database?: string
  schema?: string
  selectedTables?: string[]
  format: StreamingExportFormat
  /** Desktop destination path; strictly ignored by Web Server mode. */
  path?: string
  includeStructure?: boolean
  includeData?: boolean
  useNativeDdl?: boolean
  includeStorage?: boolean
  tableDdls?: Record<string, string>
  batchSize?: number
  rowLimit?: number
  whereClause?: string
  consistentSnapshot?: boolean
  zipByTable?: boolean
  splitMaxMb?: number
  bigintAsText?: boolean
  includeColumnComments?: boolean
  encoding?: 'utf-8' | 'utf-8-bom'
  title?: string
}

export interface StreamingExportResult {
  operationId: string
  status: 'running' | 'done' | 'cancelled' | 'failed'
  format: StreamingExportFormat
  tablesExported: number
  exportedRows: number
  totalRows?: number | null
  bytesWritten: number
  fileName: string
  path?: string | null
  files: string[]
  downloadToken?: string | null
  downloadUrl?: string | null
  durationMs: number
  consistentSnapshot: boolean
}

export async function listDbTaskHistory(limit?: number): Promise<TaskHistoryEntry[]> {
  if (!isTauri() && !isServer()) return []
  return rpc<TaskHistoryEntry[]>('db_task_history_list', limit !== undefined ? { limit } : {})
}

export async function cancelDbTask(operationId: string): Promise<boolean> {
  if (!isTauri() && !isServer()) return false
  return rpc<boolean>('db_task_cancel', { operationId })
}

export async function startStreamingExport(
  req: StreamingExportRpcRequest,
  operationId?: string,
): Promise<StreamingExportResult> {
  if (!isTauri() && !isServer()) {
    throw new Error('Streaming export requires an active backend')
  }
  return rpc<StreamingExportResult>('db_start_export', {
    req,
    ...(operationId ? { operationId } : {}),
  })
}

// ---- WU-10: Visual CREATE TABLE, multi-change ALTER TABLE & SQLite safe rebuild ----

export interface TableCreatePartitionSpec {
  strategy: 'RANGE' | 'LIST' | 'HASH' | string
  expression: string
  partitions?: { name: string; bound: string }[]
}

export interface TableCreatePlan {
  tableName: string
  ifNotExists?: boolean
  columns: import('../components/dbviews/structureDraft').BackendCreateColumnSpec[]
  primaryKey?: string[]
  foreignKeys?: import('../components/dbviews/structureDraft').BackendForeignKeySpec[]
  constraints?: import('../components/dbviews/structureDraft').BackendConstraintSpec[]
  indexes?: import('../components/dbviews/structureDraft').BackendIndexSpec[]
  partition?: TableCreatePartitionSpec | null
  options?: import('../components/dbviews/structureDraft').BackendTableOptionsPatch | null
}

export interface CreateTablePreview {
  statements: string[]
  transactionalDdl: boolean
  warnings: string[]
}

export interface AlterPreview {
  statements: string[]
  requiresRebuild: boolean
  transactionalDdl: boolean
  warnings: string[]
  fingerprint: string
}

export interface DdlApplyResult {
  statementsExecuted: number
  totalStatements: number
  usedRebuild: boolean
  transactionalDdl: boolean
  fingerprint?: string | null
  warnings: string[]
}

export async function previewCreateTable(
  connId: string,
  schema: string | undefined,
  plan: TableCreatePlan,
): Promise<CreateTablePreview> {
  if (!isTauri() && !isServer()) {
    throw new Error('Previewing CREATE TABLE SQL requires an active backend')
  }
  return rpc<CreateTablePreview>('db_preview_create_table', {
    connId,
    ...(schema ? { schema } : {}),
    plan,
  })
}

export async function applyCreateTable(
  connId: string,
  schema: string | undefined,
  plan: TableCreatePlan,
): Promise<DdlApplyResult> {
  if (!isTauri() && !isServer()) {
    throw new Error('Creating a table requires an active backend')
  }
  const res = await rpc<DdlApplyResult>('db_apply_create_table', {
    connId,
    ...(schema ? { schema } : {}),
    plan,
  })
  invalidateSchemaCache(connId, schema ? { schema } : {})
  return res
}

export async function previewTableAlter(
  connId: string,
  schema: string,
  table: string,
  plan: import('../components/dbviews/structureDraft').TableStructureChangePlan,
): Promise<AlterPreview> {
  if (!isTauri() && !isServer()) {
    throw new Error('Previewing ALTER TABLE SQL requires an active backend')
  }
  return rpc<AlterPreview>('db_preview_table_alter', {
    connId,
    schema,
    table,
    plan,
  })
}

export async function applyTableAlter(
  connId: string,
  schema: string,
  table: string,
  plan: import('../components/dbviews/structureDraft').TableStructureChangePlan,
  expectedFingerprint: string,
): Promise<DdlApplyResult> {
  if (!isTauri() && !isServer()) {
    throw new Error('Applying ALTER TABLE changes requires an active backend')
  }
  const res = await rpc<DdlApplyResult>('db_apply_table_alter', {
    connId,
    schema,
    table,
    plan,
    expectedFingerprint,
  })
  invalidateSchemaCache(connId, schema ? { schema } : {})
  return res
}

// ---- WU-12: Batch multi-table streaming Data Compare & truncation-safe sync ----

export interface BatchCompareTableSpec {
  sourceTable: string
  targetTable?: string
  keyColumns?: string[]
  ignoredColumns?: string[]
  columnMappings?: Record<string, string>
}

export interface BatchCompareRequest {
  sourceConnId: string
  sourceSchema: string
  targetConnId: string
  targetSchema: string
  tables: BatchCompareTableSpec[]
  ignoredColumns?: string[]
  rowBudget?: number
  batchSize?: number
  maxDiffPreviewRows?: number
}

export type RowDiffKind = 'insert' | 'update' | 'delete'

export interface RowDiffItem {
  id: string
  kind: RowDiffKind
  keyValues: unknown[]
  keyBinaryIndices?: number[]
  sourceRow?: unknown[]
  targetRow?: unknown[]
  sourceBinaryCols?: number[]
  targetBinaryCols?: number[]
  changedColumns?: number[]
}

export interface TableCompareSummary {
  tableId: string
  sourceTable: string
  targetTable: string
  keyColumns: string[]
  targetKeyColumns: string[]
  keyKind: 'primary_key' | 'unique_index' | 'custom_unverified' | 'none' | string
  comparedColumns: string[]
  targetColumns: string[]
  ignoredColumns: string[]
  unmatchedIgnoredColumns: string[]
  sourceRowsRead: number
  targetRowsRead: number
  sourceTruncated: boolean
  targetTruncated: boolean
  syncEligible: boolean
  truncationReason?: string | null
  syncIneligibleReason?: string | null
  insertCount: number
  updateCount: number
  deleteCount: number
  unchangedCount: number
  rows: RowDiffItem[]
  previewRowsTruncated: boolean
  error?: string | null
}

export interface BatchCompareResult {
  compareId: string
  operationId: string
  sourceConnId: string
  sourceSchema: string
  sourceDialect: string
  targetConnId: string
  targetSchema: string
  targetDialect: string
  rowBudget: number
  tables: TableCompareSummary[]
  unmatchedIgnoredColumns: string[]
  totalInserts: number
  totalUpdates: number
  totalDeletes: number
  anyTruncated: boolean
  durationMs: number
}

export interface TableSyncSelection {
  tableId: string
  rowIds?: string[]
  includeInserts?: boolean
  includeUpdates?: boolean
  includeDeletes?: boolean
}

export interface DataCompareSyncSelection {
  tables: TableSyncSelection[]
}

export interface DataCompareSyncSqlResult {
  compareId: string
  targetConnId: string
  targetSchema: string
  statements: string[]
  sql: string
  insertCount: number
  updateCount: number
  deleteCount: number
  selectedTables: string[]
}

export interface DataCompareSyncApplyResult {
  compareId: string
  operationId: string
  targetConnId: string
  targetSchema: string
  executedStatements: number
  affectedRows: number
  insertCount: number
  updateCount: number
  deleteCount: number
  selectedTables: string[]
  durationMs: number
}

export async function dataCompareBatch(
  req: BatchCompareRequest,
  operationId?: string,
): Promise<BatchCompareResult> {
  if (!isTauri() && !isServer()) {
    throw new Error('Batch data compare requires an active backend')
  }
  return rpc<BatchCompareResult>('db_data_compare_batch', {
    req,
    ...(operationId ? { operationId } : {}),
  })
}

export async function buildDataCompareSyncSql(
  compareId: string,
  selection?: DataCompareSyncSelection,
): Promise<DataCompareSyncSqlResult> {
  if (!isTauri() && !isServer()) {
    throw new Error('Building data compare sync SQL requires an active backend')
  }
  return rpc<DataCompareSyncSqlResult>('db_build_data_compare_sync_sql', {
    compareId,
    ...(selection ? { selection } : {}),
  })
}

export async function applyDataCompareSync(
  compareId: string,
  selection?: DataCompareSyncSelection,
  operationId?: string,
): Promise<DataCompareSyncApplyResult> {
  if (!isTauri() && !isServer()) {
    throw new Error('Applying data compare sync requires an active backend')
  }
  return rpc<DataCompareSyncApplyResult>('db_apply_data_compare_sync', {
    compareId,
    ...(selection ? { selection } : {}),
    ...(operationId ? { operationId } : {}),
  })
}

// ---- WU-15: Multi-object structure + data cross-DB transfer & query result transfer ----

export type TransferCaseConversion = 'keep' | 'lower' | 'upper'
export type TransferObjectKind = 'table' | 'view'
export type TransferObjectStrategy = 'structureAndData' | 'structureOnly' | 'dataOnly'

export interface TransferObjectSelection {
  name: string
  kind?: TransferObjectKind
  targetName?: string
  strategy?: TransferObjectStrategy
  whereClause?: string
  columnMappings?: TransferColumnMapping[]
}

export interface MultiObjectTransferPlanRequest {
  sourceConnId: string
  sourceSchema?: string
  targetConnId: string
  targetSchema?: string
  objects: TransferObjectSelection[]
  tableFilters?: Record<string, string>
  mode?: TransferMode
  upsertKeys?: Record<string, string[]>
  caseConversion?: TransferCaseConversion
  includeIndexes?: boolean
  includeForeignKeys?: boolean
  includeViews?: boolean
  batchSize?: number
  allowDestructive?: boolean
  typeOverrides?: Record<string, string>
}

export interface ColumnTypeMappingPreview {
  sourceTable: string
  sourceColumn: string
  targetColumn: string
  sourceType: string
  targetType: string
  lossy: boolean
  note?: string | null
}

export interface TransferDdlPreviewItem {
  sourceName: string
  targetName: string
  objectKind: TransferObjectKind
  strategy: TransferObjectStrategy
  ddlStatements: string[]
  needsReview: boolean
  reviewReasons: string[]
}

export interface PlannedTransferObject {
  order: number
  sourceName: string
  targetName: string
  kind: TransferObjectKind
  strategy: TransferObjectStrategy
  whereClause?: string | null
  columnMappings: TransferColumnMapping[]
  upsertKeys: string[]
  estimatedRows?: number | null
  typeMappingSummary: string
  needsReview: boolean
  reviewReasons: string[]
  targetExists: boolean
  ddlStatements: string[]
  indexStatements: string[]
  sameInstanceFastPath: boolean
}

export interface TransferPlanSummary {
  planId: string
  sourceConnId: string
  sourceSchema: string
  sourceDialect: string
  targetConnId: string
  targetSchema: string
  targetDialect: string
  mode: TransferMode
  caseConversion: TransferCaseConversion
  sameInstanceFastPath: boolean
  orderedObjects: PlannedTransferObject[]
  typeMappings: ColumnTypeMappingPreview[]
  ddlPreview: TransferDdlPreviewItem[]
  warnings: string[]
  targetFingerprint: string
}

export interface TransferObjectReceipt {
  sourceName: string
  targetName: string
  kind: TransferObjectKind
  ddlExecuted: number
  rowsTransferred: number
  usedFastPath: boolean
}

export interface MultiObjectTransferResult {
  operationId: string
  planId: string
  status: 'running' | 'done' | 'cancelled' | 'failed'
  objectsCompleted: number
  totalObjects: number
  rowsTransferred: number
  usedSameInstanceFastPath: boolean
  perObject: TransferObjectReceipt[]
  durationMs: number
  warnings: string[]
}

export interface QueryResultTransferColumn {
  name: string
  typeName?: string
  nullable?: boolean
}

export interface QueryResultTransferRequest {
  targetConnId: string
  targetSchema?: string
  targetTable: string
  createTable: boolean
  mode?: TransferMode
  upsertKeys?: string[]
  allowDestructive?: boolean
  columns: QueryResultTransferColumn[]
  rows: unknown[][]
  binaryCells?: [number, number][]
  batchSize?: number
}

export interface QueryResultTransferReceipt {
  operationId: string
  targetSchema: string
  targetTable: string
  tableCreated: boolean
  rowsTransferred: number
  ddlExecuted: number
  durationMs: number
}

export async function planTransfer(
  req: MultiObjectTransferPlanRequest,
): Promise<TransferPlanSummary> {
  if (!isTauri() && !isServer()) {
    throw new Error('Planning cross-database transfer requires an active backend')
  }
  return rpc<TransferPlanSummary>('db_plan_transfer', { req })
}

export async function startTransfer(
  planId: string,
  expectedTargetFingerprint: string,
  operationId?: string,
): Promise<MultiObjectTransferResult> {
  if (!isTauri() && !isServer()) {
    throw new Error('Starting cross-database transfer requires an active backend')
  }
  return rpc<MultiObjectTransferResult>('db_start_transfer', {
    planId,
    expectedTargetFingerprint,
    ...(operationId ? { operationId } : {}),
  })
}

export async function transferQueryResult(
  req: QueryResultTransferRequest,
  operationId?: string,
): Promise<QueryResultTransferReceipt> {
  if (!isTauri() && !isServer()) {
    throw new Error('Transferring query results requires an active backend')
  }
  const res = await rpc<QueryResultTransferReceipt>('db_transfer_query_result', {
    req,
    ...(operationId ? { operationId } : {}),
  })
  invalidateSchemaCache(req.targetConnId, req.targetSchema ? { schema: req.targetSchema } : {})
  return res
}

// ---- WU-14: Import DDL preview, SQL dump table inspection & multi-file SQL execution ----

export interface SqlDumpTableInfo {
  name: string
  schema?: string
  createCount: number
  insertCount: number
  otherCount: number
  totalStatements: number
}

export interface SqlFileTablesInspection {
  fileName: string
  totalStatements: number
  tables: SqlDumpTableInfo[]
  globalStatements: number
}

export interface SqlFileFailureEntry {
  fileName: string
  statementIndex: number
  statementSummary: string
  error: string
}

export interface SqlFileItemReceipt {
  fileName: string
  status: import('../components/dbviews/sqlFileRun').SqlFileStatus
  total: number
  successCount: number
  failureCount: number
  affectedRows: number
  elapsedMs: number
  error: string | null
}

export interface SqlFilesReceipt {
  executionId: string
  operationId?: string
  status: import('../components/dbviews/sqlFileRun').SqlFileStatus
  totalFiles: number
  completedFiles: number
  totalStatements: number
  successCount: number
  failureCount: number
  affectedRows: number
  elapsedMs: number
  fileReceipts: SqlFileItemReceipt[]
  failures: SqlFileFailureEntry[]
  failuresTruncated: boolean
  failureLog?: string
  failureLogDownloadToken?: string
  failureLogDownloadUrl?: string
  error: string | null
}

export async function previewImportDdl(args: {
  connId: string
  schema?: string
  table: string
  columns: InferredColumn[]
}): Promise<string> {
  if (!isTauri() && !isServer()) {
    throw new Error('Previewing import CREATE TABLE DDL requires an active backend')
  }
  return rpc<string>('db_preview_import_ddl', args)
}

export async function inspectSqlFileTables(
  connId: string,
  filePath: string,
): Promise<SqlFileTablesInspection> {
  if (!isTauri()) throw new Error('inspectSqlFileTables requires the Tauri runtime')
  return rpc<SqlFileTablesInspection>('db_inspect_sql_file_tables', { connId, filePath })
}

export async function inspectSqlFileTablesBytes(
  connId: string,
  file: SqlFileBytes,
): Promise<SqlFileTablesInspection> {
  if (!isServer()) throw new Error('inspectSqlFileTablesBytes requires server mode')
  return rpc<SqlFileTablesInspection>('db_inspect_sql_file_tables_bytes', { connId, ...file })
}

export async function runSqlFiles(args: {
  executionId: string
  connId: string
  continueOnError: boolean
  selectedTables?: string[]
  operationId?: string
  files: { filePath: string; expectedFingerprint?: string; webFile?: SqlFileBytes }[]
}): Promise<SqlFilesReceipt> {
  const { files, ...rest } = args
  if (isServer() && !isTauri()) {
    const webFiles = files.map(f => {
      if (!f.webFile || !f.expectedFingerprint) {
        throw new Error('Choose and preview every browser SQL file before running')
      }
      return {
        fileName: f.webFile.fileName,
        dataBase64: f.webFile.dataBase64,
        expectedFingerprint: f.expectedFingerprint,
      }
    })
    return rpc<SqlFilesReceipt>('db_run_sql_files_bytes', { ...rest, files: webFiles }).finally(
      () => invalidateSchemaCache(args.connId),
    )
  }
  if (!isTauri()) throw new Error('runSqlFiles requires the Tauri runtime')
  return rpc<SqlFilesReceipt>('db_run_sql_files', {
    req: {
      ...rest,
      files: files.map(f => ({
        filePath: f.filePath,
        ...(f.expectedFingerprint ? { expectedFingerprint: f.expectedFingerprint } : {}),
      })),
    },
  }).finally(() => invalidateSchemaCache(args.connId))
}
