import { describe, it, expect } from 'vitest'
import { DB_ENGINES, ENGINE_GROUP_ORDER, enginesByGroup, findEngine, matchEngineId } from './dbEngines'
import { dbLogo } from './logos'

describe('DB_ENGINES catalog', () => {
  it('has unique ids', () => {
    const ids = DB_ENGINES.map(e => e.id)
    expect(new Set(ids).size).toBe(ids.length)
  })

  it('only references known backend protocol families', () => {
    const families = new Set([
      'postgres', 'mysql', 'sqlite', 'duckdb', 'sqlserver',
      'clickhouse', 'elasticsearch', 'rqlite', 'mongodb', 'redis', 'jdbc',
    ])
    for (const e of DB_ENGINES) expect(families.has(e.dbType)).toBe(true)
  })

  it('all JDBC-family engines carry a driverProfile (the engine selector)', () => {
    for (const e of DB_ENGINES.filter(e => e.dbType === 'jdbc')) {
      expect(e.driverProfile, `${e.id} needs a driverProfile`).toBeTruthy()
    }
  })

  it('every engine belongs to a known group', () => {
    for (const e of DB_ENGINES) expect(ENGINE_GROUP_ORDER).toContain(e.group)
  })

  it('maps protocol-family variants to the right dbType + profile', () => {
    expect(findEngine('cockroachdb')).toMatchObject({ dbType: 'postgres', driverProfile: 'cockroachdb', defaultPort: 26257 })
    expect(findEngine('tidb')).toMatchObject({ dbType: 'mysql', driverProfile: 'tidb', defaultPort: 4000 })
    expect(findEngine('oceanbase-oracle')).toMatchObject({ dbType: 'mysql', driverProfile: 'oceanbase-oracle' })
    expect(findEngine('kingbase')).toMatchObject({ dbType: 'postgres', driverProfile: 'kingbase' })
    // 对齐 DBX 引擎覆盖:补齐 MySQL 协议兼容的国产/云数据库(此前缺失)。
    expect(findEngine('greatsql')).toMatchObject({ dbType: 'mysql', driverProfile: 'greatsql' })
    expect(findEngine('polardb')).toMatchObject({ dbType: 'mysql', driverProfile: 'polardb' })
    expect(findEngine('tdsql')).toMatchObject({ dbType: 'mysql', driverProfile: 'tdsql' })
  })

  it('plain family engines carry no driverProfile', () => {
    expect(findEngine('postgres')?.driverProfile).toBeUndefined()
    expect(findEngine('mysql')?.driverProfile).toBeUndefined()
  })

  it('file-based engines have port 0', () => {
    expect(findEngine('sqlite')?.defaultPort).toBe(0)
    expect(findEngine('duckdb')?.defaultPort).toBe(0)
  })

  it('every engine resolves a brand logo (no short-code fallback)', () => {
    const missing = DB_ENGINES.filter(e => dbLogo(e.id) === null).map(e => e.id)
    expect(missing, `engines without a logo: ${missing.join(', ')}`).toEqual([])
  })

  it('registers custom_jdbc while retaining all 57 existing engines', () => {
    expect(DB_ENGINES.length).toBeGreaterThanOrEqual(58)
    expect(findEngine('custom_jdbc')).toMatchObject({
      id: 'custom_jdbc',
      dbType: 'jdbc',
      driverProfile: 'custom_jdbc',
      group: 'jdbc',
    })
    expect(dbLogo('custom_jdbc')).toBe('/logos/db/jdbc.svg')
  })
})

describe('enginesByGroup', () => {
  it('partitions every engine exactly once, in group order', () => {
    const grouped = enginesByGroup()
    expect(grouped.map(g => g.group)).toEqual(ENGINE_GROUP_ORDER)
    const flat = grouped.flatMap(g => g.engines)
    expect(flat.length).toBe(DB_ENGINES.length)
  })
})

describe('matchEngineId (reverse lookup for legacy profiles)', () => {
  it('resolves a dbType+profile back to its catalog id', () => {
    expect(matchEngineId('postgres', 'cockroachdb')).toBe('cockroachdb')
    expect(matchEngineId('mysql', 'mariadb')).toBe('mariadb')
  })
  it('resolves a bare family (no profile) to the plain engine', () => {
    expect(matchEngineId('postgres')).toBe('postgres')
    expect(matchEngineId('mysql', undefined)).toBe('mysql')
  })
  it('returns undefined for an unknown combination', () => {
    expect(matchEngineId('postgres', 'no-such-profile')).toBeUndefined()
    expect(matchEngineId(undefined)).toBeUndefined()
  })
})
