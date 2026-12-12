/* Cross-connection Schema Diff workbench pane (WU-11, aligned 1:1 with prototype `#docpane-diff`).
 *
 * Features:
 * - 3-step Stepper: 1. Source & Target -> 2. Diff & DDL -> 3. Deploy Plan
 * - Source <-> Target direction swap
 * - Table regex filter, table alias/rename mappings, comparison options, and secret-free saved presets
 * - Left checkable object list strictly separated from click-to-preview
 * - Real-time destructive impact risk banner synced with checked objects
 * - Horizontally scrollable word-level side-by-side DDL diff (`SideBySideDdlDiff`)
 * - Step 3 Sync Script / Rollback Script dual tabs + `missingRollbackObjects` irreversible warning bar
 * - Tamper-proof deploy via `deploySchemaSync(diffId, planId, targetFingerprint)` guarded by `useWriteGuard({ risk: 'high' })` */

import { useEffect, useMemo, useRef, useState } from 'react'
import { useTranslation } from 'react-i18next'
import { Icon } from '../Icon'
import { useCopyFeedback } from '../useCopyFeedback'
import { useWriteGuard } from '../dbviews/WriteUnlockModal'
import { SideBySideDdlDiff } from './SideBySideDdlDiff'
import { useData } from '../../state/DataContext'
import { useActiveDbConnections } from '../../state/dbConnections'
import { useReportDatabaseWork } from '../../state/databaseDraftWork'
import {
  loadSchemaDiffConfigs,
  saveSchemaDiffConfig,
  deleteSchemaDiffConfig,
  type SchemaDiffConfig,
} from '../../state/schemaDiffConfigs'
import {
  getSchema,
  preferredNamespace,
  prepareSchemaDiff,
  buildSchemaSyncPlan,
  deploySchemaSync,
  dbErrKind,
  dbErrMsg,
  type SchemaDiffObject,
  type SchemaDiffOptions,
  type SchemaDiffSnapshot,
  type SchemaSyncPlan,
  type SchemaSyncDeployResult,
} from '../../services/db'
import type { Connection, SchemaNamespace } from '../../services/types'

export interface SchemaDiffPaneProps {
  connId: string
  conn: Connection
  schemas: SchemaNamespace[]
  initialSchema?: string
  onDeployed?: () => void
}

interface TableMappingRow {
  id: string
  source: string
  target: string
}

