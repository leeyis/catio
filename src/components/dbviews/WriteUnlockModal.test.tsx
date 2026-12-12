import { describe, it, expect, vi, beforeEach, afterEach } from 'vitest'
import { act, render, screen, fireEvent, waitFor } from '@testing-library/react'
import { useState } from 'react'
import '../../i18n'
import { WriteGuardProvider, useWriteGuard } from './WriteUnlockModal'
import * as dbSvc from '../../services/db'

vi.mock('../../services/db', async () => {
  const actual = await vi.importActual<typeof import('../../services/db')>('../../services/db')
  return {
    ...actual,
    unlockWrites: vi.fn(async (connId: string, durationSecs: number, reason?: string) => ({
      connId,
      readOnly: true,
      isProduction: true,
      unlocked: true,
      remainingSecs: durationSecs,
      expiresAtUnixMs: Date.now() + durationSecs * 1000,
      reason: reason ?? null,
      auditId: 'unlock-test-1',
    })),
    lockWrites: vi.fn(async (connId: string) => ({
      connId,
      readOnly: true,
      isProduction: true,
      unlocked: false,
      remainingSecs: 0,
      expiresAtUnixMs: null,
      reason: null,
      auditId: null,
    })),
    getWriteUnlockState: vi.fn(async (connId: string) => ({
      connId,
      readOnly: true,
      isProduction: true,
      unlocked: false,
      remainingSecs: 0,
      expiresAtUnixMs: null,
      reason: null,
      auditId: null,
    })),
  }
})

function Harness({
  risk,
  savePassword = true,
  onExecuted,
}: {
  risk: 'standard' | 'high'
  savePassword?: boolean
  onExecuted: () => void
}) {
  const guard = useWriteGuard()
  const [previewOpen, setPreviewOpen] = useState(true)
  const [status, setStatus] = useState('idle')

  return (
    <div>
      {previewOpen && <div data-testid="underlying-preview">SQL Preview Still Mounted</div>}
      <div data-testid="guard-status">{status}</div>
      <button
        type="button"
        data-testid="trigger-write"
        onClick={async () => {
          const outcome = await guard.runGuarded(
            {
              connId: 'conn-prod-1',
              connName: 'prod-orders-pg',
              actionLabel: risk === 'high' ? 'DROP TABLE orders' : 'UPDATE orders SET status = paid',
              risk,
              readOnly: true,
              savePassword,
            },
            async () => {
              onExecuted()
              return 'ok'
            },
          )
          if (outcome.executed) setStatus('executed')
          else if (outcome.requiresReconfirm) setStatus('reconfirm-required')
          else setStatus('cancelled')
        }}
      >
        Run Write
      </button>
      <button type="button" onClick={() => setPreviewOpen(false)}>Close Preview</button>
    </div>
  )
}

