/* Non-sensitive Schema Diff saved presets / configurations (WU-11).
 *
 * Hard invariant (Zero Secrets):
 * - Persists ONLY profile IDs, schema names, regex filter, table alias mappings,
 *   and boolean comparison flags via `userStore` (localStorage in Desktop, per-user store in Web).
 * - Explicitly allowlists fields so passwords, passphrases, tokens, or private keys
 *   can NEVER be written to storage. */

import { storeLoad, storeUpsert, storeRemove, type StoreItem } from '../services/userStore'

const STORE = 'schema-diff-configs'
const LS_KEY = 'catio-schema-diff-configs'

export interface SchemaDiffConfig extends StoreItem {
  id: string
  name: string
  sourceProfileId: string
  sourceSchema: string
  targetProfileId: string
  targetSchema: string
  tableFilterRegex: string
  tableMappings: Record<string, string>
  ignoreComments: boolean
  ignoreAutoIncrement: boolean
  ignoreColumnOrder: boolean
  ignoreCase: boolean
  includeViews: boolean
  includeTriggers: boolean
  includeSequences: boolean
  includeFunctions: boolean
  updatedAt: number
}

export type SchemaDiffConfigInput = Omit<SchemaDiffConfig, 'updatedAt' | '__ownerId' | '__ownerName'> & {
  updatedAt?: number
}

function sanitizeMappings(raw: Record<string, string> | undefined): Record<string, string> {
  const out: Record<string, string> = {}
  if (!raw || typeof raw !== 'object') return out
  for (const [k, v] of Object.entries(raw)) {
    const src = String(k ?? '').trim()
    const tgt = String(v ?? '').trim()
    if (src && tgt) out[src] = tgt
  }
  return out
}

function sanitizeConfig(input: SchemaDiffConfigInput): SchemaDiffConfig {
  return {
    id: String(input.id || `sdcfg-${Date.now()}`),
    name: String(input.name || 'Untitled diff').trim().slice(0, 120),
    sourceProfileId: String(input.sourceProfileId || ''),
    sourceSchema: String(input.sourceSchema || ''),
    targetProfileId: String(input.targetProfileId || ''),
    targetSchema: String(input.targetSchema || ''),
    tableFilterRegex: String(input.tableFilterRegex || '').slice(0, 512),
    tableMappings: sanitizeMappings(input.tableMappings),
    ignoreComments: Boolean(input.ignoreComments),
    ignoreAutoIncrement: Boolean(input.ignoreAutoIncrement),
    ignoreColumnOrder: Boolean(input.ignoreColumnOrder),
    ignoreCase: Boolean(input.ignoreCase),
    includeViews: input.includeViews !== false,
    includeTriggers: input.includeTriggers !== false,
    includeSequences: input.includeSequences !== false,
    includeFunctions: input.includeFunctions !== false,
    updatedAt: typeof input.updatedAt === 'number' ? input.updatedAt : Date.now(),
  }
}

export function loadSchemaDiffConfigs(): SchemaDiffConfig[] {
  try {
    return storeLoad<SchemaDiffConfig>(STORE, LS_KEY).sort((a, b) => (b.updatedAt || 0) - (a.updatedAt || 0))
  } catch {
    return []
  }
}

export function saveSchemaDiffConfig(input: SchemaDiffConfigInput): SchemaDiffConfig {
  const clean = sanitizeConfig(input)
  try {
    storeUpsert<SchemaDiffConfig>(STORE, LS_KEY, clean)
  } catch {
    /* storage unavailable */
  }
  return clean
}

export function deleteSchemaDiffConfig(id: string): void {
  if (!id) return
  try {
    storeRemove<SchemaDiffConfig>(STORE, LS_KEY, id)
  } catch {
    /* ignore */
  }
}
