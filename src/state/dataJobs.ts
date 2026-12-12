import { useSyncExternalStore } from 'react'
import {
  DB_EVENT_TASK_PROGRESS,
  ensureDbEventSubscription,
  subscribeDbTaskProgress,
  type DbTaskKind,
  type DbTaskProgressEvent,
  type DbTaskStatus,
} from '../services/dbEvents'
import { cancelDbTask, listDbTaskHistory, type TaskHistoryEntry } from '../services/db'

export interface DataJobItem {
  operationId: string
  kind: DbTaskKind
  status: DbTaskStatus
  title: string
  connId?: string
  phase?: string
  processedRows: number
  totalRows?: number
  bytesWritten?: number
  fileName?: string
  error?: string
  downloadToken?: string
  downloadUrl?: string
  updatedAt: number
}

export interface DataJobsSnapshot {
  /** Jobs observed live in the current session (running + recent terminal jobs). */
  jobs: DataJobItem[]
  /** Persisted history fetched on demand from `db_task_history_list`. */
  history: TaskHistoryEntry[]
  historyLoading: boolean
  historyError: string | null
  cancellingIds: Record<string, boolean>
}

const MAX_SESSION_JOBS = 40

let state: DataJobsSnapshot = {
  jobs: [],
  history: [],
  historyLoading: false,
  historyError: null,
  cancellingIds: {},
}

const listeners = new Set<() => void>()
let listenerRefCount = 0
let unsubFn: (() => void) | null = null

function emit() {
  for (const fn of listeners) fn()
}

function setState(next: DataJobsSnapshot) {
  state = next
  emit()
}

/** Generate a client-side operationId so `db_start_export` can be cancelled while in flight. */
export function createClientOperationId(): string {
  try {
    const bytes = new Uint8Array(16)
    globalThis.crypto.getRandomValues(bytes)
    let hex = ''
    for (const b of bytes) hex += b.toString(16).padStart(2, '0')
    return `op_${hex}`
  } catch {
    return `op_${Date.now().toString(16)}_${Math.random().toString(16).slice(2, 10)}`
  }
}

/** Upsert a live `db://task-progress` event into the global session job queue. */
export function pushTaskProgressEvent(ev: DbTaskProgressEvent): void {
  if (!ev || typeof ev.operationId !== 'string' || !ev.operationId.trim()) return
  const existing = state.jobs.find(j => j.operationId === ev.operationId)
  const downloadToken = ev.downloadToken ?? existing?.downloadToken
  const downloadUrl =
    ev.downloadUrl ??
    existing?.downloadUrl ??
    (downloadToken ? `/api/db/export-download/${downloadToken}` : undefined)

  const item: DataJobItem = {
    operationId: ev.operationId,
    kind: ev.kind ?? existing?.kind ?? 'export',
    status: ev.status ?? existing?.status ?? 'running',
    title: ev.title?.trim() || existing?.title || ev.operationId,
    connId: ev.connId ?? existing?.connId,
    phase: ev.phase ?? existing?.phase,
    processedRows: typeof ev.processedRows === 'number' ? ev.processedRows : (existing?.processedRows ?? 0),
    totalRows: typeof ev.totalRows === 'number' ? ev.totalRows : existing?.totalRows,
    bytesWritten: typeof ev.bytesWritten === 'number' ? ev.bytesWritten : existing?.bytesWritten,
    fileName: ev.fileName ?? existing?.fileName,
    error: ev.error ?? (ev.status === 'failed' ? existing?.error : undefined),
    downloadToken: downloadToken ?? undefined,
    downloadUrl: downloadUrl ?? undefined,
    updatedAt: typeof ev.updatedAt === 'number' ? ev.updatedAt : Date.now(),
  }

  const others = state.jobs.filter(j => j.operationId !== ev.operationId)
  // Keep running jobs at the top, then most recently updated.
  const nextJobs = [item, ...others]
    .sort((a, b) => {
      const ar = a.status === 'running' ? 0 : 1
      const br = b.status === 'running' ? 0 : 1
      if (ar !== br) return ar - br
      return b.updatedAt - a.updatedAt
    })
    .slice(0, MAX_SESSION_JOBS)

  const nextCancelling = { ...state.cancellingIds }
  if (item.status !== 'running') {
    delete nextCancelling[item.operationId]
  }

  setState({
    ...state,
    jobs: nextJobs,
    cancellingIds: nextCancelling,
  })
}

