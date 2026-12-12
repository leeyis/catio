/**
 * Multi-change table structure draft model (`WU-10`).
 *
 * Pure state machine managing bidirectional column drafts, row reordering,
 * per-row undo, indexes / foreign keys / constraints / triggers / partitions /
 * table options drafts, diff summary, reset, and conversion into the backend
 * `TableStructureChangePlan` payload.
 */

import type {
  StructColumn,
  StructConstraint,
  StructFk,
  StructIndex,
  StructPartition,
  StructTableOptions,
  StructTrigger,
  TableStructure,
} from '../../services/types'

export type DraftRowStatus = 'orig' | 'added' | 'modified' | 'deleted'

export interface DraftColumnRow {
  id: string
  status: DraftRowStatus
  originalName?: string
  original?: {
    name: string
    type: string
    nullable: boolean
    default: string
    primaryKey: boolean
    comment: string
  }
  name: string
  type: string
  nullable: boolean
  default: string
  key: 'PK' | 'FK' | 'UNI' | ''
  primaryKey: boolean
  comment: string
}

export interface DraftIndexRow {
  id: string
  status: DraftRowStatus
  name: string
  columns: string
  unique: boolean
  method: string
  predicate: string
}

export interface DraftFkRow {
  id: string
  status: DraftRowStatus
  name: string
  column: string
  refSchema: string
  refTable: string
  refColumn: string
  refDisplay: string
  onDelete: string
  onUpdate: string
}

export interface DraftConstraintRow {
  id: string
  status: DraftRowStatus
  name: string
  kind: string
  expression: string
  columns: string
  enforced?: boolean | null
}

export interface DraftTriggerRow {
  id: string
  status: DraftRowStatus
  name: string
  timing: string
  event: string
  bodySql: string
}

export interface DraftPartitionRow {
  id: string
  status: DraftRowStatus
  name: string
  strategy: string
  expression: string
  rowsEstimate?: number | null
  sizeBytes?: number | null
}

export interface TableOptionsDraft {
  comment: string
  engine: string
  charset: string
  collation: string
  tablespace: string
  autoIncrement: string
  storageParameters: string
  withoutRowid: boolean
  strict: boolean
}

export interface StructureDraftState {
  columns: DraftColumnRow[]
  originalColumnOrder: string[]
  indexes: DraftIndexRow[]
  fks: DraftFkRow[]
  constraints: DraftConstraintRow[]
  triggers: DraftTriggerRow[]
  partitions: DraftPartitionRow[]
  originalOptions: TableOptionsDraft
  options: TableOptionsDraft
}

export interface StructureDraftSummary {
  totalChanges: number
  columnsAdded: number
  columnsModified: number
  columnsDeleted: number
  columnsReordered: boolean
  indexesChanged: number
  fksChanged: number
  constraintsChanged: number
  triggersChanged: number
  partitionsChanged: number
  optionsChanged: boolean
  hasChanges: boolean
  requiresSqliteRebuild: boolean
}

export interface BackendCreateColumnSpec {
  name: string
  dataType: string
  nullable: boolean
  default?: string | null
  primaryKey?: boolean
  autoIncrement?: boolean
  unique?: boolean
  comment?: string | null
  generatedExpr?: string | null
  generatedStored?: boolean | null
}

export interface BackendModifyColumnSpec {
  originalName: string
  newName?: string | null
  dataType?: string | null
  nullable?: boolean | null
  default?: string | null
  dropDefault?: boolean
  comment?: string | null
  clearComment?: boolean
  primaryKey?: boolean | null
}

export interface BackendForeignKeySpec {
  name?: string | null
  columns: string[]
  refSchema?: string | null
  refTable: string
  refColumns: string[]
  onDelete?: string | null
  onUpdate?: string | null
}

export interface BackendConstraintSpec {
  name?: string | null
  kind: string
  expression?: string | null
  columns?: string[]
}

export interface BackendIndexSpec {
  name: string
  columns: string[]
  unique: boolean
  method?: string | null
  predicate?: string | null
}

