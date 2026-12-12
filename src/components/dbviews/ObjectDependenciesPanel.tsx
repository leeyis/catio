import { useEffect, useState } from 'react'
import { useTranslation } from 'react-i18next'
import { Btn, IconBtn } from '../atoms'
import { Icon } from '../Icon'
import { objectDependencies, tableStats, dbErrMsg } from '../../services/db'
import type { ObjectDependency, TableStats } from '../../services/types'

export interface ObjectDependenciesPanelProps {
  connId: string
  schema: string
  name: string
  objectType?: 'TABLE' | 'VIEW' | 'FUNCTION' | 'PROCEDURE' | string
  initialTab?: 'deps' | 'stats'
  onNavigateObject?: (schema: string, name: string, objectType: string) => void
  onClose: () => void
}

function formatBytes(bytes?: number | null): string {
  if (bytes == null || !Number.isFinite(bytes)) return '—'
  if (bytes < 1024) return `${bytes} B`
  if (bytes < 1024 * 1024) return `${(bytes / 1024).toFixed(1)} KiB`
  if (bytes < 1024 * 1024 * 1024) return `${(bytes / (1024 * 1024)).toFixed(2)} MiB`
  return `${(bytes / (1024 * 1024 * 1024)).toFixed(2)} GiB`
}

