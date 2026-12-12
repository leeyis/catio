import { render, screen, fireEvent, waitFor } from '@testing-library/react'
import { describe, it, expect, beforeEach, vi } from 'vitest'
import { LanguageProvider } from '../../state/LanguageContext'
import { DataProvider } from '../../state/DataContext'
import { WriteGuardProvider } from '../dbviews/WriteUnlockModal'
import i18n from '../../i18n'
import { DATA } from '../../services/mockData'
import {
  setActiveDbConnection,
  removeActiveDbConnection,
} from '../../state/dbConnections'
import type {
  SchemaDiffSnapshot,
  SchemaSyncPlan,
  SchemaSyncDeployResult,
} from '../../services/db'

const mocks = vi.hoisted(() => ({
  getSchema: vi.fn(),
  prepareSchemaDiff: vi.fn(),
  buildSchemaSyncPlan: vi.fn(),
  deploySchemaSync: vi.fn(),
  getWriteUnlockState: vi.fn(),
  unlockWrites: vi.fn(),
  lockWrites: vi.fn(),
}))

vi.mock('../../services/db', async (importOriginal) => {
  const mod = await importOriginal<typeof import('../../services/db')>()
  return {
    ...mod,
    getSchema: mocks.getSchema,
    prepareSchemaDiff: mocks.prepareSchemaDiff,
    buildSchemaSyncPlan: mocks.buildSchemaSyncPlan,
    deploySchemaSync: mocks.deploySchemaSync,
    getWriteUnlockState: mocks.getWriteUnlockState,
    unlockWrites: mocks.unlockWrites,
    lockWrites: mocks.lockWrites,
  }
})

import { SchemaDiffPane } from './SchemaDiffPane'
import { computeSideBySideLines, computeWordDiff } from './SideBySideDdlDiff'
import {
  loadSchemaDiffConfigs,
  saveSchemaDiffConfig,
  deleteSchemaDiffConfig,
} from '../../state/schemaDiffConfigs'

const SNAPSHOT_FIXTURE: SchemaDiffSnapshot = {
  diffId: 'sdiff_0123456789abcdef0123456789abcdef',
  sourceConnId: 'conn-src',
  sourceSchema: 'public',
  sourceDialect: 'postgres',
  targetConnId: 'conn-tgt',
  targetSchema: 'public',
  targetDialect: 'postgres',
  targetFingerprint: 'a'.repeat(64),
  objects: [
    {
      id: 'table:orders',
      objectType: 'table',
      schema: 'public',
      name: 'orders',
      sourceName: 'orders',
      targetName: 'orders',
      changeKind: 'modified',
      destructive: true,
      destructiveReasons: ['DROP COLUMN orders.legacy_code'],
      sourceDdl:
        'CREATE TABLE "public"."orders" (\n  "id" bigint NOT NULL,\n  "amount" numeric(14,2) NOT NULL DEFAULT 0.00,\n  "channel_code" varchar(32) DEFAULT \'direct\'\n);',
      targetDdl:
        'CREATE TABLE "public"."orders" (\n  "id" bigint NOT NULL,\n  "amount" numeric(12,2) NOT NULL DEFAULT 0.00,\n  "legacy_code" varchar(16)\n);',
      summary: 'Alter table orders: +1 col, -1 col, ~1 col',
      dependencies: [],
    },
    {
      id: 'index:orders.idx_orders_region',
      objectType: 'index',
      schema: 'public',
      name: 'idx_orders_region',
      parentTable: 'orders',
      sourceName: 'idx_orders_region',
      targetName: 'idx_orders_region',
      changeKind: 'added',
      destructive: false,
      destructiveReasons: [],
      sourceDdl: 'CREATE INDEX "idx_orders_region" ON "public"."orders" ("region", "status");',
      targetDdl: '-- Target schema does not contain this index',
      summary: 'Create index idx_orders_region on orders',
      dependencies: ['table:orders'],
    },
  ],
  summary: { added: 1, removed: 0, modified: 1, total: 2, destructive: 1 },
  impactReport: {
    totalObjects: 2,
    destructiveCount: 1,
    hasDestructive: true,
    items: [
      {
        objectId: 'table:orders',
        objectType: 'table',
        name: 'orders',
        changeKind: 'modified',
        destructive: true,
        reasons: ['DROP COLUMN orders.legacy_code'],
        warnings: [],
      },
      {
        objectId: 'index:orders.idx_orders_region',
        objectType: 'index',
        name: 'idx_orders_region',
        changeKind: 'added',
        destructive: false,
        reasons: [],
        warnings: [],
      },
    ],
  },
  warnings: [],
}

