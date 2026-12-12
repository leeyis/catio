import type { StructIndex, TableStructure } from '../../services/types'

type Structure = Pick<TableStructure, 'columns'> & Partial<Pick<TableStructure, 'indexes' | 'fks'>>

/**
 * Extract structured WU-09 unique index column lists that are strictly safe as whole-table
 * writeback keys:
 * - `idx.unique === true`
 * - non-partial (`idx.predicate == null` or blank)
 * - structured `idx.columnDefs` present and non-empty (NEVER splits legacy comma-separated `cols`!)
 * - every index column has NO `expression`, has `nullable === false`, and matches a `nullable === false` table column.
 */
export function verifiedUniqueKeyCandidates(structure: Structure): string[][] {
  const colByName = new Map(structure.columns.map(c => [c.name, c]))
  const out: string[][] = []
  const seen = new Set<string>()
  for (const idx of structure.indexes ?? []) {
    if (!isVerifiedWriteUniqueIndex(idx, colByName)) continue
    const names = idx.columnDefs!.map(cd => cd.name)
    const sig = names.join('\u001f')
    if (!seen.has(sig)) {
      seen.add(sig)
      out.push(names)
    }
  }
  return out
}

function isVerifiedWriteUniqueIndex(
  idx: StructIndex,
  colByName: ReadonlyMap<string, Structure['columns'][number]>,
): boolean {
  if (!idx.unique) return false
  if (typeof idx.predicate === 'string' && idx.predicate.trim().length > 0) return false
  if (!Array.isArray(idx.columnDefs) || idx.columnDefs.length === 0) return false
  for (const cd of idx.columnDefs) {
    if (!cd.name || (typeof cd.expression === 'string' && cd.expression.trim().length > 0)) {
      return false
    }
    if (cd.nullable !== false) return false
    const tableCol = colByName.get(cd.name)
    if (!tableCol || tableCol.nullable !== false) return false
  }
  return true
}

function hasProvenUniqueKey(st: Structure, keys: readonly string[]): boolean {
  const keySet = new Set(keys)
  const pk = st.columns.filter(c => c.key === 'PK')
  if (pk.length > 0 && pk.every(c => keySet.has(c.name))) return true
  const uniqueCandidates = verifiedUniqueKeyCandidates(st)
  return uniqueCandidates.some(cols => cols.length > 0 && cols.every(name => keySet.has(name)))
}

export function compareKeyStatus(
  source: Structure,
  target: Structure,
  keys: readonly string[],
): { valid: boolean; unique: boolean } {
  const sourceNames = new Set(source.columns.map(c => c.name))
  const targetNames = new Set(target.columns.map(c => c.name))
  const valid =
    keys.length > 0 &&
    new Set(keys).size === keys.length &&
    sourceNames.size === source.columns.length &&
    targetNames.size === target.columns.length &&
    keys.every(k => sourceNames.has(k) && targetNames.has(k))
  return { valid, unique: valid && hasProvenUniqueKey(source, keys) && hasProvenUniqueKey(target, keys) }
}

export function comparisonStructureFingerprint(structure: Structure): string {
  return JSON.stringify([structure.columns, structure.indexes ?? [], structure.fks ?? []])
}
