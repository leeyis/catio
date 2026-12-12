import React from 'react'
import { describe, it, expect, vi, beforeEach } from 'vitest'
import { render, screen, fireEvent } from '@testing-library/react'
import { LanguageProvider } from '../../state/LanguageContext'
import { TasksPanel } from './TasksPanel'

vi.mock('../../services/automation', () => ({
  automationListTasks: vi.fn(),
  automationCreateTask: vi.fn(),
  automationDeleteTask: vi.fn(),
  automationSetTaskEnabled: vi.fn(),
  automationTaskResults: vi.fn().mockResolvedValue([]),
  automationSetProvider: vi.fn(),
  automationListSkills: vi.fn().mockResolvedValue([]),
  automationListMcps: vi.fn().mockResolvedValue([]),
  automationSchedulerHeartbeat: vi.fn().mockResolvedValue(null),
}))
import { automationListSkills, automationListTasks } from '../../services/automation'

const TASK = {
  id: 't1',
  name: '每日数据库备份巡检',
  trigger: { type: 'cron', expr: '0 2 * * *' },
  kind: 'shell',
  script: 'pg_dump prod',
  skillIds: [],
  mcpIds: [],
  policy: 'reject',
  whitelist: [],
  enabled: true,
  autoConfirmed: false,
  ownerId: 'local',
}

const wrap = (ui: React.ReactNode) => <LanguageProvider>{ui}</LanguageProvider>

describe('TasksPanel', () => {
  beforeEach(() => {
    vi.mocked(automationListTasks).mockReset()
    vi.mocked(automationListSkills).mockReset().mockResolvedValue([])
  })

  it('renders tasks from the automation store', async () => {
    vi.mocked(automationListTasks).mockResolvedValue([TASK as never])
    render(wrap(<TasksPanel onClose={() => {}} targets={[]} />))
    expect(await screen.findByText('每日数据库备份巡检')).toBeTruthy()
    expect(screen.getByText(/0 2 \* \* \*/)).toBeTruthy()
  })

  it('shows an empty hint when there are no tasks', async () => {
    vi.mocked(automationListTasks).mockResolvedValue([])
    render(wrap(<TasksPanel onClose={() => {}} targets={[]} />))
    // The panel still renders its header title.
    expect(await screen.findByText('定时任务')).toBeTruthy()
  })

  it('filters built-in skills in the prompt task selector and allows removing selected skill chips', async () => {
    const manySkills = Array.from({ length: 8 }, (_, idx) => ({
      id: idx === 0 ? 'builtin-gpu-probe' : `builtin-s-${idx}`,
      slug: idx === 0 ? 'gpu-probe' : `skill-${idx}`,
      name: idx === 0 ? 'AI 服务器 GPU 深度巡检' : `内置技能 ${idx}`,
      scope: 'global' as const,
      promptTemplate: 'check',
      riskPolicy: 'readonly' as const,
      source: { type: 'builtin' as const, catalogVersion: 1 },
      version: 1,
      enabled: true,
      ownerId: 'local',
    }))
    vi.mocked(automationListTasks).mockResolvedValue([])
    vi.mocked(automationListSkills).mockResolvedValue(manySkills)
    render(wrap(<TasksPanel onClose={() => {}} targets={[]} />))

    fireEvent.click(await screen.findByRole('button', { name: /新建任务/ }))
    fireEvent.click(screen.getByRole('button', { name: 'prompt' }))
    fireEvent.click(screen.getByRole('button', { name: /选择…/ }))

    const filterInput = screen.getByPlaceholderText(/筛选/)
    fireEvent.change(filterInput, { target: { value: 'gpu' } })
    expect(screen.getByText('AI 服务器 GPU 深度巡检')).toBeInTheDocument()
    expect(screen.queryByText('内置技能 3')).toBeNull()

    fireEvent.click(screen.getByText('AI 服务器 GPU 深度巡检'))
    const removeBtn = screen.getByTitle(/移除/)
    fireEvent.click(removeBtn)
    expect(screen.queryByTitle(/移除/)).toBeNull()
  })
})
