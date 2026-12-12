import { useMemo, useState } from 'react'
import { useTranslation } from 'react-i18next'
import { Icon } from '../Icon'
import type { ResultColumn } from '../../services/types'
import type { ColumnFormatConfig, ColumnFormatKind } from './columnFormatter'

export interface DataGridColumnFinderProps {
  columns: readonly ResultColumn[]
  hiddenCols: ReadonlySet<string>
  formatters: Record<string, ColumnFormatConfig>
  onToggleVisibility: (columnName: string) => void
  onLocateColumn: (columnName: string) => void
  onMoveColumn: (columnName: string, delta: -1 | 1) => void
  onFormatterChange: (columnName: string, config: ColumnFormatConfig | null) => void
  onResetLayout?: () => void
}

const FORMAT_OPTIONS: { value: ColumnFormatKind; labelKey: string }[] = [
  { value: 'raw', labelKey: 'gridPro.fmtRaw' },
  { value: 'unix-s', labelKey: 'gridPro.fmtUnixS' },
  { value: 'unix-ms', labelKey: 'gridPro.fmtUnixMs' },
  { value: 'date-template', labelKey: 'gridPro.fmtDateTemplate' },
  { value: 'binary-hex', labelKey: 'gridPro.fmtBinaryHex' },
  { value: 'binary-base64', labelKey: 'gridPro.fmtBinaryBase64' },
  { value: 'binary-utf8', labelKey: 'gridPro.fmtBinaryUtf8' },
]

