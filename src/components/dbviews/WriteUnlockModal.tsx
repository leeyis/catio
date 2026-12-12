import React, { createContext, useCallback, useContext, useEffect, useMemo, useRef, useState } from 'react'
import { useTranslation } from 'react-i18next'
import { Icon } from '../Icon'
import * as dbApi from '../../services/db'
import type { WriteUnlockState } from '../../services/db'

function safeDbErrKind(err: unknown): string | null {
  try {
    if (typeof dbApi.dbErrKind === 'function') return dbApi.dbErrKind(err) ?? null
  } catch { /* partial mock fallback */ }
  if (typeof err === 'object' && err !== null && 'kind' in err) {
    const k = (err as { kind?: unknown }).kind
    return typeof k === 'string' ? k : null
  }
  return null
}

function safeDbErrMsg(err: unknown): string {
  try {
    if (typeof dbApi.dbErrMsg === 'function') return dbApi.dbErrMsg(err)
  } catch { /* partial mock fallback */ }
  if (err instanceof Error) return err.message
  if (typeof err === 'object' && err !== null && 'message' in err) return String((err as { message?: unknown }).message)
  return String(err)
}

export type WriteGuardRisk = 'standard' | 'high'

export interface WriteGuardRequest {
  connId: string
  connName?: string
  actionLabel: string
  risk?: WriteGuardRisk
  readOnly?: boolean
  isProduction?: boolean
  savePassword?: boolean
  /** Optional async password verification when `savePassword === false`. */
  verifyPassword?: (password: string) => Promise<void>
}

export interface WriteGuardOutcome<T = unknown> {
  executed: boolean
  unlockedNow?: boolean
  requiresReconfirm?: boolean
  result?: T
}

export interface WriteUnlockClientState {
  readOnly: boolean
  isProduction: boolean
  unlocked: boolean
  remainingSecs: number
  expiresAtUnixMs: number | null
  localExpiresAtMs?: number | null
  reason: string | null
}

interface PendingUnlockPrompt {
  connId: string
  connName?: string
  actionLabel: string
  risk: WriteGuardRisk
  savePassword: boolean
  verifyPassword?: (password: string) => Promise<void>
  resolve: (unlocked: boolean) => void
}

export interface WriteGuardContextValue {
  getState: (connId: string, fallback?: { readOnly?: boolean; isProduction?: boolean }) => WriteUnlockClientState
  syncState: (connId: string, fallback?: { readOnly?: boolean; isProduction?: boolean }) => Promise<WriteUnlockClientState>
  openUnlockModal: (opts: {
    connId: string
    connName?: string
    actionLabel: string
    risk?: WriteGuardRisk
    savePassword?: boolean
    verifyPassword?: (password: string) => Promise<void>
  }) => Promise<boolean>
  lockNow: (connId: string) => Promise<void>
  runGuarded: <T>(
    req: WriteGuardRequest,
    fn: () => Promise<T> | T,
  ) => Promise<WriteGuardOutcome<T>>
  notice: string | null
  clearNotice: () => void
}

const DEFAULT_CLIENT_STATE: WriteUnlockClientState = {
  readOnly: false,
  isProduction: false,
  unlocked: false,
  remainingSecs: 0,
  expiresAtUnixMs: null,
  localExpiresAtMs: null,
  reason: null,
}

function toClientState(dto: WriteUnlockState): WriteUnlockClientState {
  const remainingSecs = Math.max(0, Math.floor(dto.remainingSecs))
  const unlocked = Boolean(dto.unlocked && remainingSecs > 0)
  return {
    readOnly: dto.readOnly,
    isProduction: dto.isProduction,
    unlocked,
    remainingSecs: unlocked ? remainingSecs : 0,
    expiresAtUnixMs: dto.expiresAtUnixMs,
    localExpiresAtMs: unlocked ? Date.now() + remainingSecs * 1000 : null,
    reason: dto.reason,
  }
}

export function formatUnlockCountdown(secs: number): string {
  const safe = Math.max(0, Math.floor(secs))
  const mm = String(Math.floor(safe / 60)).padStart(2, '0')
  const ss = String(safe % 60).padStart(2, '0')
  return `${mm}:${ss}`
}

