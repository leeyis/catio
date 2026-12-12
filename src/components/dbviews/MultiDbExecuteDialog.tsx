import { useCallback, useEffect, useMemo, useRef, useState } from 'react'
import { useTranslation } from 'react-i18next'
import { Icon } from '../Icon'
import {
  closeQuerySession,
  dbErrKind,
  dbErrMsg,
  exportFile,
  exportXlsx,
  exportXlsxBytes,
  openQuerySession,
  querySessionTransaction,
  runQuery,
} from '../../services/db'
import { isServer } from '../../services/transport'
import { classifyAiSqlExecution } from '../../services/aiSqlExecutionPolicy'
import { useActiveDbConnections, useDbConnections } from '../../state/dbConnections'
import { useWriteGuard } from './WriteUnlockModal'
import type { QueryResult } from '../../services/types'

export interface MultiDbTarget {
  connId: string
  profileId?: string
  name: string
  engine: string
  isProduction?: boolean
  readOnly?: boolean
  savePassword?: boolean
  supportsTransactions?: boolean
}

export interface MultiDbTargetOutcome {
  target: MultiDbTarget
  status: 'pending' | 'running' | 'ok' | 'error' | 'blocked' | 'committed' | 'rolled_back'
  result?: QueryResult
  error?: string
  durationMs?: number
  querySessionId?: string
  txPending?: boolean
}

export interface MergedMultiDbResult {
  columns: string[]
  rows: unknown[][]
  sourceCount: number
  numericSums: Record<string, number>
}

/**
 * Pure UNION merge across multiple database query results aligned by column name.
 * Prepends `__source_db` and fills missing columns with `null`.
 */
export function mergeMultiDbResults(outcomes: readonly MultiDbTargetOutcome[]): MergedMultiDbResult {
  const successful = outcomes.filter(
    o => (o.status === 'ok' || o.status === 'committed') && o.result && o.result.columns.length > 0,
  )
  if (successful.length === 0) {
    return { columns: [], rows: [], sourceCount: 0, numericSums: {} }
  }

  const colNames: string[] = ['__source_db']
  const seen = new Set<string>(['__source_db'])
  for (const item of successful) {
    for (const col of item.result!.columns) {
      if (!seen.has(col.name)) {
        seen.add(col.name)
        colNames.push(col.name)
      }
    }
  }

  const rows: unknown[][] = []
  const numericSums: Record<string, number> = {}
  const numericEligible = new Set<string>(colNames.slice(1))
  const numericCount: Record<string, number> = {}

  for (const item of successful) {
    const res = item.result!
    const colIndexByName = new Map<string, number>()
    res.columns.forEach((c, idx) => {
      if (!colIndexByName.has(c.name)) colIndexByName.set(c.name, idx)
    })

    for (const row of res.rows) {
      const aligned: unknown[] = [item.target.name]
      for (let i = 1; i < colNames.length; i++) {
        const name = colNames[i]
        const srcIdx = colIndexByName.get(name)
        const val = srcIdx !== undefined ? row[srcIdx] : null
        aligned.push(val ?? null)

        if (numericEligible.has(name) && val !== null && val !== undefined && val !== '') {
          const num = typeof val === 'number' ? val : typeof val === 'string' && /^-?\d+(?:\.\d+)?$/.test(val.trim()) ? Number(val.trim()) : NaN
          if (Number.isFinite(num)) {
            numericSums[name] = (numericSums[name] ?? 0) + num
            numericCount[name] = (numericCount[name] ?? 0) + 1
          } else {
            numericEligible.delete(name)
            delete numericSums[name]
          }
        }
      }
      rows.push(aligned)
    }
  }

  for (const name of Object.keys(numericSums)) {
    if (!numericCount[name]) delete numericSums[name]
  }

  return {
    columns: colNames,
    rows,
    sourceCount: successful.length,
    numericSums,
  }
}

