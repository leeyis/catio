import { describe, it, expect, beforeEach } from 'vitest'
import { loadTransferTasks, saveTransferTask, deleteTransferTask } from './transferTasks'

describe('transferTasks persistence & zero-secret hygiene', () => {
  beforeEach(() => {
    localStorage.clear()
  })

  it('persists saved transfer tasks with profile IDs, objects, filters, and mappings — strictly zero credentials', () => {
    const dirtyInput = {
      id: 'task-pg-mysql',
      name: 'PG orders -> MySQL dw',
      sourceProfileId: 'prof-pg',
      sourceSchema: 'public',
      targetProfileId: 'prof-mysql',
      targetSchema: 'bi_dw',
      objects: [
        { name: 'customers', kind: 'table' as const, strategy: 'structureAndData' as const },
        { name: 'orders', kind: 'table' as const, targetName: 'dw_orders', strategy: 'structureAndData' as const },
        { name: 'v_daily_revenue', kind: 'view' as const, strategy: 'structureOnly' as const },
      ],
      tableFilters: { orders: "created_at >= '2026-01-01'" },
      caseConversion: 'lower' as const,
      mode: 'append' as const,
      includeIndexes: true,
      includeForeignKeys: true,
      includeViews: true,
      typeOverrides: { 'orders.amount': 'DECIMAL(14,2)' },
      // Accidental secret fields injected via cast MUST be stripped!
      password: 'SUPER_SECRET_PASSWORD',
      passphrase: 'SSH_KEY_PASSPHRASE',
      secret: 'TOKEN_XYZ',
      privateKey: '-----BEGIN OPENSSH PRIVATE KEY-----',
      dsn: 'postgres://admin:SUPER_SECRET_PASSWORD@10.0.0.1/prod',
    } as Parameters<typeof saveTransferTask>[0]

    const saved = saveTransferTask(dirtyInput)
    expect(saved.id).toBe('task-pg-mysql')
    expect(saved.sourceProfileId).toBe('prof-pg')
    expect(saved.targetProfileId).toBe('prof-mysql')
    expect(saved.tableFilters).toEqual({ orders: "created_at >= '2026-01-01'" })
    expect(saved.objects).toHaveLength(3)

    const loaded = loadTransferTasks()
    expect(loaded).toHaveLength(1)
    expect(loaded[0].name).toBe('PG orders -> MySQL dw')
    expect(loaded[0].typeOverrides).toEqual({ 'orders.amount': 'DECIMAL(14,2)' })

    // Hard security invariant: raw localStorage MUST NOT contain any secret field or value
    const rawStorage = JSON.stringify(localStorage)
    expect(rawStorage).not.toContain('SUPER_SECRET_PASSWORD')
    expect(rawStorage).not.toContain('SSH_KEY_PASSPHRASE')
    expect(rawStorage).not.toContain('TOKEN_XYZ')
    expect(rawStorage).not.toContain('BEGIN OPENSSH PRIVATE KEY')
    expect(rawStorage).not.toContain('"password"')
    expect(rawStorage).not.toContain('"passphrase"')
    expect(rawStorage).not.toContain('"privateKey"')

    deleteTransferTask('task-pg-mysql')
    expect(loadTransferTasks()).toHaveLength(0)
  })
})
