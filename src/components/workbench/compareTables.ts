/* Type-aware data comparison. Canonical column order is the source order; SQL literals
 * share the grid's tested dialect rules. No nullable/duplicate/ambiguous row identity. */
import type { BinaryCell } from '../../services/types'
import { sqlValue, copyDialectFor } from '../dbviews/copySql'
import { validBinaryHex } from '../dbviews/binaryValue'

export interface CompareInput {
  srcColumns: string[]
  srcRows: unknown[][]
  srcBinaryCells?: BinaryCell[]
  tgtColumns: string[]
  tgtRows: unknown[][]
  tgtBinaryCells?: BinaryCell[]
  pkNames: string[]
  /** Optional column names excluded from comparison and generated sync SQL (non-key columns). */
  ignoredColumns?: string[]
  /** Optional explicit sourceColumn -> targetColumn mapping for renamed columns. */
  columnMappings?: Record<string, string>
}

export interface CompareDiff {
  colNames: string[]
  /** Target column names aligned 1:1 with `colNames` when column mappings are active. */
  targetColNames?: string[]
  pkNames: string[]
  /** Target PK column names aligned 1:1 with `pkNames` when column mappings are active. */
  targetPkNames?: string[]
  inserts: unknown[][]
  updates: { src: unknown[]; tgt?: unknown[]; changedColumns?: number[]; targetBinary?: number[] }[]
  deletes: unknown[][]
  binary?: { inserts: BinaryCell[]; updates: BinaryCell[]; deletes: BinaryCell[] }
  /** Configured ignored columns that matched neither source nor target columns. */
  unmatchedIgnoredColumns?: string[]
  error?: 'columns-mismatch' | 'pk-missing' | 'unsafe-key' | 'duplicate-key' | 'invalid-binary'
}

function numeric(value: unknown): string | null {
  if (typeof value !== 'number' && typeof value !== 'string') return null
  if (typeof value === 'number' && !Number.isFinite(value)) return null
  const m = String(value).match(/^([+-]?)(\d+)(?:\.(\d*))?(?:e([+-]?\d+))?$/i)
  if (!m) return null
  let digits = (m[2] + (m[3] ?? '')).replace(/^0+/, '')
  if (!digits) return '0'
  const exponent = Number(m[4] ?? 0) - (m[3]?.length ?? 0)
  if (!Number.isSafeInteger(exponent)) return null
  const suffix = digits.match(/0+$/)?.[0].length ?? 0
  if (suffix) digits = digits.slice(0, -suffix)
  return (m[1] === '-' ? '-' : '') + digits + 'e' + (exponent + suffix)
}

function stableJson(value: unknown): string {
  if (Array.isArray(value)) return '[' + value.map(stableJson).join(',') + ']'
  if (value && typeof value === 'object') {
    return (
      '{' +
      Object.keys(value)
        .sort()
        .map(key => JSON.stringify(key) + ':' + stableJson((value as Record<string, unknown>)[key]))
        .join(',') +
      '}'
    )
  }
  return JSON.stringify(value) ?? 'null'
}

export function valuesEqual(a: unknown, b: unknown): boolean {
  if (a === b) return true
  if (a == null || b == null) return a == null && b == null
  if (typeof a === 'number' || typeof b === 'number') {
    const left = numeric(a)
    const right = numeric(b)
    return left !== null && left === right
  }
  if (typeof a === 'object' || typeof b === 'object') {
    try {
      return stableJson(a) === stableJson(b)
    } catch {
      return false
    }
  }
  return String(a) === String(b)
}

function binaryRows(rows: unknown[][], columns: string[], cells: BinaryCell[]): Set<number>[] | null {
  const out = rows.map(() => new Set<number>())
  for (const [r, c] of cells) {
    if (!Number.isInteger(r) || !Number.isInteger(c) || r < 0 || c < 0 || r >= rows.length || c >= columns.length) {
      return null
    }
    if (rows[r][c] == null) continue
    if (!validBinaryHex(rows[r][c])) return null
    out[r].add(c)
  }
  return out
}

function rowKey(row: unknown[], keys: number[], binary: Set<number>): string {
  return JSON.stringify(
    keys.map(i => (binary.has(i) ? ['binary', String(row[i]).toLowerCase()] : ['scalar', String(row[i])])),
  )
}

