// Frontend bridge to the automation workbench (scheduled tasks / skills / MCP
// connections / prompt history). Desktop-only for now — the server head wires
// the same store behind authenticated dispatch.
import { isTauri } from './ssh'

// ---- Mock data (browser/dev only): lets the panels render fully outside the
// Tauri shell so the UI can be visually verified. Never hits the backend. ----

const MOCK_TASKS: ScheduledTask[] = [
  { id: 't1', name: '每日数据库备份巡检', trigger: { type: 'cron', expr: '0 2 * * *' }, kind: 'shell', script: 'pg_dump -Fc prod > /backup/prod.dump', targetRef: 'postgres-prod', skillIds: [], mcpIds: [], policy: 'reject', whitelist: [], enabled: true, autoConfirmed: false, ownerId: 'local' },
  { id: 't2', name: '磁盘空间告警检查', trigger: { type: 'interval', seconds: 1800 }, kind: 'prompt', prompt: '检查磁盘空间，超过 80% 时汇总最大文件并给出清理建议', targetRef: 'web-01', skillIds: ['s1'], mcpIds: ['m1'], policy: 'reject', whitelist: [], enabled: true, autoConfirmed: false, ownerId: 'local' },
  { id: 't3', name: 'Nginx 日志错误分析', trigger: { type: 'once', at: '2026-08-23T22:30:00Z' }, kind: 'prompt', prompt: '分析今天的 Nginx 5xx 错误', targetRef: 'nginx-02', skillIds: ['s1'], mcpIds: ['m1', 'm2'], policy: 'auto', whitelist: [], enabled: false, autoConfirmed: true, ownerId: 'local' },
  { id: 't4', name: 'SSL 证书到期提醒', trigger: { type: 'cron', expr: '0 9 * * 1' }, kind: 'shell', script: 'check-ssl --days 14', targetRef: 'all-hosts', skillIds: [], mcpIds: [], policy: 'reject', whitelist: [], enabled: true, autoConfirmed: false, ownerId: 'local' },
]

