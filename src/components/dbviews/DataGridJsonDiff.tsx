import { useMemo, useState } from 'react'
import { useTranslation } from 'react-i18next'

export interface JsonDiffEntry {
  path: string
  kind: 'added' | 'removed' | 'changed'
  before?: string
  after?: string
}

export function tryParseStructuredJson(value: unknown): unknown | undefined {
  if (value !== null && typeof value === 'object') return value
  if (typeof value !== 'string') return undefined
  const trimmed = value.trim()
  if (!trimmed || (trimmed[0] !== '{' && trimmed[0] !== '[')) return undefined
  try {
    const parsed = JSON.parse(trimmed)
    return parsed !== null && typeof parsed === 'object' ? parsed : undefined
  } catch {
    return undefined
  }
}

function shortJson(v: unknown): string {
  try {
    const s = JSON.stringify(v)
    return s.length > 120 ? s.slice(0, 120) + '…' : s
  } catch {
    return String(v)
  }
}

export function diffJsonValues(left: unknown, right: unknown, path = '$', out: JsonDiffEntry[] = []): JsonDiffEntry[] {
  if (Object.is(left, right)) return out
  const leftIsObj = left !== null && typeof left === 'object'
  const rightIsObj = right !== null && typeof right === 'object'
  if (!leftIsObj || !rightIsObj || Array.isArray(left) !== Array.isArray(right)) {
    out.push({ path, kind: 'changed', before: shortJson(left), after: shortJson(right) })
    return out
  }
  if (Array.isArray(left) && Array.isArray(right)) {
    const maxLen = Math.max(left.length, right.length)
    for (let i = 0; i < maxLen; i++) {
      const p = `${path}[${i}]`
      if (i >= left.length) out.push({ path: p, kind: 'added', after: shortJson(right[i]) })
      else if (i >= right.length) out.push({ path: p, kind: 'removed', before: shortJson(left[i]) })
      else diffJsonValues(left[i], right[i], p, out)
    }
    return out
  }
  const lObj = left as Record<string, unknown>
  const rObj = right as Record<string, unknown>
  const keys = [...new Set([...Object.keys(lObj), ...Object.keys(rObj)])].sort()
  for (const k of keys) {
    const p = `${path}.${k}`
    const inL = Object.prototype.hasOwnProperty.call(lObj, k)
    const inR = Object.prototype.hasOwnProperty.call(rObj, k)
    if (!inL && inR) out.push({ path: p, kind: 'added', after: shortJson(rObj[k]) })
    else if (inL && !inR) out.push({ path: p, kind: 'removed', before: shortJson(lObj[k]) })
    else diffJsonValues(lObj[k], rObj[k], p, out)
  }
  return out
}

export interface JsonCompareOption {
  id: string
  label: string
  value: unknown
}

export interface DataGridJsonDiffProps {
  value: unknown
  compareOptions?: readonly JsonCompareOption[]
}

