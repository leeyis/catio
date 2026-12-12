import React, { useMemo, useState } from 'react'
import { useTranslation } from 'react-i18next'
import { Icon } from '../Icon'
import { Btn, IconBtn, Toggle } from '../atoms'
import * as dbApi from '../../services/db'
import type { DbCapabilities, TableCreatePlan } from '../../services/db'
import { useWriteGuard } from './WriteUnlockModal'
import { dialectFor, quoteIdent, qualifiedTable, type StructDialect } from './structureDdl'

export interface CreateObjectModalProps {
  /** Which form to render. */
  kind: 'table' | 'view'
  /** Schema namespace the new object is created in (used for qualification). */
  schema: string
  /** Connection engine string → drives identifier quoting & partition dialect. */
  engine?: string
  /** Optional live connection id: when supplied, uses `applyCreateTable` gated by `useWriteGuard()`. */
  connId?: string
  /** Optional capability manifest for gating declarative partitioning and SQLite options. */
  caps?: DbCapabilities
  onClose: () => void
  /** Parent runs the generated DDL (backwards-compatible with DbWorkbench). */
  onCreate: (sql: string) => void | Promise<void>
  /** Optional callback after direct backend `applyCreateTable` succeeds. */
  onCreated?: () => void
}

interface ColRow {
  id: number
  name: string
  type: string
  nullable: boolean
  pk: boolean
  autoIncrement: boolean
  unique: boolean
  default: string
  comment: string
}

interface PartitionItemRow {
  id: number
  name: string
  bound: string
}

interface ConstraintItemRow {
  id: number
  name: string
  kind: 'CHECK' | 'UNIQUE'
  expression: string
}

interface FkItemRow {
  id: number
  name: string
  column: string
  refTable: string
  refColumn: string
  onDelete: string
}

interface IndexItemRow {
  id: number
  name: string
  columns: string
  unique: boolean
}

let seqCounter = 0
function nextId(): number {
  seqCounter += 1
  return seqCounter
}

function defaultTypeFor(engine?: string): string {
  const e = (engine ?? '').toLowerCase()
  if (e.includes('mysql') || e.includes('maria')) return 'varchar(64)'
  if (e.includes('sqlserver') || e.includes('mssql')) return 'nvarchar(64)'
  if (e.includes('sqlite')) return 'TEXT'
  return 'text'
}

function blankCol(engine?: string): ColRow {
  return {
    id: nextId(),
    name: '',
    type: defaultTypeFor(engine),
    nullable: true,
    pk: false,
    autoIncrement: false,
    unique: false,
    default: '',
    comment: '',
  }
}

function quoteLiteral(value: string): string {
  return `'${value.replace(/'/g, "''")}'`
}

function supportsDeclarativePartitioning(engine?: string, caps?: DbCapabilities): boolean {
  if (caps?.partitions === false) return false
  const e = (engine ?? '').toLowerCase()
  if (e.includes('sqlite') || e.includes('duckdb') || e.includes('mongo') || e.includes('redis') || e.includes('elastic')) {
    return false
  }
  return true
}

function isSqliteEngine(engine?: string, caps?: DbCapabilities): boolean {
  if (caps?.sqliteRebuild === true) return true
  return (engine ?? '').toLowerCase().includes('sqlite')
}

function optionalApplyCreateTable(): (typeof dbApi.applyCreateTable) | undefined {
  try {
    const fn = dbApi.applyCreateTable
    return typeof fn === 'function' ? fn : undefined
  } catch {
    return undefined
  }
}

function splitCsv(raw: string): string[] {
  return raw.split(',').map(s => s.trim()).filter(Boolean)
}

