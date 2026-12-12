import { useTranslation } from 'react-i18next'
import { Icon } from '../Icon'
import type { QueryTiming } from '../../services/types'

export interface QueryTimingEntry {
  label: string
  sql: string
  timing?: QueryTiming
  durationMs?: number
  rows?: number
  error?: string
}

export interface QueryTimingPanelProps {
  timing?: QueryTiming | null
  durationMs?: number
  entries?: readonly QueryTimingEntry[]
}

interface PhaseBar {
  key: 'connect' | 'parse' | 'execute' | 'fetch'
  label: string
  ms: number
  opacity: number
}

export function QueryTimingPanel({ timing, durationMs, entries = [] }: QueryTimingPanelProps) {
  const { t } = useTranslation()

  const totalMs = timing?.totalMs ?? durationMs
  if (totalMs === undefined && entries.length === 0) {
    return (
      <div className="db-output-empty" data-testid="sql-timing-panel">
        <Icon name="clock" size={26} />
        <strong>{t('sqlPro.timingEmptyTitle')}</strong>
        <p>{t('sqlPro.timingEmptyHint')}</p>
      </div>
    )
  }

  const effectiveTotal = Math.max(0, totalMs ?? 0)
  const phases: PhaseBar[] = []
  if (timing?.connectMs !== undefined) {
    phases.push({ key: 'connect', label: t('sqlPro.timingConnect'), ms: timing.connectMs, opacity: 0.42 })
  }
  if (timing?.parseMs !== undefined) {
    phases.push({ key: 'parse', label: t('sqlPro.timingParse'), ms: timing.parseMs, opacity: 0.62 })
  }
  if (timing?.executeMs !== undefined) {
    phases.push({ key: 'execute', label: t('sqlPro.timingExecute'), ms: timing.executeMs, opacity: 1.0 })
  }
  if (timing?.fetchMs !== undefined) {
    phases.push({ key: 'fetch', label: t('sqlPro.timingFetch'), ms: timing.fetchMs, opacity: 0.78 })
  }
  if (phases.length === 0 && totalMs !== undefined) {
    phases.push({ key: 'execute', label: t('sqlPro.timingExecute'), ms: effectiveTotal, opacity: 1.0 })
  }

  const phaseSum = Math.max(1, phases.reduce((acc, p) => acc + p.ms, 0), effectiveTotal)

  return (
    <section
      className="col scrollon"
      data-testid="sql-timing-panel"
      aria-label={t('sqlPro.tabTiming')}
      style={{ height: '100%', padding: '14px 16px', gap: 14, overflow: 'auto', fontSize: 12 }}
    >
      <div className="row" style={{ gap: 18, flexWrap: 'wrap', color: 'var(--text-secondary)', fontFamily: "'Geist Mono', monospace" }}>
        <span>
          {t('sqlPro.timingTotal')}{' '}
          <strong style={{ color: 'var(--text-primary)' }}>{effectiveTotal.toLocaleString()} ms</strong>
        </span>
        {phases.map(p => (
          <span key={p.key}>
            {p.label} <strong style={{ color: 'var(--text-primary)' }}>{p.ms.toLocaleString()} ms</strong>
          </span>
        ))}
        {durationMs !== undefined && timing?.totalMs !== undefined && (
          <span style={{ color: 'var(--text-tertiary)' }}>
            {t('dbviews.workspace.roundTrip')} {durationMs.toLocaleString()} ms
          </span>
        )}
      </div>

      {/* Stacked single-accent progress bar */}
      <div
        style={{
          display: 'flex',
          height: 8,
          borderRadius: 4,
          overflow: 'hidden',
          backgroundColor: 'var(--surface-sunken)',
          border: '1px solid var(--border-hairline)',
          gap: 1,
        }}
      >
        {phases.map(p => {
          const pct = Math.max(p.ms > 0 ? 4 : 0, Math.round((p.ms / phaseSum) * 100))
          return (
            <div
              key={p.key}
              title={`${p.label}: ${p.ms} ms`}
              style={{
                width: `${pct}%`,
                height: '100%',
                backgroundColor: 'var(--accent-primary)',
                opacity: p.opacity,
              }}
            />
          )
        })}
      </div>

      {/* Individual phase breakdown rows */}
      <div className="col" style={{ gap: 7 }}>
        {phases.map(p => {
          const pct = effectiveTotal > 0 ? Math.min(100, Math.round((p.ms / phaseSum) * 100)) : 0
          return (
            <div key={p.key} className="row" style={{ gap: 10, alignItems: 'center', fontFamily: "'Geist Mono', monospace", fontSize: 11.5 }}>
              <span style={{ width: 72, flex: 'none', color: 'var(--text-secondary)' }}>{p.label}</span>
              <div style={{ flex: 1, height: 10, borderRadius: 4, backgroundColor: 'var(--surface-sunken)', overflow: 'hidden' }}>
                <div
                  style={{
                    width: `${Math.max(p.ms > 0 ? 3 : 0, pct)}%`,
                    height: '100%',
                    borderRadius: 4,
                    backgroundColor: 'var(--accent-primary)',
                    opacity: p.opacity,
                  }}
                />
              </div>
              <span style={{ width: 64, textAlign: 'right', color: 'var(--text-primary)' }}>{p.ms} ms</span>
            </div>
          )
        })}
      </div>

      {/* Multi-statement timing breakdown */}
      {entries.length > 1 && (
        <div className="col" style={{ gap: 6, marginTop: 4 }}>
          <div style={{ fontSize: 11, fontWeight: 600, color: 'var(--text-tertiary)' }}>
            {t('sqlPro.timingStatementsTitle', { count: entries.length })}
          </div>
          <table style={{ width: '100%', borderCollapse: 'collapse', fontSize: 11.5, textAlign: 'left' }}>
            <thead>
              <tr style={{ color: 'var(--text-tertiary)', borderBottom: '1px solid var(--border-hairline)' }}>
                <th style={{ padding: '5px 8px', fontWeight: 500 }}>#</th>
                <th style={{ padding: '5px 8px', fontWeight: 500 }}>SQL</th>
                <th style={{ padding: '5px 8px', fontWeight: 500, textAlign: 'right' }}>{t('sqlPro.timingTotal')}</th>
                <th style={{ padding: '5px 8px', fontWeight: 500, textAlign: 'right' }}>{t('sqlPro.timingExecute')}</th>
                <th style={{ padding: '5px 8px', fontWeight: 500, textAlign: 'right' }}>{t('sqlPro.timingFetch')}</th>
              </tr>
            </thead>
            <tbody className="mono">
              {entries.map((entry, idx) => (
                <tr key={idx} style={{ borderBottom: '1px solid var(--border-hairline)' }}>
                  <td style={{ padding: '5px 8px', color: entry.error ? 'var(--danger-fg)' : 'var(--text-secondary)' }}>
                    {entry.label}
                  </td>
                  <td style={{ padding: '5px 8px', maxWidth: 320, overflow: 'hidden', textOverflow: 'ellipsis', whiteSpace: 'nowrap', color: 'var(--text-primary)' }}>
                    {entry.sql}
                  </td>
                  <td style={{ padding: '5px 8px', textAlign: 'right', color: 'var(--text-primary)' }}>
                    {(entry.timing?.totalMs ?? entry.durationMs ?? 0)} ms
                  </td>
                  <td style={{ padding: '5px 8px', textAlign: 'right', color: 'var(--text-secondary)' }}>
                    {entry.timing?.executeMs !== undefined ? `${entry.timing.executeMs} ms` : '—'}
                  </td>
                  <td style={{ padding: '5px 8px', textAlign: 'right', color: 'var(--text-secondary)' }}>
                    {entry.timing?.fetchMs !== undefined ? `${entry.timing.fetchMs} ms` : '—'}
                  </td>
                </tr>
              ))}
            </tbody>
          </table>
        </div>
      )}
    </section>
  )
}
