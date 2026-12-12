/**
 * Layer 3 of the 3-layer SQL Web Worker architecture: typed client with:
 * - Monotonic `seq` tracking & strict out-of-order response discard
 * - Crash (`onerror`) degradation to pure `analyzeSqlDocument` + clean worker restart
 * - Deterministic `dispose()` -> `worker.terminate()` with zero listener/promise leaks
 * - Dependency-injected `WorkerFactory` for deterministic Vitest jsdom testing
 */

import {
  analyzeSqlDocument,
  type SqlAnalysisRequest,
  type SqlAnalysisResponse,
} from './sqlAnalysisCore'

export interface SqlWorkerLike {
  onmessage: ((ev: MessageEvent<SqlAnalysisResponse>) => void) | null
  onerror: ((ev: ErrorEvent) => void) | null
  postMessage: (msg: SqlAnalysisRequest) => void
  terminate: () => void
}

export type SqlWorkerFactory = () => SqlWorkerLike

export interface SqlWorkerStatus {
  mode: 'worker' | 'fallback'
  loaded: boolean
  lastSeq: number
  crashes: number
  lastError: string | null
}

function defaultWorkerFactory(): SqlWorkerLike {
  return new Worker(new URL('./sqlAnalysis.worker.ts', import.meta.url), {
    type: 'module',
  }) as unknown as SqlWorkerLike
}

interface PendingRequest {
  req: SqlAnalysisRequest
  onResult?: (res: SqlAnalysisResponse) => void
  resolve: (res: SqlAnalysisResponse | null) => void
}

export class SqlWorkerClient {
  private readonly factory: SqlWorkerFactory | null
  private worker: SqlWorkerLike | null = null
  private disposed = false
  private nextSeq = 0
  private latestSeq = 0
  private crashes = 0
  private lastError: string | null = null
  private pending = new Map<number, PendingRequest>()
  private mode: 'worker' | 'fallback'

  constructor(factory?: SqlWorkerFactory) {
    if (factory) {
      this.factory = factory
      this.mode = 'worker'
    } else if (typeof Worker !== 'undefined') {
      this.factory = defaultWorkerFactory
      this.mode = 'worker'
    } else {
      this.factory = null
      this.mode = 'fallback'
    }
  }

  getStatus(): SqlWorkerStatus {
    return {
      mode: this.mode,
      loaded: this.worker !== null,
      lastSeq: this.latestSeq,
      crashes: this.crashes,
      lastError: this.lastError,
    }
  }

  private ensureWorker(): SqlWorkerLike | null {
    if (this.disposed || !this.factory) return null
    if (this.worker) return this.worker
    try {
      const w = this.factory()
      w.onmessage = (ev: MessageEvent<SqlAnalysisResponse>) => {
        this.handleMessage(ev.data)
      }
      w.onerror = (ev: ErrorEvent) => {
        this.handleWorkerError(ev?.message || 'SQL analysis worker error')
      }
      this.worker = w
      this.mode = 'worker'
      return w
    } catch (err) {
      this.lastError = err instanceof Error ? err.message : String(err)
      this.mode = 'fallback'
      return null
    }
  }

  private handleMessage(data: SqlAnalysisResponse): void {
    if (this.disposed || !data || typeof data.seq !== 'number') return
    const entry = this.pending.get(data.seq)
    this.pending.delete(data.seq)

    // Discard any out-of-order response older than the most recent dispatched request
    if (data.seq < this.latestSeq) {
      entry?.resolve(null)
      return
    }

    // Supersede any remaining older pending entries as null
    for (const [seq, older] of this.pending.entries()) {
      if (seq < data.seq) {
        this.pending.delete(seq)
        older.resolve(null)
      }
    }

    if (entry) {
      entry.onResult?.(data)
      entry.resolve(data)
    }
  }

  private handleWorkerError(message: string): void {
    this.crashes++
    this.lastError = message
    const broken = this.worker
    this.worker = null
    if (broken) {
      broken.onmessage = null
      broken.onerror = null
      try {
        broken.terminate()
      } catch {
        /* ignore termination error on crashed worker */
      }
    }

    if (this.disposed) {
      this.clearPending()
      return
    }

    // Gracefully degrade all in-flight latest request via pure core; drop stale ones
    const inflight = Array.from(this.pending.values())
    this.pending.clear()
    for (const entry of inflight) {
      if (entry.req.seq < this.latestSeq) {
        entry.resolve(null)
        continue
      }
      const fallback = analyzeSqlDocument(entry.req)
      entry.onResult?.(fallback)
      entry.resolve(fallback)
    }
  }

  private clearPending(): void {
    for (const entry of this.pending.values()) {
      entry.resolve(null)
    }
    this.pending.clear()
  }

  analyze(
    input: Omit<SqlAnalysisRequest, 'seq'>,
    onResult?: (res: SqlAnalysisResponse) => void,
  ): Promise<SqlAnalysisResponse | null> {
    if (this.disposed) return Promise.resolve(null)
    const seq = ++this.nextSeq
    this.latestSeq = seq
    const req: SqlAnalysisRequest = { ...input, seq }

    const worker = this.ensureWorker()
    if (!worker) {
      return Promise.resolve().then(() => {
        if (this.disposed || seq < this.latestSeq) return null
        const res = analyzeSqlDocument(req)
        onResult?.(res)
        return res
      })
    }

    return new Promise<SqlAnalysisResponse | null>(resolve => {
      this.pending.set(seq, { req, onResult, resolve })
      try {
        worker.postMessage(req)
      } catch (err) {
        this.handleWorkerError(err instanceof Error ? err.message : String(err))
      }
    })
  }

  dispose(): void {
    if (this.disposed) return
    this.disposed = true
    const w = this.worker
    this.worker = null
    if (w) {
      w.onmessage = null
      w.onerror = null
      try {
        w.terminate()
      } catch {
        /* ignore */
      }
    }
    this.clearPending()
  }
}