const PLAN_FIXTURE: SchemaSyncPlan = {
  planId: 'splan_fedcba9876543210fedcba9876543210',
  diffId: SNAPSHOT_FIXTURE.diffId,
  orderedStatements: [
    'ALTER TABLE "public"."orders" ADD COLUMN "channel_code" varchar(32) DEFAULT \'direct\';',
    'ALTER TABLE "public"."orders" DROP COLUMN "legacy_code";',
    'CREATE INDEX "idx_orders_region" ON "public"."orders" ("region", "status");',
  ],
  rollbackStatements: [
    'DROP INDEX IF EXISTS "public"."idx_orders_region";',
    'ALTER TABLE "public"."orders" DROP COLUMN "channel_code";',
  ],
  missingRollbackObjects: [
    {
      objectId: 'table:orders',
      objectType: 'table',
      name: 'orders',
      reason: 'DROP COLUMN orders.legacy_code loses existing column data and cannot be losslessly restored',
    },
  ],
  impactReport: SNAPSHOT_FIXTURE.impactReport,
  targetFingerprint: SNAPSHOT_FIXTURE.targetFingerprint,
  transactionalDdl: true,
  warnings: [],
}

const DEPLOY_FIXTURE: SchemaSyncDeployResult = {
  diffId: SNAPSHOT_FIXTURE.diffId,
  planId: PLAN_FIXTURE.planId,
  executedStatements: 3,
  transactionalDdl: true,
  newTargetFingerprint: 'b'.repeat(64),
  warnings: [],
}

const FULL_CAPS = {
  writable: true,
  transactions: true,
  schemas: true,
  sqlConsole: true,
  er: true,
  structureEdit: true,
  views: true,
  functions: true,
  schemaDiff: true,
}

const SCHEMAS = [
  { name: 'public', tables: [{ name: 'orders', rows: '10', cols: 4 }], views: [], functions: [] },
  { name: 'reporting', tables: [], views: [], functions: [] },
]

function renderPane(connOverride?: Partial<typeof DATA.byId['d-orders']>) {
  const conn = { ...DATA.byId['d-orders'], id: 'prof-src', name: 'staging-orders-pg', ...connOverride }
  return render(
    <LanguageProvider>
      <DataProvider>
        <WriteGuardProvider>
          <SchemaDiffPane connId="conn-src" conn={conn} schemas={SCHEMAS} initialSchema="public" />
        </WriteGuardProvider>
      </DataProvider>
    </LanguageProvider>,
  )
}