export interface BackendPartitionItemSpec {
  name: string
  bound: string
}

export interface BackendTriggerSpec {
  name: string
  timing?: string | null
  event?: string | null
  bodySql: string
}

export interface BackendTableOptionsPatch {
  comment?: string | null
  clearComment?: boolean
  engine?: string | null
  charset?: string | null
  collation?: string | null
  tablespace?: string | null
  autoIncrement?: string | null
  storageParameters?: string[] | null
  withoutRowid?: boolean | null
  strict?: boolean | null
}

export interface TableStructureChangePlan {
  addColumns: BackendCreateColumnSpec[]
  modifyColumns: BackendModifyColumnSpec[]
  dropColumns: string[]
  reorderColumns?: string[] | null
  addIndexes: BackendIndexSpec[]
  dropIndexes: string[]
  addFks: BackendForeignKeySpec[]
  dropFks: string[]
  addConstraints: BackendConstraintSpec[]
  dropConstraints: string[]
  addTriggers?: BackendTriggerSpec[]
  dropTriggers?: string[]
  addPartitions?: BackendPartitionItemSpec[]
  dropPartitions?: string[]
  tableOptionsPatch?: BackendTableOptionsPatch | null
  forceRebuild?: boolean
}

let draftSeq = 1
function nextDraftId(prefix: string): string {
  return `${prefix}-${draftSeq++}`
}

function normDefault(value: string | null | undefined): string {
  const trimmed = (value ?? '').trim()
  return trimmed.toLowerCase() === 'null' ? '' : trimmed
}

function splitCsv(raw: string): string[] {
  return raw
    .split(',')
    .map(s => s.trim())
    .filter(Boolean)
}

function parseFkRef(ref: string): { refSchema: string; refTable: string; refColumn: string } {
  const parts = ref.split('.').map(s => s.trim()).filter(Boolean)
  if (parts.length >= 3) {
    return { refSchema: parts[0], refTable: parts[1], refColumn: parts.slice(2).join('.') }
  }
  if (parts.length === 2) {
    return { refSchema: '', refTable: parts[0], refColumn: parts[1] }
  }
  return { refSchema: '', refTable: ref.trim(), refColumn: '' }
}

function toOptionsDraft(comment: string, opts?: StructTableOptions | null): TableOptionsDraft {
  const params = opts?.storageParameters ?? []
  const withoutRowid = params.some(p => p.trim().toUpperCase() === 'WITHOUT ROWID')
  const strict = params.some(p => p.trim().toUpperCase() === 'STRICT')
  const otherParams = params.filter(p => {
    const up = p.trim().toUpperCase()
    return up !== 'WITHOUT ROWID' && up !== 'STRICT'
  })
  return {
    comment: comment ?? '',
    engine: opts?.engine ?? '',
    charset: opts?.charset ?? '',
    collation: opts?.collation ?? '',
    tablespace: opts?.tablespace ?? '',
    autoIncrement: opts?.autoIncrement ?? '',
    storageParameters: otherParams.join(', '),
    withoutRowid,
    strict,
  }
}

function columnFromStruct(c: StructColumn, idx: number): DraftColumnRow {
  const original = {
    name: c.name,
    type: c.type,
    nullable: c.nullable,
    default: normDefault(c.default),
    primaryKey: c.key === 'PK',
    comment: c.comment ?? '',
  }
  return {
    id: `col-orig-${idx}-${c.name}`,
    status: 'orig',
    originalName: c.name,
    original,
    name: original.name,
    type: original.type,
    nullable: original.nullable,
    default: original.default,
    key: c.key,
    primaryKey: original.primaryKey,
    comment: original.comment,
  }
}

function indexFromStruct(ix: StructIndex, idx: number): DraftIndexRow {
  return {
    id: `idx-orig-${idx}-${ix.name}`,
    status: 'orig',
    name: ix.name,
    columns: ix.cols,
    unique: ix.unique,
    method: ix.method,
    predicate: ix.predicate ?? '',
  }
}

