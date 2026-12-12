import { act, fireEvent, render, screen, waitFor } from '@testing-library/react'
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'
import i18n from '../../i18n'
import { LanguageProvider } from '../../state/LanguageContext'
import { TitleBar } from '../shell/Sidebar'
import { pushTaskProgressEvent, resetDataJobsStore } from '../../state/dataJobs'

const api = vi.hoisted(() => ({
  cancelDbTask: vi.fn(),
  listDbTaskHistory: vi.fn(),
}))

vi.mock('../../services/db', async original => ({
  ...(await original<typeof import('../../services/db')>()),
  cancelDbTask: api.cancelDbTask,
  listDbTaskHistory: api.listDbTaskHistory,
}))

beforeEach(async () => {
  localStorage.clear()
  vi.clearAllMocks()
  resetDataJobsStore()
  api.cancelDbTask.mockResolvedValue(true)
  api.listDbTaskHistory.mockResolvedValue([])
  await i18n.changeLanguage('zh')
})

afterEach(() => {
  resetDataJobsStore()
  vi.restoreAllMocks()
})

describe('TitleBar conditional #btn-jobs & DataJobsPopover', () => {
  it('hides #btn-jobs when idle and renders no search box in TitleBar', () => {
    const { container } = render(
      <LanguageProvider>
        <TitleBar theme="dawn" onToggleTheme={vi.fn()} onOpenSettings={vi.fn()} />
      </LanguageProvider>,
    )
    expect(container.querySelector('#btn-jobs')).toBeNull()
    expect(container.querySelector('#jobs-dot')).toBeNull()
    expect(container.querySelector('#pop-jobs')).toBeNull()
    expect(container.querySelector('.titlebar input')).toBeNull()
  })

  it('reveals #btn-jobs with halo dot on running job, opens #pop-jobs, cancels and keeps 已取消 trace', async () => {
    const { container } = render(
      <LanguageProvider>
        <TitleBar theme="dawn" onToggleTheme={vi.fn()} onOpenSettings={vi.fn()} />
      </LanguageProvider>,
    )

    act(() => {
      pushTaskProgressEvent({
        operationId: 'op_live_001',
        kind: 'export',
        status: 'running',
        title: 'Export public.orders (CSV)',
        phase: 'writing',
        processedRows: 4500,
        totalRows: 10000,
        updatedAt: Date.now(),
      })
    })

    const jobsBtn = container.querySelector('#btn-jobs') as HTMLButtonElement | null
    expect(jobsBtn).not.toBeNull()
    expect(container.querySelector('#jobs-dot')).not.toBeNull()

    // #btn-jobs MUST appear strictly to the left of the theme toggle button
    const tbButtons = [...container.querySelectorAll('.titlebar .tb-iconbtn')]
    expect(tbButtons[0]?.id).toBe('btn-jobs')
    expect(tbButtons[1]?.getAttribute('title')).toBe('切换主题')

    // Click to open #pop-jobs
    fireEvent.click(jobsBtn!)
    const pop = await screen.findByTestId('data-jobs-popover')
    expect(pop.id).toBe('pop-jobs')
    expect(pop).toHaveTextContent('Export public.orders (CSV)')
    expect(pop).toHaveTextContent('写入中')
    expect(pop).toHaveTextContent('4,500 / 10,000 行')

    // Click Cancel -> calls cancelDbTask(operationId)
    const cancelBtn = screen.getByTestId('job-cancel-op_live_001')
    fireEvent.click(cancelBtn)
    await waitFor(() => expect(api.cancelDbTask).toHaveBeenCalledWith('op_live_001'))

    // Backend pushes cancelled event -> dot disappears, trace pill says 已取消
    act(() => {
      pushTaskProgressEvent({
        operationId: 'op_live_001',
        kind: 'export',
        status: 'cancelled',
        title: 'Export public.orders (CSV)',
        phase: 'writing',
        processedRows: 4500,
        totalRows: 10000,
        updatedAt: Date.now() + 100,
      })
    })

    expect(container.querySelector('#jobs-dot')).toBeNull()
    expect(screen.getByTestId('job-status-op_live_001')).toHaveTextContent('已取消')

    // Clearing recent finished jobs returns TitleBar to idle (hides #btn-jobs)
    fireEvent.click(screen.getByTestId('jobs-clear-recent'))
    expect(container.querySelector('#btn-jobs')).toBeNull()
  })

  it('shows Web download action on done event with downloadToken and loads persisted history tab', async () => {
    const clickSpy = vi.spyOn(HTMLAnchorElement.prototype, 'click').mockImplementation(() => {})
    api.listDbTaskHistory.mockResolvedValue([
      {
        operationId: 'op_hist_cancelled',
        kind: 'export',
        status: 'cancelled',
        title: 'Export reporting.monthly_rollup',
        phase: 'counting',
        processedRows: 0,
        totalRows: 480,
        startedAt: 1700000000000,
        updatedAt: 1700000001000,
        durationMs: 1000,
      },
    ])

    render(
      <LanguageProvider>
        <TitleBar theme="amber" onToggleTheme={vi.fn()} onOpenSettings={vi.fn()} />
      </LanguageProvider>,
    )

    act(() => {
      pushTaskProgressEvent({
        operationId: 'op_web_done',
        kind: 'export',
        status: 'done',
        title: 'Export public.orders (ZIP)',
        phase: 'done',
        processedRows: 12000,
        totalRows: 12000,
        bytesWritten: 2_097_152,
        fileName: 'orders.zip',
        downloadToken: '0123456789abcdef0123456789abcdef',
        updatedAt: Date.now(),
      })
    })

    fireEvent.click(screen.getByTestId('btn-jobs'))
    const dlBtn = await screen.findByTestId('job-download-op_web_done')
    fireEvent.click(dlBtn)
    expect(clickSpy).toHaveBeenCalledTimes(1)

    // Switch to persisted History tab -> shows persisted cancelled entry
    fireEvent.click(screen.getByTestId('jobs-tab-history'))
    await waitFor(() => expect(api.listDbTaskHistory).toHaveBeenCalled())
    expect(await screen.findByText('Export reporting.monthly_rollup')).toBeInTheDocument()
    expect(screen.getByTestId('job-status-op_hist_cancelled')).toHaveTextContent('已取消')
  })
})
