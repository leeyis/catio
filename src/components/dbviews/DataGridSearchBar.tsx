import { useEffect, useRef } from 'react'
import { useTranslation } from 'react-i18next'
import { Icon } from '../Icon'

export type GridReplaceScope = 'page' | 'column' | 'selection'

export interface DataGridSearchBarProps {
  query: string
  replaceValue: string
  scope: GridReplaceScope
  caseSensitive: boolean
  matchCount: number
  activeMatchIndex: number
  canEdit: boolean
  hasSelectionRange: boolean
  activeColumnName?: string
  onQueryChange: (q: string) => void
  onReplaceChange: (v: string) => void
  onScopeChange: (s: GridReplaceScope) => void
  onCaseSensitiveToggle: () => void
  onPrevMatch: () => void
  onNextMatch: () => void
  onReplace: () => void
  onClose: () => void
}

/**
 * Floating top-right DataGrid search & batch-replace bar (Cmd/Ctrl+F).
 * Matches prototype `#dg-find-bar`: monochrome restrained, theme-token driven,
 * zero hardcoded hex colors, `<select>` uses `backgroundColor` to preserve `--select-arrow`.
 */
export function DataGridSearchBar({
  query,
  replaceValue,
  scope,
  caseSensitive,
  matchCount,
  activeMatchIndex,
  canEdit,
  hasSelectionRange,
  activeColumnName,
  onQueryChange,
  onReplaceChange,
  onScopeChange,
  onCaseSensitiveToggle,
  onPrevMatch,
  onNextMatch,
  onReplace,
  onClose,
}: DataGridSearchBarProps) {
  const { t } = useTranslation()
  const findInputRef = useRef<HTMLInputElement>(null)

  useEffect(() => {
    findInputRef.current?.focus()
    findInputRef.current?.select()
  }, [])

  const matchLabel =
    query.trim().length === 0
      ? '0'
      : matchCount === 0
        ? '0 / 0'
        : `${Math.min(activeMatchIndex + 1, matchCount)} / ${matchCount}`

  return (
    <div
      id="dg-find-bar"
      data-testid="dg-find-bar"
      role="region"
      aria-label={t('gridEdit.findReplaceBarLabel')}
      className="pop-in"
      onKeyDown={e => {
        if (e.key === 'Escape') {
          e.preventDefault()
          e.stopPropagation()
          onClose()
        }
      }}
      style={{
        position: 'absolute',
        top: 8,
        right: 12,
        zIndex: 25,
        display: 'flex',
        flexWrap: 'wrap',
        alignItems: 'center',
        gap: 6,
        padding: '6px 8px',
        borderRadius: 8,
        background: 'var(--surface-elevated)',
        border: '1px solid var(--border-hairline-alt)',
        boxShadow: 'var(--shadow-dropdown)',
        maxWidth: 'calc(100% - 24px)',
      }}
    >
      <div className="row" style={{ gap: 4, alignItems: 'center' }}>
        <Icon name="search" size={12} style={{ color: 'var(--text-tertiary)', flex: 'none' }} />
        <input
          ref={findInputRef}
          data-testid="dg-find-input"
          className="mono"
          aria-label={t('gridEdit.findPlaceholder')}
          placeholder={t('gridEdit.findPlaceholder')}
          value={query}
          onChange={e => onQueryChange(e.target.value)}
          onKeyDown={e => {
            if (e.key === 'Enter') {
              e.preventDefault()
              if (e.shiftKey) onPrevMatch()
              else onNextMatch()
            }
          }}
          style={{
            width: 138,
            height: 24,
            padding: '0 7px',
            borderRadius: 5,
            border: '1px solid var(--border-hairline)',
            background: 'var(--surface-subtle)',
            color: 'var(--text-primary)',
            fontSize: 11.5,
            outline: 'none',
          }}
        />
        <button
          type="button"
          className="icon-btn bare"
          data-testid="dg-find-case"
          aria-pressed={caseSensitive}
          title={t('gridEdit.matchCase')}
          onClick={onCaseSensitiveToggle}
          style={{
            width: 24,
            height: 24,
            fontSize: 10.5,
            fontWeight: 700,
            borderRadius: 4,
            background: caseSensitive ? 'var(--accent-soft)' : 'transparent',
            color: caseSensitive ? 'var(--accent-primary)' : 'var(--text-tertiary)',
          }}
        >
          Aa
        </button>
        <span
          data-testid="dg-find-count"
          className="mono"
          style={{ fontSize: 10.5, color: 'var(--text-tertiary)', minWidth: 36, textAlign: 'center' }}
        >
          {matchLabel}
        </span>
        <button
          type="button"
          className="icon-btn bare"
          title={t('gridEdit.prevMatch')}
          aria-label={t('gridEdit.prevMatch')}
          disabled={matchCount === 0}
          onClick={onPrevMatch}
          style={{ width: 22, height: 22 }}
        >
          <Icon name="chevron-up" size={12} />
        </button>
        <button
          type="button"
          className="icon-btn bare"
          title={t('gridEdit.nextMatch')}
          aria-label={t('gridEdit.nextMatch')}
          disabled={matchCount === 0}
          onClick={onNextMatch}
          style={{ width: 22, height: 22 }}
        >
          <Icon name="chevron-down" size={12} />
        </button>
      </div>

      {canEdit && (
        <div className="row" style={{ gap: 5, alignItems: 'center' }}>
          <input
            data-testid="dg-replace-input"
            className="mono"
            aria-label={t('gridEdit.replacePlaceholder')}
            placeholder={t('gridEdit.replacePlaceholder')}
            value={replaceValue}
            onChange={e => onReplaceChange(e.target.value)}
            onKeyDown={e => {
              if (e.key === 'Enter' && query.trim()) {
                e.preventDefault()
                onReplace()
              }
            }}
            style={{
              width: 126,
              height: 24,
              padding: '0 7px',
              borderRadius: 5,
              border: '1px solid var(--border-hairline)',
              background: 'var(--surface-subtle)',
              color: 'var(--text-primary)',
              fontSize: 11.5,
              outline: 'none',
            }}
          />
          <select
            data-testid="dg-replace-scope"
            aria-label={t('gridEdit.replaceScopeLabel')}
            value={scope}
            onChange={e => onScopeChange(e.target.value as GridReplaceScope)}
            style={{
              height: 24,
              padding: '0 24px 0 7px',
              borderRadius: 5,
              border: '1px solid var(--border-hairline)',
              backgroundColor: 'var(--surface-card)',
              color: 'var(--text-secondary)',
              fontSize: 11,
              outline: 'none',
            }}
          >
            <option value="page">{t('gridEdit.scopePage')}</option>
            <option value="column">
              {activeColumnName
                ? t('gridEdit.scopeColumnNamed', { column: activeColumnName })
                : t('gridEdit.scopeColumn')}
            </option>
            <option value="selection" disabled={!hasSelectionRange}>
              {t('gridEdit.scopeSelection')}
            </option>
          </select>
          <button
            type="button"
            data-testid="dg-replace-btn"
            className="btn btn-secondary sm"
            disabled={!query.trim()}
            onClick={onReplace}
            style={{ height: 24, padding: '0 8px', fontSize: 11 }}
          >
            {t('gridEdit.replaceAction')}
          </button>
        </div>
      )}

      <button
        type="button"
        className="icon-btn bare"
        data-testid="dg-find-close"
        aria-label={t('dbviews.cancel')}
        title={t('dbviews.cancel')}
        onClick={onClose}
        style={{ width: 22, height: 22 }}
      >
        <Icon name="x" size={12} />
      </button>
    </div>
  )
}
