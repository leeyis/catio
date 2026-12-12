import { describe, it, expect } from 'vitest'
import {
  parseDbeaverConnections,
  parseNavicatConnections,
  parseDataGripConnections,
  parseAnotherRedisConnections,
  parseRdmConnections,
  parseSqlarkConnections,
  parseImportFile,
  exportEncryptedBackup,
  decryptEncryptedBackup,
} from './connectionImport'

// ---- DBeaver: data-sources.json (raw, no credentials) ----

describe('parseDbeaverConnections', () => {
  it('maps a MySQL connection from configuration host/port/user', () => {
    const json = JSON.stringify({
      connections: {
        'mysql-1': {
          provider: 'mysql',
          name: 'prod-mysql',
          configuration: {
            host: 'db.example.com',
            port: '3306',
            'database-name': 'orders',
            user: 'appuser',
          },
        },
      },
    })
    const drafts = parseDbeaverConnections(json)
    expect(drafts).toHaveLength(1)
    const d = drafts[0]
    expect(d.name).toBe('prod-mysql')
    expect(d.dbType).toBe('mysql')
    expect(d.engineId).toBe('mysql')
    expect(d.host).toBe('db.example.com')
    expect(d.port).toBe(3306)
    expect(d.user).toBe('appuser')
    expect(d.database).toBe('orders')
    // No password available in a raw data-sources.json → draft needs auth.
    expect(d.needsAuth).toBe(true)
  })

  it('maps PostgreSQL provider to postgres engine', () => {
    const json = JSON.stringify({
      connections: {
        c1: {
          provider: 'postgresql',
          name: 'pg',
          configuration: { host: '10.0.0.5', port: '5432', user: 'postgres' },
        },
      },
    })
    const [d] = parseDbeaverConnections(json)
    expect(d.dbType).toBe('postgres')
    expect(d.engineId).toBe('postgres')
    expect(d.port).toBe(5432)
  })

  it('parses host/port/database out of a JDBC url when configuration lacks them', () => {
    const json = JSON.stringify({
      connections: {
        c1: {
          provider: 'postgresql',
          name: 'via-url',
          configuration: { url: 'jdbc:postgresql://urlhost:6432/mydb' },
        },
      },
    })
    const [d] = parseDbeaverConnections(json)
    expect(d.host).toBe('urlhost')
    expect(d.port).toBe(6432)
    expect(d.database).toBe('mydb')
  })

  it('maps a domestic engine (dameng) to the jdbc dameng profile', () => {
    const json = JSON.stringify({
      connections: {
        c1: {
          provider: 'dm',
          name: 'dm-server',
          configuration: { host: 'dmhost', port: '5236', user: 'SYSDBA' },
        },
      },
    })
    const [d] = parseDbeaverConnections(json)
    expect(d.dbType).toBe('jdbc')
    expect(d.engineId).toBe('dameng')
    expect(d.driverProfile).toBe('dameng')
  })

  it('falls back to the engine default port when none is given', () => {
    const json = JSON.stringify({
      connections: {
        c1: { provider: 'mysql', name: 'noport', configuration: { host: 'h' } },
      },
    })
    const [d] = parseDbeaverConnections(json)
    expect(d.port).toBe(3306)
  })

  it('deduplicates identical connections', () => {
    const entry = {
      provider: 'mysql',
      name: 'dup',
      configuration: { host: 'h', port: '3306', user: 'u', 'database-name': 'd' },
    }
    const json = JSON.stringify({ connections: { a: entry, b: entry } })
    expect(parseDbeaverConnections(json)).toHaveLength(1)
  })

  it('returns [] for non-DBeaver JSON', () => {
    expect(parseDbeaverConnections('{"foo":1}')).toEqual([])
  })

  it('throws on invalid JSON', () => {
    expect(() => parseDbeaverConnections('not json')).toThrow()
  })
})

// ---- Navicat: .ncx XML ----