export function buildCreateTablePlanFromForm(params: {
  tableName: string
  ifNotExists: boolean
  cols: ColRow[]
  partitionStrategy: 'none' | 'RANGE' | 'LIST' | 'HASH'
  partitionKey: string
  partitions: PartitionItemRow[]
  constraints: ConstraintItemRow[]
  fks: FkItemRow[]
  indexes: IndexItemRow[]
  tableComment: string
  tableEngine: string
  tableCharset: string
  tableCollation: string
  tableTablespace: string
  tableStorageParams: string
  withoutRowid: boolean
  strict: boolean
  schema: string
  partitionSupported: boolean
}): TableCreatePlan | null {
  const name = params.tableName.trim()
  const namedCols = params.cols.filter(c => c.name.trim())
  if (!name || namedCols.length === 0) return null

  const primaryKey = namedCols.filter(c => c.pk).map(c => c.name.trim())
  const columns = namedCols.map(c => ({
    name: c.name.trim(),
    dataType: c.type.trim() || 'text',
    nullable: c.pk ? false : c.nullable,
    default: c.default.trim() || null,
    comment: c.comment.trim() || null,
    primaryKey: c.pk,
    autoIncrement: c.autoIncrement,
    unique: c.unique,
  }))

  const foreignKeys = params.fks
    .filter(f => f.column.trim() && f.refTable.trim())
    .map(f => ({
      name: f.name.trim() || null,
      columns: splitCsv(f.column),
      refSchema: params.schema || null,
      refTable: f.refTable.trim(),
      refColumns: splitCsv(f.refColumn || 'id'),
      onDelete: f.onDelete || null,
      onUpdate: null,
    }))

  const constraints = params.constraints
    .filter(c => c.expression.trim())
    .map(c => ({
      name: c.name.trim() || null,
      kind: c.kind,
      expression: c.kind === 'CHECK' ? c.expression.trim() : null,
      columns: c.kind === 'UNIQUE' ? splitCsv(c.expression) : [],
    }))

  const indexes = params.indexes
    .filter(ix => ix.name.trim() && ix.columns.trim())
    .map(ix => ({
      name: ix.name.trim(),
      columns: splitCsv(ix.columns),
      unique: ix.unique,
      method: null,
      predicate: null,
    }))

  const partition =
    params.partitionSupported && params.partitionStrategy !== 'none' && params.partitionKey.trim()
      ? {
          strategy: params.partitionStrategy,
          expression: params.partitionKey.trim(),
          partitions: params.partitions
            .filter(p => p.name.trim() && p.bound.trim())
            .map(p => ({ name: p.name.trim(), bound: p.bound.trim() })),
        }
      : null

  const storageParams = splitCsv(params.tableStorageParams)
  const hasOptions = !!(
    params.tableComment.trim()
    || params.tableEngine.trim()
    || params.tableCharset.trim()
    || params.tableCollation.trim()
    || params.tableTablespace.trim()
    || storageParams.length > 0
    || params.withoutRowid
    || params.strict
  )

  return {
    tableName: name,
    ifNotExists: params.ifNotExists,
    columns,
    primaryKey,
    foreignKeys,
    constraints,
    indexes,
    partition,
    options: hasOptions
      ? {
          comment: params.tableComment.trim() || null,
          engine: params.tableEngine.trim() || null,
          charset: params.tableCharset.trim() || null,
          collation: params.tableCollation.trim() || null,
          tablespace: params.tableTablespace.trim() || null,
          storageParameters: storageParams,
          withoutRowid: params.withoutRowid ? true : null,
          strict: params.strict ? true : null,
        }
      : null,
  }
}

export function buildCreateTableSqlPreview(
  dialect: StructDialect,
  schema: string,
  plan: TableCreatePlan | null,
  engine?: string,
): string {
  if (!plan) return ''
  const eng = (engine ?? '').toLowerCase()
  const isSqlite = eng.includes('sqlite')
  const isMssql = eng.includes('sqlserver') || eng.includes('mssql')
  const q = (id: string) => (isMssql ? `[${id.replace(/\]/g, ']]')}]` : quoteIdent(dialect, id))
  const qualified = isSqlite
    ? q(plan.tableName)
    : (schema ? `${q(schema)}.${q(plan.tableName)}` : q(plan.tableName))

  const pkCols = plan.primaryKey && plan.primaryKey.length > 0
    ? plan.primaryKey
    : plan.columns.filter(c => c.primaryKey).map(c => c.name)
  const singleAutoIncPk = pkCols.length === 1 && plan.columns.some(c => c.name === pkCols[0] && c.autoIncrement)

  const bodyLines: string[] = []
  for (const col of plan.columns) {
    const parts: string[] = [q(col.name)]
    if (isSqlite && singleAutoIncPk && col.name === pkCols[0]) {
      parts.push('INTEGER PRIMARY KEY AUTOINCREMENT')
    } else {
      parts.push(col.dataType || 'text')
      if (col.autoIncrement) {
        if (dialect === 'mysql') parts.push('AUTO_INCREMENT')
        else if (isMssql) parts.push('IDENTITY(1,1)')
        else if (dialect === 'postgres') parts.push('GENERATED BY DEFAULT AS IDENTITY')
      }
      if (!col.nullable) parts.push('NOT NULL')
      if (col.default) parts.push(`DEFAULT ${col.default}`)
      if (col.unique) parts.push('UNIQUE')
      if (dialect === 'mysql' && col.comment) parts.push(`COMMENT ${quoteLiteral(col.comment)}`)
    }
    bodyLines.push(`  ${parts.join(' ')}`)
  }

  if (pkCols.length > 0 && !(isSqlite && singleAutoIncPk)) {
    bodyLines.push(`  PRIMARY KEY (${pkCols.map(q).join(', ')})`)
  }

  for (const con of plan.constraints ?? []) {
    const prefix = con.name ? `CONSTRAINT ${q(con.name)} ` : ''
    if (con.kind === 'CHECK' && con.expression) {
      bodyLines.push(`  ${prefix}CHECK (${con.expression})`)
    } else if (con.kind === 'UNIQUE' && con.columns && con.columns.length > 0) {
      bodyLines.push(`  ${prefix}UNIQUE (${con.columns.map(q).join(', ')})`)
    }
  }

  for (const fk of plan.foreignKeys ?? []) {
    if (!fk.columns.length || !fk.refTable) continue
    const prefix = fk.name ? `CONSTRAINT ${q(fk.name)} ` : ''
    const refTarget = isSqlite
      ? q(fk.refTable)
      : (fk.refSchema ? `${q(fk.refSchema)}.${q(fk.refTable)}` : q(fk.refTable))
    const refCols = (fk.refColumns.length ? fk.refColumns : ['id']).map(q).join(', ')
    let line = `  ${prefix}FOREIGN KEY (${fk.columns.map(q).join(', ')}) REFERENCES ${refTarget} (${refCols})`
    if (fk.onDelete) line += ` ON DELETE ${fk.onDelete}`
    bodyLines.push(line)
  }

  const ine = plan.ifNotExists && !isMssql ? 'IF NOT EXISTS ' : ''
  let createStmt = `CREATE TABLE ${ine}${qualified} (\n${bodyLines.join(',\n')}\n)`
  const extraStmts: string[] = []

  // Partition & physical table options per dialect
  if (dialect === 'mysql') {
    if (plan.options?.engine) createStmt += ` ENGINE=${plan.options.engine}`
    if (plan.options?.charset) createStmt += ` DEFAULT CHARSET=${plan.options.charset}`
    if (plan.options?.collation) createStmt += ` COLLATE=${plan.options.collation}`
    if (plan.options?.comment) createStmt += ` COMMENT=${quoteLiteral(plan.options.comment)}`
    if (plan.partition) {
      createStmt += `\nPARTITION BY ${plan.partition.strategy} (${plan.partition.expression})`
      if (plan.partition.partitions && plan.partition.partitions.length > 0) {
        const defs = plan.partition.partitions.map(p => `  PARTITION ${q(p.name)} ${p.bound}`).join(',\n')
        createStmt += ` (\n${defs}\n)`
      }
    }
  } else if (isSqlite) {
    const sqliteOpts: string[] = []
    if (plan.options?.withoutRowid) sqliteOpts.push('WITHOUT ROWID')
    if (plan.options?.strict) sqliteOpts.push('STRICT')
    if (sqliteOpts.length > 0) createStmt += ` ${sqliteOpts.join(', ')}`
  } else if (dialect === 'postgres') {
    if (plan.partition) {
      createStmt += `\nPARTITION BY ${plan.partition.strategy} (${plan.partition.expression})`
    }
    if (plan.options?.storageParameters && plan.options.storageParameters.length > 0) {
      createStmt += `\nWITH (${plan.options.storageParameters.join(', ')})`
    }
    if (plan.options?.tablespace) {
      createStmt += `\nTABLESPACE ${q(plan.options.tablespace)}`
    }
    for (const part of plan.partition?.partitions ?? []) {
      const partTarget = schema ? `${q(schema)}.${q(part.name)}` : q(part.name)
      extraStmts.push(`CREATE TABLE ${ine}${partTarget} PARTITION OF ${qualified} ${part.bound};`)
    }
    if (plan.options?.comment) {
      extraStmts.push(`COMMENT ON TABLE ${qualified} IS ${quoteLiteral(plan.options.comment)};`)
    }
    for (const col of plan.columns) {
      if (col.comment) {
        extraStmts.push(`COMMENT ON COLUMN ${qualified}.${q(col.name)} IS ${quoteLiteral(col.comment)};`)
      }
    }
  }

  for (const ix of plan.indexes ?? []) {
    if (!ix.name || !ix.columns.length) continue
    const uniq = ix.unique ? 'UNIQUE ' : ''
    extraStmts.push(`CREATE ${uniq}INDEX ${q(ix.name)} ON ${qualified} (${ix.columns.map(q).join(', ')});`)
  }

  return [`${createStmt};`, ...extraStmts].join('\n\n')
}

