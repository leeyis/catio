import { render, screen, fireEvent, within } from '@testing-library/react'
import { describe, it, expect, vi, beforeEach, afterEach } from 'vitest'
import { LanguageProvider } from '../../state/LanguageContext'
import type { AgentConfig } from '../../state/agentConfig'
import type { Connection } from '../../services/types'
import type { Skill } from '../../services/automation'

const baseConfig = (): AgentConfig => ({
  provider: 'ollama', baseUrl: 'http://h', apiKey: '', anthropicAuthMode: 'api-key',
  model: 'claude-sonnet-4', executionMode: 'ask', singleLineCommands: true, maxShellSteps: 8,
})
let mockConfig: AgentConfig = baseConfig()
vi.mock('../../state/agentConfig', () => ({
  useAgentConfig: () => ({ config: mockConfig, update: vi.fn() }),
}))

vi.mock('../../services/db', () => ({
  getSchema: vi.fn(async () => ({ db: 'd1', schemas: [] })),
  tableStructure: vi.fn(async () => ({ comment: '', columns: [], indexes: [], fks: [] })),
}))

import { AIPanel } from './AIPanel'

const hostConn: Connection = { id: 'h-gpu', group: '', kind: 'host', name: 'ai-gpu-01', sub: 'root@10.0.0.1', icon: 'server', status: 'up', proto: 'ssh' }
const dmConn: Connection = { id: 'd-dm', group: '', kind: 'db', name: 'dm-core', sub: 'dm', icon: 'database', status: 'up', engine: 'jdbc', engineId: 'dameng' }

function mkSkill(id: string, slug: string, name: string, targetKind: Skill['targetKind'], engines: string[] = []): Skill {
  return {
    id, slug, name, description: `${name}描述`, scope: 'global',
    promptTemplate: `run ${slug}`, riskPolicy: 'readonly',
    source: { type: 'builtin', catalogVersion: 1 }, version: 1, enabled: true, ownerId: 'local',
    targetKind, engines, tags: [slug], saveReport: true,
  }
}

const SKILLS: Skill[] = [
  mkSkill('builtin-linux-health', 'linux-health', 'Linux 主机与 GPU 综合体检', 'ssh'),
  mkSkill('builtin-gpu-probe', 'gpu-probe', 'AI 服务器 GPU 深度巡检', 'ssh'),
  mkSkill('builtin-disk-full', 'disk-full', '磁盘空间与 Inode 排查', 'ssh'),
  mkSkill('builtin-cpu-mem-diag', 'cpu-mem-diag', 'CPU 飙高与内存 OOM 排查', 'ssh'),
  mkSkill('builtin-network-diag', 'network-diag', '网络与端口故障排查', 'ssh'),
  mkSkill('builtin-dameng-health', 'dameng-health', '达梦（DM8）数据库巡检', 'db', ['dameng']),
]

const wrap = (ui: React.ReactNode) => render(<LanguageProvider>{ui}</LanguageProvider>)

beforeEach(() => {
  mockConfig = baseConfig()
  localStorage.clear()
})

afterEach(() => {
  localStorage.clear()
})

