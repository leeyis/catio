/* Non-sensitive Data Compare saved presets / configurations (WU-12).
 *
 * Hard invariant (Zero Secrets):
 * - Persists ONLY profile IDs, schema names, selected tables, table/column mappings,
 *   ignored column names, and row budget via `userStore` (localStorage in Desktop,
 *   per-user store in Web).
 * - Explicitly allowlists fields so passwords, passphrases, tokens, private keys, or
 *   row data can NEVER be written to storage. */

import { storeLoad, storeUpsert, storeRemove, type StoreItem } from '../services/userStore'

const STORE = 'data-compare-configs'
const LS_KEY = 'catio-data-compare-configs'

export interface DataCompareConfig extends StoreItem {
  id: string
  name: string
  sourceProfileId: string
  sourceSchema: string
  targetProfileId: string
  targetSchema: string
  selectedTables: string[]
  globalIgnoredColumns: string[]
  tableIgnoredColumns: Record<string, string[]>
  tableMappings: Record<string, string>
  columnMappings: Record<string, Record<string, string>>
  rowBudget: number
  updatedAt: number
}

export type DataCompareConfigInput = Omit<DataCompareConfig, 'updatedAt' | '__ownerId' | '__ownerName'> & {
  updatedAt?: number
}

function sanitizeStringList(raw: readonly string[] | undefined, maxLen = 500): string[] {
  if (!Array.isArray(raw)) return []
  const seen = new Set<string>()
  const out: string[] = []
  for (const item of raw) {
    const clean = String(item ?? '').trim().slice(0, 128)
    if (clean && !seen.has(clean)) {
      seen.add(clean)
      out.push(clean)
      if (out.length >= maxLen) break
    }
  }
  return out
}

function sanitizeStringMap(raw: Record<string, string> | undefined): Record<string, string> {
  const out: Record<string, string> = {}
  if (!raw || typeof raw !== 'object') return out
  for (const [k, v] of Object.entries(raw)) {
    const src = String(k ?? '').trim().slice(0, 128)
    const tgt = String(v ?? '').trim().slice(0, 128)
    if (src && tgt) out[src] = tgt
  }
  return out
}

function sanitizeNestedStringListMap(raw: Record<string, string[]> | undefined): Record<string, string[]> {
  const out: Record<string, string[]> = {}
  if (!raw || typeof raw !== 'object') return out
  for (const [k, v] of Object.entries(raw)) {
    const tbl = String(k ?? '').trim().slice(0, 128)
    const cols = sanitizeStringList(v, 200)
    if (tbl && cols.length) out[tbl] = cols
  }
  return out
}

function sanitizeNestedStringMap(
  raw: Record<string, Record<string, string>> | undefined,
): Record<string, Record<string, string>> {
  const out: Record<string, Record<string, string>> = {}
  if (!raw || typeof raw !== 'object') return out
  for (const [k, v] of Object.entries(raw)) {
    const tbl = String(k ?? '').trim().slice(0, 128)
    const mapped = sanitizeStringMap(v)
    if (tbl && Object.keys(mapped).length) out[tbl] = mapped
  }
  return out
}

function sanitizeConfig(input: DataCompareConfigInput): DataCompareConfig {
  const budget = typeof input.rowBudget === 'number' && Number.isFinite(input.rowBudget)
    ? Math.max(100, Math.min(500_000, Math.floor(input.rowBudget)))
    : 50_000
  return {
    id: String(input.id || `dccfg-${Date.now()}`),
    name: String(input.name || 'Untitled compare').trim().slice(0, 120),
    sourceProfileId: String(input.sourceProfileId || '').slice(0, 128),
    sourceSchema: String(input.sourceSchema || '').slice(0, 128),
    targetProfileId: String(input.targetProfileId || '').slice(0, 128),
    targetSchema: String(input.targetSchema || '').slice(0, 128),
    selectedTables: sanitizeStringList(input.selectedTables, 500),
    globalIgnoredColumns: sanitizeStringList(input.globalIgnoredColumns, 200),
    tableIgnoredColumns: sanitizeNestedStringListMap(input.tableIgnoredColumns),
    tableMappings: sanitizeStringMap(input.tableMappings),
    columnMappings: sanitizeNestedStringMap(input.columnMappings),
    rowBudget: budget,
    updatedAt: typeof input.updatedAt === 'number' ? input.updatedAt : Date.now(),
  }
}

export function loadDataCompareConfigs(): DataCompareConfig[] {
  try {
    return storeLoad<DataCompareConfig>(STORE, LS_KEY).sort((a, b) => (b.updatedAt || 0) - (a.updatedAt || 0))
  } catch {
    return []
  }
}

export function saveDataCompareConfig(input: DataCompareConfigInput): DataCompareConfig {
  const clean = sanitizeConfig(input)
  try {
    storeUpsert<DataCompareConfig>(STORE, LS_KEY, clean)
  } catch {
    /* storage unavailable */
  }
  return clean
}

export function deleteDataCompareConfig(id: string): void {
  if (!id) return
  try {
    storeRemove<DataCompareConfig>(STORE, LS_KEY, id)
  } catch {
    /* ignore */
  }
}
