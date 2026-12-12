import { describe, it, expect, vi, beforeAll, beforeEach } from 'vitest'
import { render, screen, fireEvent, waitFor, within } from '@testing-library/react'
import { LanguageProvider } from '../../state/LanguageContext'
import i18n from '../../i18n'
import { DataGrid } from './DataGrid'
import type { ResultColumn } from '../../services/types'
import type { QueryEditabilityAnalysis } from '../../services/db'

const previewDml = vi.fn()
const applyEdits = vi.fn()

vi.mock('../../services/db', () => ({
  previewDml: (...a: unknown[]) => previewDml(...a),
  applyEdits: (...a: unknown[]) => applyEdits(...a),
  queryPage: vi.fn(),
  tablePreview: vi.fn(),
  tableQuery: vi.fn(),
  exportFile: vi.fn(),
  exportXlsx: vi.fn(),
  readLargeValueChunk: vi.fn(),
  downloadLargeValue: vi.fn(),
  releaseLargeValue: vi.fn(),
  analyzeQueryEditability: vi.fn(),
  executeConditionalUpdate: vi.fn(),
  columnDistinctValues: vi.fn(),
  fetchFkPreview: vi.fn(),
  dbErrMsg: (e: unknown) => (e instanceof Error ? e.message : String(e)),
}))

const wrap = (ui: React.ReactNode) => render(<LanguageProvider>{ui}</LanguageProvider>)