function fkFromStruct(fk: StructFk, idx: number): DraftFkRow {
  const parsed = parseFkRef(fk.ref)
  return {
    id: `fk-orig-${idx}-${fk.name ?? fk.col}`,
    status: 'orig',
    name: fk.name ?? '',
    column: fk.col,
    refSchema: parsed.refSchema,
    refTable: parsed.refTable,
    refColumn: parsed.refColumn,
    refDisplay: fk.ref,
    onDelete: fk.onDelete || 'NO ACTION',
    onUpdate: fk.onUpdate || 'NO ACTION',
  }
}

function constraintFromStruct(c: StructConstraint, idx: number): DraftConstraintRow {
  return {
    id: `con-orig-${idx}-${c.name}`,
    status: 'orig',
    name: c.name,
    kind: c.kind,
    expression: c.expression ?? '',
    columns: (c.columns ?? []).join(', '),
    enforced: c.enforced,
  }
}

function triggerFromStruct(tr: StructTrigger, idx: number): DraftTriggerRow {
  return {
    id: `trg-orig-${idx}-${tr.name}`,
    status: 'orig',
    name: tr.name,
    timing: tr.timing ?? '',
    event: tr.event ?? '',
    bodySql: '',
  }
}

function partitionFromStruct(p: StructPartition, idx: number): DraftPartitionRow {
  return {
    id: `part-orig-${idx}-${p.name}`,
    status: 'orig',
    name: p.name,
    strategy: p.strategy ?? '',
    expression: p.expression ?? '',
    rowsEstimate: p.rowsEstimate,
    sizeBytes: p.sizeBytes,
  }
}

function isColumnModified(col: DraftColumnRow): boolean {
  if (!col.original) return true
  return (
    col.name.trim() !== col.original.name.trim()
    || col.type.trim() !== col.original.type.trim()
    || col.nullable !== col.original.nullable
    || normDefault(col.default) !== normDefault(col.original.default)
    || col.primaryKey !== col.original.primaryKey
    || col.comment.trim() !== col.original.comment.trim()
  )
}

function hasOptionsChanged(a: TableOptionsDraft, b: TableOptionsDraft): boolean {
  return (
    a.comment.trim() !== b.comment.trim()
    || a.engine.trim() !== b.engine.trim()
    || a.charset.trim() !== b.charset.trim()
    || a.collation.trim() !== b.collation.trim()
    || a.tablespace.trim() !== b.tablespace.trim()
    || a.autoIncrement.trim() !== b.autoIncrement.trim()
    || a.storageParameters.trim() !== b.storageParameters.trim()
    || a.withoutRowid !== b.withoutRowid
    || a.strict !== b.strict
  )
}

function hasColumnReordering(state: StructureDraftState): boolean {
  const survivingOrigNames = state.columns
    .filter(c => c.status !== 'added' && c.status !== 'deleted' && c.originalName)
    .map(c => c.originalName!)
  const expectedOrder = state.originalColumnOrder.filter(name => survivingOrigNames.includes(name))
  if (survivingOrigNames.length !== expectedOrder.length) return false
  for (let i = 0; i < survivingOrigNames.length; i++) {
    if (survivingOrigNames[i] !== expectedOrder[i]) return true
  }
  return false
}

export function createStructureDraft(st: TableStructure): StructureDraftState {
  const originalOptions = toOptionsDraft(st.comment ?? '', st.options)
  const columns = (st.columns ?? []).map(columnFromStruct)
  return {
    columns,
    originalColumnOrder: columns.map(c => c.originalName ?? c.name),
    indexes: (st.indexes ?? []).map(indexFromStruct),
    fks: (st.fks ?? []).map(fkFromStruct),
    constraints: (st.constraints ?? []).map(constraintFromStruct),
    triggers: (st.triggers ?? []).map(triggerFromStruct),
    partitions: (st.partitions ?? []).map(partitionFromStruct),
    originalOptions,
    options: { ...originalOptions },
  }
}

