import { describe, it, expect, vi, beforeEach } from 'vitest'
import { act, render, screen, fireEvent, waitFor } from '@testing-library/react'
import { LanguageProvider } from '../../state/LanguageContext'
import { DataProvider } from '../../state/DataContext'
import { WriteGuardProvider } from '../dbviews/WriteUnlockModal'
import { DatabaseWorkProvider } from '../../state/databaseDraftWork'
import { resetDataJobsStore, pushTaskProgressEvent } from '../../state/dataJobs'
import {
  setActiveDbConnection,
  removeActiveDbConnection,
  type ActiveDbConnection,
} from '../../state/dbConnections'
import { DATA } from '../../services/mockData'
import i18n from '../../i18n'
import { TransferPane } from './TransferPane'

const planTransferMock = vi.fn()
const startTransferMock = vi.fn()
const cancelDbTaskMock = vi.fn()
const getSchemaMock = vi.fn()
const unlockWritesMock = vi.fn()
const getWriteUnlockStateMock = vi.fn()

vi.mock('../../services/db', async original => ({
  ...(await original<typeof import('../../services/db')>()),
  planTransfer: (...a: unknown[]) => planTransferMock(...a),
  startTransfer: (...a: unknown[]) => startTransferMock(...a),
  cancelDbTask: (...a: unknown[]) => cancelDbTaskMock(...a),
  getSchema: (...a: unknown[]) => getSchemaMock(...a),
  unlockWrites: (...a: unknown[]) => unlockWritesMock(...a),
  getWriteUnlockState: (...a: unknown[]) => getWriteUnlockStateMock(...a),
}))

const CAPS = {
  querySessions: true,
  writable: true,
  transactions: true,
  schemas: true,
  sqlConsole: true,
  er: true,
  structureEdit: true,
  views: true,
  functions: true,
  structureTransfer: true,
}

const SRC_CONN: ActiveDbConnection = {
  connId: 'conn-pg',
  profileId: 'd-orders',
  dbType: 'postgres',
  name: 'prod-orders-pg',
  capabilities: CAPS,
}

const TGT_CONN: ActiveDbConnection = {
  connId: 'conn-mysql',
  profileId: 'd-report',
  dbType: 'mysql',
  name: 'prod-report-mysql',
  capabilities: CAPS,
}

const SCHEMAS = [
  {
    name: 'public',
    tables: [
      { name: 'customers', rows: '24,180', cols: 4 },
      { name: 'orders', rows: '128,420', cols: 6 },
    ],
    views: [{ name: 'v_daily_revenue' }],
    functions: [],
  },
]

