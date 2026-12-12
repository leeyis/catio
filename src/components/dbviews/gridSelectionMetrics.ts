/**
 * Pure 9-metric selection statistics for DataGrid multi-cell selections.
 * Uses exact BigInt fixed-point decimal arithmetic for standard decimal numbers so
 * `0.1 + 0.2 === 0.3` without IEEE-754 drift, while falling back cleanly for
 * scientific notation or non-numeric cells.
 */

export type SelectionMetricKey =
  | 'sum'
  | 'average'
  | 'median'
  | 'min'
  | 'max'
  | 'count'
  | 'distinct'
  | 'cells'
  | 'rows'

export const SELECTION_METRIC_KEYS: readonly SelectionMetricKey[] = [
  'sum',
  'average',
  'median',
  'min',
  'max',
  'count',
  'distinct',
  'cells',
  'rows',
] as const

export interface SelectionMetrics {
  sum: number | null
  average: number | null
  median: number | null
  min: number | null
  max: number | null
  count: number
  distinct: number
  cells: number
  rows: number
  numericCount: number
  exact: {
    sum: string | null
    average: string | null
    median: string | null
    min: string | null
    max: string | null
  }
}

const PREF_STORAGE_KEY = 'catio.grid.preferredMetric'
const METRIC_SET = new Set<string>(SELECTION_METRIC_KEYS)

interface DecimalVal {
  unscaled: bigint
  scale: number
  num: number
}

const PLAIN_DECIMAL_RE = /^([+-]?)(?:(\d+)(?:\.(\d*))?|\.(\d+))$/
const STRICT_NUMBER_RE = /^[+-]?(?:\d+\.?\d*|\.\d+)(?:[eE][+-]?\d+)?$/

function pow10(n: number): bigint {
  let out = 1n
  for (let i = 0; i < n; i++) out *= 10n
  return out
}

function parseExactDecimal(text: string): DecimalVal | null {
  const m = PLAIN_DECIMAL_RE.exec(text)
  if (!m) return null
  const sign = m[1] === '-' ? -1n : 1n
  const intPart = m[2] ?? '0'
  const fracPart = m[3] ?? m[4] ?? ''
  const digits = (intPart + fracPart).replace(/^0+(?=\d)/, '') || '0'
  const unscaled = sign * BigInt(digits)
  const scale = fracPart.length
  const num = Number(text)
  if (!Number.isFinite(num)) return null
  return { unscaled, scale, num }
}

function formatScaledBigInt(value: bigint, scale: number): string {
  if (scale <= 0) return value.toString()
  const neg = value < 0n
  const abs = neg ? -value : value
  const raw = abs.toString().padStart(scale + 1, '0')
  const intPart = raw.slice(0, raw.length - scale)
  const fracPart = raw.slice(raw.length - scale).replace(/0+$/, '')
  const body = fracPart.length > 0 ? `${intPart}.${fracPart}` : intPart
  return neg && body !== '0' ? `-${body}` : body
}

function divideScaledExact(sum: bigint, scale: number, count: number, maxExtraDecimals = 6): string {
  if (count <= 0) return '0'
  const totalScale = scale + maxExtraDecimals
  const factor = pow10(maxExtraDecimals)
  const divisor = BigInt(count)
  const neg = sum < 0n
  const absScaled = (neg ? -sum : sum) * factor
  // Round half-up
  const quotient = (absScaled + divisor / 2n) / divisor
  return formatScaledBigInt(neg ? -quotient : quotient, totalScale)
}

function formatFloatClean(n: number): string {
  if (!Number.isFinite(n)) return '—'
  if (Object.is(n, -0)) return '0'
  // Round away typical 1e-12 IEEE tails while preserving meaningful precision
  const rounded = Number(n.toPrecision(12))
  return String(rounded)
}

function parseCellNumber(value: unknown): { num: number; exact: DecimalVal | null } | null {
  if (value === null || value === undefined || typeof value === 'boolean') return null
  if (typeof value === 'number') {
    if (!Number.isFinite(value)) return null
    const text = String(value)
    return { num: value, exact: parseExactDecimal(text) }
  }
  if (typeof value === 'string') {
    const trimmed = value.trim()
    if (!trimmed || !STRICT_NUMBER_RE.test(trimmed)) return null
    const num = Number(trimmed)
    if (!Number.isFinite(num)) return null
    return { num, exact: parseExactDecimal(trimmed) }
  }
  return null
}

function distinctKey(value: unknown): string {
  if (value === null || value === undefined) return '\0NULL'
  if (typeof value === 'string') return `s:${value}`
  if (typeof value === 'number') return `n:${Object.is(value, -0) ? 0 : value}`
  if (typeof value === 'boolean') return `b:${value}`
  try {
    return `o:${JSON.stringify(value)}`
  } catch {
    return `o:${String(value)}`
  }
}

