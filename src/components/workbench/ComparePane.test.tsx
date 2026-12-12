import { act, fireEvent, render, screen, waitFor, within } from '@testing-library/react'
import { afterEach, beforeEach, expect, it, vi } from 'vitest'
import { LanguageProvider } from '../../state/LanguageContext'
import i18n from '../../i18n'
import { ComparePane } from './ComparePane'
import { DatabaseWorkProvider, hasBusyDatabaseDraftWork, hasPendingDatabaseWork } from '../../state/databaseDraftWork'
import type { BatchCompareResult, DataCompareSyncApplyResult, DataCompareSyncSqlResult } from '../../services/db'
import type { SchemaNamespace } from '../../services/types'

const api = vi.hoisted(() => ({
  tableStructure: vi.fn(),
  getSchema: vi.fn(),
  dataCompareBatch: vi.fn(),
  buildDataCompareSyncSql: vi.fn(),
  applyDataCompareSync: vi.fn(),
  cancelDbTask: vi.fn(),
}))

vi.mock('../../services/db', async original => ({ ...await original<typeof import('../../services/db')>(), ...api }))
vi.mock('../../state/dbConnections', () => ({
  listActiveDbConnections: () => [
    { connId: 'c-src', profileId: 'p-src', name: 'staging-orders-pg', dbType: 'postgres' },
    { connId: 'c-tgt', profileId: 'p-tgt', name: 'prod-orders-pg', dbType: 'postgres' },
  ],
  useActiveDbConnections: () => [
    { connId: 'c-src', profileId: 'p-src', name: 'staging-orders-pg', dbType: 'postgres' },
    { connId: 'c-tgt', profileId: 'p-tgt', name: 'prod-orders-pg', dbType: 'postgres' },
  ],
}))

const schemas: SchemaNamespace[] = [
  {
    name: 'public',
    status: 'loaded',
    tables: [
      { name: 'orders', rows: '120', cols: 4 },
      { name: 'customers', rows: '50', cols: 3 },
      { name: 'order_items', rows: '300', cols: 3 },
    ],
    views: [],
    functions: [],
  },
]

