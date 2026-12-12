/**
 * Layer 1 of the 3-layer SQL Web Worker architecture: pure, DOM-free SQL analysis kernel.
 *
 * Runs identically inside:
 * - Vite module Web Worker (`sqlAnalysis.worker.ts`)
 * - Vitest / Node unit tests (`sqlAnalysisCore.test.ts`)
 * - Main-thread fallback when Web Workers are unavailable or crash (`sqlWorkerClient.ts`)
 */

import { EditorState } from '@codemirror/state'
import { ensureSyntaxTree } from '@codemirror/language'
import { dialectFor } from './sqlDialect'
import {
  sqlIssuesAt,
  SQL_DIAGNOSTIC_MAX_CHARS,
  type SqlIssue,
  type SqlDiagnosticSchema,
} from './sqlDiagnosticAnalysis'
import {
  extractSqlParameters,
  matchDollarQuoteTag,
  type SqlParameterOccurrence,
} from './sqlParameters'

export interface SqlStatementSpan {
  index: number
  from: number
  to: number
  startLine: number
  endLine: number
  sql: string
  firstKeyword: string
}

export interface SqlFoldRange {
  from: number
  to: number
}

export interface SqlTableReference {
  schema?: string
  table: string
  alias?: string
  from: number
  to: number
}

export interface SqlWorkerIssue extends SqlIssue {
  suggestion?: string
}

export interface SqlAnalysisRequest {
  seq: number
  sql: string
  engine?: string
  schema?: SqlDiagnosticSchema
  checkReferences?: boolean
}

export interface SqlAnalysisResponse {
  seq: number
  diagnostics: SqlWorkerIssue[]
  statements: SqlStatementSpan[]
  parameters: SqlParameterOccurrence[]
  foldRanges: SqlFoldRange[]
  referencedTables: SqlTableReference[]
  elapsedMs: number
}

const CONFUSABLE_MAP: Record<string, string> = {
  '；': ';',
  '，': ',',
  '（': '(',
  '）': ')',
  '＝': '=',
}

/** Compute bounded Levenshtein distance for Quick Fix identifier suggestions. */
function levenshtein(a: string, b: string, maxDist = 3): number {
  const al = a.toLowerCase()
  const bl = b.toLowerCase()
  if (Math.abs(al.length - bl.length) > maxDist) return maxDist + 1
  if (al === bl) return 0
  const prev = new Array<number>(bl.length + 1)
  const curr = new Array<number>(bl.length + 1)
  for (let j = 0; j <= bl.length; j++) prev[j] = j
  for (let i = 1; i <= al.length; i++) {
    curr[0] = i
    let rowMin = i
    for (let j = 1; j <= bl.length; j++) {
      const cost = al[i - 1] === bl[j - 1] ? 0 : 1
      curr[j] = Math.min(prev[j] + 1, curr[j - 1] + 1, prev[j - 1] + cost)
      if (curr[j] < rowMin) rowMin = curr[j]
    }
    if (rowMin > maxDist) return maxDist + 1
    for (let j = 0; j <= bl.length; j++) prev[j] = curr[j]
  }
  return prev[bl.length]
}

