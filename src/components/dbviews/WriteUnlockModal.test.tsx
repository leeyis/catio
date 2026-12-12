import { describe, it, expect, vi, beforeEach } from 'vitest'
import { render, screen, fireEvent, waitFor } from '@testing-library/react'
import { useState } from 'react'
import '../../i18n'
import { WriteGuardProvider, useWriteGuard } from './WriteUnlockModal'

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
  })
})