describe('DataGrid JOIN duplicate-column editing & binary PK writeback (P1-7)', () => {
  beforeAll(async () => {
    await i18n.changeLanguage('en')
  })

  beforeEach(() => {
    localStorage.clear()
    previewDml.mockReset()
    applyEdits.mockReset()
  })

  it('edits o.note in a JOIN with duplicate column names (o.id, o.note, u.id, u.note) without corrupting u.note or writing to users', async () => {
    previewDml.mockResolvedValue('UPDATE "orders" SET "note" = \'order-new\' WHERE "id" = 10')

    const columns: ResultColumn[] = [
      { name: 'id', type: 'int' },
      { name: 'note', type: 'text' },
      { name: 'id', type: 'int' },
      { name: 'note', type: 'text' },
    ]
    const rows: unknown[][] = [[10, 'order-orig', 20, 'user-orig']]
    const editability: QueryEditabilityAnalysis = {
      editable: true,
      isJoin: true,
      tables: [
        {
          schema: 'public',
          table: 'orders',
          alias: 'o',
          editable: true,
          pkColumns: ['id'],
          pkResultIndexes: [0],
          rowIdColumn: null,
          rowIdResultIndex: null,
          reason: null,
        },
        {
          schema: 'public',
          table: 'users',
          alias: 'u',
          editable: true,
          pkColumns: ['id'],
          pkResultIndexes: [2],
          rowIdColumn: null,
          rowIdResultIndex: null,
          reason: null,
        },
      ],
      columns: [
        { resultIndex: 0, outputName: 'id', tableAlias: 'o', columnName: 'id', isPk: true, editable: false, reason: null },
        { resultIndex: 1, outputName: 'note', tableAlias: 'o', columnName: 'note', isPk: false, editable: true, reason: null },
        { resultIndex: 2, outputName: 'id', tableAlias: 'u', columnName: 'id', isPk: true, editable: false, reason: null },
        { resultIndex: 3, outputName: 'note', tableAlias: 'u', columnName: 'note', isPk: false, editable: true, reason: null },
      ],
      reason: null,
    }

    wrap(
      <DataGrid
        columns={columns}
        rows={rows}
        binaryCells={[]}
        writable
        connId="c-join"
        engine="postgres"
        sql="SELECT o.id, o.note, u.id, u.note FROM orders o JOIN users u ON o.user_id = u.id"
        queryEditability={editability}
      />,
    )

    const grid = screen.getByTestId('grid-scroll-container')

    // Edit o.note (resultIndex 1) ONLY
    fireEvent.doubleClick(within(grid).getByText('order-orig'))
    fireEvent.change(screen.getByDisplayValue('order-orig'), { target: { value: 'order-new' } })
    fireEvent.keyDown(screen.getByDisplayValue('order-new'), { key: 'Enter' })

    // u.note must remain untouched on screen
    expect(within(grid).getByText('user-orig')).toBeInTheDocument()
    expect(within(grid).getByText('order-new')).toBeInTheDocument()

    fireEvent.click(screen.getByTitle(/Save edits/i))
    await waitFor(() => expect(previewDml).toHaveBeenCalledTimes(1))

    expect(previewDml).toHaveBeenCalledWith(
      'c-join',
      expect.objectContaining({
        schema: 'public',
        table: 'orders',
        kind: 'update',
        pk: [['id', 10]],
        cells: [['note', 'order-new']],
        originalCells: [['note', 'order-orig']],
      }),
    )
    expect(previewDml.mock.calls.some(([, req]) => req.table === 'users')).toBe(false)

    // Close preview, also edit u.note (resultIndex 3) -> produces separate UPDATEs for orders and users
    fireEvent.click(screen.getByRole('button', { name: /Cancel/i }))
    previewDml.mockReset()
    previewDml.mockResolvedValue('UPDATE ...')
    fireEvent.doubleClick(within(grid).getByText('user-orig'))
    fireEvent.change(screen.getByDisplayValue('user-orig'), { target: { value: 'user-new' } })
    fireEvent.keyDown(screen.getByDisplayValue('user-new'), { key: 'Enter' })

    fireEvent.click(screen.getByTitle(/Save edits/i))
    await waitFor(() => expect(previewDml).toHaveBeenCalledTimes(2))
    const reqs = previewDml.mock.calls.map(c => c[1])
    expect(reqs).toEqual(expect.arrayContaining([
      expect.objectContaining({
        table: 'orders',
        pk: [['id', 10]],
        cells: [['note', 'order-new']],
        originalCells: [['note', 'order-orig']],
      }),
      expect.objectContaining({
        table: 'users',
        pk: [['id', 20]],
        cells: [['note', 'user-new']],
        originalCells: [['note', 'user-orig']],
      }),
    ]))
  })

  it('populates binaryPkColumns in JOIN writeback when base table primary key is binary', async () => {
    previewDml.mockResolvedValue('UPDATE "orders" SET "note" = \'updated\' WHERE "id" = E\'\\\\x0102\'')

    const columns: ResultColumn[] = [
      { name: 'id', type: 'bytea' },
      { name: 'note', type: 'text' },
      { name: 'id', type: 'int' },
      { name: 'note', type: 'text' },
    ]
    const rows: unknown[][] = [['0x0102', 'bin-order-orig', 20, 'user-orig']]
    const editability: QueryEditabilityAnalysis = {
      editable: true,
      isJoin: true,
      tables: [
        {
          schema: 'public',
          table: 'orders',
          alias: 'o',
          editable: true,
          pkColumns: ['id'],
          pkResultIndexes: [0],
          rowIdColumn: null,
          rowIdResultIndex: null,
          reason: null,
        },
        {
          schema: 'public',
          table: 'users',
          alias: 'u',
          editable: true,
          pkColumns: ['id'],
          pkResultIndexes: [2],
          rowIdColumn: null,
          rowIdResultIndex: null,
          reason: null,
        },
      ],
      columns: [
        { resultIndex: 0, outputName: 'id', tableAlias: 'o', columnName: 'id', isPk: true, editable: false, reason: null },
        { resultIndex: 1, outputName: 'note', tableAlias: 'o', columnName: 'note', isPk: false, editable: true, reason: null },
        { resultIndex: 2, outputName: 'id', tableAlias: 'u', columnName: 'id', isPk: true, editable: false, reason: null },
        { resultIndex: 3, outputName: 'note', tableAlias: 'u', columnName: 'note', isPk: false, editable: true, reason: null },
      ],
      reason: null,
    }

    wrap(
      <DataGrid
        columns={columns}
        rows={rows}
        binaryCells={[[0, 0]]}
        writable
        connId="c-join-bin"
        engine="postgres"
        sql="SELECT o.id, o.note, u.id, u.note FROM orders o JOIN users u ON o.user_id = u.id"
        queryEditability={editability}
      />,
    )

    fireEvent.doubleClick(screen.getByText('bin-order-orig'))
    fireEvent.change(screen.getByDisplayValue('bin-order-orig'), { target: { value: 'updated' } })
    fireEvent.keyDown(screen.getByDisplayValue('updated'), { key: 'Enter' })

    fireEvent.click(screen.getByTitle(/Save edits/i))
    await waitFor(() => expect(previewDml).toHaveBeenCalledTimes(1))

    expect(previewDml).toHaveBeenCalledWith(
      'c-join-bin',
      expect.objectContaining({
        table: 'orders',
        pk: [['id', '0x0102']],
        cells: [['note', 'updated']],
        binaryPkColumns: ['id'],
      }),
    )
  })
})