export function computeDiff(input: CompareInput): CompareDiff {
  const { srcColumns, srcRows, tgtColumns, tgtRows, pkNames } = input
  const hasIgnoreOrMap =
    (input.ignoredColumns && input.ignoredColumns.length > 0) ||
    (input.columnMappings && Object.keys(input.columnMappings).length > 0)

  const srcIndexByName = new Map(srcColumns.map((c, i) => [c, i]))
  const tgtIndexByName = new Map(tgtColumns.map((c, i) => [c, i]))
  const emptyBase: CompareDiff = {
    colNames: srcColumns,
    pkNames,
    inserts: [],
    updates: [],
    deletes: [],
    binary: { inserts: [], updates: [], deletes: [] },
  }

  if (
    srcIndexByName.size !== srcColumns.length ||
    tgtIndexByName.size !== tgtColumns.length ||
    srcRows.some(r => r.length !== srcColumns.length) ||
    tgtRows.some(r => r.length !== tgtColumns.length)
  ) {
    return { ...emptyBase, error: 'columns-mismatch' }
  }

  const pkSet = new Set(pkNames)
  const ignoredSet = new Set<string>()
  const unmatchedIgnoredColumns: string[] = []
  for (const raw of input.ignoredColumns ?? []) {
    const clean = raw.trim()
    if (!clean) continue
    const exists = srcIndexByName.has(clean) || tgtIndexByName.has(clean)
    if (!exists) {
      if (!unmatchedIgnoredColumns.includes(clean)) unmatchedIgnoredColumns.push(clean)
    } else if (!pkSet.has(clean)) {
      ignoredSet.add(clean)
    }
  }

  const mappings = input.columnMappings ?? {}
  const activeSrcIndices: number[] = []
  const activeTgtIndices: number[] = []
  const colNames: string[] = []
  const targetColNames: string[] = []
  const usedTargets = new Set<string>()

  for (let i = 0; i < srcColumns.length; i++) {
    const srcCol = srcColumns[i]
    if (ignoredSet.has(srcCol)) continue
    const mappedTgt = mappings[srcCol] ?? srcCol
    if (ignoredSet.has(mappedTgt) && !pkSet.has(srcCol)) continue
    const tgtIdx = tgtIndexByName.get(mappedTgt)
    if (tgtIdx === undefined || usedTargets.has(mappedTgt)) {
      return { ...emptyBase, error: 'columns-mismatch' }
    }
    usedTargets.add(mappedTgt)
    activeSrcIndices.push(i)
    activeTgtIndices.push(tgtIdx)
    colNames.push(srcCol)
    targetColNames.push(mappedTgt)
  }

  // Ensure no unmapped non-ignored target columns remain when strict schema parity is expected.
  const remainingTgt = tgtColumns.filter(c => !usedTargets.has(c) && !ignoredSet.has(c))
  if (remainingTgt.length > 0) {
    return { ...emptyBase, error: 'columns-mismatch' }
  }

  const empty: CompareDiff = {
    colNames,
    ...(hasIgnoreOrMap ? { targetColNames, unmatchedIgnoredColumns } : {}),
    pkNames,
    inserts: [],
    updates: [],
    deletes: [],
    binary: { inserts: [], updates: [], deletes: [] },
  }

  const keys = pkNames.map(name => colNames.indexOf(name))
  if (!keys.length || new Set(keys).size !== keys.length || keys.some(i => i < 0)) {
    return { ...empty, error: 'pk-missing' }
  }
  const targetPkNames = keys.map(k => targetColNames[k])

  const sourceBinaryRaw = binaryRows(srcRows, srcColumns, input.srcBinaryCells ?? [])
  const targetBinaryRaw = binaryRows(tgtRows, tgtColumns, input.tgtBinaryCells ?? [])
  if (!sourceBinaryRaw || !targetBinaryRaw) return { ...empty, error: 'invalid-binary' }

  const projectedSrc = srcRows.map((row, r) => ({
    row: activeSrcIndices.map(c => row[c]),
    binary: new Set(activeSrcIndices.flatMap((c, i) => (sourceBinaryRaw[r].has(c) ? [i] : []))),
  }))
  const target = tgtRows.map((row, r) => ({
    row: activeTgtIndices.map(c => row[c]),
    binary: new Set(activeTgtIndices.flatMap((c, i) => (targetBinaryRaw[r].has(c) ? [i] : []))),
  }))

  if (
    [...projectedSrc.map(s => s.row), ...target.map(t => t.row)].some(row =>
      keys.some(
        i =>
          row[i] == null ||
          typeof row[i] === 'object' ||
          (typeof row[i] === 'number' && !Number.isFinite(row[i] as number)),
      ),
    )
  ) {
    return { ...empty, error: 'unsafe-key' }
  }

  const targetMap = new Map<string, { row: unknown[]; binary: Set<number> }>()
  for (const item of target) {
    const key = rowKey(item.row, keys, item.binary)
    if (targetMap.has(key)) return { ...empty, error: 'duplicate-key' }
    targetMap.set(key, item)
  }

  const sourceKeys = new Set<string>()
  const out: CompareDiff = {
    colNames,
    ...(hasIgnoreOrMap ? { targetColNames, targetPkNames, unmatchedIgnoredColumns } : {}),
    pkNames,
    inserts: [],
    updates: [],
    deletes: [],
    binary: { inserts: [], updates: [], deletes: [] },
  }
  const mark = (kind: 'inserts' | 'updates' | 'deletes', r: number, binary: Set<number>) => {
    for (const c of binary) out.binary![kind].push([r, c])
  }

  for (let r = 0; r < projectedSrc.length; r++) {
    const { row, binary } = projectedSrc[r]
    const key = rowKey(row, keys, binary)
    if (sourceKeys.has(key)) return { ...empty, error: 'duplicate-key' }
    sourceKeys.add(key)
    const previous = targetMap.get(key)
    if (!previous) {
      mark('inserts', out.inserts.length, binary)
      out.inserts.push(row)
    } else if (
      colNames.some(
        (_, c) =>
          binary.has(c) !== previous.binary.has(c) ||
          (binary.has(c)
            ? String(row[c]).toLowerCase() !== String(previous.row[c]).toLowerCase()
            : !valuesEqual(row[c], previous.row[c])),
      )
    ) {
      const changedColumns = colNames.flatMap((_, c) =>
        binary.has(c) !== previous.binary.has(c) ||
        (binary.has(c)
          ? String(row[c]).toLowerCase() !== String(previous.row[c]).toLowerCase()
          : !valuesEqual(row[c], previous.row[c]))
          ? [c]
          : [],
      )
      mark('updates', out.updates.length, binary)
      out.updates.push({ src: row, tgt: previous.row, changedColumns, targetBinary: [...previous.binary] })
    }
  }
  for (const [key, item] of targetMap) {
    if (!sourceKeys.has(key)) {
      mark('deletes', out.deletes.length, item.binary)
      out.deletes.push(item.row)
    }
  }
  return out
}

