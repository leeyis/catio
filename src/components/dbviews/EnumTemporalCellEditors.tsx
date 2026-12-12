import { useTranslation } from 'react-i18next'

export type CellEditorKind = 'enum' | 'date' | 'datetime' | 'time' | 'text'

/**
 * Parse inline ENUM('a','b','c') / SET('x','y') option lists from SQL column type declarations.
 * Returns null if the type is not an enum/set declaration.
 */
export function parseEnumValues(typeName?: string): string[] | null {
  if (!typeName) return null
  const m = typeName.trim().match(/^(?:enum|set)\s*\(([\s\S]+)\)$/i)
  if (!m) return null
  const body = m[1]
  const values: string[] = []
  let i = 0
  while (i < body.length) {
    while (i < body.length && /[\s,]/.test(body[i])) i++
    if (i >= body.length) break
    if (body[i] === "'" || body[i] === '"') {
      const q = body[i++]
      let val = ''
      while (i < body.length) {
        if (body[i] === q) {
          if (body[i + 1] === q) { val += q; i += 2; continue }
          i++
          break
        }
        if (body[i] === '\\' && i + 1 < body.length) {
          val += body[i + 1]
          i += 2
          continue
        }
        val += body[i++]
      }
      values.push(val)
    } else {
      let start = i
      while (i < body.length && body[i] !== ',') i++
      const token = body.slice(start, i).trim()
      if (token) values.push(token)
    }
  }
  return values.length > 0 ? values : null
}

/**
 * Classify a column into its dedicated editor kind.
 * Preserves microsecond/nanosecond timestamps and timezone-aware types as raw text so precision
 * is never silently rounded by browser native pickers.
 */
export function classifyCellEditor(
  typeName?: string,
  rawText?: string,
  explicitEnumValues?: string[],
): { kind: CellEditorKind; enumOptions: string[] | null } {
  const enumOptions =
    explicitEnumValues && explicitEnumValues.length > 0
      ? explicitEnumValues
      : parseEnumValues(typeName)
  if (enumOptions && enumOptions.length > 0) {
    return { kind: 'enum', enumOptions }
  }
  const t = (typeName ?? '').toLowerCase()
  if (/timestamptz|with time zone|datetimeoffset/.test(t)) {
    return { kind: 'text', enumOptions: null }
  }
  const hasHighPrecision = rawText ? /\.\d{4,}/.test(rawText) : false
  if (/timestamp|datetime/.test(t)) {
    return { kind: hasHighPrecision ? 'text' : 'datetime', enumOptions: null }
  }
  if (/\bdate\b|^date$/i.test(t) || (t.includes('date') && !t.includes('update'))) {
    return { kind: 'date', enumOptions: null }
  }
  if (/\btime\b|^time$/i.test(t) || t.startsWith('time(')) {
    return { kind: hasHighPrecision ? 'text' : 'time', enumOptions: null }
  }
  return { kind: 'text', enumOptions: null }
}

export function formatNowForTemporalKind(kind: 'date' | 'datetime' | 'time'): string {
  const d = new Date()
  const pad = (n: number) => String(n).padStart(2, '0')
  const ymd = `${d.getFullYear()}-${pad(d.getMonth() + 1)}-${pad(d.getDate())}`
  const hms = `${pad(d.getHours())}:${pad(d.getMinutes())}:${pad(d.getSeconds())}`
  if (kind === 'date') return ymd
  if (kind === 'time') return hms
  return `${ymd}T${hms}`
}

export interface EnumCellEditorProps {
  value: string
  options: string[]
  nullable?: boolean
  onChange: (nextValue: string, isNull?: boolean) => void
  onCommit: (nextValue?: string, isNull?: boolean) => void
  onCancel: () => void
}

const NULL_SENTINEL = '__catio_enum_null__'

/**
 * Dedicated inline Enum dropdown editor.
 * Strictly uses `backgroundColor` (never `background` shorthand) to preserve global `--select-arrow`.
 */
export function EnumCellEditor({
  value,
  options,
  nullable,
  onChange,
  onCommit,
  onCancel,
}: EnumCellEditorProps) {
  const { t } = useTranslation()
  const allOptions = value && !options.includes(value) ? [value, ...options] : options
  return (
    <select
      autoFocus
      aria-label={t('gridEdit.enumEditorLabel')}
      data-testid="grid-enum-editor"
      value={value}
      onChange={e => {
        const next = e.target.value
        if (next === NULL_SENTINEL) {
          onChange('', true)
          onCommit('', true)
        } else {
          onChange(next, false)
          onCommit(next, false)
        }
      }}
      onBlur={() => onCommit()}
      onKeyDown={e => {
        if (e.key === 'Escape') { e.preventDefault(); onCancel() }
        if (e.key === 'Enter') { e.preventDefault(); onCommit() }
      }}
      style={{
        width: '100%',
        height: 26,
        border: '1px solid var(--accent-primary)',
        borderRadius: 4,
        backgroundColor: 'var(--surface-card)',
        color: 'var(--text-primary)',
        font: 'inherit',
        fontSize: 12,
        padding: '0 26px 0 6px',
        outline: 'none',
      }}
    >
      {nullable && <option value={NULL_SENTINEL}>NULL</option>}
      {allOptions.map(opt => (
        <option key={opt} value={opt}>{opt}</option>
      ))}
    </select>
  )
}

export interface TemporalCellEditorProps {
  kind: 'date' | 'datetime' | 'time'
  value: string
  onChange: (nextValue: string) => void
  onCommit: (overrideValue?: string) => void
  onCancel: () => void
}

/**
 * Dedicated inline Temporal cell editor (date / datetime-local / time) with quick "Now" fill.
 */
export function TemporalCellEditor({
  kind,
  value,
  onChange,
  onCommit,
  onCancel,
}: TemporalCellEditorProps) {
  const { t } = useTranslation()
  return (
    <div className="row" data-testid="grid-temporal-editor" style={{ width: '100%', gap: 4, alignItems: 'center' }}>
      <input
        autoFocus
        step="1"
        type={kind === 'datetime' ? 'datetime-local' : kind}
        aria-label={t('gridEdit.temporalEditorLabel')}
        value={value}
        onChange={e => onChange(e.target.value)}
        onBlur={() => onCommit()}
        onKeyDown={e => {
          if (e.key === 'Enter') { e.preventDefault(); onCommit() }
          if (e.key === 'Escape') { e.preventDefault(); onCancel() }
        }}
        style={{
          flex: 1,
          minWidth: 0,
          border: 'none',
          outline: 'none',
          background: 'transparent',
          font: 'inherit',
          color: 'var(--text-primary)',
        }}
      />
      <button
        type="button"
        title={t('gridEdit.fillNow')}
        onMouseDown={e => {
          e.preventDefault()
          const now = formatNowForTemporalKind(kind)
          onChange(now)
          onCommit(now)
        }}
        style={{
          flex: 'none',
          height: 20,
          padding: '0 5px',
          borderRadius: 4,
          border: '1px solid var(--border-hairline-alt)',
          backgroundColor: 'var(--surface-sunken)',
          color: 'var(--text-secondary)',
          fontSize: 10,
          fontWeight: 600,
          cursor: 'pointer',
        }}
      >
        {t('gridEdit.nowShort')}
      </button>
    </div>
  )
}
