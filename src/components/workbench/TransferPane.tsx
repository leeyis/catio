/* Multi-object structure + data cross-DB transfer workbench pane (`WU-15`, aligned 1:1 with `#docpane-transfer`).
 *
 * Features:
 * - Left persistent `TransferTaskTree` (profileId + objects + filters + mappings only, zero credentials)
 * - Right 3-step Stepper:
 *   1. Select Objects (source/target connection & schema, checkable tables + views, options, case conversion)
 *   2. Mapping & Filter (topological execution table, per-table WHERE filter modal preserved across steps,
 *      case conversion `<select>` with backend collision preflight, clickable `Needs review` DDL modal)
 *   3. Execute (Append / Overwrite [exact target confirmation] / Upsert, `useWriteGuard()` read-only unlock,
 *      live progress synced with `#pop-jobs` via `useDataJob`, cancel button, TOCTOU drift re-plan) */

import { useEffect, useMemo, useRef, useState } from 'react'
import { useTranslation } from 'react-i18next'
import { Icon } from '../Icon'
import { Btn } from '../atoms'
import { useData } from '../../state/DataContext'
import { useActiveDbConnections } from '../../state/dbConnections'
import { useReportDatabaseWork } from '../../state/databaseDraftWork'
import {
  createClientOperationId,
  pushTaskProgressEvent,
  requestCancelDataJob,
  useDataJob,
} from '../../state/dataJobs'
import {
  deleteTransferTask,
  loadTransferTasks,
  saveTransferTask,
  type SavedTransferObjectSpec,
  type SavedTransferTask,
  type TransferCaseConversion,
  type TransferStrategy,
} from '../../state/transferTasks'
import { TransferTaskTree } from '../dbviews/TransferTaskTree'
import { useWriteGuard } from '../dbviews/WriteUnlockModal'
import { availableTransferModes } from '../dbviews/dataTransfer'
import {
  dbErrKind,
  dbErrMsg,
  getSchema,
  planTransfer,
  preferredNamespace,
  startTransfer,
  type MultiObjectTransferPlanRequest,
  type MultiObjectTransferResult,
  type PlannedTransferObject,
  type TransferMode,
  type TransferPlanSummary,
} from '../../services/db'
import type { Connection, SchemaNamespace } from '../../services/types'

export interface TransferPaneProps {
  connId: string
  conn: Connection
  schemas: SchemaNamespace[]
  initialSourceSchema?: string
  initialSourceTable?: string
  /** Monotonic sequence bumped whenever the user re-opens Transfer from a table or schema menu. */
  seedSeq?: number
  onTransferred?: (rowsTransferred: number) => void
}

interface SourceSelectableObject {
  name: string
  kind: 'table' | 'view'
  rowsLabel?: string
}

