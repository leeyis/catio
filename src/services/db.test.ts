import { describe, it, expect, vi, beforeEach } from 'vitest'

const invokeMock = vi.fn()
vi.mock('@tauri-apps/api/core', () => ({ invoke: (...a: unknown[]) => invokeMock(...a) }))

describe('services/db', () => {
  beforeEach(() => { invokeMock.mockReset() })

  it('dbConnect forwards args to invoke under Tauri', async () => {
    ;(window as unknown as Record<string, unknown>).__TAURI_INTERNALS__ = {}
    invokeMock.mockResolvedValue({ connId: 'conn-1', version: 'PostgreSQL 16', capabilities: {} })
    const { dbConnect } = await import('./db')
    const r = await dbConnect({ dbType: 'postgres', host: 'h', port: 5432, user: 'u', secret: 'p' })
    expect(invokeMock).toHaveBeenCalledWith('db_connect', expect.objectContaining({ args: expect.any(Object) }))
    expect(r.connId).toBe('conn-1')
    delete (window as unknown as Record<string, unknown>).__TAURI_INTERNALS__
  })

  it('testConnection forwards args to db_test_connection under Tauri', async () => {
    ;(window as unknown as Record<string, unknown>).__TAURI_INTERNALS__ = {}
    invokeMock.mockResolvedValue({ version: 'PostgreSQL 16.2', latencyMs: 12 })
    const { testConnection } = await import('./db')
    const r = await testConnection({ dbType: 'postgres', host: 'h', port: 5432, user: 'u', secret: 'p' })
    expect(invokeMock).toHaveBeenCalledWith('db_test_connection', expect.objectContaining({ args: expect.any(Object) }))
    expect(r.version).toBe('PostgreSQL 16.2')
    expect(r.latencyMs).toBe(12)
    delete (window as unknown as Record<string, unknown>).__TAURI_INTERNALS__
  })

  it('testConnection throws outside Tauri', async () => {
    const { testConnection } = await import('./db')
    await expect(testConnection({ dbType: 'postgres', host: 'h', port: 5432, user: 'u' }))
      .rejects.toThrow('Tauri')
    expect(invokeMock).not.toHaveBeenCalled()
  })

  it('tableQuery forwards WHERE/ORDER BY + paging to db_table_query under Tauri', async () => {
    ;(window as unknown as Record<string, unknown>).__TAURI_INTERNALS__ = {}
    invokeMock.mockResolvedValue({ columns: [], rows: [] })
    const { tableQuery } = await import('./db')
    await tableQuery('conn-1', 'public', 'orders', "status = 'paid'", 'created_at DESC', 100, 0)
    expect(invokeMock).toHaveBeenCalledWith('db_table_query', {
      connId: 'conn-1', schema: 'public', table: 'orders',
      whereClause: "status = 'paid'", orderBy: 'created_at DESC', limit: 100, offset: 0,
    })
    delete (window as unknown as Record<string, unknown>).__TAURI_INTERNALS__
  })

  it('dbConnectArgsFromProfile threads SSL/TLS fields (the broken direct-connect path)', async () => {
    const { dbConnectArgsFromProfile } = await import('./db')
    const args = dbConnectArgsFromProfile({
      dbType: 'postgres', host: 'db.example.com', port: 5432, user: 'app',
      database: 'orders', driverProfile: 'cockroachdb', options: 'a=1',
      ssl: true, sslMode: 'verify-full', caCertPath: '/etc/ssl/ca.pem',
      sslRejectUnauthorized: false,
    }, 'secret-pw')
    expect(args).toMatchObject({
      dbType: 'postgres', host: 'db.example.com', port: 5432, user: 'app',
      database: 'orders', driverProfile: 'cockroachdb', options: 'a=1',
      ssl: true, sslMode: 'verify-full', caCertPath: '/etc/ssl/ca.pem',
      sslRejectUnauthorized: false, secret: 'secret-pw',
    })
  })

  it('dbConnectArgsFromProfile omits SSL fields entirely when SSL is off', async () => {
    const { dbConnectArgsFromProfile } = await import('./db')
    const args = dbConnectArgsFromProfile({
      dbType: 'mysql', host: 'h', port: 3306, user: 'u',
    }, 'pw')
    expect('ssl' in args).toBe(false)
    expect('sslMode' in args).toBe(false)
    expect('caCertPath' in args).toBe(false)
    expect('sslRejectUnauthorized' in args).toBe(false)
  })

  it('dbConnectArgsFromProfile omits secret when none is given', async () => {
    const { dbConnectArgsFromProfile } = await import('./db')
    const args = dbConnectArgsFromProfile({ dbType: 'redis', host: 'h', port: 6379, user: '' })
    expect('secret' in args).toBe(false)
  })

  it('runQuery falls back to mock outside Tauri', async () => {
    const { runQuery } = await import('./db')
    const r = await runQuery('any', 'SELECT 1')
    expect(r.columns.length).toBeGreaterThan(0)
    expect(Array.isArray(r.rows)).toBe(true)
  })

  it('runQuery forwards default namespace under Tauri', async () => {
    ;(window as unknown as Record<string, unknown>).__TAURI_INTERNALS__ = {}
    invokeMock.mockResolvedValue({ columns: [], rows: [] })
    const { runQuery } = await import('./db')
    await runQuery('conn-1', 'SELECT * FROM orders', 'dwd')
    expect(invokeMock).toHaveBeenCalledWith('db_query', {
      connId: 'conn-1',
      sql: 'SELECT * FROM orders',
      defaultNamespace: 'dwd',
    })
    delete (window as unknown as Record<string, unknown>).__TAURI_INTERNALS__
  })

  it('runExplain forwards default namespace so EXPLAIN runs against the selected schema', async () => {
    // 真机缺陷:不传选中库时 EXPLAIN 落连接默认库,对未限定库名的查询报「默认库.表 不存在」。
    ;(window as unknown as Record<string, unknown>).__TAURI_INTERNALS__ = {}
    invokeMock.mockResolvedValue({ columns: [], rows: [] })
    const { runExplain } = await import('./db')
    await runExplain('conn-1', 'SELECT * FROM ods_org_issueinfo', 'eastmoney')
    expect(invokeMock).toHaveBeenCalledWith('db_explain', {
      connId: 'conn-1',
      sql: 'SELECT * FROM ods_org_issueinfo',
      defaultNamespace: 'eastmoney',
    })
    delete (window as unknown as Record<string, unknown>).__TAURI_INTERNALS__
  })

  it('runQuery forwards connection meta (name/engine/profileId) under Tauri', async () => {
    ;(window as unknown as Record<string, unknown>).__TAURI_INTERNALS__ = {}
    invokeMock.mockResolvedValue({ columns: [], rows: [] })
    const { runQuery } = await import('./db')
    await runQuery('conn-1', 'SELECT 1', undefined, { name: 'ttfund', engine: 'mongodb', profileId: 'db-7' })
    expect(invokeMock).toHaveBeenCalledWith('db_query', {
      connId: 'conn-1',
      sql: 'SELECT 1',
      connName: 'ttfund',
      engine: 'mongodb',
      profileId: 'db-7',
    })
    delete (window as unknown as Record<string, unknown>).__TAURI_INTERNALS__
  })

  it('previewDml forwards to db_preview_dml under Tauri and returns the SQL', async () => {
    ;(window as unknown as Record<string, unknown>).__TAURI_INTERNALS__ = {}
    invokeMock.mockResolvedValue('UPDATE public.orders SET status = $1 WHERE id = $2')
    const { previewDml } = await import('./db')
    const req = {
      table: 'orders', schema: 'public', kind: 'update' as const,
      pk: [['id', 11] as [string, unknown]],
      cells: [['status', 'shipped'] as [string, unknown]],
    }
    const sql = await previewDml('conn-1', req)
    expect(invokeMock).toHaveBeenCalledWith('db_preview_dml', { connId: 'conn-1', req })
    expect(sql).toBe('UPDATE public.orders SET status = $1 WHERE id = $2')
    delete (window as unknown as Record<string, unknown>).__TAURI_INTERNALS__
  })

  it('queryPage falls back to mock outside Tauri', async () => {
    const { queryPage } = await import('./db')
    const r = await queryPage('any', 'SELECT 1', 50, 0)
    expect(r.columns.length).toBeGreaterThan(0)
  })

  it('queryPage forwards default namespace under Tauri', async () => {
    ;(window as unknown as Record<string, unknown>).__TAURI_INTERNALS__ = {}
    invokeMock.mockResolvedValue({ columns: [], rows: [] })
    const { queryPage } = await import('./db')
    await queryPage('conn-1', 'SELECT * FROM orders', 100, 100, 'dwd')
    expect(invokeMock).toHaveBeenCalledWith('db_query_page', {
      connId: 'conn-1',
      sql: 'SELECT * FROM orders',
      limit: 100,
      offset: 100,
      defaultNamespace: 'dwd',
    })
    delete (window as unknown as Record<string, unknown>).__TAURI_INTERNALS__
  })

  it('getHistory falls back to mock (DATA.history) outside Tauri', async () => {
    const { getHistory } = await import('./db')
    const { DATA } = await import('./mockData')
    const r = await getHistory('any')
    expect(r).toEqual(DATA.history)
    expect(invokeMock).not.toHaveBeenCalled()
  })

  it('schemaColumns returns [] outside Tauri (mock fallback)', async () => {
    const { schemaColumns } = await import('./db')
    const r = await schemaColumns('any', 'public')
    expect(r).toEqual([])
    expect(invokeMock).not.toHaveBeenCalled()
  })

  it('schemaColumns forwards to db_schema_columns under Tauri', async () => {
    ;(window as unknown as Record<string, unknown>).__TAURI_INTERNALS__ = {}
    invokeMock.mockResolvedValue([['orders', ['id', 'status']], ['customers', ['id', 'name']]])
    const { schemaColumns } = await import('./db')
    const r = await schemaColumns('conn-1', 'public')
    expect(invokeMock).toHaveBeenCalledWith('db_schema_columns', { connId: 'conn-1', schema: 'public' })
    expect(r).toEqual([['orders', ['id', 'status']], ['customers', ['id', 'name']]])
    delete (window as unknown as Record<string, unknown>).__TAURI_INTERNALS__
  })

  it('tableStructure threads column- and table-level comments from the backend', async () => {
    ;(window as unknown as Record<string, unknown>).__TAURI_INTERNALS__ = {}
    invokeMock.mockResolvedValue({
      comment: '机构发行信息表',
      columns: [
        { name: 'id', typeName: 'int', nullable: false, default: null, key: 'PK', comment: '主键' },
        { name: 'secucode', typeName: 'varchar(20)', nullable: true, default: null, key: '', comment: '证券代码' },
      ],
      indexes: [],
      fks: [],
    })
    const { tableStructure } = await import('./db')
    const st = await tableStructure('conn-1', 'eastmoney', 'ods_org_issueinfo')
    expect(invokeMock).toHaveBeenCalledWith('db_table_structure', { connId: 'conn-1', schema: 'eastmoney', table: 'ods_org_issueinfo' })
    expect(st.comment).toBe('机构发行信息表')
    expect(st.columns[0].comment).toBe('主键')
    expect(st.columns[1].comment).toBe('证券代码')
    delete (window as unknown as Record<string, unknown>).__TAURI_INTERNALS__
  })

  it('tableStructure defaults missing comments to empty strings (engines without native comments)', async () => {
    ;(window as unknown as Record<string, unknown>).__TAURI_INTERNALS__ = {}
    invokeMock.mockResolvedValue({
      columns: [{ name: 'id', typeName: 'int', nullable: false, default: null, key: 'PK' }],
      indexes: [],
      fks: [],
    })
    const { tableStructure } = await import('./db')
    const st = await tableStructure('conn-1', 'main', 't')
    expect(st.comment).toBe('')
    expect(st.columns[0].comment).toBe('')
    delete (window as unknown as Record<string, unknown>).__TAURI_INTERNALS__
  })

  it('tableStructure threads fk constraint name and the triggers list from the backend', async () => {
    ;(window as unknown as Record<string, unknown>).__TAURI_INTERNALS__ = {}
    invokeMock.mockResolvedValue({
      comment: '',
      columns: [],
      indexes: [],
      fks: [{ constraintName: 'fk_orders_user', column: 'user_id', references: 'public.users.id', onDelete: 'CASCADE', onUpdate: 'NO ACTION' }],
      triggers: [{ name: 'orders_audit', timing: 'AFTER', event: 'INSERT' }],
    })
    const { tableStructure } = await import('./db')
    const st = await tableStructure('conn-1', 'public', 'orders')
    expect(st.fks[0].name).toBe('fk_orders_user')
    expect(st.fks[0].col).toBe('user_id')
    expect(st.triggers![0].name).toBe('orders_audit')
    expect(st.triggers![0].timing).toBe('AFTER')
    expect(st.triggers![0].event).toBe('INSERT')
    delete (window as unknown as Record<string, unknown>).__TAURI_INTERNALS__
  })

  it('tableStructure defaults a missing triggers list to empty (engines without triggers)', async () => {
    ;(window as unknown as Record<string, unknown>).__TAURI_INTERNALS__ = {}
    invokeMock.mockResolvedValue({ columns: [], indexes: [], fks: [] })
    const { tableStructure } = await import('./db')
    const st = await tableStructure('conn-1', 'main', 't')
    expect(st.triggers).toEqual([])
    delete (window as unknown as Record<string, unknown>).__TAURI_INTERNALS__
  })

  it('dropObject forwards to db_drop_object under Tauri', async () => {
    ;(window as unknown as Record<string, unknown>).__TAURI_INTERNALS__ = {}
    invokeMock.mockResolvedValue(0)
    const { dropObject } = await import('./db')
    await dropObject('conn-1', 'TABLE', 'public', 'events')
    expect(invokeMock).toHaveBeenCalledWith('db_drop_object', {
      connId: 'conn-1', objectType: 'TABLE', schema: 'public', name: 'events',
    })
    delete (window as unknown as Record<string, unknown>).__TAURI_INTERNALS__
  })

  it('dropObject throws outside Tauri (no silent no-op for destructive ops)', async () => {
    const { dropObject } = await import('./db')
    await expect(dropObject('c', 'TABLE', undefined, 't')).rejects.toThrow('Tauri')
    expect(invokeMock).not.toHaveBeenCalled()
  })

  it('renameObject forwards old/new names to db_rename_object under Tauri', async () => {
    ;(window as unknown as Record<string, unknown>).__TAURI_INTERNALS__ = {}
    invokeMock.mockResolvedValue(0)
    const { renameObject } = await import('./db')
    await renameObject('conn-1', 'VIEW', 'public', 'active_users', 'enabled_users')
    expect(invokeMock).toHaveBeenCalledWith('db_rename_object', {
      connId: 'conn-1', objectType: 'VIEW', schema: 'public', oldName: 'active_users', newName: 'enabled_users',
    })
    delete (window as unknown as Record<string, unknown>).__TAURI_INTERNALS__
  })

  it('truncateTable forwards to db_truncate_table under Tauri', async () => {
    ;(window as unknown as Record<string, unknown>).__TAURI_INTERNALS__ = {}
    invokeMock.mockResolvedValue(0)
    const { truncateTable } = await import('./db')
    await truncateTable('conn-1', undefined, 'events')
    expect(invokeMock).toHaveBeenCalledWith('db_truncate_table', {
      connId: 'conn-1', schema: undefined, table: 'events',
    })
    delete (window as unknown as Record<string, unknown>).__TAURI_INTERNALS__
  })

  it('duplicateTableStructure forwards source/target to db_duplicate_table_structure under Tauri', async () => {
    ;(window as unknown as Record<string, unknown>).__TAURI_INTERNALS__ = {}
    invokeMock.mockResolvedValue(0)
    const { duplicateTableStructure } = await import('./db')
    await duplicateTableStructure('conn-1', 'public', 'users', 'users_copy')
    expect(invokeMock).toHaveBeenCalledWith('db_duplicate_table_structure', {
      connId: 'conn-1', schema: 'public', source: 'users', target: 'users_copy',
    })
    delete (window as unknown as Record<string, unknown>).__TAURI_INTERNALS__
  })

  it('dropTableChildObject forwards index/FK/trigger to db_drop_table_child_object under Tauri', async () => {
    ;(window as unknown as Record<string, unknown>).__TAURI_INTERNALS__ = {}
    invokeMock.mockResolvedValue(0)
    const { dropTableChildObject } = await import('./db')
    await dropTableChildObject('conn-1', 'INDEX', 'public', 'orders', 'idx_status')
    expect(invokeMock).toHaveBeenCalledWith('db_drop_table_child_object', {
      connId: 'conn-1', objectType: 'INDEX', schema: 'public', table: 'orders', name: 'idx_status',
    })
    delete (window as unknown as Record<string, unknown>).__TAURI_INTERNALS__
  })

  it('dropTableChildObject throws outside Tauri (no silent no-op for destructive ops)', async () => {
    const { dropTableChildObject } = await import('./db')
    await expect(dropTableChildObject('c', 'TRIGGER', undefined, 't', 'trg')).rejects.toThrow('Tauri')
    expect(invokeMock).not.toHaveBeenCalled()
  })

  it('getHistory forwards to db_history under Tauri', async () => {
    ;(window as unknown as Record<string, unknown>).__TAURI_INTERNALS__ = {}
    invokeMock.mockResolvedValue([{ id: 'hist-1', kind: 'sql', target: 'conn-1', text: 'SELECT 1', when: '0', dur: '1ms' }])
    const { getHistory } = await import('./db')
    const r = await getHistory('conn-1')
    expect(invokeMock).toHaveBeenCalledWith('db_history', { connId: 'conn-1' })
    expect(r[0].id).toBe('hist-1')
    delete (window as unknown as Record<string, unknown>).__TAURI_INTERNALS__
  })

  it('testTransport forwards to db_test_transport under Tauri and throws outside Tauri', async () => {
    const { testTransport } = await import('./db')
    const transport = { mode: 'socks5' as const, host: '127.0.0.1', port: 1080 }
    await expect(testTransport(transport, 'db.internal', 5432)).rejects.toThrow('Tauri')

    ;(window as unknown as Record<string, unknown>).__TAURI_INTERNALS__ = {}
    invokeMock.mockResolvedValue({ ok: true, latencyMs: 8, mode: 'socks5', targetEndpoint: 'db.internal:5432' })
    const r = await testTransport(transport, 'db.internal', 5432)
    expect(invokeMock).toHaveBeenCalledWith('db_test_transport', {
      transport,
      targetHost: 'db.internal',
      targetPort: 5432,
    })
    expect(r.ok).toBe(true)
    expect(r.latencyMs).toBe(8)
    delete (window as unknown as Record<string, unknown>).__TAURI_INTERNALS__
  })

  it('dbConnectArgsFromProfile threads transport for network DBs and omits it for file DBs', async () => {
    const { dbConnectArgsFromProfile } = await import('./db')
    const args = dbConnectArgsFromProfile({
      dbType: 'postgres',
      host: 'db.internal',
      port: 5432,
      user: 'app',
      transport: { mode: 'socks5', proxyHost: '127.0.0.1', proxyPort: 1080 },
    }, 'pw')
    expect(args.transport).toEqual({ mode: 'socks5', host: '127.0.0.1', port: 1080 })

    const fileArgs = dbConnectArgsFromProfile({
      dbType: 'sqlite',
      host: ':memory:',
      port: 0,
      user: '',
      transport: { mode: 'socks5', proxyHost: '127.0.0.1', proxyPort: 1080 },
    })
    expect('transport' in fileArgs).toBe(false)
  })

  it('unlockWrites forwards optional password parameter to db_unlock_writes when provided', async () => {
    ;(window as unknown as Record<string, unknown>).__TAURI_INTERNALS__ = {}
    invokeMock.mockResolvedValue({
      connId: 'conn-1',
      readOnly: true,
      isProduction: true,
      unlocked: true,
      remainingSecs: 900,
      expiresAtUnixMs: Date.now() + 900_000,
      reason: 'hotfix',
      auditId: 'a1',
    })
    const { unlockWrites } = await import('./db')
    await (unlockWrites as (c: string, d: number, r?: string, p?: string) => Promise<unknown>)(
      'conn-1',
      900,
      'hotfix',
      'real-secret',
    )
    expect(invokeMock).toHaveBeenCalledWith('db_unlock_writes', {
      connId: 'conn-1',
      durationSecs: 900,
      reason: 'hotfix',
      password: 'real-secret',
    })
    invokeMock.mockClear()
    await unlockWrites('conn-1', 300)
    expect(invokeMock).toHaveBeenCalledWith('db_unlock_writes', {
      connId: 'conn-1',
      durationSecs: 300,
    })
    delete (window as unknown as Record<string, unknown>).__TAURI_INTERNALS__
  })
})