/** Cancel a running operation via `db_task_cancel(operationId)`. */
export async function requestCancelDataJob(operationId: string): Promise<boolean> {
  if (!operationId.trim()) return false
  setState({
    ...state,
    cancellingIds: { ...state.cancellingIds, [operationId]: true },
  })
  try {
    return await cancelDbTask(operationId)
  } finally {
    const next = { ...state.cancellingIds }
    delete next[operationId]
    setState({ ...state, cancellingIds: next })
  }
}

/** Load persisted history via `db_task_history_list` (user-isolated on Web). */
export async function refreshDataJobHistory(limit = 50): Promise<TaskHistoryEntry[]> {
  setState({ ...state, historyLoading: true, historyError: null })
  try {
    const entries = await listDbTaskHistory(limit)
    // Also surface any backend-reported active running jobs that started before reload.
    for (const entry of entries) {
      if (entry.status === 'running' && !state.jobs.some(j => j.operationId === entry.operationId)) {
        pushTaskProgressEvent({
          operationId: entry.operationId,
          kind: entry.kind,
          status: entry.status,
          title: entry.title,
          connId: entry.connId ?? undefined,
          phase: entry.phase ?? undefined,
          processedRows: entry.processedRows,
          totalRows: entry.totalRows ?? undefined,
          bytesWritten: entry.bytesWritten ?? undefined,
          updatedAt: entry.updatedAt,
        })
      }
    }
    setState({ ...state, history: entries, historyLoading: false, historyError: null })
    return entries
  } catch (err) {
    const msg = err instanceof Error ? err.message : String(err)
    setState({ ...state, historyLoading: false, historyError: msg })
    return []
  }
}

/** Dismiss finished (non-running) session jobs so TitleBar can return to idle state. */
export function clearRecentFinishedJobs(): void {
  const remaining = state.jobs.filter(j => j.status === 'running')
  setState({ ...state, jobs: remaining })
}

/** Start the global `db://task-progress` subscription (reference-counted, safe across mounts). */
export function startDataJobsListener(): () => void {
  listenerRefCount += 1
  if (listenerRefCount === 1) {
    let active = true
    void subscribeDbTaskProgress(event => {
      if (active) pushTaskProgressEvent(event)
    })
      .then(unsub => {
        if (!active) {
          unsub()
        } else {
          unsubFn = unsub
        }
      })
      .catch(() => {})
    void ensureDbEventSubscription(DB_EVENT_TASK_PROGRESS).catch(() => {})
  }
  return () => {
    listenerRefCount = Math.max(0, listenerRefCount - 1)
    if (listenerRefCount === 0 && unsubFn) {
      try {
        unsubFn()
      } catch { /* ignore */ }
      unsubFn = null
    }
  }
}

/** Test-only reset helper so each test starts cleanly in idle state. */
export function resetDataJobsStore(): void {
  state = {
    jobs: [],
    history: [],
    historyLoading: false,
    historyError: null,
    cancellingIds: {},
  }
  emit()
}

export function getDataJobsSnapshot(): DataJobsSnapshot {
  return state
}

export function subscribeDataJobs(listener: () => void): () => void {
  listeners.add(listener)
  return () => {
    listeners.delete(listener)
  }
}

export function useDataJobs(): DataJobsSnapshot {
  return useSyncExternalStore(subscribeDataJobs, getDataJobsSnapshot, getDataJobsSnapshot)
}

export function useDataJob(operationId: string | null | undefined): DataJobItem | undefined {
  const snap = useDataJobs()
  if (!operationId) return undefined
  return snap.jobs.find(j => j.operationId === operationId)
}
