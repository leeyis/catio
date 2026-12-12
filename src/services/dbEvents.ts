import { subscribe, ensureSubscription } from './transport'

/** Frozen shared `db://` event topic constants (WU-02+). */
export const DB_EVENT_CONNECTION_LIVENESS = 'db://connection-liveness' as const
export const DB_EVENT_SQL_FILE_CHANGED = 'db://sql-file-changed' as const
export const DB_EVENT_TASK_PROGRESS = 'db://task-progress' as const

export type DbEventTopic =
  | typeof DB_EVENT_CONNECTION_LIVENESS
  | typeof DB_EVENT_SQL_FILE_CHANGED
  | typeof DB_EVENT_TASK_PROGRESS

export type DbConnectionLivenessStatus =
  | 'healthy'
  | 'degraded'
  | 'disconnected'
  | 'idle_disconnected'

/** Payload pushed on `db://connection-liveness` (isolated per user via `OwnedWsEventSink` on Web). */
export interface DbConnectionLivenessEvent {
  connId: string
  status: DbConnectionLivenessStatus
  latencyMs?: number
  error?: string
  checkedAt: number
}

/** Payload pushed on `db://sql-file-changed` (SQL library file watcher notifications). */
export interface DbSqlFileChangedEvent {
  dir?: string
  path: string
  kind: 'created' | 'modified' | 'deleted'
  updatedAt: number
}

export type DbTaskKind = 'export' | 'import' | 'sql_file' | 'compare' | 'transfer'
export type DbTaskStatus = 'running' | 'done' | 'cancelled' | 'failed'

/** Unified data-job progress event payload pushed on `db://task-progress` (WU-13+). */
export interface DbTaskProgressEvent {
  operationId: string
  kind: DbTaskKind
  status: DbTaskStatus
  title?: string
  connId?: string
  phase?: string
  processedRows?: number
  totalRows?: number | null
  error?: string | null
  downloadToken?: string | null
  downloadUrl?: string | null
  fileName?: string | null
  bytesWritten?: number | null
  updatedAt?: number
}

export function subscribeDbLiveness(
  handler: (event: DbConnectionLivenessEvent) => void,
): Promise<() => void> {
  return subscribe(DB_EVENT_CONNECTION_LIVENESS, payload => {
    handler(payload as DbConnectionLivenessEvent)
  })
}

export function subscribeDbSqlFileChanged(
  handler: (event: DbSqlFileChangedEvent) => void,
): Promise<() => void> {
  return subscribe(DB_EVENT_SQL_FILE_CHANGED, payload => {
    handler(payload as DbSqlFileChangedEvent)
  })
}

export function subscribeDbTaskProgress(
  handler: (event: DbTaskProgressEvent) => void,
): Promise<() => void> {
  return subscribe(DB_EVENT_TASK_PROGRESS, payload => {
    handler(payload as DbTaskProgressEvent)
  })
}

export function ensureDbEventSubscription(topic: DbEventTopic): Promise<void> {
  return ensureSubscription(topic)
}
