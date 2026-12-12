/**
 * 数据网格「列级结构化筛选」的纯函数求值层。把一棵规则列表(8 种操作符 + AND/OR)
 * 在客户端对当前行集做过滤,与 React 组件解耦,便于单测。
 *
 * 参考 dbx-ref apps/desktop/src/components/grid/DataGrid.vue L506-549 的 StructuredFilterRule
 * 与 lib/dataGridColumnFilter.ts 的 filterModeNeedsValue / parseFilterValue 语义。区别在于
 * dbx 把规则编译成 SQL WHERE 回服务端执行,而 Catio 这里在已加载的行上做本地求值
 * (与现有全局文本搜索一致的客户端路径,保留它并在其上叠加按列筛选)。
 */

/** 8 种操作符,命名与 dbx FilterMode 对齐。 */
export type FilterMode =
  | 'equals'
  | 'not-equals'
  | 'like'
  | 'not-like'
  | 'greater-than'
  | 'less-than'
  | 'is-null'
  | 'is-not-null'

/** 一条结构化筛选规则。conjunction 决定它与「左侧累计结果」如何连接(从左到右)。 */
export interface FilterRule {
  id: string
  columnName: string
  mode: FilterMode
  rawValue: string
  /** 与前一条规则结果的连接方式;第一条规则的 conjunction 被忽略。 */
  conjunction: 'AND' | 'OR'
}

/** is-null / is-not-null 不需要输入值,其余操作符都需要。 */
export function filterModeNeedsValue(mode: FilterMode): boolean {
  return mode !== 'is-null' && mode !== 'is-not-null'
}

/** 一条规则是否「完整可用」:有列名,且需值的操作符填了非空值。 */
export function isRuleComplete(rule: FilterRule): boolean {
  if (!rule.columnName) return false
  if (filterModeNeedsValue(rule.mode) && rule.rawValue.trim().length === 0) return false
  return true
}

/** 同 dbx parseFilterValue 的数值判定:严格的数值字面量(无前后空白)才当数字比较。 */
function isNumericLiteral(text: string): boolean {
  if (!text || text.trim() !== text) return false
  return Number.isFinite(Number(text)) && /^[+-]?(?:\d+\.?\d*|\.\d+)(?:[eE][+-]?\d+)?$/.test(text)
}

/**
 * 对单行求值一条规则。columnLookup 把列名映射到列下标(找不到返回 < 0)。
 * - 列不存在 → 视为 no-op(返回 true),不误杀行,与「不完整规则被跳过」一致。
 * - equals/not-equals:双方都是数值字面量时按数值比较,否则按字符串严格比较(区分大小写)。
 * - like/not-like:大小写不敏感的子串包含。
 * - greater-than/less-than:双方都是数值时按数值比较,否则按字符串字典序。
 * - is-null/is-not-null:仅 null/undefined 视为空(空字符串不算空)。
 */
export function evalRule(row: unknown[], rule: FilterRule, columnLookup: (name: string) => number): boolean {
  const ci = columnLookup(rule.columnName)
  if (ci < 0) return true // 未知列:忽略该规则
  const cell = row[ci]

  if (rule.mode === 'is-null') return cell == null
  if (rule.mode === 'is-not-null') return cell != null

  const raw = rule.rawValue
  const cellStr = cell == null ? '' : String(cell)

  switch (rule.mode) {
    case 'equals':
    case 'not-equals': {
      const eq = numericOrString(cellStr, raw, (a, b) => a === b, (a, b) => a === b)
      return rule.mode === 'equals' ? eq : !eq
    }
    case 'like':
    case 'not-like': {
      const has = cellStr.toLowerCase().includes(raw.toLowerCase())
      return rule.mode === 'like' ? has : !has
    }
    case 'greater-than':
      return numericOrString(cellStr, raw, (a, b) => a > b, (a, b) => a > b)
    case 'less-than':
      return numericOrString(cellStr, raw, (a, b) => a < b, (a, b) => a < b)
  }
}

/** 双方都是数值字面量时用 numCmp,否则用 strCmp。 */
function numericOrString(
  cellStr: string,
  raw: string,
  numCmp: (a: number, b: number) => boolean,
  strCmp: (a: string, b: string) => boolean,
): boolean {
  if (isNumericLiteral(cellStr) && isNumericLiteral(raw)) {
    return numCmp(Number(cellStr), Number(raw))
  }
  return strCmp(cellStr, raw)
}

