/* Batch multi-table streaming Data Compare workbench pane (WU-12, aligned with #docpane-compare).
 *
 * Security & Integrity Invariants:
 * - Row diffing, keyset streaming, ignored columns, and SQL generation run on the backend via
 *   `dataCompareBatch`, `buildDataCompareSyncSql`, and `applyDataCompareSync`.
 * - Truncation lock is driven STRICTLY by real backend `sourceTruncated || targetTruncated`
 *   (`syncEligible === false`). Prototype demo switch `#btn-cmp-trunc` is NEVER present.
 * - Preserves §0.2B #9: connection/schema selectors, `CompareKeyPicker`, direction swap,
 *   global/per-table ignored columns, field mapping modal, diff kind filter, export-only SQL,
 *   and preview-confirm sync via `useWriteGuard()`. */
import { useEffect, useLayoutEffect, useMemo, useRef, useState } from 'react'
import { useTranslation } from 'react-i18next'
import { Icon } from '../Icon'
import { useCopyFeedback } from '../useCopyFeedback'
import { useWriteGuard } from '../dbviews/WriteUnlockModal'
import { CompareKeyPicker } from './CompareKeyPicker'
import { CompareFieldMappingModal } from './CompareFieldMappingModal'
import {
  applyDataCompareSync,
  buildDataCompareSyncSql,
  cancelDbTask,
  dataCompareBatch,
  dbErrMsg,
  getSchema,
  preferredNamespace,
  type BatchCompareResult,
  type BatchCompareTableSpec,
  type DataCompareSyncSelection,
  type DataCompareSyncSqlResult,
  type RowDiffItem,
  type RowDiffKind,
  type TableCompareSummary,
} from '../../services/db'
import { listActiveDbConnections } from '../../state/dbConnections'
import { useData } from '../../state/DataContext'
import { useReportDatabaseWork } from '../../state/databaseDraftWork'
import { createClientOperationId } from '../../state/dataJobs'
import {
  deleteDataCompareConfig,
  loadDataCompareConfigs,
  saveDataCompareConfig,
  type DataCompareConfig,
} from '../../state/dataCompareConfigs'
import type { SchemaNamespace } from '../../services/types'

export interface ComparePaneProps {
  /** Source connection (the active DB workbench connection). */
  connId: string
  engine?: string
  /** Source schemas/tables. */
  schemas: SchemaNamespace[]
}

const PAGE_SIZE = 50
const BUDGET_OPTIONS = [5_000, 20_000, 50_000, 100_000]

function formatCellPreview(value: unknown, isBinary = false): string {
  if (value === null || value === undefined) return 'NULL'
  if (isBinary) return `${String(value)} [HEX]`
  if (typeof value === 'string') return value.length > 64 ? `${value.slice(0, 61)}…` : value
  if (typeof value === 'object') {
    try {
      const s = JSON.stringify(value)
      return s.length > 64 ? `${s.slice(0, 61)}…` : s
    } catch {
      return String(value)
    }
  }
  return String(value)
}

function formatCellDetail(value: unknown): string {
  if (value === null || value === undefined) return 'NULL'
  if (typeof value === 'string') return JSON.stringify(value)
  if (typeof value === 'object') {
    try {
      return JSON.stringify(value, null, 2)
    } catch {
      return String(value)
    }
  }
  return String(value)
}

function formatKeyBadge(summary: TableCompareSummary): string {
  if (!summary.keyColumns.length) return summary.error ? '—' : 'NO KEY'
  const cols = summary.keyColumns.join(', ')
  if (summary.keyKind === 'primary_key') return `PK (${cols})`
  if (summary.keyKind === 'unique_index') return `UQ (${cols})`
  return `KEY (${cols})`
}

function downloadSqlFile(filename: string, content: string) {
  try {
    const blob = new Blob([content], { type: 'application/sql;charset=utf-8' })
    const url = URL.createObjectURL(blob)
    const a = document.createElement('a')
    a.href = url
    a.download = filename
    document.body.appendChild(a)
    a.click()
    a.remove()
    setTimeout(() => URL.revokeObjectURL(url), 1000)
  } catch {
    /* ignore in jsdom */
  }
}

