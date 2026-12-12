import { useEffect, useLayoutEffect, useMemo, useRef, useState } from 'react'
import { useTranslation } from 'react-i18next'
import { Icon } from '../Icon'
import { columnDistinctValues, dbErrMsg, type DistinctValueBucket } from '../../services/db'

export interface DataGridDistinctPopoverProps {
  column: string
  anchorRect: { left: number; top: number; bottom: number; right: number }
  connId?: string
  schema?: string
  table?: string
  serverEnabled: boolean
  whereClause?: string
  localRows: readonly (readonly unknown[])[]
  columnIndex: number
  selectedValues: readonly unknown[]
  onApply: (values: unknown[]) => void
  onClose: () => void
}

function bucketKey(value: unknown): string {
  if (value === null || value === undefined) return '\0NULL'
  if (typeof value === 'object') {
    try {
      return `o:${JSON.stringify(value)}`
    } catch {
      return `o:${String(value)}`
    }
  }
  return `${typeof value}:${String(value)}`
}

function displayBucket(value: unknown): string {
  if (value === null || value === undefined) return 'NULL'
  if (value === '') return '""'
  if (typeof value === 'object') {
    try {
      return JSON.stringify(value)
    } catch {
      return String(value)
    }
  }
  return String(value)
}

function computeLocalDistinct(rows: readonly (readonly unknown[])[], ci: number): DistinctValueBucket[] {
  const map = new Map<string, DistinctValueBucket>()
  for (const row of rows) {
    const val = ci >= 0 ? (row[ci] ?? null) : null
    const k = bucketKey(val)
    const prev = map.get(k)
    if (prev) prev.count++
    else map.set(k, { value: val, count: 1 })
  }
  return [...map.values()]
    .sort((a, b) => b.count - a.count || displayBucket(a.value).localeCompare(displayBucket(b.value)))
    .slice(0, 200)
}