export function ObjectDependenciesPanel({
  connId,
  schema,
  name,
  objectType = 'TABLE',
  initialTab = 'deps',
  onNavigateObject,
  onClose,
}: ObjectDependenciesPanelProps) {
  const { t } = useTranslation()
  const showStats = objectType.toUpperCase() === 'TABLE'
  const [tab, setTab] = useState<'deps' | 'stats'>(showStats ? initialTab : 'deps')
  const [loading, setLoading] = useState(true)
  const [error, setError] = useState<string | null>(null)
  const [deps, setDeps] = useState<ObjectDependency[]>([])
  const [stats, setStats] = useState<TableStats | null>(null)

  const qualified = schema ? `${schema}.${name}` : name

  useEffect(() => {
    let cancelled = false
    setLoading(true)
    setError(null)
    Promise.all([
      objectDependencies(connId, schema, name, objectType).catch(e => {
        if (!cancelled) setError(dbErrMsg(e))
        return [] as ObjectDependency[]
      }),
      showStats
        ? tableStats(connId, schema, name).catch(() => null)
        : Promise.resolve(null),
    ])
      .then(([d, s]) => {
        if (cancelled) return
        setDeps(d)
        setStats(s)
      })
      .finally(() => {
        if (!cancelled) setLoading(false)
      })
    return () => {
      cancelled = true
    }
  }, [connId, schema, name, objectType, showStats])

  const dependsOn = deps.filter(d => d.direction === 'depends_on')
  const referencedBy = deps.filter(d => d.direction !== 'depends_on')

  return (
    <div
      data-testid="object-dependencies-modal"
      data-modal-backdrop="true"
      onClick={onClose}
      style={{
        position: 'fixed',
        inset: 0,
        zIndex: 110,
        background: 'var(--backdrop-bg)',
        backdropFilter: 'blur(3px)',
        display: 'grid',
        placeItems: 'center',
      }}
    >
      <div
        onClick={e => e.stopPropagation()}
        className="pop-in"
        style={{
          width: 580,
          maxWidth: 'calc(100vw - 48px)',
          maxHeight: '80vh',
          background: 'var(--surface-card)',
          borderRadius: 16,
          border: '1px solid var(--border-hairline)',
          boxShadow: 'var(--shadow-window)',
          display: 'flex',
          flexDirection: 'column',
          overflow: 'hidden',
        }}
      >
        <div
          className="row"
          style={{
            justifyContent: 'space-between',
            alignItems: 'center',
            padding: '15px 18px 12px',
            borderBottom: '1px solid var(--border-hairline)',
            flex: 'none',
          }}
        >
          <div className="row gap8" style={{ minWidth: 0 }}>
            <Icon name={tab === 'stats' ? 'bar-chart-2' : 'git-branch'} size={15} style={{ color: 'var(--accent-primary)', flex: 'none' }} />
            <span className="mono ell" style={{ fontSize: 14, fontWeight: 700, color: 'var(--text-primary)' }}>
              {t('dbviews.depsTitle', { name: qualified })}
            </span>
          </div>
          <IconBtn name="x" size={16} variant="bare" onClick={onClose} />
        </div>

        {showStats && (
          <div
            className="db-drawer-tabs"
            role="tablist"
            style={{ padding: '6px 18px' }}
          >
            <button
              type="button"
              role="tab"
              aria-selected={tab === 'deps'}
              data-testid="insights-tab-deps"
              className={tab === 'deps' ? 'dtab on' : 'dtab'}
              onClick={() => setTab('deps')}
            >
              {t('dbviews.depsTab')} ({deps.length})
            </button>
            <button
              type="button"
              role="tab"
              aria-selected={tab === 'stats'}
              data-testid="insights-tab-stats"
              className={tab === 'stats' ? 'dtab on' : 'dtab'}
              onClick={() => setTab('stats')}
            >
              {t('dbviews.statsTab')}
            </button>
          </div>
        )}

        <div className="col scrollon" style={{ gap: 14, padding: '14px 18px', overflowY: 'auto', flex: 1, minHeight: 0 }}>
          {loading ? (
            <div className="row gap8" style={{ justifyContent: 'center', padding: '28px 0', color: 'var(--text-tertiary)', fontSize: 12.5 }}>
              <Icon name="loader" size={16} style={{ animation: 'spin 1s linear infinite' }} />
              <span>{t('dbviews.statsLoading')}</span>
            </div>
          ) : error ? (
            <div
              role="alert"
              className="row gap6"
              style={{
                padding: '10px 12px',
                borderRadius: 9,
                border: '1px solid var(--danger-border)',
                background: 'var(--danger-soft)',
                color: 'var(--danger-fg)',
                fontSize: 12,
              }}
            >
              <Icon name="alert-triangle" size={14} style={{ flex: 'none' }} />
              <span>{error}</span>
            </div>
          ) : tab === 'deps' ? (
            deps.length === 0 ? (
              <div className="col" style={{ alignItems: 'center', padding: '28px 0', gap: 8, color: 'var(--text-faint)' }}>
                <Icon name="git-branch" size={22} />
                <span style={{ fontSize: 12.5 }}>{t('dbviews.depsEmpty')}</span>
              </div>
            ) : (
              <>
                <DepSection
                  title={t('dbviews.depsDependsOn')}
                  items={dependsOn}
                  onNavigateObject={onNavigateObject}
                />
                <DepSection
                  title={t('dbviews.depsReferencedBy')}
                  items={referencedBy}
                  onNavigateObject={onNavigateObject}
                />
              </>
            )
          ) : (
            <div className="col" style={{ gap: 12 }}>
              <div className="db-stats-grid">
                <StatCard label={t('dbviews.statsRowCount')} value={stats?.rowCountEstimate != null ? stats.rowCountEstimate.toLocaleString() : '—'} />
                <StatCard label={t('dbviews.statsTableSize')} value={formatBytes(stats?.tableSizeBytes)} />
                <StatCard label={t('dbviews.statsIndexSize')} value={formatBytes(stats?.indexSizeBytes)} />
                <StatCard label={t('dbviews.statsTotalSize')} value={formatBytes(stats?.totalSizeBytes)} />
              </div>
              {stats?.engine && (
                <div className="row" style={{ justifyContent: 'space-between', padding: '8px 12px', borderRadius: 8, border: '1px solid var(--border-hairline)', background: 'var(--surface-subtle)', fontSize: 12 }}>
                  <span style={{ color: 'var(--text-tertiary)' }}>{t('dbviews.statsEngine')}</span>
                  <span className="mono" style={{ color: 'var(--text-primary)', fontWeight: 600 }}>{stats.engine}</span>
                </div>
              )}
              {stats?.comment && (
                <div className="col" style={{ gap: 4, padding: '8px 12px', borderRadius: 8, border: '1px solid var(--border-hairline)', background: 'var(--surface-subtle)', fontSize: 12 }}>
                  <span style={{ color: 'var(--text-tertiary)', fontSize: 11 }}>{t('dbviews.statsComment')}</span>
                  <span style={{ color: 'var(--text-primary)' }}>{stats.comment}</span>
                </div>
              )}
              {stats?.extra && stats.extra.length > 0 && (
                <div className="col" style={{ gap: 6 }}>
                  <span style={{ fontSize: 11.5, fontWeight: 600, color: 'var(--text-tertiary)' }}>{t('dbviews.statsExtra')}</span>
                  {stats.extra.map(([k, v]) => (
                    <div key={k} className="row" style={{ justifyContent: 'space-between', padding: '6px 10px', borderRadius: 7, border: '1px solid var(--border-hairline)', fontSize: 12 }}>
                      <span className="mono" style={{ color: 'var(--text-tertiary)' }}>{k}</span>
                      <span className="mono" style={{ color: 'var(--text-primary)' }}>{v}</span>
                    </div>
                  ))}
                </div>
              )}
            </div>
          )}
        </div>

        <div
          className="row"
          style={{
            justifyContent: 'flex-end',
            padding: '12px 18px',
            borderTop: '1px solid var(--border-hairline)',
            flex: 'none',
          }}
        >
          <Btn variant="secondary" onClick={onClose}>
            {t('explain.close')}
          </Btn>
        </div>
      </div>
    </div>
  )
}