const sampleBatchResult = (overrides?: Partial<BatchCompareResult>): BatchCompareResult => ({
  compareId: 'dcmp_0123456789abcdef0123456789abcdef',
  operationId: 'op_cmp_1',
  sourceConnId: 'c-src',
  sourceSchema: 'public',
  sourceDialect: 'postgres',
  targetConnId: 'c-tgt',
  targetSchema: 'public',
  targetDialect: 'postgres',
  rowBudget: 50000,
  unmatchedIgnoredColumns: [],
  totalInserts: 1,
  totalUpdates: 2,
  totalDeletes: 1,
  anyTruncated: false,
  durationMs: 24,
  tables: [
    {
      tableId: 'orders',
      sourceTable: 'orders',
      targetTable: 'orders',
      keyColumns: ['id'],
      targetKeyColumns: ['id'],
      keyKind: 'primary_key',
      comparedColumns: ['id', 'amount', 'payload'],
      targetColumns: ['id', 'amount', 'payload'],
      ignoredColumns: ['updated_at'],
      unmatchedIgnoredColumns: [],
      sourceRowsRead: 120,
      targetRowsRead: 120,
      sourceTruncated: false,
      targetTruncated: false,
      syncEligible: true,
      truncationReason: null,
      syncIneligibleReason: null,
      insertCount: 1,
      updateCount: 1,
      deleteCount: 1,
      unchangedCount: 117,
      previewRowsTruncated: false,
      error: null,
      rows: [
        {
          id: 'insert:0',
          kind: 'insert',
          keyValues: [904220],
          sourceRow: [904220, 480, '0xdeadbeef'],
          sourceBinaryCols: [2],
          changedColumns: [0, 1, 2],
        },
        {
          id: 'update:0',
          kind: 'update',
          keyValues: [904218],
          sourceRow: [904218, 1320, '0xdeadbeef'],
          targetRow: [904218, 1280, '0xdeadbeef'],
          sourceBinaryCols: [2],
          targetBinaryCols: [],
          changedColumns: [1, 2],
        },
        {
          id: 'delete:0',
          kind: 'delete',
          keyValues: [904200],
          targetRow: [904200, 99, '0x00'],
          targetBinaryCols: [2],
          changedColumns: [0, 1, 2],
        },
      ],
    },
    {
      tableId: 'customers',
      sourceTable: 'customers',
      targetTable: 'customers',
      keyColumns: ['email'],
      targetKeyColumns: ['email'],
      keyKind: 'unique_index',
      comparedColumns: ['email', 'name'],
      targetColumns: ['email', 'name'],
      ignoredColumns: [],
      unmatchedIgnoredColumns: [],
      sourceRowsRead: 50,
      targetRowsRead: 50,
      sourceTruncated: false,
      targetTruncated: false,
      syncEligible: true,
      truncationReason: null,
      syncIneligibleReason: null,
      insertCount: 0,
      updateCount: 1,
      deleteCount: 0,
      unchangedCount: 49,
      previewRowsTruncated: false,
      error: null,
      rows: [
        {
          id: 'update:0',
          kind: 'update',
          keyValues: ['ada@example.com'],
          sourceRow: ['ada@example.com', 'Ada Lovelace'],
          targetRow: ['ada@example.com', 'Ada'],
          changedColumns: [1],
        },
      ],
    },
    {
      tableId: 'order_items',
      sourceTable: 'order_items',
      targetTable: 'order_items',
      keyColumns: ['order_id', 'sku'],
      targetKeyColumns: ['order_id', 'sku'],
      keyKind: 'primary_key',
      comparedColumns: ['order_id', 'sku', 'qty'],
      targetColumns: ['order_id', 'sku', 'qty'],
      ignoredColumns: [],
      unmatchedIgnoredColumns: [],
      sourceRowsRead: 300,
      targetRowsRead: 300,
      sourceTruncated: false,
      targetTruncated: false,
      syncEligible: true,
      truncationReason: null,
      syncIneligibleReason: null,
      insertCount: 0,
      updateCount: 0,
      deleteCount: 0,
      unchangedCount: 300,
      previewRowsTruncated: false,
      error: null,
      rows: [],
    },
  ],
  ...overrides,
})

const view = (connId = 'c-src') => (
  <LanguageProvider>
    <ComparePane connId={connId} engine="postgres" schemas={schemas} />
  </LanguageProvider>
)

beforeEach(async () => {
  vi.clearAllMocks()
  localStorage.clear()
  api.tableStructure.mockResolvedValue({
    columns: [
      { name: 'id', type: 'bigint', nullable: false, default: null, key: 'PK', extra: '', comment: '' },
      { name: 'amount', type: 'numeric', nullable: false, default: null, key: '', extra: '', comment: '' },
      { name: 'payload', type: 'bytea', nullable: true, default: null, key: '', extra: '', comment: '' },
      { name: 'updated_at', type: 'timestamptz', nullable: true, default: null, key: '', extra: '', comment: '' },
    ],
    indexes: [],
    fks: [],
  })
  api.getSchema.mockResolvedValue({ db: 'c-tgt', schemas, defaultNamespace: 'public' })
  api.dataCompareBatch.mockResolvedValue(sampleBatchResult())
  api.buildDataCompareSyncSql.mockResolvedValue({
    compareId: 'dcmp_0123456789abcdef0123456789abcdef',
    targetConnId: 'c-tgt',
    targetSchema: 'public',
    statements: [
      'UPDATE "public"."orders" SET "amount" = 1320, "payload" = decode(\'deadbeef\', \'hex\') WHERE "id" = 904218;',
    ],
    sql: 'UPDATE "public"."orders" SET "amount" = 1320, "payload" = decode(\'deadbeef\', \'hex\') WHERE "id" = 904218;',
    insertCount: 0,
    updateCount: 1,
    deleteCount: 0,
    selectedTables: ['orders'],
  } satisfies DataCompareSyncSqlResult)
  api.applyDataCompareSync.mockResolvedValue({
    compareId: 'dcmp_0123456789abcdef0123456789abcdef',
    operationId: 'op_apply_1',
    targetConnId: 'c-tgt',
    targetSchema: 'public',
    executedStatements: 1,
    affectedRows: 1,
    insertCount: 0,
    updateCount: 1,
    deleteCount: 0,
    selectedTables: ['orders'],
    durationMs: 12,
  } satisfies DataCompareSyncApplyResult)
  api.cancelDbTask.mockResolvedValue(true)
  await i18n.changeLanguage('en')
})