describe('SideBySideDdlDiff & schemaDiffConfigs pure units', () => {
  beforeEach(() => {
    localStorage.clear()
  })

  it('computes word-level diff highlights for modified DDL lines', () => {
    const { sourceSpans, targetSpans } = computeWordDiff(
      '  "amount" numeric(14,2) NOT NULL DEFAULT 0.00,',
      '  "amount" numeric(12,2) NOT NULL DEFAULT 0.00,',
    )
    expect(sourceSpans.some(s => s.changed && s.text.includes('14'))).toBe(true)
    expect(targetSpans.some(s => s.changed && s.text.includes('12'))).toBe(true)

    const rows = computeSideBySideLines(
      SNAPSHOT_FIXTURE.objects[0].sourceDdl,
      SNAPSHOT_FIXTURE.objects[0].targetDdl,
    )
    expect(rows.some(r => r.kind === 'modified')).toBe(true)
    expect(rows.some(r => r.kind === 'equal')).toBe(true)
  })

  it('persists schema diff configs without any credential or secret fields', () => {
    const saved = saveSchemaDiffConfig({
      id: 'cfg-1',
      name: 'Staging -> Prod',
      sourceProfileId: 'prof-src',
      sourceSchema: 'public',
      targetProfileId: 'prof-tgt',
      targetSchema: 'public',
      tableFilterRegex: '^orders',
      tableMappings: { orders_v2: 'orders' },
      ignoreComments: true,
      ignoreAutoIncrement: true,
      ignoreColumnOrder: false,
      ignoreCase: false,
      includeViews: true,
      includeTriggers: true,
      includeSequences: true,
      includeFunctions: false,
      // @ts-expect-error verify secret fields are stripped if passed dynamically
      secret: 'SUPER_SECRET_PASSWORD',
      password: 'ANOTHER_SECRET_PASSWORD',
    })
    expect(saved.id).toBe('cfg-1')
    const raw = localStorage.getItem('catio-schema-diff-configs') ?? ''
    expect(raw).not.toContain('SUPER_SECRET_PASSWORD')
    expect(raw).not.toContain('ANOTHER_SECRET_PASSWORD')
    expect(loadSchemaDiffConfigs()).toHaveLength(1)
    deleteSchemaDiffConfig('cfg-1')
    expect(loadSchemaDiffConfigs()).toHaveLength(0)
  })
})