export function addDraftColumn(
  state: StructureDraftState,
  partial?: Partial<Pick<DraftColumnRow, 'name' | 'type' | 'nullable' | 'default' | 'primaryKey' | 'comment'>>,
): StructureDraftState {
  const pk = partial?.primaryKey ?? false
  const row: DraftColumnRow = {
    id: nextDraftId('col-add'),
    status: 'added',
    name: partial?.name ?? '',
    type: partial?.type ?? 'text',
    nullable: pk ? false : (partial?.nullable ?? true),
    default: partial?.default ?? '',
    key: pk ? 'PK' : '',
    primaryKey: pk,
    comment: partial?.comment ?? '',
  }
  return { ...state, columns: [...state.columns, row] }
}

export function updateDraftColumn(
  state: StructureDraftState,
  id: string,
  patch: Partial<Pick<DraftColumnRow, 'name' | 'type' | 'nullable' | 'default' | 'primaryKey' | 'comment'>>,
): StructureDraftState {
  return {
    ...state,
    columns: state.columns.map(col => {
      if (col.id !== id) return col
      const nextPk = patch.primaryKey !== undefined ? patch.primaryKey : col.primaryKey
      const nextNullable = patch.primaryKey === true
        ? false
        : (patch.nullable !== undefined ? patch.nullable : col.nullable)
      const nextKey: DraftColumnRow['key'] = nextPk
        ? 'PK'
        : (col.key === 'PK' ? '' : col.key)
      const updated: DraftColumnRow = {
        ...col,
        ...patch,
        primaryKey: nextPk,
        nullable: nextNullable,
        key: nextKey,
      }
      if (updated.status === 'added' || updated.status === 'deleted') {
        return updated
      }
      return {
        ...updated,
        status: isColumnModified(updated) ? 'modified' : 'orig',
      }
    }),
  }
}

export function moveDraftColumn(
  state: StructureDraftState,
  id: string,
  dir: -1 | 1,
): StructureDraftState {
  const idx = state.columns.findIndex(c => c.id === id)
  if (idx < 0) return state
  const target = idx + dir
  if (target < 0 || target >= state.columns.length) return state
  const next = [...state.columns]
  const [moved] = next.splice(idx, 1)
  next.splice(target, 0, moved)
  return { ...state, columns: next }
}

export function toggleDeleteDraftColumn(
  state: StructureDraftState,
  id: string,
): StructureDraftState {
  const target = state.columns.find(c => c.id === id)
  if (!target) return state
  if (target.status === 'added') {
    return { ...state, columns: state.columns.filter(c => c.id !== id) }
  }
  return {
    ...state,
    columns: state.columns.map(col => {
      if (col.id !== id) return col
      if (col.status === 'deleted') {
        return { ...col, status: isColumnModified(col) ? 'modified' : 'orig' }
      }
      return { ...col, status: 'deleted' }
    }),
  }
}

export function revertDraftColumn(
  state: StructureDraftState,
  id: string,
): StructureDraftState {
  const target = state.columns.find(c => c.id === id)
  if (!target) return state
  if (target.status === 'added' || !target.original) {
    return { ...state, columns: state.columns.filter(c => c.id !== id) }
  }
  const orig = target.original
  return {
    ...state,
    columns: state.columns.map(col => (col.id === id ? {
      ...col,
      status: 'orig',
      name: orig.name,
      type: orig.type,
      nullable: orig.nullable,
      default: orig.default,
      primaryKey: orig.primaryKey,
      key: orig.primaryKey ? 'PK' : (col.key === 'PK' ? '' : col.key),
      comment: orig.comment,
    } : col)),
  }
}

export function addDraftIndex(
  state: StructureDraftState,
  input: { name: string; columns: string; unique?: boolean; method?: string; predicate?: string },
): StructureDraftState {
  const row: DraftIndexRow = {
    id: nextDraftId('idx-add'),
    status: 'added',
    name: input.name.trim(),
    columns: input.columns.trim(),
    unique: !!input.unique,
    method: (input.method ?? 'btree').trim() || 'btree',
    predicate: (input.predicate ?? '').trim(),
  }
  return { ...state, indexes: [...state.indexes, row] }
}

