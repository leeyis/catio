import { useEffect, useRef } from 'react'
import type React from 'react'
import { useTranslation } from 'react-i18next'
import { Icon } from '../Icon'
import { rawValueText } from './valueInspector'
import type { InspectedDatabaseValue } from './DatabaseValueInspector'

export type DataGridDrawerTab = 'record' | 'cols' | 'inspect'

export interface DatabaseRecordInspectorProps {
  number: number
  cells: InspectedDatabaseValue[]
  canPrev: boolean
  canNext: boolean
  onPrev: () => void
  onNext: () => void
  onClose: () => void
  onInspect: (cell: InspectedDatabaseValue) => void
  /** Optional multi-tab drawer mode (WU-06): Record | Columns | Hex / JSON */
  drawerTab?: DataGridDrawerTab
  onDrawerTabChange?: (tab: DataGridDrawerTab) => void
  columnFinderNode?: React.ReactNode
  inspectNode?: React.ReactNode
}

/** Docked, read-only row inspection (and optional 3-tab DataGrid inspector drawer).
 * Keyboard events are scoped to this pane, never captured from a sibling SQL editor or hidden workbench. */
export function DatabaseRecordInspector({
  number,
  cells,
  canPrev,
  canNext,
  onPrev,
  onNext,
  onClose,
  onInspect,
  drawerTab,
  onDrawerTabChange,
  columnFinderNode,
  inspectNode,
}: DatabaseRecordInspectorProps) {
  const { t } = useTranslation()
  const root = useRef<HTMLElement>(null)
  const multiTab = drawerTab !== undefined && onDrawerTabChange !== undefined
  const activeTab: DataGridDrawerTab = drawerTab ?? 'record'

  useEffect(() => {
    const before = document.activeElement as HTMLElement | null
    root.current?.querySelector<HTMLButtonElement>('button:not(:disabled)')?.focus()
    return () => {
      if (before?.isConnected) before.focus()
    }
  }, [])

  return (
    <aside
      ref={root}
      role="complementary"
      id={multiTab ? 'dg-drawer' : undefined}
      data-testid={multiTab ? 'dg-drawer' : undefined}
      className="db-record-panel"
      aria-label={t('dbviews.rowDetail')}
      onKeyDown={event => {
        event.stopPropagation()
        if (event.key === 'Escape') {
          event.preventDefault()
          onClose()
          return
        }
        const tag = (event.target as HTMLElement | null)?.tagName
        if (tag === 'INPUT' || tag === 'TEXTAREA' || tag === 'SELECT') return
        if (activeTab === 'record') {
          if (event.key === 'ArrowUp' && canPrev) {
            event.preventDefault()
            onPrev()
          } else if (event.key === 'ArrowDown' && canNext) {
            event.preventDefault()
            onNext()
          }
        }
      }}
    >
      {multiTab && (
        <div className="db-drawer-tabs" role="tablist" aria-label={t('gridPro.drawerTabsLabel')}>
          {([
            { id: 'record', labelKey: 'gridPro.drawerTabRecord' },
            { id: 'cols', labelKey: 'gridPro.drawerTabColumns' },
            { id: 'inspect', labelKey: 'gridPro.drawerTabInspect' },
          ] as const).map(tab => (
            <button
              key={tab.id}
              type="button"
              role="tab"
              data-dtab={tab.id}
              data-testid={`dg-drawer-tab-${tab.id}`}
              aria-selected={activeTab === tab.id}
              className={activeTab === tab.id ? 'dtab on' : 'dtab'}
              onClick={() => onDrawerTabChange(tab.id)}
            >
              {t(tab.labelKey)}
            </button>
          ))}
          <button
            type="button"
            className="icon-btn bare"
            aria-label={t('shell.close')}
            style={{ marginLeft: 'auto', width: 22, height: 22 }}
            onClick={onClose}
          >
            <Icon name="x" size={14} />
          </button>
        </div>
      )}

      {activeTab === 'record' && (
        <>
          <div className="db-record-header">
            <Icon name="panel-right" size={14} />
            <strong>{t('dbviews.rowDetail')}[{number}]</strong>
            <div className="row gap2" style={{ marginLeft: 'auto' }}>
              <button
                type="button"
                className="icon-btn bare"
                title={t('dbviews.prevRow')}
                disabled={!canPrev}
                onClick={onPrev}
              >
                <Icon name="chevron-up" size={14} />
              </button>
              <button
                type="button"
                className="icon-btn bare"
                title={t('dbviews.nextRow')}
                disabled={!canNext}
                onClick={onNext}
              >
                <Icon name="chevron-down" size={14} />
              </button>
              {!multiTab && (
                <button
                  type="button"
                  className="icon-btn bare"
                  aria-label={t('shell.close')}
                  onClick={onClose}
                >
                  <Icon name="x" size={14} />
                </button>
              )}
            </div>
          </div>
          <div className="db-record-fields scrollon">
            {cells.map((cell, index) => {
              const raw = rawValueText(cell.value)
              const short = raw.length > 4000 ? raw.slice(0, 4000) + '…' : raw
              const type =
                cell.value == null
                  ? 'dbviews.valueNull'
                  : cell.value === ''
                    ? 'dbviews.workspace.emptyString'
                    : cell.binary
                      ? 'dbviews.valueBinary'
                      : !cell.binaryKnown
                        ? 'dbviews.valueUnknown'
                        : null
              return (
                <div className="db-record-field" key={index}>
                  <div className="db-record-field-label">
                    <strong className="mono">{cell.label}</strong>
                    <small className="mono">{cell.type || '—'}</small>
                    <button
                      type="button"
                      className="icon-btn bare"
                      title={t('dbviews.viewFull')}
                      onClick={() => onInspect(cell)}
                    >
                      <Icon name="external-link" size={12} />
                    </button>
                  </div>
                  {type && <span className="db-record-type">{t(type)}</span>}
                  <pre className="mono">
                    {!cell.binary &&
                    typeof cell.value === 'string' &&
                    /^https?:\/\/\S+$/i.test(raw) &&
                    raw.length <= 4000 ? (
                      <a
                        href={raw}
                        target="_blank"
                        rel="noreferrer"
                        style={{ color: 'var(--accent-primary)' }}
                      >
                        {raw}
                      </a>
                    ) : (
                      short
                    )}
                  </pre>
                  {raw.length > 4000 && (
                    <small style={{ color: 'var(--text-tertiary)' }}>
                      {t('dbviews.workspace.previewClipped')}
                    </small>
                  )}
                </div>
              )
            })}
          </div>
        </>
      )}

      {activeTab === 'cols' && (
        <div className="col grow" style={{ minHeight: 0, overflow: 'hidden' }}>
          {columnFinderNode}
        </div>
      )}

      {activeTab === 'inspect' && (
        <div className="col grow" style={{ minHeight: 0, overflow: 'hidden' }}>
          {inspectNode}
        </div>
      )}
    </aside>
  )
}