function DepSection({
  title,
  items,
  onNavigateObject,
}: {
  title: string
  items: ObjectDependency[]
  onNavigateObject?: (schema: string, name: string, objectType: string) => void
}) {
  if (items.length === 0) return null
  return (
    <div className="col" style={{ gap: 6 }}>
      <span style={{ fontSize: 11.5, fontWeight: 600, color: 'var(--text-tertiary)' }}>
        {title} ({items.length})
      </span>
      <div className="col" style={{ border: '1px solid var(--border-hairline)', borderRadius: 9, overflow: 'hidden' }}>
        {items.map((dep, idx) => (
          <div
            key={`${dep.schema}.${dep.name}.${dep.objectType}.${idx}`}
            className="row gap8"
            style={{
              alignItems: 'center',
              padding: '8px 12px',
              borderBottom: idx < items.length - 1 ? '1px solid var(--border-hairline)' : undefined,
              background: idx % 2 ? 'var(--surface-subtle)' : 'var(--surface-card)',
              fontSize: 12,
            }}
          >
            <span className="chip mono" style={{ height: 20, flex: 'none' }}>{dep.objectType}</span>
            <button
              type="button"
              onClick={() => onNavigateObject?.(dep.schema, dep.name, dep.objectType)}
              className="mono ell"
              style={{
                border: 0,
                background: 'transparent',
                padding: 0,
                color: onNavigateObject ? 'var(--accent-primary)' : 'var(--text-primary)',
                fontWeight: 600,
                cursor: onNavigateObject ? 'pointer' : 'default',
                textAlign: 'left',
              }}
              title={dep.schema ? `${dep.schema}.${dep.name}` : dep.name}
            >
              {dep.schema ? `${dep.schema}.${dep.name}` : dep.name}
            </button>
            {dep.detail && (
              <span className="mono ell" style={{ marginLeft: 'auto', fontSize: 11, color: 'var(--text-faint)' }} title={dep.detail}>
                {dep.detail}
              </span>
            )}
          </div>
        ))}
      </div>
    </div>
  )
}

function StatCard({ label, value }: { label: string; value: string }) {
  return (
    <div
      className="col"
      style={{
        gap: 4,
        padding: '10px 12px',
        borderRadius: 9,
        border: '1px solid var(--border-hairline)',
        background: 'var(--surface-subtle)',
      }}
    >
      <span style={{ fontSize: 11, color: 'var(--text-tertiary)' }}>{label}</span>
      <span className="mono" style={{ fontSize: 15, fontWeight: 700, color: 'var(--text-primary)' }}>{value}</span>
    </div>
  )
}
