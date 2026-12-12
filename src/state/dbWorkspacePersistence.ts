/* Per-connection secondary DB workbench persistence (WU-08).
 * Cooperates with `tabPersistence.ts` (app-level tabs) and shares `userStore`
 * per-user isolation in Web Server mode (and localStorage in Desktop mode).
 *
 * Hard invariants:
 * - Zero secrets: never stores passwords/passphrases/tokens; redacts accidental secret literals in SQL drafts.
 * - Bounded storage: enforces per-draft SQL byte cap, per-connection snapshot byte cap, and closed-tab stack cap.
 * - Supports Ctrl/Cmd+Shift+T restoration of recently closed workbench tabs. */
import { storeLoad, storeUpsert, storeRemove, type StoreItem } from '../services/userStore'

const STORE = 'db-workspaces'
const LS_KEY = 'catio-db-workspaces'

export const MAX_DRAFT_SQL_BYTES = 64 * 1024
export const MAX_WORKSPACE_STATE_BYTES = 256 * 1024
export const MAX_CLOSED_TABS = 20

export type PersistedWorkbenchTab =
  | { id: string; kind: 'table'; schema: string; table: string; preview?: boolean }
  | {
      id: string
      kind: 'object'
      schema: string
      name: string
      objKind: 'view' | 'function' | 'procedure'
      preview?: boolean
    }
  | {
      id: string
      kind: 'sql'
      qid: number
      defaultSchema?: string
      title?: string
      filePath?: string
      draftSql?: string
      cursorOffset?: number
      fullscreen?: boolean
      preview?: boolean
    }
  | { id: string; kind: 'er'; schema: string; preview?: boolean }
  | { id: string; kind: 'compare'; preview?: boolean }
  | { id: string; kind: 'schema_diff'; schema?: string; preview?: boolean }
  | { id: string; kind: 'transfer'; initialSourceSchema?: string; initialSourceTable?: string; preview?: boolean }

export interface DbWorkspaceSnapshot {
  profileId: string
  activeTabId: string | null
  sidebarCollapsed: boolean
  sidebarWidth: number
  explorerMode: 'objects' | 'library'
  tabs: PersistedWorkbenchTab[]
  closedTabs: PersistedWorkbenchTab[]
  updatedAt: number
}

interface StoredWorkspaceItem extends DbWorkspaceSnapshot, StoreItem {
  id: string
}

const encoder = new TextEncoder()

function byteLength(s: string): number {
  return encoder.encode(s).length
}

function truncateUtf8(s: string, maxBytes: number): string {
  if (byteLength(s) <= maxBytes) return s
  let lo = 0
  let hi = s.length
  while (lo < hi) {
    const mid = Math.ceil((lo + hi) / 2)
    if (byteLength(s.slice(0, mid)) <= maxBytes) lo = mid
    else hi = mid - 1
  }
  return s.slice(0, lo)
}

/** Strip accidental credential literals before persisting SQL drafts. */
export function sanitizeDraftSql(sql: string): string {
  return sql
    .replace(/(IDENTIFIED\s+BY\s+)'([^']|'')*'/gi, "$1'[REDACTED]'")
    .replace(/(PASSWORD\s*=?\s*)'([^']|'')*'/gi, "$1'[REDACTED]'")
    .replace(/(password|passwd|passphrase|secret|api_?key|token)\s*[:=]\s*("[^"]*"|'[^']*'|[^\s;,)\]]+)/gi, '$1=[REDACTED]')
    .replace(/(:\/\/[^/\s:@]+:)([^/\s@]+)(@)/gi, '$1[REDACTED]$3')
}

function sanitizeTab(tab: PersistedWorkbenchTab): PersistedWorkbenchTab {
  if (tab.kind !== 'sql') return { ...tab }
  const cleanDraft = typeof tab.draftSql === 'string'
    ? truncateUtf8(sanitizeDraftSql(tab.draftSql), MAX_DRAFT_SQL_BYTES)
    : undefined
  const clampedCursor =
    typeof tab.cursorOffset === 'number' && Number.isFinite(tab.cursorOffset) && tab.cursorOffset >= 0
      ? Math.min(Math.floor(tab.cursorOffset), cleanDraft?.length ?? 0)
      : undefined
  return {
    id: tab.id,
    kind: 'sql',
    qid: tab.qid,
    ...(tab.defaultSchema ? { defaultSchema: tab.defaultSchema } : {}),
    ...(tab.title ? { title: tab.title } : {}),
    ...(tab.filePath ? { filePath: tab.filePath } : {}),
    ...(cleanDraft !== undefined ? { draftSql: cleanDraft } : {}),
    ...(clampedCursor !== undefined ? { cursorOffset: clampedCursor } : {}),
    ...(tab.fullscreen ? { fullscreen: true } : {}),
    ...(tab.preview ? { preview: true } : {}),
  }
}