const MOCK_SKILLS: Skill[] = [
  { id: 'builtin-linux-health', slug: 'linux-health', name: 'Linux 主机与 GPU 综合体检', nameEn: 'Linux Host & GPU Health Check', description: 'USE 60 秒体检；自动探测 NVIDIA GPU 并逐卡检查温度/功耗/ECC/Xid/PCIe/NVLink', descriptionEn: '60s USE check with automatic per-GPU inspection', scope: 'global', promptTemplate: '对主机 {{target}} ({{host}}) 执行全面只读健康体检。', riskPolicy: 'readonly', source: { type: 'builtin', catalogVersion: 1 }, version: 1, enabled: true, ownerId: 'local', category: 'inspection', targetKind: 'ssh', engines: [], tags: ['linux', 'gpu', 'host'], saveReport: true },
  { id: 'builtin-gpu-probe', slug: 'gpu-probe', name: 'AI 服务器 GPU 深度巡检', nameEn: 'AI Server GPU Deep Probe', description: '逐卡检查负载、显存、温度、功耗、ECC、Xid、Retired Pages、PCIe 与 NVLink', descriptionEn: 'Per-GPU hardware probe for AI servers', scope: 'global', promptTemplate: '对 AI 服务器 {{target}} 执行 GPU 深度巡检。', riskPolicy: 'readonly', source: { type: 'builtin', catalogVersion: 1 }, version: 1, enabled: true, ownerId: 'local', category: 'inspection', targetKind: 'ssh', engines: [], tags: ['gpu', 'nvidia', 'xid'], saveReport: true },
  { id: 'builtin-gp-health', slug: 'gp-health', name: 'Greenplum (GP) 集群巡检', nameEn: 'Greenplum (GP) Cluster Inspection', description: 'Segment 状态、数据倾斜、表膨胀、Workfile Spill 与资源组', descriptionEn: 'GP segment health, skew, bloat & workfile spill', scope: 'global', promptTemplate: '对 Greenplum {{target}} 执行集群只读巡检。', riskPolicy: 'readonly', source: { type: 'builtin', catalogVersion: 1 }, version: 1, enabled: true, ownerId: 'local', category: 'inspection', targetKind: 'db', engines: ['greenplum', 'postgres'], tags: ['gp', 'greenplum'], saveReport: true },
  { id: 'builtin-starrocks-health', slug: 'starrocks-health', name: 'StarRocks 集群巡检', nameEn: 'StarRocks Cluster Inspection', description: 'FE/BE/CN 存活与水位、Tablet 倾斜、Compaction 分数与导入任务', descriptionEn: 'StarRocks FE/BE/CN, tablets & compactions', scope: 'global', promptTemplate: '对 StarRocks {{target}} 执行集群只读巡检。', riskPolicy: 'readonly', source: { type: 'builtin', catalogVersion: 1 }, version: 1, enabled: true, ownerId: 'local', category: 'inspection', targetKind: 'db', engines: ['starrocks', 'doris', 'selectdb'], tags: ['sr', 'starrocks'], saveReport: true },
  { id: 'builtin-dameng-health', slug: 'dameng-health', name: '达梦（DM8）数据库巡检', nameEn: 'Dameng (DM8) Database Inspection', description: '实例与 License 到期预警、会话水位、锁等待/死锁、表空间与内存池', descriptionEn: 'DM8 instance, License expiry, locks & tablespaces', scope: 'global', promptTemplate: '对达梦 DM8 {{target}} 执行只读巡检。', riskPolicy: 'readonly', source: { type: 'builtin', catalogVersion: 1 }, version: 1, enabled: true, ownerId: 'local', category: 'inspection', targetKind: 'db', engines: ['dameng'], tags: ['dm', 'dm8', '达梦'], saveReport: true },
  { id: 'builtin-oracle-health', slug: 'oracle-health', name: 'Oracle 数据库巡检', nameEn: 'Oracle Database Inspection', description: '实例/PDB、表空间与 FRA、进程上限、锁阻塞链与 RMAN', descriptionEn: 'Oracle instance/PDB, tablespaces, FRA & locks', scope: 'global', promptTemplate: '对 Oracle {{target}} 执行只读巡检。', riskPolicy: 'readonly', source: { type: 'builtin', catalogVersion: 1 }, version: 1, enabled: true, ownerId: 'local', category: 'inspection', targetKind: 'db', engines: ['oracle', 'oceanbase-oracle'], tags: ['ora', 'oracle'], saveReport: true },
  { id: 's1', slug: 'nginx-5xx', name: 'Nginx 故障排查', description: '检查 Nginx 错误日志、5xx 统计与 upstream 状态', scope: 'target', targetRef: 'nginx-02', promptTemplate: '检查 Nginx 错误日志、5xx 统计与 upstream 状态，定位根因。', riskPolicy: 'readonlyPreferred', source: { type: 'import' }, version: 1, enabled: true, ownerId: 'local', category: 'troubleshooting', targetKind: 'ssh', engines: [], tags: ['nginx'], saveReport: false },
]

const MOCK_MCPS: McpConnection[] = [
  { id: 'm1', name: 'Filesystem', transport: 'http', url: 'http://127.0.0.1:8080/mcp', auth: 'none', credential: '', toolAllowlist: [], status: 'connected', discoveredTools: ['read_file', 'write_file', 'list_directory', 'search_files', 'get_file_info', 'move_file', 'delete_file', 'create_directory'], ownerId: 'local' },
  { id: 'm2', name: 'GitHub', transport: 'http', url: 'https://api.githubcopilot.com/mcp', auth: 'bearer', credential: '', toolAllowlist: [], status: 'connected', discoveredTools: ['create_issue', 'list_issues', 'get_pull_request', 'list_repos'], ownerId: 'local' },
  { id: 'm3', name: 'Kubernetes', transport: 'http', url: 'https://k8s.internal/mcp', auth: 'header', credential: '', toolAllowlist: [], status: 'error', discoveredTools: [], ownerId: 'local' },
]

const MOCK_PROMPT_HISTORY: PromptHistoryEntry[] = [
  { id: 'ph1', kind: 'prompt', source: 'task', turnId: 'turn-1', target: 'web-01', text: '磁盘空间告警检查', outcome: 'completed', when: '2026-08-23T16:30:00Z', dur: '3.2s', ownerId: 'local' },
  { id: 'ph2', kind: 'prompt', source: 'chat', turnId: 'turn-2', target: 'nginx-02', text: '分析今天的 Nginx 5xx 错误', outcome: 'failed', when: '2026-08-23T15:00:00Z', dur: '1.1s', ownerId: 'local' },
  { id: 'ph3', kind: 'prompt', source: 'task', turnId: 'turn-3', target: 'postgres-prod', text: '每日数据库备份巡检', outcome: 'completed', when: '2026-08-23T02:00:00Z', dur: '34s', ownerId: 'local' },
]