/**
 * 用规则列表过滤行集。从左到右折叠:第一条完整规则建立初值,其后每条按自己的
 * conjunction(AND/OR)与累计结果结合。不完整的规则被跳过(不影响链)。无任何
 * 完整规则 → 全部保留。
 */
export function filterRows(rows: unknown[][], rules: FilterRule[], columnLookup: (name: string) => number): unknown[][] {
  const active = rules.filter(isRuleComplete)
  if (active.length === 0) return rows
  return rows.filter(row => {
    let acc = evalRule(row, active[0], columnLookup)
    for (let i = 1; i < active.length; i++) {
      const r = evalRule(row, active[i], columnLookup)
      acc = active[i].conjunction === 'OR' ? acc || r : acc && r
    }
    return acc
  })
}

// ── WU-06: Dialect-safe bidirectional WHERE & ORDER BY synchronization ──────

function dialectQuoteFamily(engine?: string): 'mysql' | 'mssql' | 'ansi' {
  const e = (engine ?? '').toLowerCase()
  if (e === 'mysql' || e === 'mariadb' || e === 'tidb' || e === 'clickhouse' || e === 'doris' || e === 'starrocks') {
    return 'mysql'
  }
  if (e === 'sqlserver' || e === 'mssql') {
    return 'mssql'
  }
  return 'ansi'
}

export function quoteSqlIdent(name: string, engine?: string): string {
  const fam = dialectQuoteFamily(engine)
  if (fam === 'mysql') return '`' + name.replace(/`/g, '``') + '`'
  if (fam === 'mssql') return '[' + name.replace(/]/g, ']]') + ']'
  return '"' + name.replace(/"/g, '""') + '"'
}

export function escapeSqlStringLiteral(raw: string, engine?: string): string {
  const fam = dialectQuoteFamily(engine)
  let escaped = raw.replace(/'/g, "''")
  if (fam === 'mysql') {
    escaped = escaped.replace(/\\/g, '\\\\')
  }
  return `'${escaped}'`
}

export function isNumericColumnType(columnType?: string): boolean {
  if (!columnType) return false
  const base = columnType.trim().toLowerCase().replace(/\(.*\)/, '').trim()
  const firstToken = base.split(/\s+/)[0] ?? ''
  return /^(?:tiny|small|medium|big)?(?:int|integer|serial)(?:2|4|8|16|32|64|128|256)?$|^u?int(?:8|16|32|64|128|256)?$|^(?:numeric|decimal|dec|fixed|number|float|float4|float8|double|real|money|smallmoney)$/.test(
    firstToken,
  )
}

function normalizeNumericLiteral(text: string): string {
  return text.replace(/^([+-]?)0+(?=\d)/, '$1')
}

function sqlLiteralForDistinctValue(value: unknown, engine?: string): string {
  if (value === null || value === undefined) return 'NULL'
  if (typeof value === 'boolean') {
    return dialectQuoteFamily(engine) === 'mssql' ? (value ? '1' : '0') : (value ? 'TRUE' : 'FALSE')
  }
  if (typeof value === 'number' && Number.isFinite(value)) return String(value)
  // Strings (including numeric-looking strings like zip code '00123') MUST keep single quotes.
  return escapeSqlStringLiteral(String(value), engine)
}

function sqlLiteralForRuleValue(rawValue: string, engine?: string, columnType?: string): string {
  if (isNumericColumnType(columnType) && isNumericLiteral(rawValue)) {
    return normalizeNumericLiteral(rawValue)
  }
  return escapeSqlStringLiteral(rawValue, engine)
}

function buildRuleSql(rule: FilterRule, engine?: string, columnType?: string): string {
  const col = quoteSqlIdent(rule.columnName, engine)
  switch (rule.mode) {
    case 'is-null':
      return `${col} IS NULL`
    case 'is-not-null':
      return `${col} IS NOT NULL`
    case 'equals':
      return `${col} = ${sqlLiteralForRuleValue(rule.rawValue, engine, columnType)}`
    case 'not-equals':
      return `${col} != ${sqlLiteralForRuleValue(rule.rawValue, engine, columnType)}`
    case 'greater-than':
      return `${col} > ${sqlLiteralForRuleValue(rule.rawValue, engine, columnType)}`
    case 'less-than':
      return `${col} < ${sqlLiteralForRuleValue(rule.rawValue, engine, columnType)}`
    case 'like':
      return `${col} LIKE ${escapeSqlStringLiteral(`%${rule.rawValue}%`, engine)}`
    case 'not-like':
      return `${col} NOT LIKE ${escapeSqlStringLiteral(`%${rule.rawValue}%`, engine)}`
  }
}

export function buildDistinctPredicateSql(
  columnName: string,
  values: readonly unknown[],
  engine?: string,
): string {
  if (values.length === 0) return ''
  const col = quoteSqlIdent(columnName, engine)
  const hasNull = values.some(v => v === null || v === undefined)
  const nonNulls = values.filter(v => v !== null && v !== undefined)
  const parts: string[] = []
  if (nonNulls.length === 1) {
    parts.push(`${col} = ${sqlLiteralForDistinctValue(nonNulls[0], engine)}`)
  } else if (nonNulls.length > 1) {
    parts.push(`${col} IN (${nonNulls.map(v => sqlLiteralForDistinctValue(v, engine)).join(', ')})`)
  }
  if (hasNull) {
    parts.push(`${col} IS NULL`)
  }
  if (parts.length === 0) return ''
  return parts.length === 1 ? parts[0] : `(${parts.join(' OR ')})`
}

/**
 * Compile structured FilterRule[] (and optional per-column distinct IN filters)
 * into a dialect-safe SQL WHERE fragment ready to populate `SqlClauseInput`.
 */
export function buildWhereFromRules(
  rules: readonly FilterRule[],
  engine?: string,
  distinctFilters?: Record<string, readonly unknown[]>,
  columnTypes?: Record<string, string>,
): string {
  const active = rules.filter(isRuleComplete)
  let sql = ''
  active.forEach((rule, idx) => {
    const frag = buildRuleSql(rule, engine, columnTypes?.[rule.columnName])
    sql = idx === 0 ? frag : `${sql} ${rule.conjunction} ${frag}`
  })
  if (distinctFilters) {
    for (const [colName, vals] of Object.entries(distinctFilters)) {
      if (!vals || vals.length === 0) continue
      const frag = buildDistinctPredicateSql(colName, vals, engine)
      if (!frag) continue
      sql = sql ? `${sql} AND ${frag}` : frag
    }
  }
  return sql
}

function unquoteIdent(token: string): string | null {
  const t = token.trim()
  if (t.length >= 2 && t.startsWith('"') && t.endsWith('"')) {
    return t.slice(1, -1).replace(/""/g, '"')
  }
  if (t.length >= 2 && t.startsWith('`') && t.endsWith('`')) {
    return t.slice(1, -1).replace(/``/g, '`')
  }
  if (t.length >= 2 && t.startsWith('[') && t.endsWith(']')) {
    return t.slice(1, -1).replace(/]]/g, ']')
  }
  if (/^[A-Za-z_][A-Za-z0-9_$]*$/.test(t)) return t
  return null
}

