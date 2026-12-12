/* Non-sensitive persisted cross-database transfer tasks (WU-15).
 *
 * Hard invariant (Zero Secrets):
 * - Persists ONLY profile IDs, schema names, selected object specs, per-table WHERE filters,
 *   case conversion, mode, boolean flags, and type overrides via `userStore` (localStorage in
 *   Desktop, per-user isolated store in Web).
 * - Explicitly allowlists fields so passwords, passphrases, tokens, private keys, or DSNs
 *   can NEVER be written to storage. */

import { storeLoad, storeUpsert, storeRemove, type StoreItem } from '../services/userStore'

const STORE = 'transfer-tasks'
const LS_KEY = 'catio-transfer-tasks'

export type TransferCaseConversion = 'keep' | 'lower' | 'upper'
export type TransferStrategy = 'structureAndData' | 'structureOnly' | 'dataOnly'

export interface SavedTransferObjectSpec {
  name: string
  kind: 'table' | 'view'
  targetName?: string
  strategy: TransferStrategy
}

export interface SavedTransferTask extends StoreItem {
  id: string
  name: string
  sourceProfileId: string
  sourceSchema: string
  targetProfileId: string
  targetSchema: string
  objects: SavedTransferObjectSpec[]
  tableFilters: Record<string, string>
  caseConversion: TransferCaseConversion
  mode: 'append' | 'overwrite' | 'upsert'
  includeIndexes: boolean
  includeForeignKeys: boolean
  includeViews: boolean
  typeOverrides: Record<string, string>
  updatedAt: number
}

export type SavedTransferTaskInput = Omit<SavedTransferTask, 'updatedAt' | '__ownerId' | '__ownerName'> & {
  updatedAt?: number
}

function sanitizeStringRecord(raw: Record<string, string> | undefined, maxValLen = 512): Record<string, string> {
  const out: Record<string, string> = {}
  if (!raw || typeof raw !== 'object') return out
  for (const [k, v] of Object.entries(raw)) {
    const key = String(k ?? '').trim()
    const val = String(v ?? '').trim().slice(0, maxValLen)
    if (key && val) out[key] = val
  }
  return out
}

function sanitizeObjects(raw: SavedTransferObjectSpec[] | undefined): SavedTransferObjectSpec[] {
  if (!Array.isArray(raw)) return []
  const seen = new Set<string>()
  const out: SavedTransferObjectSpec[] = []
  for (const item of raw) {
    const name = String(item?.name ?? '').trim()
    if (!name || seen.has(name)) continue
    seen.add(name)
    const kind: 'table' | 'view' = item?.kind === 'view' ? 'view' : 'table'
    const strategy: TransferStrategy =
      item?.strategy === 'structureOnly' || item?.strategy === 'dataOnly'
        ? item.strategy
        : kind === 'view'
          ? 'structureOnly'
          : 'structureAndData'
    const targetName = typeof item?.targetName === 'string' && item.targetName.trim()
      ? item.targetName.trim()
      : undefined
    out.push({
      name,
      kind,
      ...(targetName ? { targetName } : {}),
      strategy,
    })
  }
  return out
}

function sanitizeTask(input: SavedTransferTaskInput): SavedTransferTask {
  const caseConversion: TransferCaseConversion =
    input.caseConversion === 'lower' || input.caseConversion === 'upper'
      ? input.caseConversion
      : 'keep'
  const mode: 'append' | 'overwrite' | 'upsert' =
    input.mode === 'overwrite' || input.mode === 'upsert'
      ? input.mode
      : 'append'

  return {
    id: String(input.id || `trtask-${Date.now()}`),
    name: String(input.name || 'Untitled transfer').trim().slice(0, 120),
    sourceProfileId: String(input.sourceProfileId || ''),
    sourceSchema: String(input.sourceSchema || ''),
    targetProfileId: String(input.targetProfileId || ''),
    targetSchema: String(input.targetSchema || ''),
    objects: sanitizeObjects(input.objects),
    tableFilters: sanitizeStringRecord(input.tableFilters, 1024),
    caseConversion,
    mode,
    includeIndexes: input.includeIndexes !== false,
    includeForeignKeys: input.includeForeignKeys !== false,
    includeViews: input.includeViews !== false,
    typeOverrides: sanitizeStringRecord(input.typeOverrides, 128),
    updatedAt: typeof input.updatedAt === 'number' ? input.updatedAt : Date.now(),
  }
}

export function loadTransferTasks(): SavedTransferTask[] {
  try {
    return storeLoad<SavedTransferTask>(STORE, LS_KEY).sort(
      (a, b) => (b.updatedAt || 0) - (a.updatedAt || 0),
    )
  } catch {
    return []
  }
}

export function saveTransferTask(input: SavedTransferTaskInput): SavedTransferTask {
  const clean = sanitizeTask(input)
  try {
    storeUpsert<SavedTransferTask>(STORE, LS_KEY, clean)
  } catch {
    /* storage unavailable */
  }
  return clean
}

export function deleteTransferTask(id: string): void {
  if (!id) return
  try {
    storeRemove<SavedTransferTask>(STORE, LS_KEY, id)
  } catch {
    /* ignore */
  }
}
