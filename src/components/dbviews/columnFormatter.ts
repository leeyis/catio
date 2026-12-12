/**
 * Column display formatters (Unix seconds/ms timestamps, date templates, binary hex/base64/UTF-8)
 * and per-(connection, schema, table) column layout persistence (visibility, order, widths, formatters, freezeFirst).
 * Never stores secrets or cell data.
 */

export type ColumnFormatKind =
  | 'raw'
  | 'unix-s'
  | 'unix-ms'
  | 'date-template'
  | 'binary-hex'
  | 'binary-base64'
  | 'binary-utf8'

export interface ColumnFormatConfig {
  kind: ColumnFormatKind
  template?: string
  utc?: boolean
}

export interface TableColumnLayout {
  hidden: string[]
  order: string[]
  widths: Record<string, number>
  formatters: Record<string, ColumnFormatConfig>
  freezeFirst?: boolean
}

const LAYOUT_INDEX_KEY = 'catio.grid.columnLayoutIndex'
const LAYOUT_KEY_PREFIX = 'catio.grid.columnLayout:'
const MAX_PERSISTED_TABLES = 80
const DEFAULT_DATE_TEMPLATE = 'YYYY-MM-DD HH:mm:ss'

function pad2(n: number): string {
  return String(n).padStart(2, '0')
}

function pad3(n: number): string {
  return String(n).padStart(3, '0')
}

function formatDateWithTemplate(date: Date, template: string, utc: boolean): string {
  if (Number.isNaN(date.getTime())) return ''
  const year = utc ? date.getUTCFullYear() : date.getFullYear()
  const month = (utc ? date.getUTCMonth() : date.getMonth()) + 1
  const day = utc ? date.getUTCDate() : date.getDate()
  const hours = utc ? date.getUTCHours() : date.getHours()
  const minutes = utc ? date.getUTCMinutes() : date.getMinutes()
  const seconds = utc ? date.getUTCSeconds() : date.getSeconds()
  const millis = utc ? date.getUTCMilliseconds() : date.getMilliseconds()
  return template
    .replace(/YYYY/g, String(year).padStart(4, '0'))
    .replace(/MM/g, pad2(month))
    .replace(/DD/g, pad2(day))
    .replace(/HH/g, pad2(hours))
    .replace(/mm/g, pad2(minutes))
    .replace(/ss/g, pad2(seconds))
    .replace(/SSS/g, pad3(millis))
}

function parseNumericTimestamp(value: unknown): number | null {
  if (typeof value === 'number') return Number.isFinite(value) ? value : null
  if (typeof value === 'string') {
    const trimmed = value.trim()
    if (!/^[+-]?\d+(?:\.\d+)?$/.test(trimmed)) return null
    const n = Number(trimmed)
    return Number.isFinite(n) ? n : null
  }
  return null
}

function hexStringToBytes(raw: string): Uint8Array | null {
  const clean = raw.startsWith('0x') || raw.startsWith('0X') ? raw.slice(2) : raw
  if (clean.length % 2 !== 0 || !/^[0-9a-fA-F]*$/.test(clean)) return null
  const out = new Uint8Array(clean.length / 2)
  for (let i = 0; i < out.length; i++) {
    out[i] = parseInt(clean.slice(i * 2, i * 2 + 2), 16)
  }
  return out
}

function bytesToBase64(bytes: Uint8Array): string {
  let binary = ''
  for (let i = 0; i < bytes.length; i++) {
    binary += String.fromCharCode(bytes[i])
  }
  return btoa(binary)
}

function rawDisplay(value: unknown): string {
  if (value === null || value === undefined) return ''
  if (typeof value === 'object') {
    try {
      return JSON.stringify(value)
    } catch {
      return String(value)
    }
  }
  return String(value)
}

export function formatCellValue(
  value: unknown,
  config: ColumnFormatConfig | undefined,
  isBinary = false,
): string {
  if (value === null || value === undefined) return ''
  const raw = rawDisplay(value)
  if (!config || config.kind === 'raw') return raw

  const template = config.template?.trim() || DEFAULT_DATE_TEMPLATE
  const utc = config.utc ?? false

  switch (config.kind) {
    case 'unix-s': {
      const ts = parseNumericTimestamp(value)
      if (ts === null) return raw
      const d = new Date(ts * 1000)
      return formatDateWithTemplate(d, template, utc) || raw
    }
    case 'unix-ms': {
      const ts = parseNumericTimestamp(value)
      if (ts === null) return raw
      const d = new Date(ts)
      return formatDateWithTemplate(d, template, utc) || raw
    }
    case 'date-template': {
      const d = value instanceof Date ? value : new Date(raw)
      return formatDateWithTemplate(d, template, utc) || raw
    }
    case 'binary-hex': {
      const bytes = hexStringToBytes(raw) ?? (isBinary ? null : new TextEncoder().encode(raw))
      if (!bytes) return raw
      return Array.from(bytes, b => b.toString(16).padStart(2, '0')).join(' ')
    }
    case 'binary-base64': {
      const bytes = hexStringToBytes(raw) ?? (isBinary ? null : new TextEncoder().encode(raw))
      if (!bytes) return raw
      return bytesToBase64(bytes)
    }
    case 'binary-utf8': {
      const bytes = hexStringToBytes(raw)
      if (!bytes) return raw
      const decoded = new TextDecoder('utf-8', { fatal: false }).decode(bytes)
      return decoded.replace(/[\u0000-\u001f\u007f]/g, '.')
    }
  }
}

