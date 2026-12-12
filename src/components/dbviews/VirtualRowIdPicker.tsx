import { useTranslation } from 'react-i18next'
import { Icon } from '../Icon'
import type { ResultColumn, StructIndex } from '../../services/types'

export interface VirtualRowIdOption {
  id: string
  kind: 'physical' | 'unique-index' | 'none'
  label: string
  columns: string[]
}

/**
 * Derive verified virtual row identifier choices for a PK-less table:
 * 1. Engine physical row locator (`ctid` for Postgres, `_rowid_` for SQLite non-WITHOUT-ROWID, `ROWID` for Oracle)
 * 2. Verified unique indexes whose columns are ALL explicitly `NOT NULL` (non-nullable)
 * 3. Read-only (`none`) fallback
 */
export function deriveVirtualRowIdOptions(params: {
  columns: ResultColumn[]
  indexes?: StructIndex[]
  physicalKeyColumn?: string | null
  hasPhysicalRowKeys?: boolean
}): VirtualRowIdOption[] {
  const { columns, indexes = [], physicalKeyColumn, hasPhysicalRowKeys } = params
  const options: VirtualRowIdOption[] = []

  if (physicalKeyColumn && hasPhysicalRowKeys) {
    options.push({
      id: `physical:${physicalKeyColumn}`,
      kind: 'physical',
      label: physicalKeyColumn,
      columns: [physicalKeyColumn],
    })
  }

  const colMap = new Map(columns.map(c => [c.name, c]))
  const seenKeys = new Set<string>()
  for (const idx of indexes) {
    if (!idx.unique) continue
    const parts = idx.cols
      .split(',')
      .map(s => s.trim().replace(/\s+(?:ASC|DESC)$/i, '').replace(/^["`\[]|["`\]]$/g, ''))
      .filter(Boolean)
    if (parts.length === 0) continue
    // Reject expression indexes and indexes with any nullable or unknown column.
    const valid = parts.every(name => {
      if (name.includes('(') || name.includes(')')) return false
      const col = colMap.get(name)
      return !!col && col.nullable === false
    })
    if (!valid) continue
    const sig = parts.join(',')
    if (seenKeys.has(sig)) continue
    seenKeys.add(sig)
    options.push({
      id: `unique:${sig}`,
      kind: 'unique-index',
      label: `${idx.name} (${parts.join(', ')})`,
      columns: parts,
    })
  }

  options.push({
    id: 'none',
    kind: 'none',
    label: '',
    columns: [],
  })
  return options
}

export interface VirtualRowIdPickerProps {
  options: VirtualRowIdOption[]
  activeId: string
  disabled?: boolean
  onChange: (nextId: string) => void
}

/**
 * Compact status-bar picker allowing users to switch the virtual row identifier
 * (physical `ctid` / `_rowid_` / `ROWID` or verified non-null UNIQUE index) on PK-less tables.
 * Uses `backgroundColor` (never `background`) to preserve global `--select-arrow`.
 */
export function VirtualRowIdPicker({
  options,
  activeId,
  disabled,
  onChange,
}: VirtualRowIdPickerProps) {
  const { t } = useTranslation()
  if (options.length <= 1) return null

  return (
    <span
      className="row"
      data-testid="dg-virtual-rowid-picker"
      style={{ gap: 5, alignItems: 'center', flex: 'none' }}
    >
      <Icon name="key" size={12} style={{ color: 'var(--text-tertiary)', flex: 'none' }} />
      <span style={{ fontSize: 11, color: 'var(--text-tertiary)', whiteSpace: 'nowrap' }}>
        {t('gridEdit.virtualKeyLabel')}
      </span>
      <select
        aria-label={t('gridEdit.virtualKeyLabel')}
        data-testid="dg-virtual-rowid-select"
        value={activeId}
        disabled={disabled}
        onChange={e => onChange(e.target.value)}
        style={{
          height: 22,
          border: '1px solid var(--border-hairline)',
          borderRadius: 5,
          backgroundColor: 'var(--surface-sunken)',
          color: 'var(--text-secondary)',
          fontSize: 11,
          padding: '0 24px 0 6px',
          outline: 'none',
          fontFamily: 'inherit',
          cursor: disabled ? 'default' : 'pointer',
          maxWidth: 180,
        }}
      >
        {options.map(opt => (
          <option key={opt.id} value={opt.id}>
            {opt.kind === 'none'
              ? t('gridEdit.virtualKeyReadOnly')
              : opt.kind === 'physical'
                ? `${opt.label} (${t('gridEdit.virtualKeyPhysical')})`
                : opt.label}
          </option>
        ))}
      </select>
    </span>
  )
}