describe('parseNavicatConnections', () => {
  it('maps a MySQL connection from a Navicat .ncx attribute node', () => {
    const xml = `<?xml version="1.0" encoding="UTF-8"?>
      <Connections>
        <Connection ConnectionName="nav-mysql" ConnType="MySQL"
          Host="mysql.local" Port="3306" UserName="root" Database="shop"/>
      </Connections>`
    const drafts = parseNavicatConnections(xml)
    expect(drafts).toHaveLength(1)
    const d = drafts[0]
    expect(d.name).toBe('nav-mysql')
    expect(d.dbType).toBe('mysql')
    expect(d.host).toBe('mysql.local')
    expect(d.port).toBe(3306)
    expect(d.user).toBe('root')
    expect(d.database).toBe('shop')
    expect(d.needsAuth).toBe(true)
  })

  it('maps a PostgreSQL Navicat connection', () => {
    const xml = `<Connections>
      <Connection ConnectionName="nav-pg" ConnType="PostgreSQL" Host="pg.local" Port="5432" UserName="postgres"/>
    </Connections>`
    const [d] = parseNavicatConnections(xml)
    expect(d.dbType).toBe('postgres')
    expect(d.engineId).toBe('postgres')
  })

  it('falls back to the engine default port when Port is absent', () => {
    const xml = `<Connections>
      <Connection ConnectionName="nav" ConnType="MySQL" Host="h" UserName="u"/>
    </Connections>`
    const [d] = parseNavicatConnections(xml)
    expect(d.port).toBe(3306)
  })

  it('skips non-database connection types (ssh/ftp)', () => {
    const xml = `<Connections>
      <Connection ConnectionName="tunnel" ConnType="SSH" Host="h" UserName="u"/>
    </Connections>`
    expect(parseNavicatConnections(xml)).toEqual([])
  })

  it('throws on invalid XML', () => {
    expect(() => parseNavicatConnections('<broken')).toThrow()
  })
})

// ---- Auto-detect dispatcher ----

describe('parseImportFile', () => {
  it('detects DBeaver JSON by extension/content', () => {
    const json = JSON.stringify({
      connections: { c1: { provider: 'mysql', name: 'a', configuration: { host: 'h' } } },
    })
    const r = parseImportFile('data-sources.json', json)
    expect(r.source).toBe('dbeaver')
    expect(r.drafts).toHaveLength(1)
  })

  it('detects Navicat XML by extension/content', () => {
    const xml = `<Connections><Connection ConnectionName="a" ConnType="MySQL" Host="h" UserName="u"/></Connections>`
    const r = parseImportFile('export.ncx', xml)
    expect(r.source).toBe('navicat')
    expect(r.drafts).toHaveLength(1)
  })
})

// ---- DataGrip: dataSources.xml ----

describe('parseDataGripConnections', () => {
  it('parses JetBrains dataSources.xml, strips password/secret attributes, and marks needsAuth', () => {
    const xml = `<?xml version="1.0" encoding="UTF-8"?>
      <project version="4">
        <component name="DataSourceManagerImpl" format="xml">
          <data-source source="LOCAL" name="dg-orders-pg" uuid="u-1">
            <driver-ref>postgresql</driver-ref>
            <jdbc-driver>org.postgresql.Driver</jdbc-driver>
            <jdbc-url>jdbc:postgresql://pg.internal:5432/orders</jdbc-url>
            <user-name>analyst</user-name>
            <password>SuperSecretPassword123!</password>
          </data-source>
          <data-source source="LOCAL" name="dg-mysql" uuid="u-2">
            <driver-ref>mysql.8</driver-ref>
            <jdbc-url>jdbc:mysql://mysql.internal:3307/billing?useSSL=true</jdbc-url>
            <user-name>billing_ro</user-name>
          </data-source>
        </component>
      </project>`
    const drafts = parseDataGripConnections(xml)
    expect(drafts).toHaveLength(2)
    expect(drafts[0]).toMatchObject({
      name: 'dg-orders-pg',
      dbType: 'postgres',
      engineId: 'postgres',
      host: 'pg.internal',
      port: 5432,
      user: 'analyst',
      database: 'orders',
      needsAuth: true,
    })
    expect(JSON.stringify(drafts)).not.toContain('SuperSecretPassword123!')
    expect(drafts[1]).toMatchObject({
      name: 'dg-mysql',
      dbType: 'mysql',
      host: 'mysql.internal',
      port: 3307,
      database: 'billing',
      needsAuth: true,
    })
  })

  it('rejects XXE / DOCTYPE payloads and malformed XML', () => {
    const xxe = `<?xml version="1.0"?><!DOCTYPE foo [<!ENTITY xxe SYSTEM "file:///etc/passwd">]><project><data-source name="&xxe;"/></project>`
    expect(() => parseDataGripConnections(xxe)).toThrow(/DOCTYPE|ENTITY|XXE/i)
    expect(() => parseDataGripConnections('<project><broken')).toThrow()
  })
})