function unquoteSqlLiteral(token: string): string | null {
  const t = token.trim()
  if (t.length >= 2 && t.startsWith("'") && t.endsWith("'")) {
    return t.slice(1, -1).replace(/''/g, "'")
  }
  if (isNumericLiteral(t)) return t
  return null
}

/**
 * Split a simple top-level AND / OR chain outside single/double/backtick/bracket quotes and parens.
 * Returns null if parentheses or unmatched quotes prevent safe round-trip parsing.
 */
function splitTopLevelConjunctions(sql: string): { conjunction: 'AND' | 'OR'; expr: string }[] | null {
  const parts: { conjunction: 'AND' | 'OR'; expr: string }[] = []
  let quote: string | null = null
  let depth = 0
  let start = 0
  let nextConj: 'AND' | 'OR' = 'AND'

  for (let i = 0; i < sql.length; i++) {
    const ch = sql[i]
    if (quote) {
      const close = quote === '[' ? ']' : quote
      if (ch === close) {
        if (sql[i + 1] === close) { i++; continue }
        quote = null
      }
      continue
    }
    if (ch === "'" || ch === '"' || ch === '`' || ch === '[') {
      quote = ch
      continue
    }
    if (ch === '(') { depth++; continue }
    if (ch === ')') {
      if (depth === 0) return null
      depth--
      continue
    }
    if (depth === 0) {
      const rest = sql.slice(i)
      const m = /^(\s+)(AND|OR)(\s+)/i.exec(rest)
      if (m) {
        parts.push({ conjunction: nextConj, expr: sql.slice(start, i).trim() })
        nextConj = m[2].toUpperCase() as 'AND' | 'OR'
        i += m[0].length - 1
        start = i + 1
      }
    }
  }
  if (quote !== null || depth !== 0) return null
  const tail = sql.slice(start).trim()
  if (tail) parts.push({ conjunction: nextConj, expr: tail })
  return parts
}