export function toggleDeleteDraftIndex(state: StructureDraftState, id: string): StructureDraftState {
  const row = state.indexes.find(x => x.id === id)
  if (!row) return state
  if (row.status === 'added') {
    return { ...state, indexes: state.indexes.filter(x => x.id !== id) }
  }
  return {
    ...state,
    indexes: state.indexes.map(x => (x.id === id ? { ...x, status: x.status === 'deleted' ? 'orig' : 'deleted' } : x)),
  }
}

export function revertDraftIndex(state: StructureDraftState, id: string): StructureDraftState {
  return toggleDeleteDraftIndex(state, id)
}

export function addDraftFk(
  state: StructureDraftState,
  input: {
    name?: string
    column: string
    refSchema?: string
    refTable: string
    refColumn: string
    onDelete?: string
    onUpdate?: string
  },
): StructureDraftState {
  const refSchema = (input.refSchema ?? '').trim()
  const refTable = input.refTable.trim()
  const refColumn = input.refColumn.trim()
  const refDisplay = [refSchema, refTable, refColumn].filter(Boolean).join('.')
  const row: DraftFkRow = {
    id: nextDraftId('fk-add'),
    status: 'added',
    name: (input.name ?? '').trim(),
    column: input.column.trim(),
    refSchema,
    refTable,
    refColumn,
    refDisplay,
    onDelete: (input.onDelete ?? 'RESTRICT').trim() || 'NO ACTION',
    onUpdate: (input.onUpdate ?? 'NO ACTION').trim() || 'NO ACTION',
  }
  return { ...state, fks: [...state.fks, row] }
}

export function toggleDeleteDraftFk(state: StructureDraftState, id: string): StructureDraftState {
  const row = state.fks.find(x => x.id === id)
  if (!row) return state
  if (row.status === 'added') {
    return { ...state, fks: state.fks.filter(x => x.id !== id) }
  }
  return {
    ...state,
    fks: state.fks.map(x => (x.id === id ? { ...x, status: x.status === 'deleted' ? 'orig' : 'deleted' } : x)),
  }
}

export function revertDraftFk(state: StructureDraftState, id: string): StructureDraftState {
  return toggleDeleteDraftFk(state, id)
}

export function addDraftConstraint(
  state: StructureDraftState,
  input: { name?: string; kind: string; expression: string; columns?: string },
): StructureDraftState {
  const row: DraftConstraintRow = {
    id: nextDraftId('con-add'),
    status: 'added',
    name: (input.name ?? '').trim(),
    kind: input.kind.trim().toUpperCase() || 'CHECK',
    expression: input.expression.trim(),
    columns: (input.columns ?? '').trim(),
    enforced: true,
  }
  return { ...state, constraints: [...state.constraints, row] }
}

export function toggleDeleteDraftConstraint(state: StructureDraftState, id: string): StructureDraftState {
  const row = state.constraints.find(x => x.id === id)
  if (!row) return state
  if (row.status === 'added') {
    return { ...state, constraints: state.constraints.filter(x => x.id !== id) }
  }
  return {
    ...state,
    constraints: state.constraints.map(x => (x.id === id ? { ...x, status: x.status === 'deleted' ? 'orig' : 'deleted' } : x)),
  }
}

export function revertDraftConstraint(state: StructureDraftState, id: string): StructureDraftState {
  return toggleDeleteDraftConstraint(state, id)
}

export function addDraftTrigger(
  state: StructureDraftState,
  input: { name: string; timing?: string; event?: string; bodySql: string },
): StructureDraftState {
  const row: DraftTriggerRow = {
    id: nextDraftId('trg-add'),
    status: 'added',
    name: input.name.trim(),
    timing: (input.timing ?? 'AFTER').trim().toUpperCase(),
    event: (input.event ?? 'INSERT').trim().toUpperCase(),
    bodySql: input.bodySql.trim(),
  }
  return { ...state, triggers: [...state.triggers, row] }
}