export function computeSelectionMetrics(cells: readonly unknown[], rowCount: number): SelectionMetrics {
  let nonEmptyCount = 0
  const distinctSet = new Set<string>()
  const parsedNumbers: { num: number; exact: DecimalVal | null }[] = []

  for (const cell of cells) {
    distinctSet.add(distinctKey(cell))
    if (cell !== null && cell !== undefined && cell !== '') {
      nonEmptyCount++
    }
    const parsed = parseCellNumber(cell)
    if (parsed !== null) {
      parsedNumbers.push(parsed)
    }
  }

  if (parsedNumbers.length === 0) {
    return {
      sum: null,
      average: null,
      median: null,
      min: null,
      max: null,
      count: nonEmptyCount,
      distinct: distinctSet.size,
      cells: cells.length,
      rows: Math.max(0, rowCount),
      numericCount: 0,
      exact: { sum: null, average: null, median: null, min: null, max: null },
    }
  }

  const allExact = parsedNumbers.every(p => p.exact !== null)
  if (allExact) {
    const decimals = parsedNumbers.map(p => p.exact!)
    const maxScale = decimals.reduce((acc, d) => Math.max(acc, d.scale), 0)
    const scaled = decimals.map(d => d.unscaled * pow10(maxScale - d.scale))
    scaled.sort((a, b) => (a < b ? -1 : a > b ? 1 : 0))

    let sumScaled = 0n
    for (const s of scaled) sumScaled += s
    const minScaled = scaled[0]
    const maxScaled = scaled[scaled.length - 1]
    const mid = Math.floor(scaled.length / 2)

    let medianStr: string
    if (scaled.length % 2 === 1) {
      medianStr = formatScaledBigInt(scaled[mid], maxScale)
    } else {
      const avgTwoScaled = (scaled[mid - 1] + scaled[mid]) * 5n
      medianStr = formatScaledBigInt(avgTwoScaled, maxScale + 1)
    }

    const sumStr = formatScaledBigInt(sumScaled, maxScale)
    const avgStr = divideScaledExact(sumScaled, maxScale, scaled.length)
    const minStr = formatScaledBigInt(minScaled, maxScale)
    const maxStr = formatScaledBigInt(maxScaled, maxScale)

    return {
      sum: Number(sumStr),
      average: Number(avgStr),
      median: Number(medianStr),
      min: Number(minStr),
      max: Number(maxStr),
      count: nonEmptyCount,
      distinct: distinctSet.size,
      cells: cells.length,
      rows: Math.max(0, rowCount),
      numericCount: parsedNumbers.length,
      exact: {
        sum: sumStr,
        average: avgStr,
        median: medianStr,
        min: minStr,
        max: maxStr,
      },
    }
  }

  const nums = parsedNumbers.map(p => p.num).sort((a, b) => a - b)
  const sum = nums.reduce((a, b) => a + b, 0)
  const avg = sum / nums.length
  const mid = Math.floor(nums.length / 2)
  const median = nums.length % 2 === 1 ? nums[mid] : (nums[mid - 1] + nums[mid]) / 2
  const min = nums[0]
  const max = nums[nums.length - 1]

  return {
    sum,
    average: avg,
    median,
    min,
    max,
    count: nonEmptyCount,
    distinct: distinctSet.size,
    cells: cells.length,
    rows: Math.max(0, rowCount),
    numericCount: nums.length,
    exact: {
      sum: formatFloatClean(sum),
      average: formatFloatClean(avg),
      median: formatFloatClean(median),
      min: formatFloatClean(min),
      max: formatFloatClean(max),
    },
  }
}

export function formatMetricValue(metrics: SelectionMetrics, key: SelectionMetricKey): string {
  switch (key) {
    case 'sum':
      return metrics.exact.sum ?? '—'
    case 'average':
      return metrics.exact.average ?? '—'
    case 'median':
      return metrics.exact.median ?? '—'
    case 'min':
      return metrics.exact.min ?? '—'
    case 'max':
      return metrics.exact.max ?? '—'
    case 'count':
      return String(metrics.count)
    case 'distinct':
      return String(metrics.distinct)
    case 'cells':
      return String(metrics.cells)
    case 'rows':
      return String(metrics.rows)
  }
}

export function resolveDisplayMetricKey(
  metrics: SelectionMetrics,
  preferred: SelectionMetricKey,
): SelectionMetricKey {
  if (
    metrics.numericCount === 0 &&
    (preferred === 'sum' || preferred === 'average' || preferred === 'median' || preferred === 'min' || preferred === 'max')
  ) {
    return 'count'
  }
  return preferred
}

export function loadPreferredMetric(): SelectionMetricKey {
  try {
    const raw = localStorage.getItem(PREF_STORAGE_KEY)
    if (raw && METRIC_SET.has(raw)) return raw as SelectionMetricKey
  } catch {
    // ignore storage failures
  }
  return 'sum'
}

export function savePreferredMetric(key: SelectionMetricKey): void {
  try {
    localStorage.setItem(PREF_STORAGE_KEY, key)
  } catch {
    // ignore storage failures
  }
}