async function tauriInvoke<T>(cmd: string, args?: Record<string, unknown>): Promise<T> {
  const { invoke } = await import('@tauri-apps/api/core')
  return invoke<T>(cmd, args)
}

// ---- shared wire types (camelCase, mirror the Rust side) ----

export type TaskTrigger =
  | { type: 'cron'; expr: string }
  | { type: 'interval'; seconds: number }
  | { type: 'once'; at: string }
export type TaskKind = 'shell' | 'prompt'
export type TaskPolicy = 'reject' | 'whitelist' | 'auto'

export interface ScheduledTask {
  id: string
  name: string
  trigger: TaskTrigger
  kind: TaskKind
  script?: string
  prompt?: string
  targetRef?: string
  skillIds: string[]
  mcpIds: string[]
  policy: TaskPolicy
  whitelist: string[]
  enabled: boolean
  autoConfirmed: boolean
  ownerId: string
}

export type SkillScope = 'global' | 'target'
export type SkillRisk = 'readonly' | 'readonlyPreferred' | 'confirmedWrite'
export type SkillCategory = 'inspection' | 'troubleshooting' | 'performance' | 'security' | 'changeReview' | 'report'
export type SkillTargetKind = 'any' | 'ssh' | 'db'
export type SkillSource =
  | { type: 'import' }
  | { type: 'url'; url: string }
  | { type: 'builtin'; catalogVersion: number }

export interface Skill {
  id: string
  name: string
  scope: SkillScope
  targetRef?: string
  promptTemplate: string
  riskPolicy: SkillRisk
  source: SkillSource
  version: number
  enabled: boolean
  ownerId: string
  slug?: string
  description?: string
  nameEn?: string
  descriptionEn?: string
  category?: SkillCategory
  targetKind?: SkillTargetKind
  engines?: string[]
  tags?: string[]
  saveReport?: boolean
}

export type McpTransport = 'http'
export type McpAuth = 'none' | 'bearer' | 'header'
export type McpStatus = 'disconnected' | 'connected' | 'error'

export interface DiscoveredTool { name: string; description: string; inputSchema: Record<string, unknown> }

export interface McpConnection {
  id: string
  name: string
  transport: McpTransport
  url: string
  auth: McpAuth
  credential: string // session-only; never persisted
  toolAllowlist: string[]
  status: McpStatus
  discoveredSpecs?: DiscoveredTool[]
  discoveredTools: string[]
  ownerId: string
}

export type PromptSource = 'task' | 'chat'
export type PromptOutcome = 'completed' | 'failed' | 'cancelled' | 'outcomeUnknown'

export type TaskRunStatus = 'success' | 'failed' | 'running' | 'unknown'
export interface TaskRunInfo {
  taskId: string
  status: TaskRunStatus
  summary: string
  at: string
}

export type ProviderProtocol = 'openai' | 'anthropic' | 'ollama'
export type AnthropicAuthMode = 'auto' | 'apiKey' | 'authToken'

export interface PromptHistoryEntry {
  id: string
  kind: 'prompt'
  source: PromptSource
  turnId: string
  target: string
  text: string
  outcome: PromptOutcome
  when: string
  dur: string
  ownerId: string
}

// ---- tasks ----

export async function automationListTasks(): Promise<ScheduledTask[]> {
  if (!isTauri()) return MOCK_TASKS
  return tauriInvoke<ScheduledTask[]>('automation_list_tasks')
}

export async function automationCreateTask(task: Omit<ScheduledTask, 'ownerId'>): Promise<string> {
  if (!isTauri()) return `task ${task.id} saved (mock)`
  return tauriInvoke<string>('automation_create_task', { task })
}

export async function automationDeleteTask(id: string): Promise<void> {
  if (!isTauri()) return
  return tauriInvoke<void>('automation_delete_task', { id })
}

export async function automationSetTaskEnabled(id: string, enabled: boolean): Promise<void> {
  if (!isTauri()) return
  return tauriInvoke<void>('automation_set_task_enabled', { id, enabled })
}

// ---- skills ----

const mockSkills: Skill[] = MOCK_SKILLS.map(s => ({ ...s }))

