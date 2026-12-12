import { describe, expect, it } from 'vitest'
import { parseGridPaste } from './gridPasteParser'
import type { ResultColumn } from '../../services/types'

const cols: ResultColumn[] = [
  { name: 'id', type: 'bigint', pk: true },
  { name: 'name', type: 'text' },
  { name: 'active', type: 'boolean' },
  { name: 'amount', type: 'numeric(12,2)' },
]

describe('gridPasteParser (TSV/CSV clipboard -> newRows draft)', () => {
  it('parses multi-row TSV positionally into draft rows without mutating any DB', () => {
    const res = parseGridPaste('101\tAlice\ttrue\t19.99\n102\tBob\tfalse\tNULL\n', cols)
    expect(res.delimiter).toBe('tsv')
    expect(res.headerMatched).toBe(false)
    expect(res.rows).toEqual([
      { id: '101', name: 'Alice', active: true, amount: '19.99' },
      { id: '102', name: 'Bob', active: false, amount: null },
    ])
  })

  it('auto-detects CSV with RFC 4180 quotes, doubled quotes, commas, and embedded newlines', () => {
    const csv = '1,"O""Brien, Jr.",true,"line1\nline2"\r\n2,"Plain",false,42.5'
    const res = parseGridPaste(csv, cols)
    expect(res.delimiter).toBe('csv')
    expect(res.headerMatched).toBe(false)
    expect(res.rows).toEqual([
      { id: '1', name: 'O"Brien, Jr.', active: true, amount: 'line1\nline2' },
      { id: '2', name: 'Plain', active: false, amount: '42.5' },
    ])
  })

  it('maps columns by header row when first row matches known column names (even out of order)', () => {
    const tsv = 'name\tamount\tunknown_col\nCarol\t88.00\tignored\nDave\tNULL\tignored2'
    const res = parseGridPaste(tsv, cols)
    expect(res.headerMatched).toBe(true)
    expect(res.skippedColumns).toEqual(['unknown_col'])
    expect(res.rows).toEqual([
      { name: 'Carol', amount: '88.00' },
      { name: 'Dave', amount: null },
    ])
  })

  it('preserves quoted "NULL" as literal string while unquoted NULL becomes null', () => {
    const csv = '1,"NULL",true,NULL'
    const res = parseGridPaste(csv, cols)
    expect(res.rows).toEqual([
      { id: '1', name: 'NULL', active: true, amount: null },
    ])
  })

  it('supports starting column offset for positional paste', () => {
    const tsv = 'Eve\ttrue\nFrank\tfalse'
    const res = parseGridPaste(tsv, cols, { startColIndex: 1 })
    expect(res.headerMatched).toBe(false)
    expect(res.rows).toEqual([
      { name: 'Eve', active: true },
      { name: 'Frank', active: false },
    ])
  })

  it('returns empty rows for blank clipboard input', () => {
    const res = parseGridPaste('   \r\n\n  ', cols)
    expect(res.rows).toEqual([])
  })
})
