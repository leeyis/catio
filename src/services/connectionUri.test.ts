import { describe, it, expect } from 'vitest'
import { parseConnectionUri } from './connectionUri'

describe('services/connectionUri', () => {
  it('parses PostgreSQL URI with credentials, sslmode, and options', () => {
    const res = parseConnectionUri('postgresql://app_user:p%40ss%3A123@db.prod.internal:5433/orders?sslmode=verify-full&application_name=catio')
    expect(res.ok).toBe(true)
    if (!res.ok) return
    expect(res.value).toMatchObject({
      engineId: 'postgres',
      dbType: 'postgres',
      host: 'db.prod.internal',
      port: 5433,
      user: 'app_user',
      secret: 'p@ss:123',
      database: 'orders',
      ssl: true,
      sslMode: 'verify-full',
      options: 'application_name=catio',
    })
  })

  it('parses MySQL and MariaDB URIs with default port 3306', () => {
    const mysql = parseConnectionUri('mysql://root:secret@10.0.1.20/billing?ssl-mode=REQUIRED')
    expect(mysql.ok).toBe(true)
    if (mysql.ok) {
      expect(mysql.value).toMatchObject({
        engineId: 'mysql',
        dbType: 'mysql',
        host: '10.0.1.20',
        port: 3306,
        user: 'root',
        secret: 'secret',
        database: 'billing',
        ssl: true,
        sslMode: 'require',
      })
    }

    const maria = parseConnectionUri('mariadb://admin@maria.local/app')
    expect(maria.ok).toBe(true)
    if (maria.ok) {
      expect(maria.value.engineId).toBe('mariadb')
      expect(maria.value.dbType).toBe('mysql')
      expect(maria.value.port).toBe(3306)
    }
  })

  it('parses Redis and Rediss URIs with DB index and TLS', () => {
    const res = parseConnectionUri('rediss://:my%23pass@redis.internal:6380/2')
    expect(res.ok).toBe(true)
    if (!res.ok) return
    expect(res.value).toMatchObject({
      engineId: 'redis',
      dbType: 'redis',
      host: 'redis.internal',
      port: 6380,
      secret: 'my#pass',
      database: 'db2',
      ssl: true,
    })
  })

  it('parses MongoDB URI preserving authSource and tls', () => {
    const res = parseConnectionUri('mongodb://catio:pw@mongo.internal:27017/shop?authSource=admin&tls=true')
    expect(res.ok).toBe(true)
    if (!res.ok) return
    expect(res.value).toMatchObject({
      engineId: 'mongodb',
      dbType: 'mongodb',
      host: 'mongo.internal',
      port: 27017,
      user: 'catio',
      secret: 'pw',
      database: 'shop',
      ssl: true,
      options: 'authSource=admin',
    })
  })

  it('parses SQLite file/memory URIs', () => {
    const mem = parseConnectionUri('sqlite://:memory:')
    expect(mem.ok).toBe(true)
    if (mem.ok) {
      expect(mem.value).toMatchObject({ engineId: 'sqlite', dbType: 'sqlite', host: ':memory:', port: 0 })
    }
    const file = parseConnectionUri('sqlite:///tmp/demo.db')
    expect(file.ok).toBe(true)
    if (file.ok) {
      expect(file.value).toMatchObject({ engineId: 'sqlite', dbType: 'sqlite', host: '/tmp/demo.db', port: 0 })
    }
  })

  it('parses custom JDBC URIs to custom_jdbc or known JDBC engine', () => {
    const h2 = parseConnectionUri('jdbc:h2:mem:test_db;DB_CLOSE_DELAY=-1')
    expect(h2.ok).toBe(true)
    if (h2.ok) {
      expect(h2.value.engineId).toBe('custom_jdbc')
      expect(h2.value.dbType).toBe('jdbc')
      expect(h2.value.customJdbcUrl).toBe('jdbc:h2:mem:test_db;DB_CLOSE_DELAY=-1')
      expect(h2.value.customJdbcClass).toBe('org.h2.Driver')
    }

    const custom = parseConnectionUri('jdbc:vendor://10.0.0.8:9999/analytics')
    expect(custom.ok).toBe(true)
    if (custom.ok) {
      expect(custom.value.engineId).toBe('custom_jdbc')
      expect(custom.value.dbType).toBe('jdbc')
      expect(custom.value.customJdbcUrl).toBe('jdbc:vendor://10.0.0.8:9999/analytics')
    }
  })

  it('handles IPv6 hosts and rejects empty or unsupported schemes', () => {
    const v6 = parseConnectionUri('postgres://u:p@[::1]:5432/app')
    expect(v6.ok).toBe(true)
    if (v6.ok) {
      expect(v6.value.host).toBe('::1')
      expect(v6.value.port).toBe(5432)
    }

    expect(parseConnectionUri('').ok).toBe(false)
    expect(parseConnectionUri('ftp://example.com/file').ok).toBe(false)
  })
})