function renderMockTemplate(template: string, ctx: Record<string, string>): string {
  return template.replace(/\{\{([^{}]+)\}\}/g, (full, key: string) =>
    Object.prototype.hasOwnProperty.call(ctx, key) ? ctx[key] : full,
  )
}

function stripCustomSlugSuffix(slug: string): string {
  return slug.replace(/-custom(?:-\d+)?$/, '') || slug
}

export async function automationListSkills(): Promise<Skill[]> {
  if (!isTauri()) return mockSkills.map(s => ({ ...s }))
  return tauriInvoke<Skill[]>('automation_list_skills')
}

export async function automationImportSkill(
  body: string,
  scope: SkillScope,
  targetRef?: string,
  riskPolicy?: SkillRisk,
): Promise<Skill> {
  return tauriInvoke<Skill>('automation_import_skill', { body, scope, targetRef, riskPolicy })
}

export async function automationInstallSkill(
  url: string,
  scope: SkillScope,
  targetRef?: string,
  riskPolicy?: SkillRisk,
): Promise<Skill> {
  return tauriInvoke<Skill>('automation_install_skill', { url, scope, targetRef, riskPolicy })
}

/** Read a skill-pack file (JSON/Markdown) selected via the dialog. Desktop-only. */
export async function automationReadSkillFile(path: string): Promise<string> {
  return tauriInvoke<string>('automation_read_skill_file', { path })
}

export function automationSearchConfig(key?: string) {
  return tauriInvoke<boolean>('automation_search_config', key === undefined ? {} : { key })
}

export async function automationRenderSkill(
  target: string,
  reference: string,
  meta?: { targetName?: string; engine?: string },
): Promise<string> {
  if (!isTauri()) {
    const match = /^(.*)@v(\d+)$/.exec(reference)
    const id = match ? match[1] : reference
    const ver = match ? Number(match[2]) : undefined
    const skill = mockSkills.find(
      s =>
        s.id === id &&
        s.enabled &&
        (s.scope === 'global' || (!!target && s.targetRef === target)) &&
        (ver === undefined || (ver >= 1 && ver <= s.version)),
    )
    if (!skill) throw new Error('Skill no longer available for this target')
    const label = meta?.targetName?.trim() || target || '当前目标'
    const now = new Date()
    const pad = (n: number) => String(n).padStart(2, '0')
    const date = `${now.getFullYear()}-${pad(now.getMonth() + 1)}-${pad(now.getDate())}`
    const timestamp = `${now.getFullYear()}${pad(now.getMonth() + 1)}${pad(now.getDate())}-${pad(now.getHours())}${pad(now.getMinutes())}${pad(now.getSeconds())}`
    return renderMockTemplate(skill.promptTemplate, {
      target: label,
      host: label,
      db: label,
      engine: meta?.engine?.trim() || (skill.targetKind === 'ssh' ? 'ssh' : 'auto'),
      date,
      timestamp,
      slug: skill.slug || skill.id,
    })
  }
  return tauriInvoke<string>('automation_render_skill', {
    target,
    reference,
    ...(meta?.targetName !== undefined ? { targetName: meta.targetName } : {}),
    ...(meta?.engine !== undefined ? { engine: meta.engine } : {}),
  })
}

export async function automationDuplicateSkill(id: string): Promise<Skill> {
  if (!isTauri()) {
    const source = mockSkills.find(s => s.id === id)
    if (!source) throw new Error(`not found: ${id}`)
    const existingSlugs = new Set(mockSkills.map(s => s.slug).filter(Boolean))
    let nextSlug = ''
    if (source.slug) {
      const base = stripCustomSlugSuffix(source.slug)
      nextSlug = `${base}-custom`
      let idx = 2
      while (existingSlugs.has(nextSlug)) {
        nextSlug = `${base}-custom-${idx}`
        idx += 1
      }
    }
    const baseName = source.name.replace(/（副本）$/, '')
    const baseEn = source.nameEn?.replace(/ \(Copy\)$/, '')
    const copy: Skill = {
      ...source,
      id: `skill-mock-${Date.now()}-${Math.floor(Math.random() * 1000)}`,
      name: `${baseName}（副本）`,
      ...(baseEn ? { nameEn: `${baseEn} (Copy)` } : {}),
      slug: nextSlug || undefined,
      source: { type: 'import' },
      version: 1,
      enabled: true,
    }
    mockSkills.unshift(copy)
    return { ...copy }
  }
  return tauriInvoke<Skill>('automation_duplicate_skill', { id })
}

