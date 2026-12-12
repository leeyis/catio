import { describe, it, expect, vi, beforeAll, beforeEach } from 'vitest'
import { render, screen, fireEvent, waitFor } from '@testing-library/react'
import { LanguageProvider } from '../../state/LanguageContext'
import i18n from '../../i18n'
import { WriteGuardProvider } from './WriteUnlockModal'
import { MultiDbExecuteDialog } from './MultiDbExecuteDialog'

const mocks = vi.hoisted(() => ({
  openQuerySession: vi.fn(),
  closeQuerySession: vi.fn(),
  querySessionTransaction: vi.fn(),
  runQuery: vi.fn(),
  unlockWrites: vi.fn(),
}))

vi.mock('../../services/db', async original => ({
  ...await original<typeof import('../../services/db')>(),
  openQuerySession: (...a: unknown[]) => mocks.openQuerySession(...a),
  closeQuerySession: (...a: unknown[]) => mocks.closeQuerySession(...a),
  querySessionTransaction: (...a: unknown[]) => mocks.querySessionTransaction(...a),
  runQuery: (...a: unknown[]) => mocks.runQuery(...a),
  unlockWrites: (...a: unknown[]) => mocks.unlockWrites(...a),
  dbErrMsg: (e: unknown) =>
    e instanceof Error
      ? e.message
      : typeof e === 'object' && e !== null && 'message' in e
        ? String((e as { message?: unknown }).message)
        : String(e),
}))

describe('MultiDbExecuteDialog (P1-4 & P1-9)', () => {
  beforeAll(async () => {
    await i18n.changeLanguage('en')
  })

  beforeEach(() => {
    vi.clearAllMocks()
    mocks.openQuerySession.mockResolvedValue({
      id: 'qs-multi-1',
      transactionState: 'idle',
      busy: false,
      canCancel: true,
      supportsTransactions: true,
      leaseSeconds: 300,
    })
    mocks.closeQuerySession.mockResolvedValue(undefined)
    mocks.querySessionTransaction.mockResolvedValue({
      id: 'qs-multi-1',
      transactionState: 'active',
      busy: false,
      canCancel: true,
      supportsTransactions: true,
      leaseSeconds: 300,
    })
    mocks.runQuery.mockResolvedValue({
      columns: [],
      rows: [],
      rowsAffected: 1,
      durationMs: 5,
    })
    mocks.unlockWrites.mockResolvedValue({
      connId: 'c1',
      readOnly: true,
      isProduction: true,
      unlocked: true,
      remainingSecs: 900,
      expiresAtUnixMs: Date.now() + 900_000,
      reason: null,
      auditId: 'u-multi',
    })
  })

  it('closes pending manual transaction sessions on unmount via outcomesRef (P1-9)', async () => {
    const { unmount } = render(
      <LanguageProvider>
        <WriteGuardProvider>
          <MultiDbExecuteDialog
            sql="UPDATE orders SET status = 'paid' WHERE id = 1"
            currentConnId="c1"
            currentConnName="orders-pg"
            currentEngine="postgres"
            onClose={vi.fn()}
          />
        </WriteGuardProvider>
      </LanguageProvider>,
    )

    // Enable manual transaction checkbox
    fireEvent.click(screen.getByLabelText(/Manual transaction/i))
    // Click Execute on 1 DB
    fireEvent.click(screen.getByTestId('multidb-run-btn'))

    await waitFor(() => expect(mocks.runQuery).toHaveBeenCalledTimes(1))
    expect(mocks.openQuerySession).toHaveBeenCalledWith('c1')
    expect(mocks.querySessionTransaction).toHaveBeenCalledWith('c1', 'qs-multi-1', 'begin')
    expect(await screen.findByRole('button', { name: 'COMMIT' })).toBeInTheDocument()

    // Unmount without clicking COMMIT/ROLLBACK -> must close the pending manual tx session!
    unmount()
    await waitFor(() => expect(mocks.closeQuerySession).toHaveBeenCalledWith('c1', 'qs-multi-1'))
  })

  it('closes opened query session if BEGIN fails without leaking (P1-4)', async () => {
    mocks.querySessionTransaction.mockRejectedValueOnce(new Error('begin failed'))

    render(
      <LanguageProvider>
        <WriteGuardProvider>
          <MultiDbExecuteDialog
            sql="UPDATE orders SET status = 'paid' WHERE id = 1"
            currentConnId="c1"
            currentConnName="orders-pg"
            currentEngine="postgres"
            onClose={vi.fn()}
          />
        </WriteGuardProvider>
      </LanguageProvider>,
    )

    fireEvent.click(screen.getByLabelText(/Manual transaction/i))
    fireEvent.click(screen.getByTestId('multidb-run-btn'))

    expect(await screen.findByText(/begin failed/i)).toBeInTheDocument()
    expect(mocks.closeQuerySession).toHaveBeenCalledWith('c1', 'qs-multi-1')
    expect(mocks.runQuery).not.toHaveBeenCalled()
  })

  it('rethrows ReadOnlyBlocked to useWriteGuard instead of swallowing as error, unlocking and retrying (P1-4)', async () => {
    mocks.runQuery
      .mockRejectedValueOnce({ kind: 'ReadOnlyBlocked', message: 'connection is read-only' })
      .mockResolvedValueOnce({ columns: [], rows: [], rowsAffected: 1, durationMs: 4 })

    render(
      <LanguageProvider>
        <WriteGuardProvider>
          <MultiDbExecuteDialog
            sql="UPDATE orders SET status = 'paid' WHERE id = 1"
            currentConnId="c1"
            currentConnName="orders-pg"
            currentEngine="postgres"
            onClose={vi.fn()}
          />
        </WriteGuardProvider>
      </LanguageProvider>,
    )

    fireEvent.click(screen.getByTestId('multidb-run-btn'))
    expect(await screen.findByTestId('modal-unlock')).toBeInTheDocument()

    fireEvent.click(screen.getByTestId('unlock-confirm-btn'))
    await waitFor(() => expect(mocks.runQuery).toHaveBeenCalledTimes(2))
    expect(mocks.unlockWrites).toHaveBeenCalledTimes(1)
  })
})
