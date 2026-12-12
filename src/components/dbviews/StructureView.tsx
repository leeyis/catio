/* Multi-change table structure draft designer (`WU-10`), preserving §0.2B #6 invariants */
import React, { useState, useEffect, useMemo } from 'react'
import { useTranslation } from 'react-i18next'
import { useReportDatabaseWork } from '../../state/databaseDraftWork'
import { Icon } from '../Icon'
import { Btn, IconBtn, Segmented, Toggle } from '../atoms'
import { useData } from '../../state/DataContext'
import * as dbApi from '../../services/db'
import type { DbCapabilities } from '../../services/db'

function optionalDbFn<K extends keyof typeof dbApi>(name: K): (typeof dbApi)[K] | undefined {
  try {
    const fn = dbApi[name]
    return typeof fn === 'function' ? fn : undefined
  } catch {
    return undefined
  }
}
import type {
  StructConstraint,
  StructPartition,
  StructTrigger,
  TableStructure,
} from '../../services/types'
import { useWriteGuard } from './WriteUnlockModal'
import { highlightSQL } from './highlightSQL'
import {
  dialectFor,
  qualifiedTable,
  buildAddColumn,
  buildModifyColumn,
  buildCreateTableDDL,
  type ColumnDraft,
} from './structureDdl'
import {
  createStructureDraft,
  addDraftColumn,
  updateDraftColumn,
  moveDraftColumn,
  toggleDeleteDraftColumn,
  revertDraftColumn,
  addDraftIndex,
  toggleDeleteDraftIndex,
  revertDraftIndex,
  addDraftFk,
  toggleDeleteDraftFk,
  revertDraftFk,
  addDraftConstraint,
  toggleDeleteDraftConstraint,
  revertDraftConstraint,
  addDraftTrigger,
  toggleDeleteDraftTrigger,
  revertDraftTrigger,
  addDraftPartition,
  toggleDeleteDraftPartition,
  revertDraftPartition,
  updateTableOptionsDraft,
  resetTableOptionsDraft,
  summarizeStructureDraft,
  buildTableStructureChangePlan,
  type DraftColumnRow,
  type StructureDraftState,
  type TableStructureChangePlan,
} from './structureDraft'

export type StructureSection = 'columns' | 'indexes' | 'fks' | 'constraints' | 'triggers' | 'partitions' | 'ddl'

export interface StructureViewProps {
  /** The table workspace owns navigation; standalone callers keep the local tabs. */
  section?: StructureSection
  table: string
  /** Live backend connection id; when undefined we render the mock structure (pixel-identical demo). */
  connId?: string
  /** Schema namespace qualifying the table (live path); used for the real structure fetch + DDL prefix. */
  schema?: string
  /** Engine string (Connection.engine / DbType) — selects identifier quoting. Postgres-first. */
  engine?: string
  /** Declarative backend capability manifest; gates DDL/FK/trigger/editing/SQLite rebuild surfaces. */
  caps?: DbCapabilities
  /** Whether structure EDITING (add/modify/drop column) is supported by the engine
   *  (capabilities.structureEdit). Viewing columns is always allowed. Defaults true. */
  canEdit?: boolean
}

const tblStyle: React.CSSProperties = { width: '100%', tableLayout: 'fixed', borderCollapse: 'collapse', fontSize: 12.5 }
const thCell: React.CSSProperties = {
  textAlign: 'left',
  padding: '9px 12px',
  fontSize: 11,
  fontWeight: 700,
  letterSpacing: '0.3px',
  textTransform: 'uppercase',
  color: 'var(--text-faint)',
  borderBottom: '1px solid var(--border-hairline-alt)',
  position: 'sticky',
  top: 0,
  background: 'var(--surface-subtle)',
  zIndex: 1,
}
const tdCell: React.CSSProperties = {
  padding: '8px 12px',
  borderBottom: '1px solid var(--border-hairline)',
  color: 'var(--text-secondary)',
  verticalAlign: 'middle',
}
const inputStyle: React.CSSProperties = {
  border: '1px solid var(--border-hairline)',
  borderRadius: 7,
  padding: '6px 9px',
  backgroundColor: 'var(--surface-card)',
  color: 'var(--text-primary)',
  font: 'inherit',
  fontSize: 12.5,
  outline: 'none',
  width: '100%',
  boxSizing: 'border-box',
}

const colWidth: (number | string | undefined)[] = [40, '23%', '17%', 58, undefined, 72, undefined]
const ellCell: React.CSSProperties = { maxWidth: 0, overflow: 'hidden', textOverflow: 'ellipsis', whiteSpace: 'nowrap' }

function Empty({ icon, text }: { icon: string; text: string }) {
  return (
    <div className="col" style={{ alignItems: 'center', justifyContent: 'center', height: '100%', gap: 8, color: 'var(--text-faint)' }}>
      <Icon name={icon} size={26} />
      <span style={{ fontSize: 13 }}>{text}</span>
    </div>
  )
}

/** Local edit-form state for the add/modify column modal. */
interface ColForm {
  mode: 'add' | { editingId: string; editing: string; original: ColumnDraft }
  name: string
  type: string
  nullable: boolean
  default: string
  comment: string
}

/** Unified preview gate payload (supports both backend multi-change AlterPreview & legacy single-op fallback). */
interface AlterPreviewModalState {
  statements: string[]
  requiresRebuild: boolean
  transactionalDdl: boolean
  warnings: string[]
  fingerprint?: string
  plan?: TableStructureChangePlan
  /** True when invoked from legacy fallback (no backend `applyTableAlter` available). */
  legacySequential: boolean
}

type ChildAddModalState =
  | { kind: 'index'; name: string; columns: string; unique: boolean; method: string; predicate: string }
  | { kind: 'fk'; name: string; column: string; refSchema: string; refTable: string; refColumn: string; onDelete: string; onUpdate: string }
  | { kind: 'constraint'; name: string; conKind: string; expression: string; columns: string }
  | { kind: 'trigger'; name: string; timing: string; event: string; bodySql: string }
  | { kind: 'partition'; name: string; strategy: string; expression: string }

function parsePartialSucceededCount(message: string): { succeeded: number; total: number } | null {
  const m = message.match(/Statement\s+(\d+)\/(\d+)\s+failed\s+after\s+(\d+)\s+statement\(s\)\s+already\s+succeeded/i)
  if (!m) return null
  return { succeeded: Number(m[3]), total: Number(m[2]) }
}

const EMPTY_TABLE_STRUCTURE: TableStructure = {
  comment: '',
  columns: [],
  indexes: [],
  fks: [],
  triggers: [],
  constraints: [],
  partitions: [],
}

function defaultColumnTypeForEngine(engine?: string): string {
  const e = (engine ?? '').toLowerCase()
  if (e.includes('mysql') || e.includes('maria')) return 'varchar(64)'
  if (e.includes('sqlserver') || e.includes('mssql')) return 'nvarchar(64)'
  if (e.includes('sqlite')) return 'TEXT'
  return 'text'
}

export function StructureView(props: StructureViewProps) {
  return <StructureContent key={JSON.stringify([props.connId, props.schema, props.table, props.engine])} {...props} />
}

