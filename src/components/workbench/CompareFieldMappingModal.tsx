/* Field mapping & per-table ignored columns modal for Data Compare (WU-12).
 * Uses `var(--backdrop-bg)`, theme CSS tokens, and `background-color` on `<select>`
 * so `--select-arrow` is preserved across Dawn / Amber / Grove. */
import { useEffect, useMemo, useState } from 'react'
import { useTranslation } from 'react-i18next'
import { Icon } from '../Icon'
import { tableStructure, dbErrMsg } from '../../services/db'
import type { StructColumn } from '../../services/types'

export interface CompareFieldMappingModalProps {
  sourceConnId: string
  sourceSchema: string
  sourceTable: string
  targetConnId: string
  targetSchema: string
  targetTable: string
  targetTableOptions: string[]
  initialColumnMappings: Record<string, string>
  initialIgnoredColumns: string[]
  onApply: (next: {
    targetTable: string
    columnMappings: Record<string, string>
    ignoredColumns: string[]
  }) => void
  onClose: () => void
}

export function CompareFieldMappingModal({
  sourceConnId,
  sourceSchema,
  sourceTable,
  targetConnId,
  targetSchema,
  targetTable,
  targetTableOptions,
  initialColumnMappings,
  initialIgnoredColumns,
  onApply,
  onClose,
}: CompareFieldMappingModalProps) {
  const { t } = useTranslation()
  const [chosenTargetTable, setChosenTargetTable] = useState(targetTable || sourceTable)
  const [srcCols, setSrcCols] = useState<StructColumn[]>([])
  const [tgtCols, setTgtCols] = useState<StructColumn[]>([])
  const [loading, setLoading] = useState(false)
  const [error, setError] = useState<string | null>(null)
  const [mappings, setMappings] = useState<Record<string, string>>({ ...initialColumnMappings })
  const [ignoredSet, setIgnoredSet] = useState<Set<string>>(() => new Set(initialIgnoredColumns))
  const [extraIgnored, setExtraIgnored] = useState('')

  useEffect(() => {
    let alive = true
    if (!sourceTable || !chosenTargetTable) {
      setSrcCols([])
      setTgtCols([])
      return
    }
    setLoading(true)
    setError(null)
    void Promise.all([
      tableStructure(sourceConnId, sourceSchema, sourceTable),
      tableStructure(targetConnId, targetSchema, chosenTargetTable),
    ])
      .then(([srcSt, tgtSt]) => {
        if (!alive) return
        setSrcCols(srcSt.columns)
        setTgtCols(tgtSt.columns)
        const srcNameSet = new Set(srcSt.columns.map(c => c.name))
        const extras = initialIgnoredColumns.filter(c => !srcNameSet.has(c))
        setExtraIgnored(extras.join(', '))
      })
      .catch(e => {
        if (alive) setError(dbErrMsg(e))
      })
      .finally(() => {
        if (alive) setLoading(false)
      })
    return () => {
      alive = false
    }
  }, [sourceConnId, sourceSchema, sourceTable, targetConnId, targetSchema, chosenTargetTable, initialIgnoredColumns])

  const tgtColNames = useMemo(() => tgtCols.map(c => c.name), [tgtCols])
  const tgtColSet = useMemo(() => new Set(tgtColNames), [tgtColNames])

  function toggleIgnore(colName: string) {
    setIgnoredSet(prev => {
      const next = new Set(prev)
      if (next.has(colName)) next.delete(colName)
      else next.add(colName)
      return next
    })
  }

  function handleReset() {
    setMappings({})
    setIgnoredSet(new Set())
    setExtraIgnored('')
  }

  function handleApply() {
    const cleanMappings: Record<string, string> = {}
    for (const col of srcCols) {
      const target = mappings[col.name]
      if (target && target !== col.name) {
        cleanMappings[col.name] = target
      }
    }
    const mergedIgnored = new Set<string>(ignoredSet)
    for (const part of extraIgnored.split(',')) {
      const trimmed = part.trim()
      if (trimmed) mergedIgnored.add(trimmed)
    }
    onApply({
      targetTable: chosenTargetTable,
      columnMappings: cleanMappings,
      ignoredColumns: [...mergedIgnored],
    })
  }

  return (
    <div
      className="db-cmp-modal-backdrop"
      data-modal-backdrop="true"
      role="dialog"
      aria-modal="true"
      aria-label={t('dataCompare.fieldMappingTitle')}
      data-testid="cmp-field-mapping-modal"
      onClick={e => {
        if (e.target === e.currentTarget) onClose()
      }}
    >
      <div className="db-cmp-modal-card" style={{ maxWidth: 640 }}>
        <div className="db-cmp-modal-head">
          <div className="row gap8" style={{ alignItems: 'center' }}>
            <Icon name="columns" size={14} style={{ color: 'var(--accent-primary)' }} />
            <strong style={{ fontSize: 13 }}>{t('dataCompare.fieldMappingTitle')}</strong>
            <span className="mono db-cmp-badge">{sourceTable}</span>
          </div>
          <button type="button" className="icon-btn" aria-label={t('dataCompare.cancel')} onClick={onClose}>
            <Icon name="x" size={14} />
          </button>
        </div>

        <div className="db-cmp-modal-body col" style={{ gap: 12 }}>
          <label className="col" style={{ gap: 4 }}>
            <span className="db-cmp-field-label">{t('dataCompare.fieldMappingTargetTable')}</span>
            <select
              className="db-cmp-select"
              data-testid="cmp-mapping-target-table"
              value={chosenTargetTable}
              onChange={e => setChosenTargetTable(e.target.value)}
            >
              {!targetTableOptions.includes(chosenTargetTable) && chosenTargetTable && (
                <option value={chosenTargetTable}>{chosenTargetTable}</option>
              )}
              {targetTableOptions.map(name => (
                <option key={name} value={name}>
                  {name}
                </option>
              ))}
            </select>
          </label>

          {loading && (
            <p role="status" className="db-cmp-muted" style={{ margin: 0, fontSize: 12 }}>
              {t('dbflow.loadingColumns')}
            </p>
          )}
          {error && (
            <div role="alert" className="row gap6" style={{ fontSize: 12, color: 'var(--danger-fg)' }}>
              <Icon name="alert-triangle" size={13} />
              <span>{error}</span>
            </div>
          )}

          {!loading && srcCols.length > 0 && (
            <div className="db-cmp-mapping-table-wrap">
              <table className="db-cmp-table">
                <thead>
                  <tr>
                    <th>{t('dataCompare.fieldMappingSrcCol')}</th>
                    <th>{t('dataCompare.fieldMappingTgtCol')}</th>
                    <th style={{ width: 72, textAlign: 'center' }}>{t('dataCompare.fieldMappingIgnore')}</th>
                  </tr>
                </thead>
                <tbody>
                  {srcCols.map(col => {
                    const isIgnored = ignoredSet.has(col.name)
                    const currentVal = mappings[col.name] ?? (tgtColSet.has(col.name) ? col.name : '')
                    return (
                      <tr key={col.name} data-ignored={isIgnored || undefined}>
                        <td className="mono">
                          <span>{col.name}</span>
                          {col.key && <span className="db-cmp-key-pill">{col.key}</span>}
                          <span className="db-cmp-col-type">{col.type}</span>
                        </td>
                        <td>
                          <select
                            className="db-cmp-select sm"
                            data-testid={`cmp-map-col:${col.name}`}
                            disabled={isIgnored}
                            value={currentVal}
                            onChange={e => {
                              const val = e.target.value
                              setMappings(prev => {
                                const next = { ...prev }
                                if (!val || val === col.name) delete next[col.name]
                                else next[col.name] = val
                                return next
                              })
                            }}
                          >
                            <option value="">{t('dataCompare.fieldMappingSkip')}</option>
                            {tgtColNames.map(tc => (
                              <option key={tc} value={tc}>
                                {tc === col.name ? t('dataCompare.fieldMappingAuto', { col: tc }) : tc}
                              </option>
                            ))}
                          </select>
                        </td>
                        <td style={{ textAlign: 'center' }}>
                          <input
                            type="checkbox"
                            data-testid={`cmp-ignore-col:${col.name}`}
                            aria-label={`${t('dataCompare.fieldMappingIgnore')} ${col.name}`}
                            disabled={col.key === 'PK'}
                            checked={isIgnored}
                            onChange={() => toggleIgnore(col.name)}
                          />
                        </td>
                      </tr>
                    )
                  })}
                </tbody>
              </table>
            </div>
          )}

          <label className="col" style={{ gap: 4 }}>
            <span className="db-cmp-field-label">{t('dataCompare.fieldMappingExtraIgnored')}</span>
            <input
              type="text"
              className="db-cmp-input mono"
              data-testid="cmp-mapping-extra-ignored"
              value={extraIgnored}
              placeholder={t('dataCompare.ignoredModalPlaceholder')}
              onChange={e => setExtraIgnored(e.target.value)}
            />
          </label>
        </div>

        <div className="db-cmp-modal-foot">
          <button type="button" className="btn btn-ghost sm" onClick={handleReset}>
            {t('dataCompare.fieldMappingReset')}
          </button>
          <div className="grow" />
          <button type="button" className="btn btn-ghost sm" onClick={onClose}>
            {t('dataCompare.cancel')}
          </button>
          <button
            type="button"
            className="btn btn-primary sm"
            data-testid="cmp-mapping-apply-btn"
            onClick={handleApply}
          >
            {t('dataCompare.apply')}
          </button>
        </div>
      </div>
    </div>
  )
}