export function closestIdentifier(needle: string, candidates: Iterable<string>): string | undefined {
  const clean = needle.replace(/^["`[]|["`\]]$/g, '')
  if (!clean) return undefined
  let best: string | undefined
  let bestDist = 3
  for (const candidate of candidates) {
    if (!candidate) continue
    const d = levenshtein(clean, candidate, bestDist - 1)
    if (d > 0 && d < bestDist) {
      bestDist = d
      best = candidate
    }
  }
  return best
}

function unquoteSimple(raw: string): string {
  const t = raw.trim()
  if (t.length >= 2) {
    if ((t.startsWith('"') && t.endsWith('"')) || (t.startsWith('`') && t.endsWith('`'))) {
      return t.slice(1, -1)
    }
    if (t.startsWith('[') && t.endsWith(']')) {
      return t.slice(1, -1)
    }
  }
  return t
}

const NON_ALIAS_KEYWORDS = new Set([
  'where', 'join', 'inner', 'left', 'right', 'full', 'cross', 'outer', 'natural',
  'on', 'using', 'group', 'order', 'having', 'limit', 'offset', 'fetch', 'union',
  'intersect', 'except', 'set', 'values', 'returning', 'into', 'for', 'window',
  'qualify', 'when', 'then', 'else', 'end', 'as', 'from', 'select', 'and', 'or',
])

interface ScanToken {
  kind: 'word' | 'punct' | 'ident'
  raw: string
  upper: string
  from: number
  to: number
  line: number
}

interface FastScanOutput {
  statements: SqlStatementSpan[]
  foldRanges: SqlFoldRange[]
  referencedTables: SqlTableReference[]
  fastIssues: SqlWorkerIssue[]
}

/**
 * Linear O(N) lexical scanner that handles arbitrarily large SQL scripts (500 KB+)
 * in a few milliseconds without blocking the UI thread.
 */
export function scanSqlDocument(sql: string, collectFastIssues: boolean): FastScanOutput {
  const len = sql.length
  const statements: SqlStatementSpan[] = []
  const foldRanges: SqlFoldRange[] = []
  const referencedTables: SqlTableReference[] = []
  const fastIssues: SqlWorkerIssue[] = []

  // Track line number incrementally (1-based)
  let line = 1
  const lineStarts: number[] = [0]

  const parenStack: Array<{ from: number; line: number }> = []
  const blockStack: Array<{ kind: 'begin' | 'case'; from: number; line: number }> = []

  let stmtStart = -1
  let stmtStartLine = 1
  let stmtFirstKw = ''
  let stmtEnd = -1
  let stmtEndLine = 1
  let blockDepth = 0

  // Small rolling window of recent tokens for FROM/JOIN/UPDATE table reference extraction
  const recent: ScanToken[] = []
  const pushRecent = (tok: ScanToken) => {
    recent.push(tok)
    if (recent.length > 8) recent.shift()
  }

  const flushStatement = (endPos: number, endLine: number) => {
    if (stmtStart < 0) return
    const raw = sql.slice(stmtStart, endPos).trim()
    if (raw) {
      const leadingWs = sql.slice(stmtStart, endPos).search(/\S/)
      const actualFrom = leadingWs >= 0 ? stmtStart + leadingWs : stmtStart
      const actualTo = actualFrom + raw.length
      statements.push({
        index: statements.length,
        from: actualFrom,
        to: actualTo,
        startLine: stmtStartLine,
        endLine,
        sql: raw,
        firstKeyword: stmtFirstKw,
      })
      if (endLine > stmtStartLine) {
        // Fold from end of first line to end of statement
        const firstLineEnd = sql.indexOf('\n', actualFrom)
        if (firstLineEnd > actualFrom && firstLineEnd < actualTo) {
          foldRanges.push({ from: firstLineEnd, to: actualTo })
        }
      }
    }
    stmtStart = -1
    stmtFirstKw = ''
    stmtEnd = -1
  }

  let i = 0
  while (i < len) {
    const ch = sql[i]
    const next = sql[i + 1]

    if (ch === '\n') {
      line++
      lineStarts.push(i + 1)
      i++
      continue
    }

    if (ch === ' ' || ch === '\t' || ch === '\r') {
      i++
      continue
    }

    // Line comment
    if (ch === '-' && next === '-') {
      i += 2
      while (i < len && sql[i] !== '\n') i++
      continue
    }

    // Block comment
    if (ch === '/' && next === '*') {
      const start = i
      const startLine = line
      i += 2
      let depth = 1
      while (i < len && depth > 0) {
        if (sql[i] === '\n') {
          line++
          lineStarts.push(i + 1)
          i++
        } else if (sql[i] === '/' && sql[i + 1] === '*') {
          depth++
          i += 2
        } else if (sql[i] === '*' && sql[i + 1] === '/') {
          depth--
          i += 2
        } else {
          i++
        }
      }
      if (depth > 0 && collectFastIssues && fastIssues.length < 100) {
        fastIssues.push({ from: start, to: i, severity: 'error', code: 'unclosedComment' })
      } else if (line > startLine) {
        foldRanges.push({ from: start + 2, to: Math.max(start + 2, i - 2) })
      }
      continue
    }

    // Statement begins at the first non-whitespace, non-comment token
    if (stmtStart < 0 && ch !== ';') {
      stmtStart = i
      stmtStartLine = line
    }

    // Single-quoted string
    if (ch === "'") {
      const start = i
      const prev = i > 0 ? sql[i - 1] : ''
      const backslashEscape = prev === 'e' || prev === 'E'
      let closed = false
      i++
      while (i < len) {
        if (sql[i] === '\n') {
          line++
          lineStarts.push(i + 1)
        }
        if (backslashEscape && sql[i] === '\\' && i + 1 < len) {
          i += 2
          continue
        }
        if (sql[i] === "'") {
          if (sql[i + 1] === "'") {
            i += 2
            continue
          }
          i++
          closed = true
          break
        }
        i++
      }
      if (!closed && collectFastIssues && fastIssues.length < 100) {
        fastIssues.push({ from: start, to: i, severity: 'error', code: 'unclosedString' })
      }
      stmtEnd = i
      stmtEndLine = line
      continue
    }

    // Double-quoted / backtick / bracketed identifier
    if (ch === '"' || ch === '`' || ch === '[') {
      const start = i
      const closeChar = ch === '[' ? ']' : ch
      let closed = false
      i++
      while (i < len) {
        if (sql[i] === '\n') {
          line++
          lineStarts.push(i + 1)
        }
        if (sql[i] === closeChar) {
          if (closeChar !== ']' && sql[i + 1] === closeChar) {
            i += 2
            continue
          }
          i++
          closed = true
          break
        }
        i++
      }
      if (!closed && collectFastIssues && fastIssues.length < 100) {
        fastIssues.push({ from: start, to: i, severity: 'error', code: 'unclosedIdentifier' })
      }
      const raw = sql.slice(start, i)
      pushRecent({ kind: 'ident', raw, upper: raw.toUpperCase(), from: start, to: i, line })
      extractTableRefIfReady(recent, referencedTables)
      stmtEnd = i
      stmtEndLine = line
      continue
    }

    // Dollar-quoted string
    if (ch === '$') {
      const tag = matchDollarQuoteTag(sql, i)
      if (tag) {
        const start = i
        const closeIdx = sql.indexOf(tag, i + tag.length)
        const end = closeIdx >= 0 ? closeIdx + tag.length : len
        for (let k = i; k < end; k++) {
          if (sql[k] === '\n') {
            line++
            lineStarts.push(k + 1)
          }
        }
        if (closeIdx < 0 && collectFastIssues && fastIssues.length < 100) {
          fastIssues.push({ from: start, to: end, severity: 'error', code: 'unclosedString' })
        }
        i = end
        stmtEnd = i
        stmtEndLine = line
        continue
      }
    }

    // Confusable CJK punctuation outside literals/comments
    if (CONFUSABLE_MAP[ch]) {
      if (collectFastIssues && fastIssues.length < 100) {
        fastIssues.push({
          from: i,
          to: i + 1,
          severity: 'warning',
          code: 'confusablePunctuation',
          values: { name: ch, replacement: CONFUSABLE_MAP[ch] },
        })
      }
      i++
      stmtEnd = i
      stmtEndLine = line
      continue
    }

    // Parentheses
    if (ch === '(') {
      parenStack.push({ from: i, line })
      pushRecent({ kind: 'punct', raw: '(', upper: '(', from: i, to: i + 1, line })
      i++
      stmtEnd = i
      stmtEndLine = line
      continue
    }
    if (ch === ')') {
      const open = parenStack.pop()
      if (!open) {
        if (collectFastIssues && fastIssues.length < 100) {
          fastIssues.push({ from: i, to: i + 1, severity: 'error', code: 'unexpectedClose' })
        }
      } else if (line > open.line) {
        foldRanges.push({ from: open.from + 1, to: i })
      }
      pushRecent({ kind: 'punct', raw: ')', upper: ')', from: i, to: i + 1, line })
      i++
      stmtEnd = i
      stmtEndLine = line
      continue
    }

    // Statement terminator `;`
    if (ch === ';') {
      if (parenStack.length === 0 && blockDepth === 0) {
        flushStatement(i + 1, line)
        recent.length = 0
      } else {
        stmtEnd = i + 1
        stmtEndLine = line
      }
      i++
      continue
    }

    // Dot punctuation (schema.table)
    if (ch === '.') {
      pushRecent({ kind: 'punct', raw: '.', upper: '.', from: i, to: i + 1, line })
      i++
      stmtEnd = i
      stmtEndLine = line
      continue
    }

    // Words / unquoted identifiers
    if (/[A-Za-z_\u0080-\uFFFF]/.test(ch)) {
      const start = i
      i++
      while (i < len && /[A-Za-z0-9_$\u0080-\uFFFF]/.test(sql[i])) i++
      const raw = sql.slice(start, i)
      const upper = raw.toUpperCase()
      if (!stmtFirstKw) stmtFirstKw = raw.toLowerCase()

      // Track block constructs for dialect folding and BEGIN...END awareness
      if (upper === 'CASE') {
        blockStack.push({ kind: 'case', from: start, line })
      } else if (upper === 'BEGIN') {
        // Standalone BEGIN TRANSACTION is not a compound block
        const rest = sql.slice(i).trimStart().toUpperCase()
        if (!/^(?:TRANSACTION|TRAN|WORK|DEFERRED|IMMEDIATE|EXCLUSIVE|;|\b$)/.test(rest)) {
          blockStack.push({ kind: 'begin', from: start, line })
          blockDepth++
        }
      } else if (upper === 'END') {
        const top = blockStack.pop()
        if (top) {
          if (top.kind === 'begin' && blockDepth > 0) blockDepth--
          if (line > top.line) {
            foldRanges.push({ from: top.from, to: i })
          }
        }
      }

      pushRecent({ kind: 'word', raw, upper, from: start, to: i, line })
      extractTableRefIfReady(recent, referencedTables)
      stmtEnd = i
      stmtEndLine = line
      continue
    }

    i++
    stmtEnd = i
    stmtEndLine = line
  }

  if (stmtStart >= 0 && stmtEnd > stmtStart) {
    flushStatement(stmtEnd, stmtEndLine)
  }

  if (collectFastIssues && parenStack.length > 0 && fastIssues.length < 100) {
    const lastOpen = parenStack[parenStack.length - 1]
    fastIssues.push({ from: lastOpen.from, to: lastOpen.from + 1, severity: 'error', code: 'unclosedParen' })
  }

  return { statements, foldRanges, referencedTables, fastIssues }
}

const TABLE_INTRO_KEYWORDS = new Set(['FROM', 'JOIN', 'UPDATE', 'INTO'])

function extractTableRefIfReady(recent: ScanToken[], out: SqlTableReference[]): void {
  const n = recent.length
  if (n < 2) return
  const cur = recent[n - 1]
  const prev = recent[n - 2]

  // Case 1: FROM|JOIN|UPDATE|INTO schema.table
  if (
    n >= 4 &&
    (cur.kind === 'word' || cur.kind === 'ident') &&
    prev.kind === 'punct' &&
    prev.raw === '.' &&
    (recent[n - 3].kind === 'word' || recent[n - 3].kind === 'ident') &&
    recent[n - 4].kind === 'word' &&
    TABLE_INTRO_KEYWORDS.has(recent[n - 4].upper)
  ) {
    const schemaTok = recent[n - 3]
    // Replace previously pushed single-part entry for schemaTok if present
    if (out.length > 0 && out[out.length - 1].from === schemaTok.from) {
      out.pop()
    }
    out.push({
      schema: unquoteSimple(schemaTok.raw),
      table: unquoteSimple(cur.raw),
      from: schemaTok.from,
      to: cur.to,
    })
    return
  }

  // Case 2: FROM|JOIN|UPDATE|INTO table
  if (
    (cur.kind === 'word' || cur.kind === 'ident') &&
    prev.kind === 'word' &&
    TABLE_INTRO_KEYWORDS.has(prev.upper) &&
    !NON_ALIAS_KEYWORDS.has(cur.raw.toLowerCase())
  ) {
    out.push({
      table: unquoteSimple(cur.raw),
      from: cur.from,
      to: cur.to,
    })
    return
  }

  // Case 3: Attach optional alias (e.g. `FROM public.orders o` or `FROM orders AS o`)
  if (out.length > 0 && cur.kind === 'word' && !NON_ALIAS_KEYWORDS.has(cur.raw.toLowerCase())) {
    const last = out[out.length - 1]
    if (!last.alias) {
      if (prev.to === last.to) {
        last.alias = unquoteSimple(cur.raw)
      } else if (n >= 3 && prev.kind === 'word' && prev.upper === 'AS' && recent[n - 3].to === last.to) {
        last.alias = unquoteSimple(cur.raw)
      }
    }
  }
}

function attachQuickFixSuggestions(
  issues: SqlIssue[],
  schema: SqlDiagnosticSchema | undefined,
): SqlWorkerIssue[] {
  if (!schema || issues.length === 0) return issues
  const allTables: string[] = []
  const allColumns: string[] = []

  if (schema.namespaces) {
    for (const ns of schema.namespaces) {
      for (const t of ns.tables) allTables.push(t.name)
      for (const v of ns.views) allTables.push(v.name)
    }
  } else if (schema.tables) {
    allTables.push(...schema.tables)
  }

  if (schema.columnCatalogs) {
    for (const byTable of Object.values(schema.columnCatalogs)) {
      for (const cols of Object.values(byTable)) {
        for (const c of cols) allColumns.push(c)
      }
    }
  }

  return issues.map(issue => {
    if (issue.code === 'unknownTable' && issue.values?.name && allTables.length > 0) {
      const suggestion = closestIdentifier(issue.values.name, allTables)
      return suggestion ? { ...issue, suggestion } : issue
    }
    if (issue.code === 'unknownColumn' && issue.values?.name && allColumns.length > 0) {
      const suggestion = closestIdentifier(issue.values.name, allColumns)
      return suggestion ? { ...issue, suggestion } : issue
    }
    return issue
  })
}

/**
 * Pure entry point invoked by the Web Worker (and directly by tests/fallback).
 */
export function analyzeSqlDocument(req: SqlAnalysisRequest): SqlAnalysisResponse {
  const started = typeof performance !== 'undefined' ? performance.now() : Date.now()
  const { seq, sql, engine, schema, checkReferences = true } = req

  const parameters = extractSqlParameters(sql).occurrences
  const isLarge = sql.length > SQL_DIAGNOSTIC_MAX_CHARS
  const scanned = scanSqlDocument(sql, isLarge)

  let diagnostics: SqlWorkerIssue[] = []
  if (isLarge) {
    diagnostics = scanned.fastIssues
  } else if (sql.trim().length > 0) {
    const state = EditorState.create({
      doc: sql,
      extensions: [dialectFor(engine).language],
    })
    // Ensure CST parse completes cleanly in off-thread Worker / busy CI environments
    // before calling sqlIssuesAt (whose live-editor budget is tightly capped at 20ms).
    ensureSyntaxTree(state, state.doc.length, 250)
    const rawIssues = sqlIssuesAt(state, schema ?? {}, engine, checkReferences)
    diagnostics = attachQuickFixSuggestions(rawIssues, schema)
  }

  const ended = typeof performance !== 'undefined' ? performance.now() : Date.now()
  return {
    seq,
    diagnostics,
    statements: scanned.statements,
    parameters,
    foldRanges: scanned.foldRanges,
    referencedTables: scanned.referencedTables,
    elapsedMs: Math.max(0, Math.round(ended - started)),
  }
}

/**
 * Safely minify SQL into a compact single-line representation while preserving
 * single/double/backtick/dollar-quoted strings and quoted identifiers verbatim.
 */
export function minifySql(sql: string, _engine?: string): string {
  if (!sql.trim()) return ''
  const len = sql.length
  let out = ''
  let pendingSpace = false
  let i = 0

  const emitSpaceIfNeeded = (nextChar: string) => {
    if (!pendingSpace || !out) {
      pendingSpace = false
      return
    }
    const prevChar = out[out.length - 1]
    if (prevChar === '(' || nextChar === ')' || nextChar === ',' || nextChar === ';') {
      pendingSpace = false
      return
    }
    out += ' '
    pendingSpace = false
  }

  while (i < len) {
    const ch = sql[i]
    const next = sql[i + 1]

    // Whitespace
    if (ch === ' ' || ch === '\t' || ch === '\r' || ch === '\n') {
      pendingSpace = true
      i++
      continue
    }

    // Line comment: strip cleanly
    if (ch === '-' && next === '-') {
      i += 2
      while (i < len && sql[i] !== '\n') i++
      pendingSpace = true
      continue
    }

    // Block comment: preserve MySQL executable hints /*! ... */, strip regular comments
    if (ch === '/' && next === '*') {
      const start = i
      const isHint = sql[i + 2] === '!' || sql[i + 2] === '+'
      i += 2
      let depth = 1
      while (i < len && depth > 0) {
        if (sql[i] === '/' && sql[i + 1] === '*') {
          depth++
          i += 2
        } else if (sql[i] === '*' && sql[i + 1] === '/') {
          depth--
          i += 2
        } else {
          i++
        }
      }
      if (isHint) {
        emitSpaceIfNeeded('/')
        out += sql.slice(start, i)
      } else {
        pendingSpace = true
      }
      continue
    }

    // Single-quoted literal
    if (ch === "'") {
      emitSpaceIfNeeded("'")
      const start = i
      const prev = i > 0 ? sql[i - 1] : ''
      const backslashEscape = prev === 'e' || prev === 'E'
      i++
      while (i < len) {
        if (backslashEscape && sql[i] === '\\' && i + 1 < len) {
          i += 2
          continue
        }
        if (sql[i] === "'") {
          if (sql[i + 1] === "'") {
            i += 2
            continue
          }
          i++
          break
        }
        i++
      }
      out += sql.slice(start, i)
      continue
    }

    // Double-quoted / backtick / bracketed identifier
    if (ch === '"' || ch === '`' || ch === '[') {
      emitSpaceIfNeeded(ch)
      const start = i
      const closeChar = ch === '[' ? ']' : ch
      i++
      while (i < len) {
        if (sql[i] === closeChar) {
          if (closeChar !== ']' && sql[i + 1] === closeChar) {
            i += 2
            continue
          }
          i++
          break
        }
        i++
      }
      out += sql.slice(start, i)
      continue
    }

    // Dollar-quoted literal
    if (ch === '$') {
      const tag = matchDollarQuoteTag(sql, i)
      if (tag) {
        emitSpaceIfNeeded('$')
        const closeIdx = sql.indexOf(tag, i + tag.length)
        const end = closeIdx >= 0 ? closeIdx + tag.length : len
        out += sql.slice(i, end)
        i = end
        continue
      }
    }

    emitSpaceIfNeeded(ch)
    out += ch
    if (ch === ',') pendingSpace = true
    i++
  }

  return out.trim()
}