export function DataGridColumnFinder({
  columns,
  hiddenCols,
  formatters,
  onToggleVisibility,
  onLocateColumn,
  onMoveColumn,
  onFormatterChange,
  onResetLayout,
}: DataGridColumnFinderProps) {
  const { t } = useTranslation()
  const [query, setQuery] = useState('')

  const filtered = useMemo(() => {
    const q = query.trim().toLowerCase()
    if (!q) return columns
    return columns.filter(
      c =>
        c.name.toLowerCase().includes(q) ||
        c.type.toLowerCase().includes(q) ||
        (c.comment ?? '').toLowerCase().includes(q),
    )
  }, [columns, query])

  return (
    <div className="col" data-testid="dg-column-finder" style={{ padding: 10, gap: 8, minHeight: 0, flex: 1 }}>
      <div className="row gap6" style={{ padding: '5px 8px', borderRadius: 6, border: '1px solid var(--border-hairline)', background: 'var(--surface-subtle)' }}>
        <Icon name="search" size={12} style={{ color: 'var(--text-faint)', flex: 'none' }} />
        <input
          value={query}
          onChange={e => setQuery(e.target.value)}
          placeholder={t('gridPro.colFinderSearch')}
          aria-label={t('gridPro.colFinderSearch')}
          style={{ flex: 1, minWidth: 0, border: 'none', outline: 'none', background: 'transparent', color: 'var(--text-primary)', fontSize: 12 }}
        />
        {query && (
          <button type="button" className="icon-btn bare" style={{ width: 18, height: 18 }} onClick={() => setQuery('')}>
            <Icon name="x" size={11} />
          </button>
        )}
      </div>

      <div className="col scrollon" style={{ flex: 1, minHeight: 0, overflowY: 'auto', gap: 4 }}>
        {filtered.map((col, idx) => {
          const isVisible = !hiddenCols.has(col.name)
          const fmt = formatters[col.name]?.kind ?? 'raw'
          const origIdx = columns.findIndex(c => c.name === col.name)
          return (
            <div
              key={col.name}
              data-testid="dg-col-finder-item"
              className="col"
              style={{
                padding: '7px 8px',
                borderRadius: 6,
                border: '1px solid var(--border-hairline)',
                background: 'var(--surface-subtle)',
                gap: 5,
              }}
            >
              <div className="row gap6" style={{ alignItems: 'center' }}>
                <button
                  type="button"
                  className="icon-btn bare"
                  title={isVisible ? t('dbviews.columnVisibility') : t('dbviews.showAllColumns')}
                  aria-pressed={isVisible}
                  style={{ width: 20, height: 20, flex: 'none', color: isVisible ? 'var(--accent-primary)' : 'var(--text-faint)' }}
                  onClick={() => onToggleVisibility(col.name)}
                >
                  <Icon name={isVisible ? 'eye' : 'eye-off'} size={12} />
                </button>
                <button
                  type="button"
                  className="row gap6"
                  title={t('gridPro.colFinderLocate')}
                  onClick={() => onLocateColumn(col.name)}
                  style={{
                    flex: 1,
                    minWidth: 0,
                    border: 'none',
                    background: 'transparent',
                    padding: 0,
                    cursor: 'pointer',
                    textAlign: 'left',
                    color: isVisible ? 'var(--text-primary)' : 'var(--text-faint)',
                  }}
                >
                  <span className="mono ell" style={{ fontSize: 12, fontWeight: 550 }}>{col.name}</span>
                  {col.pk && <span className="mono" style={{ fontSize: 9.5, color: 'var(--signal-amber)', fontWeight: 700 }}>PK</span>}
                  {col.fk && <span className="mono" style={{ fontSize: 9.5, color: 'var(--text-tertiary)', fontWeight: 600 }}>FK</span>}
                </button>
                <span className="mono ell" style={{ fontSize: 10.5, color: 'var(--text-tertiary)', maxWidth: 80 }} title={col.type}>
                  {col.type}
                </span>
                <button
                  type="button"
                  className="icon-btn bare"
                  title={t('gridPro.colFinderMoveUp')}
                  disabled={origIdx <= 0}
                  style={{ width: 18, height: 18 }}
                  onClick={() => onMoveColumn(col.name, -1)}
                >
                  <Icon name="chevron-up" size={11} />
                </button>
                <button
                  type="button"
                  className="icon-btn bare"
                  title={t('gridPro.colFinderMoveDown')}
                  disabled={origIdx < 0 || origIdx >= columns.length - 1}
                  style={{ width: 18, height: 18 }}
                  onClick={() => onMoveColumn(col.name, 1)}
                >
                  <Icon name="chevron-down" size={11} />
                </button>
              </div>
              <div className="row gap6" style={{ alignItems: 'center' }}>
                <span style={{ fontSize: 10.5, color: 'var(--text-tertiary)', flex: 'none' }}>{t('gridPro.colFinderFormat')}</span>
                <select
                  aria-label={`${col.name} ${t('gridPro.colFinderFormat')}`}
                  value={fmt}
                  onChange={e => {
                    const kind = e.target.value as ColumnFormatKind
                    onFormatterChange(col.name, kind === 'raw' ? null : { kind, template: formatters[col.name]?.template })
                  }}
                  style={{
                    flex: 1,
                    height: 24,
                    padding: '0 24px 0 6px',
                    borderRadius: 5,
                    border: '1px solid var(--border-hairline)',
                    backgroundColor: 'var(--surface-card)',
                    color: 'var(--text-primary)',
                    fontSize: 11,
                    outline: 'none',
                  }}
                >
                  {FORMAT_OPTIONS.map(opt => (
                    <option key={`${idx}-${opt.value}`} value={opt.value}>{t(opt.labelKey)}</option>
                  ))}
                </select>
              </div>
              {fmt === 'date-template' && (
                <input
                  value={formatters[col.name]?.template ?? 'YYYY-MM-DD HH:mm:ss'}
                  onChange={e => onFormatterChange(col.name, { kind: 'date-template', template: e.target.value })}
                  placeholder="YYYY-MM-DD HH:mm:ss"
                  className="mono"
                  style={{
                    height: 24,
                    padding: '0 7px',
                    borderRadius: 5,
                    border: '1px solid var(--border-hairline)',
                    background: 'var(--surface-card)',
                    color: 'var(--text-primary)',
                    fontSize: 11,
                    outline: 'none',
                  }}
                />
              )}
            </div>
          )
        })}
      </div>

      {onResetLayout && (
        <div className="row" style={{ justifyContent: 'flex-end', paddingTop: 4, borderTop: '1px solid var(--border-hairline)' }}>
          <button type="button" className="btn btn-ghost sm" style={{ height: 24, fontSize: 11 }} onClick={onResetLayout}>
            <Icon name="rotate-ccw" size={12} />
            {t('gridPro.resetColumnLayout')}
          </button>
        </div>
      )}
    </div>
  )
}