const IDENT_PAT = `(?:"(?:[^"]|"")+"|\`(?:[^\`]|\`\`)+ \`|\\[(?:[^\\]]|\\]\\])+\\]|[A-Za-z_][A-Za-z0-9_$]*)`.replace(' `', '`')

/**
 * Best-effort parser from a structured SQL WHERE string back into `FilterRule[]`.
 * Returns `[]` for blank input, `null` for complex/custom SQL expressions (never destroys user SQL).
 */
export function parseWhereToRules(whereSql: string, validColumns: readonly string[]): FilterRule[] | null {
  const trimmed = whereSql.trim()
  if (!trimmed) return []
  const chunks = splitTopLevelConjunctions(trimmed)
  if (!chunks || chunks.length === 0) return null

  const colLookup = new Map<string, string>()
  for (const c of validColumns) {
    colLookup.set(c, c)
    colLookup.set(c.toLowerCase(), c)
  }

  const rules: FilterRule[] = []
  const nullRe = new RegExp(`^(${IDENT_PAT})\\s+IS\\s+(NOT\\s+)?NULL$`, 'i')
  const likeRe = new RegExp(`^(${IDENT_PAT})\\s+(NOT\\s+)?(?:I?LIKE)\\s+('(?:[^']|'')*')$`, 'i')
  const cmpRe = new RegExp(`^(${IDENT_PAT})\\s*(=|!=|<>|>|<)\\s*('(?:[^']|'')*'|[+-]?(?:\\d+\\.?\\d*|\\.\\d+)(?:[eE][+-]?\\d+)?)$`, 'i')

  for (let idx = 0; idx < chunks.length; idx++) {
    const { conjunction, expr } = chunks[idx]
    if (!expr) return null
    let m: RegExpExecArray | null

    if ((m = nullRe.exec(expr))) {
      const rawCol = unquoteIdent(m[1])
      const col = rawCol ? (colLookup.get(rawCol) ?? colLookup.get(rawCol.toLowerCase())) : null
      if (!col) return null
      rules.push({
        id: `parsed-${idx}`,
        columnName: col,
        mode: m[2] ? 'is-not-null' : 'is-null',
        rawValue: '',
        conjunction,
      })
      continue
    }

    if ((m = likeRe.exec(expr))) {
      const rawCol = unquoteIdent(m[1])
      const col = rawCol ? (colLookup.get(rawCol) ?? colLookup.get(rawCol.toLowerCase())) : null
      const lit = unquoteSqlLiteral(m[3])
      if (!col || lit === null) return null
      const stripped = lit.startsWith('%') && lit.endsWith('%') && lit.length >= 2 ? lit.slice(1, -1) : lit
      rules.push({
        id: `parsed-${idx}`,
        columnName: col,
        mode: m[2] ? 'not-like' : 'like',
        rawValue: stripped,
        conjunction,
      })
      continue
    }

    if ((m = cmpRe.exec(expr))) {
      const rawCol = unquoteIdent(m[1])
      const col = rawCol ? (colLookup.get(rawCol) ?? colLookup.get(rawCol.toLowerCase())) : null
      const lit = unquoteSqlLiteral(m[3])
      if (!col || lit === null) return null
      const op = m[2]
      const mode: FilterMode =
        op === '=' ? 'equals' : op === '!=' || op === '<>' ? 'not-equals' : op === '>' ? 'greater-than' : 'less-than'
      rules.push({
        id: `parsed-${idx}`,
        columnName: col,
        mode,
        rawValue: lit,
        conjunction,
      })
      continue
    }

    return null
  }
  return rules
}

export function buildOrderByClause(sortCol: string | null, sortDir: 'asc' | 'desc', engine?: string): string {
  if (!sortCol) return ''
  return `${quoteSqlIdent(sortCol, engine)} ${sortDir.toUpperCase()}`
}

export function parseOrderByClause(
  orderBySql: string,
  validColumns: readonly string[],
): { column: string; dir: 'asc' | 'desc' } | null {
  const trimmed = orderBySql.trim()
  if (!trimmed) return null
  const re = new RegExp(`^(${IDENT_PAT})(?:\\s+(ASC|DESC))?$`, 'i')
  const m = re.exec(trimmed)
  if (!m) return null
  const rawCol = unquoteIdent(m[1])
  if (!rawCol) return null
  const exact = validColumns.find(c => c === rawCol) ?? validColumns.find(c => c.toLowerCase() === rawCol.toLowerCase())
  if (!exact) return null
  const dir = (m[2]?.toLowerCase() === 'desc' ? 'desc' : 'asc') as 'asc' | 'desc'
  return { column: exact, dir }
}
