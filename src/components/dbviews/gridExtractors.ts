import type { BinaryCell } from '../../services/types'
import {
  buildInsertSql,
  buildUpdateSql,
  copyDialectFor,
  type CopyDialect,
  type KeyOverride,
} from './copySql'
import { buildMarkdownTable } from './markdownTable'

export type ExtractorFormat =
  | 'csv'
  | 'tsv'
  | 'sql-insert'
  | 'sql-update'
  | 'json'
  | 'markdown'
  | 'custom'

export interface ExtractorPreset {
  id: ExtractorFormat
  labelKey: string
  icon: string
}

export const EXTRACTOR_PRESETS: ExtractorPreset[] = [
  { id: 'csv', labelKey: 'gridEdit.extractorCsv', icon: 'table-2' },
  { id: 'tsv', labelKey: 'gridEdit.extractorTsv', icon: 'table-2' },
  { id: 'sql-insert', labelKey: 'gridEdit.extractorSqlInsert', icon: 'code' },
  { id: 'sql-update', labelKey: 'gridEdit.extractorSqlUpdate', icon: 'code' },
  { id: 'json', labelKey: 'gridEdit.extractorJson', icon: 'file-code' },
  { id: 'markdown', labelKey: 'gridEdit.extractorMarkdown', icon: 'file-text' },
  { id: 'custom', labelKey: 'gridEdit.extractorCustom', icon: 'sliders' },
]

export interface CustomExtractorTemplate {
  prefix?: string
  rowTemplate: string
  rowSeparator?: string
  suffix?: string
  nullToken?: string
}

export interface GridExtractOptions {
  format: ExtractorFormat
  columns: string[]
  rows: unknown[][]
  includeHeaders?: boolean
  table?: string
  schema?: string
  dialect?: CopyDialect
  engine?: string
  pk?: string[]
  keyOverride?: KeyOverride
  binaryCells?: BinaryCell[]
  jsonLines?: boolean
  customTemplate?: CustomExtractorTemplate
}

function formatScalar(value: unknown, nullToken = ''): string {
  if (value == null) return nullToken
  if (typeof value === 'object') {
    try { return JSON.stringify(value) } catch { return String(value) }
  }
  return String(value)
}

function csvEscapeCell(value: unknown): string {
  if (value == null) return ''
  const s = formatScalar(value)
  return /[",\r\n]/.test(s) ? `"${s.replace(/"/g, '""')}"` : s
}

function tsvEscapeCell(value: unknown): string {
  if (value == null) return ''
  return formatScalar(value).replace(/[\t\r\n]+/g, ' ')
}

function renderCustomTemplate(
  columns: string[],
  rows: unknown[][],
  table: string,
  tpl: CustomExtractorTemplate,
): string {
  const nullToken = tpl.nullToken ?? 'NULL'
  const sep = tpl.rowSeparator ?? '\n'
  const colIndex = new Map(columns.map((c, i) => [c, i]))

  const rendered = rows.map((row, rowIdx) =>
    tpl.rowTemplate.replace(/\{\{\s*([^}]+?)\s*\}\}/g, (_match, rawKey: string) => {
      const key = rawKey.trim()
      if (key === '$row') return String(rowIdx + 1)
      if (key === '$index') return String(rowIdx)
      if (key === '$table') return table
      if (/^\d+$/.test(key)) {
        const idx = Number(key)
        return formatScalar(row[idx], nullToken)
      }
      const idx = colIndex.get(key)
      if (idx !== undefined) return formatScalar(row[idx], nullToken)
      return ''
    }),
  )

  return `${tpl.prefix ?? ''}${rendered.join(sep)}${tpl.suffix ?? ''}`
}

/**
 * Custom copy extractor built directly on top of `copySql.ts` and `markdownTable.ts`.
 * Produces clipboard text for CSV, TSV, SQL INSERT, SQL UPDATE, JSON, Markdown, or custom templates.
 */
export function extractGridRows(opts: GridExtractOptions): string {
  const { columns, rows } = opts
  if (columns.length === 0) return ''

  const dialect = opts.dialect ?? copyDialectFor(opts.engine)
  const table = opts.table || 'table'
  const binaryCells = opts.binaryCells ?? []

  switch (opts.format) {
    case 'csv': {
      const lines: string[] = []
      if (opts.includeHeaders) {
        lines.push(columns.map(csvEscapeCell).join(','))
      }
      for (const row of rows) {
        lines.push(columns.map((_, i) => csvEscapeCell(row[i])).join(','))
      }
      return lines.join('\n')
    }
    case 'tsv': {
      const lines: string[] = []
      if (opts.includeHeaders) {
        lines.push(columns.map(tsvEscapeCell).join('\t'))
      }
      for (const row of rows) {
        lines.push(columns.map((_, i) => tsvEscapeCell(row[i])).join('\t'))
      }
      return lines.join('\n')
    }
    case 'sql-insert':
      return buildInsertSql(rows, table, columns, dialect, opts.schema, binaryCells)
    case 'sql-update':
      return buildUpdateSql(
        rows,
        table,
        columns,
        dialect,
        opts.schema,
        opts.pk ?? [],
        opts.keyOverride,
        binaryCells,
      )
    case 'json': {
      const objects = rows.map(row => {
        const obj: Record<string, unknown> = {}
        columns.forEach((col, i) => {
          obj[col] = row[i] ?? null
        })
        return obj
      })
      if (opts.jsonLines) {
        return objects.map(o => JSON.stringify(o)).join('\n')
      }
      return JSON.stringify(objects, null, 2)
    }
    case 'markdown':
      return buildMarkdownTable(columns, rows)
    case 'custom': {
      const tpl = opts.customTemplate ?? {
        rowTemplate: columns.map(c => `{{${c}}}`).join(', '),
        rowSeparator: '\n',
        nullToken: 'NULL',
      }
      return renderCustomTemplate(columns, rows, table, tpl)
    }
  }
}
