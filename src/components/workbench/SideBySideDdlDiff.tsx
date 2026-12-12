/* Horizontally scrollable, word-level side-by-side DDL Diff viewer (WU-11).
 * Uses ONLY design tokens (`--diff-add-*`, `--diff-del-*`, `--surface-*`, `--text-*`, `--border-*`);
 * zero hardcoded hex colors, zero wrapped/clipped lines (`min-width: max-content` + `overflow: auto`). */

import { useMemo, useRef } from 'react'

export interface WordSpan {
  text: string
  changed: boolean
}

export interface SideBySideDiffRow {
  kind: 'equal' | 'added' | 'removed' | 'modified'
  sourceLineNo: number | null
  targetLineNo: number | null
  sourceText: string | null
  targetText: string | null
  sourceSpans?: WordSpan[]
  targetSpans?: WordSpan[]
}

const MAX_LCS_LINES = 400
const MAX_LCS_TOKENS = 240

function tokenizeWords(line: string): string[] {
  // Split into identifiers/numbers, whitespace runs, and single punctuation chars for clean SQL word-level diff.
  return line.match(/[A-Za-z0-9_]+|\s+|[^\sA-Za-z0-9_]/g) ?? []
}

function mergeSpans(spans: WordSpan[]): WordSpan[] {
  const merged: WordSpan[] = []
  for (const sp of spans) {
    if (!sp.text) continue
    const last = merged[merged.length - 1]
    if (last && last.changed === sp.changed) {
      last.text += sp.text
    } else {
      merged.push({ ...sp })
    }
  }
  return merged
}

/** Compute word/token-level LCS diff between a paired source line and target line. */
export function computeWordDiff(
  sourceLine: string,
  targetLine: string,
): { sourceSpans: WordSpan[]; targetSpans: WordSpan[] } {
  if (sourceLine === targetLine) {
    return {
      sourceSpans: [{ text: sourceLine, changed: false }],
      targetSpans: [{ text: targetLine, changed: false }],
    }
  }
  const a = tokenizeWords(sourceLine)
  const b = tokenizeWords(targetLine)
  if (a.length > MAX_LCS_TOKENS || b.length > MAX_LCS_TOKENS) {
    return {
      sourceSpans: [{ text: sourceLine, changed: true }],
      targetSpans: [{ text: targetLine, changed: true }],
    }
  }

  const m = a.length
  const n = b.length
  const dp: number[][] = Array.from({ length: m + 1 }, () => new Array<number>(n + 1).fill(0))
  for (let i = m - 1; i >= 0; i--) {
    for (let j = n - 1; j >= 0; j--) {
      dp[i][j] = a[i] === b[j] ? dp[i + 1][j + 1] + 1 : Math.max(dp[i + 1][j], dp[i][j + 1])
    }
  }

  const sourceSpans: WordSpan[] = []
  const targetSpans: WordSpan[] = []
  let i = 0
  let j = 0
  while (i < m && j < n) {
    if (a[i] === b[j]) {
      sourceSpans.push({ text: a[i], changed: false })
      targetSpans.push({ text: b[j], changed: false })
      i++
      j++
    } else if (dp[i + 1][j] >= dp[i][j + 1]) {
      sourceSpans.push({ text: a[i], changed: true })
      i++
    } else {
      targetSpans.push({ text: b[j], changed: true })
      j++
    }
  }
  while (i < m) sourceSpans.push({ text: a[i++], changed: true })
  while (j < n) targetSpans.push({ text: b[j++], changed: true })

  return {
    sourceSpans: mergeSpans(sourceSpans),
    targetSpans: mergeSpans(targetSpans),
  }
}

