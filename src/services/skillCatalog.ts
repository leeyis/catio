/**
 * Pure frontend helpers for built-in + custom Skill discovery:
 * - Leading `/token` slash command detection (ignoring Unix paths in prose)
 * - Target/engine relevance matching (SSH vs specific DB engines/profiles)
 * - Localized display name & description helpers
 * - Recent skill usage persistence (`localStorage`) & 4-item swappable batches
 */
import { useSyncExternalStore } from 'react'
import type { Skill } from './automation'

const RECENT_STORAGE_KEY = 'catio.recentSkillIds'
const RECENT_MAX = 20

const ENGINE_ALIASES: Record<string, string> = {
  postgresql: 'postgres',
  pgsql: 'postgres',
  mongo: 'mongodb',
  es: 'elasticsearch',
  dm: 'dameng',
  dm8: 'dameng',
  gp: 'greenplum',
  sr: 'starrocks',
  ck: 'clickhouse',
  ch: 'clickhouse',
}

function normalizeEngineKey(raw: string): string {
  const k = raw.trim().toLowerCase()
  return ENGINE_ALIASES[k] ?? k
}

function normalizeQuery(query: string): string {
  const q = query.trim().toLowerCase()
  return q.startsWith('/') ? q.slice(1) : q
}

/**
 * Matches an in-progress leading slash command (`/` or `/token` with no spaces).
 * Deliberately ignores paths inside prose such as `查看 /var/log/syslog` or
 * completed tokens followed by spaces (`/gpu 3号卡`).
 */
export function parseLeadingSlash(draft: string): string | null {
  const m = /^\/(\S*)$/.exec(draft)
  return m ? m[1] : null
}

/** Return localized skill title (falls back to `skill.name`). */
export function skillDisplayName(skill: Pick<Skill, 'name' | 'nameEn'>, lang: string): string {
  if (lang.toLowerCase().startsWith('en') && skill.nameEn?.trim()) return skill.nameEn
  return skill.name
}

/** Return localized skill description (falls back to `skill.description` or `promptTemplate`). */
export function skillDisplayDescription(
  skill: Pick<Skill, 'description' | 'descriptionEn' | 'promptTemplate'>,
  lang: string,
): string {
  if (lang.toLowerCase().startsWith('en') && skill.descriptionEn?.trim()) return skill.descriptionEn
  if (skill.description?.trim()) return skill.description
  return skill.promptTemplate
}

/** Whether a skill is built-in (read-only catalog item shipped with Catio). */
export function isBuiltinSkill(skill: Pick<Skill, 'source'>): boolean {
  return skill.source?.type === 'builtin'
}

/**
 * Whether a skill is contextually recommended for the active workbench tab.
 * - `targetKind === 'any'` (or omitted on legacy user skills) → always recommended.
 * - Shell/SSH tab → `targetKind === 'ssh'` (or `'any'`).
 * - SQL/DB tab → `targetKind === 'db'` with empty `engines` OR matching `engineId`
 *   (falling back to wire protocol `engine` ONLY when `engineId` is absent, so
 *   protocol-compatible engines like StarRocks/MySQL or openGauss/Postgres don't collide).
 */
export function isSkillRecommendedForTarget(
  skill: Pick<Skill, 'targetKind' | 'engines'>,
  mode: 'sql' | 'shell',
  engineId?: string,
  engine?: string,
): boolean {
  const kind = skill.targetKind ?? 'any'
  if (kind === 'any') return true
  if (mode === 'shell') return kind === 'ssh'
  if (kind !== 'db') return false
  const engines = skill.engines ?? []
  if (engines.length === 0) return true
  const primary = engineId?.trim() ? normalizeEngineKey(engineId) : ''
  const fallback = !primary && engine?.trim() ? normalizeEngineKey(engine) : ''
  const targetKey = primary || fallback
  if (!targetKey) return true
  return engines.some(e => normalizeEngineKey(e) === targetKey)
}

/** Case-insensitive match across slug, localized names/descriptions, engines and tags. */
export function skillMatchesQuery(skill: Skill, query: string): boolean {
  const q = normalizeQuery(query)
  if (!q) return true
  const hay = [
    skill.slug ?? '',
    skill.name,
    skill.nameEn ?? '',
    skill.description ?? '',
    skill.descriptionEn ?? '',
    ...(skill.engines ?? []),
    ...(skill.tags ?? []),
  ]
    .join(' ')
    .toLowerCase()
  return hay.includes(q)
}

export interface SlashSkillPartitions {
  recommended: Skill[]
  others: Skill[]
  flat: Skill[]
}

/** Rank a matching skill for a non-empty slash query (lower is better). */
function queryMatchRank(skill: Skill, q: string): number {
  const slug = (skill.slug ?? '').toLowerCase()
  if (slug === q) return 0
  if (slug.startsWith(q)) return 1
  if (slug.includes(q)) return 2
  const tags = (skill.tags ?? []).map(t => t.toLowerCase())
  if (tags.some(t => t === q)) return 3
  if (tags.some(t => t.startsWith(q))) return 4
  const engines = (skill.engines ?? []).map(e => e.toLowerCase())
  if (engines.some(e => e === q || e.startsWith(q))) return 5
  return 6
}