describe('WriteUnlockModal & useWriteGuard', () => {
  beforeEach(() => {
    vi.clearAllMocks()
  })

  afterEach(() => {
    vi.useRealTimers()
  })

  it('opens top-layer unlock modal without unmounting underlying preview and auto-resumes standard risk write', async () => {
    const executed = vi.fn()
    render(
      <WriteGuardProvider>
        <Harness risk="standard" onExecuted={executed} />
      </WriteGuardProvider>,
    )

    fireEvent.click(screen.getByTestId('trigger-write'))
    const modal = await screen.findByTestId('modal-unlock')
    expect(modal).toBeTruthy()
    expect(Number(modal.style.zIndex)).toBeGreaterThanOrEqual(120)
    // Underlying preview stays mounted while unlock modal is open
    expect(screen.getByTestId('underlying-preview')).toBeTruthy()
    expect(executed).not.toHaveBeenCalled()

    fireEvent.change(screen.getByTestId('unlock-reason-input'), { target: { value: 'fix order amount' } })
    fireEvent.click(screen.getByTestId('unlock-confirm-btn'))

    await waitFor(() => expect(executed).toHaveBeenCalledTimes(1))
    expect(screen.getByTestId('guard-status').textContent).toBe('executed')
    expect(screen.getByTestId('underlying-preview')).toBeTruthy()
  })

  it('requires explicit second confirmation after unlock for high-risk writes (never auto-runs)', async () => {
    const executed = vi.fn()
    render(
      <WriteGuardProvider>
        <Harness risk="high" onExecuted={executed} />
      </WriteGuardProvider>,
    )

    fireEvent.click(screen.getByTestId('trigger-write'))
    await screen.findByTestId('modal-unlock')
    fireEvent.click(screen.getByTestId('unlock-confirm-btn'))

    await waitFor(() => expect(screen.getByTestId('guard-status').textContent).toBe('reconfirm-required'))
    expect(executed).not.toHaveBeenCalled()

    // Second click now runs immediately because the connection is unlocked
    fireEvent.click(screen.getByTestId('trigger-write'))
    await waitFor(() => expect(executed).toHaveBeenCalledTimes(1))
    expect(screen.getByTestId('guard-status').textContent).toBe('executed')
  })

  it('requires password entry when savePassword is false before allowing unlock', async () => {
    const executed = vi.fn()
    render(
      <WriteGuardProvider>
        <Harness risk="standard" savePassword={false} onExecuted={executed} />
      </WriteGuardProvider>,
    )

    fireEvent.click(screen.getByTestId('trigger-write'))
    await screen.findByTestId('modal-unlock')

    const pwdInput = screen.getByTestId('unlock-password-input') as HTMLInputElement
    const confirmBtn = screen.getByTestId('unlock-confirm-btn') as HTMLButtonElement
    expect(confirmBtn.disabled).toBe(true)

    fireEvent.change(pwdInput, { target: { value: 'ephemeral-secret' } })
    expect(confirmBtn.disabled).toBe(false)
    fireEvent.click(confirmBtn)

    await waitFor(() => expect(executed).toHaveBeenCalledTimes(1))
    expect(dbSvc.unlockWrites).toHaveBeenCalledWith('conn-prod-1', 900, undefined, 'ephemeral-secret')
  })

  it('rejects unlock and shows error in modal when backend AuthFailed denies wrong password', async () => {
    const executed = vi.fn()
    vi.mocked(dbSvc.unlockWrites).mockRejectedValueOnce({
      kind: 'AuthFailed',
      message: 'Authentication failed: invalid password',
    })
    render(
      <WriteGuardProvider>
        <Harness risk="standard" savePassword={false} onExecuted={executed} />
      </WriteGuardProvider>,
    )

    fireEvent.click(screen.getByTestId('trigger-write'))
    await screen.findByTestId('modal-unlock')
    fireEvent.change(screen.getByTestId('unlock-password-input'), { target: { value: 'x' } })
    fireEvent.click(screen.getByTestId('unlock-confirm-btn'))

    expect(await screen.findByText(/Authentication failed/i)).toBeInTheDocument()
    expect(screen.getByTestId('modal-unlock')).toBeInTheDocument()
    expect(executed).not.toHaveBeenCalled()
  })

  it('anchors unlock countdown to local monotonic Date.now() + remainingSecs*1000 regardless of server clock skew', async () => {
    vi.useFakeTimers()
    vi.setSystemTime(new Date('2026-06-01T12:00:00.000Z'))
    // Simulate server clock 1 hour behind browser clock: expiresAtUnixMs is already in the past!
    vi.mocked(dbSvc.unlockWrites).mockResolvedValueOnce({
      connId: 'conn-prod-1',
      readOnly: true,
      isProduction: true,
      unlocked: true,
      remainingSecs: 60,
      expiresAtUnixMs: Date.now() - 3_600_000,
      reason: null,
      auditId: 'skew-test',
    })

    function CountdownProbe() {
      const guard = useWriteGuard()
      const st = guard.getState('conn-prod-1', { readOnly: true })
      return (
        <div>
          <span data-testid="probe-unlocked">{String(st.unlocked)}</span>
          <span data-testid="probe-remaining">{st.remainingSecs}</span>
          <button
            type="button"
            data-testid="probe-unlock"
            onClick={() => { void guard.openUnlockModal({ connId: 'conn-prod-1', actionLabel: 'edit' }) }}
          >
            Unlock
          </button>
        </div>
      )
    }

    render(
      <WriteGuardProvider>
        <CountdownProbe />
      </WriteGuardProvider>,
    )

    fireEvent.click(screen.getByTestId('probe-unlock'))
    expect(screen.getByTestId('modal-unlock')).toBeInTheDocument()
    await act(async () => {
      fireEvent.click(screen.getByTestId('unlock-confirm-btn'))
      await Promise.resolve()
    })

    expect(screen.getByTestId('probe-unlocked').textContent).toBe('true')
    expect(screen.getByTestId('probe-remaining').textContent).toBe('60')

    await act(async () => {
      vi.advanceTimersByTime(1000)
    })
    expect(screen.getByTestId('probe-unlocked').textContent).toBe('true')
    expect(Number(screen.getByTestId('probe-remaining').textContent)).toBe(59)
  })
})
