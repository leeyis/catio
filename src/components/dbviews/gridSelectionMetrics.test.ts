import { beforeEach, describe, expect, it } from 'vitest'
import {
  computeSelectionMetrics,
  formatMetricValue,
  loadPreferredMetric,
  savePreferredMetric,
  SELECTION_METRIC_KEYS,
} from './gridSelectionMetrics'

describe('gridSelectionMetrics (9-item selection statistics)', () => {
  beforeEach(() => {
    localStorage.clear()
  })

  it('computes all 9 metrics accurately across negative, high-precision decimal, NULL, and mixed text cells', () => {
    const cells: unknown[] = [
      '0.1',
      '0.2',
      -10.25,
      4.25,
      null,
      '',
      'paid',
      'paid',
      '0xdeadbeef',
      '100.005',
    ]
    const m = computeSelectionMetrics(cells, 5)
    expect(SELECTION_METRIC_KEYS).toHaveLength(9)
    expect(m.cells).toBe(10)
    expect(m.rows).toBe(5)
    // Non-empty / non-null count: excludes null and empty string
    expect(m.count).toBe(8)
    // Distinct values across non-null / null (null counts once, '' counts once, 'paid' deduplicated)
    expect(m.distinct).toBe(9)
    expect(m.numericCount).toBe(5)
    // Exact decimal arithmetic: 0.1 + 0.2 - 10.25 + 4.25 + 100.005 = 94.305
    expect(m.sum).toBeCloseTo(94.305, 9)
    expect(formatMetricValue(m, 'sum')).toBe('94.305')
    expect(m.average).toBeCloseTo(18.861, 9)
    // Sorted numerics: [-10.25, 0.1, 0.2, 4.25, 100.005] -> median = 0.2
    expect(m.median).toBeCloseTo(0.2, 9)
    expect(m.min).toBe(-10.25)
    expect(m.max).toBe(100.005)
  })

  it('computes even-count median accurately and avoids 0.1 + 0.2 floating-point drift', () => {
    const m = computeSelectionMetrics([0.1, 0.2, 0.3, 0.4], 2)
    expect(formatMetricValue(m, 'sum')).toBe('1')
    expect(formatMetricValue(m, 'average')).toBe('0.25')
    expect(formatMetricValue(m, 'median')).toBe('0.25')
    expect(formatMetricValue(m, 'min')).toBe('0.1')
    expect(formatMetricValue(m, 'max')).toBe('0.4')
  })

  it('returns null numeric metrics when selection contains only text/NULL/booleans', () => {
    const m = computeSelectionMetrics([null, 'alpha', 'beta', true, 'alpha', undefined], 3)
    expect(m.cells).toBe(6)
    expect(m.rows).toBe(3)
    expect(m.count).toBe(4)
    expect(m.distinct).toBe(4)
    expect(m.sum).toBeNull()
    expect(m.average).toBeNull()
    expect(m.median).toBeNull()
    expect(m.min).toBeNull()
    expect(m.max).toBeNull()
    expect(formatMetricValue(m, 'sum')).toBe('—')
  })

  it('persists and loads the preferred summary metric key', () => {
    expect(loadPreferredMetric()).toBe('sum')
    savePreferredMetric('median')
    expect(loadPreferredMetric()).toBe('median')
    localStorage.setItem('catio.grid.preferredMetric', 'invalid-key')
    expect(loadPreferredMetric()).toBe('sum')
  })
})