const WriteGuardContext = createContext<WriteGuardContextValue | null>(null)

export function WriteGuardProvider({ children }: { children: React.ReactNode }) {
  const { t } = useTranslation()
  const [states, setStates] = useState<Record<string, WriteUnlockClientState>>({})
  const statesRef = useRef(states)
  statesRef.current = states

  const [prompt, setPrompt] = useState<PendingUnlockPrompt | null>(null)
  const [durationMins, setDurationMins] = useState<5 | 15 | 30>(15)
  const [reason, setReason] = useState('')
  const [password, setPassword] = useState('')
  const [busy, setBusy] = useState(false)
  const [modalError, setModalError] = useState<string | null>(null)
  const [notice, setNotice] = useState<string | null>(null)

  const clearNotice = useCallback(() => setNotice(null), [])

  // Countdown tick for all unlocked connections (auto-relocks locally when reaching 0).
  const hasAnyUnlocked = useMemo(
    () => Object.values(states).some(s => s.unlocked && s.remainingSecs > 0),
    [states],
  )
  useEffect(() => {
    if (!hasAnyUnlocked) return
    const timer = window.setInterval(() => {
      setStates(prev => {
        let changed = false
        const next: Record<string, WriteUnlockClientState> = {}
        const now = Date.now()
        for (const [cid, st] of Object.entries(prev)) {
          if (st.unlocked) {
            const left = st.localExpiresAtMs != null
              ? Math.max(0, Math.ceil((st.localExpiresAtMs - now) / 1000))
              : Math.max(0, st.remainingSecs - 1)
            if (left <= 0) {
              changed = true
              next[cid] = { ...st, unlocked: false, remainingSecs: 0, expiresAtUnixMs: null, localExpiresAtMs: null, reason: null }
            } else if (left !== st.remainingSecs) {
              changed = true
              next[cid] = { ...st, remainingSecs: left }
            } else {
              next[cid] = st
            }
          } else {
            next[cid] = st
          }
        }
        return changed ? next : prev
      })
    }, 1000)
    return () => window.clearInterval(timer)
  }, [hasAnyUnlocked])

  const getState = useCallback(
    (connId: string, fallback?: { readOnly?: boolean; isProduction?: boolean }): WriteUnlockClientState => {
      const existing = states[connId]
      if (existing) return existing
      return {
        ...DEFAULT_CLIENT_STATE,
        readOnly: !!fallback?.readOnly,
        isProduction: !!fallback?.isProduction,
      }
    },
    [states],
  )

  const syncState = useCallback(
    async (
      connId: string,
      fallback?: { readOnly?: boolean; isProduction?: boolean },
    ): Promise<WriteUnlockClientState> => {
      try {
        const dto = await dbApi.getWriteUnlockState(connId)
        const mapped: WriteUnlockClientState = {
          ...toClientState(dto),
          readOnly: dto.readOnly || !!fallback?.readOnly,
          isProduction: dto.isProduction || !!fallback?.isProduction,
        }
        setStates(prev => ({ ...prev, [connId]: mapped }))
        return mapped
      } catch {
        const local: WriteUnlockClientState = {
          ...DEFAULT_CLIENT_STATE,
          readOnly: !!fallback?.readOnly,
          isProduction: !!fallback?.isProduction,
        }
        setStates(prev => ({ ...prev, [connId]: prev[connId] ?? local }))
        return statesRef.current[connId] ?? local
      }
    },
    [],
  )

  const openUnlockModal = useCallback(
    (opts: {
      connId: string
      connName?: string
      actionLabel: string
      risk?: WriteGuardRisk
      savePassword?: boolean
      verifyPassword?: (password: string) => Promise<void>
    }): Promise<boolean> => {
      return new Promise(resolve => {
        setDurationMins(15)
        setReason('')
        setPassword('')
        setModalError(null)
        setBusy(false)
        setPrompt({
          connId: opts.connId,
          connName: opts.connName,
          actionLabel: opts.actionLabel,
          risk: opts.risk ?? 'standard',
          savePassword: opts.savePassword !== false,
          verifyPassword: opts.verifyPassword,
          resolve,
        })
      })
    },
    [],
  )

  const closeModal = useCallback(() => {
    setPrompt(cur => {
      if (cur) cur.resolve(false)
      return null
    })
    setPassword('')
    setModalError(null)
    setBusy(false)
  }, [])

  const confirmUnlock = useCallback(async () => {
    if (!prompt || busy) return
    if (!prompt.savePassword && !password.trim()) {
      setModalError(t('safety.unlockPasswordRequired'))
      return
    }
    setBusy(true)
    setModalError(null)
    try {
      if (!prompt.savePassword && prompt.verifyPassword) {
        await prompt.verifyPassword(password)
      }
      const trimmedReason = reason.trim() || undefined
      const dto = !prompt.savePassword
        ? await dbApi.unlockWrites(prompt.connId, durationMins * 60, trimmedReason, password)
        : await dbApi.unlockWrites(prompt.connId, durationMins * 60, trimmedReason)
      const nextState: WriteUnlockClientState = {
        ...toClientState(dto),
        readOnly: true,
      }
      setStates(prev => ({ ...prev, [prompt.connId]: nextState }))
      const done = prompt.resolve
      setPrompt(null)
      setPassword('')
      setBusy(false)
      done(true)
    } catch (err) {
      setBusy(false)
      setModalError(safeDbErrMsg(err))
    }
  }, [prompt, busy, password, durationMins, reason, t])

  const lockNow = useCallback(async (connId: string) => {
    try {
      const dto = await dbApi.lockWrites(connId)
      setStates(prev => ({
        ...prev,
        [connId]: {
          ...toClientState(dto),
          readOnly: dto.readOnly || !!prev[connId]?.readOnly,
        },
      }))
    } catch {
      setStates(prev => ({
        ...prev,
        [connId]: {
          ...(prev[connId] ?? DEFAULT_CLIENT_STATE),
          readOnly: true,
          unlocked: false,
          remainingSecs: 0,
          expiresAtUnixMs: null,
          localExpiresAtMs: null,
          reason: null,
        },
      }))
    }
  }, [])

  const runGuarded = useCallback(
    async <T,>(
      req: WriteGuardRequest,
      fn: () => Promise<T> | T,
    ): Promise<WriteGuardOutcome<T>> => {
      const risk = req.risk ?? 'standard'
      const cur = getState(req.connId, {
        readOnly: req.readOnly,
        isProduction: req.isProduction,
      })
      const needsUnlock = (req.readOnly || cur.readOnly) && !cur.unlocked

      if (needsUnlock) {
        const unlocked = await openUnlockModal({
          connId: req.connId,
          connName: req.connName,
          actionLabel: req.actionLabel,
          risk,
          savePassword: req.savePassword,
          verifyPassword: req.verifyPassword,
        })
        if (!unlocked) return { executed: false }
        if (risk === 'high') {
          setNotice(t('safety.unlockHighRiskReconfirm', { action: req.actionLabel }))
          return { executed: false, unlockedNow: true, requiresReconfirm: true }
        }
        const result = await fn()
        return { executed: true, unlockedNow: true, result }
      }

      try {
        const result = await fn()
        return { executed: true, result }
      } catch (err) {
        // Backend structural gate rejected the write (e.g. lease expired right before execution).
        if (safeDbErrKind(err) === 'ReadOnlyBlocked') {
          setStates(prev => ({
            ...prev,
            [req.connId]: {
              ...(prev[req.connId] ?? DEFAULT_CLIENT_STATE),
              readOnly: true,
              unlocked: false,
              remainingSecs: 0,
              expiresAtUnixMs: null,
              localExpiresAtMs: null,
            },
          }))
          const unlocked = await openUnlockModal({
            connId: req.connId,
            connName: req.connName,
            actionLabel: req.actionLabel,
            risk,
            savePassword: req.savePassword,
            verifyPassword: req.verifyPassword,
          })
          if (!unlocked) return { executed: false }
          if (risk === 'high') {
            setNotice(t('safety.unlockHighRiskReconfirm', { action: req.actionLabel }))
            return { executed: false, unlockedNow: true, requiresReconfirm: true }
          }
          const result = await fn()
          return { executed: true, unlockedNow: true, result }
        }
        throw err
      }
    },
    [getState, openUnlockModal, t],
  )

  useEffect(() => {
    if (!prompt) return
    const onKey = (e: KeyboardEvent) => {
      if (e.key === 'Escape') closeModal()
    }
    window.addEventListener('keydown', onKey)
    return () => window.removeEventListener('keydown', onKey)
  }, [prompt, closeModal])

  const value = useMemo<WriteGuardContextValue>(
    () => ({
      getState,
      syncState,
      openUnlockModal,
      lockNow,
      runGuarded,
      notice,
      clearNotice,
    }),
    [getState, syncState, openUnlockModal, lockNow, runGuarded, notice, clearNotice],
  )

  const confirmDisabled = busy || (!prompt?.savePassword && !password.trim())

  return (
    <WriteGuardContext.Provider value={value}>
      {children}
      {/* Top-layer unlock modal (`z-index: 1200`): NEVER unmounts underlying preview/file-flow modals */}
      {prompt && (
        <div
          id="modal-unlock"
          data-testid="modal-unlock"
          data-modal-backdrop="true"
          className="modal-backdrop top-layer"
          style={{
            position: 'fixed',
            inset: 0,
            zIndex: 1200,
            background: 'var(--backdrop-bg)',
            backdropFilter: 'blur(3px)',
            display: 'grid',
            placeItems: 'center',
            padding: 16,
          }}
          onClick={e => {
            if (e.target === e.currentTarget) closeModal()
          }}
        >
          <div
            role="dialog"
            aria-modal="true"
            aria-labelledby="unlock-modal-title"
            className="pop-in"
            style={{
              width: 420,
              maxWidth: '94vw',
              background: 'var(--surface-card)',
              borderRadius: 16,
              border: '1px solid var(--border-hairline)',
              boxShadow: 'var(--shadow-window)',
              overflow: 'hidden',
              display: 'flex',
              flexDirection: 'column',
            }}
          >
            <div
              className="row"
              style={{
                justifyContent: 'space-between',
                alignItems: 'center',
                padding: '15px 18px 12px',
                borderBottom: '1px solid var(--border-hairline)',
              }}
            >
              <div className="row gap8" style={{ alignItems: 'center' }}>
                <Icon name="lock" size={15} style={{ color: 'var(--danger-fg)' }} />
                <h3
                  id="unlock-modal-title"
                  style={{ margin: 0, fontSize: 15, fontWeight: 700, color: 'var(--text-primary)' }}
                >
                  {t('safety.unlockTitle')}
                </h3>
              </div>
              <button
                type="button"
                className="icon-btn bare"
                aria-label={t('shell.close')}
                onClick={closeModal}
              >
                <Icon name="x" size={15} />
              </button>
            </div>

            <div className="col gap12" style={{ padding: '14px 18px' }}>
              <div
                id="unlock-blocked-action"
                data-testid="unlock-blocked-action"
                style={{
                  fontSize: 12,
                  padding: '8px 10px',
                  borderRadius: 8,
                  background: 'var(--surface-subtle)',
                  border: '1px solid var(--border-hairline)',
                  color: 'var(--text-secondary)',
                }}
              >
                {t('safety.unlockBlockedAction', { action: prompt.actionLabel })}
              </div>

              <div className="col" style={{ gap: 6 }}>
                <span style={{ fontSize: 11.5, fontWeight: 600, color: 'var(--text-tertiary)' }}>
                  {t('safety.unlockDuration')}
                </span>
                <div
                  id="unlock-dur-seg"
                  className="row"
                  style={{
                    gap: 4,
                    padding: 3,
                    borderRadius: 9,
                    background: 'var(--surface-sunken)',
                    border: '1px solid var(--border-hairline)',
                  }}
                >
                  {([5, 15, 30] as const).map(m => {
                    const on = durationMins === m
                    return (
                      <button
                        key={m}
                        type="button"
                        data-testid={`unlock-dur-${m}`}
                        onClick={() => setDurationMins(m)}
                        style={{
                          flex: 1,
                          height: 28,
                          borderRadius: 7,
                          fontSize: 12,
                          fontWeight: on ? 600 : 500,
                          border: 'none',
                          cursor: 'pointer',
                          background: on ? 'var(--surface-card)' : 'transparent',
                          color: on ? 'var(--text-primary)' : 'var(--text-secondary)',
                          boxShadow: on ? 'var(--shadow-card)' : 'none',
                        }}
                      >
                        {t('safety.unlockMinutes', { count: m })}
                      </button>
                    )
                  })}
                </div>
              </div>

              <label className="col" style={{ gap: 5 }}>
                <span style={{ fontSize: 11.5, fontWeight: 600, color: 'var(--text-tertiary)' }}>
                  {t('safety.unlockReason')}
                </span>
                <input
                  id="unlock-reason-input"
                  data-testid="unlock-reason-input"
                  value={reason}
                  onChange={e => setReason(e.target.value)}
                  placeholder={t('safety.unlockReasonPlaceholder')}
                  style={{
                    height: 36,
                    padding: '0 12px',
                    borderRadius: 10,
                    border: '1px solid var(--border-hairline-alt)',
                    backgroundColor: 'var(--surface-sunken)',
                    fontSize: 12.5,
                    color: 'var(--text-primary)',
                    outline: 'none',
                  }}
                />
              </label>

              {!prompt.savePassword && (
                <label className="col" style={{ gap: 5 }}>
                  <span style={{ fontSize: 11.5, fontWeight: 600, color: 'var(--text-tertiary)' }}>
                    {t('safety.unlockPasswordLabel')}
                  </span>
                  <input
                    type="password"
                    data-testid="unlock-password-input"
                    value={password}
                    onChange={e => setPassword(e.target.value)}
                    placeholder={t('safety.unlockPasswordPlaceholder')}
                    autoFocus
                    style={{
                      height: 36,
                      padding: '0 12px',
                      borderRadius: 10,
                      border: '1px solid var(--border-hairline-alt)',
                      backgroundColor: 'var(--surface-sunken)',
                      fontSize: 12.5,
                      color: 'var(--text-primary)',
                      outline: 'none',
                    }}
                  />
                </label>
              )}

              {prompt.risk === 'high' && (
                <div style={{ fontSize: 11.5, color: 'var(--text-tertiary)', lineHeight: 1.45 }}>
                  {t('safety.unlockHighRiskHint')}
                </div>
              )}

              {modalError && (
                <div style={{ fontSize: 12, color: 'var(--danger-fg)' }}>{modalError}</div>
              )}
            </div>

            <div
              className="row gap8"
              style={{
                justifyContent: 'flex-end',
                padding: '12px 18px',
                borderTop: '1px solid var(--border-hairline)',
                background: 'var(--surface-subtle)',
              }}
            >
              <button type="button" className="btn btn-ghost sm" onClick={closeModal} disabled={busy}>
                {t('modals.cancel')}
              </button>
              <button
                type="button"
                data-testid="unlock-confirm-btn"
                className="btn btn-danger sm"
                disabled={confirmDisabled}
                onClick={() => {
                  void confirmUnlock()
                }}
              >
                {t('safety.unlockConfirm')}
              </button>
            </div>
          </div>
        </div>
      )}
    </WriteGuardContext.Provider>
  )
}

/**
 * Unified write-guard hook shared across WU-02 and downstream WUs (WU-05/07/08/09/10/11/12/14/15).
 * Safely falls back to a pass-through stub when rendered outside `WriteGuardProvider` in isolated unit tests.
 */
export function useWriteGuard(): WriteGuardContextValue {
  const ctx = useContext(WriteGuardContext)
  if (ctx) return ctx
  return {
    getState: (_connId, fallback) => ({
      ...DEFAULT_CLIENT_STATE,
      readOnly: !!fallback?.readOnly,
      isProduction: !!fallback?.isProduction,
    }),
    syncState: async (_connId, fallback) => ({
      ...DEFAULT_CLIENT_STATE,
      readOnly: !!fallback?.readOnly,
      isProduction: !!fallback?.isProduction,
    }),
    openUnlockModal: async () => false,
    lockNow: async () => {},
    runGuarded: async (_req, fn) => ({ executed: true, result: await fn() }),
    notice: null,
    clearNotice: () => {},
  }
}
