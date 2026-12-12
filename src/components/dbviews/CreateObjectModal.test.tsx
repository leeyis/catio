import { describe, it, expect, vi, beforeAll, beforeEach } from 'vitest'
import { render, screen, fireEvent, waitFor } from '@testing-library/react'
import { LanguageProvider } from '../../state/LanguageContext'
import i18n from '../../i18n'
import { CreateObjectModal } from './CreateObjectModal'

const applyCreateTable = vi.fn()
vi.mock('../../services/db', () => ({
  applyCreateTable: (...a: unknown[]) => applyCreateTable(...a),
  dbErrMsg: (e: unknown) => (e instanceof Error ? e.message : String(e)),
}))

const wrap = (ui: React.ReactNode) => render(<LanguageProvider>{ui}</LanguageProvider>)

describe('CreateObjectModal (WU-10 visual regular & partitioned table)', () => {
  beforeAll(async () => { await i18n.changeLanguage('en') })
  beforeEach(() => { applyCreateTable.mockReset() })

  it('builds a PostgreSQL RANGE partitioned table with child partitions, CHECK constraint and index', () => {
    const onCreate = vi.fn()
    wrap(
      <CreateObjectModal
        kind="table"
        schema="public"
        engine="postgres"
        onClose={vi.fn()}
        onCreate={onCreate}
      />,
    )

    fireEvent.change(screen.getByTestId('create-table-name'), { target: { value: 'events' } })
    fireEvent.click(screen.getByTestId('create-if-not-exists'))

    // Switch to RANGE partitioned table
    fireEvent.change(screen.getByTestId('create-partition-strategy'), { target: { value: 'RANGE' } })
    fireEvent.change(screen.getByTestId('create-partition-key'), { target: { value: 'created_at' } })
    fireEvent.click(screen.getByTestId('create-add-partition'))

    // Add second column `created_at`
    fireEvent.click(screen.getByRole('button', { name: 'Add column' }))
    const nameInputs = screen.getAllByPlaceholderText('Column')
    const typeInputs = screen.getAllByPlaceholderText('text')
    fireEvent.change(nameInputs[1], { target: { value: 'created_at' } })
    fireEvent.change(typeInputs[1], { target: { value: 'timestamptz' } })

    // Open advanced options and add a CHECK constraint
    fireEvent.click(screen.getByTestId('create-table-advanced-toggle'))
    fireEvent.click(screen.getByRole('button', { name: 'Add constraint' }))
    fireEvent.change(screen.getByPlaceholderText('amount >= 0'), { target: { value: 'id > 0' } })

    const preview = screen.getByTestId('create-table-sql-preview').textContent ?? ''
    expect(preview).toContain('CREATE TABLE IF NOT EXISTS "public"."events"')
    expect(preview).toContain('PARTITION BY RANGE (created_at)')
    expect(preview).toContain('PARTITION OF "public"."events"')
    expect(preview).toContain('CHECK (id > 0)')

    fireEvent.click(screen.getByTestId('create-object-submit'))
    expect(onCreate).toHaveBeenCalledTimes(1)
    expect(onCreate.mock.calls[0][0]).toContain('PARTITION BY RANGE (created_at)')
  })

  it('disables declarative partitioning on SQLite and supports STRICT + WITHOUT ROWID options', () => {
    const onCreate = vi.fn()
    wrap(
      <CreateObjectModal
        kind="table"
        schema="main"
        engine="sqlite"
        onClose={vi.fn()}
        onCreate={onCreate}
      />,
    )

    expect(screen.getByTestId('create-partition-strategy')).toBeDisabled()
    expect(screen.getByTestId('create-partition-unsupported')).toBeInTheDocument()

    fireEvent.change(screen.getByTestId('create-table-name'), { target: { value: 'kv_store' } })
    fireEvent.click(screen.getByTestId('create-table-advanced-toggle'))
    fireEvent.click(screen.getByTestId('create-sqlite-without-rowid'))
    fireEvent.click(screen.getByTestId('create-sqlite-strict'))

    const preview = screen.getByTestId('create-table-sql-preview').textContent ?? ''
    expect(preview).toContain('CREATE TABLE "kv_store"')
    expect(preview).toContain('WITHOUT ROWID, STRICT')
  })

  it('routes through backend applyCreateTable and useWriteGuard when connId is supplied', async () => {
    applyCreateTable.mockResolvedValue({
      statementsExecuted: 1,
      totalStatements: 1,
      usedRebuild: false,
      transactionalDdl: true,
      warnings: [],
    })
    const onClose = vi.fn()
    const onCreated = vi.fn()

    wrap(
      <CreateObjectModal
        kind="table"
        schema="public"
        engine="postgres"
        connId="conn-1"
        onClose={onClose}
        onCreate={vi.fn()}
        onCreated={onCreated}
      />,
    )

    fireEvent.change(screen.getByTestId('create-table-name'), { target: { value: 'audit_log' } })
    fireEvent.click(screen.getByTestId('create-object-submit'))

    await waitFor(() =>
      expect(applyCreateTable).toHaveBeenCalledWith(
        'conn-1',
        'public',
        expect.objectContaining({
          tableName: 'audit_log',
          columns: [expect.objectContaining({ name: 'id', primaryKey: true })],
        }),
      ),
    )
    expect(onCreated).toHaveBeenCalledTimes(1)
    expect(onClose).toHaveBeenCalledTimes(1)
  })
})