/**
 * Filter enabled skills for the `/` slash popover, grouping target-relevant
 * skills under `recommended` and remaining matching skills under `others`.
 * When `query` is non-empty, exact/prefix slug & tag matches rank first.
 */
export function filterSlashSkills(
  skills: ReadonlyArray<Skill>,
  query: string,
  mode: 'sql' | 'shell',
  engineId?: string,
  engine?: string,
): SlashSkillPartitions {
  const q = normalizeQuery(query)
  const matched = skills.filter(s => s.enabled !== false && skillMatchesQuery(s, q))
  const rankSort = (list: Skill[]) => {
    if (!q) return list
    return list
      .map((skill, idx) => ({ skill, idx, score: queryMatchRank(skill, q) }))
      .sort((a, b) => (a.score !== b.score ? a.score - b.score : a.idx - b.idx))
      .map(entry => entry.skill)
  }
  const recommended = rankSort(matched.filter(s => isSkillRecommendedForTarget(s, mode, engineId, engine)))
  const others = rankSort(matched.filter(s => !isSkillRecommendedForTarget(s, mode, engineId, engine)))
  return { recommended, others, flat: [...recommended, ...others] }
}

const recentListeners = new Set<() => void>()
let cachedRecentRaw: string | null | undefined = undefined
let cachedRecentIds: string[] = []

function parseRecentSkillIds(raw: string | null): string[] {
  if (!raw) return []
  try {
    const parsed = JSON.parse(raw)
    if (!Array.isArray(parsed)) return []
    return parsed.filter((x): x is string => typeof x === 'string' && x.length > 0).slice(0, RECENT_MAX)
  } catch {
    return []
  }
}

function getRecentSnapshot(): string[] {
  let raw: string | null = null
  try {
    raw = localStorage.getItem(RECENT_STORAGE_KEY)
  } catch {
    raw = null
  }
  if (raw === cachedRecentRaw) return cachedRecentIds
  cachedRecentRaw = raw
  cachedRecentIds = parseRecentSkillIds(raw)
  return cachedRecentIds
}

function emitRecentChange() {
  for (const listener of recentListeners) listener()
}

function subscribeRecent(listener: () => void): () => void {
  recentListeners.add(listener)
  const onStorage = (e: StorageEvent) => {
    if (e.key === null || e.key === RECENT_STORAGE_KEY) listener()
  }
  if (typeof window !== 'undefined') window.addEventListener('storage', onStorage)
  return () => {
    recentListeners.delete(listener)
    if (typeof window !== 'undefined') window.removeEventListener('storage', onStorage)
  }
}

/** Load recently used skill IDs (newest first) from localStorage safely. */
export function loadRecentSkillIds(): string[] {
  return getRecentSnapshot().slice()
}

/** Subscribe reactively to recently used skill IDs across panels/tabs/windows. */
export function useRecentSkillIds(): string[] {
  return useSyncExternalStore(subscribeRecent, getRecentSnapshot, () => [])
}

/** Promote `skillId` to the front of recent skill IDs and persist. */
export function recordRecentSkillId(skillId: string): string[] {
  const next = [skillId, ...getRecentSnapshot().filter(id => id !== skillId)].slice(0, RECENT_MAX)
  const serialized = JSON.stringify(next)
  try {
    localStorage.setItem(RECENT_STORAGE_KEY, serialized)
    cachedRecentRaw = serialized
    cachedRecentIds = next
  } catch {
    cachedRecentRaw = undefined
    cachedRecentIds = next
  }
  emitRecentChange()
  return next
}

export interface SkillBatchResult {
  items: Skill[]
  page: number
  totalPages: number
}

/**
 * Build one swappable batch (`换一批`) for the Catio Agent main view.
 * Orders target-relevant skills first (sorted by recent usage, preserving
 * catalog order for unused items), followed by other enabled skills.
 */
export function buildSkillBatch(
  skills: ReadonlyArray<Skill>,
  recentIds: ReadonlyArray<string>,
  mode: 'sql' | 'shell',
  engineId?: string,
  engine?: string,
  page = 0,
  pageSize = 4,
): SkillBatchResult {
  const enabled = skills.filter(s => s.enabled !== false)
  if (enabled.length === 0) return { items: [], page: 0, totalPages: 0 }

  const rankOf = (id: string) => {
    const idx = recentIds.indexOf(id)
    return idx === -1 ? Number.MAX_SAFE_INTEGER : idx
  }
  const sortByRecent = (list: Skill[]) =>
    list
      .map((skill, origIdx) => ({ skill, origIdx, rank: rankOf(skill.id) }))
      .sort((a, b) => (a.rank !== b.rank ? a.rank - b.rank : a.origIdx - b.origIdx))
      .map(entry => entry.skill)

  const relevant = sortByRecent(enabled.filter(s => isSkillRecommendedForTarget(s, mode, engineId, engine)))
  const others = sortByRecent(enabled.filter(s => !isSkillRecommendedForTarget(s, mode, engineId, engine)))
  const pool = [...relevant, ...others]

  const safeSize = Math.max(1, pageSize)
  const totalPages = Math.max(1, Math.ceil(pool.length / safeSize))
  const normalizedPage = ((page % totalPages) + totalPages) % totalPages
  const start = normalizedPage * safeSize
  return {
    items: pool.slice(start, start + safeSize),
    page: normalizedPage,
    totalPages,
  }
}
