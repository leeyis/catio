import { useEffect, useLayoutEffect, useRef, useState } from 'react'
import { useTranslation } from 'react-i18next'
import { Icon } from '../Icon'
import { fetchFkPreview, dbErrMsg } from '../../services/db'
import { copyTextToClipboard } from '../../services/clipboard'
import type { QueryResult, StructFk } from '../../services/types'
import { quoteSqlIdent, escapeSqlStringLiteral } from './gridFilter'

export interface ParsedFkTarget {
  refSchema?: string
  refTable: string
  keyPairs: [string, unknown][]
}

/**
 * Parse a `StructFk.ref` string (formats: `schema.table.col`, `schema.table(col)`, `table.col`, `table(col)`)
 * into `{ refSchema, refTable, refCol }`.
 */
export function parseFkReference(
  ref: string,
  fallbackSchema?: string,
): { refSchema?: string; refTable: string; refCol: string } | null {
  const trimmed = ref.trim()
  if (!trimmed) return null
  const parenMatch = /^(?:([^.(\s]+)\.)?([^.(\s]+)\(([^)]+)\)$/.exec(trimmed)
  if (parenMatch) {
    const refSchema = parenMatch[1] || fallbackSchema
    const refTable = parenMatch[2]
    const refCol = parenMatch[3].split(',')[0]?.trim() || 'id'
    return { refSchema, refTable, refCol }
  }
  const parts = trimmed.split('.').map(s => s.trim()).filter(Boolean)
  if (parts.length >= 3) {
    return { refSchema: parts[0], refTable: parts[1], refCol: parts[2] }
  }
  if (parts.length === 2) {
    return { refSchema: fallbackSchema, refTable: parts[0], refCol: parts[1] }
  }
  return null
}

/**
 * Resolve all foreign-key column/value pairs (supporting composite FKs grouped by constraint name
 * or shared target table) for a clicked FK column in a row.
 */
export function resolveFkTargetForColumn(
  columnName: string,
  value: unknown,
  fks: readonly StructFk[] | undefined,
  rowColumns: readonly { name: string }[],
  rowValues: readonly unknown[],
  fallbackSchema?: string,
): ParsedFkTarget {
  const list = fks ?? []
  const direct = list.find(fk => fk.col === columnName)
  if (direct) {
    const parsed = parseFkReference(direct.ref, fallbackSchema)
    if (parsed) {
      const siblings = direct.name
        ? list.filter(fk => fk.name === direct.name)
        : [direct]
      const keyPairs: [string, unknown][] = []
      for (const fk of siblings) {
        const p = parseFkReference(fk.ref, fallbackSchema)
        if (!p) continue
        const ci = rowColumns.findIndex(c => c.name === fk.col)
        const v = fk.col === columnName ? value : (ci >= 0 ? rowValues[ci] : null)
        keyPairs.push([p.refCol, v ?? null])
      }
      if (keyPairs.length > 0) {
        return { refSchema: parsed.refSchema, refTable: parsed.refTable, keyPairs }
      }
    }
  }
  // Fallback heuristic when tableStructure FK metadata wasn't supplied (e.g. demo orders.customer_id)
  const inferredTable = columnName.endsWith('_id') ? `${columnName.slice(0, -3)}s` : `${columnName}_ref`
  return {
    refSchema: fallbackSchema,
    refTable: inferredTable,
    keyPairs: [['id', value ?? null]],
  }
}

export interface ForeignKeyPreviewPopoverProps {
  connId?: string
  engine?: string
  target: ParsedFkTarget
  anchorRect: { left: number; top: number; bottom: number; right: number }
  onOpenTable?: (target: { schema?: string; table: string; whereClause: string }) => void
  onClose: () => void
}

function cellPreviewText(v: unknown): string {
  if (v === null || v === undefined) return 'NULL'
  if (typeof v === 'object') {
    try { return JSON.stringify(v) } catch { return String(v) }
  }
  const s = String(v)
  return s.length > 96 ? s.slice(0, 96) + '…' : s
}

function buildFkWhere(keyPairs: [string, unknown][], engine?: string): string {
  return keyPairs
    .map(([col, val]) => {
      const q = quoteSqlIdent(col, engine)
      if (val === null || val === undefined) return `${q} IS NULL`
      if (typeof val === 'number' && Number.isFinite(val)) return `${q} = ${val}`
      return `${q} = ${escapeSqlStringLiteral(String(val), engine)}`
    })
    .join(' AND ')
}

export function ForeignKeyPreviewPopover({
  connId,
  engine,
  target,
  anchorRect,
  onOpenTable,
  onClose,
}: ForeignKeyPreviewPopoverProps) {
  const { t } = useTranslation()
  const popRef = useRef<HTMLDivElement>(null)
  const [loading, setLoading] = useState(false)
  const [error, setError] = useState<string | null>(null)
  const [result, setResult] = useState<QueryResult | null>(null)
  const [copied, setCopied] = useState(false)
  const [pos, setPos] = useState({ left: anchorRect.left, top: anchorRect.bottom + 6 })

  const qualifiedLabel = target.refSchema ? `${target.refSchema}.${target.refTable}` : target.refTable
  const keySummary = target.keyPairs.map(([k, v]) => `${k}=${v == null ? 'NULL' : String(v)}`).join(', ')
  const whereSql = buildFkWhere(target.keyPairs, engine)

  useEffect(() => {
    if (!connId) {
      setResult(null)
      setLoading(false)
      setError(null)
      return
    }
    let cancelled = false
    setLoading(true)
    setError(null)
    void fetchFkPreview(connId, target.refSchema, target.refTable, target.keyPairs)
      .then(res => {
        if (!cancelled) setResult(res)
      })
      .catch(err => {
        if (!cancelled) setError(dbErrMsg(err))
      })
      .finally(() => {
        if (!cancelled) setLoading(false)
      })
    return () => {
      cancelled = true
    }
  }, [connId, target.refSchema, target.refTable, JSON.stringify(target.keyPairs)])

  useLayoutEffect(() => {
    const el = popRef.current
    const width = el?.offsetWidth || 304
    const height = el?.offsetHeight || 220
    const vw = typeof window !== 'undefined' ? window.innerWidth : 1280
    const vh = typeof window !== 'undefined' ? window.innerHeight : 800
    const left = Math.max(8, Math.min(anchorRect.left, vw - width - 12))
    let top = anchorRect.bottom + 6
    if (top + height > vh - 12) {
      top = Math.max(8, anchorRect.top - height - 6)
    }
    setPos({ left, top })
  }, [anchorRect, loading, result, error])

  useEffect(() => {
    function onKey(e: KeyboardEvent) {
      if (e.key === 'Escape') {
        e.stopPropagation()
        onClose()
      }
    }
    document.addEventListener('keydown', onKey)
    return () => document.removeEventListener('keydown', onKey)
  }, [onClose])

  const row = result?.rows?.[0] ?? null
  const fields = row && result
    ? result.columns.map((col, idx) => ({ name: col.name, value: row[idx] }))
    : []

  function handleOpenTarget() {
    if (onOpenTable) {
      onOpenTable({ schema: target.refSchema, table: target.refTable, whereClause: whereSql })
    } else if (typeof window !== 'undefined') {
      window.dispatchEvent(
        new CustomEvent('catio:db-open-table', {
          detail: { connId, schema: target.refSchema, table: target.refTable, whereClause: whereSql },
        }),
      )
    }
    onClose()
  }

  return (
    <div style={{ position: 'fixed', inset: 0, zIndex: 82 }} onMouseDown={onClose}>
      <div
        ref={popRef}
        id="pop-fk"
        data-testid="pop-fk"
        role="dialog"
        aria-label={t('gridPro.fkPreviewTitle')}
        className="pop-in col"
        onMouseDown={e => e.stopPropagation()}
        onClick={e => e.stopPropagation()}
        style={{
          position: 'fixed',
          left: pos.left,
          top: pos.top,
          width: 304,
          maxWidth: 'calc(100vw - 16px)',
          maxHeight: 'min(340px, calc(100vh - 24px))',
          background: 'var(--surface-card)',
          border: '1px solid var(--border-hairline-alt)',
          borderRadius: 10,
          boxShadow: 'var(--shadow-window)',
          padding: 12,
          gap: 10,
          zIndex: 83,
        }}
      >
        <div className="row" style={{ justifyContent: 'space-between', gap: 8 }}>
          <div className="col" style={{ minWidth: 0, gap: 2 }}>
            <strong className="mono ell" style={{ fontSize: 12, color: 'var(--text-primary)' }}>
              {qualifiedLabel}
            </strong>
            <span className="mono ell" style={{ fontSize: 10.5, color: 'var(--text-tertiary)' }}>
              {keySummary}
            </span>
          </div>
          <button
            type="button"
            className="icon-btn bare"
            aria-label={t('shell.close')}
            style={{ width: 20, height: 20, flex: 'none' }}
            onClick={onClose}
          >
            <Icon name="x" size={12} />
          </button>
        </div>

        <div className="col scrollon" style={{ gap: 5, maxHeight: 190, overflowY: 'auto', fontSize: 11.5 }}>
          {loading ? (
            <div className="row gap6" style={{ padding: '10px 0', color: 'var(--text-tertiary)' }}>
              <Icon name="loader" size={13} style={{ animation: 'spin 0.9s linear infinite' }} />
              <span>{t('gridPro.fkLoading')}</span>
            </div>
          ) : error ? (
            <div className="row gap6" style={{ color: 'var(--danger-fg)', padding: '6px 8px', borderRadius: 6, background: 'var(--danger-soft)' }}>
              <Icon name="alert-triangle" size={13} style={{ flex: 'none' }} />
              <span style={{ overflowWrap: 'anywhere' }}>{error}</span>
            </div>
          ) : fields.length === 0 ? (
            <div style={{ color: 'var(--text-tertiary)', padding: '6px 0' }}>
              {t('gridPro.fkNotFound')}
            </div>
          ) : (
            fields.slice(0, 14).map(f => (
              <div key={f.name} className="row mono" style={{ gap: 8, alignItems: 'baseline' }}>
                <span className="ell" style={{ width: 92, flex: 'none', color: 'var(--text-tertiary)' }} title={f.name}>
                  {f.name}
                </span>
                <span
                  className="ell"
                  style={{
                    flex: 1,
                    minWidth: 0,
                    color: f.value == null ? 'var(--text-faint)' : 'var(--text-primary)',
                    fontStyle: f.value == null ? 'italic' : 'normal',
                  }}
                  title={cellPreviewText(f.value)}
                >
                  {cellPreviewText(f.value)}
                </span>
              </div>
            ))
          )}
        </div>

        <div className="row gap6" style={{ justifyContent: 'flex-end', paddingTop: 6, borderTop: '1px solid var(--border-hairline)' }}>
          <button
            type="button"
            className="btn btn-ghost sm"
            style={{ height: 26 }}
            onClick={() => {
              void copyTextToClipboard(whereSql).then(ok => {
                if (ok) {
                  setCopied(true)
                  setTimeout(() => setCopied(false), 1200)
                }
              })
            }}
          >
            <Icon name={copied ? 'check' : 'copy'} size={12} />
            {t('gridPro.fkCopyWhere')}
          </button>
          <button
            type="button"
            className="btn btn-primary sm"
            data-testid="fk-open-target-btn"
            style={{ height: 26 }}
            onClick={handleOpenTarget}
          >
            <Icon name="arrow-up-right" size={12} />
            {t('gridPro.fkOpenTarget')}
          </button>
        </div>
      </div>
    </div>
  )
}
