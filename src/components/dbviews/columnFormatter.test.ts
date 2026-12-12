import { beforeEach, describe, expect, it } from 'vitest'
import {
  applyColumnOrder,
  clearColumnLayout,
  formatCellValue,
  loadColumnLayout,
  sameValueColumnNames,
  saveColumnLayout,
} from './columnFormatter'

describe('columnFormatter', () => {
  beforeEach(() => {
    localStorage.clear()
  })

  it('formats Unix seconds and milliseconds timestamps deterministically in UTC templates', () => {
    // 2026-01-15 08:30:45 UTC = 1768465845 seconds
    expect(formatCellValue(1768465845, { kind: 'unix-s', template: 'YYYY-MM-DD HH:mm:ss', utc: true })).toBe('2026-01-15 08:30:45')
    expect(formatCellValue('1768465845000', { kind: 'unix-ms', template: 'YYYY/MM/DD HH:mm', utc: true })).toBe('2026/01/15 08:30')
    expect(formatCellValue('2026-12-12T16:28:32Z', { kind: 'date-template', template: 'YYYY-MM-DD HH:mm:ss', utc: true })).toBe('2026-12-12 16:28:32')
  })

  it('falls back safely for invalid timestamps or non-date values', () => {
    expect(formatCellValue('not-a-timestamp', { kind: 'unix-s' })).toBe('not-a-timestamp')
    expect(formatCellValue('not-a-date', { kind: 'date-template', template: 'YYYY-MM-DD' })).toBe('not-a-date')
    expect(formatCellValue(null, { kind: 'unix-s' })).toBe('')
  })

  it('formats binary 0x hex values as hex, base64, and UTF-8 preview', () => {
    // "Hi!" = 0x486921 -> base64 "SGkh"
    expect(formatCellValue('0x486921', { kind: 'binary-hex' }, true)).toBe('48 69 21')
    expect(formatCellValue('0x486921', { kind: 'binary-base64' }, true)).toBe('SGkh')
    expect(formatCellValue('0x48690021', { kind: 'binary-utf8' }, true)).toBe('Hi.!')
  })

  it('persists and loads per-(connId, schema, table) column layouts without touching other tables', () => {
    const layout = {
      hidden: ['note'],
      order: ['status', 'id', 'amount'],
      widths: { status: 140, amount: 190 },
      formatters: { created_at: { kind: 'unix-s' as const } },
      freezeFirst: true,
    }
    saveColumnLayout('conn-1', 'public', 'orders', layout)
    expect(loadColumnLayout('conn-1', 'public', 'orders')).toEqual(layout)
    expect(loadColumnLayout('conn-1', 'public', 'customers')).toBeNull()
    expect(loadColumnLayout('conn-2', 'public', 'orders')).toBeNull()

    clearColumnLayout('conn-1', 'public', 'orders')
    expect(loadColumnLayout('conn-1', 'public', 'orders')).toBeNull()
  })

  it('applies saved column order while preserving newly added columns and dropping missing ones', () => {
    const cols = [{ name: 'id' }, { name: 'status' }, { name: 'amount' }, { name: 'region' }]
    const ordered = applyColumnOrder(cols, ['amount', 'removed_col', 'id'])
    expect(ordered.map(c => c.name)).toEqual(['amount', 'id', 'status', 'region'])
  })

  it('identifies columns whose values are identical across all rows (when >= 2 rows)', () => {
    const cols = ['id', 'currency', 'status', 'empty_same']
    const rows = [
      [1, 'USD', 'paid', null],
      [2, 'USD', 'pending', null],
      [3, 'USD', 'paid', null],
    ]
    expect(sameValueColumnNames(cols, rows)).toEqual(['currency', 'empty_same'])
    expect(sameValueColumnNames(cols, [[1, 'USD', 'paid', null]])).toEqual([])
  })
})
