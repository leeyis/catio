/** Shared error normalization for database RPCs and metadata; no circular service imports. */

export interface StructuredDbError {
  kind: string
  message: string
  details?: Record<string, unknown>
}

export function dbErrMsg(error: unknown): string {
  if (error instanceof Error) return error.message
  if (typeof error === 'string') return error
  if (error && typeof error === 'object') {
    const value = error as Record<string, unknown>
    if (typeof value.message === 'string' && value.message) return value.message
    if (typeof value.error === 'string' && value.error) return value.error
    try { return JSON.stringify(error) } catch { return String(error) }
  }
  return String(error)
}

/** Extract structured `{ kind, message, details }` from either Tauri IPC or Server HTTP RPC errors. */
export function parseDbError(error: unknown): StructuredDbError | null {
  if (!error || typeof error !== 'object') return null
  const value = error as Record<string, unknown>
  if (typeof value.kind !== 'string' || !value.kind) return null
  const message = dbErrMsg(error)
  const details =
    value.details && typeof value.details === 'object' && !Array.isArray(value.details)
      ? (value.details as Record<string, unknown>)
      : undefined
  return details ? { kind: value.kind, message, details } : { kind: value.kind, message }
}

export function dbErrKind(error: unknown): string | undefined {
  return parseDbError(error)?.kind
}

export function dbErrDetails(error: unknown): Record<string, unknown> | undefined {
  return parseDbError(error)?.details
}
