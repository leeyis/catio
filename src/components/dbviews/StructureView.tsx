/* ported from ref-ui/_extract/blob5.txt — verbatim per plan T1-T7; live structure wired in E-series; column editing (add/modify/drop) added */
import React, { useState, useEffect } from 'react'
import { useTranslation } from 'react-i18next'
import { useReportDatabaseWork } from '../../state/databaseDraftWork'
import { Icon } from '../Icon'
import { Btn, IconBtn, Segmented, Toggle } from '../atoms'
import { useData } from '../../state/DataContext'
import { tableStructure, tableDdl, runQuery, dropTableChildObject, dbErrMsg, type DbCapabilities } from '../../services/db'
import type { StructColumn, StructIndex, StructFk, StructTrigger, StructConstraint, StructPartition, NativeDdlResult, TableStructure } from '../../services/types'
import { useWriteGuard } from './WriteUnlockModal'
import { highlightSQL } from './highlightSQL'
import { dialectFor, qualifiedTable, buildAddColumn, buildModifyColumn, buildDropColumn, buildCreateTableDDL, type ColumnDraft } from './structureDdl'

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
  /** Declarative backend capability manifest; gates DDL/FK/trigger/editing surfaces. */
  caps?: DbCapabilities
  /** Whether structure EDITING (add/modify/drop column) is supported by the engine
   *  (capabilities.structureEdit). Viewing columns is always allowed. Defaults true. */
  canEdit?: boolean
}

// `table-layout: fixed` makes the table honor `width:100%` strictly and split the
// remaining width evenly across the (non-`#`) columns instead of shrink-wrapping to
// content and leaving a large blank on the right.
const tblStyle: React.CSSProperties = { width: '100%', tableLayout: 'fixed', borderCollapse: 'collapse', fontSize: 12.5 }
const thCell: React.CSSProperties = { textAlign: 'left', padding: '9px 12px', fontSize: 11, fontWeight: 700, letterSpacing: '0.3px', textTransform: 'uppercase', color: 'var(--text-faint)', borderBottom: '1px solid var(--border-hairline-alt)', position: 'sticky', top: 0, background: 'var(--surface-subtle)', zIndex: 1 }
const tdCell: React.CSSProperties = { padding: '8px 12px', borderBottom: '1px solid var(--border-hairline)', color: 'var(--text-secondary)', verticalAlign: 'middle' }
const inputStyle: React.CSSProperties = { border: '1px solid var(--border-hairline)', borderRadius: 7, padding: '6px 9px', background: 'var(--surface-card)', color: 'var(--text-primary)', font: 'inherit', fontSize: 12.5, outline: 'none', width: '100%' }

// Column widths for the fixed-layout structure table, by header index
// (#, 列名, 类型, 可空, 默认值, 键, 备注). 列名/类型 get the most room; 默认值/备注
// (undefined) share whatever's left. Cells truncate so nothing overlaps regardless.
const colWidth: (number | string | undefined)[] = [36, '26%', '18%', 80, undefined, 64, undefined]
// Single-line ellipsis truncation for a fixed-table cell (maxWidth:0 forces the
// cell to honor its column width instead of growing to fit the content).
const ellCell: React.CSSProperties = { maxWidth: 0, overflow: 'hidden', textOverflow: 'ellipsis', whiteSpace: 'nowrap' }

function Empty({ icon, text }: { icon: string; text: string }) {
  return <div className="col" style={{ alignItems: 'center', justifyContent: 'center', height: '100%', gap: 8, color: 'var(--text-faint)' }}><Icon name={icon} size={26} /><span style={{ fontSize: 13 }}>{text}</span></div>
}

/** Local edit-form state for the add/modify dialog. */
interface ColForm {
  /** 'add' → ADD COLUMN; otherwise the name of the existing column being modified. */
  mode: 'add' | { editing: string; original: ColumnDraft }
  name: string
  type: string
  nullable: boolean
  default: string
  comment: string
}

export function StructureView(props: StructureViewProps) {
  // An owner change must not expose stale metadata, forms or confirmation gates.
  return <StructureContent key={JSON.stringify([props.connId, props.schema, props.table, props.engine])} {...props} />
}

