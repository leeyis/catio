import { useMemo, useState } from 'react'
import { useTranslation } from 'react-i18next'
import { Btn, IconBtn } from '../atoms'
import type { BinaryCell } from '../../services/types'
import { copyDialectFor, type KeyOverride } from './copySql'
import {
  EXTRACTOR_PRESETS,
  extractGridRows,
  type ExtractorFormat,
} from './gridExtractors'

export interface DataGridExtractorModalProps {
  columns: string[]
  rows: unknown[][]
  table?: string
  schema?: string
  engine?: string
  pk?: string[]
  keyOverride?: KeyOverride
  binaryCells?: BinaryCell[]
  onCopy: (text: string) => void
  onClose: () => void
}

/**
 * Custom copy extractor modal (CSV / TSV / SQL INSERT / SQL UPDATE / JSON / Markdown / Custom template).
 * Reuses `copySql.ts` under the hood and strictly adheres to Catio theme tokens and `--select-arrow`.
 */
export function DataGridExtractorModal({
  columns,
  rows,
  table,
  schema,
  engine,
  pk = [],
  keyOverride,
  binaryCells = [],
  onCopy,
  onClose,
}: DataGridExtractorModalProps) {
  const { t } = useTranslation()
  const [format, setFormat] = useState<ExtractorFormat>('csv')
  const [includeHeaders, setIncludeHeaders] = useState(true)
  const [jsonLines, setJsonLines] = useState(false)
  const [prefix, setPrefix] = useState('')
  const [rowTemplate, setRowTemplate] = useState(() =>
    columns.length > 0 ? `(${columns.map(c => `{{${c}}}`).join(', ')})` : '',
  )
  const [rowSeparator, setRowSeparator] = useState(',\n')
  const [suffix, setSuffix] = useState('')
  const [nullToken, setNullToken] = useState('NULL')

  const dialect = useMemo(() => copyDialectFor(engine), [engine])

  const previewText = useMemo(() => {
    try {
      return extractGridRows({
        format,
        columns,
        rows,
        includeHeaders,
        table: table || 'table',
        schema,
        dialect,
        pk,
        keyOverride,
        binaryCells,
        jsonLines,
        customTemplate: {
          prefix,
          rowTemplate,
          rowSeparator,
          suffix,
          nullToken,
        },
      })
    } catch (e) {
      return e instanceof Error ? e.message : String(e)
    }
  }, [
    format,
    columns,
    rows,
    includeHeaders,
    table,
    schema,
    dialect,
    pk,
    keyOverride,
    binaryCells,
    jsonLines,
    prefix,
    rowTemplate,
    rowSeparator,
    suffix,
    nullToken,
  ])

  const canCopy = previewText.length > 0

  return (
    <div
      data-modal-backdrop="true"
      data-testid="dg-extractor-modal"
      onClick={onClose}
      style={{
        position: 'fixed',
        inset: 0,
        zIndex: 90,
        background: 'var(--backdrop-bg)',
        backdropFilter: 'blur(3px)',
        display: 'grid',
        placeItems: 'center',
      }}
    >
      <div
        role="dialog"
        aria-modal="true"
        aria-label={t('gridEdit.extractorTitle')}
        className="pop-in"
        onClick={e => e.stopPropagation()}
        style={{
          width: 600,
          maxWidth: '92vw',
          maxHeight: '86vh',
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
            padding: '16px 20px 12px',
            borderBottom: '1px solid var(--border-hairline)',
          }}
        >
          <div className="col" style={{ gap: 2 }}>
            <span style={{ fontSize: 15, fontWeight: 700, color: 'var(--text-primary)' }}>
              {t('gridEdit.extractorTitle')}
            </span>
            <span style={{ fontSize: 11.5, color: 'var(--text-tertiary)' }}>
              {t('gridEdit.extractorSubtitle', { count: rows.length })}
            </span>
          </div>
          <IconBtn name="x" size={16} variant="bare" onClick={onClose} />
        </div>

        <div className="col scrollon" style={{ gap: 12, padding: '14px 20px', overflowY: 'auto' }}>
          <div className="row gap8" style={{ flexWrap: 'wrap', alignItems: 'center' }}>
            <label
              htmlFor="dg-extractor-format"
              style={{ fontSize: 12, fontWeight: 600, color: 'var(--text-secondary)' }}
            >
              {t('gridEdit.extractorFormat')}
            </label>
            <select
              id="dg-extractor-format"
              data-testid="dg-extractor-format"
              value={format}
              onChange={e => setFormat(e.target.value as ExtractorFormat)}
              style={{
                height: 30,
                padding: '0 28px 0 9px',
                borderRadius: 7,
                border: '1px solid var(--border-hairline-alt)',
                backgroundColor: 'var(--surface-subtle)',
                color: 'var(--text-primary)',
                fontSize: 12.5,
                outline: 'none',
              }}
            >
              {EXTRACTOR_PRESETS.map(p => (
                <option key={p.id} value={p.id}>{t(p.labelKey)}</option>
              ))}
            </select>

            {(format === 'csv' || format === 'tsv') && (
              <label className="row gap6" style={{ fontSize: 12, color: 'var(--text-secondary)', cursor: 'pointer' }}>
                <input
                  type="checkbox"
                  checked={includeHeaders}
                  onChange={e => setIncludeHeaders(e.target.checked)}
                />
                <span>{t('gridEdit.extractorIncludeHeaders')}</span>
              </label>
            )}

            {format === 'json' && (
              <label className="row gap6" style={{ fontSize: 12, color: 'var(--text-secondary)', cursor: 'pointer' }}>
                <input
                  type="checkbox"
                  checked={jsonLines}
                  onChange={e => setJsonLines(e.target.checked)}
                />
                <span>{t('gridEdit.extractorJsonLines')}</span>
              </label>
            )}
          </div>

          {format === 'custom' && (
            <div
              className="col"
              style={{
                gap: 8,
                padding: 12,
                borderRadius: 10,
                border: '1px solid var(--border-hairline)',
                background: 'var(--surface-subtle)',
              }}
            >
              <span style={{ fontSize: 11, color: 'var(--text-tertiary)' }}>
                {t('gridEdit.extractorTemplateHint')}
              </span>
              <div className="col" style={{ gap: 4 }}>
                <label style={{ fontSize: 11.5, fontWeight: 600, color: 'var(--text-secondary)' }}>
                  {t('gridEdit.extractorRowTemplate')}
                </label>
                <input
                  data-testid="dg-extractor-row-template"
                  className="mono"
                  value={rowTemplate}
                  onChange={e => setRowTemplate(e.target.value)}
                  style={{
                    height: 30,
                    padding: '0 8px',
                    borderRadius: 6,
                    border: '1px solid var(--border-hairline)',
                    background: 'var(--surface-card)',
                    color: 'var(--text-primary)',
                    fontSize: 12,
                    outline: 'none',
                  }}
                />
              </div>
              <div className="row gap8">
                <div className="col grow" style={{ gap: 4 }}>
                  <label style={{ fontSize: 11, color: 'var(--text-tertiary)' }}>{t('gridEdit.extractorPrefix')}</label>
                  <input
                    className="mono"
                    value={prefix}
                    onChange={e => setPrefix(e.target.value)}
                    style={{ height: 28, padding: '0 8px', borderRadius: 6, border: '1px solid var(--border-hairline)', background: 'var(--surface-card)', color: 'var(--text-primary)', fontSize: 12, outline: 'none' }}
                  />
                </div>
                <div className="col grow" style={{ gap: 4 }}>
                  <label style={{ fontSize: 11, color: 'var(--text-tertiary)' }}>{t('gridEdit.extractorSeparator')}</label>
                  <input
                    className="mono"
                    value={rowSeparator}
                    onChange={e => setRowSeparator(e.target.value)}
                    style={{ height: 28, padding: '0 8px', borderRadius: 6, border: '1px solid var(--border-hairline)', background: 'var(--surface-card)', color: 'var(--text-primary)', fontSize: 12, outline: 'none' }}
                  />
                </div>
                <div className="col grow" style={{ gap: 4 }}>
                  <label style={{ fontSize: 11, color: 'var(--text-tertiary)' }}>{t('gridEdit.extractorSuffix')}</label>
                  <input
                    className="mono"
                    value={suffix}
                    onChange={e => setSuffix(e.target.value)}
                    style={{ height: 28, padding: '0 8px', borderRadius: 6, border: '1px solid var(--border-hairline)', background: 'var(--surface-card)', color: 'var(--text-primary)', fontSize: 12, outline: 'none' }}
                  />
                </div>
                <div className="col" style={{ width: 90, gap: 4 }}>
                  <label style={{ fontSize: 11, color: 'var(--text-tertiary)' }}>{t('gridEdit.extractorNullToken')}</label>
                  <input
                    className="mono"
                    value={nullToken}
                    onChange={e => setNullToken(e.target.value)}
                    style={{ height: 28, padding: '0 8px', borderRadius: 6, border: '1px solid var(--border-hairline)', background: 'var(--surface-card)', color: 'var(--text-primary)', fontSize: 12, outline: 'none' }}
                  />
                </div>
              </div>
            </div>
          )}

          <div className="col" style={{ gap: 5 }}>
            <span style={{ fontSize: 11.5, fontWeight: 600, color: 'var(--text-secondary)' }}>
              {t('gridEdit.extractorPreview')}
            </span>
            <pre
              data-testid="dg-extractor-preview"
              className="mono scrollon"
              style={{
                margin: 0,
                padding: '10px 12px',
                borderRadius: 10,
                border: '1px solid var(--border-hairline-alt)',
                background: 'var(--surface-sunken)',
                color: 'var(--text-primary)',
                fontSize: 12,
                lineHeight: 1.55,
                maxHeight: 220,
                minHeight: 84,
                overflow: 'auto',
                whiteSpace: 'pre-wrap',
                wordBreak: 'break-all',
              }}
            >
              {previewText || t('gridEdit.extractorEmpty')}
            </pre>
          </div>
        </div>

        <div
          className="row gap8"
          style={{
            justifyContent: 'flex-end',
            padding: '12px 20px 16px',
            borderTop: '1px solid var(--border-hairline)',
          }}
        >
          <Btn variant="ghost" onClick={onClose}>{t('dbviews.cancel')}</Btn>
          <Btn
            variant="primary"
            icon="copy"
            disabled={!canCopy}
            onClick={() => {
              onCopy(previewText)
              onClose()
            }}
          >
            {t('gridEdit.extractorCopyAction')}
          </Btn>
        </div>
      </div>
    </div>
  )
}
