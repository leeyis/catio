import { useMemo, useState } from 'react'
import { useTranslation } from 'react-i18next'
import type { QueryResult } from '../../services/types'
import { INSIGHT_ROW_LIMIT, INSIGHT_COLUMN_LIMIT, profileResult, resultFrequencies } from './resultInsightAnalysis'
import './resultInsights.css'

type InsightChartType = 'frequency' | 'bar' | 'line' | 'pie'
type InsightAggregation = 'sum' | 'avg' | 'count'

/** Monochrome stepped opacity ladder — strictly single accent color, zero rainbow palette (§0.2 / WU-06). */
const STEPPED_OPACITIES = [1.0, 0.72, 0.5, 0.34, 0.22] as const

function parseNumericCell(v: unknown): number | null {
  if (typeof v === 'number') return Number.isFinite(v) ? v : null
  if (typeof v === 'string') {
    const trimmed = v.trim()
    if (!trimmed || !/^[+-]?(?:\d+\.?\d*|\.\d+)(?:[eE][+-]?\d+)?$/.test(trimmed)) return null
    const n = Number(trimmed)
    return Number.isFinite(n) ? n : null
  }
  return null
}

function formatCompactNumber(v: number): string {
  if (!Number.isFinite(v)) return '0'
  const abs = Math.abs(v)
  if (abs >= 1_000_000) return `${(v / 1_000_000).toFixed(1)}M`
  if (abs >= 10_000) return `${(v / 1_000).toFixed(1)}K`
  return Number(v.toFixed(2)).toLocaleString('en-US', { maximumFractionDigits: 2 })
}

interface AggregatedPoint {
  label: string
  values: number[]
}

function aggregateSeries(
  rows: readonly (readonly unknown[])[],
  xCol: number,
  yCols: readonly number[],
  agg: InsightAggregation,
): AggregatedPoint[] {
  const buckets = new Map<string, { sums: number[]; counts: number[] }>()
  for (const row of rows.slice(0, INSIGHT_ROW_LIMIT)) {
    const rawX = row[xCol]
    const label = rawX == null ? 'NULL' : typeof rawX === 'object' ? JSON.stringify(rawX) : String(rawX)
    let bucket = buckets.get(label)
    if (!bucket) {
      bucket = { sums: yCols.map(() => 0), counts: yCols.map(() => 0) }
      buckets.set(label, bucket)
    }
    yCols.forEach((yi, idx) => {
      const val = row[yi]
      if (agg === 'count') {
        if (val !== null && val !== undefined && val !== '') {
          bucket!.sums[idx] += 1
          bucket!.counts[idx] += 1
        }
      } else {
        const n = parseNumericCell(val)
        if (n !== null) {
          bucket!.sums[idx] += n
          bucket!.counts[idx] += 1
        }
      }
    })
  }
  const points: AggregatedPoint[] = []
  for (const [label, b] of buckets) {
    const values = b.sums.map((s, i) => (agg === 'avg' ? (b.counts[i] > 0 ? s / b.counts[i] : 0) : s))
    points.push({ label, values })
  }
  return points.slice(0, 16)
}

