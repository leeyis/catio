import { describe, expect, it } from 'vitest'
import {
  computeVerticalWindow,
  computeHorizontalWindow,
  DEFAULT_ROW_OVERSCAN,
  DEFAULT_COL_OVERSCAN,
} from './gridVirtualizer'

describe('gridVirtualizer', () => {
  describe('computeVerticalWindow (10,000 rows)', () => {
    it('computes initial visible window with overscan for 10,000 rows at 600px viewport', () => {
      const win = computeVerticalWindow({
        totalRows: 10_000,
        rowHeight: 36,
        scrollTop: 0,
        viewportHeight: 600,
      })
      expect(win.startIndex).toBe(0)
      expect(win.endIndex).toBeGreaterThan(0)
      expect(win.endIndex - win.startIndex).toBeLessThan(120)
      // ceil(600 / 36) = 17 visible rows + DEFAULT_ROW_OVERSCAN trailing rows
      expect(win.endIndex).toBe(17 + DEFAULT_ROW_OVERSCAN)
      expect(win.paddingTop).toBe(0)
      expect(win.totalHeight).toBe(360_000)
      expect(win.paddingTop + (win.endIndex - win.startIndex) * 36 + win.paddingBottom).toBe(win.totalHeight)
    })

    it('slides row window accurately as scrollTop moves into the middle of 10,000 rows', () => {
      const rowHeight = 36
      const scrollTop = 4_000 * rowHeight // row 4000 at top of viewport
      const win = computeVerticalWindow({
        totalRows: 10_000,
        rowHeight,
        scrollTop,
        viewportHeight: 600,
        overscan: 6,
      })
      expect(win.startIndex).toBe(4_000 - 6)
      expect(win.endIndex).toBe(4_000 + Math.ceil(600 / rowHeight) + 6)
      expect(win.visibleCount).toBeLessThan(120)
      expect(win.paddingTop).toBe(win.startIndex * rowHeight)
      expect(win.paddingTop + win.visibleCount * rowHeight + win.paddingBottom).toBe(10_000 * rowHeight)
    })

    it('clamps cleanly at bottom of 10,000 rows and handles empty / negative inputs', () => {
      const bottom = computeVerticalWindow({
        totalRows: 10_000,
        rowHeight: 36,
        scrollTop: 999_999,
        viewportHeight: 600,
        overscan: 5,
      })
      expect(bottom.endIndex).toBe(10_000)
      expect(bottom.paddingBottom).toBe(0)
      expect(bottom.startIndex).toBeLessThan(10_000)
      expect(bottom.visibleCount).toBeGreaterThan(0)
      expect(bottom.visibleCount).toBeLessThan(120)

      const empty = computeVerticalWindow({
        totalRows: 0,
        rowHeight: 36,
        scrollTop: 0,
        viewportHeight: 600,
      })
      expect(empty.startIndex).toBe(0)
      expect(empty.endIndex).toBe(0)
      expect(empty.totalHeight).toBe(0)
      expect(empty.visibleCount).toBe(0)
    })
  })

  describe('computeHorizontalWindow (80 columns)', () => {
    const colWidths = Array.from({ length: 80 }, (_, i) => (i % 4 === 0 ? 180 : 140))

    it('computes initial horizontal column window + spacers for 80 columns', () => {
      const win = computeHorizontalWindow({
        columnWidths: colWidths,
        scrollLeft: 0,
        viewportWidth: 1000,
        pinnedLeftWidth: 46,
      })
      expect(win.startCol).toBe(0)
      expect(win.endCol).toBeGreaterThan(5)
      expect(win.endCol).toBeLessThan(80)
      expect(win.leftSpacerWidth).toBe(0)
      expect(win.rightSpacerWidth).toBeGreaterThan(0)
      const renderedWidth = colWidths.slice(win.startCol, win.endCol).reduce((s, w) => s + w, 0)
      expect(win.leftSpacerWidth + renderedWidth + win.rightSpacerWidth).toBe(win.totalWidth)
    })

    it('slides column window accurately on horizontal scroll and preserves exact totalWidth', () => {
      const win = computeHorizontalWindow({
        columnWidths: colWidths,
        scrollLeft: 4_500,
        viewportWidth: 900,
        pinnedLeftWidth: 46,
        overscan: DEFAULT_COL_OVERSCAN,
      })
      expect(win.startCol).toBeGreaterThan(15)
      expect(win.endCol).toBeLessThan(80)
      expect(win.leftSpacerWidth).toBeGreaterThan(0)
      expect(win.rightSpacerWidth).toBeGreaterThan(0)
      const renderedWidth = colWidths.slice(win.startCol, win.endCol).reduce((s, w) => s + w, 0)
      expect(win.leftSpacerWidth + renderedWidth + win.rightSpacerWidth).toBe(win.totalWidth)
      expect(win.offsets.length).toBe(80)
      expect(win.offsets[win.startCol]).toBe(win.leftSpacerWidth)
    })

    it('clamps at the far right edge and handles empty column arrays', () => {
      const farRight = computeHorizontalWindow({
        columnWidths: colWidths,
        scrollLeft: 999_999,
        viewportWidth: 1000,
        pinnedLeftWidth: 46,
      })
      expect(farRight.endCol).toBe(80)
      expect(farRight.rightSpacerWidth).toBe(0)
      expect(farRight.startCol).toBeGreaterThan(50)

      const empty = computeHorizontalWindow({
        columnWidths: [],
        scrollLeft: 0,
        viewportWidth: 1000,
      })
      expect(empty.startCol).toBe(0)
      expect(empty.endCol).toBe(0)
      expect(empty.totalWidth).toBe(0)
    })
  })
})