export function ComparePane({ connId, engine, schemas }: ComparePaneProps) {
  const { t } = useTranslation()
  const D = useData()
  const guard = useWriteGuard()
  const actives = listActiveDbConnections()

  const connOptions = useMemo(() => {
    const map = new Map<string, { connId: string; profileId: string; name: string; dbType: string }>()
    for (const c of actives) {
      map.set(c.connId, { connId: c.connId, profileId: c.profileId, name: c.name, dbType: c.dbType })
    }
    if (connId && !map.has(connId)) {
      map.set(connId, { connId, profileId: connId, name: connId, dbType: engine ?? 'postgres' })
    }
    return [...map.values()]
  }, [actives, connId, engine])

  const defaultTargetConnId = useMemo(() => {
    const other = connOptions.find(c => c.connId !== connId)
    return other?.connId ?? connId
  }, [connOptions, connId])

  const [srcConnId, setSrcConnId] = useState(connId)
  const [srcNamespaces, setSrcNamespaces] = useState<SchemaNamespace[]>(schemas)
  const [srcSchema, setSrcSchema] = useState(preferredNamespace(schemas.map(s => s.name)))
  const [tgtConnId, setTgtConnId] = useState(defaultTargetConnId)
  const [tgtNamespaces, setTgtNamespaces] = useState<SchemaNamespace[]>(schemas)
  const [tgtSchema, setTgtSchema] = useState(preferredNamespace(schemas.map(s => s.name)))
  const [srcMetaError, setSrcMetaError] = useState<string | null>(null)
  const [tgtMetaError, setTgtMetaError] = useState<string | null>(null)

  const [selectedTables, setSelectedTables] = useState<Set<string>>(() => {
    const initTables = (schemas.find(s => s.name === preferredNamespace(schemas.map(x => x.name)))?.tables ?? []).map(tb => tb.name)
    return new Set(initTables)
  })
  const [activeTableName, setActiveTableName] = useState<string>(() => {
    const initTables = schemas.find(s => s.name === preferredNamespace(schemas.map(x => x.name)))?.tables ?? []
    return initTables[0]?.name ?? ''
  })

  // Matching keys (global mode + per-table custom key columns)
  const [keyMode, setKeyMode] = useState<'primary' | 'custom'>('primary')
  const [customKeysByTable, setCustomKeysByTable] = useState<Record<string, string[]>>({})
  // Ignored columns & field mappings
  const [globalIgnoredColumns, setGlobalIgnoredColumns] = useState<string[]>([])
  const [tableIgnoredColumns, setTableIgnoredColumns] = useState<Record<string, string[]>>({})
  const [tableMappings, setTableMappings] = useState<Record<string, string>>({})
  const [columnMappings, setColumnMappings] = useState<Record<string, Record<string, string>>>({})
  const [rowBudget, setRowBudget] = useState<number>(50_000)

  // Modals / Popovers
  const [ignoredModalOpen, setIgnoredModalOpen] = useState(false)
  const [ignoredDraft, setIgnoredDraft] = useState('')
  const [mappingModalTable, setMappingModalTable] = useState<string | null>(null)
  const [presetsOpen, setPresetsOpen] = useState(false)
  const [presetName, setPresetName] = useState('')
  const [savedConfigs, setSavedConfigs] = useState<DataCompareConfig[]>(() => loadDataCompareConfigs())
  const [presetNotice, setPresetNotice] = useState<string | null>(null)

  // Compare & Sync state
  const operation = useRef(0)
  const activeOpIdRef = useRef<string | null>(null)
  const writeLock = useRef(false)
  const [busy, setBusy] = useState(false)
  const [error, setError] = useState<string | null>(null)
  const [batchResult, setBatchResult] = useState<BatchCompareResult | null>(null)
  const [selectedRowsByTable, setSelectedRowsByTable] = useState<Record<string, Set<string>>>({})
  const [diffFilter, setDiffFilter] = useState<'all' | RowDiffKind>('all')
  const [page, setPage] = useState(0)
  const [inspectedRowId, setInspectedRowId] = useState<string | null>(null)

  // SQL Preview / Export / Confirm Sync modals
  const [sqlModal, setSqlModal] = useState<{ mode: 'export' | 'sync'; data: DataCompareSyncSqlResult; version: number } | null>(null)
  const [previewLoading, setPreviewLoading] = useState(false)
  const [executing, setExecuting] = useState(false)
  const [execMsg, setExecMsg] = useState<{ ok: boolean; text: string } | null>(null)

  const { copy: copyModalSql, copied: sqlCopied, copying: sqlCopying } = useCopyFeedback(sqlModal?.data.sql ?? '')

  // Sync external `connId` prop changes cleanly and invalidate stale state/modals.
  useLayoutEffect(() => {
    operation.current++
    setSrcConnId(connId)
    setBatchResult(null)
    setSelectedRowsByTable({})
    setSqlModal(null)
    setExecMsg(null)
    setError(null)
    setInspectedRowId(null)
    setBusy(false)
    return () => {
      operation.current++
    }
  }, [connId])

  // Load source schemas whenever `srcConnId` changes.
  useEffect(() => {
    let alive = true
    setSrcMetaError(null)
    if (srcConnId === connId && !schemas.some(ns => ns.status && ns.status !== 'loaded')) {
      setSrcNamespaces(schemas)
      setSrcSchema(cur => preferredNamespace(schemas.map(ns => ns.name), cur || undefined))
      return
    }
    void getSchema(srcConnId)
      .then(result => {
        if (!alive) return
        setSrcNamespaces(result.schemas)
        setSrcSchema(cur => preferredNamespace(result.schemas.map(ns => ns.name), cur || undefined, result.defaultNamespace))
      })
      .catch(e => {
        if (alive) setSrcMetaError(dbErrMsg(e))
      })
    return () => {
      alive = false
    }
  }, [srcConnId, connId, schemas])

  // Load target schemas whenever `tgtConnId` changes.
  useEffect(() => {
    let alive = true
    setTgtMetaError(null)
    if (tgtConnId === srcConnId) {
      setTgtNamespaces(srcNamespaces)
      setTgtSchema(cur => preferredNamespace(srcNamespaces.map(ns => ns.name), cur || undefined))
      return
    }
    void getSchema(tgtConnId)
      .then(result => {
        if (!alive) return
        setTgtNamespaces(result.schemas)
        setTgtSchema(cur => preferredNamespace(result.schemas.map(ns => ns.name), cur || undefined, result.defaultNamespace))
      })
      .catch(e => {
        if (alive) {
          setTgtNamespaces([])
          setTgtMetaError(dbErrMsg(e))
        }
      })
    return () => {
      alive = false
    }
  }, [tgtConnId, srcConnId, srcNamespaces])

  const srcTables = useMemo(
    () => (srcNamespaces.find(s => s.name === srcSchema)?.tables ?? []).map(tb => tb.name),
    [srcNamespaces, srcSchema],
  )
  const tgtTables = useMemo(
    () => (tgtNamespaces.find(s => s.name === tgtSchema)?.tables ?? []).map(tb => tb.name),
    [tgtNamespaces, tgtSchema],
  )
  const tgtTableSet = useMemo(() => new Set(tgtTables), [tgtTables])

  // Keep selected table list & activeTableName valid when schema changes.
  useEffect(() => {
    if (!srcTables.length) {
      setSelectedTables(new Set())
      setActiveTableName('')
      return
    }
    setSelectedTables(prev => {
      const kept = new Set([...prev].filter(name => srcTables.includes(name)))
      if (kept.size > 0) return kept
      const matched = srcTables.filter(name => tgtTableSet.size === 0 || tgtTableSet.has(name))
      return new Set(matched.length ? matched : srcTables)
    })
    setActiveTableName(prev => (prev && srcTables.includes(prev) ? prev : srcTables[0]))
  }, [srcTables, tgtTableSet])

  // Invalidate comparison & open confirmation whenever endpoints or key mode change.
  useLayoutEffect(() => {
    operation.current++
    setBatchResult(null)
    setSelectedRowsByTable({})
    setSqlModal(null)
    setExecMsg(null)
    setError(null)
    setInspectedRowId(null)
    setDiffFilter('all')
    setPage(0)
  }, [srcConnId, srcSchema, tgtConnId, tgtSchema, keyMode])

  const summaryBySourceTable = useMemo(() => {
    const map = new Map<string, TableCompareSummary>()
    for (const item of batchResult?.tables ?? []) {
      map.set(item.sourceTable, item)
    }
    return map
  }, [batchResult])

  const activeSummary: TableCompareSummary | null = useMemo(() => {
    if (!batchResult) return null
    return summaryBySourceTable.get(activeTableName) ?? batchResult.tables[0] ?? null
  }, [batchResult, summaryBySourceTable, activeTableName])

  // Reset pagination & inspected row when switching active table or filter.
  useEffect(() => {
    setPage(0)
    setInspectedRowId(null)
  }, [activeSummary?.tableId, diffFilter])

  const filteredRows: RowDiffItem[] = useMemo(() => {
    if (!activeSummary) return []
    if (diffFilter === 'all') return activeSummary.rows
    return activeSummary.rows.filter(r => r.kind === diffFilter)
  }, [activeSummary, diffFilter])

  const totalPages = Math.max(1, Math.ceil(filteredRows.length / PAGE_SIZE))
  const currentPage = Math.min(page, totalPages - 1)
  const visibleRows = useMemo(
    () => filteredRows.slice(currentPage * PAGE_SIZE, (currentPage + 1) * PAGE_SIZE),
    [filteredRows, currentPage],
  )

  const inspectedRow = useMemo(
    () => activeSummary?.rows.find(r => r.id === inspectedRowId) ?? null,
    [activeSummary, inspectedRowId],
  )

  // Compute total eligible selected rows across all non-truncated tables.
  const { totalEligibleSelected, activeTableHasTruncation, anyBatchTruncation, hasPendingEligibleDiffs } = useMemo(() => {
    let selectedCount = 0
    let eligibleDiffs = 0
    for (const tbl of batchResult?.tables ?? []) {
      const diffTotal = tbl.insertCount + tbl.updateCount + tbl.deleteCount
      if (tbl.syncEligible && !tbl.sourceTruncated && !tbl.targetTruncated) {
        eligibleDiffs += diffTotal
        const picked = selectedRowsByTable[tbl.tableId]
        if (picked) selectedCount += picked.size
      }
    }
    const activeTrunc = Boolean(activeSummary && (activeSummary.sourceTruncated || activeSummary.targetTruncated))
    const anyTrunc = Boolean(batchResult?.anyTruncated || activeTrunc)
    return {
      totalEligibleSelected: selectedCount,
      activeTableHasTruncation: activeTrunc,
      anyBatchTruncation: anyTrunc,
      hasPendingEligibleDiffs: eligibleDiffs > 0,
    }
  }, [batchResult, selectedRowsByTable, activeSummary])

  useReportDatabaseWork('compare', hasPendingEligibleDiffs || sqlModal !== null, busy || executing)

  const srcConnMeta = connOptions.find(c => c.connId === srcConnId)
  const tgtConnMeta = connOptions.find(c => c.connId === tgtConnId)
  const tgtVaultConn = useMemo(
    () => D.connections.find(c => c.id === tgtConnMeta?.profileId),
    [D.connections, tgtConnMeta?.profileId],
  )
  const metadataError = [srcMetaError, tgtMetaError].filter(Boolean).join('; ')

  function buildSelectionPayload(): DataCompareSyncSelection {
    const tables: DataCompareSyncSelection['tables'] = []
    for (const tbl of batchResult?.tables ?? []) {
      if (!tbl.syncEligible || tbl.sourceTruncated || tbl.targetTruncated) continue
      const picked = selectedRowsByTable[tbl.tableId]
      if (!picked || picked.size === 0) continue
      const allPreviewChecked = !tbl.previewRowsTruncated && picked.size === tbl.rows.length
      tables.push({
        tableId: tbl.tableId,
        ...(allPreviewChecked ? {} : { rowIds: [...picked] }),
        includeInserts: true,
        includeUpdates: true,
        includeDeletes: true,
      })
    }
    return { tables }
  }

  function handleSwapDirection() {
    if (busy || executing) return
    const prevSrcConn = srcConnId
    const prevTgtConn = tgtConnId
    const prevSrcSchema = srcSchema
    const prevTgtSchema = tgtSchema
    const prevSrcNs = srcNamespaces
    const prevTgtNs = tgtNamespaces

    setSrcConnId(prevTgtConn)
    setTgtConnId(prevSrcConn)
    setSrcSchema(prevTgtSchema)
    setTgtSchema(prevSrcSchema)
    setSrcNamespaces(prevTgtNs)
    setTgtNamespaces(prevSrcNs)

    // Invert table & column mappings symmetrically
    const invertedTables: Record<string, string> = {}
    for (const [s, tName] of Object.entries(tableMappings)) {
      if (s && tName) invertedTables[tName] = s
    }
    setTableMappings(invertedTables)

    const invertedCols: Record<string, Record<string, string>> = {}
    for (const [srcTbl, cmap] of Object.entries(columnMappings)) {
      const targetTbl = tableMappings[srcTbl] || srcTbl
      const rev: Record<string, string> = {}
      for (const [sc, tc] of Object.entries(cmap)) {
        if (sc && tc) rev[tc] = sc
      }
      if (Object.keys(rev).length) invertedCols[targetTbl] = rev
    }
    setColumnMappings(invertedCols)
  }

  async function runCompare(afterWrite = false) {
    if (busy || (executing && !afterWrite) || selectedTables.size === 0) return
    const version = ++operation.current
    const opId = createClientOperationId()
    activeOpIdRef.current = opId
    setBusy(true)
    setError(null)
    setSqlModal(null)
    if (!afterWrite) setExecMsg(null)

    const orderedSelected = srcTables.filter(name => selectedTables.has(name))
    const tableSpecs: BatchCompareTableSpec[] = orderedSelected.map(srcTbl => {
      const targetTbl = tableMappings[srcTbl] || srcTbl
      const customKeys = keyMode === 'custom' ? customKeysByTable[srcTbl] : undefined
      const perIgnored = tableIgnoredColumns[srcTbl]
      const colMaps = columnMappings[srcTbl]
      return {
        sourceTable: srcTbl,
        ...(targetTbl !== srcTbl ? { targetTable: targetTbl } : {}),
        ...(customKeys && customKeys.length > 0 ? { keyColumns: customKeys } : {}),
        ...(perIgnored && perIgnored.length > 0 ? { ignoredColumns: perIgnored } : {}),
        ...(colMaps && Object.keys(colMaps).length > 0 ? { columnMappings: colMaps } : {}),
      }
    })

    try {
      const res = await dataCompareBatch(
        {
          sourceConnId: srcConnId,
          sourceSchema: srcSchema,
          targetConnId: tgtConnId,
          targetSchema: tgtSchema,
          tables: tableSpecs,
          ignoredColumns: globalIgnoredColumns,
          rowBudget,
        },
        opId,
      )
      if (version !== operation.current) return
      setBatchResult(res)

      // Initialize per-table isolated row selections (eligible non-truncated tables default checked).
      const initSelection: Record<string, Set<string>> = {}
      for (const tbl of res.tables) {
        if (tbl.syncEligible && !tbl.sourceTruncated && !tbl.targetTruncated) {
          initSelection[tbl.tableId] = new Set(tbl.rows.map(r => r.id))
        } else {
          initSelection[tbl.tableId] = new Set()
        }
      }
      setSelectedRowsByTable(initSelection)
      if (res.tables.length > 0 && !res.tables.some(tb => tb.sourceTable === activeTableName)) {
        setActiveTableName(res.tables[0].sourceTable)
      }
    } catch (e) {
      if (version === operation.current) {
        setError(dbErrMsg(e))
      }
    } finally {
      if (activeOpIdRef.current === opId) activeOpIdRef.current = null
      if (version === operation.current) setBusy(false)
    }
  }

  async function handleCancelCompare() {
    const opId = activeOpIdRef.current
    if (!opId) return
    try {
      await cancelDbTask(opId)
    } catch {
      /* ignore if already finished */
    }
  }

  function toggleRowSelection(tableId: string, rowId: string) {
    const tbl = batchResult?.tables.find(tb => tb.tableId === tableId)
    if (!tbl || !tbl.syncEligible || tbl.sourceTruncated || tbl.targetTruncated || busy || executing) return
    setSelectedRowsByTable(prev => {
      const current = new Set(prev[tableId] ?? [])
      if (current.has(rowId)) current.delete(rowId)
      else current.add(rowId)
      return { ...prev, [tableId]: current }
    })
  }

  function setTableRowSelection(tableId: string, selectAll: boolean) {
    const tbl = batchResult?.tables.find(tb => tb.tableId === tableId)
    if (!tbl || !tbl.syncEligible || tbl.sourceTruncated || tbl.targetTruncated || busy || executing) return
    setSelectedRowsByTable(prev => ({
      ...prev,
      [tableId]: selectAll ? new Set(tbl.rows.map(r => r.id)) : new Set(),
    }))
  }

  async function openSqlPreview(mode: 'export' | 'sync') {
    if (!batchResult || busy || executing || previewLoading || totalEligibleSelected === 0) return
    const version = operation.current
    setPreviewLoading(true)
    setError(null)
    try {
      const data = await buildDataCompareSyncSql(batchResult.compareId, buildSelectionPayload())
      if (version !== operation.current) return
      setSqlModal({ mode, data, version })
    } catch (e) {
      if (version === operation.current) setError(dbErrMsg(e))
    } finally {
      if (version === operation.current) setPreviewLoading(false)
    }
  }

  async function confirmAndApplySync() {
    if (!batchResult || !sqlModal || sqlModal.mode !== 'sync' || writeLock.current || executing || busy) return
    if (sqlModal.version !== operation.current) return
    writeLock.current = true
    const version = operation.current
    const selection = buildSelectionPayload()
    const hasDeletes = sqlModal.data.deleteCount > 0
    const opId = createClientOperationId()

    setExecuting(true)
    setExecMsg(null)
    try {
      const outcome = await guard.runGuarded(
        {
          connId: tgtConnId,
          connName: tgtConnMeta?.name ?? tgtConnId,
          actionLabel: t('compare.confirmTitle'),
          risk: hasDeletes ? 'high' : 'standard',
          readOnly: tgtVaultConn?.readOnly,
          isProduction: tgtVaultConn?.prod,
          savePassword: tgtVaultConn?.savePassword,
        },
        async () => applyDataCompareSync(batchResult.compareId, selection, opId),
      )
      if (version !== operation.current) return
      if (!outcome.executed || !outcome.result) {
        return
      }
      const res = outcome.result
      setSqlModal(null)
      setExecMsg({ ok: true, text: t('compare.executed', { n: res.affectedRows }) })
      // Refresh comparison automatically after sync
      await runCompare(true)
    } catch (e) {
      if (version === operation.current) {
        setSqlModal(null)
        setExecMsg({ ok: false, text: t('compare.execFailed', { msg: dbErrMsg(e) }) })
      }
    } finally {
      writeLock.current = false
      setExecuting(false)
    }
  }

  function handleSavePreset() {
    const cleanName = presetName.trim() || `${srcConnMeta?.name ?? srcConnId} → ${tgtConnMeta?.name ?? tgtConnId}`
    saveDataCompareConfig({
      id: `dccfg-${Date.now()}`,
      name: cleanName,
      sourceProfileId: srcConnMeta?.profileId ?? srcConnId,
      sourceSchema: srcSchema,
      targetProfileId: tgtConnMeta?.profileId ?? tgtConnId,
      targetSchema: tgtSchema,
      selectedTables: [...selectedTables],
      globalIgnoredColumns,
      tableIgnoredColumns,
      tableMappings,
      columnMappings,
      rowBudget,
    })
    setSavedConfigs(loadDataCompareConfigs())
    setPresetName('')
    setPresetNotice(t('dataCompare.presetSaved'))
    setTimeout(() => setPresetNotice(null), 3000)
  }

  function handleLoadPreset(cfg: DataCompareConfig) {
    const srcMatch = connOptions.find(c => c.profileId === cfg.sourceProfileId)
    const tgtMatch = connOptions.find(c => c.profileId === cfg.targetProfileId)
    if (srcMatch) setSrcConnId(srcMatch.connId)
    if (tgtMatch) setTgtConnId(tgtMatch.connId)
    if (cfg.sourceSchema) setSrcSchema(cfg.sourceSchema)
    if (cfg.targetSchema) setTgtSchema(cfg.targetSchema)
    if (cfg.selectedTables.length) setSelectedTables(new Set(cfg.selectedTables))
    setGlobalIgnoredColumns(cfg.globalIgnoredColumns)
    setTableIgnoredColumns(cfg.tableIgnoredColumns)
    setTableMappings(cfg.tableMappings)
    setColumnMappings(cfg.columnMappings)
    setRowBudget(cfg.rowBudget)
    setPresetsOpen(false)
  }

  const unmatchedIgnoredList = useMemo(() => {
    const set = new Set<string>()
    for (const c of batchResult?.unmatchedIgnoredColumns ?? []) set.add(c)
    for (const c of activeSummary?.unmatchedIgnoredColumns ?? []) set.add(c)
    return [...set]
  }, [batchResult, activeSummary])

  const canRunCompare = selectedTables.size > 0 && !busy && !executing
  const exportOrSyncDisabled =
    !batchResult ||
    busy ||
    executing ||
    previewLoading ||
    totalEligibleSelected === 0 ||
    (activeTableHasTruncation && totalEligibleSelected === 0)

  const activeTargetTableName = activeTableName ? (tableMappings[activeTableName] || activeTableName) : ''
  const activeCheckedSet = activeSummary ? (selectedRowsByTable[activeSummary.tableId] ?? new Set<string>()) : new Set<string>()
  const allActiveRowsChecked =
    Boolean(activeSummary && activeSummary.syncEligible && activeSummary.rows.length > 0) &&
    activeSummary!.rows.every(r => activeCheckedSet.has(r.id))

  return (
    <div className="db-cmp-pane col" data-testid="compare-pane">
      {/* Top Toolbar (aligned with #docpane-compare; ZERO #btn-cmp-trunc demo button) */}
      <div className="db-cmp-toolbar">
        <Icon name="git-compare" size={14} style={{ color: 'var(--accent-primary)' }} />
        <strong style={{ fontSize: 12.5 }}>{t('compare.title')}</strong>
        <span className="mono db-cmp-dir" data-testid="cmp-dir-label">
          {srcConnMeta?.name ?? srcConnId}.{srcSchema} → {tgtConnMeta?.name ?? tgtConnId}.{tgtSchema}
        </span>
        <button
          type="button"
          className="icon-btn"
          data-testid="cmp-swap-btn"
          title={t('dataCompare.swapDirection')}
          aria-label={t('dataCompare.swapDirection')}
          disabled={busy || executing}
          onClick={handleSwapDirection}
          style={{ width: 24, height: 24 }}
        >
          <Icon name="arrow-left-right" size={13} />
        </button>

        <div className="grow" />

        {/* Presets popover trigger */}
        <div style={{ position: 'relative' }}>
          <button
            type="button"
            className="btn btn-ghost sm"
            data-testid="cmp-presets-btn"
            disabled={busy || executing}
            onClick={() => setPresetsOpen(v => !v)}
          >
            <Icon name="save" size={12} /> {t('dataCompare.presets')}
          </button>
          {presetsOpen && (
            <div className="db-cmp-popover" data-testid="cmp-presets-popover">
              <div className="row gap6">
                <input
                  type="text"
                  className="db-cmp-input"
                  data-testid="cmp-preset-name-input"
                  placeholder={t('dataCompare.presetNamePlaceholder')}
                  value={presetName}
                  onChange={e => setPresetName(e.target.value)}
                />
                <button
                  type="button"
                  className="btn btn-primary sm"
                  data-testid="cmp-preset-save-btn"
                  onClick={handleSavePreset}
                >
                  {t('dataCompare.savePreset')}
                </button>
              </div>
              {presetNotice && <div style={{ fontSize: 11, color: 'var(--signal-green)' }}>{presetNotice}</div>}
              {savedConfigs.length === 0 ? (
                <div style={{ fontSize: 11.5, color: 'var(--text-tertiary)' }}>{t('dataCompare.noPresets')}</div>
              ) : (
                <div className="col" style={{ gap: 4, maxHeight: 180, overflow: 'auto' }}>
                  {savedConfigs.map(cfg => (
                    <div key={cfg.id} className="row gap6" style={{ alignItems: 'center' }}>
                      <button
                        type="button"
                        className="btn btn-ghost sm grow"
                        style={{ justifyContent: 'flex-start', overflow: 'hidden', textOverflow: 'ellipsis' }}
                        onClick={() => handleLoadPreset(cfg)}
                      >
                        {cfg.name}
                      </button>
                      <button
                        type="button"
                        className="icon-btn"
                        aria-label={t('dataCompare.deletePreset')}
                        onClick={() => {
                          deleteDataCompareConfig(cfg.id)
                          setSavedConfigs(loadDataCompareConfigs())
                        }}
                      >
                        <Icon name="trash-2" size={12} />
                      </button>
                    </div>
                  ))}
                </div>
              )}
            </div>
          )}
        </div>

        <button
          type="button"
          className="btn btn-ghost sm"
          data-testid="cmp-ignored-btn"
          disabled={busy || executing}
          onClick={() => {
            setIgnoredDraft(globalIgnoredColumns.join(', '))
            setIgnoredModalOpen(true)
          }}
        >
          <Icon name="eye-off" size={12} /> {t('dataCompare.ignoredColsBtn', { count: globalIgnoredColumns.length })}
        </button>

        <button
          type="button"
          className="btn btn-ghost sm"
          data-testid="cmp-mapping-btn"
          disabled={busy || executing || !activeTableName}
          onClick={() => activeTableName && setMappingModalTable(activeTableName)}
        >
          <Icon name="columns" size={12} /> {t('dataCompare.fieldMappingBtn')}
        </button>

        <button
          type="button"
          className="btn btn-secondary sm"
          data-testid="cmp-export-sql-btn"
          disabled={exportOrSyncDisabled}
          onClick={() => void openSqlPreview('export')}
        >
          <Icon name="file-text" size={12} /> {t('dataCompare.exportSql')}
        </button>

        <button
          type="button"
          className="btn btn-primary sm"
          data-testid="cmp-sync-btn"
          disabled={exportOrSyncDisabled}
          onClick={() => void openSqlPreview('sync')}
        >
          <Icon name="play" size={12} /> {t('dataCompare.syncSelected', { count: totalEligibleSelected })}
        </button>
      </div>

      {/* Config Bar (§0.2B #9: retains connection/schema selectors, CompareKeyPicker, row budget) */}
      <div className="db-cmp-config-bar">
        <label className="db-cmp-field">
          <span className="db-cmp-field-label">{t('dataCompare.srcConn')}</span>
          <select
            className="db-cmp-select"
            data-testid="cmp-src-conn"
            disabled={busy || executing}
            value={srcConnId}
            onChange={e => setSrcConnId(e.target.value)}
          >
            {connOptions.map(c => (
              <option key={c.connId} value={c.connId}>
                {c.name}
              </option>
            ))}
          </select>
        </label>

        <label className="db-cmp-field">
          <span className="db-cmp-field-label">{t('compare.srcSchema')}</span>
          <select
            className="db-cmp-select"
            data-testid="cmp-src-schema"
            disabled={busy || executing}
            value={srcSchema}
            onChange={e => setSrcSchema(e.target.value)}
          >
            {srcNamespaces.map(s => (
              <option key={s.name} value={s.name}>
                {s.name}
              </option>
            ))}
          </select>
        </label>

        <label className="db-cmp-field">
          <span className="db-cmp-field-label">{t('compare.tgtConn')}</span>
          <select
            className="db-cmp-select"
            data-testid="cmp-tgt-conn"
            disabled={busy || executing}
            value={tgtConnId}
            onChange={e => setTgtConnId(e.target.value)}
          >
            {connOptions.map(c => (
              <option key={c.connId} value={c.connId}>
                {c.name}
              </option>
            ))}
          </select>
        </label>

        <label className="db-cmp-field">
          <span className="db-cmp-field-label">{t('compare.tgtSchema')}</span>
          <select
            className="db-cmp-select"
            data-testid="cmp-tgt-schema"
            disabled={busy || executing}
            value={tgtSchema}
            onChange={e => setTgtSchema(e.target.value)}
          >
            {tgtNamespaces.map(s => (
              <option key={s.name} value={s.name}>
                {s.name}
              </option>
            ))}
          </select>
        </label>

        <label className="db-cmp-field" style={{ maxWidth: 185 }}>
          <span className="db-cmp-field-label">{t('compareKeys.mode')}</span>
          <select
            className="db-cmp-select"
            data-testid="cmp-key-mode"
            disabled={busy || executing}
            value={keyMode}
            onChange={e => setKeyMode(e.target.value === 'custom' ? 'custom' : 'primary')}
          >
            <option value="primary">{t('compareKeys.primary')}</option>
            <option value="custom">{t('compareKeys.custom')}</option>
          </select>
        </label>

        <label className="db-cmp-field" style={{ maxWidth: 160 }}>
          <span className="db-cmp-field-label">{t('dataCompare.rowBudget')}</span>
          <select
            className="db-cmp-select"
            data-testid="cmp-row-budget"
            disabled={busy || executing}
            value={rowBudget}
            onChange={e => setRowBudget(Number(e.target.value) || 50_000)}
          >
            {BUDGET_OPTIONS.map(n => (
              <option key={n} value={n}>
                {t('dataCompare.rowBudgetOption', { n: n.toLocaleString() })}
              </option>
            ))}
          </select>
        </label>

        <div className="row gap6" style={{ alignItems: 'center', marginLeft: 'auto' }}>
          <button
            type="button"
            className="btn btn-primary sm"
            data-testid="cmp-run-btn"
            disabled={!canRunCompare}
            onClick={() => void runCompare(false)}
          >
            <Icon name="git-compare" size={12} /> {busy ? t('compare.comparing') : t('compare.compare')}
          </button>
          {busy && (
            <button
              type="button"
              className="btn btn-ghost sm"
              data-testid="cmp-cancel-btn"
              onClick={() => void handleCancelCompare()}
            >
              {t('dataCompare.cancel')}
            </button>
          )}
        </div>
      </div>

      {/* Custom CompareKeyPicker preserved per §0.2B #9 */}
      {keyMode === 'custom' && activeTableName && (
        <div style={{ padding: '8px 12px', borderBottom: '1px solid var(--border-hairline)', background: 'var(--surface-card)' }}>
          <CompareKeyPicker
            key={`${srcConnId}:${srcSchema}:${activeTableName}->${tgtConnId}:${tgtSchema}:${activeTargetTableName}`}
            source={{ connId: srcConnId, schema: srcSchema, table: activeTableName }}
            target={{ connId: tgtConnId, schema: tgtSchema, table: activeTargetTableName }}
            selected={customKeysByTable[activeTableName] ?? []}
            disabled={busy || executing}
            onSelect={keys =>
              setCustomKeysByTable(prev => ({
                ...prev,
                [activeTableName]: keys,
              }))
            }
          />
        </div>
      )}

      {/* Real backend truncation safety fuse banner (NEVER triggered by any fake UI toggle) */}
      {anyBatchTruncation && (
        <div className="db-cmp-notice warn" role="alert" data-testid="cmp-trunc-banner">
          <Icon name="alert-triangle" size={13} style={{ color: 'var(--signal-amber)', flex: 'none' }} />
          <span>{activeSummary?.truncationReason || t('dataCompare.truncationBanner')}</span>
        </div>
      )}

      {/* Unmatched ignored columns warning */}
      {unmatchedIgnoredList.length > 0 && (
        <div className="db-cmp-notice warn" role="status" data-testid="cmp-unmatched-ignored-banner">
          <Icon name="alert-triangle" size={13} style={{ color: 'var(--signal-amber)', flex: 'none' }} />
          <span>{t('dataCompare.unmatchedIgnoredBanner', { columns: unmatchedIgnoredList.join(', ') })}</span>
        </div>
      )}

      {metadataError && (
        <div className="db-cmp-notice danger" role="alert">
          <Icon name="alert-triangle" size={13} style={{ color: 'var(--danger-fg)', flex: 'none' }} />
          <span>{metadataError}</span>
        </div>
      )}

      {error && (
        <div className="db-cmp-notice danger" role="alert" data-testid="cmp-error-banner">
          <Icon name="alert-triangle" size={13} style={{ color: 'var(--danger-fg)', flex: 'none' }} />
          <span>{error}</span>
        </div>
      )}

      {execMsg && (
        <div className={`db-cmp-notice ${execMsg.ok ? 'ok' : 'danger'}`} role={execMsg.ok ? 'status' : 'alert'}>
          <Icon name={execMsg.ok ? 'check' : 'alert-triangle'} size={13} />
          <span>{execMsg.text}</span>
        </div>
      )}

      {/* Main Split-2: Left Multi-Table Batch List + Right Row/Cell Diff Detail */}
      <div className="db-cmp-split">
        <aside className="db-cmp-table-pane">
          <div className="db-cmp-table-head">
            <span>{t('dataCompare.tablesHeader', { selected: selectedTables.size, total: srcTables.length })}</span>
            <div className="row gap4">
              <button
                type="button"
                className="btn btn-ghost sm"
                style={{ height: 22, padding: '0 6px', fontSize: 11 }}
                disabled={busy || executing || !srcTables.length}
                onClick={() => setSelectedTables(new Set(srcTables))}
              >
                {t('dataCompare.selectAllTables')}
              </button>
              <button
                type="button"
                className="btn btn-ghost sm"
                style={{ height: 22, padding: '0 6px', fontSize: 11 }}
                disabled={busy || executing || selectedTables.size === 0}
                onClick={() => setSelectedTables(new Set())}
              >
                {t('dataCompare.clearTables')}
              </button>
            </div>
          </div>

          <div className="db-cmp-table-list" data-testid="cmp-table-list">
            {srcTables.map(tblName => {
              const summary = summaryBySourceTable.get(tblName)
              const isSelected = selectedTables.has(tblName)
              const isActive = activeTableName === tblName
              const mappedTarget = tableMappings[tblName] || tblName
              const diffTotal = summary ? summary.insertCount + summary.updateCount + summary.deleteCount : 0
              const isTrunc = Boolean(summary && (summary.sourceTruncated || summary.targetTruncated))

              let badgeLabel = tgtTableSet.size > 0 && !tgtTableSet.has(mappedTarget) ? t('dataCompare.noTargetTable') : '↔'
              let badgeClass = 'db-cmp-badge'
              if (summary) {
                if (summary.error) {
                  badgeLabel = t('dataCompare.badgeError')
                  badgeClass = 'db-cmp-badge trunc'
                } else if (isTrunc) {
                  badgeLabel = t('dataCompare.badgeTruncated')
                  badgeClass = 'db-cmp-badge trunc'
                } else if (!summary.syncEligible) {
                  badgeLabel = t('dataCompare.badgeReadOnly')
                  badgeClass = 'db-cmp-badge'
                } else if (diffTotal === 0) {
                  badgeLabel = t('dataCompare.badgeIdentical')
                  badgeClass = 'db-cmp-badge ok'
                } else {
                  badgeLabel = t('dataCompare.badgeDiffs', { count: diffTotal })
                  badgeClass = 'db-cmp-badge diff'
                }
              }

              return (
                <div
                  key={tblName}
                  role="button"
                  tabIndex={0}
                  className={`db-cmp-table-row${isActive ? ' active' : ''}`}
                  data-testid={`cmp-table-item:${tblName}`}
                  onClick={() => setActiveTableName(tblName)}
                  onKeyDown={e => {
                    if (e.key === 'Enter' || e.key === ' ') {
                      e.preventDefault()
                      setActiveTableName(tblName)
                    }
                  }}
                >
                  <div className="row gap6" style={{ alignItems: 'center' }}>
                    <input
                      type="checkbox"
                      data-testid={`cmp-table-check:${tblName}`}
                      aria-label={tblName}
                      disabled={busy || executing}
                      checked={isSelected}
                      onClick={e => e.stopPropagation()}
                      onChange={() => {
                        setSelectedTables(prev => {
                          const next = new Set(prev)
                          if (next.has(tblName)) next.delete(tblName)
                          else next.add(tblName)
                          return next
                        })
                      }}
                    />
                    <span className="mono" style={{ fontWeight: 600, fontSize: 12, overflow: 'hidden', textOverflow: 'ellipsis' }}>
                      {tblName}
                    </span>
                    <span className={badgeClass} style={{ marginLeft: 'auto' }}>
                      {badgeLabel}
                    </span>
                  </div>
                  <div className="mono db-cmp-table-meta">
                    {summary
                      ? formatKeyBadge(summary)
                      : mappedTarget !== tblName
                        ? `→ ${mappedTarget}`
                        : tgtSchema}
                  </div>
                </div>
              )
            })}
          </div>
        </aside>

        <section className="db-cmp-detail-pane">
          {!batchResult || !activeSummary ? (
            <div className="db-cmp-empty">
              <Icon name="git-compare" size={22} style={{ color: 'var(--text-tertiary)' }} />
              <span>{t('dataCompare.emptyPrompt')}</span>
            </div>
          ) : (
            <>
              <div className="db-cmp-detail-bar">
                <strong className="mono" style={{ fontSize: 12.5 }}>
                  {activeSummary.sourceTable}
                  {activeSummary.targetTable !== activeSummary.sourceTable ? ` → ${activeSummary.targetTable}` : ''}
                </strong>
                <span className="db-cmp-badge mono">{formatKeyBadge(activeSummary)}</span>
                <span style={{ fontSize: 11.5, color: 'var(--text-secondary)' }}>
                  {t('dataCompare.rowsScanned', {
                    src: activeSummary.sourceRowsRead.toLocaleString(),
                    tgt: activeSummary.targetRowsRead.toLocaleString(),
                  })}
                </span>

                <div className="grow" />

                {/* Diff kind filter pills */}
                <div className="db-cmp-filter-group" role="tablist">
                  <button
                    type="button"
                    className={`db-cmp-filter-btn${diffFilter === 'all' ? ' on' : ''}`}
                    data-testid="cmp-filter-all"
                    onClick={() => setDiffFilter('all')}
                  >
                    {t('dataCompare.filterAll', {
                      count: activeSummary.insertCount + activeSummary.updateCount + activeSummary.deleteCount,
                    })}
                  </button>
                  <button
                    type="button"
                    className={`db-cmp-filter-btn${diffFilter === 'insert' ? ' on' : ''}`}
                    data-testid="cmp-filter-insert"
                    onClick={() => setDiffFilter('insert')}
                  >
                    {t('dataCompare.filterInsert', { count: activeSummary.insertCount })}
                  </button>
                  <button
                    type="button"
                    className={`db-cmp-filter-btn${diffFilter === 'update' ? ' on' : ''}`}
                    data-testid="cmp-filter-update"
                    onClick={() => setDiffFilter('update')}
                  >
                    {t('dataCompare.filterUpdate', { count: activeSummary.updateCount })}
                  </button>
                  <button
                    type="button"
                    className={`db-cmp-filter-btn${diffFilter === 'delete' ? ' on' : ''}`}
                    data-testid="cmp-filter-delete"
                    onClick={() => setDiffFilter('delete')}
                  >
                    {t('dataCompare.filterDelete', { count: activeSummary.deleteCount })}
                  </button>
                </div>

                <button
                  type="button"
                  className="btn btn-ghost sm"
                  disabled={!activeSummary.syncEligible || busy || executing || activeSummary.rows.length === 0}
                  onClick={() => setTableRowSelection(activeSummary.tableId, true)}
                >
                  {t('compareChanges.selectAll')}
                </button>
                <button
                  type="button"
                  className="btn btn-ghost sm"
                  disabled={!activeSummary.syncEligible || busy || executing || activeCheckedSet.size === 0}
                  onClick={() => setTableRowSelection(activeSummary.tableId, false)}
                >
                  {t('compareChanges.clear')}
                </button>
              </div>

              {activeSummary.error && (
                <div className="db-cmp-notice danger" role="alert">
                  <Icon name="alert-triangle" size={13} />
                  <span>{activeSummary.error}</span>
                </div>
              )}

              {!activeSummary.syncEligible && !activeSummary.error && !activeSummary.sourceTruncated && !activeSummary.targetTruncated && (
                <div className="db-cmp-notice" role="status">
                  <Icon name="info" size={13} />
                  <span>{activeSummary.syncIneligibleReason || t('compareKeys.readOnly')}</span>
                </div>
              )}

              {activeSummary.previewRowsTruncated && (
                <div className="db-cmp-notice" role="status">
                  <Icon name="info" size={13} />
                  <span>
                    {t('dataCompare.previewRowsTruncated', {
                      shown: activeSummary.rows.length,
                      total: activeSummary.insertCount + activeSummary.updateCount + activeSummary.deleteCount,
                    })}
                  </span>
                </div>
              )}

              {filteredRows.length === 0 ? (
                <div className="db-cmp-empty">
                  <Icon name="check" size={20} style={{ color: 'var(--signal-green)' }} />
                  <span>
                    {t('dataCompare.tableIdentical', {
                      table: activeSummary.sourceTable,
                      rows: activeSummary.unchangedCount.toLocaleString(),
                    })}
                  </span>
                </div>
              ) : (
                <>
                  <div className="db-cmp-scroll">
                    <table className="db-cmp-table" data-testid="cmp-diff-table">
                      <thead>
                        <tr>
                          <th style={{ width: 36 }}>
                            <input
                              type="checkbox"
                              aria-label={t('compareChanges.selectAll')}
                              disabled={!activeSummary.syncEligible || activeSummary.sourceTruncated || activeSummary.targetTruncated || busy || executing}
                              checked={allActiveRowsChecked}
                              onChange={e => setTableRowSelection(activeSummary.tableId, e.target.checked)}
                            />
                          </th>
                          <th>{t('dataCompare.colKey')}</th>
                          <th style={{ width: 92 }}>{t('dataCompare.colType')}</th>
                          <th>{t('dataCompare.colChanged')}</th>
                          <th>{t('dataCompare.colSource')}</th>
                          <th>{t('dataCompare.colTarget')}</th>
                          <th style={{ width: 90 }}>{t('dataCompare.colDetails')}</th>
                        </tr>
                      </thead>
                      <tbody className="mono">
                        {visibleRows.map(row => {
                          const keyBin = new Set(row.keyBinaryIndices ?? [])
                          const srcBin = new Set(row.sourceBinaryCols ?? [])
                          const tgtBin = new Set(row.targetBinaryCols ?? [])
                          const changedCols = row.changedColumns ?? []
                          const firstColIdx = changedCols[0] ?? 0
                          const changedNames = changedCols
                            .map(idx => activeSummary.comparedColumns[idx])
                            .filter(Boolean)
                            .slice(0, 3)
                            .join(', ')
                          const keyLabel = activeSummary.keyColumns
                            .map((k, idx) => `${k}=${formatCellPreview(row.keyValues[idx], keyBin.has(idx))}`)
                            .join(', ')
                          const srcVal = row.sourceRow
                            ? formatCellPreview(row.sourceRow[firstColIdx], srcBin.has(firstColIdx))
                            : t('compareChanges.missing')
                          const tgtVal = row.targetRow
                            ? formatCellPreview(row.targetRow[firstColIdx], tgtBin.has(firstColIdx))
                            : t('compareChanges.missing')
                          const isChecked = activeCheckedSet.has(row.id)
                          const isInspected = inspectedRowId === row.id
                          const kindLabel =
                            row.kind === 'insert'
                              ? t('dataCompare.kindInsert')
                              : row.kind === 'update'
                                ? t('dataCompare.kindUpdate')
                                : t('dataCompare.kindDelete')

                          return (
                            <tr key={row.id} data-active={isInspected || undefined}>
                              <td>
                                <input
                                  type="checkbox"
                                  data-testid={`cmp-row-check:${activeSummary.tableId}:${row.id}`}
                                  aria-label={`${activeSummary.tableId} ${row.id}`}
                                  disabled={!activeSummary.syncEligible || activeSummary.sourceTruncated || activeSummary.targetTruncated || busy || executing}
                                  checked={isChecked}
                                  onChange={() => toggleRowSelection(activeSummary.tableId, row.id)}
                                />
                              </td>
                              <td>{keyLabel}</td>
                              <td>
                                <span className={`db-cmp-kind-tag ${row.kind}`}>{kindLabel}</span>
                              </td>
                              <td>
                                {changedNames}
                                {changedCols.length > 3 ? ` (+${changedCols.length - 3})` : ''}
                              </td>
                              <td>{srcVal}</td>
                              <td style={{ color: 'var(--text-secondary)' }}>{tgtVal}</td>
                              <td>
                                <button
                                  type="button"
                                  className="btn btn-ghost sm"
                                  data-testid={`cmp-row-inspect:${activeSummary.tableId}:${row.id}`}
                                  aria-expanded={isInspected}
                                  onClick={() => setInspectedRowId(isInspected ? null : row.id)}
                                >
                                  <Icon name="eye" size={12} />
                                </button>
                              </td>
                            </tr>
                          )
                        })}
                      </tbody>
                    </table>
                  </div>

                  {/* Inline cell-level differences inspector */}
                  {inspectedRow && (
                    <div className="db-cmp-cell-diff" role="region" aria-label={t('compareChanges.cellDiff')}>
                      <table className="db-cmp-table">
                        <thead>
                          <tr>
                            <th>{t('compareChanges.column')}</th>
                            <th>{t('compareChanges.before')}</th>
                            <th>{t('compareChanges.after')}</th>
                          </tr>
                        </thead>
                        <tbody>
                          {activeSummary.comparedColumns.map((colName, cIdx) => {
                            const changed = (inspectedRow.changedColumns ?? []).includes(cIdx)
                            const srcIsBin = (inspectedRow.sourceBinaryCols ?? []).includes(cIdx)
                            const tgtIsBin = (inspectedRow.targetBinaryCols ?? []).includes(cIdx)
                            const tgtColName = activeSummary.targetColumns[cIdx]
                            return (
                              <tr key={colName} data-changed={changed || undefined}>
                                <th className="mono">
                                  {colName}
                                  {tgtColName && tgtColName !== colName ? ` → ${tgtColName}` : ''}
                                  {changed && <span> · {t('compareChanges.changedCell')}</span>}
                                </th>
                                <td>
                                  <pre>
                                    {inspectedRow.targetRow
                                      ? formatCellDetail(inspectedRow.targetRow[cIdx])
                                      : t('compareChanges.missing')}
                                  </pre>
                                  {tgtIsBin && <span className="db-cmp-key-pill">HEX</span>}
                                </td>
                                <td>
                                  <pre>
                                    {inspectedRow.sourceRow
                                      ? formatCellDetail(inspectedRow.sourceRow[cIdx])
                                      : t('compareChanges.missing')}
                                  </pre>
                                  {srcIsBin && <span className="db-cmp-key-pill">HEX</span>}
                                </td>
                              </tr>
                            )
                          })}
                        </tbody>
                      </table>
                    </div>
                  )}

                  {totalPages > 1 && (
                    <div className="db-cmp-pager">
                      <button
                        type="button"
                        className="btn btn-ghost sm"
                        disabled={currentPage === 0}
                        onClick={() => setPage(p => Math.max(0, p - 1))}
                      >
                        {t('dbflow.back')}
                      </button>
                      <span>
                        {currentPage + 1} / {totalPages}
                      </span>
                      <button
                        type="button"
                        className="btn btn-ghost sm"
                        disabled={currentPage + 1 >= totalPages}
                        onClick={() => setPage(p => Math.min(totalPages - 1, p + 1))}
                      >
                        {t('dbflow.next')}
                      </button>
                    </div>
                  )}
                </>
              )}
            </>
          )}
        </section>
      </div>

      {/* Global Ignored Columns Modal */}
      {ignoredModalOpen && (
        <div
          className="db-cmp-modal-backdrop"
          data-modal-backdrop="true"
          role="dialog"
          aria-modal="true"
          aria-label={t('dataCompare.ignoredModalTitle')}
          data-testid="cmp-ignored-modal"
          onClick={e => {
            if (e.target === e.currentTarget) setIgnoredModalOpen(false)
          }}
        >
          <div className="db-cmp-modal-card" style={{ maxWidth: 460 }}>
            <div className="db-cmp-modal-head">
              <strong style={{ fontSize: 13 }}>{t('dataCompare.ignoredModalTitle')}</strong>
              <button
                type="button"
                className="icon-btn"
                aria-label={t('dataCompare.cancel')}
                onClick={() => setIgnoredModalOpen(false)}
              >
                <Icon name="x" size={14} />
              </button>
            </div>
            <div className="db-cmp-modal-body col" style={{ gap: 10 }}>
              <p style={{ margin: 0, fontSize: 12, color: 'var(--text-secondary)' }}>{t('dataCompare.ignoredModalHint')}</p>
              <input
                type="text"
                className="db-cmp-input mono"
                data-testid="cmp-global-ignored-input"
                placeholder={t('dataCompare.ignoredModalPlaceholder')}
                value={ignoredDraft}
                onChange={e => setIgnoredDraft(e.target.value)}
              />
            </div>
            <div className="db-cmp-modal-foot" style={{ justifyContent: 'flex-end' }}>
              <button type="button" className="btn btn-ghost sm" onClick={() => setIgnoredModalOpen(false)}>
                {t('dataCompare.cancel')}
              </button>
              <button
                type="button"
                className="btn btn-primary sm"
                data-testid="cmp-ignored-apply-btn"
                onClick={() => {
                  const next = [
                    ...new Set(
                      ignoredDraft
                        .split(',')
                        .map(s => s.trim())
                        .filter(Boolean),
                    ),
                  ]
                  setGlobalIgnoredColumns(next)
                  setIgnoredModalOpen(false)
                }}
              >
                {t('dataCompare.apply')}
              </button>
            </div>
          </div>
        </div>
      )}

      {/* Per-table Field Mapping & Ignored Columns Modal */}
      {mappingModalTable && (
        <CompareFieldMappingModal
          sourceConnId={srcConnId}
          sourceSchema={srcSchema}
          sourceTable={mappingModalTable}
          targetConnId={tgtConnId}
          targetSchema={tgtSchema}
          targetTable={tableMappings[mappingModalTable] || mappingModalTable}
          targetTableOptions={tgtTables}
          initialColumnMappings={columnMappings[mappingModalTable] ?? {}}
          initialIgnoredColumns={tableIgnoredColumns[mappingModalTable] ?? []}
          onClose={() => setMappingModalTable(null)}
          onApply={next => {
            setTableMappings(prev => {
              const copy = { ...prev }
              if (next.targetTable && next.targetTable !== mappingModalTable) copy[mappingModalTable] = next.targetTable
              else delete copy[mappingModalTable]
              return copy
            })
            setColumnMappings(prev => ({
              ...prev,
              [mappingModalTable]: next.columnMappings,
            }))
            setTableIgnoredColumns(prev => ({
              ...prev,
              [mappingModalTable]: next.ignoredColumns,
            }))
            setMappingModalTable(null)
          }}
        />
      )}

      {/* Export SQL / Sync Confirmation Modal */}
      {sqlModal && (
        <div
          className="db-cmp-modal-backdrop"
          data-modal-backdrop="true"
          role="dialog"
          aria-modal="true"
          aria-label={sqlModal.mode === 'sync' ? t('dataCompare.syncPreviewTitle') : t('dataCompare.exportSqlTitle')}
          data-testid={sqlModal.mode === 'sync' ? 'cmp-sync-modal' : 'cmp-sql-modal'}
          onClick={e => {
            if (e.target === e.currentTarget && !executing) setSqlModal(null)
          }}
        >
          <div className="db-cmp-modal-card" style={{ maxWidth: 680 }}>
            <div className="db-cmp-modal-head">
              <strong style={{ fontSize: 13 }}>
                {sqlModal.mode === 'sync' ? t('dataCompare.syncPreviewTitle') : t('dataCompare.exportSqlTitle')}
              </strong>
              <button
                type="button"
                className="icon-btn"
                disabled={executing}
                aria-label={t('dataCompare.cancel')}
                onClick={() => setSqlModal(null)}
              >
                <Icon name="x" size={14} />
              </button>
            </div>
            <div className="db-cmp-modal-body col" style={{ gap: 10 }}>
              <div style={{ fontSize: 12, color: 'var(--text-secondary)' }}>
                {t('compare.confirmTarget', {
                  connection: tgtConnMeta?.name ?? tgtConnId,
                  table: sqlModal.data.selectedTables.join(', ') || tgtSchema,
                })}
              </div>
              <div style={{ fontSize: 12, color: 'var(--text-primary)', fontWeight: 500 }}>
                {t('dataCompare.syncSummaryMeta', {
                  tables: sqlModal.data.selectedTables.length,
                  ins: sqlModal.data.insertCount,
                  upd: sqlModal.data.updateCount,
                  del: sqlModal.data.deleteCount,
                  stmts: sqlModal.data.statements.length,
                })}
              </div>
              {sqlModal.mode === 'sync' && tgtVaultConn?.readOnly && (
                <div className="db-cmp-notice warn" style={{ borderRadius: 7, border: '1px solid var(--border-hairline)' }}>
                  <Icon name="lock" size={13} style={{ color: 'var(--signal-amber)', flex: 'none' }} />
                  <span>{t('dataCompare.readOnlyHint')}</span>
                </div>
              )}
              <pre className="db-cmp-sql-box">{sqlModal.data.sql || t('compare.identical')}</pre>
            </div>
            <div className="db-cmp-modal-foot">
              <button
                type="button"
                className="btn btn-ghost sm"
                disabled={!sqlModal.data.sql || sqlCopying}
                onClick={() => void copyModalSql()}
              >
                <Icon name={sqlCopied ? 'check' : 'copy'} size={12} /> {t(sqlCopied ? 'panels.copied' : 'compare.copy')}
              </button>
              <button
                type="button"
                className="btn btn-ghost sm"
                disabled={!sqlModal.data.sql}
                onClick={() => downloadSqlFile(`data-compare-sync-${tgtSchema || 'db'}.sql`, sqlModal.data.sql)}
              >
                <Icon name="download" size={12} /> {t('dataCompare.downloadSql')}
              </button>
              <div className="grow" />
              <button
                type="button"
                className="btn btn-ghost sm"
                disabled={executing}
                onClick={() => setSqlModal(null)}
              >
                {t('dataCompare.cancel')}
              </button>
              {sqlModal.mode === 'sync' && (
                <button
                  type="button"
                  className="btn btn-danger sm"
                  data-testid="cmp-confirm-apply-btn"
                  disabled={executing || sqlModal.data.statements.length === 0}
                  onClick={() => void confirmAndApplySync()}
                >
                  <Icon name="play" size={12} /> {executing ? t('compare.executing') : t('compare.execute')}
                </button>
              )}
            </div>
          </div>
        </div>
      )}
    </div>
  )
}