/** Read-only, bounded analysis of the execution snapshot. It never queries or edits the database. */
export function ResultInsights({ result }: { result: QueryResult }) {
  const { t } = useTranslation()
  const [view, setView] = useState<'transpose' | 'profile' | 'chart'>('profile')
  const [page, setPage] = useState(0)
  const [column, setColumn] = useState(0)
  const [chartType, setChartType] = useState<InsightChartType>('frequency')
  const [xCol, setXCol] = useState(0)
  const [agg, setAgg] = useState<InsightAggregation>('sum')

  const count = Math.min(result.rows.length, INSIGHT_ROW_LIMIT)
  const cols = result.columns.slice(0, INSIGHT_COLUMN_LIMIT)
  const rowStart = Math.min(page, Math.max(0, Math.ceil(count / 10) - 1)) * 10
  const profiles = useMemo(() => profileResult(result), [result])

  const defaultYCols = useMemo(() => {
    const numericIndices = profiles
      .filter(p => p.numbers > 0)
      .map(p => p.index)
      .slice(0, 3)
    if (numericIndices.length > 0) return numericIndices
    return cols.length > 1 ? [1] : cols.length > 0 ? [0] : []
  }, [profiles, cols.length])

  const [selectedYCols, setSelectedYCols] = useState<number[] | null>(null)
  const activeYCols = useMemo(() => {
    const base = selectedYCols ?? defaultYCols
    const valid = base.filter(i => i >= 0 && i < cols.length)
    return valid.length > 0 ? valid : defaultYCols
  }, [selectedYCols, defaultYCols, cols.length])

  const frequencies = useMemo(() => resultFrequencies(result, column), [result, column])
  const binary = useMemo(() => new Set((result.binaryCells ?? []).map(([r, c]) => `${r}:${c}`)), [result])
  const display = (value: unknown) =>
    value == null ? 'NULL' : typeof value === 'string' ? JSON.stringify(value) : typeof value === 'object' ? JSON.stringify(value) : String(value)
  const maxFreq = Math.max(1, ...frequencies.items.map(item => item.count), frequencies.other)

  const seriesPoints = useMemo(() => {
    if (chartType === 'frequency' || cols.length === 0 || activeYCols.length === 0) return []
    const safeX = Math.min(xCol, cols.length - 1)
    return aggregateSeries(result.rows, safeX, activeYCols, agg)
  }, [chartType, cols.length, xCol, activeYCols, result.rows, agg])

  const maxSeriesVal = useMemo(() => {
    let m = 0
    for (const pt of seriesPoints) {
      for (const v of pt.values) {
        if (Math.abs(v) > m) m = Math.abs(v)
      }
    }
    return m || 1
  }, [seriesPoints])

  function toggleYColumn(idx: number) {
    setSelectedYCols(prev => {
      const current = prev ?? defaultYCols
      if (current.includes(idx)) {
        return current.length > 1 ? current.filter(i => i !== idx) : current
      }
      return [...current, idx].slice(0, 5)
    })
  }

  return (
    <section className="db-result-insights" aria-label={t('resultInsights.title')}>
      <nav aria-label={t('resultInsights.views')}>
        {(['profile', 'transpose', 'chart'] as const).map(mode => (
          <button
            type="button"
            className="btn btn-secondary sm"
            key={mode}
            aria-pressed={view === mode}
            onClick={() => setView(mode)}
          >
            {t('resultInsights.' + mode)}
          </button>
        ))}
      </nav>
      <p className="db-insight-note">
        {t('resultInsights.scope', { rows: count, columns: cols.length, totalRows: result.rows.length, totalColumns: result.columns.length })}
        {result.truncated && <> {t('resultInsights.truncated')}</>}
      </p>

      {view === 'profile' && (
        <>
          <p className="db-insight-note">{t('resultInsights.numericBoundary')}</p>
          <div className="db-insight-scroll">
            <table>
              <thead>
                <tr>
                  {['column', 'type', 'nulls', 'empty', 'binary', 'numbers', 'min', 'max'].map(key => (
                    <th key={key}>{t('resultInsights.' + key)}</th>
                  ))}
                </tr>
              </thead>
              <tbody>
                {profiles.map(p => (
                  <tr key={p.index}>
                    <th className="mono">{p.index + 1}. {p.name}</th>
                    <td>{p.type}</td>
                    <td>{p.nulls}</td>
                    <td>{p.empty}</td>
                    <td>{p.binary}</td>
                    <td>{p.numbers}</td>
                    <td>{p.min ?? '—'}</td>
                    <td>{p.max ?? '—'}</td>
                  </tr>
                ))}
              </tbody>
            </table>
          </div>
        </>
      )}

      {view === 'transpose' && (
        <>
          <nav>
            <button type="button" className="btn btn-ghost sm" disabled={rowStart === 0} onClick={() => setPage(page - 1)}>
              {t('dbflow.back')}
            </button>
            <span>{count ? rowStart + 1 : 0}–{Math.min(count, rowStart + 10)} / {count}</span>
            <button type="button" className="btn btn-ghost sm" disabled={rowStart + 10 >= count} onClick={() => setPage(page + 1)}>
              {t('dbflow.next')}
            </button>
          </nav>
          <div className="db-insight-scroll">
            <table>
              <thead>
                <tr>
                  <th>{t('resultInsights.column')}</th>
                  {result.rows.slice(rowStart, Math.min(count, rowStart + 10)).map((_, i) => (
                    <th key={i}>{t('resultInsights.row', { n: rowStart + i + 1 })}</th>
                  ))}
                </tr>
              </thead>
              <tbody>
                {cols.map((col, c) => (
                  <tr key={c}>
                    <th className="mono">{c + 1}. {col.name}<small> · {col.type}</small></th>
                    {result.rows.slice(rowStart, Math.min(count, rowStart + 10)).map((row, i) => (
                      <td key={i}>
                        <pre>{display(row[c])}</pre>
                        {binary.has(`${rowStart + i}:${c}`) && <small>HEX</small>}
                      </td>
                    ))}
                  </tr>
                ))}
              </tbody>
            </table>
          </div>
        </>
      )}

      {view === 'chart' && (
        <div className="col" style={{ gap: 8 }}>
          <div className="row gap8" style={{ flexWrap: 'wrap', alignItems: 'center' }}>
            <div className="row gap4" role="group" aria-label={t('gridPro.insightsChartType')}>
              {([
                { id: 'frequency', labelKey: 'gridPro.insightsTypeFrequency' },
                { id: 'bar', labelKey: 'gridPro.insightsTypeBar' },
                { id: 'line', labelKey: 'gridPro.insightsTypeLine' },
                { id: 'pie', labelKey: 'gridPro.insightsTypePie' },
              ] as const).map(opt => (
                <button
                  key={opt.id}
                  type="button"
                  className="btn btn-secondary sm"
                  data-testid={`insights-chart-type-${opt.id}`}
                  aria-pressed={chartType === opt.id}
                  onClick={() => setChartType(opt.id)}
                >
                  {t(opt.labelKey)}
                </button>
              ))}
            </div>

            {chartType === 'frequency' ? (
              <label className="db-insight-column">
                {t('resultInsights.column')}
                <select
                  aria-label={t('resultInsights.chartColumn')}
                  value={column}
                  onChange={e => setColumn(Number(e.target.value))}
                >
                  {cols.map((col, i) => (
                    <option value={i} key={i}>{i + 1}. {col.name}</option>
                  ))}
                </select>
              </label>
            ) : (
              <>
                <label className="db-insight-column">
                  {t('gridPro.insightsXAxis')}
                  <select
                    aria-label={t('gridPro.insightsXAxis')}
                    value={Math.min(xCol, Math.max(0, cols.length - 1))}
                    onChange={e => setXCol(Number(e.target.value))}
                  >
                    {cols.map((col, i) => (
                      <option value={i} key={i}>{i + 1}. {col.name}</option>
                    ))}
                  </select>
                </label>
                <label className="db-insight-column">
                  {t('gridPro.insightsAggregation')}
                  <select
                    aria-label={t('gridPro.insightsAggregation')}
                    value={agg}
                    onChange={e => setAgg(e.target.value as InsightAggregation)}
                  >
                    <option value="sum">{t('gridPro.insightsAggSum')}</option>
                    <option value="avg">{t('gridPro.insightsAggAvg')}</option>
                    <option value="count">{t('gridPro.insightsAggCount')}</option>
                  </select>
                </label>
              </>
            )}
          </div>

          {chartType !== 'frequency' && cols.length > 0 && (
            <div className="row gap8" style={{ flexWrap: 'wrap', alignItems: 'center', fontSize: 11.5 }}>
              <span style={{ color: 'var(--text-tertiary)' }}>{t('gridPro.insightsYAxis')}:</span>
              {cols.slice(0, 12).map((col, i) => {
                const activeIdx = activeYCols.indexOf(i)
                const checked = activeIdx >= 0
                const op = checked ? STEPPED_OPACITIES[activeIdx % STEPPED_OPACITIES.length] : 0.25
                return (
                  <label
                    key={col.name + i}
                    className="row gap6 mono"
                    style={{
                      padding: '2px 7px',
                      borderRadius: 5,
                      border: '1px solid var(--border-hairline)',
                      background: checked ? 'var(--surface-subtle)' : 'transparent',
                      cursor: 'pointer',
                      fontSize: 11,
                      color: 'var(--text-primary)',
                    }}
                  >
                    <input
                      type="checkbox"
                      checked={checked}
                      onChange={() => toggleYColumn(i)}
                    />
                    <span
                      aria-hidden="true"
                      style={{
                        width: 8,
                        height: 8,
                        borderRadius: 2,
                        background: 'var(--accent-primary)',
                        opacity: op,
                        display: 'inline-block',
                      }}
                    />
                    <span>{col.name}</span>
                  </label>
                )
              })}
              <span className="mono" style={{ marginLeft: 'auto', fontSize: 11, color: 'var(--text-faint)' }}>
                {t('gridPro.insightsGroupsSummary', { groups: seriesPoints.length, series: activeYCols.length })}
              </span>
            </div>
          )}

          {chartType === 'frequency' && (
            <>
              <p className="db-insight-note">{t('resultInsights.chartScope', { skipped: frequencies.skipped })}</p>
              <div
                className="db-frequency-chart"
                role="img"
                aria-label={t('resultInsights.chartLabel')}
                data-chart-monochrome="true"
                data-chart-type="frequency"
              >
                {frequencies.items.map((item, i) => {
                  const op = STEPPED_OPACITIES[Math.min(i, STEPPED_OPACITIES.length - 1)]
                  return (
                    <div key={i} className="db-frequency-row">
                      <span title={item.label} className="mono">{item.label}</span>
                      <div>
                        <i style={{ width: `${(item.count / maxFreq) * 100}%`, opacity: op }} />
                      </div>
                      <b>{item.count}</b>
                    </div>
                  )
                })}
                {frequencies.other > 0 && (
                  <div className="db-frequency-row">
                    <span>{t('resultInsights.other')}</span>
                    <div>
                      <i style={{ width: `${(frequencies.other / maxFreq) * 100}%`, opacity: 0.22 }} />
                    </div>
                    <b>{frequencies.other}</b>
                  </div>
                )}
                {!frequencies.items.length && <p>{t('resultInsights.noChart')}</p>}
              </div>
            </>
          )}

          {chartType === 'bar' && (
            <div
              className="db-stepped-chart"
              role="img"
              aria-label={t('gridPro.insightsTypeBar')}
              data-testid="insights-bar-chart"
              data-chart-monochrome="true"
              data-chart-type="bar"
            >
              {seriesPoints.length === 0 ? (
                <p className="db-insight-note">{t('gridPro.insightsNeedNumericY')}</p>
              ) : (
                seriesPoints.map(pt => (
                  <div key={pt.label} className="col" style={{ gap: 3, marginBottom: 8 }}>
                    <div className="row" style={{ justifyContent: 'space-between', fontSize: 11.5 }}>
                      <span className="mono ell" style={{ color: 'var(--text-secondary)', maxWidth: 200 }}>{pt.label}</span>
                      <span className="mono" style={{ color: 'var(--text-primary)' }}>
                        {pt.values.map(formatCompactNumber).join(' / ')}
                      </span>
                    </div>
                    {pt.values.map((v, sIdx) => {
                      const pct = Math.max(2, Math.min(100, (Math.abs(v) / maxSeriesVal) * 100))
                      const op = STEPPED_OPACITIES[sIdx % STEPPED_OPACITIES.length]
                      return (
                        <div key={sIdx} className="db-stepped-bar-track">
                          <div
                            className="db-stepped-bar-fill"
                            data-series-index={sIdx}
                            style={{ width: `${pct}%`, opacity: op }}
                          />
                        </div>
                      )
                    })}
                  </div>
                ))
              )}
            </div>
          )}

          {chartType === 'line' && (
            <div
              className="db-stepped-chart"
              data-testid="insights-line-chart"
              data-chart-monochrome="true"
              data-chart-type="line"
            >
              {seriesPoints.length === 0 ? (
                <p className="db-insight-note">{t('gridPro.insightsNeedNumericY')}</p>
              ) : (
                <svg
                  role="img"
                  aria-label={t('gridPro.insightsTypeLine')}
                  viewBox="0 0 600 220"
                  style={{ width: '100%', maxWidth: 680, height: 220, display: 'block' }}
                >
                  {[0.25, 0.5, 0.75, 1].map(ratio => (
                    <line
                      key={ratio}
                      x1={44}
                      x2={580}
                      y1={180 - ratio * 150}
                      y2={180 - ratio * 150}
                      stroke="var(--border-hairline)"
                      strokeWidth={1}
                    />
                  ))}
                  {activeYCols.map((yColIdx, sIdx) => {
                    const op = STEPPED_OPACITIES[sIdx % STEPPED_OPACITIES.length]
                    const pts = seriesPoints.map((pt, i) => {
                      const x = seriesPoints.length <= 1 ? 312 : 44 + (i / (seriesPoints.length - 1)) * 536
                      const y = 180 - (Math.max(0, pt.values[sIdx] ?? 0) / maxSeriesVal) * 150
                      return { x, y, label: pt.label, val: pt.values[sIdx] ?? 0 }
                    })
                    const d = pts.map((p, i) => `${i === 0 ? 'M' : 'L'}${p.x.toFixed(1)},${p.y.toFixed(1)}`).join(' ')
                    return (
                      <g key={yColIdx} opacity={op}>
                        <path
                          d={d}
                          fill="none"
                          stroke="var(--accent-primary)"
                          strokeWidth={sIdx === 0 ? 2.2 : 1.6}
                          strokeDasharray={sIdx === 0 ? undefined : sIdx === 1 ? '5 3' : '2 2'}
                        />
                        {pts.map((p, i) => (
                          <circle key={i} cx={p.x} cy={p.y} r={3} fill="var(--accent-primary)">
                            <title>{`${p.label}: ${formatCompactNumber(p.val)}`}</title>
                          </circle>
                        ))}
                      </g>
                    )
                  })}
                  {seriesPoints.map((pt, i) => {
                    if (seriesPoints.length > 8 && i % 2 === 1 && i !== seriesPoints.length - 1) return null
                    const x = seriesPoints.length <= 1 ? 312 : 44 + (i / (seriesPoints.length - 1)) * 536
                    return (
                      <text
                        key={pt.label + i}
                        x={x}
                        y={202}
                        textAnchor="middle"
                        fill="var(--text-tertiary)"
                        fontSize={10}
                      >
                        {pt.label.length > 10 ? pt.label.slice(0, 9) + '…' : pt.label}
                      </text>
                    )
                  })}
                </svg>
              )}
            </div>
          )}

          {chartType === 'pie' && (
            <div
              className="db-stepped-chart row gap12"
              data-testid="insights-pie-chart"
              data-chart-monochrome="true"
              data-chart-type="pie"
              style={{ alignItems: 'center', flexWrap: 'wrap' }}
            >
              {(() => {
                const slices = seriesPoints
                  .map(pt => ({ label: pt.label, value: Math.max(0, pt.values[0] ?? 0) }))
                  .filter(s => s.value > 0)
                const total = slices.reduce((a, b) => a + b.value, 0)
                if (total <= 0) {
                  return <p className="db-insight-note">{t('gridPro.insightsNeedNumericY')}</p>
                }
                let startAngle = -Math.PI / 2
                const cx = 90
                const cy = 90
                const r = 74
                return (
                  <>
                    <svg role="img" aria-label={t('gridPro.insightsTypePie')} viewBox="0 0 180 180" style={{ width: 180, height: 180, flex: 'none' }}>
                      {slices.map((s, idx) => {
                        const angle = (s.value / total) * Math.PI * 2
                        const endAngle = startAngle + angle
                        const op = STEPPED_OPACITIES[idx % STEPPED_OPACITIES.length]
                        if (slices.length === 1) {
                          startAngle = endAngle
                          return (
                            <circle key={s.label} cx={cx} cy={cy} r={r} fill="var(--accent-primary)" opacity={op} stroke="var(--surface-card)" strokeWidth={1.5} />
                          )
                        }
                        const x1 = cx + r * Math.cos(startAngle)
                        const y1 = cy + r * Math.sin(startAngle)
                        const x2 = cx + r * Math.cos(endAngle)
                        const y2 = cy + r * Math.sin(endAngle)
                        const largeArc = angle > Math.PI ? 1 : 0
                        const d = `M ${cx} ${cy} L ${x1.toFixed(2)} ${y1.toFixed(2)} A ${r} ${r} 0 ${largeArc} 1 ${x2.toFixed(2)} ${y2.toFixed(2)} Z`
                        startAngle = endAngle
                        return (
                          <path
                            key={s.label + idx}
                            d={d}
                            fill="var(--accent-primary)"
                            opacity={op}
                            stroke="var(--surface-card)"
                            strokeWidth={1.5}
                          >
                            <title>{`${s.label}: ${formatCompactNumber(s.value)} (${((s.value / total) * 100).toFixed(1)}%)`}</title>
                          </path>
                        )
                      })}
                    </svg>
                    <div className="col" style={{ gap: 6, flex: 1, minWidth: 160 }}>
                      {slices.map((s, idx) => (
                        <div key={s.label + idx} className="row gap8 mono" style={{ fontSize: 11.5 }}>
                          <span
                            aria-hidden="true"
                            style={{
                              width: 10,
                              height: 10,
                              borderRadius: 2,
                              background: 'var(--accent-primary)',
                              opacity: STEPPED_OPACITIES[idx % STEPPED_OPACITIES.length],
                              flex: 'none',
                            }}
                          />
                          <span className="ell" style={{ flex: 1, color: 'var(--text-secondary)' }}>{s.label}</span>
                          <span style={{ color: 'var(--text-primary)' }}>{formatCompactNumber(s.value)}</span>
                          <span style={{ color: 'var(--text-faint)', width: 42, textAlign: 'right' }}>
                            {((s.value / total) * 100).toFixed(1)}%
                          </span>
                        </div>
                      ))}
                    </div>
                  </>
                )
              })()}
            </div>
          )}
        </div>
      )}
    </section>
  )
}
