// Per-connection "hidden schemas" filter for the SchemaBrowser, persisted in
// localStorage so a user's choice to hide databases/schemas they don't care about
// survives reconnects and restarts. Keyed by the stable connection profile id;
// absence means "nothing hidden" (default: show ALL schemas).

const STORAGE_KEY = 'catio-hidden-schemas'
type Store = Record<string, string[]>

/** 隐藏 schema 集合变更时派发的事件名,供 SQL 控制台等其它视图响应式刷新其库下拉。 */
export const HIDDEN_SCHEMAS_EVENT = 'catio:hidden-schemas-changed'

function read(): Store {
  if (typeof localStorage === 'undefined') return {}
  try {
    return JSON.parse(localStorage.getItem(STORAGE_KEY) || '{}') as Store
  } catch {
    return {}
  }
}

/** Hidden schema names for a connection (empty array = show all). */
export function readHiddenSchemas(connKey: string): string[] {
  return read()[connKey] ?? []
}

/** Persist the hidden-schema set for a connection. An empty set clears the entry. */
export function writeHiddenSchemas(connKey: string, hidden: string[]): void {
  if (typeof localStorage === 'undefined') return
  const store = read()
  if (hidden.length) store[connKey] = hidden
  else delete store[connKey]
  try {
    localStorage.setItem(STORAGE_KEY, JSON.stringify(store))
  } catch {
    /* ignore quota */
  }
  // 通知同窗口内其它视图(如 SQL 控制台的库下拉)筛选已变更,实现联动刷新。
  if (typeof window !== 'undefined') {
    window.dispatchEvent(new CustomEvent(HIDDEN_SCHEMAS_EVENT, { detail: { connKey } }))
  }
}

/** Compile non-empty regex strings safely, ignoring malformed patterns without throwing. */
export function compileWhitelistPatterns(patterns?: string[]): RegExp[] {
  if (!patterns || patterns.length === 0) return []
  const compiled: RegExp[] = []
  for (const raw of patterns) {
    const trimmed = raw.trim()
    if (!trimmed) continue
    try {
      compiled.push(new RegExp(trimmed))
    } catch {
      // Ignore malformed user regex so schema browsing never crashes.
    }
  }
  return compiled
}

/** Connection-level database/schema whitelist filter (applied BEFORE tree funnel filter). */
export function filterSchemasByWhitelist(names: string[], patterns?: string[]): string[] {
  const compiled = compileWhitelistPatterns(patterns)
  if (compiled.length === 0) return names
  return names.filter(name => compiled.some(re => re.test(name)))
}

/**
 * Layer 1: connection-level `visibleDatabasePatterns` whitelist regexes.
 * Layer 2: per-connection tree funnel `hidden` set applied strictly on top of whitelisted schemas.
 */
export function resolveVisibleSchemas<T extends { name: string }>(
  schemas: T[],
  whitelistPatterns: string[] | undefined,
  hiddenSet: Set<string>,
): { whitelisted: T[]; visible: T[] } {
  const compiled = compileWhitelistPatterns(whitelistPatterns)
  const whitelisted = compiled.length === 0
    ? schemas
    : schemas.filter(ns => compiled.some(re => re.test(ns.name)))
  const visible = whitelisted.filter(ns => !hiddenSet.has(ns.name))
  return { whitelisted, visible }
}