afterEach(() => vi.restoreAllMocks())

it('never renders prototype #btn-cmp-trunc demo switch and supports swapping source/target direction', async () => {
  const { container } = render(view())
  expect(container.querySelector('#btn-cmp-trunc')).toBeNull()
  expect(screen.queryByRole('button', { name: /row limit protection|行上限保护/i })).toBeNull()

  const dir = screen.getByTestId('cmp-dir-label')
  expect(dir).toHaveTextContent('staging-orders-pg')
  expect(dir).toHaveTextContent('prod-orders-pg')
  const before = dir.textContent
  fireEvent.click(screen.getByTestId('cmp-swap-btn'))
  expect(dir.textContent).not.toBe(before)
})

it('runs batch compare, isolates per-table row selection, filters by diff kind, and inspects HEX vs text cells', async () => {
  render(view())
  fireEvent.click(screen.getByTestId('cmp-run-btn'))
  await waitFor(() => expect(api.dataCompareBatch).toHaveBeenCalledTimes(1))

  // Left table list displays all 3 tables with badges
  expect(screen.getByTestId('cmp-table-item:orders')).toBeInTheDocument()
  expect(screen.getByTestId('cmp-table-item:customers')).toBeInTheDocument()
  expect(screen.getByTestId('cmp-table-item:order_items')).toBeInTheDocument()

  // Uncheck one row on `orders`, switch to `customers`, verify `customers` selection stays intact
  const ordersUpdateCb = screen.getByTestId('cmp-row-check:orders:update:0') as HTMLInputElement
  expect(ordersUpdateCb.checked).toBe(true)
  fireEvent.click(ordersUpdateCb)
  expect(ordersUpdateCb.checked).toBe(false)

  // Filter `orders` to only Inserts
  fireEvent.click(screen.getByTestId('cmp-filter-insert'))
  expect(screen.getByTestId('cmp-row-check:orders:insert:0')).toBeInTheDocument()
  expect(screen.queryByTestId('cmp-row-check:orders:delete:0')).not.toBeInTheDocument()
  fireEvent.click(screen.getByTestId('cmp-filter-all'))

  // Inspect binary vs hex-text cell difference on orders update:0
  fireEvent.click(screen.getByTestId('cmp-row-inspect:orders:update:0'))
  const detail = screen.getByRole('region', { name: 'Cell differences' })
  expect(detail).toHaveTextContent('HEX')
  expect(detail).toHaveTextContent('0xdeadbeef')

  // Switch to `customers` table -> its row stays checked independently
  fireEvent.click(screen.getByTestId('cmp-table-item:customers'))
  const custCb = screen.getByTestId('cmp-row-check:customers:update:0') as HTMLInputElement
  expect(custCb.checked).toBe(true)
})

it('shows real backend truncation banner and disables sync when backend returns syncEligible=false', async () => {
  api.dataCompareBatch.mockResolvedValueOnce(
    sampleBatchResult({
      anyTruncated: true,
      tables: [
        {
          ...sampleBatchResult().tables[0],
          sourceTruncated: true,
          syncEligible: false,
          truncationReason: 'Source table orders exceeded row budget (5000 rows)',
        },
      ],
    }),
  )
  const { container } = render(view())
  expect(container.querySelector('#btn-cmp-trunc')).toBeNull()

  fireEvent.click(screen.getByTestId('cmp-run-btn'))
  const banner = await screen.findByTestId('cmp-trunc-banner')
  expect(banner).toHaveTextContent(/5000|truncated|budget/i)
  expect(screen.getByTestId('cmp-sync-btn')).toBeDisabled()
  expect(screen.getByTestId('cmp-export-sql-btn')).toBeDisabled()
  expect(screen.getByTestId('cmp-row-check:orders:insert:0')).toBeDisabled()
})