function StructureContent({ table, connId, schema, engine, caps, canEdit = true, section }: StructureViewProps) {
  const { t } = useTranslation()
  const D = useData()
  const guard = useWriteGuard()
  const mockSt = D.tableStructures[table] || D.tableStructures['orders']
  // Live path: fetch the real structure from the backend; null until loaded.
  const [liveSt, setLiveSt] = useState<TableStructure | null>(null)
  const [structErr, setStructErr] = useState<string | null>(null)
  const [loading, setLoading] = useState(!!connId)
  const alive = React.useRef(true)
  useEffect(() => { alive.current = true; return () => { alive.current = false } }, [])
  // Bumped after a successful DDL apply to force a structure re-fetch.
  const [refreshTick, setRefreshTick] = useState(0)
  useEffect(() => {
    if (!connId) { setLiveSt(null); setStructErr(null); setLoading(false); return }
    let cancelled = false
    setStructErr(null); setLiveSt(null); setLoading(true)
    tableStructure(connId, schema ?? '', table)
      .then(s => { if (!cancelled) setLiveSt(s) })
      .catch(e => { if (!cancelled) { setLiveSt(null); setStructErr(dbErrMsg(e)) } })
      .finally(() => { if (!cancelled) setLoading(false) })
    return () => { cancelled = true }
  }, [connId, schema, table, refreshTick])
  // When connected, render real data once loaded; otherwise the mock structure.
  const stRaw: TableStructure = connId ? (liveSt ?? { comment: '', columns: [], indexes: [], fks: [], triggers: [], constraints: [], partitions: [] }) : mockSt
  // Normalize optional metadata collections so older fixtures never read `.length` off undefined.
  const st: TableStructure & { triggers: StructTrigger[]; constraints: StructConstraint[]; partitions: StructPartition[] } = {
    ...stRaw,
    triggers: stRaw.triggers ?? [],
    constraints: stRaw.constraints ?? [],
    partitions: stRaw.partitions ?? [],
  }
  const ddlQualified = connId ? (schema ? `${schema}.${table}` : table) : `public.${table}`
  const [localTab, setTab] = useState('columns')
  const tab = section ?? localTab
  const [includeStorage, setIncludeStorage] = useState(true)
  const [nativeDdl, setNativeDdl] = useState<NativeDdlResult | null>(null)
  const [ddlLoading, setDdlLoading] = useState(false)
  const [filters, setFilters] = useState<Record<string, string>>({})
  const filter = filters[tab] ?? ''
  const needle = filter.trim().toLocaleLowerCase()
  const matches = (values: unknown[]) => !needle || values.some(value => String(value ?? '').toLocaleLowerCase().includes(needle))
  const columns = st.columns.map((value, ordinal) => ({ value, ordinal })).filter(({ value: c }) => matches([c.name, c.type, c.comment, c.default, c.extra, c.key]))
  const indexes = st.indexes.map((value, ordinal) => ({ value, ordinal })).filter(({ value: ix }) => matches([ix.name, ix.cols, ix.method, ix.predicate, ix.unique ? 'UNIQUE' : '']))
  const fks = st.fks.map((value, ordinal) => ({ value, ordinal })).filter(({ value: fk }) => matches([fk.name, fk.col, fk.ref, fk.onDelete, fk.onUpdate]))
  const constraints = st.constraints.map((value, ordinal) => ({ value, ordinal })).filter(({ value: c }) => matches([c.name, c.kind, c.expression, (c.columns ?? []).join(', ')]))
  const triggers = st.triggers.map((value, ordinal) => ({ value, ordinal })).filter(({ value: tr }) => matches([tr.name, tr.timing, tr.event]))
  const partitions = st.partitions.map((value, ordinal) => ({ value, ordinal })).filter(({ value: p }) => matches([p.name, p.strategy, p.expression]))
  const counts: Record<string, [number, number]> = {
    columns: [columns.length, st.columns.length],
    indexes: [indexes.length, st.indexes.length],
    fks: [fks.length, st.fks.length],
    constraints: [constraints.length, st.constraints.length],
    triggers: [triggers.length, st.triggers.length],
    partitions: [partitions.length, st.partitions.length],
  }
  const count = counts[tab]
  const empty = !!count && count[0] === 0
  const keyTone: Record<string, string> = { PK: 'var(--signal-amber)', FK: 'var(--signal-blue)', UNI: 'var(--signal-violet)' }

  // Native DDL fetch when viewing the DDL tab (gracefully falls back to reconstructed DDL).
  useEffect(() => {
    if (tab !== 'ddl' || !connId || typeof tableDdl !== 'function') {
      setNativeDdl(null)
      setDdlLoading(false)
      return
    }
    let cancelled = false
    setDdlLoading(true)
    Promise.resolve(tableDdl(connId, schema ?? '', table, includeStorage))
      .then(res => { if (!cancelled) setNativeDdl(res ?? null) })
      .catch(() => { if (!cancelled) setNativeDdl(null) })
      .finally(() => { if (!cancelled) setDdlLoading(false) })
    return () => { cancelled = true }
  }, [tab, connId, schema, table, includeStorage, refreshTick])

  const dialect = dialectFor(engine)
  const fallbackDdl = buildCreateTableDDL(dialect, ddlQualified, st)
  const effectiveDdl = nativeDdl?.ddl?.trim() ? nativeDdl.ddl : fallbackDdl
  const ddlSource = nativeDdl?.ddl?.trim() ? nativeDdl.source : 'reconstructed'

  // ---- One-tap DDL copy: copy → switch icon to `check` for ~1.2s → revert. ----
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
    } catch (e) { if (alive.current) setCopyErr(dbErrMsg(e)) }
    finally { if (alive.current) setCopying(false) }
  }

  // ---- Column editing (live path only, and only when the engine supports
  // structure edits — MongoDB/ClickHouse/… can VIEW structure but not ALTER it). ----
  const editable = !!connId && canEdit && !loading && !structErr && !!liveSt
  // 优先由 DbCapabilities 驱动；无 caps 的独立测试/调用按非关系型引擎兜底。
  const eng = (engine ?? '').toLowerCase()
  const hasDdl = caps?.nativeDdl ?? !['mongodb', 'elasticsearch', 'redis'].includes(eng)
  const hasFks = hasDdl && (caps ? (caps.er || caps.constraints !== false) : true)
  const hasConstraints = hasDdl && (caps?.constraints ?? true)
  const hasTriggers = hasDdl && (caps?.triggers ?? true)
  const hasPartitions = hasDdl && (caps?.partitions ?? true)
  // If the engine lacks DDL/FK/Constraints/Triggers/Partitions but the active tab is hidden, fall back.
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
  // Open add/modify form (null = closed).
  const [form, setForm] = useState<ColForm | null>(null)
  // Preview gate: the generated statements awaiting confirmation.
  const [preview, setPreview] = useState<string[] | null>(null)
  const [applying, setApplying] = useState(false)
  const [applyErr, setApplyErr] = useState<string | null>(null)
  const mutationLock = React.useRef(false)
  const [previewStarted, setPreviewStarted] = useState(false)
  const [confirmedStatements, setConfirmedStatements] = useState(0)

  function openAdd() {
    if (!editable || mutationLock.current) return
    setApplyErr(null)
    setForm({ mode: 'add', name: '', type: '', nullable: true, default: '', comment: '' })
  }
  function openEdit(c: StructColumn) {
    if (!editable || mutationLock.current) return
    setApplyErr(null)
    const original: ColumnDraft = { name: c.name, type: c.type, nullable: c.nullable, default: c.default ?? '', comment: c.comment ?? '' }
    setForm({ mode: { editing: c.name, original }, name: c.name, type: c.type, nullable: c.nullable, default: c.default ?? '', comment: c.comment ?? '' })
  }

  // Build the statements for the open form and hand them to the preview gate.
  function submitForm() {
    if (!form || !editable || mutationLock.current) return
    const draft: ColumnDraft = { name: form.name, type: form.type, nullable: form.nullable, default: form.default, comment: form.comment }
    const stmts = form.mode === 'add'
      ? buildAddColumn(dialect, sqlQualified, draft)
      : buildModifyColumn(dialect, sqlQualified, form.mode.original, draft)
    if (stmts.length === 0) return
    setApplyErr(null); setPreviewStarted(false); setConfirmedStatements(0)
    setForm(null)
    setPreview(stmts)
  }

  // DROP COLUMN → straight to the preview gate (the gate itself is the confirm step).
  function startDrop(c: StructColumn) {
    if (!editable || mutationLock.current) return
    setApplyErr(null); setPreviewStarted(false); setConfirmedStatements(0)
    setPreview(buildDropColumn(dialect, sqlQualified, c.name))
  }

  // ---- Drop a table child object (index/FK/trigger) via the backend command. ----
  // Unlike column drop (TS-generated DDL), child-object DROP/ALTER differs sharply by
  // dialect (DROP INDEX i ON t vs DROP INDEX schema.i vs DROP CONSTRAINT …), so we
  // delegate SQL generation to the backend's build_drop_table_child_object_sql and
  // confirm here. `childDrop` holds the pending deletion until the user confirms.
  // `kind` selects the backend TableChildObjectType and the modal's title/labels.
  type ChildDropKind = 'INDEX' | 'FOREIGN_KEY' | 'CONSTRAINT' | 'TRIGGER' | 'PARTITION'
  const [childDrop, setChildDrop] = useState<{ kind: ChildDropKind; name: string; label: string } | null>(null)
  const [childDropping, setChildDropping] = useState(false)
  const [childDropErr, setChildDropErr] = useState<string | null>(null)
  // Typed-name confirmation gate — matches the safety standard ObjectAdminModal sets for
  // destructive ops (user must type the object name; the confirm stays danger-styled).
  const [childDropText, setChildDropText] = useState('')
  const [childStarted, setChildStarted] = useState(false)
  const busy = applying || childDropping
  useReportDatabaseWork('structure', !!form || !!preview || !!childDrop, busy)
  const refreshBlocked = loading || copying || busy || !!form || !!preview || !!childDrop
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
  function startDropIndex(ix: StructIndex) { startChildDrop('INDEX', ix.name) }
  function startDropFk(fk: StructFk) { if (fk.name) startChildDrop('FOREIGN_KEY', fk.name) }
  function startDropConstraint(con: StructConstraint) { if (con.name) startChildDrop('CONSTRAINT', con.name) }
  function startDropTrigger(tr: StructTrigger) { startChildDrop('TRIGGER', tr.name) }
  function startDropPartition(part: StructPartition) { if (part.name) startChildDrop('PARTITION', part.name) }
  // Per-kind copy for the destructive confirm modal (title + confirm-button + verb).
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
        () => dropTableChildObject(connId, childDrop.kind, schema, table, childDrop.name),
      )
      if (!alive.current) return
      if (!outcome.executed) { setChildStarted(false); return }
      setChildDrop(null)
      setRefreshTick(n => n + 1)
    } catch (e) {
      if (!alive.current) return
      setChildDropErr(t('dbviews.applyError', { message: dbErrMsg(e) }))
      setLiveSt(null); setStructErr(t('dbviews.structureWorkspace.recheck'))
    } finally {
      mutationLock.current = false
      if (alive.current) setChildDropping(false)
    }
  }

  // Run each statement sequentially; stop + surface on the first error; refresh on success.
  async function confirmApply() {
    if (!preview || !connId || !editable || previewStarted || mutationLock.current) return
    mutationLock.current = true
    setPreviewStarted(true); setApplying(true)
    setApplyErr(null)
    try {
      const outcome = await guard.runGuarded(
        { connId, actionLabel: `${t('dbviews.applyChanges')} ${ddlQualified}`, risk: 'high' },
        async () => {
          for (const stmt of preview) {
            if (!alive.current) return
            await runQuery(connId, stmt)
            if (!alive.current) return
            setConfirmedStatements(n => n + 1)
          }
        },
      )
      if (!alive.current) return
      if (!outcome.executed) { setPreviewStarted(false); return }
      setPreview(null)
      setRefreshTick(n => n + 1)
    } catch (e) {
      if (!alive.current) return
      setApplyErr(t('dbviews.applyError', { message: dbErrMsg(e) }))
      setLiveSt(null); setStructErr(t('dbviews.structureWorkspace.recheck'))
    } finally {
      mutationLock.current = false
      if (alive.current) setApplying(false)
    }
  }

  return (
    <div className="col db-structure" style={{ height: '100%', minHeight: 0, position: 'relative' }}>
      {!section && <div className="db-structure-local-tabs">
        <Segmented size="sm" value={tab} onChange={setTab} options={[
          { value: 'columns', label: `${t('dbviews.tabColumns')} (${loading ? '…' : structErr ? '—' : st.columns.length})` },
          { value: 'indexes', label: `${t('dbviews.tabIndexes')} (${loading ? '…' : structErr ? '—' : st.indexes.length})` },
          ...(hasFks ? [{ value: 'fks', label: `${t('dbviews.tabFks')} (${loading ? '…' : structErr ? '—' : st.fks.length})` }] : []),
          ...(hasConstraints ? [{ value: 'constraints', label: `${t('dbviews.tabConstraints')} (${loading ? '…' : structErr ? '—' : st.constraints.length})` }] : []),
          ...(hasTriggers ? [{ value: 'triggers', label: `${t('dbviews.tabTriggers')} (${loading ? '…' : structErr ? '—' : st.triggers.length})` }] : []),
          ...(hasPartitions ? [{ value: 'partitions', label: `${t('dbviews.tabPartitions')} (${loading ? '…' : structErr ? '—' : st.partitions.length})` }] : []),
          ...(hasDdl ? [{ value: 'ddl', label: 'DDL' }] : []),
        ]} />
      </div>}
      <div className="db-structure-toolbar">
        {tab !== 'ddl' && <label className="db-metadata-search">
          <Icon name="search" size={14} />
          <input type="search" aria-label={t('dbviews.structureWorkspace.search')} placeholder={t('dbviews.structureWorkspace.search')} value={filter} onChange={e => setFilters(previous => ({ ...previous, [tab]: e.target.value }))} />
          {filter && <IconBtn name="x" size={12} variant="bare" title={t('dbviews.structureWorkspace.clearFilter')} onClick={() => setFilters(previous => ({ ...previous, [tab]: '' }))} />}
        </label>}
        {count && !loading && !structErr && <span className="mono db-metadata-count">{count[0]} / {count[1]}</span>}
        <div className="grow" />
        {hasDdl && tab === 'columns' && <Btn size="sm" variant="secondary" icon="plus" onClick={openAdd} disabled={!editable || busy}>{t('dbviews.addColumn')}</Btn>}
        {tab === 'ddl' && <IconBtn name={ddlCopied ? 'check' : 'copy'} size={14} variant="bare" disabled={loading || ddlLoading || !!structErr || copying || (!st.columns.length && !nativeDdl?.ddl)}
          title={ddlCopied ? t('dbviews.copied') : t('dbviews.copyDdl')}
          style={ddlCopied ? { color: 'var(--signal-green)' } : undefined} onClick={copyDdl} />}
        {connId && <Btn size="sm" variant="ghost" icon="refresh-cw" disabled={refreshBlocked} onClick={refresh}>{t('dbviews.structureWorkspace.refresh')}</Btn>}
      </div>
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
        <div className="db-metadata-notice"><Icon name="info" size={14} /><span>{nativeDdl?.warnings?.[0] || t('dbviews.structureWorkspace.ddlDerived')}</span></div>
      )}
      {tab === 'ddl' && !ddlLoading && ddlSource === 'native' && nativeDdl?.warnings && nativeDdl.warnings.length > 0 && (
        <div className="db-metadata-notice"><Icon name="info" size={14} /><span>{nativeDdl.warnings.join(' ')}</span></div>
      )}
      {tab === 'ddl' && copyErr && <div role="alert" className="db-metadata-error">{copyErr}</div>}
      <div className="grow db-structure-content" style={{ overflow: 'auto' }}>
        {loading && <div role="status" className="db-metadata-state"><Icon name="loader" size={20} />{t('dbviews.structureWorkspace.loading')}</div>}
        {!loading && structErr && <div role="alert" className="db-metadata-state db-metadata-error"><Icon name="alert-triangle" size={20} />{structErr}</div>}
        {!loading && !structErr && empty && <Empty icon="search" text={t(needle ? 'dbviews.structureWorkspace.noMatches' : 'dbviews.structureWorkspace.empty')} />}
        {!loading && !structErr && !empty && tab === 'columns' && (
          <table style={tblStyle}>
            <thead><tr>
              {['', t('dbviews.colName'), t('dbviews.colType'), t('dbviews.colNullable'), t('dbviews.colDefault'), t('dbviews.colKey'), t('dbviews.colComment')].map((h, i) => (
                // Fixed-layout widths: give 列名/类型 the most room (long names/types
                // overflowed into the next column); 可空/键 are narrow, 默认值/备注 share.
                <th key={i} style={{ ...thCell, width: colWidth[i], textAlign: i === 3 ? 'center' : 'left' }}>{h}</th>
              ))}
              {editable && <th style={{ ...thCell, width: 86, textAlign: 'right' }} />}
            </tr></thead>
            <tbody>
              {columns.map(({ value: c, ordinal: i }) => (
                <tr key={c.name} className="structrow" style={{ background: i % 2 ? 'var(--surface-subtle)' : 'transparent' }}>
                  <td style={{ ...tdCell, width: 30, color: 'var(--text-disabled)', textAlign: 'center' }}>{i + 1}</td>
                  <td style={{ ...tdCell, ...ellCell }}>
                    <span className="row gap6" style={{ minWidth: 0 }}>
                      <Icon name={c.key === 'PK' ? 'key' : c.key === 'FK' ? 'link' : 'hash'} size={12} style={{ flex: 'none', color: c.key ? keyTone[c.key] : 'var(--text-disabled)' }} />
                      <span className="mono" style={{ fontWeight: 600, color: 'var(--text-primary)', overflow: 'hidden', textOverflow: 'ellipsis', whiteSpace: 'nowrap' }} title={c.name}>{c.name}</span>
                    </span>
                  </td>
                  <td style={{ ...tdCell, ...ellCell }} title={c.type}><span className="mono" style={{ color: 'var(--signal-blue)' }}>{c.type}</span></td>
                  <td style={{ ...tdCell, textAlign: 'center' }}><span className="mono" style={{ color: c.nullable ? 'var(--text-faint)' : 'var(--text-secondary)', fontSize: 10 }}>{c.nullable ? 'NULL' : 'NOT NULL'}</span></td>
                  <td style={{ ...tdCell, ...ellCell }} title={c.default ?? undefined}><span className="mono" style={{ color: 'var(--text-tertiary)', fontSize: 11.5 }}>{c.default ?? '—'}</span></td>
                  <td style={tdCell}>{c.key ? <span className="badge-accent" style={{ background: `color-mix(in srgb, ${keyTone[c.key]} 16%, transparent)`, color: keyTone[c.key] }}>{c.key}</span> : ''}</td>
                  <td style={{ ...tdCell, color: 'var(--text-faint)', fontSize: 11.5, maxWidth: 0, overflow: 'hidden', textOverflow: 'ellipsis', whiteSpace: 'nowrap' }} title={c.comment || undefined}>{c.comment}</td>
                  {editable && (
                    <td style={{ ...tdCell, textAlign: 'right', whiteSpace: 'nowrap' }}>
                      <span className="structrow-actions row gap6" style={{ justifyContent: 'flex-end' }}>
                        <IconBtn name="pencil" size={13} variant="bare" title={t('dbviews.editColumn')} onClick={() => openEdit(c)} />
                        <IconBtn name="trash-2" size={13} variant="bare" title={t('dbviews.dropColumn')} style={{ color: 'var(--danger-fg)' }} onClick={() => startDrop(c)} />
                      </span>
                    </td>
                  )}
                </tr>
              ))}
            </tbody>
          </table>
        )}
        {!loading && !structErr && !empty && tab === 'indexes' && (
          <table style={tblStyle}>
            <thead><tr>
              {['', t('dbviews.idxName'), t('dbviews.idxCols'), t('dbviews.idxUnique'), t('dbviews.idxMethod')].map((h, i) => <th key={i} style={{ ...thCell, width: i === 0 ? 36 : undefined }}>{h}</th>)}
              {editable && <th style={{ ...thCell, width: 56, textAlign: 'right' }} />}
            </tr></thead>
            <tbody>
              {indexes.map(({ value: ix, ordinal: i }) => (
                <tr key={ix.name} className="structrow" style={{ background: i % 2 ? 'var(--surface-subtle)' : 'transparent' }}>
                  <td style={{ ...tdCell, width: 30, textAlign: 'center', color: 'var(--text-disabled)' }}>{i + 1}</td>
                  <td style={tdCell}><span className="row gap6"><Icon name="gauge" size={12} style={{ color: ix.unique ? 'var(--signal-amber)' : 'var(--text-faint)' }} /><span className="mono" style={{ fontWeight: 600 }}>{ix.name}</span></span></td>
                  <td style={tdCell}><span className="mono" style={{ color: 'var(--signal-blue)' }}>{ix.cols}</span></td>
                  <td style={tdCell}>{ix.unique ? <span className="badge-accent" style={{ background: 'color-mix(in srgb, var(--signal-amber) 16%, transparent)', color: 'var(--signal-amber)' }}>UNIQUE</span> : <span style={{ color: 'var(--text-faint)' }}>—</span>}</td>
                  <td style={tdCell}><span className="chip mono" style={{ height: 20 }}>{ix.method}</span></td>
                  {editable && (
                    <td style={{ ...tdCell, textAlign: 'right', whiteSpace: 'nowrap' }}>
                      <span className="structrow-actions">
                        <IconBtn name="trash-2" size={13} variant="bare" title={t('dbviews.dropIndex')} style={{ color: 'var(--danger-fg)' }} onClick={() => startDropIndex(ix)} />
                      </span>
                    </td>
                  )}
                </tr>
              ))}
            </tbody>
          </table>
        )}
        {!loading && !structErr && !empty && tab === 'fks' && (
          st.fks.length ? (
            <table style={tblStyle}>
              <thead><tr>
                {['', t('dbviews.fkCol'), t('dbviews.fkRef'), 'ON DELETE', 'ON UPDATE'].map((h, i) => <th key={i} style={{ ...thCell, width: i === 0 ? 36 : undefined }}>{h}</th>)}
                {editable && <th style={{ ...thCell, width: 56, textAlign: 'right' }} />}
              </tr></thead>
              <tbody>
                {fks.map(({ value: fk, ordinal: i }) => (
                  <tr key={i} className="structrow" style={{ background: i % 2 ? 'var(--surface-subtle)' : 'transparent' }}>
                    <td style={{ ...tdCell, width: 30, textAlign: 'center', color: 'var(--text-disabled)' }}>{i + 1}</td>
                    <td style={tdCell}><span className="row gap6"><Icon name="link" size={12} style={{ color: 'var(--signal-blue)' }} /><span className="mono" style={{ fontWeight: 600 }}>{fk.col}</span></span></td>
                    <td style={tdCell}><span className="mono" style={{ color: 'var(--signal-blue)' }}>{fk.ref}</span></td>
                    <td style={tdCell}><span className="chip mono" style={{ height: 20 }}>{fk.onDelete}</span></td>
                    <td style={tdCell}><span className="chip mono" style={{ height: 20 }}>{fk.onUpdate}</span></td>
                    {editable && (
                      <td style={{ ...tdCell, textAlign: 'right', whiteSpace: 'nowrap' }}>
                        {/* Only engines that surface a named FK constraint (constraintName) can DROP it. */}
                        {fk.name && (
                          <span className="structrow-actions">
                            <IconBtn name="trash-2" size={13} variant="bare" title={t('dbviews.dropFk')} style={{ color: 'var(--danger-fg)' }} onClick={() => startDropFk(fk)} />
                          </span>
                        )}
                      </td>
                    )}
                  </tr>
                ))}
              </tbody>
            </table>
          ) : <Empty icon="link" text={t('dbviews.noFks')} />
        )}
        {!loading && !structErr && !empty && tab === 'constraints' && (
          st.constraints.length ? (
            <table style={tblStyle}>
              <thead><tr>
                {['', t('dbviews.conName'), t('dbviews.conKind'), t('dbviews.conExpression'), t('dbviews.conEnforced')].map((h, i) => (
                  <th key={i} style={{ ...thCell, width: i === 0 ? 36 : i === 2 ? 110 : i === 4 ? 80 : undefined }}>{h}</th>
                ))}
                {editable && <th style={{ ...thCell, width: 56, textAlign: 'right' }} />}
              </tr></thead>
              <tbody>
                {constraints.map(({ value: con, ordinal: i }) => (
                  <tr key={`${con.name}-${i}`} className="structrow" style={{ background: i % 2 ? 'var(--surface-subtle)' : 'transparent' }}>
                    <td style={{ ...tdCell, width: 30, textAlign: 'center', color: 'var(--text-disabled)' }}>{i + 1}</td>
                    <td style={{ ...tdCell, ...ellCell }} title={con.name}><span className="row gap6"><Icon name="shield" size={12} style={{ color: 'var(--signal-amber)', flex: 'none' }} /><span className="mono ell" style={{ fontWeight: 600 }}>{con.name}</span></span></td>
                    <td style={tdCell}><span className="chip mono" style={{ height: 20 }}>{con.kind}</span></td>
                    <td style={{ ...tdCell, ...ellCell }} title={con.expression || undefined}><span className="mono" style={{ color: 'var(--signal-blue)' }}>{con.expression || (con.columns ?? []).join(', ') || '—'}</span></td>
                    <td style={tdCell}><span className="mono" style={{ fontSize: 11, color: con.enforced === false ? 'var(--text-faint)' : 'var(--signal-green)' }}>{con.enforced === false ? 'NO' : 'YES'}</span></td>
                    {editable && (
                      <td style={{ ...tdCell, textAlign: 'right', whiteSpace: 'nowrap' }}>
                        {con.name && (
                          <span className="structrow-actions">
                            <IconBtn name="trash-2" size={13} variant="bare" title={t('dbviews.dropConstraint')} style={{ color: 'var(--danger-fg)' }} onClick={() => startDropConstraint(con)} />
                          </span>
                        )}
                      </td>
                    )}
                  </tr>
                ))}
              </tbody>
            </table>
          ) : <Empty icon="shield" text={t('dbviews.noConstraints')} />
        )}
        {!loading && !structErr && !empty && tab === 'triggers' && (
          st.triggers.length ? (
            <table style={tblStyle}>
              <thead><tr>
                {['', t('dbviews.trgName'), t('dbviews.trgTiming'), t('dbviews.trgEvent')].map((h, i) => <th key={i} style={{ ...thCell, width: i === 0 ? 36 : undefined }}>{h}</th>)}
                {editable && <th style={{ ...thCell, width: 56, textAlign: 'right' }} />}
              </tr></thead>
              <tbody>
                {triggers.map(({ value: tr, ordinal: i }) => (
                  <tr key={tr.name} className="structrow" style={{ background: i % 2 ? 'var(--surface-subtle)' : 'transparent' }}>
                    <td style={{ ...tdCell, width: 30, textAlign: 'center', color: 'var(--text-disabled)' }}>{i + 1}</td>
                    <td style={tdCell}><span className="row gap6"><Icon name="zap" size={12} style={{ color: 'var(--signal-violet)' }} /><span className="mono" style={{ fontWeight: 600 }}>{tr.name}</span></span></td>
                    <td style={tdCell}>{tr.timing ? <span className="chip mono" style={{ height: 20 }}>{tr.timing}</span> : <span style={{ color: 'var(--text-faint)' }}>—</span>}</td>
                    <td style={tdCell}>{tr.event ? <span className="chip mono" style={{ height: 20 }}>{tr.event}</span> : <span style={{ color: 'var(--text-faint)' }}>—</span>}</td>
                    {editable && (
                      <td style={{ ...tdCell, textAlign: 'right', whiteSpace: 'nowrap' }}>
                        <span className="structrow-actions">
                          <IconBtn name="trash-2" size={13} variant="bare" title={t('dbviews.dropTrigger')} style={{ color: 'var(--danger-fg)' }} onClick={() => startDropTrigger(tr)} />
                        </span>
                      </td>
                    )}
                  </tr>
                ))}
              </tbody>
            </table>
          ) : <Empty icon="zap" text={t('dbviews.noTriggers')} />
        )}
        {!loading && !structErr && !empty && tab === 'partitions' && (
          st.partitions.length ? (
            <table style={tblStyle}>
              <thead><tr>
                {['', t('dbviews.partName'), t('dbviews.partStrategy'), t('dbviews.partExpression'), t('dbviews.partRows'), t('dbviews.partSize')].map((h, i) => (
                  <th key={i} style={{ ...thCell, width: i === 0 ? 36 : i === 2 ? 96 : i === 4 ? 92 : i === 5 ? 92 : undefined }}>{h}</th>
                ))}
                {editable && <th style={{ ...thCell, width: 56, textAlign: 'right' }} />}
              </tr></thead>
              <tbody>
                {partitions.map(({ value: p, ordinal: i }) => (
                  <tr key={`${p.name}-${i}`} className="structrow" style={{ background: i % 2 ? 'var(--surface-subtle)' : 'transparent' }}>
                    <td style={{ ...tdCell, width: 30, textAlign: 'center', color: 'var(--text-disabled)' }}>{i + 1}</td>
                    <td style={{ ...tdCell, ...ellCell }} title={p.name}><span className="row gap6"><Icon name="layout-grid" size={12} style={{ color: 'var(--signal-blue)', flex: 'none' }} /><span className="mono ell" style={{ fontWeight: 600 }}>{p.name}</span></span></td>
                    <td style={tdCell}>{p.strategy ? <span className="chip mono" style={{ height: 20 }}>{p.strategy}</span> : <span style={{ color: 'var(--text-faint)' }}>—</span>}</td>
                    <td style={{ ...tdCell, ...ellCell }} title={p.expression || undefined}><span className="mono" style={{ color: 'var(--text-secondary)' }}>{p.expression || '—'}</span></td>
                    <td style={tdCell}><span className="mono">{p.rowsEstimate != null ? p.rowsEstimate.toLocaleString() : '—'}</span></td>
                    <td style={tdCell}><span className="mono">{p.sizeBytes != null ? `${(p.sizeBytes / 1024).toFixed(1)} KiB` : '—'}</span></td>
                    {editable && (
                      <td style={{ ...tdCell, textAlign: 'right', whiteSpace: 'nowrap' }}>
                        <span className="structrow-actions">
                          <IconBtn name="trash-2" size={13} variant="bare" title={t('dbviews.dropPartition')} style={{ color: 'var(--danger-fg)' }} onClick={() => startDropPartition(p)} />
                        </span>
                      </td>
                    )}
                  </tr>
                ))}
              </tbody>
            </table>
          ) : <Empty icon="layout-grid" text={t('dbviews.noPartitions')} />
        )}
        {!loading && !structErr && !empty && tab === 'ddl' && (
          ddlLoading
            ? <div role="status" className="db-metadata-state"><Icon name="loader" size={20} />{t('dbviews.ddlLoading')}</div>
            : <pre data-testid="ddl-code-view" className="mono" style={{ margin: 0, padding: 16, fontSize: 12.5, lineHeight: 1.7, color: 'var(--text-secondary)', whiteSpace: 'pre-wrap' }}
                dangerouslySetInnerHTML={{ __html: highlightSQL(effectiveDdl) }} />
        )}
      </div>

      {!loading && !structErr && st.comment && <div className="db-metadata-comment" title={st.comment}>{st.comment}</div>}

      {/* Add / Modify column form — modal, mirrors the DML preview gate's visual language */}
      {form && (
        <div onClick={() => setForm(null)}
          style={{ position: 'absolute', inset: 0, zIndex: 70, background: 'var(--backdrop-bg)', backdropFilter: 'blur(3px)', display: 'grid', placeItems: 'center' }}>
          <div onClick={e => e.stopPropagation()} className="pop-in"
            style={{ width: 460, maxWidth: '90%', background: 'var(--surface-card)', borderRadius: 18, border: '1px solid var(--border-hairline)', boxShadow: 'var(--shadow-window)', overflow: 'hidden', display: 'flex', flexDirection: 'column' }}>
            <div className="row" style={{ justifyContent: 'space-between', padding: '18px 20px 14px', borderBottom: '1px solid var(--border-hairline)' }}>
              <span style={{ fontSize: 15, fontWeight: 700, letterSpacing: '-0.2px' }}>
                {form.mode === 'add' ? t('dbviews.addColumnTitle') : t('dbviews.editColumnTitle')}
              </span>
              <IconBtn name="x" size={16} variant="bare" onClick={() => setForm(null)} />
            </div>
            <div className="col" style={{ gap: 12, padding: '16px 20px 20px' }}>
              <label className="col" style={{ gap: 5 }}>
                <span style={{ fontSize: 11.5, fontWeight: 600, color: 'var(--text-tertiary)' }}>{t('dbviews.colName')}</span>
                <input autoFocus value={form.name} onChange={e => setForm(f => f && { ...f, name: e.target.value })}
                  onKeyDown={e => { if (e.key === 'Enter') submitForm() }} style={inputStyle} />
              </label>
              <label className="col" style={{ gap: 5 }}>
                <span style={{ fontSize: 11.5, fontWeight: 600, color: 'var(--text-tertiary)' }}>{t('dbviews.colType')}</span>
                <input value={form.type} onChange={e => setForm(f => f && { ...f, type: e.target.value })}
                  placeholder="text, integer, timestamptz…"
                  onKeyDown={e => { if (e.key === 'Enter') submitForm() }} style={{ ...inputStyle, fontFamily: 'var(--font-mono, monospace)' }} />
              </label>
              <div className="row" style={{ justifyContent: 'space-between', gap: 12, alignItems: 'center' }}>
                <span style={{ fontSize: 11.5, fontWeight: 600, color: 'var(--text-tertiary)' }}>{t('dbviews.colNullable')}</span>
                <Toggle on={form.nullable} onChange={v => setForm(f => f && { ...f, nullable: v })} />
              </div>
              <label className="col" style={{ gap: 5 }}>
                <span style={{ fontSize: 11.5, fontWeight: 600, color: 'var(--text-tertiary)' }}>{t('dbviews.colDefault')} <span style={{ color: 'var(--text-faint)', fontWeight: 400 }}>({t('dbviews.optional')})</span></span>
                <input value={form.default} onChange={e => setForm(f => f && { ...f, default: e.target.value })}
                  placeholder="0, 'pending', now()…"
                  onKeyDown={e => { if (e.key === 'Enter') submitForm() }} style={{ ...inputStyle, fontFamily: 'var(--font-mono, monospace)' }} />
              </label>
              <label className="col" style={{ gap: 5 }}>
                <span style={{ fontSize: 11.5, fontWeight: 600, color: 'var(--text-tertiary)' }}>{t('dbviews.colComment')} <span style={{ color: 'var(--text-faint)', fontWeight: 400 }}>({t('dbviews.optional')})</span></span>
                <input value={form.comment} onChange={e => setForm(f => f && { ...f, comment: e.target.value })}
                  placeholder={t('dbviews.colCommentPlaceholder')}
                  onKeyDown={e => { if (e.key === 'Enter') submitForm() }} style={inputStyle} />
              </label>
              <div className="row gap8" style={{ justifyContent: 'flex-end', marginTop: 2 }}>
                <Btn variant="ghost" onClick={() => setForm(null)}>{t('dbviews.cancel')}</Btn>
                <Btn variant="primary" icon="arrow-right" onClick={submitForm} disabled={!form.name.trim() || !form.type.trim()}>{t('dbviews.previewSql')}</Btn>
              </div>
            </div>
          </div>
        </div>
      )}

      {/* DDL preview gate — mirrors DataGrid's "Review changes" modal */}
      {preview && (
        <div onClick={() => !applying && setPreview(null)}
          style={{ position: 'absolute', inset: 0, zIndex: 70, background: 'var(--backdrop-bg)', backdropFilter: 'blur(3px)', display: 'grid', placeItems: 'center' }}>
          <div onClick={e => e.stopPropagation()} className="pop-in"
            style={{ width: 540, maxWidth: '90%', background: 'var(--surface-card)', borderRadius: 18, border: '1px solid var(--border-hairline)', boxShadow: 'var(--shadow-window)', overflow: 'hidden', display: 'flex', flexDirection: 'column' }}>
            <div className="row" style={{ justifyContent: 'space-between', padding: '18px 20px 14px', borderBottom: '1px solid var(--border-hairline)' }}>
              <div className="col" style={{ gap: 2 }}>
                <span style={{ fontSize: 15, fontWeight: 700, letterSpacing: '-0.2px' }}>{t('dbviews.previewTitle')}</span>
                <span style={{ fontSize: 11.5, color: 'var(--text-tertiary)' }}>{t('dbviews.previewSubtitle', { count: preview.length })}</span>
              </div>
              <IconBtn name="x" size={16} variant="bare" onClick={() => !applying && setPreview(null)} />
            </div>
            <div className="col" style={{ gap: 10, padding: '16px 20px 20px' }}>
              <pre className="mono" style={{ margin: 0, padding: '12px 14px', borderRadius: 10, border: '1px solid var(--border-hairline-alt)', background: 'var(--surface-sunken)', color: 'var(--text-primary)', fontSize: 12.5, lineHeight: 1.6, maxHeight: 260, overflow: 'auto', whiteSpace: 'pre-wrap' }}>{preview.join('\n')}</pre>
              {applyErr && <p className="db-metadata-notice">{t('dbviews.structureWorkspace.mutationReview', { count: confirmedStatements })}</p>}
              {applyErr && (
                <div className="row gap6" style={{ padding: '9px 12px', borderRadius: 10, border: '1px solid var(--danger-border)', background: 'var(--danger-soft)', color: 'var(--danger-fg)', fontSize: 12 }}>
                  <Icon name="alert-triangle" size={14} style={{ flex: 'none' }} />
                  <span>{applyErr}</span>
                </div>
              )}
              <div className="row gap8" style={{ justifyContent: 'flex-end', marginTop: 2 }}>
                <Btn variant="ghost" onClick={() => setPreview(null)} disabled={applying}>{t('dbviews.cancel')}</Btn>
                <Btn variant="primary" icon="check" onClick={confirmApply} disabled={applying || previewStarted}>{applying ? t('dbviews.applying') : t('dbviews.applyChanges')}</Btn>
              </div>
            </div>
          </div>
        </div>
      )}

      {/* Child-object (index/FK/trigger) drop confirmation — reuses the gate's visual language */}
      {childDrop && (
        <div onClick={() => !childDropping && setChildDrop(null)}
          style={{ position: 'absolute', inset: 0, zIndex: 70, background: 'var(--backdrop-bg)', backdropFilter: 'blur(3px)', display: 'grid', placeItems: 'center' }}>
          <div onClick={e => e.stopPropagation()} className="pop-in"
            style={{ width: 460, maxWidth: '90%', background: 'var(--surface-card)', borderRadius: 18, border: '1px solid var(--border-hairline)', boxShadow: 'var(--shadow-window)', overflow: 'hidden', display: 'flex', flexDirection: 'column' }}>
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
                <span style={{ fontSize: 11.5, fontWeight: 600, color: 'var(--text-tertiary)' }}>{t('dbviews.typeToConfirm', { name: childDrop.name })}</span>
                <input data-testid="child-drop-input" value={childDropText} autoFocus
                  onChange={e => setChildDropText(e.target.value)}
                  onKeyDown={e => { if (e.key === 'Enter') confirmChildDrop() }}
                  style={{ ...inputStyle, border: `1px solid ${childDropArmed ? 'var(--danger-border)' : 'var(--border-hairline)'}` }} />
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
                <Btn testId="child-drop-confirm" variant="danger" icon="trash-2" onClick={confirmChildDrop}
                  disabled={childDropping || childStarted || !childDropArmed}
                  style={!childDropArmed ? { opacity: 0.5, cursor: 'not-allowed' } : undefined}>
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