export function columnLayoutStorageKey(
  connId: string | undefined,
  schema: string | undefined,
  table: string | undefined,
): string | null {
  if (!connId || !table) return null
  return `${LAYOUT_KEY_PREFIX}${connId}::${schema ?? ''}::${table}`
}

export function loadColumnLayout(
  connId: string | undefined,
  schema: string | undefined,
  table: string | undefined,
): TableColumnLayout | null {
  const key = columnLayoutStorageKey(connId, schema, table)
  if (!key) return null
  try {
    const raw = localStorage.getItem(key)
    if (!raw) return null
    const parsed = JSON.parse(raw) as Partial<TableColumnLayout>
    if (!parsed || typeof parsed !== 'object') return null
    return {
      hidden: Array.isArray(parsed.hidden) ? parsed.hidden.filter((x): x is string => typeof x === 'string') : [],
      order: Array.isArray(parsed.order) ? parsed.order.filter((x): x is string => typeof x === 'string') : [],
      widths:
        parsed.widths && typeof parsed.widths === 'object'
          ? Object.fromEntries(
              Object.entries(parsed.widths).filter(([, v]) => typeof v === 'number' && Number.isFinite(v) && v >= 60),
            )
          : {},
      formatters:
        parsed.formatters && typeof parsed.formatters === 'object'
          ? (parsed.formatters as Record<string, ColumnFormatConfig>)
          : {},
      ...(typeof parsed.freezeFirst === 'boolean' ? { freezeFirst: parsed.freezeFirst } : {}),
    }
  } catch {
    return null
  }
}

export function saveColumnLayout(
  connId: string | undefined,
  schema: string | undefined,
  table: string | undefined,
  layout: TableColumnLayout,
): void {
  const key = columnLayoutStorageKey(connId, schema, table)
  if (!key) return
  try {
    localStorage.setItem(key, JSON.stringify(layout))
    const rawIdx = localStorage.getItem(LAYOUT_INDEX_KEY)
    const idx: string[] = rawIdx ? JSON.parse(rawIdx) : []
    const next = [key, ...idx.filter(k => k !== key)]
    while (next.length > MAX_PERSISTED_TABLES) {
      const evicted = next.pop()
      if (evicted) localStorage.removeItem(evicted)
    }
    localStorage.setItem(LAYOUT_INDEX_KEY, JSON.stringify(next))
  } catch {
    // ignore storage quota / private mode errors
  }
}

export function clearColumnLayout(
  connId: string | undefined,
  schema: string | undefined,
  table: string | undefined,
): void {
  const key = columnLayoutStorageKey(connId, schema, table)
  if (!key) return
  try {
    localStorage.removeItem(key)
    const rawIdx = localStorage.getItem(LAYOUT_INDEX_KEY)
    if (rawIdx) {
      const idx: string[] = JSON.parse(rawIdx)
      localStorage.setItem(LAYOUT_INDEX_KEY, JSON.stringify(idx.filter(k => k !== key)))
    }
  } catch {
    // ignore storage errors
  }
}

export function applyColumnOrder<T extends { name: string }>(columns: readonly T[], order: readonly string[]): T[] {
  if (!order.length) return [...columns]
  const byName = new Map(columns.map(c => [c.name, c]))
  const seen = new Set<string>()
  const out: T[] = []
  for (const name of order) {
    const col = byName.get(name)
    if (col && !seen.has(name)) {
      out.push(col)
      seen.add(name)
    }
  }
  for (const col of columns) {
    if (!seen.has(col.name)) out.push(col)
  }
  return out
}

function normalizedEqualityKey(v: unknown): string {
  if (v === null || v === undefined) return '\0NULL'
  if (typeof v === 'object') {
    try {
      return `o:${JSON.stringify(v)}`
    } catch {
      return `o:${String(v)}`
    }
  }
  return `${typeof v}:${String(v)}`
}

/** Return columns whose values are identical across every row (requires >= 2 rows). */
export function sameValueColumnNames(
  columns: readonly string[],
  rows: ReadonlyArray<ReadonlyArray<unknown>>,
): string[] {
  if (rows.length < 2) return []
  return columns.filter((_, ci) => {
    const first = normalizedEqualityKey(rows[0][ci])
    for (let r = 1; r < rows.length; r++) {
      if (normalizedEqualityKey(rows[r][ci]) !== first) return false
    }
    return true
  })
}
