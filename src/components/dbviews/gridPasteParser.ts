import type { ResultColumn } from '../../services/types'

export type PasteDelimiter = 'tsv' | 'csv'

export interface ParsedPasteCell {
  value: string
  quoted: boolean
}

export interface GridPasteOptions {
  /** Starting column index when pasting positionally without a matched header row. */
  startColIndex?: number
  /** Convert unquoted `NULL` tokens (case-insensitive) into SQL `null`. Defaults to true. */
  treatNullTokenAsNull?: boolean
  /** Force a specific delimiter instead of auto-detecting tab vs comma. */
  delimiter?: PasteDelimiter
}

export interface GridPasteResult {
  rows: Record<string, string | number | boolean | null>[]
  delimiter: PasteDelimiter
  headerMatched: boolean
  skippedColumns: string[]
}

/**
 * Parse RFC 4180 delimited text (TSV or CSV) preserving quoted fields,
 * doubled quotes (`""`), and embedded newlines inside quotes.
 */
function parseDelimitedText(text: string, sep: string): ParsedPasteCell[][] {
  const rows: ParsedPasteCell[][] = []
  let row: ParsedPasteCell[] = []
  let field = ''
  let inQuotes = false
  let wasQuoted = false
  let i = 0

  while (i < text.length) {
    const ch = text[i]
    if (inQuotes) {
      if (ch === '"') {
        if (text[i + 1] === '"') {
          field += '"'
          i += 2
          continue
        }
        inQuotes = false
        i += 1
        continue
      }
      field += ch
      i += 1
      continue
    }

    if (ch === '"' && field.length === 0 && !wasQuoted) {
      inQuotes = true
      wasQuoted = true
      i += 1
      continue
    }

    if (ch === sep) {
      row.push({ value: field, quoted: wasQuoted })
      field = ''
      wasQuoted = false
      i += 1
      continue
    }

    if (ch === '\r' || ch === '\n') {
      row.push({ value: field, quoted: wasQuoted })
      rows.push(row)
      row = []
      field = ''
      wasQuoted = false
      if (ch === '\r' && text[i + 1] === '\n') i += 2
      else i += 1
      continue
    }

    field += ch
    i += 1
  }

  if (field.length > 0 || wasQuoted || row.length > 0) {
    row.push({ value: field, quoted: wasQuoted })
    rows.push(row)
  }

  // Drop trailing completely empty rows (e.g. final newline from spreadsheet copy)
  while (rows.length > 0 && rows[rows.length - 1].every(c => !c.quoted && c.value.trim() === '')) {
    rows.pop()
  }
  return rows
}

function detectDelimiter(text: string): PasteDelimiter {
  let inQuotes = false
  let tabs = 0
  let commas = 0
  for (let i = 0; i < text.length; i++) {
    const ch = text[i]
    if (ch === '"') {
      if (inQuotes && text[i + 1] === '"') { i += 1; continue }
      inQuotes = !inQuotes
      continue
    }
    if (!inQuotes) {
      if (ch === '\t') tabs++
      else if (ch === ',') commas++
      else if (ch === '\n' && (tabs > 0 || commas > 0)) break
    }
  }
  if (tabs > 0) return 'tsv'
  if (commas > 0) return 'csv'
  return 'tsv'
}

function coerceCellValue(
  cell: ParsedPasteCell,
  col: ResultColumn,
  treatNullTokenAsNull: boolean,
): string | number | boolean | null {
  if (!cell.quoted && treatNullTokenAsNull && cell.value.trim().toUpperCase() === 'NULL') {
    return null
  }
  const type = (col.type ?? '').toLowerCase()
  if (/^(bool|boolean|bit)$/.test(type) && /^(true|false)$/i.test(cell.value.trim())) {
    return cell.value.trim().toLowerCase() === 'true'
  }
  return cell.value
}

/**
 * Pure clipboard TSV/CSV parser producing draft rows for DataGrid `newRows`.
 * Never executes any database write; rows remain local drafts until reviewed & committed.
 */
export function parseGridPaste(
  rawText: string,
  columns: ResultColumn[],
  options: GridPasteOptions = {},
): GridPasteResult {
  const delimiter: PasteDelimiter = options.delimiter ?? detectDelimiter(rawText)
  if (!rawText || !rawText.trim() || columns.length === 0) {
    return { rows: [], delimiter, headerMatched: false, skippedColumns: [] }
  }

  const sep = delimiter === 'tsv' ? '\t' : ','
  const matrix = parseDelimitedText(rawText, sep)
  if (matrix.length === 0) {
    return { rows: [], delimiter, headerMatched: false, skippedColumns: [] }
  }

  const treatNull = options.treatNullTokenAsNull ?? true
  const startColIndex = Math.max(0, Math.min(options.startColIndex ?? 0, columns.length - 1))

  // Build case-insensitive column lookup for header detection.
  const colByLower = new Map<string, ResultColumn>()
  for (const col of columns) {
    const key = col.name.toLowerCase()
    if (!colByLower.has(key)) colByLower.set(key, col)
  }

  // Detect header row only when there are >= 2 rows and >= 50% of first-row cells match real column names.
  let headerMatched = false
  const skippedColumns: string[] = []
  let headerMapping: (ResultColumn | null)[] | null = null

  if (matrix.length >= 2) {
    const firstRow = matrix[0]
    const matchedCols = firstRow.map(cell => colByLower.get(cell.value.trim().toLowerCase()) ?? null)
    const matchCount = matchedCols.filter(Boolean).length
    const distinctMatches = new Set(matchedCols.filter(Boolean).map(c => c!.name)).size
    if (matchCount > 0 && distinctMatches === matchCount && matchCount * 2 >= firstRow.length) {
      headerMatched = true
      headerMapping = matchedCols
      firstRow.forEach((cell, idx) => {
        if (!matchedCols[idx] && cell.value.trim()) skippedColumns.push(cell.value.trim())
      })
    }
  }

  const dataRows = headerMatched ? matrix.slice(1) : matrix
  const rows: Record<string, string | number | boolean | null>[] = []

  for (const rawRow of dataRows) {
    if (rawRow.every(c => !c.quoted && c.value.trim() === '')) continue
    const record: Record<string, string | number | boolean | null> = {}
    if (headerMapping) {
      for (let i = 0; i < rawRow.length && i < headerMapping.length; i++) {
        const col = headerMapping[i]
        if (!col) continue
        record[col.name] = coerceCellValue(rawRow[i], col, treatNull)
      }
    } else {
      for (let i = 0; i < rawRow.length; i++) {
        const col = columns[startColIndex + i]
        if (!col) break
        record[col.name] = coerceCellValue(rawRow[i], col, treatNull)
      }
    }
    if (Object.keys(record).length > 0) rows.push(record)
  }

  return { rows, delimiter, headerMatched, skippedColumns }
}