export function toggleDeleteDraftTrigger(state: StructureDraftState, id: string): StructureDraftState {
  const row = state.triggers.find(x => x.id === id)
  if (!row) return state
  if (row.status === 'added') {
    return { ...state, triggers: state.triggers.filter(x => x.id !== id) }
  }
  return {
    ...state,
    triggers: state.triggers.map(x => (x.id === id ? { ...x, status: x.status === 'deleted' ? 'orig' : 'deleted' } : x)),
  }
}

export function revertDraftTrigger(state: StructureDraftState, id: string): StructureDraftState {
  return toggleDeleteDraftTrigger(state, id)
}

export function addDraftPartition(
  state: StructureDraftState,
  input: { name: string; strategy?: string; expression: string },
): StructureDraftState {
  const row: DraftPartitionRow = {
    id: nextDraftId('part-add'),
    status: 'added',
    name: input.name.trim(),
    strategy: (input.strategy ?? 'RANGE').trim().toUpperCase(),
    expression: input.expression.trim(),
  }
  return { ...state, partitions: [...state.partitions, row] }
}

export function toggleDeleteDraftPartition(state: StructureDraftState, id: string): StructureDraftState {
  const row = state.partitions.find(x => x.id === id)
  if (!row) return state
  if (row.status === 'added') {
    return { ...state, partitions: state.partitions.filter(x => x.id !== id) }
  }
  return {
    ...state,
    partitions: state.partitions.map(x => (x.id === id ? { ...x, status: x.status === 'deleted' ? 'orig' : 'deleted' } : x)),
  }
}

export function revertDraftPartition(state: StructureDraftState, id: string): StructureDraftState {
  return toggleDeleteDraftPartition(state, id)
}

export function updateTableOptionsDraft(
  state: StructureDraftState,
  patch: Partial<TableOptionsDraft>,
): StructureDraftState {
  return {
    ...state,
    options: { ...state.options, ...patch },
  }
}

export function resetTableOptionsDraft(state: StructureDraftState): StructureDraftState {
  return {
    ...state,
    options: { ...state.originalOptions },
  }
}

export function summarizeStructureDraft(state: StructureDraftState): StructureDraftSummary {
  const columnsAdded = state.columns.filter(c => c.status === 'added').length
  const columnsModified = state.columns.filter(c => c.status === 'modified').length
  const columnsDeleted = state.columns.filter(c => c.status === 'deleted').length
  const columnsReordered = hasColumnReordering(state)
  const indexesChanged = state.indexes.filter(x => x.status !== 'orig').length
  const fksChanged = state.fks.filter(x => x.status !== 'orig').length
  const constraintsChanged = state.constraints.filter(x => x.status !== 'orig').length
  const triggersChanged = state.triggers.filter(x => x.status !== 'orig').length
  const partitionsChanged = state.partitions.filter(x => x.status !== 'orig').length
  const optionsChanged = hasOptionsChanged(state.originalOptions, state.options)

  const totalChanges =
    columnsAdded
    + columnsModified
    + columnsDeleted
    + (columnsReordered ? 1 : 0)
    + indexesChanged
    + fksChanged
    + constraintsChanged
    + triggersChanged
    + partitionsChanged
    + (optionsChanged ? 1 : 0)

  // Mirror backend `sqlite_plan_requires_rebuild` rules for immediate UI feedback.
  const hasNonRenameColMod = state.columns.some(c => {
    if (c.status !== 'modified' || !c.original) return false
    return (
      c.type.trim() !== c.original.type.trim()
      || c.nullable !== c.original.nullable
      || normDefault(c.default) !== normDefault(c.original.default)
      || c.primaryKey !== c.original.primaryKey
    )
  })
  const hasStrictAddCol = state.columns.some(
    c => c.status === 'added' && (c.primaryKey || (!c.nullable && !normDefault(c.default))),
  )
  const hasSqliteOptionChange =
    state.options.withoutRowid !== state.originalOptions.withoutRowid
    || state.options.strict !== state.originalOptions.strict

  const requiresSqliteRebuild =
    columnsReordered
    || hasNonRenameColMod
    || hasStrictAddCol
    || fksChanged > 0
    || constraintsChanged > 0
    || hasSqliteOptionChange

  return {
    totalChanges,
    columnsAdded,
    columnsModified,
    columnsDeleted,
    columnsReordered,
    indexesChanged,
    fksChanged,
    constraintsChanged,
    triggersChanged,
    partitionsChanged,
    optionsChanged,
    hasChanges: totalChanges > 0,
    requiresSqliteRebuild,
  }
}