function enforceSnapshotBudget(snap: DbWorkspaceSnapshot): DbWorkspaceSnapshot {
  const normalized: DbWorkspaceSnapshot = {
    profileId: snap.profileId,
    activeTabId: snap.activeTabId,
    sidebarCollapsed: Boolean(snap.sidebarCollapsed),
    sidebarWidth: Math.max(176, Math.min(360, Math.round(snap.sidebarWidth || 216))),
    explorerMode: snap.explorerMode === 'library' ? 'library' : 'objects',
    tabs: (snap.tabs ?? []).slice(0, 40).map(sanitizeTab),
    closedTabs: (snap.closedTabs ?? []).slice(-MAX_CLOSED_TABS).map(sanitizeTab),
    updatedAt: snap.updatedAt || Date.now(),
  }

  // First drop draftSql from closed tabs if over budget.
  if (byteLength(JSON.stringify(normalized)) > MAX_WORKSPACE_STATE_BYTES) {
    normalized.closedTabs = normalized.closedTabs.map(t =>
      t.kind === 'sql' ? { ...t, draftSql: undefined, cursorOffset: undefined } : t,
    )
  }

  // Next trim oldest non-active SQL drafts, then active SQL draft proportionally if still over budget.
  if (byteLength(JSON.stringify(normalized)) > MAX_WORKSPACE_STATE_BYTES) {
    const sqlIndices = normalized.tabs
      .map((t, i) => ({ t, i }))
      .filter(({ t }) => t.kind === 'sql' && typeof t.draftSql === 'string' && t.draftSql.length > 0)
      .sort((a, b) => (a.t.id === normalized.activeTabId ? 1 : 0) - (b.t.id === normalized.activeTabId ? 1 : 0))

    for (const { i } of sqlIndices) {
      if (byteLength(JSON.stringify(normalized)) <= MAX_WORKSPACE_STATE_BYTES) break
      const cur = normalized.tabs[i]
      if (cur.kind === 'sql') {
        normalized.tabs[i] = { ...cur, draftSql: undefined, cursorOffset: undefined }
      }
    }
  }

  // Final safety cap: drop oldest closedTabs if metadata alone exceeded the cap.
  while (normalized.closedTabs.length > 0 && byteLength(JSON.stringify(normalized)) > MAX_WORKSPACE_STATE_BYTES) {
    normalized.closedTabs.shift()
  }

  return normalized
}

export function loadDbWorkspaceState(profileId: string): DbWorkspaceSnapshot | null {
  if (!profileId) return null
  try {
    const all = storeLoad<StoredWorkspaceItem>(STORE, LS_KEY)
    const found = all.find(item => item.id === profileId || item.profileId === profileId)
    if (!found || !Array.isArray(found.tabs)) return null
    return {
      profileId: found.profileId || found.id,
      activeTabId: found.activeTabId ?? null,
      sidebarCollapsed: Boolean(found.sidebarCollapsed),
      sidebarWidth: typeof found.sidebarWidth === 'number' ? found.sidebarWidth : 216,
      explorerMode: found.explorerMode === 'library' ? 'library' : 'objects',
      tabs: found.tabs,
      closedTabs: Array.isArray(found.closedTabs) ? found.closedTabs : [],
      updatedAt: typeof found.updatedAt === 'number' ? found.updatedAt : 0,
    }
  } catch {
    return null
  }
}

export function saveDbWorkspaceState(snapshot: DbWorkspaceSnapshot): void {
  if (!snapshot.profileId) return
  try {
    const bounded = enforceSnapshotBudget(snapshot)
    const item: StoredWorkspaceItem = {
      id: bounded.profileId,
      ...bounded,
    }
    storeUpsert<StoredWorkspaceItem>(STORE, LS_KEY, item)
  } catch {
    /* storage quota / unavailable */
  }
}

export function clearDbWorkspaceState(profileId: string): void {
  if (!profileId) return
  try {
    storeRemove<StoredWorkspaceItem>(STORE, LS_KEY, profileId)
  } catch {
    /* ignore */
  }
}

export function pushClosedWorkbenchTab(profileId: string, tab: PersistedWorkbenchTab): void {
  if (!profileId) return
  const existing = loadDbWorkspaceState(profileId) ?? {
    profileId,
    activeTabId: null,
    sidebarCollapsed: false,
    sidebarWidth: 216,
    explorerMode: 'objects' as const,
    tabs: [],
    closedTabs: [],
    updatedAt: Date.now(),
  }
  const clean = sanitizeTab(tab)
  const nextClosed = [...existing.closedTabs.filter(t => t.id !== clean.id), clean].slice(-MAX_CLOSED_TABS)
  saveDbWorkspaceState({
    ...existing,
    closedTabs: nextClosed,
    updatedAt: Date.now(),
  })
}

export function popClosedWorkbenchTab(profileId: string): PersistedWorkbenchTab | null {
  if (!profileId) return null
  const existing = loadDbWorkspaceState(profileId)
  if (!existing || existing.closedTabs.length === 0) return null
  const nextClosed = existing.closedTabs.slice()
  const popped = nextClosed.pop() ?? null
  saveDbWorkspaceState({
    ...existing,
    closedTabs: nextClosed,
    updatedAt: Date.now(),
  })
  return popped
}