export function mergedResultToCsv(merged: MergedMultiDbResult): string {
  const esc = (v: unknown): string => {
    if (v === null || v === undefined) return ''
    const s = typeof v === 'object' ? JSON.stringify(v) : String(v)
    return /[",\r\n]/.test(s) ? `"${s.replace(/"/g, '""')}"` : s
  }
  const lines = [merged.columns.map(esc).join(',')]
  for (const row of merged.rows) {
    lines.push(row.map(esc).join(','))
  }
  return lines.join('\r\n')
}

export function mergedResultToJson(merged: MergedMultiDbResult): string {
  const objects = merged.rows.map(row => {
    const obj: Record<string, unknown> = {}
    merged.columns.forEach((col, i) => {
      obj[col] = row[i] ?? null
    })
    return obj
  })
  return JSON.stringify(objects, null, 2)
}

export interface MultiDbExecuteDialogProps {
  sql: string
  currentConnId?: string
  currentConnName?: string
  currentEngine?: string
  maxRows?: number
  onClose: () => void
}

export function MultiDbExecuteDialog({
  sql,
  currentConnId,
  currentConnName,
  currentEngine,
  maxRows = 1000,
  onClose,
}: MultiDbExecuteDialogProps) {
  const { t } = useTranslation()
  const guard = useWriteGuard()
  const activeConns = useActiveDbConnections()
  const profiles = useDbConnections()

  const targets = useMemo<MultiDbTarget[]>(() => {
    const profileMap = new Map(profiles.map(p => [p.id, p]))
    const list: MultiDbTarget[] = activeConns.map(c => {
      const p = profileMap.get(c.profileId)
      return {
        connId: c.connId,
        profileId: c.profileId,
        name: c.name,
        engine: c.dbType,
        isProduction: !!p?.isProduction,
        readOnly: !!p?.readOnly,
        savePassword: p?.savePassword,
        supportsTransactions: !!c.capabilities?.transactions,
      }
    })
    if (currentConnId && !list.some(item => item.connId === currentConnId)) {
      list.unshift({
        connId: currentConnId,
        name: currentConnName || currentConnId,
        engine: currentEngine || 'sql',
        supportsTransactions: true,
      })
    }
    return list
  }, [activeConns, profiles, currentConnId, currentConnName, currentEngine])

  const [selectedIds, setSelectedIds] = useState<string[]>(() => targets.map(t => t.connId))
  const [execMode, setExecMode] = useState<'parallel' | 'serial'>('parallel')
  const [useManualTx, setUseManualTx] = useState(false)
  const [running, setRunning] = useState(false)
  const [outcomes, setOutcomes] = useState<MultiDbTargetOutcome[]>([])
  const outcomesRef = useRef<MultiDbTargetOutcome[]>(outcomes)
  outcomesRef.current = outcomes
  const updateOutcomes = useCallback(
    (next: MultiDbTargetOutcome[] | ((prev: MultiDbTargetOutcome[]) => MultiDbTargetOutcome[])) => {
      setOutcomes(prev => {
        const resolved = typeof next === 'function' ? next(prev) : next
        outcomesRef.current = resolved
        return resolved
      })
    },
    [],
  )
  const [exportNote, setExportNote] = useState<string | null>(null)

  const riskInfo = useMemo(() => classifyAiSqlExecution(sql), [sql])
  const isWriteSql = riskInfo.category !== 'read'

  useEffect(() => {
    const onKey = (e: KeyboardEvent) => {
      if (e.key === 'Escape' && !running) {
        if (document.getElementById('modal-unlock')) return
        e.preventDefault()
        e.stopPropagation()
        onClose()
      }
    }
    window.addEventListener('keydown', onKey, true)
    return () => window.removeEventListener('keydown', onKey, true)
  }, [onClose, running])

  // Close any open manual transactions if modal unmounts
  useEffect(() => {
    return () => {
      for (const o of outcomesRef.current) {
        if (o.querySessionId && o.txPending) {
          void closeQuerySession(o.target.connId, o.querySessionId).catch(() => {})
        }
      }
    }
  }, [])

  const merged = useMemo(() => mergeMultiDbResults(outcomes), [outcomes])

  function toggleTarget(connId: string) {
    setSelectedIds(prev => (prev.includes(connId) ? prev.filter(id => id !== connId) : [...prev, connId]))
  }

  async function executeSingleTarget(target: MultiDbTarget): Promise<MultiDbTargetOutcome> {
    const started = performance.now()
    const runImpl = async (): Promise<MultiDbTargetOutcome> => {
      let querySessionId: string | undefined
      try {
        if (isWriteSql && useManualTx && target.supportsTransactions !== false) {
          const sess = await openQuerySession(target.connId)
          querySessionId = sess.id
          await querySessionTransaction(target.connId, sess.id, 'begin')
        }
        const res = await runQuery(
          target.connId,
          sql,
          undefined,
          { name: target.name, engine: target.engine, profileId: target.profileId },
          maxRows,
          querySessionId
            ? { executionId: `multi-${target.connId}-${Date.now()}`, querySessionId }
            : undefined,
        )
        return {
          target,
          status: 'ok',
          result: res,
          durationMs: Math.max(0, Math.round(performance.now() - started)),
          querySessionId,
          txPending: Boolean(querySessionId),
        }
      } catch (err) {
        if (querySessionId) {
          void closeQuerySession(target.connId, querySessionId).catch(() => {})
        }
        if (dbErrKind(err) === 'ReadOnlyBlocked') {
          throw err
        }
        return {
          target,
          status: 'error',
          error: dbErrMsg(err),
          durationMs: Math.max(0, Math.round(performance.now() - started)),
        }
      }
    }

    if (isWriteSql) {
      try {
        const guardOutcome = await guard.runGuarded(
          {
            connId: target.connId,
            connName: target.name,
            actionLabel: `${t('sqlPro.multiDbAction')} (${target.name})`,
            risk: riskInfo.category === 'dangerous' || riskInfo.category === 'schema_change' ? 'high' : 'standard',
            readOnly: target.readOnly,
            isProduction: target.isProduction,
            savePassword: target.savePassword,
          },
          runImpl,
        )
        if (!guardOutcome.executed) {
          return {
            target,
            status: 'blocked',
            error: t('sqlPro.multiDbBlockedReadOnly'),
            durationMs: Math.max(0, Math.round(performance.now() - started)),
          }
        }
        return guardOutcome.result!
      } catch (err) {
        return {
          target,
          status: 'error',
          error: dbErrMsg(err),
          durationMs: Math.max(0, Math.round(performance.now() - started)),
        }
      }
    }

    try {
      return await runImpl()
    } catch (err) {
      if (dbErrKind(err) === 'ReadOnlyBlocked') {
        try {
          const guardOutcome = await guard.runGuarded(
            {
              connId: target.connId,
              connName: target.name,
              actionLabel: `${t('sqlPro.multiDbAction')} (${target.name})`,
              risk: 'standard',
              readOnly: true,
              isProduction: target.isProduction,
              savePassword: target.savePassword,
            },
            runImpl,
          )
          if (!guardOutcome.executed) {
            return {
              target,
              status: 'blocked',
              error: t('sqlPro.multiDbBlockedReadOnly'),
              durationMs: Math.max(0, Math.round(performance.now() - started)),
            }
          }
          return guardOutcome.result!
        } catch (retryErr) {
          return {
            target,
            status: 'error',
            error: dbErrMsg(retryErr),
            durationMs: Math.max(0, Math.round(performance.now() - started)),
          }
        }
      }
      return {
        target,
        status: 'error',
        error: dbErrMsg(err),
        durationMs: Math.max(0, Math.round(performance.now() - started)),
      }
    }
  }

  async function handleRunAll() {
    const chosen = targets.filter(item => selectedIds.includes(item.connId))
    if (chosen.length === 0 || !sql.trim() || running) return
    setRunning(true)
    setExportNote(null)
    updateOutcomes(chosen.map(target => ({ target, status: 'running' })))

    try {
      // Write queries always check read-only guard per target; run sequentially if write + read-only targets exist
      // so the unlock modal prompts cleanly one connection at a time.
      const mustSerializeForGuard = isWriteSql && chosen.some(c => c.readOnly)
      if (execMode === 'serial' || mustSerializeForGuard) {
        const nextList: MultiDbTargetOutcome[] = chosen.map(target => ({ target, status: 'pending' }))
        for (let i = 0; i < chosen.length; i++) {
          nextList[i] = { target: chosen[i], status: 'running' }
          updateOutcomes([...nextList])
          nextList[i] = await executeSingleTarget(chosen[i])
          updateOutcomes([...nextList])
        }
      } else {
        const results = await Promise.all(chosen.map(item => executeSingleTarget(item)))
        updateOutcomes(results)
      }
    } finally {
      setRunning(false)
    }
  }

  async function handleTargetTx(index: number, action: 'commit' | 'rollback') {
    const item = outcomes[index]
    if (!item?.querySessionId || !item.txPending) return
    const runTx = async () => {
      await querySessionTransaction(item.target.connId, item.querySessionId!, action)
      await closeQuerySession(item.target.connId, item.querySessionId!)
    }

    try {
      if (action === 'commit') {
        const outcome = await guard.runGuarded(
          {
            connId: item.target.connId,
            connName: item.target.name,
            actionLabel: `COMMIT (${item.target.name})`,
            risk: 'high',
            readOnly: item.target.readOnly,
            isProduction: item.target.isProduction,
            savePassword: item.target.savePassword,
          },
          runTx,
        )
        if (!outcome.executed) return
      } else {
        await runTx()
      }
      updateOutcomes(prev =>
        prev.map((entry, idx) =>
          idx === index
            ? {
                ...entry,
                status: action === 'commit' ? 'committed' : 'rolled_back',
                txPending: false,
                querySessionId: undefined,
              }
            : entry,
        ),
      )
    } catch (err) {
      updateOutcomes(prev =>
        prev.map((entry, idx) =>
          idx === index ? { ...entry, status: 'error', error: dbErrMsg(err) } : entry,
        ),
      )
    }
  }

  async function handleExportMerged(format: 'csv' | 'json' | 'xlsx') {
    if (merged.rows.length === 0) return
    try {
      if (format === 'xlsx') {
        if (isServer()) {
          const bytes = await exportXlsxBytes({
            columns: merged.columns,
            rows: merged.rows,
            sheetName: 'Merged',
          })
          const copy = new Uint8Array(bytes.byteLength)
          copy.set(bytes)
          const url = URL.createObjectURL(
            new Blob([copy], { type: 'application/vnd.openxmlformats-officedocument.spreadsheetml.sheet' }),
          )
          const a = document.createElement('a')
          a.href = url
          a.download = 'multi-db-merged.xlsx'
          a.click()
          setTimeout(() => URL.revokeObjectURL(url), 1000)
        } else {
          const { save } = await import('@tauri-apps/plugin-dialog')
          const path = await save({ defaultPath: 'multi-db-merged.xlsx' })
          if (!path) return
          await exportXlsx({ columns: merged.columns, rows: merged.rows, sheetName: 'Merged', path })
        }
      } else {
        const content = format === 'csv' ? mergedResultToCsv(merged) : mergedResultToJson(merged)
        const fileName = `multi-db-merged.${format}`
        if (isServer()) {
          const url = URL.createObjectURL(
            new Blob([content], { type: format === 'csv' ? 'text/csv;charset=utf-8' : 'application/json;charset=utf-8' }),
          )
          const a = document.createElement('a')
          a.href = url
          a.download = fileName
          a.click()
          setTimeout(() => URL.revokeObjectURL(url), 1000)
        } else {
          const { save } = await import('@tauri-apps/plugin-dialog')
          const path = await save({ defaultPath: fileName })
          if (!path) return
          await exportFile(path, content)
        }
      }
      setExportNote(t('sqlPro.multiDbExported', { format: format.toUpperCase() }))
    } catch (err) {
      setExportNote(dbErrMsg(err))
    }
  }

  const hasOutcomes = outcomes.length > 0

  return (
    <div
      id="modal-multidb"
      data-modal-backdrop="true"
      data-testid="sql-multidb-modal"
      role="dialog"
      aria-modal="true"
      aria-label={t('sqlPro.multiDbTitle')}
      onMouseDown={e => {
        if (e.target === e.currentTarget && !running) onClose()
      }}
      style={{
        position: 'fixed',
        inset: 0,
        zIndex: 100,
        display: 'grid',
        placeItems: 'center',
        padding: 20,
        backgroundColor: 'var(--backdrop-bg)',
      }}
    >
      <div
        className="col"
        style={{
          width: 'min(720px, calc(100vw - 32px))',
          maxHeight: 'min(85vh, 680px)',
          borderRadius: 14,
          overflow: 'hidden',
          backgroundColor: 'var(--surface-card)',
          border: '1px solid var(--border-hairline-alt)',
          boxShadow: 'var(--shadow-modal, var(--shadow-dropdown))',
        }}
      >
        <div
          className="row"
          style={{
            justifyContent: 'space-between',
            alignItems: 'center',
            padding: '13px 16px',
            borderBottom: '1px solid var(--border-hairline)',
          }}
        >
          <div className="row gap8" style={{ alignItems: 'center' }}>
            <Icon name="layers" size={15} style={{ color: 'var(--accent-primary)' }} />
            <h3 style={{ margin: 0, fontSize: 14, fontWeight: 600, color: 'var(--text-primary)' }}>
              {t('sqlPro.multiDbTitle')}
            </h3>
          </div>
          <button type="button" className="icon-btn bare" aria-label={t('sqlPro.close')} disabled={running} onClick={onClose}>
            <Icon name="x" size={15} />
          </button>
        </div>

        <div className="col scrollon" style={{ padding: 16, gap: 12, overflowY: 'auto', flex: 1, minHeight: 0 }}>
          <pre
            className="mono"
            style={{
              margin: 0,
              padding: '8px 10px',
              borderRadius: 8,
              border: '1px solid var(--border-hairline)',
              backgroundColor: 'var(--surface-sunken)',
              color: 'var(--text-secondary)',
              fontSize: 11.5,
              maxHeight: 90,
              overflow: 'auto',
              whiteSpace: 'pre-wrap',
            }}
          >
            {sql}
          </pre>

          {/* Target selection */}
          <div className="col" style={{ gap: 6 }}>
            <div className="row" style={{ justifyContent: 'space-between', alignItems: 'center' }}>
              <span style={{ fontSize: 12, fontWeight: 600, color: 'var(--text-secondary)' }}>
                {t('sqlPro.multiDbTargets', { selected: selectedIds.length, total: targets.length })}
              </span>
              <div className="row gap8" style={{ alignItems: 'center' }}>
                <label className="row gap6" style={{ fontSize: 11.5, color: 'var(--text-secondary)', cursor: 'pointer' }}>
                  <input
                    type="checkbox"
                    checked={execMode === 'parallel'}
                    disabled={running}
                    onChange={e => setExecMode(e.target.checked ? 'parallel' : 'serial')}
                  />
                  {t('sqlPro.multiDbParallel')}
                </label>
                {isWriteSql && (
                  <label className="row gap6" style={{ fontSize: 11.5, color: 'var(--text-secondary)', cursor: 'pointer' }}>
                    <input
                      type="checkbox"
                      checked={useManualTx}
                      disabled={running}
                      onChange={e => setUseManualTx(e.target.checked)}
                    />
                    {t('sqlPro.multiDbManualTx')}
                  </label>
                )}
              </div>
            </div>

            {targets.length === 0 ? (
              <div style={{ fontSize: 12, color: 'var(--text-tertiary)', padding: 10 }}>
                {t('sqlPro.multiDbNoConnections')}
              </div>
            ) : (
              <div className="col" style={{ gap: 6 }}>
                {targets.map(target => (
                  <label
                    key={target.connId}
                    className="row gap8"
                    style={{
                      padding: '8px 10px',
                      borderRadius: 8,
                      border: '1px solid var(--border-hairline)',
                      backgroundColor: selectedIds.includes(target.connId) ? 'var(--surface-subtle)' : 'transparent',
                      cursor: 'pointer',
                      alignItems: 'center',
                    }}
                  >
                    <input
                      type="checkbox"
                      checked={selectedIds.includes(target.connId)}
                      disabled={running}
                      onChange={() => toggleTarget(target.connId)}
                    />
                    <span className="mono" style={{ fontSize: 12, color: 'var(--text-primary)', fontWeight: 500 }}>
                      {target.name}
                    </span>
                    <span className="mono" style={{ fontSize: 10.5, color: 'var(--text-tertiary)' }}>
                      {target.engine}
                    </span>
                    <span style={{ marginLeft: 'auto', display: 'inline-flex', gap: 6, alignItems: 'center' }}>
                      {target.readOnly && (
                        <span
                          style={{
                            fontSize: 10,
                            padding: '1px 6px',
                            borderRadius: 4,
                            border: '1px solid var(--border-hairline-alt)',
                            color: 'var(--text-secondary)',
                          }}
                        >
                          RO
                        </span>
                      )}
                      {target.isProduction && (
                        <span
                          style={{
                            fontSize: 10,
                            fontWeight: 600,
                            padding: '1px 6px',
                            borderRadius: 4,
                            border: '1px solid var(--danger-border, var(--danger-fg))',
                            color: 'var(--danger-fg)',
                          }}
                        >
                          PROD
                        </span>
                      )}
                    </span>
                  </label>
                ))}
              </div>
            )}
          </div>

          {/* Per-target outcomes */}
          {hasOutcomes && (
            <div className="col" style={{ gap: 8 }}>
              <table style={{ width: '100%', borderCollapse: 'collapse', fontSize: 12, textAlign: 'left' }}>
                <thead>
                  <tr style={{ color: 'var(--text-tertiary)', borderBottom: '1px solid var(--border-hairline)' }}>
                    <th style={{ padding: '6px 8px', fontWeight: 500 }}>{t('sqlPro.multiDbColTarget')}</th>
                    <th style={{ padding: '6px 8px', fontWeight: 500 }}>{t('sqlPro.multiDbColStatus')}</th>
                    <th style={{ padding: '6px 8px', fontWeight: 500, textAlign: 'right' }}>{t('sqlPro.multiDbColRows')}</th>
                    <th style={{ padding: '6px 8px', fontWeight: 500, textAlign: 'right' }}>{t('sqlPro.multiDbColTime')}</th>
                    <th style={{ padding: '6px 8px', fontWeight: 500 }} />
                  </tr>
                </thead>
                <tbody className="mono">
                  {outcomes.map((o, idx) => (
                    <tr key={o.target.connId} style={{ borderBottom: '1px solid var(--border-hairline)' }}>
                      <td style={{ padding: '6px 8px', color: 'var(--text-primary)' }}>{o.target.name}</td>
                      <td
                        style={{
                          padding: '6px 8px',
                          color:
                            o.status === 'error' || o.status === 'blocked'
                              ? 'var(--danger-fg)'
                              : o.status === 'ok' || o.status === 'committed'
                                ? 'var(--signal-green)'
                                : 'var(--text-secondary)',
                        }}
                      >
                        {o.status === 'running'
                          ? t('sqlPro.multiDbStatusRunning')
                          : o.status === 'ok'
                            ? o.txPending
                              ? t('sqlPro.multiDbStatusTxPending')
                              : t('sqlPro.multiDbStatusOk')
                            : o.status === 'committed'
                              ? t('sqlPro.multiDbStatusCommitted')
                              : o.status === 'rolled_back'
                                ? t('sqlPro.multiDbStatusRolledBack')
                                : o.status === 'blocked'
                                  ? t('sqlPro.multiDbStatusBlocked')
                                  : o.error || t('sqlPro.multiDbStatusError')}
                      </td>
                      <td style={{ padding: '6px 8px', textAlign: 'right', color: 'var(--text-primary)' }}>
                        {o.result
                          ? o.result.rowsAffected != null
                            ? o.result.rowsAffected
                            : o.result.rows.length
                          : '—'}
                      </td>
                      <td style={{ padding: '6px 8px', textAlign: 'right', color: 'var(--text-tertiary)' }}>
                        {o.durationMs !== undefined ? `${o.durationMs}ms` : '—'}
                      </td>
                      <td style={{ padding: '6px 8px', textAlign: 'right' }}>
                        {o.txPending && (
                          <span className="row gap4" style={{ justifyContent: 'flex-end' }}>
                            <button
                              type="button"
                              className="btn btn-secondary sm"
                              style={{ height: 22, padding: '0 7px', fontSize: 11 }}
                              onClick={() => {
                                void handleTargetTx(idx, 'commit')
                              }}
                            >
                              COMMIT
                            </button>
                            <button
                              type="button"
                              className="btn btn-ghost sm"
                              style={{ height: 22, padding: '0 7px', fontSize: 11, color: 'var(--danger-fg)' }}
                              onClick={() => {
                                void handleTargetTx(idx, 'rollback')
                              }}
                            >
                              ROLLBACK
                            </button>
                          </span>
                        )}
                      </td>
                    </tr>
                  ))}
                </tbody>
              </table>

              {/* Merged UNION result view */}
              {merged.columns.length > 0 && (
                <div
                  className="col"
                  data-testid="multidb-merged-view"
                  style={{
                    gap: 6,
                    padding: 10,
                    borderRadius: 8,
                    border: '1px solid var(--border-hairline)',
                    backgroundColor: 'var(--surface-subtle)',
                  }}
                >
                  <div className="row" style={{ justifyContent: 'space-between', alignItems: 'center' }}>
                    <span style={{ fontSize: 11.5, fontWeight: 600, color: 'var(--text-secondary)' }}>
                      {t('sqlPro.multiDbUnionSummary', { rows: merged.rows.length, dbs: merged.sourceCount })}
                    </span>
                    {Object.keys(merged.numericSums).length > 0 && (
                      <span className="mono" style={{ fontSize: 11, color: 'var(--text-tertiary)' }}>
                        {Object.entries(merged.numericSums)
                          .slice(0, 3)
                          .map(([col, sum]) => `SUM(${col})=${Number(sum.toFixed(2)).toLocaleString()}`)
                          .join(' · ')}
                      </span>
                    )}
                  </div>
                  <div style={{ maxHeight: 160, overflow: 'auto' }}>
                    <table style={{ width: '100%', borderCollapse: 'collapse', fontSize: 11.5, textAlign: 'left' }}>
                      <thead>
                        <tr style={{ color: 'var(--text-tertiary)', borderBottom: '1px solid var(--border-hairline)' }}>
                          {merged.columns.map(col => (
                            <th key={col} style={{ padding: '4px 8px', fontWeight: 500, whiteSpace: 'nowrap' }}>
                              {col}
                            </th>
                          ))}
                        </tr>
                      </thead>
                      <tbody className="mono">
                        {merged.rows.slice(0, 50).map((row, rIdx) => (
                          <tr key={rIdx} style={{ borderBottom: '1px solid var(--border-hairline)' }}>
                            {row.map((cell, cIdx) => (
                              <td
                                key={cIdx}
                                style={{
                                  padding: '4px 8px',
                                  maxWidth: 180,
                                  overflow: 'hidden',
                                  textOverflow: 'ellipsis',
                                  whiteSpace: 'nowrap',
                                  color: cell === null ? 'var(--text-faint)' : 'var(--text-primary)',
                                }}
                              >
                                {cell === null ? 'NULL' : typeof cell === 'object' ? JSON.stringify(cell) : String(cell)}
                              </td>
                            ))}
                          </tr>
                        ))}
                      </tbody>
                    </table>
                  </div>
                </div>
              )}
            </div>
          )}

          {exportNote && (
            <div style={{ fontSize: 11.5, color: 'var(--text-secondary)' }} role="status">
              {exportNote}
            </div>
          )}
        </div>

        <div
          className="row gap8"
          style={{
            justifyContent: 'space-between',
            alignItems: 'center',
            padding: '12px 16px',
            borderTop: '1px solid var(--border-hairline)',
            backgroundColor: 'var(--surface-subtle)',
          }}
        >
          <div className="row gap6">
            {merged.rows.length > 0 && (
              <>
                <button
                  type="button"
                  className="btn btn-secondary sm"
                  data-testid="multidb-export-csv"
                  onClick={() => {
                    void handleExportMerged('csv')
                  }}
                >
                  CSV
                </button>
                <button
                  type="button"
                  className="btn btn-secondary sm"
                  data-testid="multidb-export-json"
                  onClick={() => {
                    void handleExportMerged('json')
                  }}
                >
                  JSON
                </button>
                <button
                  type="button"
                  className="btn btn-secondary sm"
                  data-testid="multidb-export-xlsx"
                  onClick={() => {
                    void handleExportMerged('xlsx')
                  }}
                >
                  XLSX
                </button>
              </>
            )}
          </div>
          <div className="row gap8">
            <button type="button" className="btn btn-ghost sm" disabled={running} onClick={onClose}>
              {hasOutcomes ? t('sqlPro.close') : t('modals.cancel')}
            </button>
            <button
              type="button"
              className="btn btn-primary sm"
              data-testid="multidb-run-btn"
              disabled={running || selectedIds.length === 0 || !sql.trim()}
              onClick={() => {
                void handleRunAll()
              }}
            >
              {running
                ? t('sqlPro.multiDbStatusRunning')
                : execMode === 'parallel'
                  ? t('sqlPro.multiDbRunParallel')
                  : t('sqlPro.multiDbRunSerial')}
            </button>
          </div>
        </div>
      </div>
    </div>
  )
}