export function TransferPane({
  connId,
  conn,
  schemas,
  initialSourceSchema,
  initialSourceTable,
  seedSeq = 0,
  onTransferred,
}: TransferPaneProps) {
  const { t } = useTranslation()
  const D = useData()
  const guard = useWriteGuard()
  const activeConns = useActiveDbConnections()

  // Reactive connection options (newly connected targets appear immediately!)
  const connOptions = useMemo(() => {
    const map = new Map<string, { connId: string; profileId: string; name: string; dbType: string }>()
    for (const c of activeConns) {
      map.set(c.connId, { connId: c.connId, profileId: c.profileId, name: c.name, dbType: c.dbType })
    }
    if (connId && !map.has(connId)) {
      map.set(connId, {
        connId,
        profileId: conn.id,
        name: conn.name,
        dbType: conn.engineId ?? conn.engine ?? 'postgres',
      })
    }
    return [...map.values()]
  }, [activeConns, connId, conn.id, conn.name, conn.engine, conn.engineId])

  const defaultSrcSchema = initialSourceSchema || preferredNamespace(schemas.map(s => s.name)) || 'public'
  const defaultTgtConn = useMemo(() => {
    const other = connOptions.find(c => c.connId !== connId)
    return other?.connId ?? connId
  }, [connOptions, connId])

  const [step, setStep] = useState<1 | 2 | 3>(1)
  const [srcConnId, setSrcConnId] = useState<string>(connId)
  const [srcSchemas, setSrcSchemas] = useState<SchemaNamespace[]>(schemas)
  const [srcSchema, setSrcSchema] = useState<string>(defaultSrcSchema)

  const [tgtConnId, setTgtConnId] = useState<string>(defaultTgtConn)
  const [tgtSchemas, setTgtSchemas] = useState<SchemaNamespace[]>(schemas)
  const [tgtSchema, setTgtSchema] = useState<string>(() => {
    if (defaultTgtConn === connId && schemas.length > 1) {
      const alt = schemas.find(s => s.name !== defaultSrcSchema)
      if (alt) return alt.name
    }
    return defaultSrcSchema
  })

  // Step 1 selections & options
  const [selectedObjects, setSelectedObjects] = useState<Set<string>>(() => {
    if (initialSourceTable) return new Set([initialSourceTable])
    const ns = schemas.find(s => s.name === defaultSrcSchema) ?? schemas[0]
    const all = new Set<string>()
    for (const tb of ns?.tables ?? []) all.add(tb.name)
    for (const vw of ns?.views ?? []) all.add(vw.name)
    return all
  })
  const [objSearch, setObjSearch] = useState('')
  const [tableFilters, setTableFilters] = useState<Record<string, string>>({})
  const [strategyOverrides, setStrategyOverrides] = useState<Record<string, TransferStrategy>>({})
  const [targetNameOverrides, setTargetNameOverrides] = useState<Record<string, string>>({})
  const [defaultStrategy, setDefaultStrategy] = useState<TransferStrategy>('structureAndData')
  const [caseConversion, setCaseConversion] = useState<TransferCaseConversion>('keep')
  const [includeIndexes, setIncludeIndexes] = useState(true)
  const [includeForeignKeys, setIncludeForeignKeys] = useState(true)
  const [includeViews, setIncludeViews] = useState(true)
  const [typeOverrides, setTypeOverrides] = useState<Record<string, string>>({})

  // Step 2 & 3 runtime state
  const [plan, setPlan] = useState<TransferPlanSummary | null>(null)
  const [planning, setPlanning] = useState(false)
  const [reviewedObjects, setReviewedObjects] = useState<Set<string>>(() => new Set())
  const [whereModalTable, setWhereModalTable] = useState<string | null>(null)
  const [whereModalDraft, setWhereModalDraft] = useState('')
  const [ddlReviewObj, setDdlReviewObj] = useState<PlannedTransferObject | null>(null)

  const [mode, setMode] = useState<TransferMode>('append')
  const [overwriteConfirm, setOverwriteConfirm] = useState('')
  const [running, setRunning] = useState(false)
  const [activeOpId, setActiveOpId] = useState<string | null>(null)
  const [receipt, setReceipt] = useState<MultiObjectTransferResult | null>(null)
  const [error, setError] = useState<string | null>(null)
  const [fingerprintDrift, setFingerprintDrift] = useState(false)

  // Left sidebar saved tasks
  const [savedTasks, setSavedTasks] = useState<SavedTransferTask[]>(() => loadTransferTasks())
  const [activeSavedId, setActiveSavedId] = useState<string | null>(null)

  const liveJob = useDataJob(activeOpId)
  const planSeq = useRef(0)

  useReportDatabaseWork('transfer', step === 3 && !!plan && !receipt, planning || running)

  // Re-seed when user explicitly triggers Transfer from a table or schema menu again
  useEffect(() => {
    if (seedSeq === 0) return
    setSrcConnId(connId)
    const nextSchema = initialSourceSchema || preferredNamespace(schemas.map(s => s.name)) || 'public'
    setSrcSchema(nextSchema)
    if (initialSourceTable) {
      setSelectedObjects(new Set([initialSourceTable]))
    } else {
      const ns = schemas.find(s => s.name === nextSchema) ?? schemas[0]
      const all = new Set<string>()
      for (const tb of ns?.tables ?? []) all.add(tb.name)
      for (const vw of ns?.views ?? []) all.add(vw.name)
      setSelectedObjects(all)
    }
    setStep(1)
    setPlan(null)
    setReceipt(null)
    setError(null)
    setFingerprintDrift(false)
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [seedSeq])

  // Keep source schemas synced
  useEffect(() => {
    let alive = true
    if (srcConnId === connId) {
      setSrcSchemas(schemas)
      return
    }
    if (!srcConnId) return
    void getSchema(srcConnId)
      .then(res => {
        if (!alive) return
        setSrcSchemas(res.schemas)
        const nextName = preferredNamespace(res.schemas.map(s => s.name), undefined, res.defaultNamespace)
        setSrcSchema(cur => (res.schemas.some(s => s.name === cur) ? cur : nextName))
      })
      .catch(() => {
        if (alive) setSrcSchemas([])
      })
    return () => {
      alive = false
    }
  }, [srcConnId, connId, schemas])

  // Load target schemas when target connection changes
  useEffect(() => {
    let alive = true
    if (tgtConnId === connId) {
      setTgtSchemas(schemas)
      return
    }
    if (!tgtConnId) {
      setTgtSchemas([])
      return
    }
    void getSchema(tgtConnId)
      .then(res => {
        if (!alive) return
        setTgtSchemas(res.schemas)
        const nextName = preferredNamespace(res.schemas.map(s => s.name), undefined, res.defaultNamespace)
        setTgtSchema(cur => (res.schemas.some(s => s.name === cur) ? cur : nextName))
      })
      .catch(() => {
        if (alive) setTgtSchemas([])
      })
    return () => {
      alive = false
    }
  }, [tgtConnId, connId, schemas])

  // Auto-select target connection if a second connection comes online and current target equals source
  useEffect(() => {
    if (!tgtConnId && connOptions.length > 0) {
      const other = connOptions.find(c => c.connId !== srcConnId) ?? connOptions[0]
      setTgtConnId(other.connId)
    }
  }, [connOptions, srcConnId, tgtConnId])

  const srcConnInfo = connOptions.find(c => c.connId === srcConnId)
  const tgtConnInfo = connOptions.find(c => c.connId === tgtConnId)
  const srcConnName = srcConnInfo?.name ?? conn.name
  const tgtConnName = tgtConnInfo?.name ?? conn.name
  const tgtProfile: Connection | undefined =
    (tgtConnInfo?.profileId ? D.byId[tgtConnInfo.profileId] : undefined) ??
    (tgtConnId === connId ? conn : undefined)

  const availableModes = useMemo(() => availableTransferModes(tgtConnInfo?.dbType), [tgtConnInfo?.dbType])
  useEffect(() => {
    if (!availableModes.includes(mode)) {
      setMode('append')
      setOverwriteConfirm('')
    }
  }, [availableModes, mode])

  const sourceSelectable: SourceSelectableObject[] = useMemo(() => {
    const ns = srcSchemas.find(s => s.name === srcSchema) ?? srcSchemas[0]
    if (!ns) return []
    const items: SourceSelectableObject[] = ns.tables.map(tb => ({
      name: tb.name,
      kind: 'table',
      rowsLabel: tb.rows || undefined,
    }))
    if (includeViews) {
      for (const vw of ns.views) {
        items.push({ name: vw.name, kind: 'view' })
      }
    }
    return items
  }, [srcSchemas, srcSchema, includeViews])

  const filteredSelectable = useMemo(() => {
    const q = objSearch.trim().toLowerCase()
    if (!q) return sourceSelectable
    return sourceSelectable.filter(o => o.name.toLowerCase().includes(q))
  }, [sourceSelectable, objSearch])

  const activeSelectedList = useMemo(
    () => sourceSelectable.filter(o => selectedObjects.has(o.name)),
    [sourceSelectable, selectedObjects],
  )

  const dirLabel = `${srcConnName}${srcSchema ? '/' + srcSchema : ''} → ${tgtConnName}${tgtSchema ? '/' + tgtSchema : ''}`

  // Exact confirmation target for Overwrite mode:
  // single table -> target table name; multi-object -> target schema (fallback target connection name)
  const overwriteConfirmTarget = useMemo(() => {
    const tables = (plan?.orderedObjects ?? []).filter(o => o.kind === 'table')
    if (tables.length === 1) return tables[0].targetName
    return plan?.targetSchema || tgtSchema || tgtConnName
  }, [plan, tgtSchema, tgtConnName])

  const unreviewedCount = useMemo(() => {
    if (!plan) return 0
    return plan.orderedObjects.filter(o => o.needsReview && !reviewedObjects.has(o.sourceName)).length
  }, [plan, reviewedObjects])

  function buildPlanRequest(overrides?: {
    caseConversion?: TransferCaseConversion
    tableFilters?: Record<string, string>
    defaultStrategy?: TransferStrategy
    strategyOverrides?: Record<string, TransferStrategy>
    mode?: TransferMode
    allowDestructive?: boolean
  }): MultiObjectTransferPlanRequest {
    const effCase = overrides?.caseConversion ?? caseConversion
    const effFilters = overrides?.tableFilters ?? tableFilters
    const effDefStrategy = overrides?.defaultStrategy ?? defaultStrategy
    const effStrats = overrides?.strategyOverrides ?? strategyOverrides
    const effMode = overrides?.mode ?? mode
    const effDestructive = overrides?.allowDestructive ?? effMode === 'overwrite'

    const objects = activeSelectedList.map(o => ({
      name: o.name,
      kind: o.kind,
      ...(targetNameOverrides[o.name] ? { targetName: targetNameOverrides[o.name] } : {}),
      strategy:
        o.kind === 'view'
          ? ('structureOnly' as const)
          : (effStrats[o.name] ?? effDefStrategy),
      ...(o.kind === 'table' && effFilters[o.name]?.trim()
        ? { whereClause: effFilters[o.name].trim() }
        : {}),
    }))

    const cleanFilters: Record<string, string> = {}
    for (const [k, v] of Object.entries(effFilters)) {
      if (v.trim()) cleanFilters[k] = v.trim()
    }

    return {
      sourceConnId: srcConnId,
      sourceSchema: srcSchema || undefined,
      targetConnId: tgtConnId,
      targetSchema: tgtSchema || undefined,
      objects,
      tableFilters: cleanFilters,
      mode: effMode,
      caseConversion: effCase,
      includeIndexes,
      includeForeignKeys,
      includeViews,
      allowDestructive: effDestructive,
      typeOverrides,
    }
  }

  async function runPlan(
    advanceToStep?: 2 | 3,
    overrides?: Parameters<typeof buildPlanRequest>[0],
  ): Promise<TransferPlanSummary | null> {
    if (!srcConnId || !tgtConnId || activeSelectedList.length === 0) return null
    const seq = ++planSeq.current
    setPlanning(true)
    setError(null)
    setFingerprintDrift(false)
    setReceipt(null)
    try {
      const summary = await planTransfer(buildPlanRequest(overrides))
      if (seq !== planSeq.current) return null
      setPlan(summary)
      if (advanceToStep) setStep(advanceToStep)
      return summary
    } catch (err) {
      if (seq !== planSeq.current) return null
      setError(dbErrMsg(err))
      return null
    } finally {
      if (seq === planSeq.current) setPlanning(false)
    }
  }

  async function handleExecuteTransfer() {
    if (running || planning || !tgtConnId) return
    if (mode === 'overwrite' && overwriteConfirm !== overwriteConfirmTarget) return

    setRunning(true)
    setError(null)
    setFingerprintDrift(false)
    setReceipt(null)
    try {
      let activePlan = plan
      if (!activePlan || activePlan.mode !== mode) {
        activePlan = await runPlan(undefined, { mode, allowDestructive: mode === 'overwrite' })
        if (!activePlan) return
      }

      const opId = createClientOperationId()
      setActiveOpId(opId)

      const outcome = await guard.runGuarded(
        {
          connId: tgtConnId,
          connName: tgtConnName,
          actionLabel: `${t('transferPane.title')} · ${dirLabel}`,
          risk: 'high',
          readOnly: tgtProfile?.readOnly,
          isProduction: tgtProfile?.prod,
          savePassword: tgtProfile?.savePassword,
        },
        async () => {
          pushTaskProgressEvent({
            operationId: opId,
            kind: 'transfer',
            status: 'running',
            title: `${t('transferPane.title')} ${dirLabel}`,
            connId: tgtConnId,
            phase: 'preparing',
            processedRows: 0,
            totalRows: activePlan!.orderedObjects.reduce((s, o) => s + (o.estimatedRows ?? 0), 0) || undefined,
            updatedAt: Date.now(),
          })
          return startTransfer(activePlan!.planId, activePlan!.targetFingerprint, opId)
        },
      )

      if (!outcome.executed || !outcome.result) return
      setReceipt(outcome.result)
      pushTaskProgressEvent({
        operationId: outcome.result.operationId || opId,
        kind: 'transfer',
        status: outcome.result.status,
        title: `${t('transferPane.title')} ${dirLabel}`,
        connId: tgtConnId,
        phase: outcome.result.status,
        processedRows: outcome.result.rowsTransferred,
        totalRows: outcome.result.rowsTransferred,
        updatedAt: Date.now(),
      })
      onTransferred?.(outcome.result.rowsTransferred)
    } catch (err) {
      if (dbErrKind(err) === 'FingerprintMismatch') {
        setFingerprintDrift(true)
      }
      setError(dbErrMsg(err))
    } finally {
      setRunning(false)
    }
  }

  function handleSaveTask(name: string) {
    const objects: SavedTransferObjectSpec[] = activeSelectedList.map(o => ({
      name: o.name,
      kind: o.kind,
      ...(targetNameOverrides[o.name] ? { targetName: targetNameOverrides[o.name] } : {}),
      strategy:
        o.kind === 'view' ? 'structureOnly' : (strategyOverrides[o.name] ?? defaultStrategy),
    }))
    const saved = saveTransferTask({
      id: activeSavedId ?? `trtask-${Date.now()}`,
      name,
      sourceProfileId: srcConnInfo?.profileId ?? conn.id,
      sourceSchema: srcSchema,
      targetProfileId: tgtConnInfo?.profileId ?? conn.id,
      targetSchema: tgtSchema,
      objects,
      tableFilters,
      caseConversion,
      mode,
      includeIndexes,
      includeForeignKeys,
      includeViews,
      typeOverrides,
    })
    setSavedTasks(loadTransferTasks())
    setActiveSavedId(saved.id)
  }

  function handleSelectSavedTask(task: SavedTransferTask) {
    setActiveSavedId(task.id)
    const matchedSrc = connOptions.find(c => c.profileId === task.sourceProfileId)
    const matchedTgt = connOptions.find(c => c.profileId === task.targetProfileId)
    if (matchedSrc) setSrcConnId(matchedSrc.connId)
    if (matchedTgt) setTgtConnId(matchedTgt.connId)
    if (task.sourceSchema) setSrcSchema(task.sourceSchema)
    if (task.targetSchema) setTgtSchema(task.targetSchema)
    setSelectedObjects(new Set(task.objects.map(o => o.name)))
    const nextStrats: Record<string, TransferStrategy> = {}
    const nextTargets: Record<string, string> = {}
    for (const o of task.objects) {
      nextStrats[o.name] = o.strategy
      if (o.targetName) nextTargets[o.name] = o.targetName
    }
    setStrategyOverrides(nextStrats)
    setTargetNameOverrides(nextTargets)
    setTableFilters({ ...(task.tableFilters ?? {}) })
    setCaseConversion(task.caseConversion)
    setMode(task.mode)
    setIncludeIndexes(task.includeIndexes)
    setIncludeForeignKeys(task.includeForeignKeys)
    setIncludeViews(task.includeViews)
    setTypeOverrides({ ...(task.typeOverrides ?? {}) })
    setPlan(null)
    setReceipt(null)
    setError(null)
    setStep(1)
  }

  function handleDeleteSavedTask(id: string) {
    deleteTransferTask(id)
    setSavedTasks(loadTransferTasks())
    if (activeSavedId === id) setActiveSavedId(null)
  }

  function openWhereModal(tableName: string) {
    setWhereModalTable(tableName)
    setWhereModalDraft(tableFilters[tableName] ?? '')
  }

  async function saveWhereModal() {
    if (!whereModalTable) return
    const nextFilters = { ...tableFilters }
    const trimmed = whereModalDraft.trim()
    if (trimmed) nextFilters[whereModalTable] = trimmed
    else delete nextFilters[whereModalTable]
    setTableFilters(nextFilters)
    setWhereModalTable(null)
    if (plan) {
      await runPlan(undefined, { tableFilters: nextFilters })
    }
  }

  const executeDisabled =
    running ||
    planning ||
    !plan ||
    !tgtConnId ||
    (mode === 'overwrite' && overwriteConfirm !== overwriteConfirmTarget)

  const progressPct = useMemo(() => {
    if (receipt?.status === 'done') return 100
    if (liveJob?.status === 'done') return 100
    if (liveJob?.totalRows && liveJob.totalRows > 0) {
      return Math.min(99, Math.max(4, Math.round((liveJob.processedRows / liveJob.totalRows) * 100)))
    }
    return running ? 35 : 0
  }, [receipt, liveJob, running])

  const phaseText = useMemo(() => {
    const ph = liveJob?.phase
    if (!ph || ph === 'preparing') return t('transferPane.phasePreparing')
    if (ph === 'ddl') return t('transferPane.phaseDdl')
    if (ph === 'finalizing') return t('transferPane.phaseFinalizing')
    if (ph.startsWith('transferring:')) {
      return t('transferPane.runningTitle', { target: ph.slice('transferring:'.length) })
    }
    return ph
  }, [liveJob?.phase, t])

  return (
    <div id="docpane-transfer" data-testid="transfer-pane" className="col grow tr-root">
      {/* 3-Step Stepper Header (aligned 1:1 with prototype `#docpane-transfer .stepper`) */}
      <div className="sd-stepper" id="transfer-stepper" data-testid="transfer-stepper">
        <button
          type="button"
          id="tr-s1"
          data-testid="transfer-step-1"
          className={`sd-step-item${step === 1 ? ' on' : step > 1 ? ' done' : ''}`}
          disabled={running}
          onClick={() => {
            setStep(1)
            setOverwriteConfirm('')
          }}
        >
          <span className="sd-step-num">{step > 1 ? <Icon name="check" size={11} /> : '1'}</span>
          {t('transferPane.step1')}
        </button>
        <Icon name="chevron-right" size={12} style={{ color: 'var(--text-faint)', flex: 'none' }} />

        <button
          type="button"
          id="tr-s2"
          data-testid="transfer-step-2"
          className={`sd-step-item${step === 2 ? ' on' : step > 2 ? ' done' : ''}`}
          disabled={running || (!plan && activeSelectedList.length === 0)}
          onClick={() => {
            if (plan) setStep(2)
            else void runPlan(2)
          }}
        >
          <span className="sd-step-num">{step > 2 ? <Icon name="check" size={11} /> : '2'}</span>
          {t('transferPane.step2')}
        </button>
        <Icon name="chevron-right" size={12} style={{ color: 'var(--text-faint)', flex: 'none' }} />

        <button
          type="button"
          id="tr-s3"
          data-testid="transfer-step-3"
          className={`sd-step-item${step === 3 ? ' on' : ''}`}
          disabled={running || !plan}
          onClick={() => {
            if (plan) setStep(3)
          }}
        >
          <span className="sd-step-num">3</span>
          {t('transferPane.step3')}
        </button>

        <div className="grow" />
        <span className="mono ell sd-dir-label" data-testid="transfer-dir-label" title={dirLabel}>
          {dirLabel}
        </span>

        {step === 1 && (
          <Btn
            variant="primary"
            size="sm"
            disabled={planning || !srcConnId || !tgtConnId || activeSelectedList.length === 0}
            testId="transfer-header-next"
            onClick={() => void runPlan(2)}
          >
            {planning ? t('transferPane.planning') : t('transferPane.nextStepMapping')}
          </Btn>
        )}
        {step === 2 && (
          <Btn
            variant="primary"
            size="sm"
            disabled={planning || !plan}
            testId="transfer-header-next"
            onClick={() => setStep(3)}
          >
            {t('transferPane.nextStepExecute')}
          </Btn>
        )}
        {step === 3 && (
          <Btn
            variant={mode === 'overwrite' ? 'danger' : 'primary'}
            size="sm"
            disabled={executeDisabled}
            testId="transfer-header-execute"
            onClick={() => void handleExecuteTransfer()}
          >
            {t('transferPane.startTransfer')}
          </Btn>
        )}
      </div>

      {/* Main Split: Left Saved Task Tree + Right 3-Step Body */}
      <div className="sd-split-2">
        <TransferTaskTree
          tasks={savedTasks}
          activeTaskId={activeSavedId}
          defaultNewName={`${srcConnName} → ${tgtConnName}`}
          onSelect={handleSelectSavedTask}
          onSaveCurrent={handleSaveTask}
          onDelete={handleDeleteSavedTask}
        />

        <div id="transfer-step-body" className="sd-pane-r tr-body scrollon">
          {fingerprintDrift && (
            <div role="alert" className="sd-notice-bar sd-notice-rounded" style={{ marginBottom: 12 }} data-testid="transfer-drift-banner">
              <Icon name="alert-triangle" size={14} style={{ flex: 'none' }} />
              <span className="grow">{t('transferPane.fingerprintDriftWarning')}</span>
              <Btn variant="secondary" size="sm" onClick={() => void runPlan(2)}>
                {t('transferPane.replan')}
              </Btn>
            </div>
          )}

          {error && !fingerprintDrift && (
            <div role="alert" className="sd-notice-bar sd-notice-rounded" style={{ marginBottom: 12 }} data-testid="transfer-error-banner">
              <Icon name="alert-triangle" size={14} style={{ flex: 'none' }} />
              <span>{error}</span>
            </div>
          )}

          {/* ── STEP 1: Source, Target & Objects Selection ── */}
          {step === 1 && (
            <div className="col gap12" style={{ maxWidth: 820 }} data-testid="transfer-step1-body">
              <div className="sd-grid-2">
                <div className="sd-field">
                  <label htmlFor="tr-src-conn">{t('transferPane.sourceConn')}</label>
                  <select
                    id="tr-src-conn"
                    className="sd-select"
                    aria-label="transfer-source-conn"
                    value={srcConnId}
                    onChange={e => {
                      setSrcConnId(e.target.value)
                      setPlan(null)
                    }}
                  >
                    {connOptions.map(c => (
                      <option key={c.connId} value={c.connId}>
                        {c.name} ({c.dbType})
                      </option>
                    ))}
                  </select>
                </div>

                <div className="sd-field">
                  <label htmlFor="tr-tgt-conn">{t('transferPane.targetConn')}</label>
                  <select
                    id="tr-tgt-conn"
                    className="sd-select"
                    aria-label="transfer-target-conn"
                    value={tgtConnId}
                    onChange={e => {
                      setTgtConnId(e.target.value)
                      setPlan(null)
                      setOverwriteConfirm('')
                    }}
                  >
                    <option value="">{t('transferPane.selectConnection')}</option>
                    {connOptions.map(c => (
                      <option key={c.connId} value={c.connId}>
                        {c.name} ({c.dbType})
                      </option>
                    ))}
                  </select>
                </div>

                <div className="sd-field">
                  <label htmlFor="tr-src-schema">{t('transferPane.sourceSchema')}</label>
                  <select
                    id="tr-src-schema"
                    className="sd-select mono"
                    aria-label="transfer-source-schema"
                    value={srcSchema}
                    onChange={e => {
                      const next = e.target.value
                      setSrcSchema(next)
                      const ns = srcSchemas.find(s => s.name === next)
                      setSelectedObjects(new Set([...(ns?.tables.map(tb => tb.name) ?? []), ...(ns?.views.map(v => v.name) ?? [])]))
                      setPlan(null)
                    }}
                  >
                    {srcSchemas.length === 0 && <option value={srcSchema}>{srcSchema || 'default'}</option>}
                    {srcSchemas.map(s => (
                      <option key={s.name} value={s.name}>
                        {s.name}
                      </option>
                    ))}
                  </select>
                </div>

                <div className="sd-field">
                  <label htmlFor="tr-tgt-schema">{t('transferPane.targetSchema')}</label>
                  <select
                    id="tr-tgt-schema"
                    className="sd-select mono"
                    aria-label="transfer-target-schema"
                    value={tgtSchema}
                    onChange={e => {
                      setTgtSchema(e.target.value)
                      setPlan(null)
                      setOverwriteConfirm('')
                    }}
                  >
                    {tgtSchemas.length === 0 && <option value={tgtSchema}>{tgtSchema || 'default'}</option>}
                    {tgtSchemas.map(s => (
                      <option key={s.name} value={s.name}>
                        {s.name}
                      </option>
                    ))}
                  </select>
                </div>
              </div>

              {/* Case conversion & strategy controls */}
              <div className="sd-grid-2">
                <div className="sd-field">
                  <label htmlFor="tr-case-s1">{t('transferPane.caseConversion')}</label>
                  <select
                    id="tr-case-s1"
                    className="sd-select"
                    data-testid="transfer-case-select-s1"
                    value={caseConversion}
                    onChange={e => {
                      setCaseConversion(e.target.value as TransferCaseConversion)
                      setPlan(null)
                    }}
                  >
                    <option value="keep">{t('transferPane.caseKeep')}</option>
                    <option value="lower">{t('transferPane.caseLower')}</option>
                    <option value="upper">{t('transferPane.caseUpper')}</option>
                  </select>
                </div>

                <div className="sd-field">
                  <label htmlFor="tr-strategy-s1">{t('transferPane.defaultStrategy')}</label>
                  <select
                    id="tr-strategy-s1"
                    className="sd-select"
                    data-testid="transfer-strategy-select-s1"
                    value={defaultStrategy}
                    onChange={e => {
                      setDefaultStrategy(e.target.value as TransferStrategy)
                      setPlan(null)
                    }}
                  >
                    <option value="structureAndData">{t('transferPane.strategyStructureAndData')}</option>
                    <option value="structureOnly">{t('transferPane.strategyStructureOnly')}</option>
                    <option value="dataOnly">{t('transferPane.strategyDataOnly')}</option>
                  </select>
                </div>
              </div>

              {/* Structure options */}
              <div className="sd-options-grid">
                <label className="sd-check-item">
                  <input
                    type="checkbox"
                    checked={includeForeignKeys}
                    onChange={e => {
                      setIncludeForeignKeys(e.target.checked)
                      setPlan(null)
                    }}
                  />
                  <span>{t('transferPane.includeForeignKeys')}</span>
                </label>
                <label className="sd-check-item">
                  <input
                    type="checkbox"
                    checked={includeIndexes}
                    onChange={e => {
                      setIncludeIndexes(e.target.checked)
                      setPlan(null)
                    }}
                  />
                  <span>{t('transferPane.includeIndexes')}</span>
                </label>
                <label className="sd-check-item">
                  <input
                    type="checkbox"
                    checked={includeViews}
                    onChange={e => {
                      setIncludeViews(e.target.checked)
                      setPlan(null)
                    }}
                  />
                  <span>{t('transferPane.includeViews')}</span>
                </label>
              </div>

              {/* Selectable objects list */}
              <div className="col gap6">
                <div className="row gap8" style={{ alignItems: 'center', justifyContent: 'space-between' }}>
                  <span style={{ fontSize: 12, fontWeight: 600, color: 'var(--text-secondary)' }}>
                    {t('transferPane.selectObjects')} ({activeSelectedList.length} / {sourceSelectable.length})
                  </span>
                  <div className="row gap8" style={{ alignItems: 'center' }}>
                    <div className="sd-pane-l-search" style={{ margin: 0, width: 200 }}>
                      <Icon name="search" size={12} style={{ color: 'var(--text-faint)' }} />
                      <input
                        value={objSearch}
                        placeholder={t('transferPane.filterObjectsPlaceholder')}
                        onChange={e => setObjSearch(e.target.value)}
                      />
                    </div>
                    <button
                      type="button"
                      className="sd-link-btn"
                      onClick={() => {
                        setSelectedObjects(new Set(sourceSelectable.map(o => o.name)))
                        setPlan(null)
                      }}
                    >
                      {t('transferPane.selectAll')}
                    </button>
                    <button
                      type="button"
                      className="sd-link-btn muted"
                      onClick={() => {
                        setSelectedObjects(new Set())
                        setPlan(null)
                      }}
                    >
                      {t('transferPane.clearAll')}
                    </button>
                  </div>
                </div>

                {filteredSelectable.length === 0 ? (
                  <div
                    style={{
                      padding: 18,
                      borderRadius: 8,
                      border: '1px solid var(--border-hairline)',
                      color: 'var(--text-faint)',
                      fontSize: 12,
                      textAlign: 'center',
                    }}
                  >
                    {t('transferPane.noObjectsInSchema')}
                  </div>
                ) : (
                  <div className="tr-obj-list scrollon" data-testid="transfer-object-list">
                    {filteredSelectable.map(obj => {
                      const checked = selectedObjects.has(obj.name)
                      return (
                        <label key={`${obj.kind}:${obj.name}`} className="tr-obj-item">
                          <input
                            type="checkbox"
                            data-testid={`transfer-obj-check-${obj.name}`}
                            checked={checked}
                            onChange={e => {
                              setSelectedObjects(prev => {
                                const next = new Set(prev)
                                if (e.target.checked) next.add(obj.name)
                                else next.delete(obj.name)
                                return next
                              })
                              setPlan(null)
                            }}
                          />
                          <Icon
                            name={obj.kind === 'view' ? 'eye' : 'table-2'}
                            size={13}
                            style={{ color: 'var(--text-tertiary)', flex: 'none' }}
                          />
                          <span className="mono" style={{ fontWeight: 550 }}>
                            {obj.name}
                          </span>
                          <span className="sd-tag-muted">
                            {obj.kind === 'view'
                              ? t('transferPane.objectKindView')
                              : obj.rowsLabel
                                ? t('transferPane.rowsBadge', { count: obj.rowsLabel })
                                : t('transferPane.objectKindTable')}
                          </span>
                        </label>
                      )
                    })}
                  </div>
                )}
              </div>

              <div className="row gap8">
                <Btn
                  variant="primary"
                  disabled={planning || !srcConnId || !tgtConnId || activeSelectedList.length === 0}
                  testId="transfer-step1-next"
                  onClick={() => void runPlan(2)}
                >
                  {planning ? t('transferPane.planning') : t('transferPane.nextStepMapping')}
                </Btn>
              </div>
            </div>
          )}

          {/* ── STEP 2: Topological Mapping, Per-Table WHERE & DDL Review ── */}
          {step === 2 && plan && (
            <div className="col gap12" data-testid="transfer-step2-body">
              <div className="row gap8" style={{ flexWrap: 'wrap', alignItems: 'center' }}>
                <label className="row gap6" style={{ fontSize: 12, color: 'var(--text-secondary)' }}>
                  <span>{t('transferPane.caseConversion')}:</span>
                  <select
                    className="sd-select"
                    data-testid="transfer-case-select"
                    style={{ height: 28, fontSize: 11.5 }}
                    value={caseConversion}
                    disabled={planning}
                    onChange={e => {
                      const next = e.target.value as TransferCaseConversion
                      setCaseConversion(next)
                      void runPlan(undefined, { caseConversion: next })
                    }}
                  >
                    <option value="keep">{t('transferPane.caseKeep')}</option>
                    <option value="lower">{t('transferPane.caseLower')}</option>
                    <option value="upper">{t('transferPane.caseUpper')}</option>
                  </select>
                </label>

                <Btn
                  variant="secondary"
                  size="sm"
                  icon="refresh-cw"
                  disabled={planning}
                  testId="transfer-replan-btn"
                  onClick={() => void runPlan()}
                >
                  {t('transferPane.replan')}
                </Btn>

                {plan.sameInstanceFastPath && (
                  <span className="sd-tag-muted" style={{ marginLeft: 'auto' }} data-testid="transfer-fastpath-hint">
                    <Icon name="zap" size={11} />
                    {t('transferPane.fastPathBadge')}
                  </span>
                )}
              </div>

              {plan.warnings.length > 0 && (
                <div className="col gap4">
                  {plan.warnings.map((w, i) => (
                    <div key={i} className="sd-receipt-ok" style={{ fontSize: 11.5 }}>
                      <Icon name="info" size={13} style={{ color: 'var(--text-tertiary)', flex: 'none' }} />
                      <span>{w}</span>
                    </div>
                  ))}
                </div>
              )}

              <div className="tr-plan-table-wrap">
                <table className="tr-plan-table" data-testid="transfer-plan-table">
                  <thead>
                    <tr>
                      <th style={{ width: 36 }}>{t('transferPane.colOrder')}</th>
                      <th style={{ minWidth: 160 }}>{t('transferPane.colObject')}</th>
                      <th style={{ width: 132 }}>{t('transferPane.colStrategy')}</th>
                      <th>{t('transferPane.colTypeMapping')}</th>
                      <th style={{ width: 84 }} className="num-r">
                        {t('transferPane.colRows')}
                      </th>
                      <th style={{ width: 92 }}>{t('transferPane.colStatus')}</th>
                    </tr>
                  </thead>
                  <tbody>
                    {plan.orderedObjects.map(obj => {
                      const hasFilter = Boolean(tableFilters[obj.sourceName]?.trim() || obj.whereClause)
                      const isReviewed = reviewedObjects.has(obj.sourceName)
                      const needsReviewNow = obj.needsReview && !isReviewed
                      return (
                        <tr key={`${obj.kind}:${obj.sourceName}`} data-testid={`transfer-plan-row-${obj.sourceName}`}>
                          <td className="mono">{obj.order}</td>
                          <td>
                            <div className="row" style={{ alignItems: 'center', flexWrap: 'wrap', gap: 4 }}>
                              <span className="mono" style={{ fontWeight: 600 }}>
                                {obj.sourceName}
                              </span>
                              {obj.targetName !== obj.sourceName && (
                                <span className="mono" style={{ fontSize: 11, color: 'var(--text-tertiary)' }}>
                                  → {obj.targetName}
                                </span>
                              )}
                              {obj.kind === 'table' && (
                                <button
                                  type="button"
                                  data-testid={`transfer-where-btn-${obj.sourceName}`}
                                  className={`tr-where-chip mono${hasFilter ? ' active' : ''}`}
                                  title={tableFilters[obj.sourceName] || obj.whereClause || t('transferPane.whereButton')}
                                  onClick={() => openWhereModal(obj.sourceName)}
                                >
                                  <Icon name="filter" size={10} />
                                  {hasFilter
                                    ? `WHERE: ${(tableFilters[obj.sourceName] || obj.whereClause || '').slice(0, 28)}`
                                    : t('transferPane.whereButton')}
                                </button>
                              )}
                            </div>
                          </td>
                          <td>
                            {obj.kind === 'view' ? (
                              <span style={{ color: 'var(--text-secondary)', fontSize: 11.5 }}>
                                {t('transferPane.strategyStructureOnly')}
                              </span>
                            ) : (
                              <select
                                className="sd-select"
                                aria-label={`strategy-${obj.sourceName}`}
                                style={{ height: 26, fontSize: 11.5, width: '100%' }}
                                value={strategyOverrides[obj.sourceName] ?? obj.strategy}
                                onChange={e => {
                                  const nextStrat = e.target.value as TransferStrategy
                                  const nextMap = { ...strategyOverrides, [obj.sourceName]: nextStrat }
                                  setStrategyOverrides(nextMap)
                                  void runPlan(undefined, { strategyOverrides: nextMap })
                                }}
                              >
                                <option value="structureAndData">{t('transferPane.strategyStructureAndData')}</option>
                                <option value="structureOnly">{t('transferPane.strategyStructureOnly')}</option>
                                <option value="dataOnly">{t('transferPane.strategyDataOnly')}</option>
                              </select>
                            )}
                          </td>
                          <td className="mono" style={{ fontSize: 11.5, color: 'var(--text-secondary)' }}>
                            {obj.typeMappingSummary}
                          </td>
                          <td className="mono num-r">
                            {obj.estimatedRows != null ? obj.estimatedRows.toLocaleString() : '—'}
                          </td>
                          <td>
                            {needsReviewNow ? (
                              <button
                                type="button"
                                className="tr-review-pill"
                                data-testid={`transfer-review-ddl-${obj.sourceName}`}
                                onClick={() => setDdlReviewObj(obj)}
                              >
                                {t('transferPane.statusNeedsReview')}
                              </button>
                            ) : (
                              <button
                                type="button"
                                className="tr-ready-pill"
                                data-testid={`transfer-view-ddl-${obj.sourceName}`}
                                onClick={() => setDdlReviewObj(obj)}
                              >
                                {isReviewed ? t('transferPane.statusReviewed') : t('transferPane.statusReady')}
                              </button>
                            )}
                          </td>
                        </tr>
                      )
                    })}
                  </tbody>
                </table>
              </div>

              <div className="row gap8">
                <Btn variant="secondary" onClick={() => setStep(1)}>
                  {t('transferPane.step1')}
                </Btn>
                <Btn variant="primary" testId="transfer-step2-next" onClick={() => setStep(3)}>
                  {t('transferPane.nextStepExecute')}
                </Btn>
              </div>
            </div>
          )}

          {/* ── STEP 3: Execution Mode, Overwrite Gate, Guard & Live Job Progress ── */}
          {step === 3 && plan && (
            <div className="col gap12" style={{ maxWidth: 740 }} data-testid="transfer-step3-body">
              {unreviewedCount > 0 && (
                <div className="sd-receipt-ok" style={{ fontSize: 12 }}>
                  <Icon name="alert-triangle" size={14} style={{ color: 'var(--signal-amber)', flex: 'none' }} />
                  <span>{t('transferPane.unreviewedWarning', { count: unreviewedCount })}</span>
                </div>
              )}

              {plan.sameInstanceFastPath && mode !== 'upsert' && (
                <div className="sd-receipt-ok" style={{ fontSize: 12 }}>
                  <Icon name="zap" size={14} style={{ color: 'var(--accent-primary)', flex: 'none' }} />
                  <span>{t('transferPane.sameInstanceFastPath')}</span>
                </div>
              )}

              <div className="col gap6">
                <span style={{ fontSize: 12, fontWeight: 600, color: 'var(--text-secondary)' }}>
                  {t('transferPane.writeMode')}
                </span>
                <div className="tr-mode-row">
                  {availableModes.map(m => (
                    <button
                      key={m}
                      type="button"
                      data-testid={`transfer-mode-${m}`}
                      className={`tr-mode-btn${m === 'overwrite' ? ' danger' : ''}`}
                      aria-pressed={mode === m}
                      disabled={running}
                      onClick={() => {
                        setMode(m)
                        setOverwriteConfirm('')
                      }}
                    >
                      {t(
                        m === 'append'
                          ? 'transferPane.modeAppend'
                          : m === 'overwrite'
                            ? 'transferPane.modeOverwrite'
                            : 'transferPane.modeUpsert',
                      )}
                    </button>
                  ))}
                </div>
              </div>

              {mode === 'overwrite' && (
                <div className="col gap8">
                  <div className="sd-notice-bar sd-notice-rounded">
                    <Icon name="alert-triangle" size={14} style={{ flex: 'none' }} />
                    <span>{t('transferPane.overwriteWarning')}</span>
                  </div>
                  <div className="sd-field">
                    <label htmlFor="tr-overwrite-confirm">
                      {t('transferPane.overwriteConfirmLabel', { target: overwriteConfirmTarget })}
                    </label>
                    <input
                      id="tr-overwrite-confirm"
                      className="sd-input mono"
                      data-testid="transfer-overwrite-confirm"
                      aria-label="transfer-destructive-confirm"
                      value={overwriteConfirm}
                      disabled={running}
                      onChange={e => setOverwriteConfirm(e.target.value)}
                    />
                  </div>
                </div>
              )}

              {/* Live progress card synced with #pop-jobs */}
              {(running || liveJob || receipt) && (
                <div className="tr-progress-card col gap8" data-testid="transfer-progress-card">
                  <div className="row" style={{ justifyContent: 'space-between', alignItems: 'center', gap: 8 }}>
                    <span id="transfer-prog-title" style={{ fontSize: 12.5, fontWeight: 600 }}>
                      {receipt?.status === 'done'
                        ? t('transferPane.doneTitle', {
                            rows: receipt.rowsTransferred.toLocaleString(),
                            objects: receipt.objectsCompleted,
                          })
                        : liveJob?.status === 'cancelled'
                          ? t('transferPane.cancelledStatus')
                          : phaseText}
                    </span>
                    <div className="row gap8" style={{ alignItems: 'center' }}>
                      <span id="transfer-prog-pct" className="mono" style={{ fontSize: 11.5, color: 'var(--text-secondary)' }}>
                        {progressPct}%
                      </span>
                      {running && activeOpId && (
                        <Btn
                          variant="secondary"
                          size="sm"
                          testId="transfer-cancel-btn"
                          onClick={() => void requestCancelDataJob(activeOpId)}
                        >
                          {t('transferPane.cancelTransfer')}
                        </Btn>
                      )}
                    </div>
                  </div>
                  <div className="tr-prog-track">
                    <div
                      id="transfer-prog-fill"
                      className="tr-prog-fill"
                      style={{ width: `${progressPct}%` }}
                    />
                  </div>
                  <div className="row" style={{ justifyContent: 'space-between', fontSize: 11, color: 'var(--text-tertiary)' }}>
                    <span className="mono">
                      {liveJob?.totalRows
                        ? t('transferPane.progressRowsTotal', {
                            processed: liveJob.processedRows.toLocaleString(),
                            total: liveJob.totalRows.toLocaleString(),
                          })
                        : t('transferPane.progressRows', {
                            processed: (receipt?.rowsTransferred ?? liveJob?.processedRows ?? 0).toLocaleString(),
                          })}
                    </span>
                    <span>{t('transferPane.openJobsHint')}</span>
                  </div>
                </div>
              )}

              <div className="row gap8">
                <Btn
                  variant="secondary"
                  disabled={running}
                  onClick={() => {
                    setStep(2)
                    setOverwriteConfirm('')
                  }}
                >
                  {t('transferPane.step2')}
                </Btn>
                <Btn
                  variant={mode === 'overwrite' ? 'danger' : 'primary'}
                  icon="arrow-right"
                  disabled={executeDisabled}
                  testId="transfer-execute-btn"
                  onClick={() => void handleExecuteTransfer()}
                >
                  {t('transferPane.startTransfer')}
                </Btn>
              </div>
            </div>
          )}
        </div>
      </div>

      {/* Per-table WHERE Filter Modal */}
      {whereModalTable && (
        <div
          className="tr-modal-backdrop"
          data-modal-backdrop="true"
          data-testid="transfer-where-modal"
          role="dialog"
          aria-modal="true"
          aria-label={t('transferPane.whereModalTitle', { table: whereModalTable })}
          onMouseDown={e => {
            if (e.target === e.currentTarget) setWhereModalTable(null)
          }}
        >
          <div className="tr-modal-card" style={{ width: 'min(520px, 100%)' }}>
            <div className="tr-modal-hd">
              <strong style={{ fontSize: 13 }}>
                {t('transferPane.whereModalTitle', { table: whereModalTable })}
              </strong>
              <button
                type="button"
                className="icon-btn bare"
                style={{ width: 24, height: 24 }}
                aria-label={t('transferPane.close')}
                onClick={() => setWhereModalTable(null)}
              >
                <Icon name="x" size={14} />
              </button>
            </div>
            <div className="tr-modal-bd">
              <div className="sd-field">
                <label className="mono" htmlFor="tr-where-in">
                  WHERE
                </label>
                <input
                  id="tr-where-in"
                  className="sd-input mono"
                  data-testid="transfer-where-input"
                  value={whereModalDraft}
                  placeholder={t('transferPane.wherePlaceholder')}
                  autoFocus
                  onChange={e => setWhereModalDraft(e.target.value)}
                  onKeyDown={e => {
                    if (e.key === 'Enter') void saveWhereModal()
                    else if (e.key === 'Escape') setWhereModalTable(null)
                  }}
                />
              </div>
              <p style={{ margin: 0, fontSize: 11.5, color: 'var(--text-tertiary)', lineHeight: 1.55 }}>
                {t('transferPane.whereHint')}
              </p>
            </div>
            <div className="tr-modal-ft">
              {whereModalDraft.trim() && (
                <Btn
                  variant="ghost"
                  style={{ marginRight: 'auto' }}
                  onClick={() => setWhereModalDraft('')}
                >
                  {t('transferPane.whereClear')}
                </Btn>
              )}
              <Btn
                variant="ghost"
                testId="transfer-where-cancel"
                onClick={() => setWhereModalTable(null)}
              >
                {t('transferPane.cancel')}
              </Btn>
              <Btn
                variant="primary"
                testId="transfer-where-save"
                onClick={() => void saveWhereModal()}
              >
                {t('transferPane.confirm')}
              </Btn>
            </div>
          </div>
        </div>
      )}

      {/* Cross-Engine / View DDL Review Modal */}
      {ddlReviewObj && (
        <div
          className="tr-modal-backdrop"
          data-modal-backdrop="true"
          data-testid="transfer-ddl-review-modal"
          role="dialog"
          aria-modal="true"
          aria-label={t('transferPane.ddlReviewTitle', { name: ddlReviewObj.targetName })}
          onMouseDown={e => {
            if (e.target === e.currentTarget) setDdlReviewObj(null)
          }}
        >
          <div className="tr-modal-card">
            <div className="tr-modal-hd">
              <strong style={{ fontSize: 13 }}>
                {t('transferPane.ddlReviewTitle', { name: ddlReviewObj.targetName })}
              </strong>
              <button
                type="button"
                className="icon-btn bare"
                style={{ width: 24, height: 24 }}
                aria-label={t('transferPane.close')}
                onClick={() => setDdlReviewObj(null)}
              >
                <Icon name="x" size={14} />
              </button>
            </div>
            <div className="tr-modal-bd">
              {ddlReviewObj.reviewReasons.length > 0 && (
                <div className="col gap4">
                  {ddlReviewObj.reviewReasons.map((reason, idx) => (
                    <div key={idx} className="sd-notice-bar sd-notice-rounded">
                      <Icon name="alert-triangle" size={13} style={{ flex: 'none' }} />
                      <span>{reason}</span>
                    </div>
                  ))}
                </div>
              )}
              <pre className="sd-code-box mono" data-testid="transfer-ddl-code">
                {[...ddlReviewObj.ddlStatements, ...ddlReviewObj.indexStatements].join('\n\n') ||
                  t('transferPane.ddlNoStatements')}
              </pre>
            </div>
            <div className="tr-modal-ft">
              <Btn variant="ghost" onClick={() => setDdlReviewObj(null)}>
                {t('transferPane.close')}
              </Btn>
              <Btn
                variant="primary"
                testId="transfer-ddl-confirm"
                onClick={() => {
                  setReviewedObjects(prev => {
                    const next = new Set(prev)
                    next.add(ddlReviewObj.sourceName)
                    return next
                  })
                  setDdlReviewObj(null)
                }}
              >
                {t('transferPane.ddlReviewConfirm')}
              </Btn>
            </div>
          </div>
        </div>
      )}
    </div>
  )
}
