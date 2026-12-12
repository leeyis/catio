import type { DbType } from './db'
import { findEngine } from './dbEngines'

export interface ParsedConnectionUri {
  engineId: string
  dbType: DbType
  driverProfile?: string
  host: string
  port: number
  user: string
  secret?: string
  database?: string
  ssl?: boolean
  sslMode?: string
  sslRejectUnauthorized?: boolean
  options?: string
  customJdbcUrl?: string
  customJdbcClass?: string
}

export type ParseUriResult =
  | { ok: true; value: ParsedConnectionUri }
  | { ok: false; error: string }

const SCHEME_TO_ENGINE: Record<string, { engineId: string; sslDefault?: boolean }> = {
  postgres: { engineId: 'postgres' },
  postgresql: { engineId: 'postgres' },
  cockroach: { engineId: 'cockroachdb' },
  cockroachdb: { engineId: 'cockroachdb' },
  redshift: { engineId: 'redshift' },
  mysql: { engineId: 'mysql' },
  mysql2: { engineId: 'mysql' },
  mariadb: { engineId: 'mariadb' },
  sqlserver: { engineId: 'sqlserver' },
  mssql: { engineId: 'sqlserver' },
  mongodb: { engineId: 'mongodb' },
  'mongodb+srv': { engineId: 'mongodb', sslDefault: true },
  redis: { engineId: 'redis' },
  rediss: { engineId: 'redis', sslDefault: true },
  clickhouse: { engineId: 'clickhouse' },
  clickhouses: { engineId: 'clickhouse', sslDefault: true },
  elasticsearch: { engineId: 'elasticsearch' },
  rqlite: { engineId: 'rqlite' },
  sqlite: { engineId: 'sqlite' },
  sqlite3: { engineId: 'sqlite' },
  duckdb: { engineId: 'duckdb' },
}

const JDBC_SUBPROTOCOL_CLASSES: Record<string, string> = {
  h2: 'org.h2.Driver',
  postgresql: 'org.postgresql.Driver',
  mysql: 'com.mysql.cj.jdbc.Driver',
  mariadb: 'org.mariadb.jdbc.Driver',
  oracle: 'oracle.jdbc.OracleDriver',
  db2: 'com.ibm.db2.jcc.DB2Driver',
  sqlserver: 'com.microsoft.sqlserver.jdbc.SQLServerDriver',
  dm: 'dm.jdbc.driver.DmDriver',
  kingbase8: 'com.kingbase8.Driver',
  snowflake: 'net.snowflake.client.jdbc.SnowflakeDriver',
  trino: 'io.trino.jdbc.TrinoDriver',
  hive2: 'org.apache.hive.jdbc.HiveDriver',
  clickhouse: 'com.clickhouse.jdbc.ClickHouseDriver',
  sqlite: 'org.sqlite.JDBC',
}

function safeDecode(raw: string): string {
  try {
    return decodeURIComponent(raw)
  } catch {
    return raw
  }
}

function normalizeSslMode(raw: string): { ssl: boolean; sslMode: string; rejectUnauthorized?: boolean } | null {
  const m = raw.trim().toLowerCase().replace(/_/g, '-')
  if (!m) return null
  if (m === 'disable' || m === 'disabled' || m === 'false' || m === '0') {
    return { ssl: false, sslMode: 'disable' }
  }
  if (m === 'prefer' || m === 'preferred') {
    return { ssl: true, sslMode: 'prefer' }
  }
  if (m === 'require' || m === 'required' || m === 'true' || m === '1') {
    return { ssl: true, sslMode: 'require' }
  }
  if (m === 'verify-ca') {
    return { ssl: true, sslMode: 'verify-ca', rejectUnauthorized: true }
  }
  if (m === 'verify-full' || m === 'verify-identity') {
    return { ssl: true, sslMode: 'verify-full', rejectUnauthorized: true }
  }
  return null
}

function parseJdbcUri(trimmed: string): ParseUriResult {
  const afterJdbc = trimmed.slice(5)
  const colonIdx = afterJdbc.indexOf(':')
  if (colonIdx <= 0) {
    return { ok: false, error: 'Invalid JDBC URL: expected jdbc:<subprotocol>:...' }
  }
  const subprotocol = afterJdbc.slice(0, colonIdx).toLowerCase()
  const driverClass = JDBC_SUBPROTOCOL_CLASSES[subprotocol]
  return {
    ok: true,
    value: {
      engineId: 'custom_jdbc',
      dbType: 'jdbc',
      driverProfile: 'custom_jdbc',
      host: '',
      port: 0,
      user: '',
      customJdbcUrl: trimmed,
      ...(driverClass ? { customJdbcClass: driverClass } : {}),
    },
  }
}

