import { describe, it, expect } from 'vitest'
import type { TableStructure } from '../../services/types'
import {
  addDraftColumn,
  addDraftConstraint,
  addDraftFk,
  addDraftIndex,
  addDraftPartition,
  addDraftTrigger,
  buildTableStructureChangePlan,
  createStructureDraft,
  moveDraftColumn,
  resetTableOptionsDraft,
  revertDraftColumn,
  summarizeStructureDraft,
  toggleDeleteDraftColumn,
  toggleDeleteDraftIndex,
  updateDraftColumn,
  updateTableOptionsDraft,
} from './structureDraft'

const sampleStructure: TableStructure = {
  comment: 'Primary orders ledger',
  columns: [
    { name: 'id', type: 'bigint', nullable: false, default: null, key: 'PK', extra: '', comment: 'Order ID' },
    { name: 'status', type: 'varchar(32)', nullable: false, default: "'pending'", key: '', extra: '', comment: 'Status' },
    { name: 'amount', type: 'numeric(12,2)', nullable: true, default: '0', key: '', extra: '', comment: '' },
  ],
  indexes: [
    { name: 'idx_orders_status', cols: 'status', unique: false, method: 'btree' },
  ],
  fks: [
    { name: 'fk_orders_user', col: 'id', ref: 'public.users.id', onDelete: 'RESTRICT', onUpdate: 'NO ACTION' },
  ],
  constraints: [
    { name: 'chk_amount_pos', kind: 'CHECK', expression: 'amount >= 0', columns: ['amount'], enforced: true },
  ],
  triggers: [
    { name: 'trg_orders_audit', timing: 'AFTER', event: 'INSERT' },
  ],
  partitions: [
    { name: 'orders_2026_q1', strategy: 'RANGE', expression: "FOR VALUES FROM ('2026-01-01') TO ('2026-04-01')" },
  ],
  options: {
    engine: 'InnoDB',
    charset: 'utf8mb4',
    tablespace: 'pg_default',
    storageParameters: ['fillfactor=80'],
  },
}