describe('AIPanel built-in skills, recent batch switcher & / slash command', () => {
  it('shows recent skills with 换一批 on empty view and has no standalone skill button or native select', () => {
    wrap(<AIPanel onClose={() => {}} mode="shell" conn={hostConn} attachment={null} onClearAttachment={() => {}} skills={SKILLS} onSend={vi.fn()} />)

    // No standalone skill button or legacy native select
    expect(screen.queryByRole('combobox')).toBeNull()
    expect(screen.queryByRole('button', { name: /\/ 技能/ })).toBeNull()

    // Main screen shows 4 recent/recommended skills + 换一批 button
    const swapBtn = screen.getByRole('button', { name: /换一批/ })
    expect(swapBtn).toBeInTheDocument()
    const firstNames = screen.getAllByTestId('recent-skill-card').map(el => el.textContent)
    expect(firstNames).toHaveLength(4)

    fireEvent.click(swapBtn)
    const nextNames = screen.getAllByTestId('recent-skill-card').map(el => el.textContent)
    expect(nextNames).not.toEqual(firstNames)
  })

  it('opens slash menu on leading / only, ignores Unix paths, supports keyboard select & empty-draft send', () => {
    const onSend = vi.fn()
    wrap(<AIPanel onClose={() => {}} mode="shell" conn={hostConn} attachment={null} onClearAttachment={() => {}} skills={SKILLS} onSend={onSend} />)

    const ta = screen.getByRole('textbox')
    // Unix path inside prose must NOT trigger slash menu
    fireEvent.change(ta, { target: { value: '检查 /var/log/syslog' } })
    expect(screen.queryByRole('listbox')).toBeNull()

    // Leading /gpu opens slash listbox with matching skill
    fireEvent.change(ta, { target: { value: '/gpu' } })
    const listbox = screen.getByRole('listbox')
    expect(within(listbox).getByText('/gpu-probe')).toBeInTheDocument()

    // Enter selects the highlighted skill into a chip and clears draft
    fireEvent.keyDown(ta, { key: 'Enter' })
    expect(screen.queryByRole('listbox')).toBeNull()
    expect((ta as HTMLTextAreaElement).value).toBe('')
    expect(screen.getByTestId('selected-skill-chip').textContent).toContain('/gpu-probe')

    // Pressing Enter again with empty draft sends directly with skillRef
    fireEvent.keyDown(ta, { key: 'Enter' })
    expect(onSend).toHaveBeenCalledTimes(1)
    expect(onSend.mock.calls[0][1]).toMatchObject({ skillRef: 'builtin-gpu-probe@v1' })
  })

  it('clicking a recent skill card directly runs it and promotes it to recent history', () => {
    const onSend = vi.fn()
    wrap(<AIPanel onClose={() => {}} mode="sql" conn={dmConn} connId="d-dm" engine="jdbc" attachment={null} onClearAttachment={() => {}} skills={SKILLS} onSend={onSend} />)

    const cards = screen.getAllByTestId('recent-skill-card')
    // On Dameng DB tab, dameng-health should appear first
    expect(cards[0].textContent).toContain('达梦')
    fireEvent.click(cards[0])
    expect(onSend).toHaveBeenCalledTimes(1)
    expect(onSend.mock.calls[0][1]).toMatchObject({ skillRef: 'builtin-dameng-health@v1' })
  })

  it('supports ArrowDown/ArrowUp/Tab/Escape navigation, click-outside close, IME guard, and stale skillRef cleanup', () => {
    const onSend = vi.fn()
    const { rerender } = wrap(
      <AIPanel onClose={() => {}} mode="shell" conn={hostConn} attachment={null} onClearAttachment={() => {}} skills={SKILLS} onSend={onSend} />,
    )

    const ta = screen.getByRole('textbox')
    // Open slash list with /
    fireEvent.change(ta, { target: { value: '/' } })
    const listbox = screen.getByRole('listbox')
    const options = within(listbox).getAllByRole('option')
    expect(options[0]).toHaveAttribute('aria-selected', 'true')

    // ArrowDown highlights second item, ArrowUp returns to first, ArrowDown again moves to second, Tab picks it
    fireEvent.keyDown(ta, { key: 'ArrowDown' })
    expect(options[1]).toHaveAttribute('aria-selected', 'true')
    fireEvent.keyDown(ta, { key: 'ArrowUp' })
    expect(options[0]).toHaveAttribute('aria-selected', 'true')
    fireEvent.keyDown(ta, { key: 'ArrowDown' })
    fireEvent.keyDown(ta, { key: 'Tab' })
    expect(screen.queryByRole('listbox')).toBeNull()
    expect(screen.getByTestId('selected-skill-chip').textContent).toContain('/gpu-probe')

    // If the selected skill gets disabled / removed from skills prop, stale skillRef must NOT be sent
    rerender(
      <LanguageProvider>
        <AIPanel
          onClose={() => {}}
          mode="shell"
          conn={hostConn}
          attachment={null}
          onClearAttachment={() => {}}
          skills={SKILLS.filter(s => s.id !== 'builtin-gpu-probe')}
          onSend={onSend}
        />
      </LanguageProvider>,
    )
    expect(screen.queryByTestId('selected-skill-chip')).toBeNull()
    fireEvent.change(ta, { target: { value: '普通问题' } })
    fireEvent.keyDown(ta, { key: 'Enter' })
    expect(onSend).toHaveBeenCalledTimes(1)
    expect(onSend.mock.calls[0][1].skillRef).toBeUndefined()

    // Escape closes slash popover
    fireEvent.change(ta, { target: { value: '/zzz-no-match' } })
    expect(screen.getByText(/没有找到匹配的技能/)).toBeInTheDocument()
    fireEvent.keyDown(ta, { key: 'Escape' })
    expect(screen.queryByRole('listbox')).toBeNull()

    // Click outside closes slash popover
    fireEvent.change(ta, { target: { value: '/disk' } })
    expect(screen.getByRole('listbox')).toBeInTheDocument()
    fireEvent.mouseDown(document.body)
    expect(screen.queryByRole('listbox')).toBeNull()

    // IME composition Enter does not prematurely send or pick
    fireEvent.change(ta, { target: { value: '/net' } })
    fireEvent.compositionStart(ta)
    fireEvent.keyDown(ta, { key: 'Enter' })
    expect(screen.getByRole('listbox')).toBeInTheDocument()
    fireEvent.compositionEnd(ta)
  })
})