export function DataGridDistinctPopover({
  column,
  anchorRect,
  connId,
  schema,
  table,
  serverEnabled,
  whereClause,
  localRows,
  columnIndex,
  selectedValues,
  onApply,
  onClose,
}: DataGridDistinctPopoverProps) {
  const { t } = useTranslation()
  const popRef = useRef<HTMLDivElement>(null)
  const [search, setSearch] = useState('')
  const [loading, setLoading] = useState(false)
  const [error, setError] = useState<string | null>(null)
  const [buckets, setBuckets] = useState<DistinctValueBucket[]>(() => computeLocalDistinct(localRows, columnIndex))
  const [truncated, setTruncated] = useState(false)
  const [limit, setLimit] = useState(200)
  const [checkedKeys, setCheckedKeys] = useState<Set<string>>(() => new Set(selectedValues.map(bucketKey)))
  const [pos, setPos] = useState({ left: anchorRect.left, top: anchorRect.bottom + 6 })

  useEffect(() => {
    setCheckedKeys(new Set(selectedValues.map(bucketKey)))
  }, [selectedValues, column])

  useEffect(() => {
    if (!serverEnabled || !connId || !table) {
      setBuckets(computeLocalDistinct(localRows, columnIndex))
      setTruncated(false)
      setError(null)
      setLoading(false)
      return
    }
    let cancelled = false
    setLoading(true)
    setError(null)
    void columnDistinctValues(connId, schema, table, column, whereClause, 200)
      .then(res => {
        if (cancelled) return
        setBuckets(res.items)
        setTruncated(res.truncated)
        setLimit(res.limit)
      })
      .catch(err => {
        if (cancelled) return
        setError(dbErrMsg(err))
        setBuckets(computeLocalDistinct(localRows, columnIndex))
      })
      .finally(() => {
        if (!cancelled) setLoading(false)
      })
    return () => {
      cancelled = true
    }
  }, [serverEnabled, connId, schema, table, column, whereClause, localRows, columnIndex])

  useLayoutEffect(() => {
    const el = popRef.current
    const width = el?.offsetWidth || 260
    const height = el?.offsetHeight || 310
    const vw = typeof window !== 'undefined' ? window.innerWidth : 1280
    const vh = typeof window !== 'undefined' ? window.innerHeight : 800
    const left = Math.max(8, Math.min(anchorRect.left - 40, vw - width - 12))
    let top = anchorRect.bottom + 6
    if (top + height > vh - 12) {
      top = Math.max(8, anchorRect.top - height - 6)
    }
    setPos({ left, top })
  }, [anchorRect, buckets.length, loading])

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

  const filtered = useMemo(() => {
    const q = search.trim().toLowerCase()
    if (!q) return buckets
    return buckets.filter(b => displayBucket(b.value).toLowerCase().includes(q))
  }, [buckets, search])

  function toggleKey(k: string) {
    setCheckedKeys(prev => {
      const next = new Set(prev)
      if (next.has(k)) next.delete(k)
      else next.add(k)
      return next
    })
  }

  function selectAllVisible() {
    setCheckedKeys(prev => {
      const next = new Set(prev)
      for (const b of filtered) next.add(bucketKey(b.value))
      return next
    })
  }

  function clearAll() {
    setCheckedKeys(new Set())
  }

  function handleApply() {
    const chosen = buckets.filter(b => checkedKeys.has(bucketKey(b.value))).map(b => b.value)
    onApply(chosen)
    onClose()
  }

  return (
    <div
      style={{ position: 'fixed', inset: 0, zIndex: 82 }}
      onMouseDown={onClose}
    >
      <div
        ref={popRef}
        id="pop-distinct"
        data-testid="dg-distinct-popover"
        role="dialog"
        aria-label={t('gridPro.distinctFilterTitle')}
        className="pop-in col"
        onMouseDown={e => e.stopPropagation()}
        onClick={e => e.stopPropagation()}
        style={{
          position: 'fixed',
          left: pos.left,
          top: pos.top,
          width: 264,
          maxWidth: 'calc(100vw - 16px)',
          maxHeight: 'min(360px, calc(100vh - 24px))',
          background: 'var(--surface-card)',
          border: '1px solid var(--border-hairline-alt)',
          borderRadius: 10,
          boxShadow: 'var(--shadow-window)',
          padding: 10,
          gap: 8,
          zIndex: 83,
        }}
      >
        <div className="row" style={{ justifyContent: 'space-between', gap: 6 }}>
          <span className="row gap6" style={{ minWidth: 0 }}>
            <Icon name="filter" size={12} style={{ color: 'var(--text-tertiary)', flex: 'none' }} />
            <strong className="mono ell" style={{ fontSize: 12, color: 'var(--text-primary)' }}>{column}</strong>
          </span>
          <button
            type="button"
            className="icon-btn bare"
            aria-label={t('shell.close')}
            style={{ width: 20, height: 20 }}
            onClick={onClose}
          >
            <Icon name="x" size={12} />
          </button>
        </div>

        <div className="row gap6" style={{ padding: '4px 8px', borderRadius: 6, border: '1px solid var(--border-hairline)', background: 'var(--surface-subtle)' }}>
          <Icon name="search" size={12} style={{ color: 'var(--text-faint)', flex: 'none' }} />
          <input
            autoFocus
            value={search}
            onChange={e => setSearch(e.target.value)}
            placeholder={t('gridPro.distinctSearchPlaceholder')}
            aria-label={t('gridPro.distinctSearchPlaceholder')}
            style={{ flex: 1, minWidth: 0, border: 'none', outline: 'none', background: 'transparent', color: 'var(--text-primary)', fontSize: 12 }}
          />
        </div>

        <div className="row gap6" style={{ justifyContent: 'space-between', fontSize: 11 }}>
          <div className="row gap6">
            <button type="button" className="btn btn-ghost sm" style={{ height: 22, padding: '0 6px', fontSize: 11 }} onClick={selectAllVisible}>
              {t('gridPro.distinctSelectAll')}
            </button>
            <button type="button" className="btn btn-ghost sm" style={{ height: 22, padding: '0 6px', fontSize: 11 }} onClick={clearAll}>
              {t('gridPro.distinctClear')}
            </button>
          </div>
          {truncated && (
            <span className="mono" style={{ color: 'var(--text-faint)', fontSize: 10.5 }}>
              {t('gridPro.distinctTruncated', { limit })}
            </span>
          )}
        </div>

        {error && (
          <div style={{ fontSize: 11, color: 'var(--danger-fg)', padding: '4px 6px', borderRadius: 6, background: 'var(--danger-soft)' }}>
            {error}
          </div>
        )}

        <div className="col scrollon" style={{ flex: 1, minHeight: 80, maxHeight: 190, overflowY: 'auto', gap: 2 }}>
          {loading ? (
            <div className="row gap6" style={{ padding: '14px 8px', justifyContent: 'center', color: 'var(--text-tertiary)', fontSize: 11.5 }}>
              <Icon name="loader" size={13} style={{ animation: 'spin 0.9s linear infinite' }} />
              <span>{t('gridPro.distinctLoading')}</span>
            </div>
          ) : filtered.length === 0 ? (
            <div style={{ padding: '14px 8px', textAlign: 'center', color: 'var(--text-faint)', fontSize: 11.5 }}>
              {t('gridPro.distinctEmpty')}
            </div>
          ) : (
            filtered.map(bucket => {
              const k = bucketKey(bucket.value)
              const isNull = bucket.value === null || bucket.value === undefined
              return (
                <label
                  key={k}
                  className="row gap8"
                  style={{
                    padding: '4px 6px',
                    borderRadius: 5,
                    cursor: 'pointer',
                    fontSize: 12,
                    color: 'var(--text-primary)',
                  }}
                >
                  <input
                    type="checkbox"
                    checked={checkedKeys.has(k)}
                    onChange={() => toggleKey(k)}
                  />
                  <span
                    className="mono ell"
                    style={{
                      flex: 1,
                      minWidth: 0,
                      color: isNull ? 'var(--text-faint)' : 'var(--text-primary)',
                      fontStyle: isNull ? 'italic' : 'normal',
                    }}
                    title={displayBucket(bucket.value)}
                  >
                    {displayBucket(bucket.value)}
                  </span>
                  <span className="mono" style={{ fontSize: 10.5, color: 'var(--text-faint)', flex: 'none' }}>
                    {bucket.count.toLocaleString()}
                  </span>
                </label>
              )
            })
          )}
        </div>

        <div className="row gap6" style={{ justifyContent: 'flex-end', paddingTop: 4, borderTop: '1px solid var(--border-hairline)' }}>
          <button type="button" className="btn btn-ghost sm" style={{ height: 26 }} onClick={onClose}>
            {t('dbviews.cancel')}
          </button>
          <button type="button" className="btn btn-primary sm" data-testid="dg-distinct-apply" style={{ height: 26 }} onClick={handleApply}>
            {t('gridPro.distinctApply')}
          </button>
        </div>
      </div>
    </div>
  )
}