describe('structureDraft multi-change state machine', () => {
  it('initializes clean draft with zero pending changes', () => {
    const draft = createStructureDraft(sampleStructure)
    const summary = summarizeStructureDraft(draft)
    expect(summary.hasChanges).toBe(false)
    expect(summary.totalChanges).toBe(0)
    expect(summary.requiresSqliteRebuild).toBe(false)
    expect(draft.columns).toHaveLength(3)
    expect(draft.columns[0].primaryKey).toBe(true)
  })

  it('tracks bidirectional column edits, reverts back to orig when restored, and supports single-row undo', () => {
    let draft = createStructureDraft(sampleStructure)
    const statusId = draft.columns[1].id

    // Modify column type & default
    draft = updateDraftColumn(draft, statusId, { type: 'varchar(64)', default: "'open'" })
    expect(draft.columns[1].status).toBe('modified')
    expect(summarizeStructureDraft(draft).columnsModified).toBe(1)
    expect(summarizeStructureDraft(draft).requiresSqliteRebuild).toBe(true)

    // Restoring exact original values automatically returns status to 'orig'
    draft = updateDraftColumn(draft, statusId, { type: 'varchar(32)', default: "'pending'" })
    expect(draft.columns[1].status).toBe('orig')
    expect(summarizeStructureDraft(draft).hasChanges).toBe(false)

    // Modify again then use single-row undo
    draft = updateDraftColumn(draft, statusId, { name: 'order_status', nullable: true })
    expect(draft.columns[1].status).toBe('modified')
    draft = revertDraftColumn(draft, statusId)
    expect(draft.columns[1].status).toBe('orig')
    expect(draft.columns[1].name).toBe('status')
    expect(draft.columns[1].nullable).toBe(false)
  })

  it('handles adding, reordering, deleting, and reverting columns', () => {
    let draft = createStructureDraft(sampleStructure)
    draft = addDraftColumn(draft, { name: 'updated_by', type: 'varchar(64)', nullable: true })
    expect(draft.columns).toHaveLength(4)
    expect(draft.columns[3].status).toBe('added')

    // Reorder amount before status
    const amountId = draft.columns[2].id
    draft = moveDraftColumn(draft, amountId, -1)
    expect(draft.columns.map(c => c.name)).toEqual(['id', 'amount', 'status', 'updated_by'])
    expect(summarizeStructureDraft(draft).columnsReordered).toBe(true)

    // Delete an existing column -> marked 'deleted'; toggle again -> restored
    draft = toggleDeleteDraftColumn(draft, amountId)
    expect(draft.columns.find(c => c.id === amountId)?.status).toBe('deleted')
    draft = toggleDeleteDraftColumn(draft, amountId)
    expect(draft.columns.find(c => c.id === amountId)?.status).toBe('orig')

    // Delete an added column -> removed completely
    const addedId = draft.columns[3].id
    draft = toggleDeleteDraftColumn(draft, addedId)
    expect(draft.columns).toHaveLength(3)
  })

  it('unifies indexes, FKs, constraints, triggers, partitions, and table options into one TableStructureChangePlan', () => {
    let draft = createStructureDraft(sampleStructure)
    const statusId = draft.columns[1].id
    const amountId = draft.columns[2].id

    draft = addDraftColumn(draft, { name: 'operator', type: 'text', nullable: true, comment: 'Who edited' })
    draft = updateDraftColumn(draft, statusId, { type: 'text', default: '' })
    draft = toggleDeleteDraftColumn(draft, amountId)
    draft = addDraftIndex(draft, { name: 'idx_orders_op', columns: 'operator', unique: false, method: 'btree' })
    draft = toggleDeleteDraftIndex(draft, draft.indexes[0].id)
    draft = addDraftFk(draft, {
      name: 'fk_orders_op',
      column: 'operator',
      refSchema: 'public',
      refTable: 'staff',
      refColumn: 'code',
      onDelete: 'SET NULL',
    })
    draft = addDraftConstraint(draft, { name: 'chk_op_nonempty', kind: 'CHECK', expression: "operator <> ''" })
    draft = addDraftTrigger(draft, {
      name: 'trg_orders_touch',
      timing: 'BEFORE',
      event: 'UPDATE',
      bodySql: 'CREATE TRIGGER trg_orders_touch BEFORE UPDATE ON orders BEGIN SELECT 1; END;',
    })
    draft = addDraftPartition(draft, {
      name: 'orders_2026_q2',
      strategy: 'RANGE',
      expression: "FOR VALUES FROM ('2026-04-01') TO ('2026-07-01')",
    })
    draft = updateTableOptionsDraft(draft, { comment: 'Revised ledger', tablespace: 'fast_ssd' })

    const summary = summarizeStructureDraft(draft)
    expect(summary.hasChanges).toBe(true)
    expect(summary.columnsAdded).toBe(1)
    expect(summary.columnsModified).toBe(1)
    expect(summary.columnsDeleted).toBe(1)
    expect(summary.indexesChanged).toBe(2)
    expect(summary.fksChanged).toBe(1)
    expect(summary.constraintsChanged).toBe(1)
    expect(summary.triggersChanged).toBe(1)
    expect(summary.partitionsChanged).toBe(1)
    expect(summary.optionsChanged).toBe(true)

    const plan = buildTableStructureChangePlan(draft)
    expect(plan.addColumns).toHaveLength(1)
    expect(plan.addColumns[0].name).toBe('operator')
    expect(plan.modifyColumns).toHaveLength(1)
    expect(plan.modifyColumns[0]).toMatchObject({
      originalName: 'status',
      dataType: 'text',
      dropDefault: true,
    })
    expect(plan.dropColumns).toEqual(['amount'])
    expect(plan.addIndexes).toHaveLength(1)
    expect(plan.dropIndexes).toEqual(['idx_orders_status'])
    expect(plan.addFks).toHaveLength(1)
    expect(plan.addConstraints).toHaveLength(1)
    expect(plan.addTriggers).toHaveLength(1)
    expect(plan.addPartitions).toHaveLength(1)
    expect(plan.tableOptionsPatch).toMatchObject({
      comment: 'Revised ledger',
      tablespace: 'fast_ssd',
    })

    // Reset table options clears optionsChanged
    draft = resetTableOptionsDraft(draft)
    expect(summarizeStructureDraft(draft).optionsChanged).toBe(false)
  })
})
