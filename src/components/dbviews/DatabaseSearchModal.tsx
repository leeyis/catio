import { useEffect, useRef, useState } from 'react'
import { useTranslation } from 'react-i18next'
import { Icon } from '../Icon'
import { Btn, IconBtn } from '../atoms'
import {
  searchDatabaseData,
  searchDatabaseStructure,
  cancelMetadataSearch,
  dbErrMsg,
  type DbDataSearchResult,
  type DbStructureSearchResult,
} from '../../services/db'

export interface DatabaseSearchModalProps {
  connId: string
  connName?: string
  defaultSchema?: string
  initialMode?: 'data' | 'structure'
  onClose: () => void
  onOpenTable: (schema: string, table: string) => void
  onOpenObject?: (schema: string, name: string, kind: 'view' | 'function' | 'procedure') => void
}

export function DatabaseSearchModal({
  connId,
  connName,
  defaultSchema,
  initialMode = 'data',
  onClose,
  onOpenTable,
  onOpenObject,
}: DatabaseSearchModalProps) {
  const { t } = useTranslation()
  const [mode, setMode] = useState<'data' | 'structure'>(initialMode)
  const [keyword, setKeyword] = useState('')
  const [limitPerTable, setLimitPerTable] = useState(50)
  const [running, setRunning] = useState(false)
  const [error, setError] = useState<string | null>(null)
  const [dataResult, setDataResult] = useState<DbDataSearchResult | null>(null)
  const [structResult, setStructResult] = useState<DbStructureSearchResult | null>(null)
  const execIdRef = useRef<string | null>(null)
  const inputRef = useRef<HTMLInputElement>(null)

  useEffect(() => {
    inputRef.current?.focus()
    return () => {
      if (execIdRef.current) {
        void cancelMetadataSearch(connId, execIdRef.current).catch(() => {})
      }
    }
  }, [connId])

  useEffect(() => {
    const onKey = (e: KeyboardEvent) => {
      if (e.key === 'Escape') {
        e.preventDefault()
        onClose()
      }
    }
    window.addEventListener('keydown', onKey)
    return () => window.removeEventListener('keydown', onKey)
  }, [onClose])

  async function runSearch() {
    const q = keyword.trim()
    if (!q || running) return
    const execId = `dbsearch_${Date.now()}_${Math.random().toString(36).slice(2, 7)}`
    execIdRef.current = execId
    setRunning(true)
    setError(null)
    try {
      if (mode === 'data') {
        const res = await searchDatabaseData({
          connId,
          schema: defaultSchema,
          keyword: q,
          limitPerTable,
          executionId: execId,
        })
        setDataResult(res)
      } else {
        const res = await searchDatabaseStructure({
          connId,
          schema: defaultSchema,
          keyword: q,
          executionId: execId,
        })
        setStructResult(res)
      }
    } catch (e) {
      setError(dbErrMsg(e))
    } finally {
      if (execIdRef.current === execId) execIdRef.current = null
      setRunning(false)
    }
  }

  async function cancelSearch() {
    const id = execIdRef.current
    if (!id) return
    try {
      await cancelMetadataSearch(connId, id)
    } catch {
      /* ignore cancel race */
    }
  }

  return (
    <div
      id="modal-db-search"
      data-modal-backdrop="true"
      data-testid="db-search-modal"
      onMouseDown={e => {
        if (e.target === e.currentTarget) onClose()
      }}
      style={{
        position: 'fixed',
        inset: 0,
        zIndex: 105,
        background: 'var(--backdrop-bg)',
        backdropFilter: 'blur(3px)',
        display: 'grid',
        placeItems: 'center',
        padding: 16,
      }}
    >
      <section
        role="dialog"
        aria-modal="true"
        aria-label={t('dbSearch.title')}
        className="pop-in col"
        style={{
          width: 680,
          maxWidth: '100%',
          maxHeight: '82vh',
          background: 'var(--surface-card)',
          border: '1px solid var(--border-hairline)',
          borderRadius: 16,
          boxShadow: 'var(--shadow-window)',
          overflow: 'hidden',
        }}
      >
        <div
          className="row"
          style={{
            justifyContent: 'space-between',
            alignItems: 'center',
            padding: '14px 18px',
            borderBottom: '1px solid var(--border-hairline)',
          }}
        >
          <div className="row gap8">
            <Icon name="search" size={16} style={{ color: 'var(--text-tertiary)' }} />
            <h3 style={{ margin: 0, fontSize: 15, fontWeight: 700, color: 'var(--text-primary)' }}>
              {t('dbSearch.title')}
            </h3>
            {defaultSchema && (
              <span
                className="mono"
                style={{
                  fontSize: 11,
                  padding: '2px 7px',
                  borderRadius: 6,
                  background: 'var(--surface-sunken)',
                  color: 'var(--text-tertiary)',
                }}
              >
                {connName ? `${connName} · ` : ''}
                {defaultSchema}
              </span>
            )}
          </div>
          <IconBtn name="x" size={15} variant="bare" onClick={onClose} title={t('shell.close')} />
        </div>

        <div className="col gap10" style={{ padding: '14px 18px', minHeight: 0, flex: 1, overflow: 'hidden' }}>
          {/* Dual mode tabs: Data Content vs Object Structure */}
          <div className="row gap8" style={{ alignItems: 'center', justifyContent: 'space-between' }}>
            <div
              role="tablist"
              aria-label={t('dbSearch.title')}
              className="row"
              style={{
                padding: 3,
                borderRadius: 9,
                background: 'var(--surface-sunken)',
                border: '1px solid var(--border-hairline)',
                gap: 2,
              }}
            >
              <button
                type="button"
                role="tab"
                aria-selected={mode === 'data'}
                data-testid="db-search-tab-data"
                onClick={() => setMode('data')}
                style={{
                  padding: '5px 12px',
                  borderRadius: 7,
                  fontSize: 12,
                  fontWeight: mode === 'data' ? 600 : 500,
                  background: mode === 'data' ? 'var(--surface-card)' : 'transparent',
                  color: mode === 'data' ? 'var(--text-primary)' : 'var(--text-tertiary)',
                  boxShadow: mode === 'data' ? 'var(--shadow-card)' : 'none',
                }}
              >
                {t('dbSearch.tabData')}
              </button>
              <button
                type="button"
                role="tab"
                aria-selected={mode === 'structure'}
                data-testid="db-search-tab-structure"
                onClick={() => setMode('structure')}
                style={{
                  padding: '5px 12px',
                  borderRadius: 7,
                  fontSize: 12,
                  fontWeight: mode === 'structure' ? 600 : 500,
                  background: mode === 'structure' ? 'var(--surface-card)' : 'transparent',
                  color: mode === 'structure' ? 'var(--text-primary)' : 'var(--text-tertiary)',
                  boxShadow: mode === 'structure' ? 'var(--shadow-card)' : 'none',
                }}
              >
                {t('dbSearch.tabStructure')}
              </button>
            </div>

            {mode === 'data' && (
              <label className="row gap6" style={{ fontSize: 11.5, color: 'var(--text-tertiary)' }}>
                <span>{t('dbSearch.limitPerTable')}</span>
                <select
                  aria-label={t('dbSearch.limitPerTable')}
                  value={limitPerTable}
                  onChange={e => setLimitPerTable(Number(e.target.value))}
                  style={{
                    height: 28,
                    padding: '0 28px 0 8px',
                    borderRadius: 7,
                    border: '1px solid var(--border-hairline-alt)',
                    backgroundColor: 'var(--surface-sunken)',
                    color: 'var(--text-primary)',
                    fontSize: 12,
                  }}
                >
                  {[20, 50, 100, 200].map(n => (
                    <option key={n} value={n}>
                      {n}
                    </option>
                  ))}
                </select>
              </label>
            )}
          </div>

          {/* Search input + Run / Cancel */}
          <div className="row gap8">
            <input
              ref={inputRef}
              data-testid="db-search-input"
              className="mono"
              value={keyword}
              onChange={e => setKeyword(e.target.value)}
              onKeyDown={e => {
                if (e.key === 'Enter') void runSearch()
              }}
              placeholder={
                mode === 'data' ? t('dbSearch.placeholderData') : t('dbSearch.placeholderStructure')
              }
              style={{
                flex: 1,
                height: 34,
                padding: '0 11px',
                borderRadius: 9,
                border: '1px solid var(--border-hairline-alt)',
                background: 'var(--surface-sunken)',
                color: 'var(--text-primary)',
                fontSize: 12.5,
                outline: 'none',
              }}
            />
            {running ? (
              <Btn
                variant="secondary"
                size="sm"
                icon="square"
                testId="db-search-cancel"
                onClick={() => void cancelSearch()}
              >
                {t('dbSearch.cancelSearch')}
              </Btn>
            ) : (
              <Btn
                variant="primary"
                size="sm"
                icon="search"
                testId="db-search-run"
                disabled={!keyword.trim()}
                onClick={() => void runSearch()}
              >
                {t('dbSearch.runSearch')}
              </Btn>
            )}
          </div>

          {error && (
            <div
              role="alert"
              className="row gap8"
              style={{
                padding: '8px 10px',
                borderRadius: 8,
                background: 'var(--danger-soft)',
                color: 'var(--danger-fg)',
                fontSize: 12,
              }}
            >
              <Icon name="alert-triangle" size={14} style={{ flex: 'none' }} />
              <span>{error}</span>
            </div>
          )}

          {/* Results area */}
          <div
            className="grow scrollon"
            style={{
              overflowY: 'auto',
              border: '1px solid var(--border-hairline)',
              borderRadius: 10,
              minHeight: 180,
            }}
          >
            {mode === 'data' ? (
              dataResult ? (
                dataResult.hits.length === 0 ? (
                  <div style={{ padding: 28, textAlign: 'center', fontSize: 12, color: 'var(--text-faint)' }}>
                    {dataResult.cancelled ? t('dbSearch.cancelled') : t('dbSearch.noHits')}
                  </div>
                ) : (
                  <table style={{ width: '100%', borderCollapse: 'collapse', fontSize: 12 }}>
                    <thead>
                      <tr style={{ borderBottom: '1px solid var(--border-hairline)', color: 'var(--text-tertiary)', textAlign: 'left' }}>
                        <th style={{ padding: '8px 10px', fontWeight: 600 }}>{t('dbSearch.colTable')}</th>
                        <th style={{ padding: '8px 10px', fontWeight: 600 }}>{t('dbSearch.colMatchedCols')}</th>
                        <th style={{ padding: '8px 10px', fontWeight: 600, textAlign: 'right' }}>{t('dbSearch.colRows')}</th>
                        <th style={{ padding: '8px 10px', width: 92 }} />
                      </tr>
                    </thead>
                    <tbody className="mono">
                      {dataResult.hits.map(hit => (
                        <tr
                          key={`${hit.schema}.${hit.table}`}
                          style={{ borderBottom: '1px solid var(--border-hairline)' }}
                        >
                          <td style={{ padding: '8px 10px', color: 'var(--text-primary)' }}>
                            {hit.schema ? `${hit.schema}.${hit.table}` : hit.table}
                          </td>
                          <td style={{ padding: '8px 10px', color: 'var(--text-secondary)' }}>
                            {hit.matchedColumns.join(', ') || '—'}
                          </td>
                          <td style={{ padding: '8px 10px', textAlign: 'right', color: 'var(--text-primary)' }}>
                            {hit.matchedRows}
                          </td>
                          <td style={{ padding: '6px 10px', textAlign: 'right' }}>
                            <button
                              type="button"
                              className="btn btn-ghost sm"
                              style={{ height: 24, fontSize: 11 }}
                              onClick={() => {
                                onClose()
                                onOpenTable(hit.schema, hit.table)
                              }}
                            >
                              {t('dbSearch.openTable')}
                            </button>
                          </td>
                        </tr>
                      ))}
                    </tbody>
                  </table>
                )
              ) : (
                <div style={{ padding: 28, textAlign: 'center', fontSize: 12, color: 'var(--text-faint)' }}>
                  {t('dbSearch.emptyHint')}
                </div>
              )
            ) : structResult ? (
              structResult.items.length === 0 ? (
                <div style={{ padding: 28, textAlign: 'center', fontSize: 12, color: 'var(--text-faint)' }}>
                  {structResult.cancelled ? t('dbSearch.cancelled') : t('dbSearch.noHits')}
                </div>
              ) : (
                <table style={{ width: '100%', borderCollapse: 'collapse', fontSize: 12 }}>
                  <thead>
                    <tr style={{ borderBottom: '1px solid var(--border-hairline)', color: 'var(--text-tertiary)', textAlign: 'left' }}>
                      <th style={{ padding: '8px 10px', fontWeight: 600 }}>{t('dbSearch.colObject')}</th>
                      <th style={{ padding: '8px 10px', fontWeight: 600 }}>{t('dbSearch.colKind')}</th>
                      <th style={{ padding: '8px 10px', fontWeight: 600 }}>{t('dbSearch.colMatch')}</th>
                      <th style={{ padding: '8px 10px', width: 84 }} />
                    </tr>
                  </thead>
                  <tbody className="mono">
                    {structResult.items.map((item, idx) => (
                      <tr
                        key={`${item.schema}.${item.objectName}.${item.columnName ?? idx}`}
                        style={{ borderBottom: '1px solid var(--border-hairline)' }}
                      >
                        <td style={{ padding: '8px 10px', color: 'var(--text-primary)' }}>
                          {item.schema}.{item.objectName}
                        </td>
                        <td style={{ padding: '8px 10px', color: 'var(--text-tertiary)' }}>
                          {item.objectKind}
                        </td>
                        <td style={{ padding: '8px 10px', color: 'var(--text-secondary)' }}>
                          {item.columnName ?? item.detail ?? item.objectName}
                        </td>
                        <td style={{ padding: '6px 10px', textAlign: 'right' }}>
                          <button
                            type="button"
                            className="btn btn-ghost sm"
                            style={{ height: 24, fontSize: 11 }}
                            onClick={() => {
                              onClose()
                              if (item.objectKind === 'view' && onOpenObject) {
                                onOpenObject(item.schema, item.objectName, 'view')
                              } else if (item.objectKind === 'function' && onOpenObject) {
                                onOpenObject(item.schema, item.objectName, 'function')
                              } else {
                                onOpenTable(item.schema, item.objectName)
                              }
                            }}
                          >
                            {t('dbSearch.openTarget')}
                          </button>
                        </td>
                      </tr>
                    ))}
                  </tbody>
                </table>
              )
            ) : (
              <div style={{ padding: 28, textAlign: 'center', fontSize: 12, color: 'var(--text-faint)' }}>
                {t('dbSearch.emptyHint')}
              </div>
            )}
          </div>
        </div>

        <div
          className="row"
          style={{
            justifyContent: 'space-between',
            alignItems: 'center',
            padding: '10px 18px',
            borderTop: '1px solid var(--border-hairline)',
          }}
        >
          <span className="mono" style={{ fontSize: 11, color: 'var(--text-faint)' }}>
            {mode === 'data' && dataResult
              ? t('dbSearch.summaryData', {
                  tables: dataResult.scannedTables,
                  rows: dataResult.totalMatchedRows,
                })
              : mode === 'structure' && structResult
                ? t('dbSearch.summaryStructure', { count: structResult.items.length })
                : ''}
          </span>
          <Btn variant="ghost" size="sm" onClick={onClose}>
            {t('shell.close')}
          </Btn>
        </div>
      </section>
    </div>
  )
}