export function CreateObjectModal({
  kind,
  schema,
  engine,
  connId,
  caps,
  onClose,
  onCreate,
  onCreated,
}: CreateObjectModalProps) {
  const { t } = useTranslation()
  const guard = useWriteGuard()
  const dialect = dialectFor(engine)
  const partitionSupported = supportsDeclarativePartitioning(engine, caps)
  const sqliteMode = isSqliteEngine(engine, caps)

  // ---- TABLE state ----
  const [tableName, setTableName] = useState('')
  const [ifNotExists, setIfNotExists] = useState(false)
  const [cols, setCols] = useState<ColRow[]>(() => [
    { ...blankCol(engine), name: 'id', type: sqliteMode ? 'INTEGER' : 'bigint', nullable: false, pk: true },
  ])
  const [partitionStrategy, setPartitionStrategy] = useState<'none' | 'RANGE' | 'LIST' | 'HASH'>('none')
  const [partitionKey, setPartitionKey] = useState('')
  const [partitions, setPartitions] = useState<PartitionItemRow[]>([])

  // Advanced collapsible section
  const [advancedOpen, setAdvancedOpen] = useState(false)
  const [constraints, setConstraints] = useState<ConstraintItemRow[]>([])
  const [fks, setFks] = useState<FkItemRow[]>([])
  const [indexes, setIndexes] = useState<IndexItemRow[]>([])
  const [tableComment, setTableComment] = useState('')
  const [tableEngine, setTableEngine] = useState('')
  const [tableCharset, setTableCharset] = useState('')
  const [tableCollation, setTableCollation] = useState('')
  const [tableTablespace, setTableTablespace] = useState('')
  const [tableStorageParams, setTableStorageParams] = useState('')
  const [withoutRowid, setWithoutRowid] = useState(false)
  const [strict, setStrict] = useState(false)

  // ---- VIEW state ----
  const [viewName, setViewName] = useState('')
  const [select, setSelect] = useState('')

  // Submission state
  const [submitting, setSubmitting] = useState(false)
  const [submitErr, setSubmitErr] = useState<string | null>(null)

  function addCol() { setCols(cs => [...cs, blankCol(engine)]) }
  function removeCol(id: number) { setCols(cs => (cs.length > 1 ? cs.filter(c => c.id !== id) : cs)) }
  function patchCol(id: number, patch: Partial<ColRow>) {
    setCols(cs => cs.map(c => (c.id === id ? { ...c, ...patch } : c)))
  }
  function moveCol(id: number, delta: -1 | 1) {
    setCols(cs => {
      const idx = cs.findIndex(c => c.id === id)
      const target = idx + delta
      if (idx < 0 || target < 0 || target >= cs.length) return cs
      const next = [...cs]
      const [item] = next.splice(idx, 1)
      next.splice(target, 0, item)
      return next
    })
  }

  function addPartitionRow() {
    const n = partitions.length + 1
    const base = tableName.trim() || 'tbl'
    const defaultBound = dialect === 'mysql'
      ? `VALUES LESS THAN (${n * 1000})`
      : `FOR VALUES FROM ('2026-0${Math.min(9, n)}-01') TO ('2026-0${Math.min(9, n + 1)}-01')`
    setPartitions(ps => [...ps, { id: nextId(), name: `${base}_p${n}`, bound: defaultBound }])
  }

  const plan = useMemo(() => {
    if (kind !== 'table') return null
    return buildCreateTablePlanFromForm({
      tableName,
      ifNotExists,
      cols,
      partitionStrategy,
      partitionKey,
      partitions,
      constraints,
      fks,
      indexes,
      tableComment,
      tableEngine,
      tableCharset,
      tableCollation,
      tableTablespace,
      tableStorageParams,
      withoutRowid,
      strict,
      schema,
      partitionSupported,
    })
  }, [
    kind, tableName, ifNotExists, cols, partitionStrategy, partitionKey, partitions,
    constraints, fks, indexes, tableComment, tableEngine, tableCharset, tableCollation,
    tableTablespace, tableStorageParams, withoutRowid, strict, schema, partitionSupported,
  ])

  const sql = useMemo(() => {
    if (kind === 'table') {
      return buildCreateTableSqlPreview(dialect, schema, plan, engine)
    }
    const name = viewName.trim()
    const sel = select.trim()
    if (!name || !sel) return ''
    return `CREATE VIEW ${qualifiedTable(dialect, schema, name)} AS\n${sel};`
  }, [kind, dialect, schema, plan, engine, viewName, select])

  const canCreate = sql.length > 0 && !submitting
  const title = kind === 'table' ? t('dbviews.createTableTitle') : t('dbviews.createViewTitle')

  async function handleSubmit() {
    if (!canCreate) return
    setSubmitErr(null)
    const applyFn = optionalApplyCreateTable()
    if (kind === 'table' && connId && plan && applyFn) {
      setSubmitting(true)
      try {
        const outcome = await guard.runGuarded(
          { connId, actionLabel: `${t('dbviews.createTableTitle')} ${plan.tableName}`, risk: 'high' },
          () => applyFn(connId, schema || undefined, plan),
        )
        if (!outcome.executed) return
        onCreated?.()
        onClose()
      } catch (e) {
        setSubmitErr(dbApi.dbErrMsg(e))
      } finally {
        setSubmitting(false)
      }
      return
    }

    setSubmitting(true)
    try {
      await onCreate(sql)
    } catch (e) {
      setSubmitErr(dbApi.dbErrMsg(e))
    } finally {
      setSubmitting(false)
    }
  }

  const inputStyle: React.CSSProperties = {
    flex: 1, minWidth: 0, height: 32, boxSizing: 'border-box',
    border: '1px solid var(--border-hairline-alt)', borderRadius: 8,
    backgroundColor: 'var(--surface-sunken)', color: 'var(--text-primary)', font: 'inherit',
    fontSize: 12.5, padding: '0 9px', outline: 'none',
  }
  const nameInputStyle: React.CSSProperties = { ...inputStyle, flex: 'none', width: '100%' }
  const labelStyle: React.CSSProperties = { fontSize: 11.5, fontWeight: 600, color: 'var(--text-tertiary)' }

  return (
    <div
      data-modal-backdrop="true"
      onClick={() => !submitting && onClose()}
      style={{ position: 'fixed', inset: 0, zIndex: 70, background: 'var(--backdrop-bg)', backdropFilter: 'blur(3px)', display: 'grid', placeItems: 'center' }}
    >
      <div
        data-testid="create-object-modal"
        onClick={e => e.stopPropagation()}
        className="pop-in"
        style={{
          width: kind === 'table' ? 820 : 560,
          maxWidth: '94vw',
          maxHeight: '88vh',
          background: 'var(--surface-card)',
          borderRadius: 18,
          border: '1px solid var(--border-hairline)',
          boxShadow: 'var(--shadow-window)',
          overflow: 'hidden',
          display: 'flex',
          flexDirection: 'column',
        }}
      >
        {/* header */}
        <div className="row" style={{ justifyContent: 'space-between', padding: '16px 20px 12px', borderBottom: '1px solid var(--border-hairline)', flex: 'none' }}>
          <div className="col" style={{ gap: 2 }}>
            <span style={{ fontSize: 15, fontWeight: 700, letterSpacing: '-0.2px' }}>{title}</span>
            <span className="mono" style={{ fontSize: 11.5, color: 'var(--text-tertiary)' }}>{schema}</span>
          </div>
          <IconBtn name="x" size={16} variant="bare" onClick={() => !submitting && onClose()} />
        </div>

        {/* body */}
        <div className="col" style={{ gap: 12, padding: '14px 20px', overflow: 'auto', flex: 1, minHeight: 0 }}>
          {kind === 'table' ? (
            <>
              {/* Table name + IF NOT EXISTS + Partition strategy row */}
              <div className="row gap10" style={{ alignItems: 'flex-end', flexWrap: 'wrap' }}>
                <label className="col grow" style={{ gap: 5, minWidth: 200 }}>
                  <span style={labelStyle}>{t('dbviews.tableName')}</span>
                  <input
                    autoFocus
                    data-testid="create-table-name"
                    value={tableName}
                    onChange={e => setTableName(e.target.value)}
                    placeholder="new_table"
                    style={nameInputStyle}
                  />
                </label>

                <label className="col" style={{ gap: 5, minWidth: 185 }}>
                  <span style={labelStyle}>{t('structDesigner.partitionSection')}</span>
                  <select
                    data-testid="create-partition-strategy"
                    aria-label={t('structDesigner.partitionSection')}
                    className="db-struct-select"
                    value={partitionSupported ? partitionStrategy : 'none'}
                    disabled={!partitionSupported}
                    onChange={e => setPartitionStrategy(e.target.value as 'none' | 'RANGE' | 'LIST' | 'HASH')}
                  >
                    <option value="none">{t('structDesigner.partitionNone')}</option>
                    {partitionSupported && <option value="RANGE">{t('structDesigner.partitionRange')}</option>}
                    {partitionSupported && <option value="LIST">{t('structDesigner.partitionList')}</option>}
                    {partitionSupported && <option value="HASH">{t('structDesigner.partitionHash')}</option>}
                  </select>
                </label>

                <label className="row gap6" style={{ alignItems: 'center', height: 32, fontSize: 12, color: 'var(--text-secondary)', cursor: 'pointer', padding: '0 4px' }}>
                  <input
                    type="checkbox"
                    data-testid="create-if-not-exists"
                    checked={ifNotExists}
                    onChange={e => setIfNotExists(e.target.checked)}
                  />
                  <span className="mono">{t('structDesigner.createIfNotExists')}</span>
                </label>
              </div>

              {!partitionSupported && (
                <div data-testid="create-partition-unsupported" className="row gap6" style={{ fontSize: 11.5, color: 'var(--text-tertiary)' }}>
                  <Icon name="info" size={13} />
                  <span>{t('structDesigner.partitionUnsupported')}</span>
                </div>
              )}

              {/* Partition configuration card */}
              {partitionSupported && partitionStrategy !== 'none' && (
                <div
                  data-testid="create-partition-panel"
                  className="col"
                  style={{ gap: 8, padding: '10px 12px', borderRadius: 10, border: '1px solid var(--border-hairline)', background: 'var(--surface-subtle)' }}
                >
                  <div className="row gap10" style={{ alignItems: 'flex-end' }}>
                    <label className="col grow" style={{ gap: 4 }}>
                      <span style={labelStyle}>{t('structDesigner.partitionKeyExpr')}</span>
                      <input
                        data-testid="create-partition-key"
                        className="mono"
                        value={partitionKey}
                        onChange={e => setPartitionKey(e.target.value)}
                        placeholder="created_at"
                        style={nameInputStyle}
                      />
                    </label>
                    <Btn size="sm" variant="secondary" icon="plus" testId="create-add-partition" onClick={addPartitionRow}>
                      {t('structDesigner.partitionAddItem')}
                    </Btn>
                  </div>

                  {partitions.length > 0 && (
                    <div className="col" style={{ gap: 6 }}>
                      <span style={{ fontSize: 11, color: 'var(--text-faint)', fontWeight: 600 }}>
                        {t('structDesigner.partitionInitialList')}
                      </span>
                      {partitions.map(p => (
                        <div key={p.id} className="row gap8" style={{ alignItems: 'center' }}>
                          <input
                            className="mono"
                            value={p.name}
                            onChange={e => setPartitions(ps => ps.map(x => (x.id === p.id ? { ...x, name: e.target.value } : x)))}
                            placeholder={t('structDesigner.partName')}
                            style={{ ...inputStyle, flex: 1 }}
                          />
                          <input
                            className="mono"
                            value={p.bound}
                            onChange={e => setPartitions(ps => ps.map(x => (x.id === p.id ? { ...x, bound: e.target.value } : x)))}
                            placeholder={t('structDesigner.partitionBoundPlaceholder')}
                            style={{ ...inputStyle, flex: 2 }}
                          />
                          <IconBtn
                            name="x"
                            size={13}
                            variant="bare"
                            title={t('dbviews.removeColumn')}
                            onClick={() => setPartitions(ps => ps.filter(x => x.id !== p.id))}
                          />
                        </div>
                      ))}
                    </div>
                  )}
                </div>
              )}

              {/* Columns editor */}
              <div className="col" style={{ gap: 6 }}>
                <span style={labelStyle}>{t('dbviews.columns')}</span>
                <div className="row" style={{ gap: 6, fontSize: 10.5, fontWeight: 600, color: 'var(--text-faint)', padding: '0 2px' }}>
                  <span style={{ flex: 2 }}>{t('dbviews.colName')}</span>
                  <span style={{ flex: 2 }}>{t('dbviews.colType')}</span>
                  <span style={{ flex: 1.6 }}>{t('dbviews.colDefault')}</span>
                  <span style={{ width: 52, textAlign: 'center' }}>{t('dbviews.colNullable')}</span>
                  <span style={{ width: 32, textAlign: 'center' }}>{t('dbviews.pkLabel')}</span>
                  <span style={{ width: 48, textAlign: 'center' }}>{t('structDesigner.autoIncrementLabel')}</span>
                  <span style={{ width: 42, textAlign: 'center' }}>{t('structDesigner.uniqueLabel')}</span>
                  <span style={{ width: 64 }} />
                </div>
                {cols.map((c, idx) => (
                  <div key={c.id} className="row" style={{ gap: 6, alignItems: 'center' }}>
                    <input
                      value={c.name}
                      onChange={e => patchCol(c.id, { name: e.target.value })}
                      placeholder={t('dbviews.colName')}
                      style={{ ...inputStyle, flex: 2 }}
                    />
                    <input
                      value={c.type}
                      onChange={e => patchCol(c.id, { type: e.target.value })}
                      placeholder={defaultTypeFor(engine)}
                      className="mono"
                      style={{ ...inputStyle, flex: 2 }}
                    />
                    <input
                      value={c.default}
                      onChange={e => patchCol(c.id, { default: e.target.value })}
                      placeholder={t('dbviews.optional')}
                      className="mono"
                      style={{ ...inputStyle, flex: 1.6 }}
                    />
                    <div style={{ width: 52, display: 'flex', justifyContent: 'center' }}>
                      <Toggle on={c.nullable} onChange={v => patchCol(c.id, { nullable: v })} size="sm" />
                    </div>
                    <div style={{ width: 32, display: 'flex', justifyContent: 'center' }}>
                      <input
                        type="checkbox"
                        checked={c.pk}
                        title={t('dbviews.pkLabel')}
                        aria-label={`${t('dbviews.pkLabel')} ${c.name || idx + 1}`}
                        onChange={e => patchCol(c.id, { pk: e.target.checked, nullable: e.target.checked ? false : c.nullable })}
                      />
                    </div>
                    <div style={{ width: 48, display: 'flex', justifyContent: 'center' }}>
                      <input
                        type="checkbox"
                        checked={c.autoIncrement}
                        title={t('structDesigner.autoIncrementLabel')}
                        aria-label={`${t('structDesigner.autoIncrementLabel')} ${c.name || idx + 1}`}
                        onChange={e => patchCol(c.id, { autoIncrement: e.target.checked })}
                      />
                    </div>
                    <div style={{ width: 42, display: 'flex', justifyContent: 'center' }}>
                      <input
                        type="checkbox"
                        checked={c.unique}
                        title={t('structDesigner.uniqueLabel')}
                        aria-label={`${t('structDesigner.uniqueLabel')} ${c.name || idx + 1}`}
                        onChange={e => patchCol(c.id, { unique: e.target.checked })}
                      />
                    </div>
                    <div className="row" style={{ width: 64, justifyContent: 'flex-end', gap: 2 }}>
                      <IconBtn name="chevron-up" size={12} variant="bare" title={t('structDesigner.moveUp')} disabled={idx === 0} onClick={() => moveCol(c.id, -1)} />
                      <IconBtn name="chevron-down" size={12} variant="bare" title={t('structDesigner.moveDown')} disabled={idx === cols.length - 1} onClick={() => moveCol(c.id, 1)} />
                      <IconBtn name="x" size={13} variant="bare" title={t('dbviews.removeColumn')} disabled={cols.length <= 1} onClick={() => removeCol(c.id)} />
                    </div>
                  </div>
                ))}
                <div className="row">
                  <Btn size="sm" variant="secondary" icon="plus" onClick={addCol}>{t('dbviews.addColumn')}</Btn>
                </div>
              </div>

              {/* Collapsible advanced: constraints / FKs / indexes / table physical options */}
              <div style={{ border: '1px solid var(--border-hairline)', borderRadius: 10, background: 'var(--surface-subtle)' }}>
                <button
                  type="button"
                  data-testid="create-table-advanced-toggle"
                  className="db-struct-options-toggle"
                  aria-expanded={advancedOpen}
                  onClick={() => setAdvancedOpen(v => !v)}
                >
                  <Icon name={advancedOpen ? 'chevron-down' : 'chevron-right'} size={12} />
                  <span>{t('structDesigner.createTableAdvanced')}</span>
                </button>
                {advancedOpen && (
                  <div className="col" style={{ gap: 10, padding: '4px 12px 12px' }}>
                    {/* Table physical options */}
                    <div className="db-struct-options-grid" style={{ padding: 0 }}>
                      <label className="col" style={{ gap: 4 }}>
                        <span style={labelStyle}>{t('structDesigner.tableComment')}</span>
                        <input value={tableComment} onChange={e => setTableComment(e.target.value)} style={nameInputStyle} />
                      </label>
                      {dialect === 'mysql' ? (
                        <>
                          <label className="col" style={{ gap: 4 }}>
                            <span style={labelStyle}>{t('structDesigner.tableEngine')}</span>
                            <input className="mono" value={tableEngine} placeholder="InnoDB" onChange={e => setTableEngine(e.target.value)} style={nameInputStyle} />
                          </label>
                          <label className="col" style={{ gap: 4 }}>
                            <span style={labelStyle}>{t('structDesigner.tableCharset')}</span>
                            <input className="mono" value={tableCharset} placeholder="utf8mb4" onChange={e => setTableCharset(e.target.value)} style={nameInputStyle} />
                          </label>
                          <label className="col" style={{ gap: 4 }}>
                            <span style={labelStyle}>{t('structDesigner.tableCollation')}</span>
                            <input className="mono" value={tableCollation} placeholder="utf8mb4_unicode_ci" onChange={e => setTableCollation(e.target.value)} style={nameInputStyle} />
                          </label>
                        </>
                      ) : sqliteMode ? (
                        <>
                          <label className="row gap6" style={{ alignItems: 'center', fontSize: 12, paddingTop: 18, cursor: 'pointer' }}>
                            <input type="checkbox" data-testid="create-sqlite-without-rowid" checked={withoutRowid} onChange={e => setWithoutRowid(e.target.checked)} />
                            <span className="mono">{t('structDesigner.tableWithoutRowid')}</span>
                          </label>
                          <label className="row gap6" style={{ alignItems: 'center', fontSize: 12, paddingTop: 18, cursor: 'pointer' }}>
                            <input type="checkbox" data-testid="create-sqlite-strict" checked={strict} onChange={e => setStrict(e.target.checked)} />
                            <span className="mono">{t('structDesigner.tableStrict')}</span>
                          </label>
                        </>
                      ) : (
                        <>
                          <label className="col" style={{ gap: 4 }}>
                            <span style={labelStyle}>{t('structDesigner.tableTablespace')}</span>
                            <input className="mono" value={tableTablespace} placeholder="pg_default" onChange={e => setTableTablespace(e.target.value)} style={nameInputStyle} />
                          </label>
                          <label className="col" style={{ gap: 4 }}>
                            <span style={labelStyle}>{t('structDesigner.tableStorageParams')}</span>
                            <input className="mono" value={tableStorageParams} placeholder="fillfactor=80" onChange={e => setTableStorageParams(e.target.value)} style={nameInputStyle} />
                          </label>
                        </>
                      )}
                    </div>

                    {/* Constraints */}
                    <div className="col" style={{ gap: 6 }}>
                      <div className="row" style={{ justifyContent: 'space-between', alignItems: 'center' }}>
                        <span style={labelStyle}>{t('dbviews.tabConstraints')}</span>
                        <Btn size="sm" variant="ghost" icon="plus" onClick={() => setConstraints(cs => [...cs, { id: nextId(), name: '', kind: 'CHECK', expression: '' }])}>
                          {t('structDesigner.addConstraint')}
                        </Btn>
                      </div>
                      {constraints.map(c => (
                        <div key={c.id} className="row gap6" style={{ alignItems: 'center' }}>
                          <input className="mono" value={c.name} placeholder={t('structDesigner.conName')} onChange={e => setConstraints(cs => cs.map(x => (x.id === c.id ? { ...x, name: e.target.value } : x)))} style={{ ...inputStyle, flex: 1 }} />
                          <select className="db-struct-select" value={c.kind} onChange={e => setConstraints(cs => cs.map(x => (x.id === c.id ? { ...x, kind: e.target.value as 'CHECK' | 'UNIQUE' } : x)))}>
                            <option value="CHECK">CHECK</option>
                            <option value="UNIQUE">UNIQUE</option>
                          </select>
                          <input className="mono" value={c.expression} placeholder={c.kind === 'CHECK' ? 'amount >= 0' : 'col_a, col_b'} onChange={e => setConstraints(cs => cs.map(x => (x.id === c.id ? { ...x, expression: e.target.value } : x)))} style={{ ...inputStyle, flex: 2 }} />
                          <IconBtn name="x" size={13} variant="bare" onClick={() => setConstraints(cs => cs.filter(x => x.id !== c.id))} />
                        </div>
                      ))}
                    </div>

                    {/* Foreign keys */}
                    <div className="col" style={{ gap: 6 }}>
                      <div className="row" style={{ justifyContent: 'space-between', alignItems: 'center' }}>
                        <span style={labelStyle}>{t('dbviews.tabFks')}</span>
                        <Btn size="sm" variant="ghost" icon="plus" onClick={() => setFks(fs => [...fs, { id: nextId(), name: '', column: '', refTable: '', refColumn: 'id', onDelete: 'RESTRICT' }])}>
                          {t('structDesigner.addFk')}
                        </Btn>
                      </div>
                      {fks.map(fk => (
                        <div key={fk.id} className="row gap6" style={{ alignItems: 'center' }}>
                          <input className="mono" value={fk.column} placeholder={t('structDesigner.fkLocalCols')} onChange={e => setFks(fs => fs.map(x => (x.id === fk.id ? { ...x, column: e.target.value } : x)))} style={{ ...inputStyle, flex: 1 }} />
                          <input className="mono" value={fk.refTable} placeholder={t('structDesigner.fkRefTable')} onChange={e => setFks(fs => fs.map(x => (x.id === fk.id ? { ...x, refTable: e.target.value } : x)))} style={{ ...inputStyle, flex: 1 }} />
                          <input className="mono" value={fk.refColumn} placeholder="id" onChange={e => setFks(fs => fs.map(x => (x.id === fk.id ? { ...x, refColumn: e.target.value } : x)))} style={{ ...inputStyle, flex: 0.7 }} />
                          <select className="db-struct-select" value={fk.onDelete} onChange={e => setFks(fs => fs.map(x => (x.id === fk.id ? { ...x, onDelete: e.target.value } : x)))}>
                            <option value="NO ACTION">NO ACTION</option>
                            <option value="RESTRICT">RESTRICT</option>
                            <option value="CASCADE">CASCADE</option>
                            <option value="SET NULL">SET NULL</option>
                          </select>
                          <IconBtn name="x" size={13} variant="bare" onClick={() => setFks(fs => fs.filter(x => x.id !== fk.id))} />
                        </div>
                      ))}
                    </div>

                    {/* Indexes */}
                    <div className="col" style={{ gap: 6 }}>
                      <div className="row" style={{ justifyContent: 'space-between', alignItems: 'center' }}>
                        <span style={labelStyle}>{t('dbviews.tabIndexes')}</span>
                        <Btn size="sm" variant="ghost" icon="plus" onClick={() => setIndexes(xs => [...xs, { id: nextId(), name: '', columns: '', unique: false }])}>
                          {t('structDesigner.addIndex')}
                        </Btn>
                      </div>
                      {indexes.map(ix => (
                        <div key={ix.id} className="row gap6" style={{ alignItems: 'center' }}>
                          <input className="mono" value={ix.name} placeholder={t('structDesigner.indexName')} onChange={e => setIndexes(xs => xs.map(x => (x.id === ix.id ? { ...x, name: e.target.value } : x)))} style={{ ...inputStyle, flex: 1 }} />
                          <input className="mono" value={ix.columns} placeholder={t('structDesigner.indexCols')} onChange={e => setIndexes(xs => xs.map(x => (x.id === ix.id ? { ...x, columns: e.target.value } : x)))} style={{ ...inputStyle, flex: 1.5 }} />
                          <label className="row gap4" style={{ fontSize: 11.5, cursor: 'pointer' }}>
                            <input type="checkbox" checked={ix.unique} onChange={e => setIndexes(xs => xs.map(x => (x.id === ix.id ? { ...x, unique: e.target.checked } : x)))} />
                            <span>{t('structDesigner.uniqueLabel')}</span>
                          </label>
                          <IconBtn name="x" size={13} variant="bare" onClick={() => setIndexes(xs => xs.filter(x => x.id !== ix.id))} />
                        </div>
                      ))}
                    </div>
                  </div>
                )}
              </div>
            </>
          ) : (
            <>
              <label className="col" style={{ gap: 5 }}>
                <span style={labelStyle}>{t('dbviews.viewName')}</span>
                <input autoFocus value={viewName} onChange={e => setViewName(e.target.value)} placeholder="new_view" style={nameInputStyle} />
              </label>
              <label className="col" style={{ gap: 5 }}>
                <span style={labelStyle}>{t('dbviews.selectStatement')}</span>
                <textarea
                  value={select}
                  onChange={e => setSelect(e.target.value)}
                  placeholder={`SELECT * FROM ${schema}.some_table`}
                  className="mono"
                  style={{ ...inputStyle, height: 140, padding: '8px 10px', resize: 'vertical', lineHeight: 1.5 }}
                />
              </label>
            </>
          )}

          {/* live SQL preview */}
          <div className="col" style={{ gap: 5 }}>
            <span style={labelStyle}>{t('dbviews.previewSql')}</span>
            <pre
              data-testid="create-table-sql-preview"
              className="mono"
              style={{
                margin: 0,
                padding: '12px 14px',
                borderRadius: 10,
                border: '1px solid var(--border-hairline-alt)',
                background: 'var(--surface-sunken)',
                color: sql ? 'var(--text-primary)' : 'var(--text-faint)',
                fontSize: 12.5,
                lineHeight: 1.6,
                maxHeight: 180,
                overflow: 'auto',
                whiteSpace: 'pre-wrap',
              }}
            >
              {sql || '—'}
            </pre>
          </div>

          {submitErr && (
            <div role="alert" className="row gap6" style={{ padding: '9px 12px', borderRadius: 10, border: '1px solid var(--danger-border)', background: 'var(--danger-soft)', color: 'var(--danger-fg)', fontSize: 12 }}>
              <Icon name="alert-triangle" size={14} style={{ flex: 'none' }} />
              <span>{submitErr}</span>
            </div>
          )}
        </div>

        {/* footer */}
        <div className="row gap8" style={{ justifyContent: 'flex-end', padding: '12px 20px 16px', borderTop: '1px solid var(--border-hairline)', flex: 'none' }}>
          <Btn variant="ghost" onClick={onClose} disabled={submitting}>{t('dbviews.cancel')}</Btn>
          <Btn variant="primary" icon="check" testId="create-object-submit" onClick={handleSubmit} disabled={!canCreate}>
            {submitting ? t('dbviews.applying') : t('dbviews.create')}
          </Btn>
        </div>
      </div>
    </div>
  )
}
