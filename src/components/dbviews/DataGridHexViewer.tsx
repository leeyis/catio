import { useMemo, useState } from 'react'
import { useTranslation } from 'react-i18next'
import { Icon } from '../Icon'

export interface DataGridHexViewerProps {
  bytes: Uint8Array | null
  rawValue?: unknown
  isBinary?: boolean
  baseOffset?: number
  totalBytes?: number
  maxDisplayBytes?: number
}

export function extractBytesForHex(value: unknown, isBinary = false): Uint8Array {
  if (value === null || value === undefined) return new Uint8Array(0)
  if (value instanceof Uint8Array) return value
  const text = typeof value === 'string'
    ? value
    : typeof value === 'object'
      ? JSON.stringify(value)
      : String(value)
  if ((isBinary || /^0x(?:[0-9a-f]{2})+$/i.test(text)) && /^0x(?:[0-9a-f]{2})*$/i.test(text)) {
    const clean = text.slice(2)
    const out = new Uint8Array(clean.length / 2)
    for (let i = 0; i < out.length; i++) {
      out[i] = parseInt(clean.slice(i * 2, i * 2 + 2), 16)
    }
    return out
  }
  return new TextEncoder().encode(text)
}

export function DataGridHexViewer({
  bytes,
  rawValue,
  isBinary = false,
  baseOffset = 0,
  totalBytes,
  maxDisplayBytes = 16384,
}: DataGridHexViewerProps) {
  const { t } = useTranslation()
  const [bytesPerRow, setBytesPerRow] = useState<8 | 16>(8)
  const [hexQuery, setHexQuery] = useState('')

  const data = useMemo(
    () => (bytes ? bytes : extractBytesForHex(rawValue, isBinary)),
    [bytes, rawValue, isBinary],
  )
  const slice = useMemo(
    () => (data.length > maxDisplayBytes ? data.subarray(0, maxDisplayBytes) : data),
    [data, maxDisplayBytes],
  )

  const normalizedQuery = hexQuery.replace(/[^0-9a-f]/gi, '').toLowerCase()

  const rows = useMemo(() => {
    const out: { offset: string; hex: string; ascii: string; matched: boolean }[] = []
    for (let i = 0; i < slice.length; i += bytesPerRow) {
      const offset = (baseOffset + i).toString(16).padStart(8, '0')
      const hexParts: string[] = []
      let ascii = ''
      let compactHex = ''
      for (let j = 0; j < bytesPerRow; j++) {
        if (i + j < slice.length) {
          const b = slice[i + j]
          const h = b.toString(16).padStart(2, '0')
          hexParts.push(h)
          compactHex += h
          ascii += b >= 0x20 && b <= 0x7e ? String.fromCharCode(b) : '.'
        }
      }
      const matched = normalizedQuery.length >= 2 && compactHex.includes(normalizedQuery)
      out.push({ offset, hex: hexParts.join(' '), ascii, matched })
    }
    return out
  }, [slice, bytesPerRow, baseOffset, normalizedQuery])

  return (
    <div className="col" data-testid="dg-hex-viewer" style={{ gap: 8, minHeight: 0 }}>
      <div className="row gap6" style={{ alignItems: 'center', flexWrap: 'wrap' }}>
        <div className="row gap6" style={{ flex: 1, minWidth: 110, padding: '3px 7px', borderRadius: 5, border: '1px solid var(--border-hairline)', background: 'var(--surface-subtle)' }}>
          <Icon name="search" size={11} style={{ color: 'var(--text-faint)', flex: 'none' }} />
          <input
            value={hexQuery}
            onChange={e => setHexQuery(e.target.value)}
            placeholder={t('gridPro.hexSearchPlaceholder')}
            aria-label={t('gridPro.hexSearchPlaceholder')}
            className="mono"
            style={{ flex: 1, minWidth: 0, border: 'none', outline: 'none', background: 'transparent', color: 'var(--text-primary)', fontSize: 11 }}
          />
        </div>
        <select
          aria-label={t('gridPro.hexBytesPerRow')}
          value={bytesPerRow}
          onChange={e => setBytesPerRow(Number(e.target.value) === 16 ? 16 : 8)}
          style={{
            height: 24,
            padding: '0 22px 0 6px',
            borderRadius: 5,
            border: '1px solid var(--border-hairline)',
            backgroundColor: 'var(--surface-card)',
            color: 'var(--text-primary)',
            fontSize: 11,
            outline: 'none',
          }}
        >
          <option value={8}>8 B</option>
          <option value={16}>16 B</option>
        </select>
        <span className="mono" style={{ fontSize: 10.5, color: 'var(--text-tertiary)' }}>
          {t('gridPro.hexTotalBytes', { bytes: (totalBytes ?? data.length).toLocaleString() })}
        </span>
      </div>

      {rows.length === 0 ? (
        <div style={{ padding: 12, fontSize: 11.5, color: 'var(--text-faint)', textAlign: 'center', borderRadius: 6, background: 'var(--surface-subtle)' }}>
          {t('gridPro.hexNoBytes')}
        </div>
      ) : (
        <div
          className="mono scrollon"
          data-testid="dg-hex-rows"
          style={{
            padding: 8,
            borderRadius: 6,
            background: 'var(--surface-subtle)',
            border: '1px solid var(--border-hairline)',
            overflowX: 'auto',
            maxHeight: 280,
            overflowY: 'auto',
          }}
        >
          {rows.map(row => (
            <div
              key={row.offset}
              className="db-hex-row"
              data-hex-match={row.matched ? 'true' : undefined}
              style={{
                background: row.matched ? 'var(--accent-soft)' : 'transparent',
                borderRadius: row.matched ? 3 : 0,
              }}
            >
              <span className="db-hex-off">{row.offset}</span>
              <span className="db-hex-bytes">{row.hex}</span>
              <span className="db-hex-ascii">{row.ascii}</span>
            </div>
          ))}
        </div>
      )}
    </div>
  )
}
