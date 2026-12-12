import { describe, expect, it, vi } from 'vitest'
import { SqlWorkerClient, type SqlWorkerLike } from './sqlWorkerClient'
import type { SqlAnalysisRequest, SqlAnalysisResponse } from './sqlAnalysisCore'

class MockSqlWorker implements SqlWorkerLike {
  onmessage: ((ev: MessageEvent<SqlAnalysisResponse>) => void) | null = null
  onerror: ((ev: ErrorEvent) => void) | null = null
  posted: SqlAnalysisRequest[] = []
  terminated = false

  postMessage(msg: SqlAnalysisRequest): void {
    this.posted.push(msg)
  }

  terminate(): void {
    this.terminated = true
  }

  emitResult(res: SqlAnalysisResponse): void {
    this.onmessage?.({ data: res } as MessageEvent<SqlAnalysisResponse>)
  }

  emitError(message = 'worker crashed'): void {
    this.onerror?.({ message } as ErrorEvent)
  }
}

describe('SqlWorkerClient', () => {
  it('discards out-of-order responses whose seq is older than the latest request', async () => {
    const workers: MockSqlWorker[] = []
    const client = new SqlWorkerClient(() => {
      const w = new MockSqlWorker()
      workers.push(w)
      return w
    })

    const onResult = vi.fn()
    const p1 = client.analyze({ sql: 'SELECT 1;', engine: 'postgres' }, onResult)
    const p2 = client.analyze({ sql: 'SELECT 2;', engine: 'postgres' }, onResult)

    expect(workers).toHaveLength(1)
    expect(workers[0].posted).toHaveLength(2)
    const [req1, req2] = workers[0].posted
    expect(req2.seq).toBeGreaterThan(req1.seq)

    // Newer response arrives first
    workers[0].emitResult({
      seq: req2.seq,
      diagnostics: [],
      statements: [{ index: 0, from: 0, to: 9, startLine: 1, endLine: 1, sql: 'SELECT 2;', firstKeyword: 'select' }],
      parameters: [],
      foldRanges: [],
      referencedTables: [],
      elapsedMs: 1,
    })

    // Stale older response arrives later — MUST be discarded
    workers[0].emitResult({
      seq: req1.seq,
      diagnostics: [],
      statements: [{ index: 0, from: 0, to: 9, startLine: 1, endLine: 1, sql: 'SELECT 1;', firstKeyword: 'select' }],
      parameters: [],
      foldRanges: [],
      referencedTables: [],
      elapsedMs: 1,
    })

    const [res1, res2] = await Promise.all([p1, p2])
    expect(res1).toBeNull()
    expect(res2?.statements[0].sql).toBe('SELECT 2;')
    expect(onResult).toHaveBeenCalledTimes(1)
    expect(onResult).toHaveBeenCalledWith(expect.objectContaining({ seq: req2.seq }))

    client.dispose()
    expect(workers[0].terminated).toBe(true)
  })

  it('degrades gracefully on worker onerror and restarts cleanly on subsequent calls', async () => {
    const workers: MockSqlWorker[] = []
    const client = new SqlWorkerClient(() => {
      const w = new MockSqlWorker()
      workers.push(w)
      return w
    })

    const p1 = client.analyze({ sql: 'SELECT :x;', engine: 'postgres' })
    expect(workers).toHaveLength(1)
    // Crash worker mid-flight — should fall back to pure core without rejecting
    workers[0].emitError('simulated worker crash')

    const res1 = await p1
    expect(workers[0].terminated).toBe(true)
    expect(res1).not.toBeNull()
    expect(res1?.parameters.map(p => p.name)).toEqual(['x'])

    // Next request spawns a fresh worker
    const p2 = client.analyze({ sql: 'SELECT :y;', engine: 'postgres' })
    expect(workers).toHaveLength(2)
    const req2 = workers[1].posted[0]
    workers[1].emitResult({
      seq: req2.seq,
      diagnostics: [],
      statements: [],
      parameters: [{ name: 'y', raw: ':y', syntax: 'colon', from: 7, to: 9 }],
      foldRanges: [],
      referencedTables: [],
      elapsedMs: 1,
    })
    const res2 = await p2
    expect(res2?.parameters[0].name).toBe('y')

    client.dispose()
    expect(workers[1].terminated).toBe(true)
  })

  it('terminates the worker on dispose and ignores late messages with zero leaks', async () => {
    const worker = new MockSqlWorker()
    const client = new SqlWorkerClient(() => worker)
    const onResult = vi.fn()

    const pending = client.analyze({ sql: 'SELECT 1;', engine: 'sqlite' }, onResult)
    const req = worker.posted[0]
    client.dispose()

    expect(worker.terminated).toBe(true)
    // Calling dispose twice is safe and idempotent
    client.dispose()

    // Late message after dispose must not invoke callback
    worker.emitResult({
      seq: req.seq,
      diagnostics: [],
      statements: [],
      parameters: [],
      foldRanges: [],
      referencedTables: [],
      elapsedMs: 1,
    })

    expect(await pending).toBeNull()
    expect(onResult).not.toHaveBeenCalled()
  })
})