function parseFileUri(engineId: 'sqlite' | 'duckdb', raw: string): ParseUriResult {
  const idx = raw.indexOf('://')
  const rest = idx >= 0 ? raw.slice(idx + 3) : raw
  const pathOnly = rest.split('?')[0].split('#')[0].trim()
  if (!pathOnly) {
    return { ok: false, error: `Missing file path in ${engineId} URI` }
  }
  const host = pathOnly.toLowerCase() === ':memory:' ? ':memory:' : safeDecode(pathOnly)
  return {
    ok: true,
    value: {
      engineId,
      dbType: engineId,
      host,
      port: 0,
      user: '',
    },
  }
}

/**
 * Parse a database connection URI into structured `NewConnectionModal` fields.
 * Pure function with zero side effects; never persists credentials.
 */
export function parseConnectionUri(rawInput: string): ParseUriResult {
  const trimmed = rawInput.trim()
  if (!trimmed) {
    return { ok: false, error: 'Connection URI is empty' }
  }

  if (trimmed.toLowerCase().startsWith('jdbc:')) {
    return parseJdbcUri(trimmed)
  }

  const schemeMatch = trimmed.match(/^([a-zA-Z][a-zA-Z0-9+.-]*):\/\//)
  if (!schemeMatch) {
    return { ok: false, error: 'Invalid connection URI: missing scheme (e.g. postgresql:// or jdbc:)' }
  }
  const scheme = schemeMatch[1].toLowerCase()
  const mapping = SCHEME_TO_ENGINE[scheme]
  if (!mapping) {
    return { ok: false, error: `Unsupported URI scheme: ${scheme}` }
  }

  if (mapping.engineId === 'sqlite' || mapping.engineId === 'duckdb') {
    return parseFileUri(mapping.engineId, trimmed)
  }

  const engine = findEngine(mapping.engineId)
  if (!engine) {
    return { ok: false, error: `Unknown engine for scheme: ${scheme}` }
  }

  // Rewrite scheme to `http://` so WHATWG URL parses IPv6, userinfo, port, path, and query consistently.
  const rest = trimmed.slice(schemeMatch[0].length)
  let parsed: URL
  try {
    parsed = new URL(`http://${rest}`)
  } catch {
    return { ok: false, error: 'Malformed connection URI' }
  }

  const host = parsed.hostname.replace(/^\[|\]$/g, '')
  if (!host) {
    return { ok: false, error: 'Connection URI is missing host' }
  }
  const port = parsed.port ? Number(parsed.port) : engine.defaultPort
  if (!Number.isFinite(port) || port < 0 || port > 65535) {
    return { ok: false, error: `Invalid port in URI: ${parsed.port}` }
  }

  const user = parsed.username ? safeDecode(parsed.username) : ''
  const secret = parsed.password ? safeDecode(parsed.password) : undefined

  const rawPath = parsed.pathname.replace(/^\/+/, '')
  let database: string | undefined = rawPath ? safeDecode(rawPath) : undefined
  if (engine.dbType === 'redis' && database && /^\d+$/.test(database)) {
    database = `db${database}`
  }

  let ssl: boolean | undefined = mapping.sslDefault ? true : undefined
  let sslMode: string | undefined
  let sslRejectUnauthorized: boolean | undefined
  const remainingParams: string[] = []

  for (const [k, v] of parsed.searchParams.entries()) {
    const lk = k.toLowerCase()
    if (lk === 'sslmode' || lk === 'ssl-mode') {
      const norm = normalizeSslMode(v)
      if (norm) {
        ssl = norm.ssl
        sslMode = norm.sslMode
        if (norm.rejectUnauthorized !== undefined) sslRejectUnauthorized = norm.rejectUnauthorized
        continue
      }
    }
    if (lk === 'ssl' || lk === 'tls') {
      const lv = v.toLowerCase()
      if (lv === 'true' || lv === '1' || lv === 'yes') {
        ssl = true
        continue
      }
      if (lv === 'false' || lv === '0' || lv === 'no') {
        ssl = false
        sslMode = 'disable'
        continue
      }
    }
    if (lk === 'tlsinsecure' || lk === 'tlsallowinvalidcertificates') {
      if (v.toLowerCase() === 'true' || v === '1') {
        sslRejectUnauthorized = false
        continue
      }
    }
    remainingParams.push(`${encodeURIComponent(k)}=${encodeURIComponent(v)}`)
  }

  if (parsed.hash.toLowerCase() === '#insecure' && ssl) {
    sslRejectUnauthorized = false
  }

  const options = remainingParams.length > 0 ? remainingParams.join('&') : undefined

  return {
    ok: true,
    value: {
      engineId: engine.id,
      dbType: engine.dbType,
      ...(engine.driverProfile ? { driverProfile: engine.driverProfile } : {}),
      host,
      port,
      user,
      ...(secret ? { secret } : {}),
      ...(database ? { database } : {}),
      ...(ssl !== undefined ? { ssl } : {}),
      ...(sslMode ? { sslMode } : {}),
      ...(sslRejectUnauthorized !== undefined ? { sslRejectUnauthorized } : {}),
      ...(options ? { options } : {}),
    },
  }
}
