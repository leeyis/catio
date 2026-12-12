import { beforeEach, describe, expect, it, vi } from 'vitest'

const h = vi.hoisted(() => ({
  isServer: vi.fn(() => true),
  rpc: vi.fn(),
}))

vi.mock('./transport', () => ({
  isServer: h.isServer,
  rpc: h.rpc,
}))

import { USER_STORES, clearUserStores, hydrateUserStores, storeLoad, storeUpsertPersisted } from './userStore'

interface TestItem {
  id: string
  name: string
}

describe('storeUpsertPersisted', () => {
  beforeEach(() => {
    clearUserStores()
    h.isServer.mockReturnValue(true)
    h.rpc.mockReset()
  })

  it('does not expose a server item in memory when persistence fails', async () => {
    h.rpc.mockRejectedValue(new Error('store unavailable'))

    await expect(storeUpsertPersisted<TestItem>('test-store', 'test-key', { id: 'item-1', name: 'API' }))
      .rejects.toThrow('store unavailable')
    expect(storeLoad<TestItem>('test-store', 'test-key')).toEqual([])
  })

  it('updates the server cache only after persistence succeeds', async () => {
    let resolveWrite: () => void = () => {}
    h.rpc.mockReturnValue(new Promise<void>(resolve => { resolveWrite = resolve }))

    const pending = storeUpsertPersisted<TestItem>('test-store', 'test-key', { id: 'item-1', name: 'API' })
    expect(storeLoad<TestItem>('test-store', 'test-key')).toEqual([])

    resolveWrite()
    await pending
    expect(storeLoad<TestItem>('test-store', 'test-key')).toEqual([{ id: 'item-1', name: 'API' }])
  })

  it('includes schema-diff-configs, data-compare-configs, and transfer-tasks in USER_STORES for web hydration', async () => {
    expect(USER_STORES).toContain('schema-diff-configs')
    expect(USER_STORES).toContain('data-compare-configs')
    expect(USER_STORES).toContain('transfer-tasks')

    h.rpc.mockImplementation(async (_cmd: string, args: { store: string }) => [
      { id: `${args.store}-1`, name: `Hydrated ${args.store}` },
    ])
    await hydrateUserStores([...USER_STORES])

    expect(storeLoad<TestItem>('schema-diff-configs', 'catio-schema-diff-configs')).toHaveLength(1)
    expect(storeLoad<TestItem>('data-compare-configs', 'catio-data-compare-configs')).toHaveLength(1)
    expect(storeLoad<TestItem>('transfer-tasks', 'catio-transfer-tasks')).toHaveLength(1)
  })
})