const PLAN_RESPONSE = {
  planId: 'tplan_0123456789abcdef0123456789abcdef',
  sourceConnId: 'conn-pg',
  sourceSchema: 'public',
  sourceDialect: 'postgres',
  targetConnId: 'conn-mysql',
  targetSchema: 'bi_dw',
  targetDialect: 'mysql',
  mode: 'append' as const,
  caseConversion: 'keep' as const,
  sameInstanceFastPath: false,
  orderedObjects: [
    {
      order: 1,
      sourceName: 'customers',
      targetName: 'customers',
      kind: 'table' as const,
      strategy: 'structureAndData' as const,
      columnMappings: [{ sourceColumn: 'id', targetColumn: 'id' }],
      upsertKeys: [],
      estimatedRows: 24180,
      typeMappingSummary: 'BIGSERIAL → BIGINT AUTO_INCREMENT',
      needsReview: false,
      reviewReasons: [],
      targetExists: false,
      ddlStatements: ['CREATE TABLE `bi_dw`.`customers` (`id` BIGINT AUTO_INCREMENT NOT NULL, PRIMARY KEY (`id`));'],
      indexStatements: [],
      sameInstanceFastPath: false,
    },
    {
      order: 2,
      sourceName: 'orders',
      targetName: 'orders',
      kind: 'table' as const,
      strategy: 'structureAndData' as const,
      whereClause: "created_at >= '2026-01-01'",
      columnMappings: [{ sourceColumn: 'id', targetColumn: 'id' }],
      upsertKeys: [],
      estimatedRows: 128420,
      typeMappingSummary: 'TIMESTAMPTZ → DATETIME(6), JSONB → JSON',
      needsReview: false,
      reviewReasons: [],
      targetExists: false,
      ddlStatements: ['CREATE TABLE `bi_dw`.`orders` (`id` BIGINT NOT NULL);'],
      indexStatements: [],
      sameInstanceFastPath: false,
    },
    {
      order: 3,
      sourceName: 'v_daily_revenue',
      targetName: 'v_daily_revenue',
      kind: 'view' as const,
      strategy: 'structureOnly' as const,
      columnMappings: [],
      upsertKeys: [],
      typeMappingSummary: 'View DDL (cross-engine)',
      needsReview: true,
      reviewReasons: ['View SQL requires manual cross-dialect review'],
      targetExists: false,
      ddlStatements: ['CREATE OR REPLACE VIEW `bi_dw`.`v_daily_revenue` AS SELECT 1;'],
      indexStatements: [],
      sameInstanceFastPath: false,
    },
  ],
  typeMappings: [],
  ddlPreview: [
    {
      sourceName: 'v_daily_revenue',
      targetName: 'v_daily_revenue',
      objectKind: 'view' as const,
      strategy: 'structureOnly' as const,
      ddlStatements: ['CREATE OR REPLACE VIEW `bi_dw`.`v_daily_revenue` AS SELECT 1;'],
      needsReview: true,
      reviewReasons: ['View SQL requires manual cross-dialect review'],
    },
  ],
  warnings: [],
  targetFingerprint: 'fp_target_abc123',
}

function renderPane(extra: Partial<React.ComponentProps<typeof TransferPane>> = {}) {
  return render(
    <LanguageProvider>
      <DataProvider>
        <WriteGuardProvider>
          <DatabaseWorkProvider owner={{ ownerId: 'wb:transfer', workbenchId: 'wb', profileId: 'd-orders' }}>
            <TransferPane
              connId="conn-pg"
              conn={DATA.byId['d-orders']}
              schemas={SCHEMAS}
              initialSourceSchema="public"
              {...extra}
            />
          </DatabaseWorkProvider>
        </WriteGuardProvider>
      </DataProvider>
    </LanguageProvider>,
  )
}