export async function automationRollbackSkill(id: string, expected: number): Promise<void> {
  if (!isTauri()) {
    const skill = mockSkills.find(s => s.id === id)
    if (!skill) throw new Error(`not found: ${id}`)
    if (skill.source.type === 'builtin') throw new Error('built-in skills cannot be rolled back')
    if (skill.version <= 1 || skill.version !== expected) throw new Error('no earlier skill version')
    return
  }
  return tauriInvoke<void>('automation_rollback_skill', { id, expected })
}

export async function automationDeleteSkill(id: string): Promise<void> {
  if (!isTauri()) {
    const idx = mockSkills.findIndex(s => s.id === id)
    if (idx === -1) throw new Error(`not found: ${id}`)
    if (mockSkills[idx].source.type === 'builtin') {
      throw new Error('built-in skills cannot be deleted; disable them instead')
    }
    mockSkills.splice(idx, 1)
    return
  }
  return tauriInvoke<void>('automation_delete_skill', { id })
}

export async function automationSetSkillEnabled(id: string, enabled: boolean): Promise<void> {
  if (!isTauri()) {
    const skill = mockSkills.find(s => s.id === id)
    if (!skill) throw new Error(`not found: ${id}`)
    skill.enabled = enabled
    return
  }
  return tauriInvoke<void>('automation_set_skill_enabled', { id, enabled })
}

// ---- MCP connections ----

export async function automationListMcps(): Promise<McpConnection[]> {
  if (!isTauri()) return MOCK_MCPS
  return tauriInvoke<McpConnection[]>('automation_list_mcps')
}

export async function automationAddMcp(conn: Omit<McpConnection, 'ownerId'>): Promise<string> {
  return tauriInvoke<string>('automation_add_mcp', { conn })
}

export async function automationDeleteMcp(id: string): Promise<void> {
  return tauriInvoke<void>('automation_delete_mcp', { id })
}

export async function automationTestMcp(conn: McpConnection): Promise<DiscoveredTool[]> {
  return tauriInvoke<DiscoveredTool[]>('automation_test_mcp', { conn })
}

// ---- prompt history ----

export async function automationListPromptHistory(): Promise<PromptHistoryEntry[]> {
  if (!isTauri()) return MOCK_PROMPT_HISTORY
  return tauriInvoke<PromptHistoryEntry[]>('automation_list_prompt_history')
}

export async function automationClearPromptHistory(): Promise<void> {
  return tauriInvoke<void>('automation_clear_prompt_history')
}

export async function automationDeletePromptHistory(id: string): Promise<void> {
  return tauriInvoke<void>('automation_delete_prompt_history', { id })
}

// ---- task run results + provider (prompt tasks) ----

const MOCK_RESULTS: TaskRunInfo[] = [
  { taskId: 't1', status: 'success', summary: '34s', at: '2026-08-23T02:00:00Z' },
  { taskId: 't2', status: 'failed', summary: '敏感命令被拒', at: '2026-08-23T16:30:00Z' },
  { taskId: 't4', status: 'success', summary: '12s', at: '2026-08-23T09:00:00Z' },
]

export async function automationTaskResults(): Promise<TaskRunInfo[]> {
  if (!isTauri()) return MOCK_RESULTS
  return tauriInvoke<TaskRunInfo[]>('automation_task_results')
}

/** Report the currently-active connection so natural-language task creation
 *  defaults its target to it. Empty clears the default. */
export async function automationSetActiveTarget(target: string): Promise<void> {
  if (!isTauri()) return
  return tauriInvoke<void>('automation_set_active_target', { target })
}

/** Scheduler last-tick time (null if the loop isn't running). */
export async function automationSchedulerHeartbeat(): Promise<string | null> {
  if (!isTauri()) return new Date().toISOString()
  return tauriInvoke<string | null>('automation_scheduler_heartbeat')
}

export async function automationSetProvider(
  protocol: ProviderProtocol,
  baseUrl: string,
  model: string,
  anthropicAuthMode: AnthropicAuthMode,
  credential: string,
): Promise<void> {
  if (!isTauri()) return
  return tauriInvoke<void>('automation_set_provider', {
    protocol,
    baseUrl,
    model,
    anthropicAuthMode,
    credential,
  })
}