it('shows unmatched ignored columns alert and passes global ignored columns + field mappings to backend', async () => {
  api.dataCompareBatch.mockResolvedValueOnce(
    sampleBatchResult({
      unmatchedIgnoredColumns: ['ghost_col'],
      tables: [
        {
          ...sampleBatchResult().tables[0],
          unmatchedIgnoredColumns: ['ghost_col'],
        },
      ],
    }),
  )
  render(view())

  // Configure global ignored columns
  fireEvent.click(screen.getByTestId('cmp-ignored-btn'))
  const input = await screen.findByTestId('cmp-global-ignored-input')
  fireEvent.change(input, { target: { value: 'updated_at, ghost_col' } })
  fireEvent.click(screen.getByTestId('cmp-ignored-apply-btn'))

  // Open field mapping modal for `orders`, change a column mapping and ignore a column
  fireEvent.click(screen.getByTestId('cmp-mapping-btn'))
  const modal = await screen.findByTestId('cmp-field-mapping-modal')
  expect(within(modal).getByTestId('cmp-mapping-target-table')).toHaveValue('orders')
  await waitFor(() => expect(within(modal).getByTestId('cmp-ignore-col:updated_at')).toBeInTheDocument())
  fireEvent.click(within(modal).getByTestId('cmp-ignore-col:updated_at'))
  fireEvent.change(within(modal).getByTestId('cmp-map-col:amount'), { target: { value: 'payload' } })
  fireEvent.click(within(modal).getByTestId('cmp-mapping-apply-btn'))

  fireEvent.click(screen.getByTestId('cmp-run-btn'))
  await waitFor(() => expect(api.dataCompareBatch).toHaveBeenCalledTimes(1))
  const [req] = api.dataCompareBatch.mock.calls[0]
  expect(req.ignoredColumns).toEqual(['updated_at', 'ghost_col'])
  const ordersSpec = req.tables.find((tb: { sourceTable: string }) => tb.sourceTable === 'orders')
  expect(ordersSpec.ignoredColumns).toEqual(['updated_at'])
  expect(ordersSpec.columnMappings).toEqual({ amount: 'payload' })

  const warn = await screen.findByTestId('cmp-unmatched-ignored-banner')
  expect(warn).toHaveTextContent('ghost_col')
})

it('exports sync SQL without executing applyDataCompareSync', async () => {
  render(view())
  fireEvent.click(screen.getByTestId('cmp-run-btn'))
  await screen.findByTestId('cmp-table-item:orders')

  fireEvent.click(screen.getByTestId('cmp-export-sql-btn'))
  const modal = await screen.findByTestId('cmp-sql-modal')
  expect(api.buildDataCompareSyncSql).toHaveBeenCalledTimes(1)
  expect(within(modal).getByText(/UPDATE "public"\."orders"/)).toBeInTheDocument()
  expect(api.applyDataCompareSync).not.toHaveBeenCalled()
})