export function DataGridJsonDiff({ value, compareOptions = [] }: DataGridJsonDiffProps) {
  const { t } = useTranslation()
  const [mode, setMode] = useState<'view' | 'diff'>(compareOptions.length > 0 ? 'diff' : 'view')
  const [selectedOptionId, setSelectedOptionId] = useState<string>(compareOptions[0]?.id ?? '')

  const parsedCurrent = useMemo(() => tryParseStructuredJson(value), [value])
  const activeCompare = useMemo(
    () => compareOptions.find(o => o.id === selectedOptionId) ?? compareOptions[0] ?? null,
    [compareOptions, selectedOptionId],
  )
  const parsedCompare = useMemo(
    () => (activeCompare ? tryParseStructuredJson(activeCompare.value) : undefined),
    [activeCompare],
  )

  const diffs = useMemo(() => {
    if (parsedCurrent === undefined || parsedCompare === undefined) return []
    return diffJsonValues(parsedCompare, parsedCurrent)
  }, [parsedCompare, parsedCurrent])

  if (parsedCurrent === undefined) {
    return (
      <div data-testid="dg-json-not-json" style={{ padding: 10, fontSize: 11.5, color: 'var(--text-tertiary)', borderRadius: 6, background: 'var(--surface-subtle)' }}>
        {t('gridPro.jsonDiffNotJson')}
      </div>
    )
  }

  return (
    <div className="col" data-testid="dg-json-diff" style={{ gap: 8, minHeight: 0 }}>
      <div className="row gap6" style={{ alignItems: 'center', flexWrap: 'wrap' }}>
        <button
          type="button"
          className="btn btn-secondary sm"
          aria-pressed={mode === 'view'}
          style={{ height: 24, fontSize: 11 }}
          onClick={() => setMode('view')}
        >
          {t('gridPro.jsonDiffModeView')}
        </button>
        {compareOptions.length > 0 && (
          <button
            type="button"
            className="btn btn-secondary sm"
            aria-pressed={mode === 'diff'}
            style={{ height: 24, fontSize: 11 }}
            onClick={() => setMode('diff')}
          >
            {t('gridPro.jsonDiffModeDiff')} ({diffs.length})
          </button>
        )}
        {mode === 'diff' && compareOptions.length > 0 && (
          <select
            aria-label={t('gridPro.jsonDiffCompareWith')}
            value={activeCompare?.id ?? ''}
            onChange={e => setSelectedOptionId(e.target.value)}
            style={{
              marginLeft: 'auto',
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
            {compareOptions.map(o => (
              <option key={o.id} value={o.id}>{o.label}</option>
            ))}
          </select>
        )}
      </div>

      {mode === 'view' ? (
        <pre
          className="mono scrollon"
          style={{
            margin: 0,
            padding: 10,
            borderRadius: 6,
            border: '1px solid var(--border-hairline)',
            background: 'var(--surface-subtle)',
            color: 'var(--text-primary)',
            fontSize: 11.5,
            lineHeight: 1.55,
            maxHeight: 260,
            overflow: 'auto',
          }}
        >
          {JSON.stringify(parsedCurrent, null, 2)}
        </pre>
      ) : diffs.length === 0 ? (
        <div style={{ padding: 10, fontSize: 11.5, color: 'var(--text-secondary)', borderRadius: 6, background: 'var(--surface-subtle)' }}>
          {t('gridPro.jsonDiffNoChanges')}
        </div>
      ) : (
        <div className="col scrollon" style={{ borderRadius: 6, border: '1px solid var(--border-hairline)', overflow: 'auto', maxHeight: 260 }}>
          {diffs.map(entry => (
            <div
              key={`${entry.path}-${entry.kind}`}
              className="col mono"
              data-json-diff-kind={entry.kind}
              style={{
                padding: '6px 8px',
                fontSize: 11,
                borderBottom: '1px solid var(--border-hairline)',
                background:
                  entry.kind === 'added'
                    ? 'var(--diff-add-bg)'
                    : entry.kind === 'removed'
                      ? 'var(--diff-del-bg)'
                      : 'var(--surface-subtle)',
                gap: 2,
              }}
            >
              <div className="row gap6" style={{ justifyContent: 'space-between' }}>
                <strong style={{ color: 'var(--text-primary)' }}>{entry.path}</strong>
                <span
                  style={{
                    fontSize: 10,
                    color:
                      entry.kind === 'added'
                        ? 'var(--diff-add-fg)'
                        : entry.kind === 'removed'
                          ? 'var(--diff-del-fg)'
                          : 'var(--text-tertiary)',
                  }}
                >
                  {entry.kind === 'added'
                    ? t('gridPro.jsonDiffAdded')
                    : entry.kind === 'removed'
                      ? t('gridPro.jsonDiffRemoved')
                      : t('gridPro.jsonDiffChanged')}
                </span>
              </div>
              {entry.before !== undefined && (
                <div style={{ color: 'var(--diff-del-fg)', overflowWrap: 'anywhere' }}>- {entry.before}</div>
              )}
              {entry.after !== undefined && (
                <div style={{ color: 'var(--diff-add-fg)', overflowWrap: 'anywhere' }}>+ {entry.after}</div>
              )}
            </div>
          ))}
        </div>
      )}
    </div>
  )
}
