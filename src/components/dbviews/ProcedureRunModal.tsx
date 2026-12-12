import { useState } from 'react'
import { useTranslation } from 'react-i18next'
import { Btn, IconBtn } from '../atoms'
import { Icon } from '../Icon'
import { executeProcedure, dbErrMsg, type ProcedureParamValue } from '../../services/db'
import type { QueryResult } from '../../services/types'
import { useWriteGuard } from './WriteUnlockModal'

export interface ProcedureRunModalProps {
  connId: string
  connName?: string
  schema?: string
  name: string
  kind: 'procedure' | 'function'
  readOnly?: boolean
  isProduction?: boolean
  savePassword?: boolean
  onClose: () => void
}

type ParamType = 'string' | 'number' | 'boolean' | 'json' | 'null'

interface ParamRow {
  id: number
  name: string
  type: ParamType
  value: string
}

function parseParamValue(row: ParamRow): ProcedureParamValue {
  const name = row.name.trim() || undefined
  if (row.type === 'null') return { name, value: null, sqlType: 'NULL' }
  if (row.type === 'number') {
    const n = Number(row.value.trim())
    if (!Number.isFinite(n)) throw new Error(`Invalid number for parameter "${row.name || '(unnamed)'}"`)
    return { name, value: n, sqlType: 'NUMERIC' }
  }
  if (row.type === 'boolean') {
    return { name, value: row.value.trim().toLowerCase() === 'true' || row.value.trim() === '1', sqlType: 'BOOLEAN' }
  }
  if (row.type === 'json') {
    return { name, value: JSON.parse(row.value || 'null'), sqlType: 'JSON' }
  }
  return { name, value: row.value, sqlType: 'TEXT' }
}

const fieldStyle: React.CSSProperties = {
  height: 30,
  padding: '0 9px',
  borderRadius: 7,
  border: '1px solid var(--border-hairline)',
  backgroundColor: 'var(--surface-sunken)',
  color: 'var(--text-primary)',
  fontSize: 12,
  outline: 'none',
  minWidth: 0,
}

const selectStyle: React.CSSProperties = {
  height: 30,
  padding: '0 24px 0 8px',
  borderRadius: 7,
  border: '1px solid var(--border-hairline)',
  backgroundColor: 'var(--surface-card)',
  color: 'var(--text-primary)',
  fontSize: 12,
  outline: 'none',
}

