/**
 * SQL parameter extraction (`:name` and `${name}`) and safe value substitution.
 *
 * Strictly skips single/double-quoted strings, backtick/bracketed identifiers,
 * PostgreSQL dollar-quoted strings (`$$...$$` / `$tag$...$tag$`), line comments,
 * nested block comments, PostgreSQL type casts (`::type`), and `:=` assignments.
 */

export type SqlParameterSyntax = 'colon' | 'brace'

export interface SqlParameterOccurrence {
  name: string
  raw: string
  syntax: SqlParameterSyntax
  from: number
  to: number
}

export interface SqlParameterExtraction {
  occurrences: SqlParameterOccurrence[]
  uniqueNames: string[]
}

export type SqlParameterMode = 'auto' | 'string' | 'number' | 'null' | 'raw'

export interface SqlParameterBinding {
  value: string
  mode?: SqlParameterMode
}

export interface SqlParameterSubstitutionResult {
  sql: string
  missing: string[]
}

const isIdentStart = (ch: string): boolean => /[A-Za-z_]/.test(ch)
const isIdentChar = (ch: string): boolean => /[A-Za-z0-9_]/.test(ch)
const isBraceIdentChar = (ch: string): boolean => /[A-Za-z0-9_.-]/.test(ch)
const isPrevIdentChar = (ch: string): boolean => /[A-Za-z0-9_$:]/.test(ch)

/** Match a PostgreSQL dollar-quote opening tag at `pos` (`$$` or `$tag$`). */
export function matchDollarQuoteTag(sql: string, pos: number): string | null {
  if (sql[pos] !== '$') return null
  if (sql[pos + 1] === '$') return '$$'
  if (!sql[pos + 1] || !isIdentStart(sql[pos + 1])) return null
  let i = pos + 2
  while (i < sql.length && isIdentChar(sql[i])) i++
  if (sql[i] === '$') return sql.slice(pos, i + 1)
  return null
}

/**
 * Scan `sql` and extract every `:name` and `${name}` parameter occurrence
 * outside strings, identifiers, comments, and `::` casts.
 */
export function extractSqlParameters(sql: string): SqlParameterExtraction {
  const occurrences: SqlParameterOccurrence[] = []
  const seen = new Set<string>()
  const uniqueNames: string[] = []
  const len = sql.length
  let i = 0

  while (i < len) {
    const ch = sql[i]
    const next = sql[i + 1]

    // Line comment: -- ... \n
    if (ch === '-' && next === '-') {
      i += 2
      while (i < len && sql[i] !== '\n') i++
      continue
    }

    // Block comment: /* ... */ (supports nesting for PG/MSSQL)
    if (ch === '/' && next === '*') {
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
      continue
    }

    // Single-quoted string literal (supports '' and E'...' backslash escapes)
    if (ch === "'") {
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
      continue
    }

    // Double-quoted identifier / string
    if (ch === '"') {
      i++
      while (i < len) {
        if (sql[i] === '"') {
          if (sql[i + 1] === '"') {
            i += 2
            continue
          }
          i++
          break
        }
        i++
      }
      continue
    }

    // Backtick-quoted identifier (MySQL / SQLite)
    if (ch === '`') {
      i++
      while (i < len) {
        if (sql[i] === '`') {
          if (sql[i + 1] === '`') {
            i += 2
            continue
          }
          i++
          break
        }
        i++
      }
      continue
    }

    // PostgreSQL dollar-quoted string: $$...$$ or $tag$...$tag$
    if (ch === '$') {
      // ${name} parameter syntax
      if (next === '{') {
        const start = i
        let j = i + 2
        if (j < len && isIdentStart(sql[j])) {
          j++
          while (j < len && isBraceIdentChar(sql[j])) j++
          if (sql[j] === '}') {
            const name = sql.slice(start + 2, j)
            const end = j + 1
            occurrences.push({
              name,
              raw: sql.slice(start, end),
              syntax: 'brace',
              from: start,
              to: end,
            })
            if (!seen.has(name)) {
              seen.add(name)
              uniqueNames.push(name)
            }
            i = end
            continue
          }
        }
      }

      const tag = matchDollarQuoteTag(sql, i)
      if (tag) {
        const closeIdx = sql.indexOf(tag, i + tag.length)
        if (closeIdx >= 0) {
          i = closeIdx + tag.length
        } else {
          i = len
        }
        continue
      }
    }

    // Colon handling: skip PG ::cast, := assignment, and identifier suffixes (foo:bar)
    if (ch === ':') {
      if (next === ':') {
        i += 2
        while (i < len && sql[i] === ':') i++
        continue
      }
      if (next === '=') {
        i += 2
        continue
      }
      const prev = i > 0 ? sql[i - 1] : ''
      if ((!prev || !isPrevIdentChar(prev)) && next && isIdentStart(next)) {
        const start = i
        let j = i + 2
        while (j < len && isIdentChar(sql[j])) j++
        const name = sql.slice(start + 1, j)
        occurrences.push({
          name,
          raw: sql.slice(start, j),
          syntax: 'colon',
          from: start,
          to: j,
        })
        if (!seen.has(name)) {
          seen.add(name)
          uniqueNames.push(name)
        }
        i = j
        continue
      }
    }

    i++
  }

  return { occurrences, uniqueNames }
}

/** Escape a value as a SQL single-quoted string literal. */
export function quoteSqlString(value: string): string {
  return `'${value.replace(/'/g, "''")}'`
}

/** Format one parameter binding into a SQL literal/expression fragment. */
export function formatSqlParameterValue(binding: SqlParameterBinding): string {
  const mode = binding.mode ?? 'auto'
  const raw = binding.value ?? ''
  if (mode === 'null') return 'NULL'
  if (mode === 'raw') return raw
  if (mode === 'string') return quoteSqlString(raw)
  if (mode === 'number') {
    const trimmed = raw.trim()
    if (/^-?\d+(?:\.\d+)?(?:[eE][+-]?\d+)?$/.test(trimmed)) return trimmed
    return quoteSqlString(raw)
  }
  // auto mode
  const trimmed = raw.trim()
  if (!trimmed) return quoteSqlString('')
  if (/^null$/i.test(trimmed)) return 'NULL'
  if (/^-?\d+(?:\.\d+)?$/.test(trimmed)) return trimmed
  if (/^(?:true|false)$/i.test(trimmed)) return trimmed.toUpperCase()
  return quoteSqlString(raw)
}

/**
 * Substitute bound parameter occurrences in `sql` without touching strings,
 * comments, identifiers, or PostgreSQL `::cast` operators.
 */
export function substituteSqlParameters(
  sql: string,
  bindings: Record<string, SqlParameterBinding | undefined>,
): SqlParameterSubstitutionResult {
  const { occurrences } = extractSqlParameters(sql)
  if (occurrences.length === 0) return { sql, missing: [] }

  const missingSet = new Set<string>()
  const missing: string[] = []
  let out = sql

  // Collect missing in forward order for predictable UI ordering
  for (const occ of occurrences) {
    const bound = bindings[occ.name]
    if (!bound) {
      if (!missingSet.has(occ.name)) {
        missingSet.add(occ.name)
        missing.push(occ.name)
      }
    }
  }

  // Replace in reverse offset order so earlier indices stay valid
  for (let idx = occurrences.length - 1; idx >= 0; idx--) {
    const occ = occurrences[idx]
    const bound = bindings[occ.name]
    if (!bound) continue
    const replacement = formatSqlParameterValue(bound)
    out = out.slice(0, occ.from) + replacement + out.slice(occ.to)
  }

  return { sql: out, missing }
}