/** Align source & target DDL lines via LCS and pair adjacent changed blocks for side-by-side word diff. */
export function computeSideBySideLines(sourceText: string, targetText: string): SideBySideDiffRow[] {
  const srcLines = sourceText ? sourceText.replace(/\r\n/g, '\n').split('\n') : []
  const tgtLines = targetText ? targetText.replace(/\r\n/g, '\n').split('\n') : []

  if (srcLines.length > MAX_LCS_LINES || tgtLines.length > MAX_LCS_LINES) {
    const maxLen = Math.max(srcLines.length, tgtLines.length)
    const rows: SideBySideDiffRow[] = []
    for (let idx = 0; idx < maxLen; idx++) {
      const s = srcLines[idx] ?? null
      const t = tgtLines[idx] ?? null
      if (s !== null && t !== null) {
        if (s === t) {
          rows.push({ kind: 'equal', sourceLineNo: idx + 1, targetLineNo: idx + 1, sourceText: s, targetText: t })
        } else {
          const { sourceSpans, targetSpans } = computeWordDiff(s, t)
          rows.push({ kind: 'modified', sourceLineNo: idx + 1, targetLineNo: idx + 1, sourceText: s, targetText: t, sourceSpans, targetSpans })
        }
      } else if (s !== null) {
        rows.push({ kind: 'added', sourceLineNo: idx + 1, targetLineNo: null, sourceText: s, targetText: null })
      } else {
        rows.push({ kind: 'removed', sourceLineNo: null, targetLineNo: idx + 1, sourceText: null, targetText: t })
      }
    }
    return rows
  }

  const m = srcLines.length
  const n = tgtLines.length
  const dp: number[][] = Array.from({ length: m + 1 }, () => new Array<number>(n + 1).fill(0))
  for (let i = m - 1; i >= 0; i--) {
    for (let j = n - 1; j >= 0; j--) {
      dp[i][j] =
        srcLines[i] === tgtLines[j] ? dp[i + 1][j + 1] + 1 : Math.max(dp[i + 1][j], dp[i][j + 1])
    }
  }

  type Op = { kind: 'eq'; si: number; ti: number } | { kind: 'src'; si: number } | { kind: 'tgt'; ti: number }
  const ops: Op[] = []
  let i = 0
  let j = 0
  while (i < m && j < n) {
    if (srcLines[i] === tgtLines[j]) {
      ops.push({ kind: 'eq', si: i, ti: j })
      i++
      j++
    } else if (dp[i + 1][j] >= dp[i][j + 1]) {
      ops.push({ kind: 'src', si: i++ })
    } else {
      ops.push({ kind: 'tgt', ti: j++ })
    }
  }
  while (i < m) ops.push({ kind: 'src', si: i++ })
  while (j < n) ops.push({ kind: 'tgt', ti: j++ })

  // Group contiguous non-equal ops and pair them into aligned modified rows with word-level diff.
  const rows: SideBySideDiffRow[] = []
  let k = 0
  while (k < ops.length) {
    const op = ops[k]
    if (op.kind === 'eq') {
      rows.push({
        kind: 'equal',
        sourceLineNo: op.si + 1,
        targetLineNo: op.ti + 1,
        sourceText: srcLines[op.si],
        targetText: tgtLines[op.ti],
      })
      k++
      continue
    }
    const srcBuf: number[] = []
    const tgtBuf: number[] = []
    while (k < ops.length && ops[k].kind !== 'eq') {
      const cur = ops[k]
      if (cur.kind === 'src') srcBuf.push(cur.si)
      else if (cur.kind === 'tgt') tgtBuf.push(cur.ti)
      k++
    }
    const paired = Math.min(srcBuf.length, tgtBuf.length)
    for (let p = 0; p < paired; p++) {
      const sLine = srcLines[srcBuf[p]]
      const tLine = tgtLines[tgtBuf[p]]
      const { sourceSpans, targetSpans } = computeWordDiff(sLine, tLine)
      rows.push({
        kind: 'modified',
        sourceLineNo: srcBuf[p] + 1,
        targetLineNo: tgtBuf[p] + 1,
        sourceText: sLine,
        targetText: tLine,
        sourceSpans,
        targetSpans,
      })
    }
    for (let p = paired; p < srcBuf.length; p++) {
      rows.push({
        kind: 'added',
        sourceLineNo: srcBuf[p] + 1,
        targetLineNo: null,
        sourceText: srcLines[srcBuf[p]],
        targetText: null,
      })
    }
    for (let p = paired; p < tgtBuf.length; p++) {
      rows.push({
        kind: 'removed',
        sourceLineNo: null,
        targetLineNo: tgtBuf[p] + 1,
        sourceText: null,
        targetText: tgtLines[tgtBuf[p]],
      })
    }
  }

  return rows
}

