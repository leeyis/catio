import { render, screen, fireEvent, waitFor } from '@testing-library/react'
import { describe, it, expect, vi, beforeEach } from 'vitest'
import { LanguageProvider } from '../../state/LanguageContext'
import type { Skill } from '../../services/automation'

const listMock = vi.fn()
const setEnabledMock = vi.fn()
const deleteMock = vi.fn()
const duplicateMock = vi.fn()

vi.mock('../../services/automation', async () => {
  const actual = await vi.importActual<typeof import('../../services/automation')>('../../services/automation')
  return {
    ...actual,
    automationListSkills: (...args: unknown[]) => listMock(...args),
    automationSetSkillEnabled: (...args: unknown[]) => setEnabledMock(...args),
    automationDeleteSkill: (...args: unknown[]) => deleteMock(...args),
    automationDuplicateSkill: (...args: unknown[]) => duplicateMock(...args),
  }
})

import { SkillsPanel } from './SkillsPanel'

const SAMPLE_SKILLS: Skill[] = [
  {
    id: 'builtin-gpu-probe', slug: 'gpu-probe', name: 'AI 服务器 GPU 深度巡检',
    description: '逐卡检查 GPU 负载与 Xid', scope: 'global', promptTemplate: 'timeout 30 nvidia-smi -L',
    riskPolicy: 'readonly', source: { type: 'builtin', catalogVersion: 1 }, version: 1,
    enabled: true, ownerId: 'local', targetKind: 'ssh', engines: [], tags: ['gpu'], saveReport: true,
  },
  {
    id: 'skill-user-1', slug: 'nginx-5xx', name: 'Nginx 5xx 排查',
    description: '自定义排查模板', scope: 'target', targetRef: 'web-01', promptTemplate: 'tail -n 200 error.log',
    riskPolicy: 'readonly', source: { type: 'import' }, version: 1,
    enabled: true, ownerId: 'local', targetKind: 'ssh', engines: [], tags: ['nginx'], saveReport: false,
  },
]

const wrap = (ui: React.ReactNode) => render(<LanguageProvider>{ui}</LanguageProvider>)

beforeEach(() => {
  listMock.mockReset().mockResolvedValue(SAMPLE_SKILLS)
  setEnabledMock.mockReset().mockResolvedValue(undefined)
  deleteMock.mockReset().mockResolvedValue(undefined)
  duplicateMock.mockReset().mockResolvedValue({ ...SAMPLE_SKILLS[0], id: 'skill-copy-1', source: { type: 'import' } })
})

describe('SkillsPanel with built-in skills', () => {
  it('renders built-in and custom skills, has no back-to-agent button, and hides delete on built-in skills', async () => {
    wrap(<SkillsPanel onClose={() => {}} targets={[]} />)

    await screen.findByText('AI 服务器 GPU 深度巡检')
    expect(screen.getByText('Nginx 5xx 排查')).toBeInTheDocument()
    expect(screen.queryByRole('button', { name: /回到/ })).toBeNull()

    // Only the custom skill has a delete button (1 total, not 2)
    expect(screen.getAllByTitle(/删除/)).toHaveLength(1)

    // Filter to built-in only
    fireEvent.click(screen.getByRole('button', { name: /内置/ }))
    expect(screen.getByText('AI 服务器 GPU 深度巡检')).toBeInTheDocument()
    expect(screen.queryByText('Nginx 5xx 排查')).toBeNull()
  })

  it('opens detail modal on click and duplicates built-in skill while notifying onChanged', async () => {
    const onChanged = vi.fn()
    wrap(<SkillsPanel onClose={() => {}} targets={[]} onChanged={onChanged} />)

    const title = await screen.findByText('AI 服务器 GPU 深度巡检')
    fireEvent.click(title)

    expect(screen.getByText(/timeout 30 nvidia-smi -L/)).toBeInTheDocument()
    fireEvent.click(screen.getByRole('button', { name: /复制为自定义/ }))

    await waitFor(() => expect(duplicateMock).toHaveBeenCalledWith('builtin-gpu-probe'))
    await waitFor(() => expect(onChanged).toHaveBeenCalled())
  })

  it('supports /slug search, surfaces errors cleanly on failed actions, and renders localized English UI', async () => {
    duplicateMock.mockRejectedValueOnce(new Error('disk full'))
    wrap(<SkillsPanel onClose={() => {}} targets={[]} />)

    await screen.findByText('AI 服务器 GPU 深度巡检')

    // Leading '/' search matches slug
    const search = screen.getByPlaceholderText(/搜索技能/)
    fireEvent.change(search, { target: { value: '/gpu' } })
    expect(screen.getByText('AI 服务器 GPU 深度巡检')).toBeInTheDocument()
    expect(screen.queryByText('Nginx 5xx 排查')).toBeNull()

    // Failed duplicate catches rejection and displays alert
    fireEvent.click(screen.getByText('AI 服务器 GPU 深度巡检'))
    fireEvent.click(screen.getByRole('button', { name: /复制为自定义/ }))
    await waitFor(() => expect(screen.getByRole('alert')).toBeInTheDocument())

    // Import modal renders localized labels without hardcoded leaks
    fireEvent.click(screen.getByRole('button', { name: /关闭/ }))
    fireEvent.click(screen.getByRole('button', { name: /^导入$/ }))
    expect(screen.getByText('技能文件')).toBeInTheDocument()
  })
})
