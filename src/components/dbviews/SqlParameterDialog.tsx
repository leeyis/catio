import { useEffect, useState } from 'react'
import { useTranslation } from 'react-i18next'
import { Icon } from '../Icon'
import type { SqlParameterBinding, SqlParameterMode } from './sqlParameters'

export interface SqlParameterDialogProps {
  parameterNames: string[]
  bindings: Record<string, SqlParameterBinding>
  onSave: (next: Record<string, SqlParameterBinding>) => void
  onExecute: (resolved: Record<string, SqlParameterBinding>) => void
  onClose: () => void
  executeLabel?: string
}

export function SqlParameterDialog({
  parameterNames,
  bindings,
  onSave,
  onExecute,
  onClose,
  executeLabel,
}: SqlParameterDialogProps) {
  const { t } = useTranslation()
  const [draft, setDraft] = useState<Record<string, SqlParameterBinding>>(() => {
    const init: Record<string, SqlParameterBinding> = { ...bindings }
    for (const name of parameterNames) {
      if (!init[name]) init[name] = { value: '', mode: 'auto' }
    }
    return init
  })

  useEffect(() => {
    const onKey = (e: KeyboardEvent) => {
      if (e.key === 'Escape') {
        e.preventDefault()
        e.stopPropagation()
        onClose()
      }
    }
    window.addEventListener('keydown', onKey, true)
    return () => window.removeEventListener('keydown', onKey, true)
  }, [onClose])

  function updateParam(name: string, patch: Partial<SqlParameterBinding>) {
    setDraft(prev => ({
      ...prev,
      [name]: { value: prev[name]?.value ?? '', mode: prev[name]?.mode ?? 'auto', ...patch },
    }))
  }

  function handleRun() {
    onSave(draft)
    onExecute(draft)
  }

  return (
    <div
      id="modal-params"
      data-modal-backdrop="true"
      data-testid="sql-params-modal"
      role="dialog"
      aria-modal="true"
      aria-label={t('sqlPro.paramsTitle')}
      onMouseDown={e => {
        if (e.target === e.currentTarget) onClose()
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
          width: 'min(480px, calc(100vw - 32px))',
          maxHeight: 'min(80vh, 560px)',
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
            <Icon name="sliders" size={15} style={{ color: 'var(--accent-primary)' }} />
            <h3 style={{ margin: 0, fontSize: 14, fontWeight: 600, color: 'var(--text-primary)' }}>
              {t('sqlPro.paramsTitle')}
            </h3>
          </div>
          <button type="button" className="icon-btn bare" aria-label={t('sqlPro.close')} onClick={onClose}>
            <Icon name="x" size={15} />
          </button>
        </div>

        <div className="col scrollon" style={{ padding: 16, gap: 12, overflowY: 'auto' }}>
          {parameterNames.length === 0 ? (
            <div style={{ fontSize: 12.5, color: 'var(--text-tertiary)', padding: '12px 4px' }}>
              {t('sqlPro.paramsEmpty')}
            </div>
          ) : (
            parameterNames.map((name, idx) => {
              const cur = draft[name] ?? { value: '', mode: 'auto' }
              const isNull = cur.mode === 'null'
              return (
                <div key={name} className="col" style={{ gap: 5 }}>
                  <div className="row" style={{ justifyContent: 'space-between', alignItems: 'center' }}>
                    <label
                      htmlFor={`sql-param-${name}`}
                      className="mono"
                      style={{ fontSize: 12, fontWeight: 600, color: 'var(--text-primary)' }}
                    >
                      :{name}
                    </label>
                    <select
                      aria-label={`${name} ${t('sqlPro.paramMode')}`}
                      value={cur.mode ?? 'auto'}
                      onChange={e => updateParam(name, { mode: e.target.value as SqlParameterMode })}
                      style={{
                        height: 24,
                        padding: '0 24px 0 7px',
                        fontSize: 11,
                        borderRadius: 5,
                        border: '1px solid var(--border-hairline)',
                        backgroundColor: 'var(--surface-sunken)',
                        color: 'var(--text-secondary)',
                      }}
                    >
                      <option value="auto">{t('sqlPro.paramModeAuto')}</option>
                      <option value="string">{t('sqlPro.paramModeString')}</option>
                      <option value="number">{t('sqlPro.paramModeNumber')}</option>
                      <option value="null">NULL</option>
                      <option value="raw">{t('sqlPro.paramModeRaw')}</option>
                    </select>
                  </div>
                  <input
                    id={`sql-param-${name}`}
                    data-testid={`sql-param-input-${name}`}
                    className="mono"
                    autoFocus={idx === 0}
                    disabled={isNull}
                    value={isNull ? 'NULL' : cur.value}
                    placeholder={t('sqlPro.paramValuePlaceholder', { name })}
                    onChange={e => updateParam(name, { value: e.target.value })}
                    onKeyDown={e => {
                      if (e.key === 'Enter') {
                        e.preventDefault()
                        handleRun()
                      }
                    }}
                    style={{
                      height: 34,
                      padding: '0 10px',
                      borderRadius: 8,
                      border: '1px solid var(--border-hairline-alt)',
                      backgroundColor: 'var(--surface-sunken)',
                      color: 'var(--text-primary)',
                      fontSize: 12.5,
                      outline: 'none',
                    }}
                  />
                </div>
              )
            })
          )}
        </div>

        <div
          className="row gap8"
          style={{
            justifyContent: 'flex-end',
            padding: '12px 16px',
            borderTop: '1px solid var(--border-hairline)',
            backgroundColor: 'var(--surface-subtle)',
          }}
        >
          <button type="button" className="btn btn-ghost sm" onClick={onClose}>
            {t('modals.cancel')}
          </button>
          {parameterNames.length > 0 && (
            <>
              <button
                type="button"
                className="btn btn-secondary sm"
                data-testid="sql-params-save"
                onClick={() => {
                  onSave(draft)
                  onClose()
                }}
              >
                {t('sqlPro.paramsSaveOnly')}
              </button>
              <button
                type="button"
                className="btn btn-primary sm"
                data-testid="sql-params-execute"
                onClick={handleRun}
              >
                {executeLabel ?? t('sqlPro.paramsExecute')}
              </button>
            </>
          )}
        </div>
      </div>
    </div>
  )
}