it('previews SQL, confirms sync, executes applyDataCompareSync, tracks DatabaseWorkProvider, and refreshes', async () => {
  let finishApply!: (val: DataCompareSyncApplyResult) => void
  api.applyDataCompareSync.mockImplementationOnce(() => new Promise(resolve => { finishApply = resolve }))

  const ui = render(
    <DatabaseWorkProvider owner={{ ownerId: 'cmp-work', workbenchId: 'wb', profileId: 'p-src' }}>
      {view()}
    </DatabaseWorkProvider>,
  )
  fireEvent.click(screen.getByTestId('cmp-run-btn'))
  await screen.findByTestId('cmp-table-item:orders')
  expect(hasPendingDatabaseWork({ ownerId: 'cmp-work' })).toBe(true)

  fireEvent.click(screen.getByTestId('cmp-sync-btn'))
  const dialog = await screen.findByTestId('cmp-sync-modal')
  expect(api.buildDataCompareSyncSql).toHaveBeenCalledTimes(1)
  expect(api.applyDataCompareSync).not.toHaveBeenCalled()

  fireEvent.click(within(dialog).getByTestId('cmp-confirm-apply-btn'))
  expect(hasBusyDatabaseDraftWork({ ownerId: 'cmp-work' })).toBe(true)
  await waitFor(() => expect(api.applyDataCompareSync).toHaveBeenCalledTimes(1))

  // Refresh compare returns identical 0-diff batch
  api.dataCompareBatch.mockResolvedValueOnce(
    sampleBatchResult({
      totalInserts: 0,
      totalUpdates: 0,
      totalDeletes: 0,
      tables: sampleBatchResult().tables.map(t => ({
        ...t,
        insertCount: 0,
        updateCount: 0,
        deleteCount: 0,
        rows: [],
      })),
    }),
  )
  await act(async () => {
    finishApply({
      compareId: 'dcmp_0123456789abcdef0123456789abcdef',
      operationId: 'op_apply_1',
      targetConnId: 'c-tgt',
      targetSchema: 'public',
      executedStatements: 1,
      affectedRows: 1,
      insertCount: 0,
      updateCount: 1,
      deleteCount: 0,
      selectedTables: ['orders'],
      durationMs: 10,
    })
  })
  await screen.findByText(/1 row\(s\) affected/i)
  expect(hasBusyDatabaseDraftWork({ ownerId: 'cmp-work' })).toBe(false)
  ui.unmount()
  expect(hasPendingDatabaseWork({ ownerId: 'cmp-work' })).toBe(false)
})

it('invalidates open sync modal when source connection changes', async () => {
  const rendered = render(view('c-src'))
  fireEvent.click(screen.getByTestId('cmp-run-btn'))
  await screen.findByTestId('cmp-table-item:orders')

  fireEvent.click(screen.getByTestId('cmp-sync-btn'))
  await screen.findByTestId('cmp-sync-modal')

  rendered.rerender(view('c-tgt'))
  expect(screen.queryByTestId('cmp-sync-modal')).not.toBeInTheDocument()
  expect(api.applyDataCompareSync).not.toHaveBeenCalled()
})

it('keeps custom unverified key comparisons read-only while preserving cell inspection', async () => {
  api.dataCompareBatch.mockResolvedValueOnce(
    sampleBatchResult({
      tables: [
        {
          ...sampleBatchResult().tables[0],
          keyKind: 'custom_unverified',
          syncEligible: false,
          syncIneligibleReason: 'Matching key is not proven unique',
        },
      ],
    }),
  )
  render(view())
  fireEvent.change(screen.getByTestId('cmp-key-mode'), { target: { value: 'custom' } })
  expect(await screen.findByRole('checkbox', { name: 'amount' })).toBeInTheDocument()
  fireEvent.click(screen.getByRole('checkbox', { name: 'amount' }))

  fireEvent.click(screen.getByTestId('cmp-run-btn'))
  await screen.findByText('Matching key is not proven unique')
  expect(screen.getByTestId('cmp-sync-btn')).toBeDisabled()
  expect(screen.getByTestId('cmp-row-check:orders:update:0')).toBeDisabled()

  // Cell inspection still works in read-only mode
  fireEvent.click(screen.getByTestId('cmp-row-inspect:orders:update:0'))
  expect(screen.getByRole('region', { name: 'Cell differences' })).toHaveTextContent('1320')
})

it('saves and loads data compare presets without persisting any secret fields', async () => {
  render(view())
  fireEvent.click(screen.getByTestId('cmp-presets-btn'))
  fireEvent.change(screen.getByTestId('cmp-preset-name-input'), { target: { value: 'Daily orders audit' } })
  fireEvent.click(screen.getByTestId('cmp-preset-save-btn'))

  const raw = localStorage.getItem('catio-data-compare-configs') ?? ''
  expect(raw).toContain('Daily orders audit')
  expect(raw).not.toMatch(/password|secret|passphrase|privateKey|token/i)
})