// ---- Another Redis Desktop Manager ----

describe('parseAnotherRedisConnections', () => {
  it('parses ARDM JSON export, strips auth/password, and enforces needsAuth=true', () => {
    const json = JSON.stringify([
      {
        name: 'ardm-prod-redis',
        host: 'redis.prod.local',
        port: 6380,
        username: 'default',
        auth: 'redis-plaintext-secret',
        db: 2,
        sslOptions: { key: 'PRIVATE KEY MATERIAL' },
      },
    ])
    const drafts = parseAnotherRedisConnections(json)
    expect(drafts).toHaveLength(1)
    expect(drafts[0]).toMatchObject({
      name: 'ardm-prod-redis',
      dbType: 'redis',
      engineId: 'redis',
      host: 'redis.prod.local',
      port: 6380,
      user: 'default',
      database: '2',
      ssl: true,
      needsAuth: true,
    })
    expect(JSON.stringify(drafts)).not.toContain('redis-plaintext-secret')
    expect(JSON.stringify(drafts)).not.toContain('PRIVATE KEY MATERIAL')
  })

  it('throws on invalid JSON', () => {
    expect(() => parseAnotherRedisConnections('{broken')).toThrow()
  })
})

// ---- RDM (Redis Desktop Manager / RESP.app) ----

describe('parseRdmConnections', () => {
  it('parses RDM JSON export, strips auth/ssh_password, and enforces needsAuth=true', () => {
    const json = JSON.stringify([
      {
        name: 'rdm-cache',
        host: '10.2.3.4',
        port: 6379,
        auth: 'rdm-secret-999',
        ssh_password: 'ssh-secret-888',
        keys_pattern: '*',
        ssl: false,
      },
    ])
    const drafts = parseRdmConnections(json)
    expect(drafts).toHaveLength(1)
    expect(drafts[0]).toMatchObject({
      name: 'rdm-cache',
      dbType: 'redis',
      engineId: 'redis',
      host: '10.2.3.4',
      port: 6379,
      needsAuth: true,
    })
    expect(JSON.stringify(drafts)).not.toContain('rdm-secret-999')
    expect(JSON.stringify(drafts)).not.toContain('ssh-secret-888')
  })
})

// ---- SQLark ----

describe('parseSqlarkConnections', () => {
  it('parses SQLark JSON connections including domestic engines and strips ciphertext', () => {
    const json = JSON.stringify({
      connections: [
        {
          name: 'sqlark-dm8',
          dbType: 'DM',
          host: '192.168.10.50',
          port: 5236,
          username: 'SYSDBA',
          password: 'ENC(abcdef123456)',
          schema: 'SALES',
        },
        {
          name: 'sqlark-pg',
          databaseType: 'PostgreSQL',
          ip: '192.168.10.51',
          port: 5432,
          user: 'postgres',
          database: 'warehouse',
        },
      ],
    })
    const drafts = parseSqlarkConnections(json)
    expect(drafts).toHaveLength(2)
    expect(drafts[0]).toMatchObject({
      name: 'sqlark-dm8',
      dbType: 'jdbc',
      engineId: 'dameng',
      driverProfile: 'dameng',
      host: '192.168.10.50',
      port: 5236,
      user: 'SYSDBA',
      database: 'SALES',
      needsAuth: true,
    })
    expect(JSON.stringify(drafts)).not.toContain('ENC(abcdef123456)')
    expect(drafts[1]).toMatchObject({
      name: 'sqlark-pg',
      dbType: 'postgres',
      host: '192.168.10.51',
      port: 5432,
      database: 'warehouse',
      needsAuth: true,
    })
  })
})

