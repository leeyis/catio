/**
 * Pure 2D virtual-window calculators for DataGrid (.gridrow CSS Grid architecture).
 * Computes vertical row window and horizontal column window with overscan and
 * spacer track widths so header and rows stay subpixel-aligned at any scroll offset.
 */

export const DEFAULT_ROW_OVERSCAN = 8
export const DEFAULT_COL_OVERSCAN = 3

export interface VerticalWindowInput {
  totalRows: number
  rowHeight: number
  scrollTop: number
  viewportHeight: number
  overscan?: number
}

export interface VerticalWindow {
  startIndex: number
  endIndex: number
  offsetTop: number
  totalHeight: number
  paddingTop: number
  paddingBottom: number
  visibleCount: number
}

export interface HorizontalWindowInput {
  columnWidths: number[]
  scrollLeft: number
  viewportWidth: number
  pinnedLeftWidth?: number
  overscan?: number
}

export interface HorizontalWindow {
  startCol: number
  endCol: number
  leftSpacerWidth: number
  rightSpacerWidth: number
  totalWidth: number
  offsets: number[]
}

export function computeVerticalWindow(input: VerticalWindowInput): VerticalWindow {
  const {
    totalRows,
    rowHeight,
    scrollTop,
    viewportHeight,
    overscan = DEFAULT_ROW_OVERSCAN,
  } = input

  if (totalRows <= 0 || rowHeight <= 0 || viewportHeight <= 0) {
    return {
      startIndex: 0,
      endIndex: 0,
      offsetTop: 0,
      totalHeight: Math.max(0, totalRows) * Math.max(0, rowHeight),
      paddingTop: 0,
      paddingBottom: 0,
      visibleCount: 0,
    }
  }

  const totalHeight = totalRows * rowHeight
  const clampedScrollTop = Math.max(0, Math.min(scrollTop, Math.max(0, totalHeight - viewportHeight)))
  const safeOverscan = Math.max(0, Math.floor(overscan))

  const firstVisible = Math.floor(clampedScrollTop / rowHeight)
  const visibleRows = Math.max(1, Math.ceil(viewportHeight / rowHeight))

  const startIndex = Math.max(0, firstVisible - safeOverscan)
  const endIndex = Math.min(totalRows, firstVisible + visibleRows + safeOverscan)
  const visibleCount = Math.max(0, endIndex - startIndex)
  const paddingTop = startIndex * rowHeight
  const paddingBottom = Math.max(0, totalHeight - endIndex * rowHeight)

  return {
    startIndex,
    endIndex,
    offsetTop: paddingTop,
    totalHeight,
    paddingTop,
    paddingBottom,
    visibleCount,
  }
}

export function computeHorizontalWindow(input: HorizontalWindowInput): HorizontalWindow {
  const {
    columnWidths,
    scrollLeft,
    viewportWidth,
    pinnedLeftWidth = 0,
    overscan = DEFAULT_COL_OVERSCAN,
  } = input

  const count = columnWidths.length
  if (count === 0) {
    return {
      startCol: 0,
      endCol: 0,
      leftSpacerWidth: 0,
      rightSpacerWidth: 0,
      totalWidth: 0,
      offsets: [],
    }
  }

  const offsets = new Array<number>(count)
  let totalWidth = 0
  for (let i = 0; i < count; i++) {
    offsets[i] = totalWidth
    totalWidth += Math.max(1, columnWidths[i])
  }

  const availableWidth = Math.max(0, viewportWidth - pinnedLeftWidth)
  if (availableWidth <= 0) {
    return {
      startCol: 0,
      endCol: count,
      leftSpacerWidth: 0,
      rightSpacerWidth: 0,
      totalWidth,
      offsets,
    }
  }

  const clampedScrollLeft = Math.max(0, Math.min(scrollLeft, Math.max(0, totalWidth - availableWidth)))
  const viewEnd = clampedScrollLeft + availableWidth
  const safeOverscan = Math.max(0, Math.floor(overscan))

  // Binary search first column whose right edge > clampedScrollLeft
  let lo = 0
  let hi = count - 1
  while (lo < hi) {
    const mid = (lo + hi) >>> 1
    const right = offsets[mid] + Math.max(1, columnWidths[mid])
    if (right <= clampedScrollLeft) lo = mid + 1
    else hi = mid
  }
  const firstVisible = lo

  // Advance until column left edge >= viewEnd
  let lastVisible = firstVisible
  while (lastVisible < count && offsets[lastVisible] < viewEnd) {
    lastVisible++
  }

  const startCol = Math.max(0, firstVisible - safeOverscan)
  const endCol = Math.min(count, Math.max(firstVisible + 1, lastVisible) + safeOverscan)

  const leftSpacerWidth = offsets[startCol]
  const renderedEndOffset = endCol < count ? offsets[endCol] : totalWidth
  const rightSpacerWidth = Math.max(0, totalWidth - renderedEndOffset)

  return {
    startCol,
    endCol,
    leftSpacerWidth,
    rightSpacerWidth,
    totalWidth,
    offsets,
  }
}