export function isMysqlish(engine?: string): boolean {
  return /mysql|maria|tidb|oceanbase|goldendb/i.test(engine ?? '')
}

export function qid(name: string, engine?: string): string {
  if (isMysqlish(engine)) return '`' + name.replace(/`/g, '``') + '`'
  if (/sqlserver|mssql|tiberius/i.test(engine ?? '')) return '[' + name.replace(/]/g, ']]') + ']'
  return '"' + name.replace(/"/g, '""') + '"'
}

export function qval(value: unknown, engine?: string, binary = false): string {
  if (typeof value === 'boolean' && isMysqlish(engine)) return value ? '1' : '0'
  const dialect = copyDialectFor(isMysqlish(engine) ? 'mysql' : engine)
  if (typeof value === 'number' && Number.isFinite(value) && /e/i.test(String(value))) {
    return sqlValue(String(value), dialect)
  }
  return sqlValue(value, dialect, binary)
}

export function qtable(schema: string, table: string, engine?: string): string {
  return schema ? `${qid(schema, engine)}.${qid(table, engine)}` : qid(table, engine)
}

export interface SqlOptions {
  engine?: string
  allowDelete: boolean
}

export function genSyncStatements(diff: CompareDiff, schema: string, table: string, opts: SqlOptions): string[] {
  const { colNames, pkNames, inserts, updates, deletes } = diff
  const { engine, allowDelete } = opts
  const tgtCols = diff.targetColNames && diff.targetColNames.length === colNames.length ? diff.targetColNames : colNames
  if (diff.error || !pkNames.length || !table) return []
  const reference = qtable(schema, table, engine)
  const keys = pkNames.map(name => colNames.indexOf(name))
  if (keys.some(i => i < 0)) return []
  const tgtPks = keys.map(i => tgtCols[i])
  const indexes = (kind: 'inserts' | 'updates' | 'deletes') =>
    new Set((diff.binary?.[kind] ?? []).map(([r, c]) => `${r}:${c}`))
  const where = (row: unknown[], r: number, binary: Set<string>) =>
    tgtPks.map((name, n) => `${qid(name, engine)} = ${qval(row[keys[n]], engine, binary.has(`${r}:${keys[n]}`))}`).join(' AND ')
  const lines: string[] = []
  const ib = indexes('inserts')
  const ub = indexes('updates')
  const db = indexes('deletes')
  inserts.forEach((row, r) =>
    lines.push(
      `INSERT INTO ${reference} (${tgtCols.map(c => qid(c, engine)).join(', ')}) VALUES (${row.map((value, c) => qval(value, engine, ib.has(`${r}:${c}`))).join(', ')});`,
    ),
  )
  updates.forEach(({ src }, r) => {
    const values = tgtCols
      .map((name, c) => (keys.includes(c) ? null : `${qid(name, engine)} = ${qval(src[c], engine, ub.has(`${r}:${c}`))}`))
      .filter(Boolean)
    if (values.length) lines.push(`UPDATE ${reference} SET ${values.join(', ')} WHERE ${where(src, r, ub)};`)
  })
  if (allowDelete) {
    deletes.forEach((row, r) => lines.push(`DELETE FROM ${reference} WHERE ${where(row, r, db)};`))
  }
  return lines
}

export function genSyncSql(diff: CompareDiff, schema: string, table: string, opts: SqlOptions): string {
  return genSyncStatements(diff, schema, table, opts).join('\n')
}
