import { useEffect, useMemo, useRef, useState } from 'react'
import { createPortal } from 'react-dom'
import { useTranslation } from 'react-i18next'
import { Icon } from '../Icon'

export interface DatabaseCommand {
  id: string
  label: string
  detail?: string
  category?: string
  icon: string
  run: () => void
}

export function DatabaseCommandPalette({
  commands,
  onClose,
}: {
  commands: DatabaseCommand[]
  onClose: () => void
}) {
  const { t } = useTranslation()
  const input = useRef<HTMLInputElement>(null)
  const [query, setQuery] = useState('')
  const [selected, setSelected] = useState(0)

  const matches = useMemo(() => {
    const q = query.trim().toLowerCase()
    if (!q) return commands.slice(0, 100)
    return commands
      .filter(command =>
        `${command.label} ${command.detail ?? ''} ${command.category ?? ''}`
          .toLowerCase()
          .includes(q),
      )
      .slice(0, 100)
  }, [commands, query])

  const grouped = useMemo(() => {
    const hasCategories = matches.some(c => Boolean(c.category))
    if (!hasCategories) {
      return [{ category: '', items: matches.map((command, index) => ({ command, index })) }]
    }
    const order: string[] = []
    const byCat = new Map<string, Array<{ command: DatabaseCommand; index: number }>>()
    matches.forEach((command, index) => {
      const cat = command.category ?? ''
      if (!byCat.has(cat)) {
        order.push(cat)
        byCat.set(cat, [])
      }
      byCat.get(cat)!.push({ command, index })
    })
    return order.map(category => ({ category, items: byCat.get(category)! }))
  }, [matches])

  useEffect(() => {
    const before = document.activeElement as HTMLElement | null
    input.current?.focus()
    return () => {
      if (before?.isConnected) before.focus()
    }
  }, [])

  const safeSelected = matches.length === 0 ? 0 : Math.min(selected, matches.length - 1)
  const execute = (command?: DatabaseCommand) => {
    if (command) {
      onClose()
      command.run()
    }
  }

  return createPortal(
    <div
      id="modal-cmdk"
      data-modal-backdrop="true"
      data-testid="db-command-palette-backdrop"
      onKeyDown={event => {
        event.stopPropagation()
      }}
      onMouseDown={event => {
        if (event.target === event.currentTarget) onClose()
      }}
      style={{
        position: 'fixed',
        inset: 0,
        zIndex: 120,
        background: 'var(--backdrop-bg)',
        backdropFilter: 'blur(2px)',
        padding: 'min(10vh, 60px) 12px 12px',
        display: 'flex',
        alignItems: 'flex-start',
        justifyContent: 'center',
      }}
    >
      <section
        role="dialog"
        aria-modal="true"
        aria-label={t('dbviews.commands')}
        data-testid="db-command-palette"
        className="col pop-in"
        onKeyDown={event => {
          event.stopPropagation()
          if (event.nativeEvent.isComposing || event.nativeEvent.keyCode === 229) return
          if (event.key === 'Escape') {
            event.preventDefault()
            onClose()
          } else if (event.key === 'ArrowDown') {
            event.preventDefault()
            setSelected(index => (index + 1) % Math.max(matches.length, 1))
          } else if (event.key === 'ArrowUp') {
            event.preventDefault()
            setSelected(index => (index + matches.length - 1) % Math.max(matches.length, 1))
          } else if (event.key === 'Enter') {
            event.preventDefault()
            execute(matches[safeSelected])
          } else if (event.key === 'Tab') {
            event.preventDefault()
            input.current?.focus()
          }
        }}
        style={{
          width: 580,
          maxWidth: '100%',
          maxHeight: '75%',
          borderRadius: 12,
          border: '1px solid var(--border-hairline-alt)',
          background: 'var(--surface-card)',
          boxShadow: 'var(--shadow-dropdown)',
          overflow: 'hidden',
          minHeight: 0,
        }}
      >
        <div
          className="row gap8"
          style={{ padding: '11px 14px', borderBottom: '1px solid var(--border-hairline)', alignItems: 'center' }}
        >
          <Icon name="search" size={16} style={{ color: 'var(--text-faint)', flex: 'none' }} />
          <input
            ref={input}
            data-testid="db-command-palette-input"
            aria-label={t('dbviews.quickFind')}
            placeholder={t('cmdk.placeholder')}
            value={query}
            onChange={event => {
              setQuery(event.target.value)
              setSelected(0)
            }}
            style={{
              flex: 1,
              minWidth: 0,
              border: 0,
              outline: 0,
              background: 'transparent',
              color: 'var(--text-primary)',
              fontSize: 13,
            }}
          />
          <span
            className="mono"
            style={{
              fontSize: 10,
              padding: '2px 6px',
              borderRadius: 5,
              background: 'var(--surface-sunken)',
              color: 'var(--text-faint)',
            }}
          >
            ESC
          </span>
          <button
            type="button"
            className="icon-btn bare"
            title={t('shell.close')}
            onClick={onClose}
          >
            <Icon name="x" size={14} />
          </button>
        </div>

        <div
          role="listbox"
          aria-label={t('dbviews.commands')}
          className="scrollon"
          style={{ overflowY: 'auto', padding: 6 }}
        >
          {grouped.map(group => (
            <div key={group.category || '__all__'}>
              {group.category && (
                <div
                  style={{
                    padding: '6px 10px 3px',
                    fontSize: 10.5,
                    fontWeight: 600,
                    color: 'var(--text-faint)',
                  }}
                >
                  {group.category}
                </div>
              )}
              {group.items.map(({ command, index }) => {
                const isSelected = index === safeSelected
                return (
                  <button
                    key={command.id}
                    type="button"
                    role="option"
                    aria-selected={isSelected}
                    data-testid={`cmdk-item-${command.id}`}
                    className="row gap8"
                    onMouseEnter={() => setSelected(index)}
                    onClick={() => execute(command)}
                    style={{
                      width: '100%',
                      padding: '8px 10px',
                      borderRadius: 8,
                      textAlign: 'left',
                      background: isSelected ? 'var(--accent-soft)' : 'transparent',
                      color: isSelected ? 'var(--accent-primary)' : 'var(--text-primary)',
                      fontSize: 12.5,
                    }}
                  >
                    <Icon name={command.icon} size={14} style={{ flex: 'none' }} />
                    <span className="ell">{command.label}</span>
                    {command.detail && (
                      <span
                        className="mono ell"
                        style={{
                          marginLeft: 'auto',
                          color: 'var(--text-tertiary)',
                          fontSize: 11,
                          maxWidth: '48%',
                        }}
                      >
                        {command.detail}
                      </span>
                    )}
                  </button>
                )
              })}
            </div>
          ))}
          {matches.length === 0 && (
            <div role="status" style={{ padding: 16, color: 'var(--text-tertiary)', fontSize: 12 }}>
              {t('workbench.searchNoObjects')}
            </div>
          )}
        </div>

        <div
          className="row gap12 mono"
          style={{
            padding: '7px 14px',
            borderTop: '1px solid var(--border-hairline)',
            background: 'var(--surface-subtle)',
            fontSize: 10.5,
            color: 'var(--text-faint)',
          }}
        >
          <span>{t('cmdk.hintNav')}</span>
          <span>{t('cmdk.hintOpen')}</span>
          <span>{t('cmdk.hintRestoreTab')}</span>
        </div>
      </section>
    </div>,
    document.body,
  )
}