export function buildTableStructureChangePlan(
  state: StructureDraftState,
  opts?: { forceRebuild?: boolean },
): TableStructureChangePlan {
  const addColumns: BackendCreateColumnSpec[] = state.columns
    .filter(c => c.status === 'added' && c.name.trim() && c.type.trim())
    .map(c => ({
      name: c.name.trim(),
      dataType: c.type.trim(),
      nullable: c.nullable,
      ...(normDefault(c.default) ? { default: normDefault(c.default) } : {}),
      primaryKey: c.primaryKey,
      ...(c.comment.trim() ? { comment: c.comment.trim() } : {}),
    }))

  const modifyColumns: BackendModifyColumnSpec[] = state.columns
    .filter(c => c.status === 'modified' && c.original && c.originalName)
    .map(c => {
      const orig = c.original!
      const spec: BackendModifyColumnSpec = { originalName: c.originalName! }
      if (c.name.trim() !== orig.name.trim()) spec.newName = c.name.trim()
      if (c.type.trim() !== orig.type.trim()) spec.dataType = c.type.trim()
      if (c.nullable !== orig.nullable) spec.nullable = c.nullable
      const nextDef = normDefault(c.default)
      const origDef = normDefault(orig.default)
      if (nextDef !== origDef) {
        if (nextDef) spec.default = nextDef
        else spec.dropDefault = true
      }
      if (c.comment.trim() !== orig.comment.trim()) {
        if (c.comment.trim()) spec.comment = c.comment.trim()
        else spec.clearComment = true
      }
      if (c.primaryKey !== orig.primaryKey) spec.primaryKey = c.primaryKey
      return spec
    })

  const dropColumns = state.columns
    .filter(c => c.status === 'deleted' && c.originalName)
    .map(c => c.originalName!)

  const reordered = hasColumnReordering(state)
  const reorderColumns = reordered
    ? state.columns
        .filter(c => c.status !== 'deleted' && c.name.trim())
        .map(c => c.name.trim())
    : undefined

  const addIndexes: BackendIndexSpec[] = state.indexes
    .filter(ix => ix.status === 'added' && ix.name.trim() && splitCsv(ix.columns).length > 0)
    .map(ix => ({
      name: ix.name.trim(),
      columns: splitCsv(ix.columns),
      unique: ix.unique,
      ...(ix.method.trim() ? { method: ix.method.trim() } : {}),
      ...(ix.predicate.trim() ? { predicate: ix.predicate.trim() } : {}),
    }))

  const dropIndexes = state.indexes
    .filter(ix => ix.status === 'deleted' && ix.name.trim())
    .map(ix => ix.name.trim())

  const addFks: BackendForeignKeySpec[] = state.fks
    .filter(fk => fk.status === 'added' && splitCsv(fk.column).length > 0 && fk.refTable.trim())
    .map(fk => ({
      ...(fk.name.trim() ? { name: fk.name.trim() } : {}),
      columns: splitCsv(fk.column),
      ...(fk.refSchema.trim() ? { refSchema: fk.refSchema.trim() } : {}),
      refTable: fk.refTable.trim(),
      refColumns: splitCsv(fk.refColumn),
      ...(fk.onDelete.trim() ? { onDelete: fk.onDelete.trim() } : {}),
      ...(fk.onUpdate.trim() ? { onUpdate: fk.onUpdate.trim() } : {}),
    }))

  const dropFks = state.fks
    .filter(fk => fk.status === 'deleted')
    .map(fk => (fk.name.trim() || fk.column.trim()))
    .filter(Boolean)

  const addConstraints: BackendConstraintSpec[] = state.constraints
    .filter(c => c.status === 'added' && (c.expression.trim() || splitCsv(c.columns).length > 0))
    .map(c => ({
      ...(c.name.trim() ? { name: c.name.trim() } : {}),
      kind: c.kind.trim().toUpperCase() || 'CHECK',
      ...(c.expression.trim() ? { expression: c.expression.trim() } : {}),
      ...(splitCsv(c.columns).length > 0 ? { columns: splitCsv(c.columns) } : {}),
    }))

  const dropConstraints = state.constraints
    .filter(c => c.status === 'deleted' && c.name.trim())
    .map(c => c.name.trim())

  const addTriggers: BackendTriggerSpec[] = state.triggers
    .filter(tr => tr.status === 'added' && tr.name.trim() && tr.bodySql.trim())
    .map(tr => ({
      name: tr.name.trim(),
      ...(tr.timing.trim() ? { timing: tr.timing.trim() } : {}),
      ...(tr.event.trim() ? { event: tr.event.trim() } : {}),
      bodySql: tr.bodySql.trim(),
    }))

  const dropTriggers = state.triggers
    .filter(tr => tr.status === 'deleted' && tr.name.trim())
    .map(tr => tr.name.trim())

  const addPartitions: BackendPartitionItemSpec[] = state.partitions
    .filter(p => p.status === 'added' && p.name.trim() && p.expression.trim())
    .map(p => ({
      name: p.name.trim(),
      bound: p.expression.trim(),
    }))

  const dropPartitions = state.partitions
    .filter(p => p.status === 'deleted' && p.name.trim())
    .map(p => p.name.trim())

  let tableOptionsPatch: BackendTableOptionsPatch | null = null
  if (hasOptionsChanged(state.originalOptions, state.options)) {
    const patch: BackendTableOptionsPatch = {}
    if (state.options.comment.trim() !== state.originalOptions.comment.trim()) {
      if (state.options.comment.trim()) patch.comment = state.options.comment.trim()
      else patch.clearComment = true
    }
    if (state.options.engine.trim() !== state.originalOptions.engine.trim()) {
      patch.engine = state.options.engine.trim()
    }
    if (state.options.charset.trim() !== state.originalOptions.charset.trim()) {
      patch.charset = state.options.charset.trim()
    }
    if (state.options.collation.trim() !== state.originalOptions.collation.trim()) {
      patch.collation = state.options.collation.trim()
    }
    if (state.options.tablespace.trim() !== state.originalOptions.tablespace.trim()) {
      patch.tablespace = state.options.tablespace.trim()
    }
    if (state.options.autoIncrement.trim() !== state.originalOptions.autoIncrement.trim()) {
      patch.autoIncrement = state.options.autoIncrement.trim()
    }
    if (state.options.storageParameters.trim() !== state.originalOptions.storageParameters.trim()) {
      patch.storageParameters = splitCsv(state.options.storageParameters)
    }
    if (state.options.withoutRowid !== state.originalOptions.withoutRowid) {
      patch.withoutRowid = state.options.withoutRowid
    }
    if (state.options.strict !== state.originalOptions.strict) {
      patch.strict = state.options.strict
    }
    tableOptionsPatch = patch
  }

  return {
    addColumns,
    modifyColumns,
    dropColumns,
    ...(reorderColumns ? { reorderColumns } : {}),
    addIndexes,
    dropIndexes,
    addFks,
    dropFks,
    addConstraints,
    dropConstraints,
    ...(addTriggers.length > 0 ? { addTriggers } : {}),
    ...(dropTriggers.length > 0 ? { dropTriggers } : {}),
    ...(addPartitions.length > 0 ? { addPartitions } : {}),
    ...(dropPartitions.length > 0 ? { dropPartitions } : {}),
    ...(tableOptionsPatch ? { tableOptionsPatch } : {}),
    ...(opts?.forceRebuild ? { forceRebuild: true } : {}),
  }
}