function StructureContent({ table, connId, schema, engine, caps, canEdit = true, section }: StructureViewProps) {
  const { t } = useTranslation()
  const D = useData()
  const guard = useWriteGuard()
  const mockSt = D.tableStructures[table] || D.tableStructures['orders']

  const [liveSt, setLiveSt] = useState<TableStructure | null>(null)
  const [structErr, setStructErr] = useState<string | null>(null)
  const [loading, setLoading] = useState(!!connId)
  const alive = React.useRef(true)
  useEffect(() => { alive.current = true; return () => { alive.current = false } }, [])

  const [refreshTick, setRefreshTick] = useState(0)
  useEffect(() => {
    if (!connId) { setLiveSt(null); setStructErr(null); setLoading(false); return }
    let cancelled = false
    setStructErr(null); setLiveSt(null); setLoading(true)
    dbApi.tableStructure(connId, schema ?? '', table)
      .then(s => { if (!cancelled) setLiveSt(s) })
      .catch(e => { if (!cancelled) { setLiveSt(null); setStructErr(dbApi.dbErrMsg(e)) } })
      .finally(() => { if (!cancelled) setLoading(false) })
    return () => { cancelled = true }
  }, [connId, schema, table, refreshTick])

  const stRaw: TableStructure = connId
    ? (liveSt ?? EMPTY_TABLE_STRUCTURE)
    : mockSt

  const st = useMemo<TableStructure & {
    triggers: StructTrigger[]
    constraints: StructConstraint[]
    partitions: StructPartition[]
  }>(() => ({
    ...stRaw,
    triggers: stRaw.triggers ?? [],
    constraints: stRaw.constraints ?? [],
    partitions: stRaw.partitions ?? [],
  }), [stRaw])

  // Unified multi-change draft state synchronized whenever loaded table structure changes.
  const [draft, setDraft] = useState<StructureDraftState>(() => createStructureDraft(st))
  const [inlineEditRowId, setInlineEditRowId] = useState<string | null>(null)
  const [optionsExpanded, setOptionsExpanded] = useState(false)

  useEffect(() => {
    setDraft(createStructureDraft(st))
    setInlineEditRowId(null)
  }, [st])

  const draftSummary = useMemo(() => summarizeStructureDraft(draft), [draft])

  const ddlQualified = connId ? (schema ? `${schema}.${table}` : table) : `public.${table}`
  const [localTab, setTab] = useState<string>('columns')
  const tab = section ?? localTab
  const [includeStorage, setIncludeStorage] = useState(true)
  const [nativeDdl, setNativeDdl] = useState<import('../../services/types').NativeDdlResult | null>(null)
  const [ddlLoading, setDdlLoading] = useState(false)
  const [filters, setFilters] = useState<Record<string, string>>({})
  const filter = filters[tab] ?? ''
  const needle = filter.trim().toLocaleLowerCase()
  const matches = (values: unknown[]) => !needle || values.some(value => String(value ?? '').toLocaleLowerCase().includes(needle))

  // Compute display rows from unified draft (preserving original ordinals for existing rows!).
  const origColOrdinals = useMemo(() => {
    const map = new Map<string, number>()
    draft.originalColumnOrder.forEach((name, idx) => map.set(name, idx + 1))
    return map
  }, [draft.originalColumnOrder])

  const columns = draft.columns
    .map((value, index) => ({
      value,
      index,
      ordinal: value.originalName ? (origColOrdinals.get(value.originalName) ?? index + 1) : index + 1,
    }))
    .filter(({ value: c }) => matches([c.name, c.type, c.comment, c.default, c.key]))

  const indexes = draft.indexes
    .map((value, ordinal) => ({ value, ordinal }))
    .filter(({ value: ix }) => matches([ix.name, ix.columns, ix.method, ix.predicate, ix.unique ? 'UNIQUE' : '']))

  const fks = draft.fks
    .map((value, ordinal) => ({ value, ordinal }))
    .filter(({ value: fk }) => matches([fk.name, fk.column, fk.refDisplay, fk.onDelete, fk.onUpdate]))

  const constraints = draft.constraints
    .map((value, ordinal) => ({ value, ordinal }))
    .filter(({ value: c }) => matches([c.name, c.kind, c.expression, c.columns]))

  const triggers = draft.triggers
    .map((value, ordinal) => ({ value, ordinal }))
    .filter(({ value: tr }) => matches([tr.name, tr.timing, tr.event]))

  const partitions = draft.partitions
    .map((value, ordinal) => ({ value, ordinal }))
    .filter(({ value: p }) => matches([p.name, p.strategy, p.expression]))

  const counts: Record<string, [number, number]> = {
    columns: [columns.length, draft.columns.length],
    indexes: [indexes.length, draft.indexes.length],
    fks: [fks.length, draft.fks.length],
    constraints: [constraints.length, draft.constraints.length],
    triggers: [triggers.length, draft.triggers.length],
    partitions: [partitions.length, draft.partitions.length],
  }
  const count = counts[tab]
  const empty = !!count && count[0] === 0
  const keyTone: Record<string, string> = { PK: 'var(--signal-amber)', FK: 'var(--signal-blue)', UNI: 'var(--signal-violet)' }

  useEffect(() => {
    const fetchDdl = optionalDbFn('tableDdl')
    if (tab !== 'ddl' || !connId || !fetchDdl) {
      setNativeDdl(null)
      setDdlLoading(false)
      return
    }
    let cancelled = false
    setDdlLoading(true)
    Promise.resolve(fetchDdl(connId, schema ?? '', table, includeStorage))
      .then(res => { if (!cancelled) setNativeDdl(res ?? null) })
      .catch(() => { if (!cancelled) setNativeDdl(null) })
      .finally(() => { if (!cancelled) setDdlLoading(false) })
    return () => { cancelled = true }
  }, [tab, connId, schema, table, includeStorage, refreshTick])

  const dialect = dialectFor(engine)
  const fallbackDdl = buildCreateTableDDL(dialect, ddlQualified, st)
  const effectiveDdl = nativeDdl?.ddl?.trim() ? nativeDdl.ddl : fallbackDdl
  const ddlSource = nativeDdl?.ddl?.trim() ? nativeDdl.source : 'reconstructed'

  // ---- One-tap DDL copy ----
  const [ddlCopied, setDdlCopied] = useState(false)
  const ddlCopyTimer = React.useRef<ReturnType<typeof setTimeout> | null>(null)
  useEffect(() => () => { if (ddlCopyTimer.current) clearTimeout(ddlCopyTimer.current) }, [])
  const [copyErr, setCopyErr] = useState<string | null>(null)
  const [copying, setCopying] = useState(false)
  async function copyDdl() {
    if (loading || ddlLoading || structErr || copying) return
    setCopyErr(null); setDdlCopied(false); setCopying(true)
    try {
      await navigator.clipboard.writeText(effectiveDdl)
      if (!alive.current) return
      setDdlCopied(true)
      if (ddlCopyTimer.current) clearTimeout(ddlCopyTimer.current)
      ddlCopyTimer.current = setTimeout(() => setDdlCopied(false), 1200)
    } catch (e) { if (alive.current) setCopyErr(dbApi.dbErrMsg(e)) }
    finally { if (alive.current) setCopying(false) }
  }

  // ---- Capabilities & editing gates ----
  const canStructureEdit = canEdit && (caps?.structureEdit ?? true)
  const editable = !!connId && canStructureEdit && !loading && !structErr && !!liveSt
  const eng = (engine ?? '').toLowerCase()
  const hasDdl = caps?.nativeDdl ?? !['mongodb', 'elasticsearch', 'redis'].includes(eng)
  const hasFks = hasDdl && (caps ? (caps.er || caps.constraints !== false) : true)
  const hasConstraints = hasDdl && (caps?.constraints ?? true)
  const hasTriggers = hasDdl && (caps?.triggers ?? true)
  const hasPartitions = hasDdl && (caps?.partitions ?? true)
  // Strict capability gate: non-SQLite tables MUST NEVER render SQLite rebuild button/prompts.
  const canSqliteRebuild = caps?.sqliteRebuild === true

  useEffect(() => {
    if (
      (!hasDdl && tab === 'ddl')
      || (!hasFks && tab === 'fks')
      || (!hasConstraints && tab === 'constraints')
      || (!hasTriggers && tab === 'triggers')
      || (!hasPartitions && tab === 'partitions')
    ) setTab('columns')
  }, [hasDdl, hasFks, hasConstraints, hasTriggers, hasPartitions, tab])

  const sqlQualified = qualifiedTable(dialect, schema, table)
  const [form, setForm] = useState<ColForm | null>(null)
  const [childAdd, setChildAdd] = useState<ChildAddModalState | null>(null)
  const [preview, setPreview] = useState<AlterPreviewModalState | null>(null)
  const [previewLoading, setPreviewLoading] = useState(false)
  const [applying, setApplying] = useState(false)
  const [applyErr, setApplyErr] = useState<string | null>(null)
  const [fingerprintMismatchErr, setFingerprintMismatchErr] = useState(false)
  const [partialReceipt, setPartialReceipt] = useState<{ succeeded: number; total: number } | null>(null)
  const mutationLock = React.useRef(false)
  const [previewStarted, setPreviewStarted] = useState(false)
  const [confirmedStatements, setConfirmedStatements] = useState(0)

  const previewAlterFn = optionalDbFn('previewTableAlter')
  const applyAlterFn = optionalDbFn('applyTableAlter')
  const hasBackendAlter = !!previewAlterFn && !!applyAlterFn

  function handleAddColumnInline() {
    if (!editable || mutationLock.current) return
    setApplyErr(null)
    setDraft(prev => {
      const next = addDraftColumn(prev, {
        name: '',
        type: defaultColumnTypeForEngine(engine),
        nullable: true,
        default: '',
        comment: '',
      })
      const added = next.columns[next.columns.length - 1]
      if (added) setInlineEditRowId(added.id)
      return next
    })
  }

  function openEditModal(col: DraftColumnRow) {
    if (!editable || mutationLock.current) return
    setApplyErr(null)
    const orig = col.original ?? {
      name: col.name,
      type: col.type,
      nullable: col.nullable,
      default: col.default,
      comment: col.comment,
    }
    const original: ColumnDraft = {
      name: orig.name,
      type: orig.type,
      nullable: orig.nullable,
      default: orig.default,
      comment: orig.comment,
    }
    setForm({
      mode: { editingId: col.id, editing: col.originalName ?? col.name, original },
      name: col.name,
      type: col.type,
      nullable: col.nullable,
      default: col.default,
      comment: col.comment,
    })
  }

  function stageFormIntoDraft() {
    if (!form || !editable || mutationLock.current) return
    if (!form.name.trim() || !form.type.trim()) return
    if (form.mode === 'add') {
      setDraft(prev => addDraftColumn(prev, {
        name: form.name.trim(),
        type: form.type.trim(),
        nullable: form.nullable,
        default: form.default,
        comment: form.comment,
      }))
    } else {
      const editingId = form.mode.editingId
      setDraft(prev => updateDraftColumn(prev, editingId, {
        name: form.name.trim(),
        type: form.type.trim(),
        nullable: form.nullable,
        default: form.default,
        comment: form.comment,
      }))
    }
    setForm(null)
  }

  // Legacy-compatible immediate Preview SQL from Edit column modal:
  // when backend alter RPC is available, routes through unified draft preview;
  // when only `runQuery` is mocked (e.g. legacy workspace test), falls back to client-built statements.
  async function submitFormPreview() {
    if (!form || !editable || mutationLock.current) return
    const colDraft: ColumnDraft = {
      name: form.name,
      type: form.type,
      nullable: form.nullable,
      default: form.default,
      comment: form.comment,
    }
    const localStmts = form.mode === 'add'
      ? buildAddColumn(dialect, sqlQualified, colDraft)
      : buildModifyColumn(dialect, sqlQualified, form.mode.original, colDraft)
    if (localStmts.length === 0) return

    // Update draft state so user stays consistent if they cancel preview.
    const nextDraft = form.mode === 'add'
      ? addDraftColumn(draft, {
          name: form.name.trim(),
          type: form.type.trim(),
          nullable: form.nullable,
          default: form.default,
          comment: form.comment,
        })
      : updateDraftColumn(draft, form.mode.editingId, {
          name: form.name.trim(),
          type: form.type.trim(),
          nullable: form.nullable,
          default: form.default,
          comment: form.comment,
        })
    setDraft(nextDraft)
    setForm(null)
    setApplyErr(null)
    setFingerprintMismatchErr(false)
    setPartialReceipt(null)
    setPreviewStarted(false)
    setConfirmedStatements(0)

    if (connId && hasBackendAlter) {
      await openDraftPreviewFromState(nextDraft, false)
      return
    }
    setPreview({
      statements: localStmts,
      requiresRebuild: false,
      transactionalDdl: dialect !== 'mysql',
      warnings: [],
      legacySequential: true,
    })
  }

  async function openDraftPreviewFromState(targetDraft: StructureDraftState, forceRebuild: boolean) {
    if (!connId || !editable || mutationLock.current) return
    const effectiveForceRebuild = forceRebuild && canSqliteRebuild
    const plan = buildTableStructureChangePlan(targetDraft, { forceRebuild: effectiveForceRebuild })
    setApplyErr(null)
    setFingerprintMismatchErr(false)
    setPartialReceipt(null)
    setPreviewStarted(false)
    setConfirmedStatements(0)

    if (previewAlterFn && applyAlterFn) {
      setPreviewLoading(true)
      try {
        const res = await previewAlterFn(connId, schema ?? '', table, plan)
        if (!alive.current) return
        setPreview({
          statements: res.statements,
          requiresRebuild: res.requiresRebuild && canSqliteRebuild,
          transactionalDdl: res.transactionalDdl,
          warnings: res.warnings ?? [],
          fingerprint: res.fingerprint,
          plan,
          legacySequential: false,
        })
      } catch (e) {
        if (!alive.current) return
        setApplyErr(dbApi.dbErrMsg(e))
        setPreview({
          statements: [],
          requiresRebuild: effectiveForceRebuild,
          transactionalDdl: dialect !== 'mysql',
          warnings: [],
          plan,
          legacySequential: false,
        })
      } finally {
        if (alive.current) setPreviewLoading(false)
      }
      return
    }

    // Fallback preview for unit tests without backend alter RPC mocked
    const fallbackStmts: string[] = []
    for (const c of plan.addColumns) {
      fallbackStmts.push(...buildAddColumn(dialect, sqlQualified, {
        name: c.name,
        type: c.dataType,
        nullable: c.nullable,
        default: c.default ?? '',
        comment: c.comment ?? '',
      }))
    }
    for (const m of plan.modifyColumns) {
      const origCol = st.columns.find(x => x.name === m.originalName)
      if (origCol) {
        fallbackStmts.push(...buildModifyColumn(
          dialect,
          sqlQualified,
          { name: origCol.name, type: origCol.type, nullable: origCol.nullable, default: origCol.default ?? '', comment: origCol.comment ?? '' },
          {
            name: m.newName ?? origCol.name,
            type: m.dataType ?? origCol.type,
            nullable: m.nullable ?? origCol.nullable,
            default: m.dropDefault ? '' : (m.default ?? origCol.default ?? ''),
            comment: m.clearComment ? '' : (m.comment ?? origCol.comment ?? ''),
          },
        ))
      }
    }
    setPreview({
      statements: fallbackStmts,
      requiresRebuild: false,
      transactionalDdl: dialect !== 'mysql',
      warnings: [],
      plan,
      legacySequential: true,
    })
  }

  function handleResetDraft() {
    if (busy) return
    setDraft(createStructureDraft(st))
    setInlineEditRowId(null)
    setApplyErr(null)
    setFingerprintMismatchErr(false)
    setPartialReceipt(null)
  }

  function openChildAddModal(kind: ChildAddModalState['kind']) {
    if (!editable || mutationLock.current) return
    if (kind === 'index') {
      setChildAdd({ kind: 'index', name: `idx_${table}_`, columns: '', unique: false, method: 'btree', predicate: '' })
    } else if (kind === 'fk') {
      setChildAdd({ kind: 'fk', name: `fk_${table}_`, column: '', refSchema: schema ?? '', refTable: '', refColumn: 'id', onDelete: 'RESTRICT', onUpdate: 'NO ACTION' })
    } else if (kind === 'constraint') {
      setChildAdd({ kind: 'constraint', name: `chk_${table}_`, conKind: 'CHECK', expression: '', columns: '' })
    } else if (kind === 'trigger') {
      setChildAdd({ kind: 'trigger', name: `trg_${table}_`, timing: 'AFTER', event: 'INSERT', bodySql: '' })
    } else {
      setChildAdd({ kind: 'partition', name: `${table}_p1`, strategy: 'RANGE', expression: '' })
    }
  }

  function submitChildAdd() {
    if (!childAdd) return
    if (childAdd.kind === 'index') {
      if (!childAdd.name.trim() || !childAdd.columns.trim()) return
      setDraft(prev => addDraftIndex(prev, {
        name: childAdd.name,
        columns: childAdd.columns,
        unique: childAdd.unique,
        method: childAdd.method,
        predicate: childAdd.predicate,
      }))
    } else if (childAdd.kind === 'fk') {
      if (!childAdd.column.trim() || !childAdd.refTable.trim()) return
      setDraft(prev => addDraftFk(prev, {
        name: childAdd.name,
        column: childAdd.column,
        refSchema: childAdd.refSchema,
        refTable: childAdd.refTable,
        refColumn: childAdd.refColumn,
        onDelete: childAdd.onDelete,
        onUpdate: childAdd.onUpdate,
      }))
    } else if (childAdd.kind === 'constraint') {
      if (!childAdd.expression.trim() && !childAdd.columns.trim()) return
      setDraft(prev => addDraftConstraint(prev, {
        name: childAdd.name,
        kind: childAdd.conKind,
        expression: childAdd.expression,
        columns: childAdd.columns,
      }))
    } else if (childAdd.kind === 'trigger') {
      if (!childAdd.name.trim() || !childAdd.bodySql.trim()) return
      setDraft(prev => addDraftTrigger(prev, {
        name: childAdd.name,
        timing: childAdd.timing,
        event: childAdd.event,
        bodySql: childAdd.bodySql,
      }))
    } else {
      if (!childAdd.name.trim() || !childAdd.expression.trim()) return
      setDraft(prev => addDraftPartition(prev, {
        name: childAdd.name,
        strategy: childAdd.strategy,
        expression: childAdd.expression,
      }))
    }
    setChildAdd(null)
  }

  // ---- Immediate typed-name child object drop (preserves §0.2B #6 & all existing safety tests) ----
  type ChildDropKind = 'INDEX' | 'FOREIGN_KEY' | 'CONSTRAINT' | 'TRIGGER' | 'PARTITION'
  const [childDrop, setChildDrop] = useState<{ kind: ChildDropKind; name: string; label: string } | null>(null)
  const [childDropping, setChildDropping] = useState(false)
  const [childDropErr, setChildDropErr] = useState<string | null>(null)
  const [childDropText, setChildDropText] = useState('')
  const [childStarted, setChildStarted] = useState(false)
  const busy = applying || childDropping || previewLoading

  useReportDatabaseWork('structure', draftSummary.hasChanges || !!form || !!childAdd || !!preview || !!childDrop, busy)
  const refreshBlocked = loading || copying || busy || !!form || !!childAdd || !!preview || !!childDrop

  function refresh() {
    if (refreshBlocked) return
    setDdlCopied(false); setCopyErr(null); setRefreshTick(n => n + 1)
  }

  function startChildDrop(kind: ChildDropKind, name: string) {
    if (!editable || mutationLock.current) return
    setChildStarted(false)
    setChildDropErr(null)
    setChildDropText('')
    setChildDrop({ kind, name, label: name })
  }

  const childDropCopy = {
    INDEX: { title: t('dbviews.dropIndexTitle'), action: t('dbviews.dropIndex'), confirm: t('dbviews.dropIndexConfirm', { name: childDrop?.label ?? '' }) },
    FOREIGN_KEY: { title: t('dbviews.dropFkTitle'), action: t('dbviews.dropFk'), confirm: t('dbviews.dropFkConfirm', { name: childDrop?.label ?? '' }) },
    CONSTRAINT: { title: t('dbviews.dropConstraintTitle'), action: t('dbviews.dropConstraint'), confirm: t('dbviews.dropConstraintConfirm', { name: childDrop?.label ?? '' }) },
    TRIGGER: { title: t('dbviews.dropTriggerTitle'), action: t('dbviews.dropTrigger'), confirm: t('dbviews.dropTriggerConfirm', { name: childDrop?.label ?? '' }) },
    PARTITION: { title: t('dbviews.dropPartitionTitle'), action: t('dbviews.dropPartition'), confirm: t('dbviews.dropPartitionConfirm', { name: childDrop?.label ?? '' }) },
  }
  const childDropArmed = !!childDrop && childDropText.trim() === childDrop.name

  async function confirmChildDrop() {
    if (!childDrop || !connId || !childDropArmed || !editable || childStarted || mutationLock.current) return
    mutationLock.current = true
    setChildStarted(true); setChildDropping(true)
    setChildDropErr(null)
    try {
      const outcome = await guard.runGuarded(
        { connId, actionLabel: `${childDropCopy[childDrop.kind].action} ${childDrop.name}`, risk: 'high' },
        () => dbApi.dropTableChildObject(connId, childDrop.kind, schema, table, childDrop.name),
      )
      if (!alive.current) return
      if (!outcome.executed) { setChildStarted(false); return }
      setChildDrop(null)
      setRefreshTick(n => n + 1)
    } catch (e) {
      if (!alive.current) return
      setChildDropErr(t('dbviews.applyError', { message: dbApi.dbErrMsg(e) }))
      setLiveSt(null); setStructErr(t('dbviews.structureWorkspace.recheck'))
    } finally {
      mutationLock.current = false
      if (alive.current) setChildDropping(false)
    }
  }

  async function confirmApply() {
    if (!preview || !connId || !editable || previewStarted || mutationLock.current) return
    if (preview.statements.length === 0) return
    mutationLock.current = true
    setPreviewStarted(true); setApplying(true)
    setApplyErr(null)
    setFingerprintMismatchErr(false)
    setPartialReceipt(null)
    try {
      const outcome = await guard.runGuarded(
        { connId, actionLabel: `${t('dbviews.applyChanges')} ${ddlQualified}`, risk: 'high' },
        async () => {
          if (!preview.legacySequential && preview.plan && preview.fingerprint && applyAlterFn) {
            return applyAlterFn(connId, schema ?? '', table, preview.plan, preview.fingerprint)
          }
          for (const stmt of preview.statements) {
            if (!alive.current) return
            await dbApi.runQuery(connId, stmt)
            if (!alive.current) return
            setConfirmedStatements(n => n + 1)
          }
          return undefined
        },
      )
      if (!alive.current) return
      if (!outcome.executed) { setPreviewStarted(false); return }
      setPreview(null)
      setInlineEditRowId(null)
      setRefreshTick(n => n + 1)
    } catch (e) {
      if (!alive.current) return
      const errKindFn = optionalDbFn('dbErrKind')
      const kind = errKindFn ? errKindFn(e) : undefined
      const msg = dbApi.dbErrMsg(e)
      if (kind === 'FingerprintMismatch') {
        setFingerprintMismatchErr(true)
        setApplyErr(t('structDesigner.fingerprintMismatch'))
      } else {
        const parsed = parsePartialSucceededCount(msg)
        if (parsed) {
          setPartialReceipt(parsed)
          setConfirmedStatements(parsed.succeeded)
        }
        setApplyErr(t('dbviews.applyError', { message: msg }))
        setLiveSt(null); setStructErr(t('dbviews.structureWorkspace.recheck'))
      }
    } finally {
      mutationLock.current = false
      if (alive.current) setApplying(false)
    }
  }

  function rowStatusClass(status: string): string {
    if (status === 'added') return 'structrow db-struct-row-add'
    if (status === 'modified') return 'structrow db-struct-row-mod'
    if (status === 'deleted') return 'structrow db-struct-row-del'
    return 'structrow'
  }

  function statusBadge(status: string) {
    if (status === 'added') return <span className="db-struct-status-badge add">{t('structDesigner.badgeAdded')}</span>
    if (status === 'modified') return <span className="db-struct-status-badge mod">{t('structDesigner.badgeModified')}</span>
    if (status === 'deleted') return <span className="db-struct-status-badge del">{t('structDesigner.badgeDeleted')}</span>
    return null
  }

  return (
    <div id="tsec-struct" className="col db-structure" style={{ height: '100%', minHeight: 0, position: 'relative' }}>
      {!section && (
        <div className="db-structure-local-tabs">
          <Segmented
            size="sm"
            value={tab}
            onChange={setTab}
            options={[
              { value: 'columns', label: `${t('dbviews.tabColumns')} (${loading ? '…' : structErr ? '—' : draft.columns.length})` },
              { value: 'indexes', label: `${t('dbviews.tabIndexes')} (${loading ? '…' : structErr ? '—' : draft.indexes.length})` },
              ...(hasFks ? [{ value: 'fks', label: `${t('dbviews.tabFks')} (${loading ? '…' : structErr ? '—' : draft.fks.length})` }] : []),
              ...(hasConstraints ? [{ value: 'constraints', label: `${t('dbviews.tabConstraints')} (${loading ? '…' : structErr ? '—' : draft.constraints.length})` }] : []),
              ...(hasTriggers ? [{ value: 'triggers', label: `${t('dbviews.tabTriggers')} (${loading ? '…' : structErr ? '—' : draft.triggers.length})` }] : []),
              ...(hasPartitions ? [{ value: 'partitions', label: `${t('dbviews.tabPartitions')} (${loading ? '…' : structErr ? '—' : draft.partitions.length})` }] : []),
              ...(hasDdl ? [{ value: 'ddl', label: 'DDL' }] : []),
            ]}
          />
        </div>
      )}

      {/* §0.2B #6: All 6 sub-tabs preserve metadata search + x/y count + Refresh; NO New Table button here */}
      <div className="db-structure-toolbar">
        {tab !== 'ddl' && (
          <label className="db-metadata-search">
            <Icon name="search" size={14} />
            <input
              type="search"
              aria-label={t('dbviews.structureWorkspace.search')}
              placeholder={t('dbviews.structureWorkspace.search')}
              value={filter}
              onChange={e => setFilters(previous => ({ ...previous, [tab]: e.target.value }))}
            />
            {filter && (
              <IconBtn
                name="x"
                size={12}
                variant="bare"
                title={t('dbviews.structureWorkspace.clearFilter')}
                onClick={() => setFilters(previous => ({ ...previous, [tab]: '' }))}
              />
            )}
          </label>
        )}
        {count && !loading && !structErr && <span className="mono db-metadata-count">{count[0]} / {count[1]}</span>}
        <div className="grow" />
        {hasDdl && canStructureEdit && tab === 'columns' && (
          <Btn size="sm" variant="secondary" icon="plus" onClick={handleAddColumnInline} disabled={!editable || busy}>
            {t('dbviews.addColumn')}
          </Btn>
        )}
        {hasDdl && canStructureEdit && tab === 'indexes' && (
          <Btn size="sm" variant="secondary" icon="plus" onClick={() => openChildAddModal('index')} disabled={!editable || busy}>
            {t('structDesigner.addIndex')}
          </Btn>
        )}
        {hasDdl && canStructureEdit && tab === 'fks' && (
          <Btn size="sm" variant="secondary" icon="plus" onClick={() => openChildAddModal('fk')} disabled={!editable || busy}>
            {t('structDesigner.addFk')}
          </Btn>
        )}
        {hasDdl && canStructureEdit && tab === 'constraints' && (
          <Btn size="sm" variant="secondary" icon="plus" onClick={() => openChildAddModal('constraint')} disabled={!editable || busy}>
            {t('structDesigner.addConstraint')}
          </Btn>
        )}
        {hasDdl && canStructureEdit && tab === 'triggers' && (
          <Btn size="sm" variant="secondary" icon="plus" onClick={() => openChildAddModal('trigger')} disabled={!editable || busy}>
            {t('structDesigner.addTrigger')}
          </Btn>
        )}
        {hasDdl && canStructureEdit && tab === 'partitions' && (
          <Btn size="sm" variant="secondary" icon="plus" onClick={() => openChildAddModal('partition')} disabled={!editable || busy}>
            {t('structDesigner.addPartition')}
          </Btn>
        )}
        {tab === 'ddl' && (
          <IconBtn
            name={ddlCopied ? 'check' : 'copy'}
            size={14}
            variant="bare"
            disabled={loading || ddlLoading || !!structErr || copying || (!st.columns.length && !nativeDdl?.ddl)}
            title={ddlCopied ? t('dbviews.copied') : t('dbviews.copyDdl')}
            style={ddlCopied ? { color: 'var(--signal-green)' } : undefined}
            onClick={copyDdl}
          />
        )}
        {connId && (
          <Btn size="sm" variant="ghost" icon="refresh-cw" disabled={refreshBlocked} onClick={refresh}>
            {t('dbviews.structureWorkspace.refresh')}
          </Btn>
        )}
      </div>

      {/* SQLite rebuild contextual notice — STRICTLY gated by `caps?.sqliteRebuild === true` */}
      {canSqliteRebuild && tab !== 'ddl' && draftSummary.hasChanges && draftSummary.requiresSqliteRebuild && !loading && !structErr && (
        <div data-testid="sqlite-rebuild-notice" className="db-metadata-notice">
          <Icon name="info" size={14} />
          <span>{t('structDesigner.sqliteRebuildNotice')}</span>
        </div>
      )}

      {tab === 'ddl' && !ddlLoading && (
        <div data-testid="ddl-source-bar" data-source={ddlSource} className="db-ddl-source-bar">
          <span className={`db-ddl-badge ${ddlSource === 'native' ? 'native' : 'reconstructed'}`}>
            <Icon name={ddlSource === 'native' ? 'check' : 'info'} size={12} />
            {ddlSource === 'native' ? t('dbviews.ddlSourceNative') : t('dbviews.ddlSourceReconstructed')}
            {nativeDdl?.engineDetail ? ` · ${nativeDdl.engineDetail}` : ''}
          </span>
          <label className="db-check-toggle">
            <input
              type="checkbox"
              data-testid="ddl-include-storage"
              checked={includeStorage}
              onChange={e => setIncludeStorage(e.target.checked)}
            />
            <span className="db-check-box" aria-hidden="true">
              {includeStorage && <Icon name="check" size={10} />}
            </span>
            <span>{t('dbviews.ddlIncludeStorage')}</span>
          </label>
        </div>
      )}
      {tab === 'ddl' && !ddlLoading && ddlSource !== 'native' && (
        <div className="db-metadata-notice">
          <Icon name="info" size={14} />
          <span>{nativeDdl?.warnings?.[0] || t('dbviews.structureWorkspace.ddlDerived')}</span>
        </div>
      )}
      {tab === 'ddl' && !ddlLoading && ddlSource === 'native' && nativeDdl?.warnings && nativeDdl.warnings.length > 0 && (
        <div className="db-metadata-notice">
          <Icon name="info" size={14} />
          <span>{nativeDdl.warnings.join(' ')}</span>
        </div>
      )}
      {tab === 'ddl' && copyErr && <div role="alert" className="db-metadata-error">{copyErr}</div>}

      <div className="grow db-structure-content" style={{ overflow: 'auto' }}>
        {loading && <div role="status" className="db-metadata-state"><Icon name="loader" size={20} />{t('dbviews.structureWorkspace.loading')}</div>}
        {!loading && structErr && <div role="alert" className="db-metadata-state db-metadata-error"><Icon name="alert-triangle" size={20} />{structErr}</div>}
        {!loading && !structErr && empty && <Empty icon="search" text={t(needle ? 'dbviews.structureWorkspace.noMatches' : 'dbviews.structureWorkspace.empty')} />}

        {/* ---- TAB 1: COLUMNS (bidirectional inline draft + reorder + per-row undo) ---- */}
        {!loading && !structErr && !empty && tab === 'columns' && (
          <table style={tblStyle}>
            <thead>
              <tr>
                {['', t('dbviews.colName'), t('dbviews.colType'), t('dbviews.colNullable'), t('dbviews.colDefault'), t('dbviews.colKey'), t('dbviews.colComment')].map((h, i) => (
                  <th key={i} style={{ ...thCell, width: colWidth[i], textAlign: i === 3 ? 'center' : 'left' }}>{h}</th>
                ))}
                {editable && <th style={{ ...thCell, width: 142, textAlign: 'right' }} />}
              </tr>
            </thead>
            <tbody>
              {columns.map(({ value: c, index: rowIdx, ordinal }) => {
                const isInline = editable && (c.status === 'added' || inlineEditRowId === c.id)
                const isFirst = rowIdx === 0
                const isLast = rowIdx === draft.columns.length - 1
                return (
                  <tr
                    key={c.id}
                    data-testid={`struct-col-row-${c.name || c.id}`}
                    data-draft-status={c.status}
                    className={rowStatusClass(c.status)}
                    style={{ background: rowIdx % 2 ? 'var(--surface-subtle)' : 'transparent' }}
                  >
                    <td style={{ ...tdCell, padding: '8px 4px', width: 40, color: 'var(--text-disabled)', textAlign: 'center', whiteSpace: 'nowrap' }}>
                      {c.status === 'added' ? '+' : ordinal}
                    </td>
                    <td
                      style={{ ...tdCell, ...ellCell, cursor: editable && !isInline ? 'text' : undefined }}
                      onClick={() => { if (editable && !isInline && c.status !== 'deleted') setInlineEditRowId(c.id) }}
                      title={editable && !isInline ? t('structDesigner.clickToEdit') : c.name}
                    >
                      {isInline ? (
                        <input
                          autoFocus={c.status === 'added' && !c.name}
                          className="db-struct-cell-input mono"
                          aria-label={t('dbviews.colName')}
                          value={c.name}
                          placeholder="column_name"
                          onChange={e => setDraft(prev => updateDraftColumn(prev, c.id, { name: e.target.value }))}
                        />
                      ) : (
                        <span className="row gap6" style={{ minWidth: 0 }}>
                          <Icon
                            name={c.primaryKey ? 'key' : c.key === 'FK' ? 'link' : 'hash'}
                            size={12}
                            style={{ flex: 'none', color: c.key ? keyTone[c.key] : 'var(--text-disabled)' }}
                          />
                          <span className="mono" style={{ fontWeight: 600, color: 'var(--text-primary)', overflow: 'hidden', textOverflow: 'ellipsis', whiteSpace: 'nowrap' }} title={c.name}>
                            {c.name}
                          </span>
                          {statusBadge(c.status)}
                        </span>
                      )}
                    </td>
                    <td
                      style={{ ...tdCell, ...ellCell, cursor: editable && !isInline ? 'text' : undefined }}
                      title={c.type}
                      onClick={() => { if (editable && !isInline && c.status !== 'deleted') setInlineEditRowId(c.id) }}
                    >
                      {isInline ? (
                        <input
                          className="db-struct-cell-input mono"
                          aria-label={t('dbviews.colType')}
                          value={c.type}
                          placeholder="text"
                          onChange={e => setDraft(prev => updateDraftColumn(prev, c.id, { type: e.target.value }))}
                        />
                      ) : (
                        <span className="mono" style={{ color: 'var(--signal-blue)' }}>{c.type}</span>
                      )}
                    </td>
                    <td style={{ ...tdCell, textAlign: 'center' }}>
                      {editable && hasDdl ? (
                        <input
                          type="checkbox"
                          aria-label={`${t('dbviews.colNullable')} ${c.name}`}
                          checked={c.nullable}
                          disabled={c.status === 'deleted'}
                          onChange={e => setDraft(prev => updateDraftColumn(prev, c.id, { nullable: e.target.checked }))}
                        />
                      ) : (
                        <span className="mono" style={{ color: c.nullable ? 'var(--text-faint)' : 'var(--text-secondary)', fontSize: 10 }}>
                          {c.nullable ? 'NULL' : 'NOT NULL'}
                        </span>
                      )}
                    </td>
                    <td
                      style={{ ...tdCell, ...ellCell, cursor: editable && !isInline ? 'text' : undefined }}
                      title={c.default || undefined}
                      onClick={() => { if (editable && !isInline && c.status !== 'deleted') setInlineEditRowId(c.id) }}
                    >
                      {isInline ? (
                        <input
                          className="db-struct-cell-input mono"
                          aria-label={t('dbviews.colDefault')}
                          value={c.default}
                          placeholder="—"
                          onChange={e => setDraft(prev => updateDraftColumn(prev, c.id, { default: e.target.value }))}
                        />
                      ) : (
                        <span className="mono" style={{ color: 'var(--text-tertiary)', fontSize: 11.5 }}>{c.default || '—'}</span>
                      )}
                    </td>
                    <td style={{ ...tdCell, padding: '8px 6px', whiteSpace: 'nowrap' }}>
                      {isInline ? (
                        <label className="row gap4" style={{ cursor: 'pointer', fontSize: 10.5, whiteSpace: 'nowrap' }}>
                          <input
                            type="checkbox"
                            checked={c.primaryKey}
                            onChange={e => setDraft(prev => updateDraftColumn(prev, c.id, { primaryKey: e.target.checked }))}
                          />
                          <span className="mono">{t('structDesigner.colPrimaryKey')}</span>
                        </label>
                      ) : (
                        c.key ? (
                          <span className="badge-accent" style={{ background: `color-mix(in srgb, ${keyTone[c.key]} 16%, transparent)`, color: keyTone[c.key] }}>
                            {c.key}
                          </span>
                        ) : ''
                      )}
                    </td>
                    <td
                      style={{ ...tdCell, color: 'var(--text-faint)', fontSize: 11.5, maxWidth: 0, overflow: 'hidden', textOverflow: 'ellipsis', whiteSpace: 'nowrap', cursor: editable && !isInline ? 'text' : undefined }}
                      title={c.comment || undefined}
                      onClick={() => { if (editable && !isInline && c.status !== 'deleted') setInlineEditRowId(c.id) }}
                    >
                      {isInline ? (
                        <input
                          className="db-struct-cell-input"
                          aria-label={t('dbviews.colComment')}
                          value={c.comment}
                          placeholder={t('dbviews.colCommentPlaceholder')}
                          onChange={e => setDraft(prev => updateDraftColumn(prev, c.id, { comment: e.target.value }))}
                        />
                      ) : (
                        c.comment
                      )}
                    </td>
                    {editable && (
                      <td style={{ ...tdCell, textAlign: 'right', whiteSpace: 'nowrap' }}>
                        <span className="structrow-actions row gap4" style={{ justifyContent: 'flex-end' }}>
                          <IconBtn
                            name="chevron-up"
                            size={12}
                            variant="bare"
                            title={t('structDesigner.moveUp')}
                            disabled={isFirst}
                            onClick={() => setDraft(prev => moveDraftColumn(prev, c.id, -1))}
                          />
                          <IconBtn
                            name="chevron-down"
                            size={12}
                            variant="bare"
                            title={t('structDesigner.moveDown')}
                            disabled={isLast}
                            onClick={() => setDraft(prev => moveDraftColumn(prev, c.id, 1))}
                          />
                          <IconBtn
                            name="pencil"
                            size={13}
                            variant="bare"
                            title={t('dbviews.editColumn')}
                            onClick={() => openEditModal(c)}
                          />
                          {c.status !== 'orig' && (
                            <IconBtn
                              name="rotate-ccw"
                              size={12}
                              variant="bare"
                              title={t('structDesigner.revertRow')}
                              onClick={() => {
                                if (inlineEditRowId === c.id) setInlineEditRowId(null)
                                setDraft(prev => revertDraftColumn(prev, c.id))
                              }}
                            />
                          )}
                          <IconBtn
                            name={c.status === 'deleted' ? 'rotate-ccw' : 'trash-2'}
                            size={13}
                            variant="bare"
                            title={c.status === 'deleted' ? t('structDesigner.undoDropColumn') : t('dbviews.dropColumn')}
                            style={c.status === 'deleted' ? undefined : { color: 'var(--danger-fg)' }}
                            onClick={() => {
                              if (inlineEditRowId === c.id) setInlineEditRowId(null)
                              setDraft(prev => toggleDeleteDraftColumn(prev, c.id))
                            }}
                          />
                        </span>
                      </td>
                    )}
                  </tr>
                )
              })}
            </tbody>
          </table>
        )}

        {/* ---- TAB 2: INDEXES ---- */}
        {!loading && !structErr && !empty && tab === 'indexes' && (
          <table style={tblStyle}>
            <thead>
              <tr>
                {['', t('dbviews.idxName'), t('dbviews.idxCols'), t('dbviews.idxUnique'), t('dbviews.idxMethod')].map((h, i) => (
                  <th key={i} style={{ ...thCell, width: i === 0 ? 36 : undefined }}>{h}</th>
                ))}
                {editable && <th style={{ ...thCell, width: 84, textAlign: 'right' }} />}
              </tr>
            </thead>
            <tbody>
              {indexes.map(({ value: ix, ordinal: i }) => (
                <tr key={ix.id} className={rowStatusClass(ix.status)} style={{ background: i % 2 ? 'var(--surface-subtle)' : 'transparent' }}>
                  <td style={{ ...tdCell, width: 30, textAlign: 'center', color: 'var(--text-disabled)' }}>{ix.status === 'added' ? '+' : i + 1}</td>
                  <td style={tdCell}>
                    <span className="row gap6">
                      <Icon name="gauge" size={12} style={{ color: ix.unique ? 'var(--signal-amber)' : 'var(--text-faint)' }} />
                      <span className="mono" style={{ fontWeight: 600 }}>{ix.name}</span>
                      {statusBadge(ix.status)}
                    </span>
                  </td>
                  <td style={tdCell}><span className="mono" style={{ color: 'var(--signal-blue)' }}>{ix.columns}</span></td>
                  <td style={tdCell}>
                    {ix.unique
                      ? <span className="badge-accent" style={{ background: 'color-mix(in srgb, var(--signal-amber) 16%, transparent)', color: 'var(--signal-amber)' }}>UNIQUE</span>
                      : <span style={{ color: 'var(--text-faint)' }}>—</span>}
                  </td>
                  <td style={tdCell}><span className="chip mono" style={{ height: 20 }}>{ix.method}</span></td>
                  {editable && (
                    <td style={{ ...tdCell, textAlign: 'right', whiteSpace: 'nowrap' }}>
                      <span className="structrow-actions row gap4" style={{ justifyContent: 'flex-end' }}>
                        {ix.status !== 'orig' && (
                          <IconBtn name="rotate-ccw" size={12} variant="bare" title={t('structDesigner.revertRow')} onClick={() => setDraft(prev => revertDraftIndex(prev, ix.id))} />
                        )}
                        {ix.status === 'orig' ? (
                          <IconBtn name="trash-2" size={13} variant="bare" title={t('dbviews.dropIndex')} style={{ color: 'var(--danger-fg)' }} onClick={() => startChildDrop('INDEX', ix.name)} />
                        ) : ix.status === 'added' ? (
                          <IconBtn name="trash-2" size={13} variant="bare" title={t('dbviews.dropIndex')} style={{ color: 'var(--danger-fg)' }} onClick={() => setDraft(prev => toggleDeleteDraftIndex(prev, ix.id))} />
                        ) : null}
                      </span>
                    </td>
                  )}
                </tr>
              ))}
            </tbody>
          </table>
        )}

        {/* ---- TAB 3: FOREIGN KEYS ---- */}
        {!loading && !structErr && !empty && tab === 'fks' && (
          draft.fks.length ? (
            <table style={tblStyle}>
              <thead>
                <tr>
                  {['', t('dbviews.fkCol'), t('dbviews.fkRef'), 'ON DELETE', 'ON UPDATE'].map((h, i) => (
                    <th key={i} style={{ ...thCell, width: i === 0 ? 36 : undefined }}>{h}</th>
                  ))}
                  {editable && <th style={{ ...thCell, width: 84, textAlign: 'right' }} />}
                </tr>
              </thead>
              <tbody>
                {fks.map(({ value: fk, ordinal: i }) => (
                  <tr key={fk.id} className={rowStatusClass(fk.status)} style={{ background: i % 2 ? 'var(--surface-subtle)' : 'transparent' }}>
                    <td style={{ ...tdCell, width: 30, textAlign: 'center', color: 'var(--text-disabled)' }}>{fk.status === 'added' ? '+' : i + 1}</td>
                    <td style={tdCell}>
                      <span className="row gap6">
                        <Icon name="link" size={12} style={{ color: 'var(--signal-blue)' }} />
                        <span className="mono" style={{ fontWeight: 600 }}>{fk.column}</span>
                        {statusBadge(fk.status)}
                      </span>
                    </td>
                    <td style={tdCell}><span className="mono" style={{ color: 'var(--signal-blue)' }}>{fk.refDisplay}</span></td>
                    <td style={tdCell}><span className="chip mono" style={{ height: 20 }}>{fk.onDelete}</span></td>
                    <td style={tdCell}><span className="chip mono" style={{ height: 20 }}>{fk.onUpdate}</span></td>
                    {editable && (
                      <td style={{ ...tdCell, textAlign: 'right', whiteSpace: 'nowrap' }}>
                        <span className="structrow-actions row gap4" style={{ justifyContent: 'flex-end' }}>
                          {fk.status !== 'orig' && (
                            <IconBtn name="rotate-ccw" size={12} variant="bare" title={t('structDesigner.revertRow')} onClick={() => setDraft(prev => revertDraftFk(prev, fk.id))} />
                          )}
                          {fk.status === 'added' ? (
                            <IconBtn name="trash-2" size={13} variant="bare" title={t('dbviews.dropFk')} style={{ color: 'var(--danger-fg)' }} onClick={() => setDraft(prev => toggleDeleteDraftFk(prev, fk.id))} />
                          ) : fk.name ? (
                            <IconBtn name="trash-2" size={13} variant="bare" title={t('dbviews.dropFk')} style={{ color: 'var(--danger-fg)' }} onClick={() => startChildDrop('FOREIGN_KEY', fk.name)} />
                          ) : canSqliteRebuild ? (
                            <IconBtn name="trash-2" size={13} variant="bare" title={t('structDesigner.stageDropItem')} style={{ color: 'var(--danger-fg)' }} onClick={() => setDraft(prev => toggleDeleteDraftFk(prev, fk.id))} />
                          ) : null}
                        </span>
                      </td>
                    )}
                  </tr>
                ))}
              </tbody>
            </table>
          ) : <Empty icon="link" text={t('dbviews.noFks')} />
        )}

        {/* ---- TAB 4: CONSTRAINTS ---- */}
        {!loading && !structErr && !empty && tab === 'constraints' && (
          draft.constraints.length ? (
            <table style={tblStyle}>
              <thead>
                <tr>
                  {['', t('dbviews.conName'), t('dbviews.conKind'), t('dbviews.conExpression'), t('dbviews.conEnforced')].map((h, i) => (
                    <th key={i} style={{ ...thCell, width: i === 0 ? 36 : i === 2 ? 110 : i === 4 ? 80 : undefined }}>{h}</th>
                  ))}
                  {editable && <th style={{ ...thCell, width: 84, textAlign: 'right' }} />}
                </tr>
              </thead>
              <tbody>
                {constraints.map(({ value: con, ordinal: i }) => (
                  <tr key={con.id} className={rowStatusClass(con.status)} style={{ background: i % 2 ? 'var(--surface-subtle)' : 'transparent' }}>
                    <td style={{ ...tdCell, width: 30, textAlign: 'center', color: 'var(--text-disabled)' }}>{con.status === 'added' ? '+' : i + 1}</td>
                    <td style={{ ...tdCell, ...ellCell }} title={con.name}>
                      <span className="row gap6">
                        <Icon name="shield" size={12} style={{ color: 'var(--signal-amber)', flex: 'none' }} />
                        <span className="mono ell" style={{ fontWeight: 600 }}>{con.name || '—'}</span>
                        {statusBadge(con.status)}
                      </span>
                    </td>
                    <td style={tdCell}><span className="chip mono" style={{ height: 20 }}>{con.kind}</span></td>
                    <td style={{ ...tdCell, ...ellCell }} title={con.expression || undefined}>
                      <span className="mono" style={{ color: 'var(--signal-blue)' }}>{con.expression || con.columns || '—'}</span>
                    </td>
                    <td style={tdCell}>
                      <span className="mono" style={{ fontSize: 11, color: con.enforced === false ? 'var(--text-faint)' : 'var(--signal-green)' }}>
                        {con.enforced === false ? 'NO' : 'YES'}
                      </span>
                    </td>
                    {editable && (
                      <td style={{ ...tdCell, textAlign: 'right', whiteSpace: 'nowrap' }}>
                        <span className="structrow-actions row gap4" style={{ justifyContent: 'flex-end' }}>
                          {con.status !== 'orig' && (
                            <IconBtn name="rotate-ccw" size={12} variant="bare" title={t('structDesigner.revertRow')} onClick={() => setDraft(prev => revertDraftConstraint(prev, con.id))} />
                          )}
                          {con.status === 'added' ? (
                            <IconBtn name="trash-2" size={13} variant="bare" title={t('dbviews.dropConstraint')} style={{ color: 'var(--danger-fg)' }} onClick={() => setDraft(prev => toggleDeleteDraftConstraint(prev, con.id))} />
                          ) : con.name ? (
                            <IconBtn name="trash-2" size={13} variant="bare" title={t('dbviews.dropConstraint')} style={{ color: 'var(--danger-fg)' }} onClick={() => startChildDrop('CONSTRAINT', con.name)} />
                          ) : null}
                        </span>
                      </td>
                    )}
                  </tr>
                ))}
              </tbody>
            </table>
          ) : <Empty icon="shield" text={t('dbviews.noConstraints')} />
        )}

        {/* ---- TAB 5: TRIGGERS ---- */}
        {!loading && !structErr && !empty && tab === 'triggers' && (
          draft.triggers.length ? (
            <table style={tblStyle}>
              <thead>
                <tr>
                  {['', t('dbviews.trgName'), t('dbviews.trgTiming'), t('dbviews.trgEvent')].map((h, i) => (
                    <th key={i} style={{ ...thCell, width: i === 0 ? 36 : undefined }}>{h}</th>
                  ))}
                  {editable && <th style={{ ...thCell, width: 84, textAlign: 'right' }} />}
                </tr>
              </thead>
              <tbody>
                {triggers.map(({ value: tr, ordinal: i }) => (
                  <tr key={tr.id} className={rowStatusClass(tr.status)} style={{ background: i % 2 ? 'var(--surface-subtle)' : 'transparent' }}>
                    <td style={{ ...tdCell, width: 30, textAlign: 'center', color: 'var(--text-disabled)' }}>{tr.status === 'added' ? '+' : i + 1}</td>
                    <td style={tdCell}>
                      <span className="row gap6">
                        <Icon name="zap" size={12} style={{ color: 'var(--signal-violet)' }} />
                        <span className="mono" style={{ fontWeight: 600 }}>{tr.name}</span>
                        {statusBadge(tr.status)}
                      </span>
                    </td>
                    <td style={tdCell}>{tr.timing ? <span className="chip mono" style={{ height: 20 }}>{tr.timing}</span> : <span style={{ color: 'var(--text-faint)' }}>—</span>}</td>
                    <td style={tdCell}>{tr.event ? <span className="chip mono" style={{ height: 20 }}>{tr.event}</span> : <span style={{ color: 'var(--text-faint)' }}>—</span>}</td>
                    {editable && (
                      <td style={{ ...tdCell, textAlign: 'right', whiteSpace: 'nowrap' }}>
                        <span className="structrow-actions row gap4" style={{ justifyContent: 'flex-end' }}>
                          {tr.status !== 'orig' && (
                            <IconBtn name="rotate-ccw" size={12} variant="bare" title={t('structDesigner.revertRow')} onClick={() => setDraft(prev => revertDraftTrigger(prev, tr.id))} />
                          )}
                          {tr.status === 'added' ? (
                            <IconBtn name="trash-2" size={13} variant="bare" title={t('dbviews.dropTrigger')} style={{ color: 'var(--danger-fg)' }} onClick={() => setDraft(prev => toggleDeleteDraftTrigger(prev, tr.id))} />
                          ) : (
                            <IconBtn name="trash-2" size={13} variant="bare" title={t('dbviews.dropTrigger')} style={{ color: 'var(--danger-fg)' }} onClick={() => startChildDrop('TRIGGER', tr.name)} />
                          )}
                        </span>
                      </td>
                    )}
                  </tr>
                ))}
              </tbody>
            </table>
          ) : <Empty icon="zap" text={t('dbviews.noTriggers')} />
        )}

        {/* ---- TAB 6: PARTITIONS ---- */}
        {!loading && !structErr && !empty && tab === 'partitions' && (
          draft.partitions.length ? (
            <table style={tblStyle}>
              <thead>
                <tr>
                  {['', t('dbviews.partName'), t('dbviews.partStrategy'), t('dbviews.partExpression'), t('dbviews.partRows'), t('dbviews.partSize')].map((h, i) => (
                    <th key={i} style={{ ...thCell, width: i === 0 ? 36 : i === 2 ? 96 : i === 4 ? 92 : i === 5 ? 92 : undefined }}>{h}</th>
                  ))}
                  {editable && <th style={{ ...thCell, width: 84, textAlign: 'right' }} />}
                </tr>
              </thead>
              <tbody>
                {partitions.map(({ value: p, ordinal: i }) => (
                  <tr key={p.id} className={rowStatusClass(p.status)} style={{ background: i % 2 ? 'var(--surface-subtle)' : 'transparent' }}>
                    <td style={{ ...tdCell, width: 30, textAlign: 'center', color: 'var(--text-disabled)' }}>{p.status === 'added' ? '+' : i + 1}</td>
                    <td style={{ ...tdCell, ...ellCell }} title={p.name}>
                      <span className="row gap6">
                        <Icon name="layout-grid" size={12} style={{ color: 'var(--signal-blue)', flex: 'none' }} />
                        <span className="mono ell" style={{ fontWeight: 600 }}>{p.name}</span>
                        {statusBadge(p.status)}
                      </span>
                    </td>
                    <td style={tdCell}>{p.strategy ? <span className="chip mono" style={{ height: 20 }}>{p.strategy}</span> : <span style={{ color: 'var(--text-faint)' }}>—</span>}</td>
                    <td style={{ ...tdCell, ...ellCell }} title={p.expression || undefined}><span className="mono" style={{ color: 'var(--text-secondary)' }}>{p.expression || '—'}</span></td>
                    <td style={tdCell}><span className="mono">{p.rowsEstimate != null ? p.rowsEstimate.toLocaleString() : '—'}</span></td>
                    <td style={tdCell}><span className="mono">{p.sizeBytes != null ? `${(p.sizeBytes / 1024).toFixed(1)} KiB` : '—'}</span></td>
                    {editable && (
                      <td style={{ ...tdCell, textAlign: 'right', whiteSpace: 'nowrap' }}>
                        <span className="structrow-actions row gap4" style={{ justifyContent: 'flex-end' }}>
                          {p.status !== 'orig' && (
                            <IconBtn name="rotate-ccw" size={12} variant="bare" title={t('structDesigner.revertRow')} onClick={() => setDraft(prev => revertDraftPartition(prev, p.id))} />
                          )}
                          {p.status === 'added' ? (
                            <IconBtn name="trash-2" size={13} variant="bare" title={t('dbviews.dropPartition')} style={{ color: 'var(--danger-fg)' }} onClick={() => setDraft(prev => toggleDeleteDraftPartition(prev, p.id))} />
                          ) : p.name ? (
                            <IconBtn name="trash-2" size={13} variant="bare" title={t('dbviews.dropPartition')} style={{ color: 'var(--danger-fg)' }} onClick={() => startChildDrop('PARTITION', p.name)} />
                          ) : null}
                        </span>
                      </td>
                    )}
                  </tr>
                ))}
              </tbody>
            </table>
          ) : <Empty icon="layout-grid" text={t('dbviews.noPartitions')} />
        )}

        {/* ---- TAB 7: NATIVE DDL ---- */}
        {!loading && !structErr && !empty && tab === 'ddl' && (
          ddlLoading
            ? <div role="status" className="db-metadata-state"><Icon name="loader" size={20} />{t('dbviews.ddlLoading')}</div>
            : <pre data-testid="ddl-code-view" className="mono" style={{ margin: 0, padding: 16, fontSize: 12.5, lineHeight: 1.7, color: 'var(--text-secondary)', whiteSpace: 'pre-wrap' }}
                dangerouslySetInnerHTML={{ __html: highlightSQL(effectiveDdl) }} />
        )}
      </div>

      {/* Collapsible table physical options & comment editor (same unified draft state) */}
      {editable && hasDdl && tab !== 'ddl' && !loading && !structErr && (
        <div className="db-struct-options-bar">
          <button
            type="button"
            className="db-struct-options-toggle"
            data-testid="struct-options-toggle"
            aria-expanded={optionsExpanded}
            onClick={() => setOptionsExpanded(v => !v)}
          >
            <Icon name={optionsExpanded ? 'chevron-down' : 'chevron-right'} size={12} />
            <span>{t('structDesigner.tableOptionsTitle')}</span>
            {draftSummary.optionsChanged && <span className="db-struct-status-badge mod">{t('structDesigner.badgeModified')}</span>}
          </button>
          {optionsExpanded && (
            <div className="db-struct-options-grid">
              <label className="col" style={{ gap: 4 }}>
                <span style={{ fontSize: 10.5, color: 'var(--text-tertiary)' }}>{t('structDesigner.tableComment')}</span>
                <input
                  className="db-struct-cell-input"
                  value={draft.options.comment}
                  onChange={e => setDraft(prev => updateTableOptionsDraft(prev, { comment: e.target.value }))}
                />
              </label>
              {dialect === 'mysql' ? (
                <>
                  <label className="col" style={{ gap: 4 }}>
                    <span style={{ fontSize: 10.5, color: 'var(--text-tertiary)' }}>{t('structDesigner.tableEngine')}</span>
                    <input
                      className="db-struct-cell-input mono"
                      value={draft.options.engine}
                      placeholder="InnoDB"
                      onChange={e => setDraft(prev => updateTableOptionsDraft(prev, { engine: e.target.value }))}
                    />
                  </label>
                  <label className="col" style={{ gap: 4 }}>
                    <span style={{ fontSize: 10.5, color: 'var(--text-tertiary)' }}>{t('structDesigner.tableCharset')}</span>
                    <input
                      className="db-struct-cell-input mono"
                      value={draft.options.charset}
                      placeholder="utf8mb4"
                      onChange={e => setDraft(prev => updateTableOptionsDraft(prev, { charset: e.target.value }))}
                    />
                  </label>
                </>
              ) : canSqliteRebuild ? (
                <>
                  <label className="row gap6" style={{ alignItems: 'center', fontSize: 11.5, color: 'var(--text-secondary)', cursor: 'pointer', paddingTop: 14 }}>
                    <input
                      type="checkbox"
                      checked={draft.options.withoutRowid}
                      onChange={e => setDraft(prev => updateTableOptionsDraft(prev, { withoutRowid: e.target.checked }))}
                    />
                    <span className="mono">{t('structDesigner.tableWithoutRowid')}</span>
                  </label>
                  <label className="row gap6" style={{ alignItems: 'center', fontSize: 11.5, color: 'var(--text-secondary)', cursor: 'pointer', paddingTop: 14 }}>
                    <input
                      type="checkbox"
                      checked={draft.options.strict}
                      onChange={e => setDraft(prev => updateTableOptionsDraft(prev, { strict: e.target.checked }))}
                    />
                    <span className="mono">{t('structDesigner.tableStrict')}</span>
                  </label>
                </>
              ) : (
                <>
                  <label className="col" style={{ gap: 4 }}>
                    <span style={{ fontSize: 10.5, color: 'var(--text-tertiary)' }}>{t('structDesigner.tableTablespace')}</span>
                    <input
                      className="db-struct-cell-input mono"
                      value={draft.options.tablespace}
                      placeholder="pg_default"
                      onChange={e => setDraft(prev => updateTableOptionsDraft(prev, { tablespace: e.target.value }))}
                    />
                  </label>
                  <label className="col" style={{ gap: 4 }}>
                    <span style={{ fontSize: 10.5, color: 'var(--text-tertiary)' }}>{t('structDesigner.tableStorageParams')}</span>
                    <input
                      className="db-struct-cell-input mono"
                      value={draft.options.storageParameters}
                      placeholder="fillfactor=80"
                      onChange={e => setDraft(prev => updateTableOptionsDraft(prev, { storageParameters: e.target.value }))}
                    />
                  </label>
                </>
              )}
              {draftSummary.optionsChanged && (
                <div className="row" style={{ alignItems: 'flex-end' }}>
                  <Btn size="sm" variant="ghost" icon="rotate-ccw" onClick={() => setDraft(prev => resetTableOptionsDraft(prev))}>
                    {t('structDesigner.resetDraft')}
                  </Btn>
                </div>
              )}
            </div>
          )}
        </div>
      )}

      {/* Preserved bottom table comment bar */}
      {!loading && !structErr && st.comment && (
        <div className="db-metadata-comment" title={st.comment}>{st.comment}</div>
      )}

      {/* Unified bottom multi-change draft bar (`#struct-draft-bar`) */}
      {draftSummary.hasChanges && tab !== 'ddl' && !loading && !structErr && (
        <div id="struct-draft-bar" data-testid="struct-draft-bar" className="db-struct-draft-bar">
          <span className="db-struct-draft-dot" aria-hidden="true" />
          <span className="ell" style={{ fontWeight: 600 }}>
            {t('structDesigner.pendingChanges', { count: draftSummary.totalChanges })}
          </span>
          <div className="db-struct-draft-pills">
            {draftSummary.columnsAdded > 0 && <span className="db-struct-draft-pill mono">{t('structDesigner.summaryAddCols', { count: draftSummary.columnsAdded })}</span>}
            {draftSummary.columnsModified > 0 && <span className="db-struct-draft-pill mono">{t('structDesigner.summaryModCols', { count: draftSummary.columnsModified })}</span>}
            {draftSummary.columnsDeleted > 0 && <span className="db-struct-draft-pill mono">{t('structDesigner.summaryDelCols', { count: draftSummary.columnsDeleted })}</span>}
            {draftSummary.columnsReordered && <span className="db-struct-draft-pill">{t('structDesigner.summaryReordered')}</span>}
            {draftSummary.indexesChanged > 0 && <span className="db-struct-draft-pill mono">{t('structDesigner.summaryIndexes', { count: draftSummary.indexesChanged })}</span>}
            {draftSummary.fksChanged > 0 && <span className="db-struct-draft-pill mono">{t('structDesigner.summaryFks', { count: draftSummary.fksChanged })}</span>}
            {draftSummary.constraintsChanged > 0 && <span className="db-struct-draft-pill mono">{t('structDesigner.summaryConstraints', { count: draftSummary.constraintsChanged })}</span>}
            {draftSummary.triggersChanged > 0 && <span className="db-struct-draft-pill mono">{t('structDesigner.summaryTriggers', { count: draftSummary.triggersChanged })}</span>}
            {draftSummary.partitionsChanged > 0 && <span className="db-struct-draft-pill mono">{t('structDesigner.summaryPartitions', { count: draftSummary.partitionsChanged })}</span>}
            {draftSummary.optionsChanged && <span className="db-struct-draft-pill">{t('structDesigner.summaryOptions')}</span>}
          </div>
          <div className="grow" />
          <Btn size="sm" variant="ghost" testId="struct-draft-reset" onClick={handleResetDraft} disabled={busy}>
            {t('structDesigner.resetDraft')}
          </Btn>
          {/* Strict capability gate: ONLY render SQLite rebuild button when `caps?.sqliteRebuild === true` */}
          {canSqliteRebuild && (
            <Btn
              size="sm"
              variant="secondary"
              testId="btn-sqlite-rebuild"
              onClick={() => openDraftPreviewFromState(draft, true)}
              disabled={busy}
            >
              {t('structDesigner.sqliteRebuildBtn')}
            </Btn>
          )}
          <Btn
            size="sm"
            variant="primary"
            testId="struct-draft-preview"
            onClick={() => openDraftPreviewFromState(draft, false)}
            disabled={busy}
          >
            {previewLoading ? t('structDesigner.previewLoading') : t('structDesigner.previewAlterSql')}
          </Btn>
        </div>
      )}

      {/* Column edit modal (preserves legacy Edit column workflow + adds "Add to draft") */}
      {form && (
        <div
          data-modal-backdrop="true"
          onClick={() => setForm(null)}
          style={{ position: 'fixed', inset: 0, zIndex: 70, background: 'var(--backdrop-bg)', backdropFilter: 'blur(3px)', display: 'grid', placeItems: 'center' }}
        >
          <div
            onClick={e => e.stopPropagation()}
            className="pop-in"
            style={{ width: 460, maxWidth: '90%', background: 'var(--surface-card)', borderRadius: 18, border: '1px solid var(--border-hairline)', boxShadow: 'var(--shadow-window)', overflow: 'hidden', display: 'flex', flexDirection: 'column' }}
          >
            <div className="row" style={{ justifyContent: 'space-between', padding: '18px 20px 14px', borderBottom: '1px solid var(--border-hairline)' }}>
              <span style={{ fontSize: 15, fontWeight: 700, letterSpacing: '-0.2px' }}>
                {form.mode === 'add' ? t('dbviews.addColumnTitle') : t('dbviews.editColumnTitle')}
              </span>
              <IconBtn name="x" size={16} variant="bare" onClick={() => setForm(null)} />
            </div>
            <div className="col" style={{ gap: 12, padding: '16px 20px 20px' }}>
              <label className="col" style={{ gap: 5 }}>
                <span style={{ fontSize: 11.5, fontWeight: 600, color: 'var(--text-tertiary)' }}>{t('dbviews.colName')}</span>
                <input
                  autoFocus
                  value={form.name}
                  onChange={e => setForm(f => f && { ...f, name: e.target.value })}
                  onKeyDown={e => { if (e.key === 'Enter') submitFormPreview() }}
                  style={inputStyle}
                />
              </label>
              <label className="col" style={{ gap: 5 }}>
                <span style={{ fontSize: 11.5, fontWeight: 600, color: 'var(--text-tertiary)' }}>{t('dbviews.colType')}</span>
                <input
                  value={form.type}
                  onChange={e => setForm(f => f && { ...f, type: e.target.value })}
                  placeholder="text, integer, timestamptz…"
                  onKeyDown={e => { if (e.key === 'Enter') submitFormPreview() }}
                  style={{ ...inputStyle, fontFamily: 'var(--font-mono, monospace)' }}
                />
              </label>
              <div className="row" style={{ justifyContent: 'space-between', gap: 12, alignItems: 'center' }}>
                <span style={{ fontSize: 11.5, fontWeight: 600, color: 'var(--text-tertiary)' }}>{t('dbviews.colNullable')}</span>
                <Toggle on={form.nullable} onChange={v => setForm(f => f && { ...f, nullable: v })} />
              </div>
              <label className="col" style={{ gap: 5 }}>
                <span style={{ fontSize: 11.5, fontWeight: 600, color: 'var(--text-tertiary)' }}>
                  {t('dbviews.colDefault')} <span style={{ color: 'var(--text-faint)', fontWeight: 400 }}>({t('dbviews.optional')})</span>
                </span>
                <input
                  value={form.default}
                  onChange={e => setForm(f => f && { ...f, default: e.target.value })}
                  placeholder="0, 'pending', now()…"
                  onKeyDown={e => { if (e.key === 'Enter') submitFormPreview() }}
                  style={{ ...inputStyle, fontFamily: 'var(--font-mono, monospace)' }}
                />
              </label>
              <label className="col" style={{ gap: 5 }}>
                <span style={{ fontSize: 11.5, fontWeight: 600, color: 'var(--text-tertiary)' }}>
                  {t('dbviews.colComment')} <span style={{ color: 'var(--text-faint)', fontWeight: 400 }}>({t('dbviews.optional')})</span>
                </span>
                <input
                  value={form.comment}
                  onChange={e => setForm(f => f && { ...f, comment: e.target.value })}
                  placeholder={t('dbviews.colCommentPlaceholder')}
                  onKeyDown={e => { if (e.key === 'Enter') submitFormPreview() }}
                  style={inputStyle}
                />
              </label>
              <div className="row gap8" style={{ justifyContent: 'flex-end', marginTop: 2 }}>
                <Btn variant="ghost" onClick={() => setForm(null)}>{t('dbviews.cancel')}</Btn>
                <Btn variant="secondary" onClick={stageFormIntoDraft} disabled={!form.name.trim() || !form.type.trim()}>
                  {t('structDesigner.addToDraft')}
                </Btn>
                <Btn variant="primary" icon="arrow-right" onClick={submitFormPreview} disabled={!form.name.trim() || !form.type.trim()}>
                  {t('dbviews.previewSql')}
                </Btn>
              </div>
            </div>
          </div>
        </div>
      )}

      {/* Stage new index / FK / constraint / trigger / partition into the unified draft */}
      {childAdd && (
        <div
          data-modal-backdrop="true"
          onClick={() => setChildAdd(null)}
          style={{ position: 'fixed', inset: 0, zIndex: 70, background: 'var(--backdrop-bg)', backdropFilter: 'blur(3px)', display: 'grid', placeItems: 'center' }}
        >
          <div
            data-testid={`struct-add-${childAdd.kind}-modal`}
            onClick={e => e.stopPropagation()}
            className="pop-in"
            style={{ width: 480, maxWidth: '90%', background: 'var(--surface-card)', borderRadius: 18, border: '1px solid var(--border-hairline)', boxShadow: 'var(--shadow-window)', overflow: 'hidden', display: 'flex', flexDirection: 'column' }}
          >
            <div className="row" style={{ justifyContent: 'space-between', padding: '16px 20px 12px', borderBottom: '1px solid var(--border-hairline)' }}>
              <span style={{ fontSize: 15, fontWeight: 700 }}>
                {childAdd.kind === 'index' && t('structDesigner.addIndex')}
                {childAdd.kind === 'fk' && t('structDesigner.addFk')}
                {childAdd.kind === 'constraint' && t('structDesigner.addConstraint')}
                {childAdd.kind === 'trigger' && t('structDesigner.addTrigger')}
                {childAdd.kind === 'partition' && t('structDesigner.addPartition')}
              </span>
              <IconBtn name="x" size={16} variant="bare" onClick={() => setChildAdd(null)} />
            </div>
            <div className="col" style={{ gap: 10, padding: '16px 20px 20px' }}>
              {childAdd.kind === 'index' && (
                <>
                  <label className="col" style={{ gap: 4 }}>
                    <span style={{ fontSize: 11.5, fontWeight: 600, color: 'var(--text-tertiary)' }}>{t('structDesigner.indexName')}</span>
                    <input autoFocus className="mono" style={inputStyle} value={childAdd.name} onChange={e => setChildAdd({ ...childAdd, name: e.target.value })} />
                  </label>
                  <label className="col" style={{ gap: 4 }}>
                    <span style={{ fontSize: 11.5, fontWeight: 600, color: 'var(--text-tertiary)' }}>{t('structDesigner.indexCols')}</span>
                    <input className="mono" style={inputStyle} placeholder="customer_id, created_at" value={childAdd.columns} onChange={e => setChildAdd({ ...childAdd, columns: e.target.value })} />
                  </label>
                  <div className="row gap10" style={{ alignItems: 'center' }}>
                    <label className="col grow" style={{ gap: 4 }}>
                      <span style={{ fontSize: 11.5, fontWeight: 600, color: 'var(--text-tertiary)' }}>{t('structDesigner.indexMethod')}</span>
                      <select className="db-struct-select" value={childAdd.method} onChange={e => setChildAdd({ ...childAdd, method: e.target.value })}>
                        <option value="btree">btree</option>
                        <option value="hash">hash</option>
                        <option value="gin">gin</option>
                        <option value="gist">gist</option>
                      </select>
                    </label>
                    <label className="row gap6" style={{ alignItems: 'center', fontSize: 12, paddingTop: 18, cursor: 'pointer' }}>
                      <input type="checkbox" checked={childAdd.unique} onChange={e => setChildAdd({ ...childAdd, unique: e.target.checked })} />
                      <span>{t('structDesigner.indexUnique')}</span>
                    </label>
                  </div>
                  <label className="col" style={{ gap: 4 }}>
                    <span style={{ fontSize: 11.5, fontWeight: 600, color: 'var(--text-tertiary)' }}>{t('structDesigner.indexPredicate')}</span>
                    <input className="mono" style={inputStyle} placeholder="status <> 'deleted'" value={childAdd.predicate} onChange={e => setChildAdd({ ...childAdd, predicate: e.target.value })} />
                  </label>
                </>
              )}
              {childAdd.kind === 'fk' && (
                <>
                  <label className="col" style={{ gap: 4 }}>
                    <span style={{ fontSize: 11.5, fontWeight: 600, color: 'var(--text-tertiary)' }}>{t('structDesigner.fkName')}</span>
                    <input autoFocus className="mono" style={inputStyle} value={childAdd.name} onChange={e => setChildAdd({ ...childAdd, name: e.target.value })} />
                  </label>
                  <label className="col" style={{ gap: 4 }}>
                    <span style={{ fontSize: 11.5, fontWeight: 600, color: 'var(--text-tertiary)' }}>{t('structDesigner.fkLocalCols')}</span>
                    <input className="mono" style={inputStyle} placeholder="customer_id" value={childAdd.column} onChange={e => setChildAdd({ ...childAdd, column: e.target.value })} />
                  </label>
                  <div className="row gap8">
                    <label className="col grow" style={{ gap: 4 }}>
                      <span style={{ fontSize: 11.5, fontWeight: 600, color: 'var(--text-tertiary)' }}>{t('structDesigner.fkRefSchema')}</span>
                      <input className="mono" style={inputStyle} value={childAdd.refSchema} onChange={e => setChildAdd({ ...childAdd, refSchema: e.target.value })} />
                    </label>
                    <label className="col grow" style={{ gap: 4 }}>
                      <span style={{ fontSize: 11.5, fontWeight: 600, color: 'var(--text-tertiary)' }}>{t('structDesigner.fkRefTable')}</span>
                      <input className="mono" style={inputStyle} placeholder="customers" value={childAdd.refTable} onChange={e => setChildAdd({ ...childAdd, refTable: e.target.value })} />
                    </label>
                    <label className="col grow" style={{ gap: 4 }}>
                      <span style={{ fontSize: 11.5, fontWeight: 600, color: 'var(--text-tertiary)' }}>{t('structDesigner.fkRefCols')}</span>
                      <input className="mono" style={inputStyle} placeholder="id" value={childAdd.refColumn} onChange={e => setChildAdd({ ...childAdd, refColumn: e.target.value })} />
                    </label>
                  </div>
                  <div className="row gap8">
                    <label className="col grow" style={{ gap: 4 }}>
                      <span style={{ fontSize: 11.5, fontWeight: 600, color: 'var(--text-tertiary)' }}>{t('structDesigner.fkOnDelete')}</span>
                      <select className="db-struct-select" value={childAdd.onDelete} onChange={e => setChildAdd({ ...childAdd, onDelete: e.target.value })}>
                        <option value="NO ACTION">NO ACTION</option>
                        <option value="RESTRICT">RESTRICT</option>
                        <option value="CASCADE">CASCADE</option>
                        <option value="SET NULL">SET NULL</option>
                        <option value="SET DEFAULT">SET DEFAULT</option>
                      </select>
                    </label>
                    <label className="col grow" style={{ gap: 4 }}>
                      <span style={{ fontSize: 11.5, fontWeight: 600, color: 'var(--text-tertiary)' }}>{t('structDesigner.fkOnUpdate')}</span>
                      <select className="db-struct-select" value={childAdd.onUpdate} onChange={e => setChildAdd({ ...childAdd, onUpdate: e.target.value })}>
                        <option value="NO ACTION">NO ACTION</option>
                        <option value="RESTRICT">RESTRICT</option>
                        <option value="CASCADE">CASCADE</option>
                        <option value="SET NULL">SET NULL</option>
                        <option value="SET DEFAULT">SET DEFAULT</option>
                      </select>
                    </label>
                  </div>
                </>
              )}
              {childAdd.kind === 'constraint' && (
                <>
                  <label className="col" style={{ gap: 4 }}>
                    <span style={{ fontSize: 11.5, fontWeight: 600, color: 'var(--text-tertiary)' }}>{t('structDesigner.conName')}</span>
                    <input autoFocus className="mono" style={inputStyle} value={childAdd.name} onChange={e => setChildAdd({ ...childAdd, name: e.target.value })} />
                  </label>
                  <label className="col" style={{ gap: 4 }}>
                    <span style={{ fontSize: 11.5, fontWeight: 600, color: 'var(--text-tertiary)' }}>{t('structDesigner.conKind')}</span>
                    <select className="db-struct-select" value={childAdd.conKind} onChange={e => setChildAdd({ ...childAdd, conKind: e.target.value })}>
                      <option value="CHECK">CHECK</option>
                      <option value="UNIQUE">UNIQUE</option>
                    </select>
                  </label>
                  <label className="col" style={{ gap: 4 }}>
                    <span style={{ fontSize: 11.5, fontWeight: 600, color: 'var(--text-tertiary)' }}>{t('structDesigner.conExpression')}</span>
                    <input
                      className="mono"
                      style={inputStyle}
                      placeholder={childAdd.conKind === 'CHECK' ? 'amount >= 0' : 'email, tenant_id'}
                      value={childAdd.conKind === 'CHECK' ? childAdd.expression : childAdd.columns}
                      onChange={e => setChildAdd(
                        childAdd.conKind === 'CHECK'
                          ? { ...childAdd, expression: e.target.value }
                          : { ...childAdd, columns: e.target.value },
                      )}
                    />
                  </label>
                </>
              )}
              {childAdd.kind === 'trigger' && (
                <>
                  <label className="col" style={{ gap: 4 }}>
                    <span style={{ fontSize: 11.5, fontWeight: 600, color: 'var(--text-tertiary)' }}>{t('structDesigner.trgName')}</span>
                    <input autoFocus className="mono" style={inputStyle} value={childAdd.name} onChange={e => setChildAdd({ ...childAdd, name: e.target.value })} />
                  </label>
                  <div className="row gap8">
                    <label className="col grow" style={{ gap: 4 }}>
                      <span style={{ fontSize: 11.5, fontWeight: 600, color: 'var(--text-tertiary)' }}>{t('structDesigner.trgTiming')}</span>
                      <select className="db-struct-select" value={childAdd.timing} onChange={e => setChildAdd({ ...childAdd, timing: e.target.value })}>
                        <option value="BEFORE">BEFORE</option>
                        <option value="AFTER">AFTER</option>
                        <option value="INSTEAD OF">INSTEAD OF</option>
                      </select>
                    </label>
                    <label className="col grow" style={{ gap: 4 }}>
                      <span style={{ fontSize: 11.5, fontWeight: 600, color: 'var(--text-tertiary)' }}>{t('structDesigner.trgEvent')}</span>
                      <select className="db-struct-select" value={childAdd.event} onChange={e => setChildAdd({ ...childAdd, event: e.target.value })}>
                        <option value="INSERT">INSERT</option>
                        <option value="UPDATE">UPDATE</option>
                        <option value="DELETE">DELETE</option>
                      </select>
                    </label>
                  </div>
                  <label className="col" style={{ gap: 4 }}>
                    <span style={{ fontSize: 11.5, fontWeight: 600, color: 'var(--text-tertiary)' }}>{t('structDesigner.trgBodySql')}</span>
                    <textarea
                      className="mono"
                      style={{ ...inputStyle, height: 96, resize: 'vertical' }}
                      placeholder={`CREATE TRIGGER ${childAdd.name || 'trg_name'} ${childAdd.timing} ${childAdd.event} ON ${table} ...`}
                      value={childAdd.bodySql}
                      onChange={e => setChildAdd({ ...childAdd, bodySql: e.target.value })}
                    />
                  </label>
                </>
              )}
              {childAdd.kind === 'partition' && (
                <>
                  <label className="col" style={{ gap: 4 }}>
                    <span style={{ fontSize: 11.5, fontWeight: 600, color: 'var(--text-tertiary)' }}>{t('structDesigner.partName')}</span>
                    <input autoFocus className="mono" style={inputStyle} value={childAdd.name} onChange={e => setChildAdd({ ...childAdd, name: e.target.value })} />
                  </label>
                  <label className="col" style={{ gap: 4 }}>
                    <span style={{ fontSize: 11.5, fontWeight: 600, color: 'var(--text-tertiary)' }}>{t('structDesigner.partBound')}</span>
                    <input
                      className="mono"
                      style={inputStyle}
                      placeholder={t('structDesigner.partitionBoundPlaceholder')}
                      value={childAdd.expression}
                      onChange={e => setChildAdd({ ...childAdd, expression: e.target.value })}
                    />
                  </label>
                </>
              )}
              <div className="row gap8" style={{ justifyContent: 'flex-end', marginTop: 4 }}>
                <Btn variant="ghost" onClick={() => setChildAdd(null)}>{t('dbviews.cancel')}</Btn>
                <Btn variant="primary" icon="plus" onClick={submitChildAdd}>{t('structDesigner.addToDraft')}</Btn>
              </div>
            </div>
          </div>
        </div>
      )}

      {/* Alter SQL preview & apply gate */}
      {preview && (
        <div
          data-modal-backdrop="true"
          onClick={() => !applying && setPreview(null)}
          style={{ position: 'fixed', inset: 0, zIndex: 70, background: 'var(--backdrop-bg)', backdropFilter: 'blur(3px)', display: 'grid', placeItems: 'center' }}
        >
          <div
            data-testid="alter-preview-modal"
            onClick={e => e.stopPropagation()}
            className="pop-in"
            style={{ width: 580, maxWidth: '92%', background: 'var(--surface-card)', borderRadius: 18, border: '1px solid var(--border-hairline)', boxShadow: 'var(--shadow-window)', overflow: 'hidden', display: 'flex', flexDirection: 'column' }}
          >
            <div className="row" style={{ justifyContent: 'space-between', padding: '18px 20px 14px', borderBottom: '1px solid var(--border-hairline)' }}>
              <div className="col" style={{ gap: 2 }}>
                <span className="row gap8" style={{ fontSize: 15, fontWeight: 700, letterSpacing: '-0.2px' }}>
                  <span>{preview.requiresRebuild ? t('structDesigner.sqliteRebuildPreviewTitle') : t('dbviews.previewTitle')}</span>
                  {preview.requiresRebuild && canSqliteRebuild && (
                    <span className="db-struct-status-badge mod">{t('structDesigner.sqliteRebuildBadge')}</span>
                  )}
                </span>
                <span style={{ fontSize: 11.5, color: 'var(--text-tertiary)' }}>
                  {t('dbviews.previewSubtitle', { count: preview.statements.length })}
                </span>
              </div>
              <IconBtn name="x" size={16} variant="bare" onClick={() => !applying && setPreview(null)} />
            </div>
            <div className="col" style={{ gap: 10, padding: '16px 20px 20px' }}>
              {!preview.transactionalDdl && (
                <div data-testid="non-transactional-ddl-warning" className="db-metadata-notice" style={{ borderRadius: 8, border: '1px solid var(--border-hairline)' }}>
                  <Icon name="alert-triangle" size={14} />
                  <span>{t('structDesigner.nonTransactionalWarning')}</span>
                </div>
              )}
              {preview.warnings.length > 0 && (
                <div className="db-metadata-notice" style={{ borderRadius: 8, border: '1px solid var(--border-hairline)' }}>
                  <Icon name="info" size={14} />
                  <span>{preview.warnings.join(' ')}</span>
                </div>
              )}
              <pre
                data-testid="alter-preview-sql"
                className="mono"
                style={{ margin: 0, padding: '12px 14px', borderRadius: 10, border: '1px solid var(--border-hairline-alt)', background: 'var(--surface-sunken)', color: 'var(--text-primary)', fontSize: 12.5, lineHeight: 1.6, maxHeight: 260, overflow: 'auto', whiteSpace: 'pre-wrap' }}
              >
                {preview.statements.join('\n') || '—'}
              </pre>
              {applyErr && partialReceipt && (
                <p data-testid="alter-partial-receipt" className="db-metadata-notice">
                  {t('structDesigner.succeededCountNotice', { count: partialReceipt.succeeded, total: partialReceipt.total })}
                </p>
              )}
              {applyErr && !partialReceipt && !fingerprintMismatchErr && (
                <p className="db-metadata-notice">{t('dbviews.structureWorkspace.mutationReview', { count: confirmedStatements })}</p>
              )}
              {applyErr && (
                <div className="row gap6" style={{ padding: '9px 12px', borderRadius: 10, border: '1px solid var(--danger-border)', background: 'var(--danger-soft)', color: 'var(--danger-fg)', fontSize: 12 }}>
                  <Icon name="alert-triangle" size={14} style={{ flex: 'none' }} />
                  <span className="grow">{applyErr}</span>
                  {fingerprintMismatchErr && (
                    <Btn
                      size="sm"
                      variant="secondary"
                      icon="refresh-cw"
                      onClick={() => {
                        setPreview(null)
                        setApplyErr(null)
                        setFingerprintMismatchErr(false)
                        setRefreshTick(n => n + 1)
                      }}
                    >
                      {t('structDesigner.refreshLatest')}
                    </Btn>
                  )}
                </div>
              )}
              <div className="row gap8" style={{ justifyContent: 'flex-end', marginTop: 2 }}>
                <Btn variant="ghost" onClick={() => setPreview(null)} disabled={applying}>{t('dbviews.cancel')}</Btn>
                <Btn
                  variant="primary"
                  icon="check"
                  onClick={confirmApply}
                  disabled={applying || previewStarted || preview.statements.length === 0}
                >
                  {applying ? t('dbviews.applying') : t('dbviews.applyChanges')}
                </Btn>
              </div>
            </div>
          </div>
        </div>
      )}

      {/* Child-object (index/FK/constraint/trigger/partition) typed-name drop confirmation */}
      {childDrop && (
        <div
          data-modal-backdrop="true"
          onClick={() => !childDropping && setChildDrop(null)}
          style={{ position: 'fixed', inset: 0, zIndex: 70, background: 'var(--backdrop-bg)', backdropFilter: 'blur(3px)', display: 'grid', placeItems: 'center' }}
        >
          <div
            onClick={e => e.stopPropagation()}
            className="pop-in"
            style={{ width: 460, maxWidth: '90%', background: 'var(--surface-card)', borderRadius: 18, border: '1px solid var(--border-hairline)', boxShadow: 'var(--shadow-window)', overflow: 'hidden', display: 'flex', flexDirection: 'column' }}
          >
            <div className="row" style={{ justifyContent: 'space-between', padding: '18px 20px 14px', borderBottom: '1px solid var(--border-hairline)' }}>
              <span className="row gap8" style={{ fontSize: 15, fontWeight: 700, letterSpacing: '-0.2px', color: 'var(--danger-fg)' }}>
                <Icon name="alert-triangle" size={16} />
                {childDropCopy[childDrop.kind].title}
              </span>
              <IconBtn name="x" size={16} variant="bare" onClick={() => !childDropping && setChildDrop(null)} />
            </div>
            <div className="col" style={{ gap: 12, padding: '16px 20px 20px' }}>
              <span style={{ fontSize: 13, color: 'var(--text-secondary)' }}>
                {childDropCopy[childDrop.kind].confirm}
              </span>
              <label className="col" style={{ gap: 6 }}>
                <span style={{ fontSize: 11.5, fontWeight: 600, color: 'var(--text-tertiary)' }}>
                  {t('dbviews.typeToConfirm', { name: childDrop.name })}
                </span>
                <input
                  data-testid="child-drop-input"
                  value={childDropText}
                  autoFocus
                  onChange={e => setChildDropText(e.target.value)}
                  onKeyDown={e => { if (e.key === 'Enter') confirmChildDrop() }}
                  style={{ ...inputStyle, border: `1px solid ${childDropArmed ? 'var(--danger-border)' : 'var(--border-hairline)'}` }}
                />
              </label>
              {childDropErr && <p className="db-metadata-notice">{t('dbviews.structureWorkspace.recheck')}</p>}
              {childDropErr && (
                <div className="row gap6" style={{ padding: '9px 12px', borderRadius: 10, border: '1px solid var(--danger-border)', background: 'var(--danger-soft)', color: 'var(--danger-fg)', fontSize: 12 }}>
                  <Icon name="alert-triangle" size={14} style={{ flex: 'none' }} />
                  <span>{childDropErr}</span>
                </div>
              )}
              <div className="row gap8" style={{ justifyContent: 'flex-end', marginTop: 2 }}>
                <Btn variant="ghost" onClick={() => setChildDrop(null)} disabled={childDropping}>{t('dbviews.cancel')}</Btn>
                <Btn
                  testId="child-drop-confirm"
                  variant="danger"
                  icon="trash-2"
                  onClick={confirmChildDrop}
                  disabled={childDropping || childStarted || !childDropArmed}
                  style={!childDropArmed ? { opacity: 0.5, cursor: 'not-allowed' } : undefined}
                >
                  {childDropping ? t('dbviews.applying') : childDropCopy[childDrop.kind].action}
                </Btn>
              </div>
            </div>
          </div>
        </div>
      )}
    </div>
  )
}