export function ProcedureRunModal({
  connId,
  connName,
  schema,
  name,
  kind,
  readOnly,
  isProduction,
  savePassword,
  onClose,
}: ProcedureRunModalProps) {
  const { t } = useTranslation()
  const guard = useWriteGuard()
  const [params, setParams] = useState<ParamRow[]>([])
  const [nextId, setNextId] = useState(1)
  const [running, setRunning] = useState(false)
  const [error, setError] = useState<string | null>(null)
  const [result, setResult] = useState<QueryResult | null>(null)

  const qualified = schema ? `${schema}.${name}` : name

  function addParam() {
    const id = nextId
    setNextId(id + 1)
    setParams(prev => [...prev, { id, name: `p${id}`, type: 'string', value: '' }])
  }

  function updateParam(id: number, patch: Partial<ParamRow>) {
    setParams(prev => prev.map(p => (p.id === id ? { ...p, ...patch } : p)))
  }

  function removeParam(id: number) {
    setParams(prev => prev.filter(p => p.id !== id))
  }

  async function run() {
    if (running) return
    setError(null)
    let parsed: ProcedureParamValue[]
    try {
      parsed = params.map(parseParamValue)
    } catch (e) {
      setError(dbErrMsg(e))
      return
    }
    setRunning(true)
    try {
      const outcome = await guard.runGuarded(
        {
          connId,
          connName,
          actionLabel: `${t('dbviews.objExecute')} ${qualified}`,
          risk: 'standard',
          readOnly,
          isProduction,
          savePassword,
        },
        () => executeProcedure(connId, { schema, name, kind, params: parsed }),
      )
      if (!outcome.executed) return
      setResult(outcome.result ?? null)
    } catch (e) {
      setError(dbErrMsg(e))
    } finally {
      setRunning(false)
    }
  }

  return (
    <div
      data-testid="procedure-run-modal"
      data-modal-backdrop="true"
      onClick={() => !running && onClose()}
      style={{
        position: 'fixed',
        inset: 0,
        zIndex: 110,
        background: 'var(--backdrop-bg)',
        backdropFilter: 'blur(3px)',
        display: 'grid',
        placeItems: 'center',
      }}
    >
      <div
        onClick={e => e.stopPropagation()}
        className="pop-in"
        style={{
          width: 620,
          maxWidth: 'calc(100vw - 48px)',
          maxHeight: '82vh',
          background: 'var(--surface-card)',
          borderRadius: 16,
          border: '1px solid var(--border-hairline)',
          boxShadow: 'var(--shadow-window)',
          display: 'flex',
          flexDirection: 'column',
          overflow: 'hidden',
        }}
      >
        <div
          className="row"
          style={{
            justifyContent: 'space-between',
            alignItems: 'center',
            padding: '15px 18px 12px',
            borderBottom: '1px solid var(--border-hairline)',
            flex: 'none',
          }}
        >
          <div className="row gap8" style={{ minWidth: 0 }}>
            <Icon name="play" size={15} style={{ color: 'var(--accent-primary)', flex: 'none' }} />
            <span className="mono ell" style={{ fontSize: 14, fontWeight: 700, color: 'var(--text-primary)' }}>
              {t('dbviews.procRunTitle', { name: qualified })}
            </span>
          </div>
          <IconBtn name="x" size={16} variant="bare" onClick={() => !running && onClose()} />
        </div>

        <div className="col scrollon" style={{ gap: 12, padding: '14px 18px', overflowY: 'auto', flex: 1, minHeight: 0 }}>
          <div className="row" style={{ justifyContent: 'space-between', alignItems: 'center' }}>
            <span style={{ fontSize: 11.5, color: 'var(--text-tertiary)' }}>{t('dbviews.procSqlPreview')}</span>
            <Btn size="sm" variant="secondary" icon="plus" testId="proc-add-param" onClick={addParam}>
              {t('dbviews.procAddParam')}
            </Btn>
          </div>

          {params.length === 0 ? (
            <div
              style={{
                padding: '14px 12px',
                borderRadius: 8,
                border: '1px dashed var(--border-hairline)',
                background: 'var(--surface-subtle)',
                color: 'var(--text-tertiary)',
                fontSize: 12,
                textAlign: 'center',
              }}
            >
              {t('dbviews.procNoParams')}
            </div>
          ) : (
            <div className="col" style={{ gap: 8 }}>
              {params.map((row, idx) => (
                <div key={row.id} className="row gap6" style={{ alignItems: 'center' }}>
                  <span className="mono" style={{ fontSize: 11, color: 'var(--text-faint)', width: 20, textAlign: 'right' }}>
                    {idx + 1}
                  </span>
                  <input
                    data-testid={`proc-param-name-${idx}`}
                    placeholder={t('dbviews.procParamName')}
                    value={row.name}
                    onChange={e => updateParam(row.id, { name: e.target.value })}
                    style={{ ...fieldStyle, width: 120, flex: 'none' }}
                  />
                  <select
                    data-testid={`proc-param-type-${idx}`}
                    aria-label={t('dbviews.procParamType')}
                    value={row.type}
                    onChange={e => updateParam(row.id, { type: e.target.value as ParamType })}
                    style={{ ...selectStyle, width: 108, flex: 'none' }}
                  >
                    <option value="string">STRING</option>
                    <option value="number">NUMBER</option>
                    <option value="boolean">BOOLEAN</option>
                    <option value="json">JSON</option>
                    <option value="null">{t('dbviews.procParamNull')}</option>
                  </select>
                  <input
                    data-testid={`proc-param-val-${idx}`}
                    placeholder={row.type === 'null' ? 'NULL' : t('dbviews.procParamValue')}
                    disabled={row.type === 'null'}
                    value={row.type === 'null' ? '' : row.value}
                    onChange={e => updateParam(row.id, { value: e.target.value })}
                    onKeyDown={e => { if (e.key === 'Enter') void run() }}
                    style={{ ...fieldStyle, flex: 1, opacity: row.type === 'null' ? 0.55 : 1 }}
                  />
                  <IconBtn name="x" size={13} variant="bare" onClick={() => removeParam(row.id)} />
                </div>
              ))}
            </div>
          )}

          {error && (
            <div
              role="alert"
              className="row gap6"
              style={{
                padding: '9px 12px',
                borderRadius: 9,
                border: '1px solid var(--danger-border)',
                background: 'var(--danger-soft)',
                color: 'var(--danger-fg)',
                fontSize: 12,
              }}
            >
              <Icon name="alert-triangle" size={14} style={{ flex: 'none' }} />
              <span>{error}</span>
            </div>
          )}

          {result && (
            <div
              data-testid="proc-run-result"
              className="col"
              style={{
                gap: 6,
                borderRadius: 9,
                border: '1px solid var(--border-hairline)',
                background: 'var(--surface-subtle)',
                overflow: 'hidden',
              }}
            >
              <div
                className="row gap8"
                style={{
                  padding: '7px 10px',
                  borderBottom: '1px solid var(--border-hairline)',
                  fontSize: 11.5,
                  color: 'var(--text-secondary)',
                }}
              >
                <Icon name="check" size={13} style={{ color: 'var(--signal-green)' }} />
                <span>
                  {result.columns.length > 0
                    ? t('dbviews.procResultRows', { count: result.rows.length })
                    : t('dbviews.rowsAffected', { count: result.rowsAffected ?? 0 })}
                </span>
              </div>
              {result.columns.length > 0 && (
                <div style={{ overflow: 'auto', maxHeight: 200 }}>
                  <table style={{ width: '100%', borderCollapse: 'collapse', fontSize: 12 }}>
                    <thead>
                      <tr>
                        {result.columns.map(c => (
                          <th
                            key={c.name}
                            className="mono"
                            style={{
                              textAlign: 'left',
                              padding: '6px 10px',
                              fontSize: 11,
                              color: 'var(--text-tertiary)',
                              borderBottom: '1px solid var(--border-hairline)',
                              background: 'var(--surface-card)',
                            }}
                          >
                            {c.name}
                          </th>
                        ))}
                      </tr>
                    </thead>
                    <tbody>
                      {result.rows.slice(0, 50).map((row, ri) => (
                        <tr key={ri}>
                          {row.map((cell, ci) => (
                            <td
                              key={ci}
                              className="mono"
                              style={{
                                padding: '5px 10px',
                                borderBottom: '1px solid var(--border-hairline)',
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
              )}
            </div>
          )}
        </div>

        <div
          className="row gap8"
          style={{
            justifyContent: 'flex-end',
            padding: '12px 18px',
            borderTop: '1px solid var(--border-hairline)',
            flex: 'none',
          }}
        >
          <Btn variant="ghost" onClick={onClose} disabled={running}>
            {t('dbviews.cancel')}
          </Btn>
          <Btn testId="proc-run-submit" variant="primary" icon="play" onClick={() => void run()} disabled={running}>
            {running ? t('dbviews.procRunning') : t('dbviews.procRunBtn')}
          </Btn>
        </div>
      </div>
    </div>
  )
}