describe('TransferPane 3-step multi-object migration wizard', () => {
  beforeEach(async () => {
    localStorage.clear()
    resetDataJobsStore()
    await i18n.changeLanguage('en')
    removeActiveDbConnection(SRC_CONN.connId)
    removeActiveDbConnection(TGT_CONN.connId)
    setActiveDbConnection(
      { connId: SRC_CONN.connId, version: 'PostgreSQL 16.2', capabilities: CAPS },
      { id: SRC_CONN.profileId, name: SRC_CONN.name, dbType: 'postgres' },
    )
    setActiveDbConnection(
      { connId: TGT_CONN.connId, version: 'MySQL 8.0', capabilities: CAPS },
      { id: TGT_CONN.profileId, name: TGT_CONN.name, dbType: 'mysql' },
    )
    planTransferMock.mockReset().mockResolvedValue(PLAN_RESPONSE)
    startTransferMock.mockReset().mockResolvedValue({
      operationId: 'op_transfer_1',
      planId: PLAN_RESPONSE.planId,
      status: 'done',
      objectsCompleted: 3,
      totalObjects: 3,
      rowsTransferred: 152600,
      usedSameInstanceFastPath: false,
      perObject: [],
      durationMs: 420,
      warnings: [],
    })
    cancelDbTaskMock.mockReset().mockResolvedValue(true)
    getSchemaMock.mockReset().mockResolvedValue({
      defaultNamespace: 'bi_dw',
      schemas: [{ name: 'bi_dw', tables: [{ name: 'existing_tbl' }], views: [], functions: [] }],
    })
    getWriteUnlockStateMock.mockReset().mockResolvedValue({
      connId: 'conn-mysql',
      readOnly: false,
      isProduction: false,
      unlocked: false,
      remainingSecs: 0,
      expiresAtUnixMs: null,
      reason: null,
      auditId: null,
    })
    unlockWritesMock.mockReset().mockResolvedValue({
      connId: 'conn-mysql',
      readOnly: true,
      isProduction: true,
      unlocked: true,
      remainingSecs: 900,
      expiresAtUnixMs: Date.now() + 900_000,
      reason: 'migration',
      auditId: 'aud-1',
    })
  })

  it('navigates 3 steps, preserves per-table WHERE filter, opens DDL review modal, and enforces exact overwrite confirmation', async () => {
    renderPane()
    await waitFor(() => expect(screen.getByTestId('transfer-pane')).toBeInTheDocument())

    // Step 1 -> Step 2 via planTransfer
    fireEvent.click(screen.getByTestId('transfer-step1-next'))
    await waitFor(() => expect(planTransferMock).toHaveBeenCalledTimes(1))

    // Step 2: Open WHERE modal for `orders`, edit filter, save -> persists across step switches
    fireEvent.click(await screen.findByTestId('transfer-where-btn-orders'))
    const whereInput = await screen.findByTestId('transfer-where-input')
    fireEvent.change(whereInput, { target: { value: "status = 'paid'" } })
    fireEvent.click(screen.getByTestId('transfer-where-save'))
    await waitFor(() => expect(planTransferMock).toHaveBeenCalledTimes(2))
    expect(planTransferMock.mock.calls[1][0].tableFilters.orders).toBe("status = 'paid'")

    // Click `Needs review` badge on v_daily_revenue -> opens DDL review modal
    fireEvent.click(screen.getByTestId('transfer-review-ddl-v_daily_revenue'))
    expect(await screen.findByTestId('transfer-ddl-review-modal')).toHaveTextContent('CREATE OR REPLACE VIEW')
    fireEvent.click(screen.getByTestId('transfer-ddl-confirm'))
    await waitFor(() => expect(screen.queryByTestId('transfer-ddl-review-modal')).not.toBeInTheDocument())

    // Switch back to Step 1 and forward to Step 2 -> WHERE filter still preserved!
    fireEvent.click(screen.getByTestId('transfer-step-1'))
    fireEvent.click(screen.getByTestId('transfer-step-2'))
    fireEvent.click(screen.getByTestId('transfer-where-btn-orders'))
    expect(screen.getByTestId('transfer-where-input')).toHaveValue("status = 'paid'")
    fireEvent.click(screen.getByTestId('transfer-where-cancel'))

    // Step 2 -> Step 3: Select Overwrite mode -> must require exact target schema/table confirmation
    fireEvent.click(screen.getByTestId('transfer-step-3'))
    fireEvent.click(screen.getByTestId('transfer-mode-overwrite'))
    const execBtn = screen.getByTestId('transfer-execute-btn')
    expect(execBtn).toBeDisabled()
    fireEvent.change(screen.getByTestId('transfer-overwrite-confirm'), { target: { value: 'bi_dw ' } })
    expect(execBtn).toBeDisabled()
    fireEvent.change(screen.getByTestId('transfer-overwrite-confirm'), { target: { value: 'bi_dw' } })
    expect(execBtn).toBeEnabled()

    fireEvent.click(execBtn)
    await waitFor(() => expect(startTransferMock).toHaveBeenCalledTimes(1))
    expect(startTransferMock.mock.calls[0][0]).toBe(PLAN_RESPONSE.planId)
    expect(startTransferMock.mock.calls[0][1]).toBe(PLAN_RESPONSE.targetFingerprint)
  })

  it('triggers top-level WriteUnlockModal when target connection is read-only protected', async () => {
    getWriteUnlockStateMock.mockResolvedValue({
      connId: 'conn-mysql',
      readOnly: true,
      isProduction: true,
      unlocked: false,
      remainingSecs: 0,
      expiresAtUnixMs: null,
      reason: null,
      auditId: null,
    })
    startTransferMock.mockRejectedValueOnce({ kind: 'ReadOnlyBlocked', message: 'write blocked' })

    renderPane()
    fireEvent.click(screen.getByTestId('transfer-step1-next'))
    await waitFor(() => expect(planTransferMock).toHaveBeenCalledTimes(1))
    fireEvent.click(screen.getByTestId('transfer-step-3'))
    fireEvent.click(screen.getByTestId('transfer-execute-btn'))

    // Top-level #modal-unlock appears without destroying TransferPane!
    expect(await screen.findByTestId('modal-unlock')).toBeInTheDocument()
    expect(screen.getByTestId('transfer-pane')).toBeInTheDocument()
  })

  it('saves and reloads tasks in TransferTaskTree and allows cancelling active transfer', async () => {
    let resolveTransfer!: (v: unknown) => void
    startTransferMock.mockImplementation(() => new Promise(r => { resolveTransfer = r }))

    renderPane()
    // Save current task to left tree
    fireEvent.click(screen.getByTestId('transfer-save-task-btn'))
    const nameIn = await screen.findByTestId('transfer-save-name-input')
    fireEvent.change(nameIn, { target: { value: 'Daily PG to MySQL' } })
    fireEvent.click(screen.getByTestId('transfer-save-confirm-btn'))
    expect(await screen.findByText('Daily PG to MySQL')).toBeInTheDocument()

    // Proceed to Step 3 and start transfer, then click Cancel -> calls cancelDbTask
    fireEvent.click(screen.getByTestId('transfer-step1-next'))
    await waitFor(() => expect(planTransferMock).toHaveBeenCalled())
    fireEvent.click(screen.getByTestId('transfer-step-3'))
    fireEvent.click(screen.getByTestId('transfer-execute-btn'))
    await waitFor(() => expect(startTransferMock).toHaveBeenCalledTimes(1))
    const opId = startTransferMock.mock.calls[0][2] as string
    act(() => {
      pushTaskProgressEvent({
        operationId: opId,
        kind: 'transfer',
        status: 'running',
        title: 'Transfer',
        processedRows: 500,
        totalRows: 1000,
        updatedAt: Date.now(),
      })
    })
    fireEvent.click(await screen.findByTestId('transfer-cancel-btn'))
    await waitFor(() => expect(cancelDbTaskMock).toHaveBeenCalledWith(opId))
    resolveTransfer({
      operationId: opId,
      planId: PLAN_RESPONSE.planId,
      status: 'cancelled',
      objectsCompleted: 0,
      totalObjects: 3,
      rowsTransferred: 500,
      usedSameInstanceFastPath: false,
      perObject: [],
      durationMs: 100,
      warnings: [],
    })
  })

  it('surfaces FingerprintMismatch drift banner and hides upsert on ClickHouse targets', async () => {
    startTransferMock.mockRejectedValueOnce({ kind: 'FingerprintMismatch', message: 'target schema changed' })
    setActiveDbConnection(
      { connId: 'conn-ch', capabilities: { sql: true, schema: true, tables: true, explain: false, transactions: false, cancel: false } } as never,
      { id: 'prof-ch', name: 'analytics-ch', dbType: 'clickhouse' },
    )

    renderPane()
    fireEvent.click(screen.getByTestId('transfer-step1-next'))
    await waitFor(() => expect(planTransferMock).toHaveBeenCalledTimes(1))
    fireEvent.click(screen.getByTestId('transfer-step-3'))
    fireEvent.click(screen.getByTestId('transfer-execute-btn'))
    expect(await screen.findByTestId('transfer-drift-banner')).toBeInTheDocument()

    // Switch target to ClickHouse -> upsert option is hidden
    fireEvent.click(screen.getByTestId('transfer-step-1'))
    fireEvent.change(screen.getByLabelText('transfer-target-conn'), { target: { value: 'conn-ch' } })
    fireEvent.click(screen.getByTestId('transfer-step1-next'))
    await waitFor(() => expect(planTransferMock).toHaveBeenCalledTimes(2))
    fireEvent.click(screen.getByTestId('transfer-step-3'))
    expect(screen.queryByTestId('transfer-mode-upsert')).toBeNull()
    removeActiveDbConnection('conn-ch')
  })
})