export function SchemaDiffPane({
  connId,
  conn,
  schemas,
  initialSchema,
  onDeployed,
}: SchemaDiffPaneProps) {
  const { t } = useTranslation()
  const D = useData()
  const guard = useWriteGuard()
  const activeConns = useActiveDbConnections()

  // Build connection candidates (always include current workbench connection even in mock/test paths).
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

  const defaultSrcSchema = initialSchema || preferredNamespace(schemas.map(s => s.name)) || 'public'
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

  // Options & filters
  const [tableFilterRegex, setTableFilterRegex] = useState('')
  const [mappingRows, setMappingRows] = useState<TableMappingRow[]>([])
  const [ignoreComments, setIgnoreComments] = useState(true)
  const [ignoreAutoIncrement, setIgnoreAutoIncrement] = useState(true)
  const [ignoreColumnOrder, setIgnoreColumnOrder] = useState(false)
  const [ignoreCase, setIgnoreCase] = useState(false)
  const [includeViews, setIncludeViews] = useState(true)
  const [includeTriggers, setIncludeTriggers] = useState(true)
  const [includeSequences, setIncludeSequences] = useState(true)
  const [includeFunctions, setIncludeFunctions] = useState(true)
  const [enableRollback, setEnableRollback] = useState(true)

  // Saved non-secret presets
  const [presets, setPresets] = useState<SchemaDiffConfig[]>(() => loadSchemaDiffConfigs())
  const [presetName, setPresetName] = useState('')

  // Step 2 & 3 runtime state
  const [busy, setBusy] = useState(false)
  const [error, setError] = useState<string | null>(null)
  const [fingerprintDrift, setFingerprintDrift] = useState(false)
  const [snapshot, setSnapshot] = useState<SchemaDiffSnapshot | null>(null)
  const [activeObjId, setActiveObjId] = useState<string | null>(null)
  const [selectedIds, setSelectedIds] = useState<Set<string>>(() => new Set())
  const [objFilter, setObjFilter] = useState('')

  const [plan, setPlan] = useState<SchemaSyncPlan | null>(null)
  const [scriptTab, setScriptTab] = useState<'sync' | 'rollback'>('sync')
  const [deploying, setDeploying] = useState(false)
  const [deployReceipt, setDeployReceipt] = useState<SchemaSyncDeployResult | null>(null)

  const opSeq = useRef(0)

  useReportDatabaseWork('schema_diff', step === 3 && !!plan && !deployReceipt, busy || deploying)

  // Keep source schemas synced when connId matches workbench connection, else fetch via getSchema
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
        setSrcSchema(cur =>
          res.schemas.some(s => s.name === cur)
            ? cur
            : preferredNamespace(res.schemas.map(s => s.name), undefined, res.defaultNamespace),
        )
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
    if (!tgtConnId) return
    void getSchema(tgtConnId)
      .then(res => {
        if (!alive) return
        setTgtSchemas(res.schemas)
        setTgtSchema(cur =>
          res.schemas.some(s => s.name === cur)
            ? cur
            : preferredNamespace(res.schemas.map(s => s.name), undefined, res.defaultNamespace),
        )
      })
      .catch(() => {
        if (alive) setTgtSchemas([])
      })
    return () => {
      alive = false
    }
  }, [tgtConnId, connId, schemas])

  const srcConnInfo = connOptions.find(c => c.connId === srcConnId)
  const tgtConnInfo = connOptions.find(c => c.connId === tgtConnId)
  const srcConnName = srcConnInfo?.name ?? conn.name
  const tgtConnName = tgtConnInfo?.name ?? conn.name
  const tgtProfile: Connection | undefined =
    (tgtConnInfo?.profileId ? D.byId[tgtConnInfo.profileId] : undefined) ??
    (tgtConnId === connId ? conn : undefined)

  const dirLabel = `${srcConnName}/${srcSchema || 'default'} → ${tgtConnName}/${tgtSchema || 'default'}`

  function buildOptionsPayload(): SchemaDiffOptions {
    const mappings: Record<string, string> = {}
    for (const row of mappingRows) {
      const s = row.source.trim()
      const tg = row.target.trim()
      if (s && tg) mappings[s] = tg
    }
    return {
      ...(tableFilterRegex.trim() ? { tableFilterRegex: tableFilterRegex.trim() } : {}),
      ...(Object.keys(mappings).length > 0 ? { tableMappings: mappings } : {}),
      ignoreComments,
      ignoreAutoIncrement,
      ignoreColumnOrder,
      ignoreCase,
      includeViews,
      includeTriggers,
      includeSequences,
      includeFunctions,
    }
  }

  async function runCompare(
    overrideSrcConn = srcConnId,
    overrideSrcSchema = srcSchema,
    overrideTgtConn = tgtConnId,
    overrideTgtSchema = tgtSchema,
    overrideMappings = mappingRows,
  ) {
    if (!overrideSrcConn || !overrideTgtConn) return
    const seq = ++opSeq.current
    setBusy(true)
    setError(null)
    setFingerprintDrift(false)
    setPlan(null)
    setDeployReceipt(null)
    try {
      const mappings: Record<string, string> = {}
      for (const row of overrideMappings) {
        const s = row.source.trim()
        const tg = row.target.trim()
        if (s && tg) mappings[s] = tg
      }
      const opts: SchemaDiffOptions = {
        ...buildOptionsPayload(),
        ...(Object.keys(mappings).length > 0 ? { tableMappings: mappings } : { tableMappings: undefined }),
      }
      const snap = await prepareSchemaDiff(
        overrideSrcConn,
        overrideSrcSchema,
        overrideTgtConn,
        overrideTgtSchema,
        opts,
      )
      if (seq !== opSeq.current) return
      setSnapshot(snap)
      setSelectedIds(new Set(snap.objects.map(o => o.id)))
      setActiveObjId(snap.objects[0]?.id ?? null)
      setStep(2)
    } catch (err) {
      if (seq !== opSeq.current) return
      setError(dbErrMsg(err))
    } finally {
      if (seq === opSeq.current) setBusy(false)
    }
  }

  function swapDirection() {
    const nextSrcConn = tgtConnId
    const nextSrcSchema = tgtSchema
    const nextTgtConn = srcConnId
    const nextTgtSchema = srcSchema
    const flippedMappings = mappingRows.map(r => ({ ...r, source: r.target, target: r.source }))

    setSrcConnId(nextSrcConn)
    setSrcSchema(nextSrcSchema)
    setTgtConnId(nextTgtConn)
    setTgtSchema(nextTgtSchema)
    setMappingRows(flippedMappings)
    setPlan(null)
    setDeployReceipt(null)
    setError(null)
    setFingerprintDrift(false)

    if (step > 1 && nextSrcConn && nextTgtConn) {
      void runCompare(nextSrcConn, nextSrcSchema, nextTgtConn, nextTgtSchema, flippedMappings)
    } else {
      setSnapshot(null)
    }
  }

  async function runBuildPlan() {
    if (!snapshot || selectedIds.size === 0) return
    const seq = ++opSeq.current
    setBusy(true)
    setError(null)
    setFingerprintDrift(false)
    setDeployReceipt(null)
    try {
      const orderedSelection = snapshot.objects
        .filter(o => selectedIds.has(o.id))
        .map(o => o.id)
      const built = await buildSchemaSyncPlan(snapshot.diffId, orderedSelection, enableRollback)
      if (seq !== opSeq.current) return
      setPlan(built)
      setScriptTab('sync')
      setStep(3)
    } catch (err) {
      if (seq !== opSeq.current) return
      setError(dbErrMsg(err))
    } finally {
      if (seq === opSeq.current) setBusy(false)
    }
  }

  async function runDeploy() {
    if (!plan || deploying) return
    setDeploying(true)
    setError(null)
    setFingerprintDrift(false)
    try {
      const outcome = await guard.runGuarded(
        {
          connId: tgtConnId,
          connName: tgtConnName,
          actionLabel: t('schemaDiff.deployActionLabel', { target: `${tgtConnName}/${tgtSchema}` }),
          risk: 'high',
          readOnly: tgtProfile?.readOnly,
          isProduction: tgtProfile?.prod,
          savePassword: tgtProfile?.savePassword,
        },
        () => deploySchemaSync(plan.diffId, plan.planId, plan.targetFingerprint),
      )
      if (!outcome.executed || !outcome.result) return
      setDeployReceipt(outcome.result)
      onDeployed?.()
    } catch (err) {
      if (dbErrKind(err) === 'FingerprintMismatch') {
        setFingerprintDrift(true)
      }
      setError(dbErrMsg(err))
    } finally {
      setDeploying(false)
    }
  }

  function handleNext() {
    if (step === 1) void runCompare()
    else if (step === 2) void runBuildPlan()
    else void runDeploy()
  }

  function toggleObjectChecked(id: string, checked: boolean) {
    setSelectedIds(prev => {
      const next = new Set(prev)
      if (checked) next.add(id)
      else next.delete(id)
      return next
    })
    setPlan(null)
    setDeployReceipt(null)
  }

  function handleSavePreset() {
    const label = presetName.trim() || `${srcConnName}/${srcSchema} → ${tgtConnName}/${tgtSchema}`
    const mappings: Record<string, string> = {}
    for (const r of mappingRows) {
      if (r.source.trim() && r.target.trim()) mappings[r.source.trim()] = r.target.trim()
    }
    saveSchemaDiffConfig({
      id: `sdcfg-${Date.now()}`,
      name: label,
      sourceProfileId: srcConnInfo?.profileId ?? conn.id,
      sourceSchema: srcSchema,
      targetProfileId: tgtConnInfo?.profileId ?? conn.id,
      targetSchema: tgtSchema,
      tableFilterRegex,
      tableMappings: mappings,
      ignoreComments,
      ignoreAutoIncrement,
      ignoreColumnOrder,
      ignoreCase,
      includeViews,
      includeTriggers,
      includeSequences,
      includeFunctions,
    })
    setPresetName('')
    setPresets(loadSchemaDiffConfigs())
  }

  function applyPreset(cfg: SchemaDiffConfig) {
    const matchedSrc = connOptions.find(c => c.profileId === cfg.sourceProfileId)
    const matchedTgt = connOptions.find(c => c.profileId === cfg.targetProfileId)
    if (matchedSrc) setSrcConnId(matchedSrc.connId)
    if (matchedTgt) setTgtConnId(matchedTgt.connId)
    if (cfg.sourceSchema) setSrcSchema(cfg.sourceSchema)
    if (cfg.targetSchema) setTgtSchema(cfg.targetSchema)
    setTableFilterRegex(cfg.tableFilterRegex || '')
    setMappingRows(
      Object.entries(cfg.tableMappings ?? {}).map(([s, tg], idx) => ({
        id: `m-${idx}-${s}`,
        source: s,
        target: tg,
      })),
    )
    setIgnoreComments(cfg.ignoreComments)
    setIgnoreAutoIncrement(cfg.ignoreAutoIncrement)
    setIgnoreColumnOrder(cfg.ignoreColumnOrder)
    setIgnoreCase(cfg.ignoreCase)
    setIncludeViews(cfg.includeViews)
    setIncludeTriggers(cfg.includeTriggers)
    setIncludeSequences(cfg.includeSequences)
    setIncludeFunctions(cfg.includeFunctions)
  }

  // Real-time destructive risk reasons linked strictly to currently checked objects!
  const checkedDestructiveReasons = useMemo(() => {
    if (!snapshot) return []
    const reasons: string[] = []
    for (const obj of snapshot.objects) {
      if (selectedIds.has(obj.id) && obj.destructive) {
        if (obj.destructiveReasons.length > 0) reasons.push(...obj.destructiveReasons)
        else reasons.push(obj.summary)
      }
    }
    return reasons
  }, [snapshot, selectedIds])

  const visibleObjects: SchemaDiffObject[] = useMemo(() => {
    if (!snapshot) return []
    const q = objFilter.trim().toLowerCase()
    if (!q) return snapshot.objects
    return snapshot.objects.filter(
      o =>
        o.name.toLowerCase().includes(q) ||
        o.objectType.toLowerCase().includes(q) ||
        o.summary.toLowerCase().includes(q),
    )
  }, [snapshot, objFilter])

  const activeObj = useMemo(() => {
    if (!snapshot) return null
    return snapshot.objects.find(o => o.id === activeObjId) ?? snapshot.objects[0] ?? null
  }, [snapshot, activeObjId])

  const scriptText = useMemo(() => {
    if (!plan) return ''
    const stmts = scriptTab === 'sync' ? plan.orderedStatements : plan.rollbackStatements
    if (stmts.length === 0) {
      return scriptTab === 'rollback'
        ? `-- ${t('schemaDiff.noReversibleRollback')}`
        : `-- ${t('schemaDiff.noStatements')}`
    }
    const body = stmts.join('\n\n')
    if (plan.transactionalDdl) {
      return `BEGIN;\n\n${body}\n\nCOMMIT;`
    }
    return body
  }, [plan, scriptTab, t])

  const { copy: copyScript, copied: scriptCopied } = useCopyFeedback(scriptText)

  function tagForObject(obj: SchemaDiffObject): { label: string; danger: boolean } {
    if (obj.destructive) return { label: t('schemaDiff.tagRisk'), danger: true }
    if (obj.changeKind === 'added') return { label: t('schemaDiff.tagAdded'), danger: false }
    if (obj.changeKind === 'removed') return { label: t('schemaDiff.tagRemoved'), danger: false }
    return { label: t('schemaDiff.tagModified'), danger: false }
  }

  const nextDisabled =
    busy ||
    deploying ||
    (step === 1 && (!srcConnId || !tgtConnId)) ||
    (step === 2 && selectedIds.size === 0) ||
    (step === 3 && (!plan || plan.orderedStatements.length === 0 || !!deployReceipt))

  const nextLabel =
    step === 1
      ? busy
        ? t('schemaDiff.comparing')
        : t('schemaDiff.startCompare')
      : step === 2
        ? busy
          ? t('schemaDiff.buildingPlan')
          : t('schemaDiff.buildPlanCount', { count: selectedIds.size })
        : deploying
          ? t('schemaDiff.deploying')
          : t('schemaDiff.executeDeploy')

  return (
    <div id="docpane-diff" data-testid="schema-diff-pane" className="col grow sd-root">
      {/* 3-Step Stepper Header */}
      <div className="sd-stepper" id="diff-stepper" data-testid="diff-stepper">
        <button
          type="button"
          data-testid="diff-step-1"
          className={`sd-step-item ${step === 1 ? 'on' : 'done'}`}
          onClick={() => setStep(1)}
        >
          <span className="sd-step-num">
            {step > 1 ? <Icon name="check" size={11} /> : '1'}
          </span>
          <span>{t('schemaDiff.stepSourceTarget')}</span>
        </button>
        <Icon name="chevron-right" size={12} style={{ color: 'var(--text-disabled)', flex: 'none' }} />
        <button
          type="button"
          data-testid="diff-step-2"
          disabled={!snapshot}
          className={`sd-step-item ${step === 2 ? 'on' : step > 2 ? 'done' : ''}`}
          onClick={() => snapshot && setStep(2)}
        >
          <span className="sd-step-num">
            {step > 2 ? <Icon name="check" size={11} /> : '2'}
          </span>
          <span>{t('schemaDiff.stepDiffDdl')}</span>
        </button>
        <Icon name="chevron-right" size={12} style={{ color: 'var(--text-disabled)', flex: 'none' }} />
        <button
          type="button"
          data-testid="diff-step-3"
          disabled={!plan}
          className={`sd-step-item ${step === 3 ? 'on' : ''}`}
          onClick={() => plan && setStep(3)}
        >
          <span className="sd-step-num">3</span>
          <span>{t('schemaDiff.stepDeployPlan')}</span>
        </button>

        <div className="grow" />

        <span
          id="diff-dir-label"
          data-testid="diff-dir-label"
          className="mono ell sd-dir-label"
          title={dirLabel}
        >
          {dirLabel}
        </span>
        <button
          type="button"
          className="icon-btn bare"
          data-testid="diff-swap-btn"
          style={{ width: 24, height: 24, flex: 'none' }}
          title={t('schemaDiff.swapDirection')}
          aria-label={t('schemaDiff.swapDirection')}
          disabled={busy || deploying}
          onClick={swapDirection}
        >
          <Icon name="arrow-left-right" size={13} />
        </button>
        {step > 1 && (
          <button
            type="button"
            id="diff-prev-btn"
            data-testid="diff-prev-btn"
            className="btn sm btn-ghost"
            disabled={busy || deploying}
            onClick={() => setStep(prev => (prev === 3 ? 2 : 1))}
          >
            {t('schemaDiff.prevStep')}
          </button>
        )}
        <button
          type="button"
          id="diff-next-btn"
          data-testid="diff-next-btn"
          className="btn sm btn-primary"
          disabled={nextDisabled}
          onClick={handleNext}
        >
          {nextLabel}
        </button>
      </div>

      {/* Inline Error / TOCTOU Fingerprint Drift Banner */}
      {error && (
        <div
          className="sd-notice-bar"
          role="alert"
          data-testid={fingerprintDrift ? 'diff-fingerprint-error' : 'diff-error-banner'}
        >
          <Icon name="alert-triangle" size={13} style={{ flex: 'none' }} />
          <span className="grow">
            {fingerprintDrift ? t('schemaDiff.fingerprintDriftNotice', { msg: error }) : error}
          </span>
          {fingerprintDrift && (
            <button
              type="button"
              className="btn sm btn-secondary"
              onClick={() => void runCompare()}
            >
              <Icon name="refresh-cw" size={12} />
              {t('schemaDiff.recompareNow')}
            </button>
          )}
        </div>
      )}

      {/* STEP 1: Source & Target Configuration */}
      {step === 1 && (
        <div className="sd-step1 scrollon">
          <div className="sd-config-wrap col gap12">
            <div className="sd-grid-2">
              <div className="sd-field">
                <label htmlFor="sd-src-conn">{t('schemaDiff.sourceConn')}</label>
                <select
                  id="sd-src-conn"
                  data-testid="diff-src-conn"
                  className="sd-select"
                  value={srcConnId}
                  onChange={e => setSrcConnId(e.target.value)}
                >
                  {connOptions.map(c => (
                    <option key={c.connId} value={c.connId}>
                      {c.name} ({c.dbType})
                    </option>
                  ))}
                </select>
              </div>
              <div className="sd-field">
                <label htmlFor="sd-tgt-conn">{t('schemaDiff.targetConn')}</label>
                <select
                  id="sd-tgt-conn"
                  data-testid="diff-tgt-conn"
                  className="sd-select"
                  value={tgtConnId}
                  onChange={e => setTgtConnId(e.target.value)}
                >
                  {connOptions.map(c => (
                    <option key={c.connId} value={c.connId}>
                      {c.name} ({c.dbType})
                    </option>
                  ))}
                </select>
              </div>
              <div className="sd-field">
                <label htmlFor="sd-src-schema">{t('schemaDiff.sourceSchema')}</label>
                <select
                  id="sd-src-schema"
                  data-testid="diff-src-schema"
                  className="sd-select mono"
                  value={srcSchema}
                  onChange={e => setSrcSchema(e.target.value)}
                >
                  {(srcSchemas.length ? srcSchemas : [{ name: srcSchema || 'public' }]).map(s => (
                    <option key={s.name} value={s.name}>
                      {s.name}
                    </option>
                  ))}
                </select>
              </div>
              <div className="sd-field">
                <label htmlFor="sd-tgt-schema">{t('schemaDiff.targetSchema')}</label>
                <select
                  id="sd-tgt-schema"
                  data-testid="diff-tgt-schema"
                  className="sd-select mono"
                  value={tgtSchema}
                  onChange={e => setTgtSchema(e.target.value)}
                >
                  {(tgtSchemas.length ? tgtSchemas : [{ name: tgtSchema || 'public' }]).map(s => (
                    <option key={s.name} value={s.name}>
                      {s.name}
                    </option>
                  ))}
                </select>
              </div>
            </div>

            <div className="sd-field">
              <label htmlFor="sd-regex">{t('schemaDiff.tableFilterRegex')}</label>
              <input
                id="sd-regex"
                data-testid="diff-regex-input"
                className="sd-input mono"
                value={tableFilterRegex}
                onChange={e => setTableFilterRegex(e.target.value)}
                placeholder={t('schemaDiff.tableFilterPlaceholder')}
              />
            </div>

            {/* Table Alias / Rename Mappings */}
            <div className="sd-field">
              <div className="row" style={{ justifyContent: 'space-between', alignItems: 'center' }}>
                <label>{t('schemaDiff.tableMappings')}</label>
                <button
                  type="button"
                  className="btn sm btn-ghost"
                  data-testid="diff-mapping-add"
                  onClick={() =>
                    setMappingRows(prev => [
                      ...prev,
                      { id: `m-${Date.now()}-${prev.length}`, source: '', target: '' },
                    ])
                  }
                >
                  <Icon name="plus" size={12} />
                  {t('schemaDiff.addMapping')}
                </button>
              </div>
              {mappingRows.length > 0 && (
                <div className="col gap6">
                  {mappingRows.map(row => (
                    <div key={row.id} className="row gap6" style={{ alignItems: 'center' }}>
                      <input
                        className="sd-input mono grow"
                        value={row.source}
                        placeholder={t('schemaDiff.sourceTablePlaceholder')}
                        onChange={e =>
                          setMappingRows(prev =>
                            prev.map(m => (m.id === row.id ? { ...m, source: e.target.value } : m)),
                          )
                        }
                      />
                      <span style={{ color: 'var(--text-faint)', fontSize: 12 }}>→</span>
                      <input
                        className="sd-input mono grow"
                        value={row.target}
                        placeholder={t('schemaDiff.targetTablePlaceholder')}
                        onChange={e =>
                          setMappingRows(prev =>
                            prev.map(m => (m.id === row.id ? { ...m, target: e.target.value } : m)),
                          )
                        }
                      />
                      <button
                        type="button"
                        className="icon-btn bare"
                        style={{ width: 24, height: 24 }}
                        aria-label={t('schemaDiff.removeMapping')}
                        onClick={() => setMappingRows(prev => prev.filter(m => m.id !== row.id))}
                      >
                        <Icon name="x" size={12} />
                      </button>
                    </div>
                  ))}
                </div>
              )}
            </div>

            {/* Comparison Options Checkboxes */}
            <div className="sd-options-grid">
              <label className="sd-check-item">
                <input
                  type="checkbox"
                  checked={ignoreComments}
                  onChange={e => setIgnoreComments(e.target.checked)}
                />
                <span>{t('schemaDiff.optIgnoreComments')}</span>
              </label>
              <label className="sd-check-item">
                <input
                  type="checkbox"
                  checked={ignoreAutoIncrement}
                  onChange={e => setIgnoreAutoIncrement(e.target.checked)}
                />
                <span>{t('schemaDiff.optIgnoreAutoInc')}</span>
              </label>
              <label className="sd-check-item">
                <input
                  type="checkbox"
                  checked={ignoreColumnOrder}
                  onChange={e => setIgnoreColumnOrder(e.target.checked)}
                />
                <span>{t('schemaDiff.optIgnoreColOrder')}</span>
              </label>
              <label className="sd-check-item">
                <input
                  type="checkbox"
                  checked={ignoreCase}
                  onChange={e => setIgnoreCase(e.target.checked)}
                />
                <span>{t('schemaDiff.optIgnoreCase')}</span>
              </label>
              <label className="sd-check-item">
                <input
                  type="checkbox"
                  checked={includeViews}
                  onChange={e => setIncludeViews(e.target.checked)}
                />
                <span>{t('schemaDiff.optIncludeViews')}</span>
              </label>
              <label className="sd-check-item">
                <input
                  type="checkbox"
                  checked={includeTriggers}
                  onChange={e => setIncludeTriggers(e.target.checked)}
                />
                <span>{t('schemaDiff.optIncludeTriggers')}</span>
              </label>
              <label className="sd-check-item">
                <input
                  type="checkbox"
                  checked={includeSequences}
                  onChange={e => setIncludeSequences(e.target.checked)}
                />
                <span>{t('schemaDiff.optIncludeSequences')}</span>
              </label>
              <label className="sd-check-item">
                <input
                  type="checkbox"
                  checked={includeFunctions}
                  onChange={e => setIncludeFunctions(e.target.checked)}
                />
                <span>{t('schemaDiff.optIncludeFunctions')}</span>
              </label>
              <label className="sd-check-item">
                <input
                  type="checkbox"
                  checked={enableRollback}
                  onChange={e => setEnableRollback(e.target.checked)}
                />
                <span>{t('schemaDiff.optGenerateRollback')}</span>
              </label>
            </div>

            {/* Non-secret Saved Presets */}
            <div className="sd-preset-box">
              <div className="row gap6" style={{ alignItems: 'center' }}>
                <input
                  className="sd-input grow"
                  value={presetName}
                  onChange={e => setPresetName(e.target.value)}
                  placeholder={t('schemaDiff.presetNamePlaceholder')}
                />
                <button
                  type="button"
                  className="btn sm btn-secondary"
                  data-testid="diff-save-preset"
                  onClick={handleSavePreset}
                >
                  <Icon name="save" size={12} />
                  {t('schemaDiff.savePreset')}
                </button>
              </div>
              {presets.length > 0 && (
                <div className="sd-preset-list">
                  {presets.map(cfg => (
                    <div key={cfg.id} className="sd-preset-chip">
                      <button
                        type="button"
                        className="sd-preset-apply ell"
                        onClick={() => applyPreset(cfg)}
                      >
                        {cfg.name}
                      </button>
                      <button
                        type="button"
                        className="icon-btn bare"
                        style={{ width: 18, height: 18 }}
                        aria-label={t('schemaDiff.deletePreset')}
                        onClick={() => {
                          deleteSchemaDiffConfig(cfg.id)
                          setPresets(loadSchemaDiffConfigs())
                        }}
                      >
                        <Icon name="x" size={11} />
                      </button>
                    </div>
                  ))}
                </div>
              )}
            </div>
          </div>
        </div>
      )}

      {/* STEP 2: Diff Object List + Real-Time Risk Banner + Side-by-Side Word DDL Diff */}
      {step === 2 && snapshot && (
        <div className="col grow" style={{ minHeight: 0, overflow: 'hidden' }}>
          {checkedDestructiveReasons.length > 0 && (
            <div className="sd-notice-bar" data-testid="diff-risk-banner" role="status">
              <Icon name="alert-triangle" size={13} style={{ flex: 'none' }} />
              <span className="ell">
                {t('schemaDiff.destructiveBanner', {
                  reasons: checkedDestructiveReasons.join('；'),
                })}
              </span>
            </div>
          )}

          {snapshot.objects.length === 0 ? (
            <div className="db-output-empty" data-testid="diff-empty-zero">
              <Icon name="check" size={26} />
              <strong>{t('schemaDiff.zeroDiffTitle')}</strong>
              <p>{t('schemaDiff.zeroDiffHint')}</p>
            </div>
          ) : (
            <div className="sd-split-2">
              <div className="sd-pane-l">
                <div className="sd-pane-l-hd">
                  <span>{t('schemaDiff.diffObjectsCount', { count: snapshot.objects.length })}</span>
                  <div className="row gap6">
                    <button
                      type="button"
                      className="sd-link-btn"
                      onClick={() => setSelectedIds(new Set(snapshot.objects.map(o => o.id)))}
                    >
                      {t('workbench.selectAll')}
                    </button>
                    <button
                      type="button"
                      className="sd-link-btn muted"
                      onClick={() => setSelectedIds(new Set())}
                    >
                      {t('workbench.clearAll')}
                    </button>
                  </div>
                </div>
                <div className="sd-pane-l-search">
                  <Icon name="search" size={12} style={{ color: 'var(--text-faint)', flex: 'none' }} />
                  <input
                    value={objFilter}
                    onChange={e => setObjFilter(e.target.value)}
                    placeholder={t('schemaDiff.filterObjectsPlaceholder')}
                  />
                </div>
                <div className="grow scrollon" style={{ padding: 6 }}>
                  {visibleObjects.map(obj => {
                    const checked = selectedIds.has(obj.id)
                    const isActive = activeObj?.id === obj.id
                    const tag = tagForObject(obj)
                    return (
                      <div
                        key={obj.id}
                        data-testid={`diff-obj-row:${obj.id}`}
                        className={`sd-obj-row ${isActive ? 'active' : ''}`}
                        onClick={() => setActiveObjId(obj.id)}
                      >
                        <input
                          type="checkbox"
                          data-testid={`diff-obj-check:${obj.id}`}
                          checked={checked}
                          aria-label={obj.name}
                          onClick={e => e.stopPropagation()}
                          onChange={e => toggleObjectChecked(obj.id, e.target.checked)}
                        />
                        <span className="mono ell" style={{ fontSize: 12 }} title={obj.summary}>
                          {obj.name}
                        </span>
                        <span className={tag.danger ? 'sd-tag-danger' : 'sd-tag-muted'}>
                          {tag.label}
                        </span>
                      </div>
                    )
                  })}
                </div>
              </div>

              <div className="sd-pane-r">
                {activeObj && (
                  <SideBySideDdlDiff
                    sourceTitle={`${srcConnName} · ${snapshot.sourceSchema}`}
                    sourceBadge={t('schemaDiff.badgeSource')}
                    targetTitle={`${tgtConnName} · ${snapshot.targetSchema}`}
                    targetBadge={t('schemaDiff.badgeTarget')}
                    sourceDdl={activeObj.sourceDdl}
                    targetDdl={activeObj.targetDdl}
                  />
                )}
              </div>
            </div>
          )}
        </div>
      )}

      {/* STEP 3: Deploy Plan (Sync / Rollback Dual Tabs + missingRollbackObjects Warning + Guarded Deploy) */}
      {step === 3 && plan && (
        <div className="sd-step3 col gap10 grow scrollon">
          {deployReceipt && (
            <div className="sd-receipt-ok" data-testid="diff-deploy-receipt" role="status">
              <Icon name="check" size={14} style={{ flex: 'none' }} />
              <span className="grow">
                {t('schemaDiff.deploySucceeded', { count: deployReceipt.executedStatements })}
              </span>
              <button
                type="button"
                className="btn sm btn-secondary"
                onClick={() => void runCompare()}
              >
                <Icon name="refresh-cw" size={12} />
                {t('schemaDiff.recompareNow')}
              </button>
            </div>
          )}

          {plan.missingRollbackObjects.length > 0 && (
            <div
              className="sd-notice-bar sd-notice-rounded"
              data-testid="diff-missing-rollback-banner"
              role="status"
            >
              <Icon name="alert-triangle" size={13} style={{ flex: 'none' }} />
              <div className="col gap2 grow">
                <strong>
                  {t('schemaDiff.missingRollbackTitle', {
                    count: plan.missingRollbackObjects.length,
                  })}
                </strong>
                <span>
                  {plan.missingRollbackObjects
                    .map(m => `${m.name}: ${m.reason}`)
                    .join(' | ')}
                </span>
              </div>
            </div>
          )}

          <div className="row" style={{ justifyContent: 'space-between', alignItems: 'center', gap: 10, flexWrap: 'wrap' }}>
            <div className="sd-seg" role="tablist" aria-label={t('schemaDiff.scriptTabsLabel')}>
              <button
                type="button"
                role="tab"
                aria-selected={scriptTab === 'sync'}
                data-testid="diff-tab-sync"
                className={scriptTab === 'sync' ? 'on' : ''}
                onClick={() => setScriptTab('sync')}
              >
                {t('schemaDiff.syncScriptTab', { count: plan.orderedStatements.length })}
              </button>
              <button
                type="button"
                role="tab"
                aria-selected={scriptTab === 'rollback'}
                data-testid="diff-tab-rollback"
                className={scriptTab === 'rollback' ? 'on' : ''}
                onClick={() => setScriptTab('rollback')}
              >
                {t('schemaDiff.rollbackScriptTab', { count: plan.rollbackStatements.length })}
              </button>
            </div>

            <div className="row gap8" style={{ alignItems: 'center' }}>
              <span className="sd-tag-muted">
                <Icon name="shield" size={11} />
                {plan.transactionalDdl
                  ? t('schemaDiff.transactionalDdl')
                  : t('schemaDiff.nonTransactionalDdl')}
              </span>
              <button
                type="button"
                className="btn sm btn-secondary"
                data-testid="diff-copy-script"
                onClick={() => void copyScript()}
              >
                <Icon name={scriptCopied ? 'check' : 'copy'} size={12} />
                {scriptCopied ? t('dbviews.copied') : t('schemaDiff.copyScript')}
              </button>
            </div>
          </div>

          <pre className="sd-code-box mono" data-testid="diff-script-preview">
            {scriptText}
          </pre>
        </div>
      )}
    </div>
  )
}