describe('SchemaDiffPane 3-step workflow', () => {
  beforeEach(async () => {
    localStorage.clear()
    await i18n.changeLanguage('zh')
    mocks.getSchema.mockReset()
    mocks.prepareSchemaDiff.mockReset()
    mocks.buildSchemaSyncPlan.mockReset()
    mocks.deploySchemaSync.mockReset()
    mocks.getWriteUnlockState.mockReset()
    mocks.unlockWrites.mockReset()
    mocks.lockWrites.mockReset()

    removeActiveDbConnection('conn-src')
    removeActiveDbConnection('conn-tgt')
    setActiveDbConnection(
      { connId: 'conn-src', version: 'PG 16', capabilities: FULL_CAPS },
      { id: 'prof-src', name: 'staging-orders-pg', dbType: 'postgres' },
    )
    setActiveDbConnection(
      { connId: 'conn-tgt', version: 'PG 16', capabilities: FULL_CAPS },
      { id: 'prof-tgt', name: 'prod-orders-pg', dbType: 'postgres' },
    )

    mocks.getSchema.mockResolvedValue({ db: 'prod', defaultNamespace: 'public', schemas: SCHEMAS })
    mocks.prepareSchemaDiff.mockResolvedValue(SNAPSHOT_FIXTURE)
    mocks.buildSchemaSyncPlan.mockResolvedValue(PLAN_FIXTURE)
    mocks.deploySchemaSync.mockResolvedValue(DEPLOY_FIXTURE)
    mocks.getWriteUnlockState.mockResolvedValue({
      readOnly: false,
      isProduction: false,
      unlocked: false,
      remainingSecs: 0,
      expiresAtUnixMs: null,
      reason: null,
    })
  })

  it('walks 3 steps, separates click-preview from checkbox, updates destructive banner live, and shows sync/rollback + missingRollbackObjects', async () => {
    renderPane()

    // Step 1: swap direction updates label cleanly
    expect(screen.getByTestId('diff-dir-label').textContent).toContain('staging-orders-pg/public')
    fireEvent.click(screen.getByTestId('diff-swap-btn'))
    expect(screen.getByTestId('diff-dir-label').textContent).toContain('prod-orders-pg/public → staging-orders-pg/public')
    fireEvent.click(screen.getByTestId('diff-swap-btn'))

    // Start compare -> Step 2
    fireEvent.click(screen.getByTestId('diff-next-btn'))
    await waitFor(() => expect(mocks.prepareSchemaDiff).toHaveBeenCalledTimes(1))

    // Destructive risk banner visible because `table:orders` is checked by default
    expect(await screen.findByTestId('diff-risk-banner')).toHaveTextContent('DROP COLUMN orders.legacy_code')
    expect(screen.getByTestId('diff-next-btn')).toHaveTextContent('生成计划 (2)')

    // Clicking the row for idx_orders_region previews its DDL WITHOUT unchecking it
    fireEvent.click(screen.getByTestId('diff-obj-row:index:orders.idx_orders_region'))
    expect(screen.getByTestId('diff-pane-source')).toHaveTextContent('idx_orders_region')
    expect(screen.getByTestId('diff-obj-check:index:orders.idx_orders_region')).toBeChecked()

    // Unchecking the destructive `table:orders` IMMEDIATELY hides the risk banner while keeping active preview!
    fireEvent.click(screen.getByTestId('diff-obj-check:table:orders'))
    expect(screen.queryByTestId('diff-risk-banner')).toBeNull()
    expect(screen.getByTestId('diff-next-btn')).toHaveTextContent('生成计划 (1)')
    expect(screen.getByTestId('diff-pane-source')).toHaveTextContent('idx_orders_region')

    // Re-check `table:orders` so risk banner returns, then build plan -> Step 3
    fireEvent.click(screen.getByTestId('diff-obj-check:table:orders'))
    expect(screen.getByTestId('diff-risk-banner')).toBeInTheDocument()
    fireEvent.click(screen.getByTestId('diff-next-btn'))
    await waitFor(() => expect(mocks.buildSchemaSyncPlan).toHaveBeenCalledTimes(1))

    // Step 3: shows missingRollbackObjects warning bar + Sync / Rollback dual tabs
    expect(await screen.findByTestId('diff-missing-rollback-banner')).toHaveTextContent('orders')
    expect(screen.getByTestId('diff-script-preview')).toHaveTextContent('ADD COLUMN "channel_code"')

    // Switch to Rollback tab
    fireEvent.click(screen.getByTestId('diff-tab-rollback'))
    expect(screen.getByTestId('diff-script-preview')).toHaveTextContent('DROP INDEX IF EXISTS')

    // Deploy calls tamper-proof deploySchemaSync(diffId, planId, targetFingerprint) with NO client SQL!
    fireEvent.click(screen.getByTestId('diff-next-btn'))
    await waitFor(() =>
      expect(mocks.deploySchemaSync).toHaveBeenCalledWith(
        SNAPSHOT_FIXTURE.diffId,
        PLAN_FIXTURE.planId,
        PLAN_FIXTURE.targetFingerprint,
      ),
    )
    expect(await screen.findByTestId('diff-deploy-receipt')).toBeInTheDocument()
  })

  it('surfaces FingerprintMismatch TOCTOU error with re-compare recovery action', async () => {
    mocks.deploySchemaSync.mockRejectedValueOnce({
      kind: 'FingerprintMismatch',
      message: 'fingerprint mismatch: expected aaa, got bbb',
      details: { expected: 'aaa', actual: 'bbb' },
    })
    renderPane()
    fireEvent.click(screen.getByTestId('diff-next-btn'))
    await screen.findByTestId('diff-risk-banner')
    fireEvent.click(screen.getByTestId('diff-next-btn'))
    await screen.findByTestId('diff-script-preview')
    fireEvent.click(screen.getByTestId('diff-next-btn'))

    const driftBanner = await screen.findByTestId('diff-fingerprint-error')
    expect(driftBanner).toHaveTextContent(/指纹|fingerprint/i)
  })

  it('guards deploy through useWriteGuard high-risk unlock modal when target is read-only', async () => {
    mocks.getWriteUnlockState.mockResolvedValue({
      readOnly: true,
      isProduction: true,
      unlocked: false,
      remainingSecs: 0,
      expiresAtUnixMs: null,
      reason: null,
    })
    renderPane({ readOnly: true, prod: true })
    // Switch target to conn-src (which inherits conn.readOnly=true) so WriteGuard opens modal
    fireEvent.change(screen.getByTestId('diff-tgt-conn'), { target: { value: 'conn-src' } })
    fireEvent.click(screen.getByTestId('diff-next-btn'))
    await screen.findByTestId('diff-risk-banner')
    fireEvent.click(screen.getByTestId('diff-next-btn'))
    await screen.findByTestId('diff-script-preview')
    fireEvent.click(screen.getByTestId('diff-next-btn'))

    // Unlock modal should appear and deploySchemaSync MUST NOT be called yet
    expect(await screen.findByTestId('modal-unlock')).toBeInTheDocument()
    expect(mocks.deploySchemaSync).not.toHaveBeenCalled()
  })
})