export interface SideBySideDdlDiffProps {
  sourceTitle: string
  sourceBadge: string
  targetTitle: string
  targetBadge: string
  sourceDdl: string
  targetDdl: string
}

export function SideBySideDdlDiff({
  sourceTitle,
  sourceBadge,
  targetTitle,
  targetBadge,
  sourceDdl,
  targetDdl,
}: SideBySideDdlDiffProps) {
  const rows = useMemo(() => computeSideBySideLines(sourceDdl, targetDdl), [sourceDdl, targetDdl])
  const srcBodyRef = useRef<HTMLDivElement>(null)
  const tgtBodyRef = useRef<HTMLDivElement>(null)
  const syncingRef = useRef(false)

  function syncVerticalScroll(from: HTMLDivElement | null, to: HTMLDivElement | null) {
    if (!from || !to || syncingRef.current) return
    syncingRef.current = true
    to.scrollTop = from.scrollTop
    requestAnimationFrame(() => {
      syncingRef.current = false
    })
  }

  return (
    <div className="sd-diff-grid mono" data-testid="side-by-side-ddl-diff">
      <div className="sd-diff-col">
        <div className="sd-diff-col-hd">
          <span className="ell">{sourceTitle}</span>
          <span className="sd-diff-col-badge">{sourceBadge}</span>
        </div>
        <div
          ref={srcBodyRef}
          className="sd-diff-col-body scrollon"
          data-testid="diff-pane-source"
          onScroll={() => syncVerticalScroll(srcBodyRef.current, tgtBodyRef.current)}
        >
          {rows.map((row, idx) => {
            const isAdd = row.kind === 'added' || row.kind === 'modified'
            const isEmpty = row.sourceText === null
            const cls = isEmpty ? 'sd-diff-line empty' : isAdd ? 'sd-diff-line add' : 'sd-diff-line'
            const sign = isEmpty ? ' ' : isAdd ? '+' : ' '
            return (
              <div key={`s-${idx}`} className={cls}>
                <span className="sd-diff-ln">{row.sourceLineNo ?? ''}</span>
                <span className="sd-diff-sign">{sign}</span>
                <span className="sd-diff-code">
                  {row.sourceSpans
                    ? row.sourceSpans.map((sp, si) =>
                        sp.changed ? (
                          <span key={si} className="sd-dw-add">
                            {sp.text}
                          </span>
                        ) : (
                          <span key={si}>{sp.text}</span>
                        ),
                      )
                    : row.sourceText ?? ' '}
                </span>
              </div>
            )
          })}
        </div>
      </div>

      <div className="sd-diff-col">
        <div className="sd-diff-col-hd">
          <span className="ell">{targetTitle}</span>
          <span className="sd-diff-col-badge">{targetBadge}</span>
        </div>
        <div
          ref={tgtBodyRef}
          className="sd-diff-col-body scrollon"
          data-testid="diff-pane-target"
          onScroll={() => syncVerticalScroll(tgtBodyRef.current, srcBodyRef.current)}
        >
          {rows.map((row, idx) => {
            const isDel = row.kind === 'removed' || row.kind === 'modified'
            const isEmpty = row.targetText === null
            const cls = isEmpty ? 'sd-diff-line empty' : isDel ? 'sd-diff-line del' : 'sd-diff-line'
            const sign = isEmpty ? ' ' : isDel ? '-' : ' '
            return (
              <div key={`t-${idx}`} className={cls}>
                <span className="sd-diff-ln">{row.targetLineNo ?? ''}</span>
                <span className="sd-diff-sign">{sign}</span>
                <span className="sd-diff-code">
                  {row.targetSpans
                    ? row.targetSpans.map((sp, si) =>
                        sp.changed ? (
                          <span key={si} className="sd-dw-del">
                            {sp.text}
                          </span>
                        ) : (
                          <span key={si}>{sp.text}</span>
                        ),
                      )
                    : row.targetText ?? ' '}
                </span>
              </div>
            )
          })}
        </div>
      </div>
    </div>
  )
}
