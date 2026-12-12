import { describe, it, expect, vi, afterEach } from 'vitest'
import { dbErrMsg, parseDbError, dbErrKind, dbErrDetails } from './dbError'
import { rpc } from './transport'

describe('structured DbError parsing and transport passthrough', () => {
  const originalFetch = globalThis.fetch

  afterEach(() => {
    globalThis.fetch = originalFetch
    delete (window as unknown as Record<string, unknown>).__CATIO_SERVER__
  })

  it('extracts kind, message and details from Tauri serialized DbError objects', () => {
    const raw = {
      kind: 'ReadOnlyBlocked',
      message: 'read-only connection c-1: write blocked',
      details: { connId: 'c-1', reason: 'write blocked' },
    }
    expect(dbErrMsg(raw)).toBe('read-only connection c-1: write blocked')
    expect(dbErrKind(raw)).toBe('ReadOnlyBlocked')
    expect(dbErrDetails(raw)).toEqual({ connId: 'c-1', reason: 'write blocked' })
    expect(parseDbError(raw)).toEqual({
      kind: 'ReadOnlyBlocked',
      message: 'read-only connection c-1: write blocked',
      details: { connId: 'c-1', reason: 'write blocked' },
    })
  })

  it('preserves kind and details on Error thrown by server-mode rpc()', async () => {
    ;(window as unknown as Record<string, unknown>).__CATIO_SERVER__ = true
    globalThis.fetch = vi.fn().mockResolvedValue(
      new Response(
        JSON.stringify({
          error: 'host key unknown for db.internal:22',
          kind: 'HostKeyUnknown',
          details: { hostPort: 'db.internal:22', fingerprint: 'SHA256:abc123' },
        }),
        { status: 400, headers: { 'Content-Type': 'application/json' } },
      ),
    ) as unknown as typeof fetch

    let caught: unknown
    try {
      await rpc('db_connect', {})
    } catch (err) {
      caught = err
    }

    expect(caught).toBeInstanceOf(Error)
    expect(dbErrMsg(caught)).toBe('host key unknown for db.internal:22')
    expect(dbErrKind(caught)).toBe('HostKeyUnknown')
    expect(dbErrDetails(caught)).toEqual({ hostPort: 'db.internal:22', fingerprint: 'SHA256:abc123' })
    expect(parseDbError(caught)).toEqual({
      kind: 'HostKeyUnknown',
      message: 'host key unknown for db.internal:22',
      details: { hostPort: 'db.internal:22', fingerprint: 'SHA256:abc123' },
    })
  })

  it('returns null from parseDbError for plain unstructured errors while preserving dbErrMsg', () => {
    const plain = new Error('network failed')
    expect(dbErrMsg(plain)).toBe('network failed')
    expect(parseDbError(plain)).toBeNull()
    expect(dbErrKind(plain)).toBeUndefined()
    expect(dbErrDetails(plain)).toBeUndefined()
  })
})