describe('DbWorkbench Schema Diff integration & <1280px cooperative Explorer collapse', () => {
  beforeEach(async () => {
    localStorage.clear()
    await i18n.changeLanguage('zh')
    mocks.getSchema.mockReset()
    mocks.getSchema.mockResolvedValue({ db: 'conn', defaultNamespace: 'public', schemas: SCHEMAS })
    mocks.getWriteUnlockState.mockResolvedValue({
      readOnly: false,
      isProduction: false,
      unlocked: false,
      remainingSecs: 0,
      expiresAtUnixMs: null,
      reason: null,
    })
    removeActiveDbConnection('conn-src')
    setActiveDbConnection(
      { connId: 'conn-src', version: 'PG 16', capabilities: FULL_CAPS },
      { id: DATA.byId['d-orders'].id, name: 'staging-orders-pg', dbType: 'postgres' },
    )
  })

  it('opens Schema Diff from schema menu and auto-collapses Explorer below 1280px with memory restore', async () => {
    const origWidth = window.innerWidth
    Object.defineProperty(window, 'innerWidth', { writable: true, configurable: true, value: 1180 })
    try {
      const { DbWorkbench } = await import('./DbWorkbench')
      render(
        <LanguageProvider>
          <DataProvider>
            <WriteGuardProvider>
              <DbWorkbench conn={DATA.byId['d-orders']} />
            </WriteGuardProvider>
          </DataProvider>
        </LanguageProvider>,
      )

      // Initially Explorer is expanded even at 1180px (no schema_diff tab active)
      const schemaNode = await screen.findByTestId('schema-node:public')
      expect(screen.queryByTestId('wb-expand-sidebar')).toBeNull()

      // Open a SQL tab first so we can switch back to test memory restore
      fireEvent.click(screen.getByTestId('wb-new-query'))
      await screen.findByTestId('wbtab-sql:1')

      // Open Schema Diff via schema context menu
      fireEvent.contextMenu(schemaNode)
      fireEvent.click(screen.getByTestId('wb-schema-diff'))
      expect(await screen.findByTestId('wbtab-schema_diff')).toBeInTheDocument()
      expect(screen.getByTestId('schema-diff-pane')).toBeInTheDocument()

      // Under <1280px, Explorer cooperatively collapses to the 36px narrow rail!
      expect(await screen.findByTestId('wb-expand-sidebar')).toBeInTheDocument()

      // Switching back to SQL tab restores Explorer automatically (remembered sidebarCollapsed=false)!
      fireEvent.click(screen.getByTestId('wbtab-sql:1'))
      await waitFor(() => expect(screen.queryByTestId('wb-expand-sidebar')).toBeNull())
      expect(screen.getByTestId('schema-node:public')).toBeInTheDocument()

      // Switching back to Schema Diff collapses again; manual expand overrides cleanly!
      fireEvent.click(screen.getByTestId('wbtab-schema_diff'))
      const expandBtn = await screen.findByTestId('wb-expand-sidebar')
      fireEvent.click(expandBtn)
      await waitFor(() => expect(screen.queryByTestId('wb-expand-sidebar')).toBeNull())
    } finally {
      Object.defineProperty(window, 'innerWidth', { writable: true, configurable: true, value: origWidth })
    }
  })
})