// ---- Auto-detect for all 6 tools ----

describe('parseImportFile (6 tools)', () => {
  it('auto-detects DataGrip, ARDM, RDM, and SQLark files', () => {
    const dg = parseImportFile(
      'dataSources.xml',
      `<project><component name="DataSourceManagerImpl"><data-source name="pg1"><driver-ref>postgresql</driver-ref><jdbc-url>jdbc:postgresql://h:5432/db</jdbc-url></data-source></component></project>`,
    )
    expect(dg.source).toBe('datagrip')
    expect(dg.drafts).toHaveLength(1)

    const ardm = parseImportFile(
      'ardm-connections.json',
      JSON.stringify([{ name: 'r1', host: '127.0.0.1', port: 6379, auth: 'pw', db: 0 }]),
    )
    expect(ardm.source).toBe('ardm')
    expect(ardm.drafts).toHaveLength(1)

    const rdm = parseImportFile(
      'rdm.json',
      JSON.stringify([{ name: 'r2', host: '127.0.0.1', port: 6379, keys_pattern: '*', auth: 'pw' }]),
    )
    expect(rdm.source).toBe('rdm')
    expect(rdm.drafts).toHaveLength(1)

    const sqlark = parseImportFile(
      'sqlark-export.json',
      JSON.stringify({ connections: [{ name: 'dm1', dbType: 'DM', host: '10.0.0.9', port: 5236, username: 'SYSDBA' }] }),
    )
    expect(sqlark.source).toBe('sqlark')
    expect(sqlark.drafts).toHaveLength(1)
  })
})

// ---- Encrypted Local Backup (AES-GCM) ----

describe('encrypted local backup', () => {
  it('round-trips encrypted DB connection backups and fails explicitly on wrong passphrase', async () => {
    const profiles = [
      {
        id: 'db-1',
        name: 'prod-orders-pg',
        dbType: 'postgres' as const,
        engineId: 'postgres',
        host: '10.0.1.10',
        port: 5432,
        user: 'app',
        database: 'orders',
        ssl: true,
        isProduction: true,
        readOnly: true,
      },
      {
        id: 'db-2',
        name: 'cache-redis',
        dbType: 'redis' as const,
        engineId: 'redis',
        host: '10.0.1.20',
        port: 6379,
        user: '',
      },
    ]

    const encrypted = await exportEncryptedBackup(profiles, 'correct-horse-battery-staple')
    // Ciphertext must not contain plaintext host/names
    expect(encrypted).not.toContain('prod-orders-pg')
    expect(encrypted).not.toContain('10.0.1.10')

    // Wrong passphrase MUST fail explicitly
    await expect(decryptEncryptedBackup(encrypted, 'wrong-passphrase-123')).rejects.toThrow()

    // Correct passphrase restores drafts with needsAuth=true and zero secrets
    const restored = await decryptEncryptedBackup(encrypted, 'correct-horse-battery-staple')
    expect(restored).toHaveLength(2)
    expect(restored[0]).toMatchObject({
      name: 'prod-orders-pg',
      dbType: 'postgres',
      host: '10.0.1.10',
      port: 5432,
      isProduction: true,
      readOnly: true,
      needsAuth: true,
    })
    expect(restored[1]).toMatchObject({
      name: 'cache-redis',
      dbType: 'redis',
      port: 6379,
      needsAuth: true,
    })
  })
})
