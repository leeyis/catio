import { render, screen, fireEvent, waitFor, within } from '@testing-library/react'
import { describe, it, expect, vi, beforeEach, afterEach } from 'vitest'
import { LanguageProvider } from '../../state/LanguageContext'
import type { AgentConfig } from '../../state/agentConfig'
import type { Conversation } from '../../state/conversations'
import type { Connection } from '../../services/types'
import type { AgentToolCall } from '../../services/agentRuntime'

// Active host tab — the panel follows it. Without a conn the panel shows the
// connect-first empty state (covered by its own test below).
const hostConn: Connection = { id: 'h1', group: '', kind: 'host', name: 'prod-web-01', sub: 'x', icon: 'server', status: 'up', proto: 'ssh' }

// ---- Mocks ----

const baseConfig = (): AgentConfig => ({
  provider: 'ollama', baseUrl: 'http://h', apiKey: '', anthropicAuthMode: 'api-key',
  model: 'm', executionMode: 'manual', singleLineCommands: true, maxShellSteps: 8,
})
let mockConfig: AgentConfig = baseConfig()
const mockUpdate = vi.fn()
vi.mock('../../state/agentConfig', () => ({
  useAgentConfig: () => ({ config: mockConfig, update: mockUpdate }),
}))

// db service — drives the "@ 选表" dropdown (getSchema) and DDL context (tableStructure).
vi.mock('../../services/db', () => ({
  getSchema: vi.fn(async () => ({
    db: 'd1',
    schemas: [{ name: 'public', open: false, tables: [{ name: 'orders', rows: '', cols: 0 }], views: [], functions: [] }],
  })),
  tableStructure: vi.fn(async () => ({
    comment: '',
    columns: [{ name: 'id', type: 'bigint', nullable: false, default: null, key: 'PK', extra: '', comment: '' }],
    indexes: [],
    fks: [],
  })),
}))

import { AIPanel } from './AIPanel'
import { getSchema, tableStructure } from '../../services/db'
import { setAgentWorkspaceScope } from '../../state/agentWorkspace'

// A connected DB tab — required for the SQL-mode @ feature.
const dbConn: Connection = { id: 'd1', group: '', kind: 'db', name: 'prod-orders', sub: 'pg', icon: 'database', status: 'up', engine: 'postgres' }

const wrap = (ui: React.ReactNode) => render(<LanguageProvider>{ui}</LanguageProvider>)

function conv(messages: Conversation['messages'], id = 'c1'): Conversation {
  return { id, hostKey: 'h', title: '', messages, createdAt: 1, updatedAt: 1 }
}

beforeEach(() => {
  mockConfig = baseConfig()
  mockUpdate.mockReset()
})

afterEach(() => {
  delete (window as unknown as Record<string, unknown>).__TAURI_INTERNALS__
  localStorage.clear()
  setAgentWorkspaceScope('__open', true)
})

describe('AIPanel controlled conversation view', () => {
  function showTool(call: Partial<AgentToolCall>) {
    wrap(<AIPanel onClose={() => {}} mode="shell" conn={hostConn} attachment={null} onClearAttachment={() => {}}
      conversation={conv([{ role: 'assistant', content: '检查中。' }])}
      toolCalls={[{ id: 'tool-1', name: 'terminal_exec', afterMsg: 0, ...call }]} />)
  }

  it('keeps a confirmed success compact and preserves raw command and table columns in the details', () => {
    const command = 'docker system df; printf "%s\\n" "done"'
    const output = 'TYPE            TOTAL     ACTIVE       SIZE\nImages          20        11           6.844GB'
    showTool({ input: { command }, status: 'succeeded', result: JSON.stringify({ captureStatus: 'completed', exitCode: 0, output }) })
    const icon = screen.getByRole('img', { name: /成功/ })
    const summary = icon.closest('summary')!
    expect(summary.textContent).not.toContain('退出码')
    expect(summary.closest('details')).not.toHaveAttribute('open')
    fireEvent.click(summary)
    const card = within(summary.closest('details')!)
    expect(card.getByLabelText('命令').textContent).toBe(command)
    const table = card.getByRole('region', { name: '输出' })
    expect(table.textContent).toBe(output)
    expect(card.getByText('退出码 0')).toBeVisible()
    expect(card.queryByText(/\{"command":/)).toBeNull()
  })

  it.each([
    [{ status: 'failed', result: JSON.stringify({ captureStatus: 'completed', exitCode: 7, output: 'offline' }) }, /失败.*7/],
    [{ status: 'outcomeUnknown', result: JSON.stringify({ captureStatus: 'closed', exitCode: null, output: '' }) }, /未收到退出回执/],
    [{ status: 'blocked', result: JSON.stringify({ captureStatus: 'blocked', exitCode: null, output: 'not executed' }) }, /已阻止/],
    [{}, /等待工具回执/],
    [{ name: 'web_search', status: 'succeeded', result: 'ok' }, /成功/],
  ] as const)('labels each status icon without relying on color: %j', (call, label) => {
    showTool(call)
    const icon = screen.getByRole('img', { name: label })
    expect(icon).toHaveAttribute('title', expect.stringMatching(label))
    expect(icon.closest('summary')!.textContent).not.toMatch(/退出码|outcomeUnknown|succeeded/)
  })

  it('shows partial terminal output in the same conversation without implying a remote exit', () => {
    wrap(<AIPanel onClose={() => {}} mode="shell" conn={hostConn} attachment={null} onClearAttachment={() => {}}
      conversation={conv([{ role: 'assistant', content: '汇总当前输出。' }])}
      toolCalls={[{ id: 'turn:one', name: 'terminal_exec', afterMsg: 0, status: 'outcomeUnknown', result: JSON.stringify({captureStatus: 'streaming', output: 'first\nlast', exitCode: null, truncated: true}) }]} />)
    const receipt = screen.getByRole('img', { name: '已取回部分输出，未确认退出' })
    expect(receipt).toBeVisible()
    fireEvent.click(receipt.closest('summary')!)
    expect(screen.getByText('已取回部分输出，未确认退出')).toBeVisible()
    expect(screen.getByText('first last')).toBeVisible()
    expect(screen.getByText('部分输出已省略')).toBeVisible()
    expect(screen.queryByText('outcomeUnknown')).toBeNull()
  })

  it('renders report Markdown fences without terminal run or insert controls', () => {
    wrap(<AIPanel onClose={() => {}} mode="shell" conn={hostConn} attachment={null} onClearAttachment={() => {}}
      conversation={conv([{ role: 'assistant', content: '```markdown\n# Inspection report\nAll observed checks passed.\n```' }])} />)
    expect(screen.queryByTitle('运行命令')).toBeNull()
    expect(screen.queryByTitle('插入终端')).toBeNull()
    expect(screen.queryByRole('button', { name: '下载 Markdown' })).toBeNull()
  })

  it.each([
    ['shell', hostConn],
    ['sql', dbConn],
  ] as const)('does not add download actions to progress updates or answers in %s mode', (mode, conn) => {
    const conversation = conv([
      { role: 'user', content: '检查当前连接状态并汇总结果' },
      { role: 'assistant', content: '正在检查连接状态。' },
      { role: 'assistant', content: '## 检查结果\n\n连接正常。' },
    ])
    const panel = (busy: boolean) => <LanguageProvider>
      <AIPanel onClose={() => {}} mode={mode} conn={conn} attachment={null} onClearAttachment={() => {}}
        conversation={conversation} busy={busy} />
    </LanguageProvider>
    const { rerender } = render(panel(true))
    expect(screen.getByText('正在检查连接状态。')).toBeTruthy()
    expect(screen.queryByRole('button', { name: '下载 Markdown' })).toBeNull()

    rerender(panel(false))
    expect(screen.getByRole('heading', { name: '检查结果' })).toBeTruthy()
    expect(screen.queryByRole('button', { name: '下载 Markdown' })).toBeNull()
    expect(screen.queryByLabelText('本机文件操作')).toBeNull()
  })

  it('keeps the saved file result visible without adding a message download action', () => {
    wrap(<AIPanel onClose={() => {}} mode="shell" conn={hostConn} attachment={null} onClearAttachment={() => {}}
      conversation={conv([
        { role: 'user', content: '把检查结果保存为报告到工作目录' },
        { role: 'assistant', content: '报告已保存到 reports/inspection.md。' },
      ])}
      fileActivity={[{ id: 'write-1', action: 'write', path: 'M:/catio-workspace/reports/inspection.md', status: 'succeeded' }]} />)
    expect(screen.getByText('保存文件 · 成功')).toBeTruthy()
    expect(screen.getByText('M:/catio-workspace/reports/inspection.md')).toBeTruthy()
    expect(screen.queryByRole('button', { name: '下载 Markdown' })).toBeNull()
  })

  it.each([
    ['shell', hostConn],
    ['sql', dbConn],
  ] as const)('supports copying and asking a user question again in %s mode', (mode, conn) => {
    const writeText = vi.fn().mockResolvedValue(undefined)
    Object.defineProperty(navigator, 'clipboard', { value: { writeText }, configurable: true })
    const onSend = vi.fn()
    wrap(<AIPanel onClose={() => {}} mode={mode} conn={conn} attachment={null} onClearAttachment={() => {}}
      conversation={conv([{ role: 'user', content: '检查当前连接状态' }])} onSend={onSend} />)

    fireEvent.click(screen.getByRole('button', { name: '复制问题' }))
    expect(writeText).toHaveBeenCalledWith('检查当前连接状态')

    fireEvent.click(screen.getByRole('button', { name: '重问' }))
    expect(onSend).toHaveBeenCalledWith('检查当前连接状态', { hasSelection: false })
  })

  it('renders the conversation messages as markdown', () => {
    wrap(<AIPanel onClose={() => {}} mode="shell" conn={hostConn} attachment={null} onClearAttachment={() => {}}
      conversation={conv([{ role: 'assistant', content: '# Title\n\nhello **world**' }])} />)
    expect(screen.getByRole('heading', { name: 'Title' })).toBeTruthy()
    expect(screen.getByText('world')).toBeTruthy() // inside <strong>
  })

  it('separates completed reasoning from the answer and lets the user expand it', async () => {
    const { container } = wrap(<AIPanel onClose={() => {}} mode="shell" conn={hostConn} attachment={null} onClearAttachment={() => {}}
      conversation={conv([{ role: 'assistant', content: '<think>check the service logs</think>\n\n## Result\n\nRunning' }])} />)
    const details = screen.getByText('思考过程').closest('details') as HTMLDetailsElement
    expect(details.open).toBe(false)
    expect(screen.getByRole('heading', { name: 'Result' })).toBeTruthy()
    expect(container.textContent).not.toContain('<think>')
    fireEvent.click(details.querySelector('summary')!)
    expect(details.open).toBe(true)
    expect(await screen.findByText('check the service logs')).toBeVisible()
  })

  it('follows live reasoning only when expanded and at the bottom, without closing on completion', async () => {
    const panel = (content: string, busy: boolean, id = 'c1') => (
      <LanguageProvider>
        <AIPanel onClose={() => {}} mode="shell" conn={hostConn} attachment={null} onClearAttachment={() => {}}
          conversation={conv([{ role: 'assistant', content }], id)} busy={busy} />
      </LanguageProvider>
    )
    const { rerender } = render(panel('<think>checking **status**', true))
    const details = screen.getByText('思考中…').closest('details') as HTMLDetailsElement
    expect(details.open).toBe(false)
    expect(screen.queryByText('status')).toBeNull()
    fireEvent.click(details.querySelector('summary')!)
    expect(await within(details).findByText('status')).toBeVisible()
    const scrollArea = details.lastElementChild as HTMLDivElement
    Object.defineProperty(scrollArea, 'scrollHeight', { configurable: true, value: 240 })
    Object.defineProperty(scrollArea, 'clientHeight', { configurable: true, value: 100 })
    rerender(panel('<think>checking **status**\n\nmore output', true))
    expect(scrollArea.scrollTop).toBe(240)

    scrollArea.scrollTop = 80
    fireEvent.scroll(scrollArea)
    Object.defineProperty(scrollArea, 'scrollHeight', { configurable: true, value: 480 })
    rerender(panel('<think>checking **status**\n\nmore output\n\nfinal thought', true))
    expect(scrollArea.scrollTop).toBe(80)

    scrollArea.scrollTop = 380
    fireEvent.scroll(scrollArea)
    Object.defineProperty(scrollArea, 'scrollHeight', { configurable: true, value: 520 })
    rerender(panel('<think>checking **status**\n\nlatest', true))
    expect(scrollArea.scrollTop).toBe(520)
    rerender(panel('<think>checking **status**</think>\n\nService is healthy', false))
    expect(screen.getByText('思考过程').closest('details')).toBe(details)
    expect(details.open).toBe(true)
    expect(screen.getByText('Service is healthy')).toBeTruthy()
    rerender(panel('<think>other conversation', true, 'c2'))
    expect(screen.getByText('思考中…').closest('details')).not.toHaveAttribute('open')
  })

  it('lets the user open the waiting row before any tokens without inventing reasoning for a plain answer', async () => {
    const panel = (content: string) => <LanguageProvider><AIPanel onClose={() => {}} conn={hostConn}
      attachment={null} onClearAttachment={() => {}} busy conversation={conv([{ role: 'assistant', content }])} /></LanguageProvider>
    const { rerender } = render(panel(''))
    const summary = screen.getByText('思考中…').closest('summary')
    expect(summary).not.toBeNull()
    fireEvent.click(summary!)
    expect(await screen.findByText('等待模型返回思考内容…')).toBeVisible()
    rerender(panel('直接回答'))
    expect(screen.getByText('直接回答')).toBeVisible()
    expect(screen.queryByText('思考中…')).toBeNull()
    expect(screen.queryByText('思考过程')).toBeNull()
  })

  it('typing and sending calls onSend with the draft text', () => {
    const onSend = vi.fn()
    wrap(<AIPanel onClose={() => {}} mode="shell" conn={hostConn} attachment={null} onClearAttachment={() => {}}
      conversation={conv([])} onSend={onSend} />)
    fireEvent.change(screen.getByRole('textbox'), { target: { value: 'hi' } })
    fireEvent.click(screen.getByTitle('发送'))
    // 发送时附带 hasSelection 标记(无选中文本附件时为 false)
    expect(onSend).toHaveBeenCalledWith('hi', { hasSelection: false })
  })

  it('explains every execution mode and supports keyboard selection', () => {
    wrap(<AIPanel onClose={() => {}} mode="shell" conn={hostConn} attachment={null} onClearAttachment={() => {}}
      conversation={conv([])} />)
    const modeButton = screen.getByRole('button', { name: 'Agent 执行模式' })
    expect(modeButton.compareDocumentPosition(screen.getByTitle('选择模型')) & Node.DOCUMENT_POSITION_FOLLOWING).not.toBe(0)
    fireEvent.click(modeButton)
    let menu = screen.getByRole('menu')
    expect(menu.parentElement).toBe(document.body)
    expect(modeButton).toHaveAttribute('aria-expanded', 'true')
    expect(screen.queryByTitle('附加上下文')).toBeNull()
    expect(screen.getByText('仅生成建议和报告内容，不自动执行工具')).toBeTruthy()
    expect(screen.getByText(/替换本机文件及其他高风险操作/)).toBeTruthy()
    expect(screen.getByText(/读写已设置工作目录内的文本文件/)).toBeTruthy()
    const modelLabel = screen.getByTitle('m')
    expect(modelLabel.style.maxWidth).toBe('')
    expect(modelLabel.style.flex).toBe('1 1 0%')
    expect(screen.getByRole('menuitemradio', { name: /手动/ })).toHaveFocus()
    fireEvent.keyDown(menu, { key: 'ArrowDown' })
    expect(screen.getByRole('menuitemradio', { name: /半自动/ })).toHaveFocus()
    fireEvent.keyDown(menu, { key: 'End' })
    expect(screen.getByRole('menuitemradio', { name: /全自动/ })).toHaveFocus()
    fireEvent.keyDown(menu, { key: 'Home' })
    expect(screen.getByRole('menuitemradio', { name: /手动/ })).toHaveFocus()
    fireEvent.keyDown(menu, { key: 'ArrowDown' })
    fireEvent.keyDown(menu, { key: 'Enter' })
    expect(mockUpdate).toHaveBeenCalledWith({ executionMode: 'ask' })
    expect(modeButton).toHaveFocus()

    fireEvent.click(modeButton)
    menu = screen.getByRole('menu')
    fireEvent.keyDown(menu, { key: 'End' })
    fireEvent.keyDown(menu, { key: ' ' })
    expect(mockUpdate).toHaveBeenCalledWith({ executionMode: 'auto' })

    fireEvent.click(modeButton)
    menu = screen.getByRole('menu')
    fireEvent.keyDown(menu, { key: 'Escape' })
    expect(screen.queryByRole('menu')).toBeNull()
    expect(modeButton).toHaveAttribute('aria-expanded', 'false')
    expect(modeButton).toHaveFocus()
  })

  it('renders a shell code block with an insert-into-terminal button that calls onInsert', () => {
    const onInsert = vi.fn()
    wrap(<AIPanel onClose={() => {}} mode="shell" conn={hostConn} attachment={null} onClearAttachment={() => {}}
      conversation={conv([{ role: 'assistant', content: 'Run this:\n```sh\necho hi\n```' }])}
      onInsert={onInsert} canInsert />)
    fireEvent.click(screen.getByTitle('插入终端'))
    expect(onInsert).toHaveBeenCalledWith('echo hi')
  })

  it('clicking the new-conversation icon calls onNewConversation', () => {
    const onNewConversation = vi.fn()
    wrap(<AIPanel onClose={() => {}} mode="shell" conn={hostConn} attachment={null} onClearAttachment={() => {}}
      conversation={conv([])} onNewConversation={onNewConversation} />)
    fireEvent.click(screen.getByTitle('新建对话'))
    expect(onNewConversation).toHaveBeenCalled()
  })

  it('history dropdown lists provided conversations and restoring calls onRestoreConversation', () => {
    const onRestore = vi.fn()
    const history: Conversation[] = [
      { id: 'past-1', hostKey: 'h', title: 'check disk usage', messages: [], createdAt: 1, updatedAt: Date.now() },
    ]
    wrap(<AIPanel onClose={() => {}} mode="shell" conn={hostConn} attachment={null} onClearAttachment={() => {}}
      conversation={conv([])} history={history} onRestoreConversation={onRestore} />)
    // open the history dropdown
    fireEvent.click(screen.getByTitle('会话历史'))
    const item = screen.getByText('check disk usage')
    expect(item).toBeTruthy()
    fireEvent.click(item)
    expect(onRestore).toHaveBeenCalledWith('past-1')
  })

  it('deleting a history item calls onDeleteConversation', () => {
    const onDelete = vi.fn()
    const history: Conversation[] = [
      { id: 'past-1', hostKey: 'h', title: 'old chat', messages: [], createdAt: 1, updatedAt: Date.now() },
    ]
    wrap(<AIPanel onClose={() => {}} mode="shell" conn={hostConn} attachment={null} onClearAttachment={() => {}}
      conversation={conv([])} history={history} onDeleteConversation={onDelete} />)
    fireEvent.click(screen.getByTitle('会话历史'))
    fireEvent.click(screen.getByTitle('删除会话'))
    expect(onDelete).toHaveBeenCalledWith('past-1')
  })

  it('shows empty-history hint when there are no past conversations', () => {
    wrap(<AIPanel onClose={() => {}} mode="shell" conn={hostConn} attachment={null} onClearAttachment={() => {}}
      conversation={conv([])} history={[]} />)
    fireEvent.click(screen.getByTitle('会话历史'))
    expect(screen.getByText('暂无历史会话')).toBeTruthy()
  })

  it('with no active host/db tab shows the connect-first empty state and hides the composer', () => {
    wrap(<AIPanel onClose={() => {}} mode="sql" attachment={null} onClearAttachment={() => {}}
      conversation={conv([])} />)
    expect(screen.getByText('请先连接主机或数据库')).toBeTruthy()
    // composer + actions are hidden
    expect(screen.queryByRole('textbox')).toBeNull()
    expect(screen.queryByTitle('新建对话')).toBeNull()
  })

  it('SQL 模式输入 @ 弹出表名下拉(来自 getSchema)', async () => {
    wrap(<AIPanel onClose={() => {}} mode="sql" conn={dbConn} connId="d1" engine="postgres"
      attachment={null} onClearAttachment={() => {}} conversation={conv([])} onSend={() => {}} />)
    fireEvent.change(screen.getByRole('textbox'), { target: { value: '@' } })
    expect(await screen.findByText('orders')).toBeTruthy()
    expect(getSchema).toHaveBeenCalledWith('d1')
  })

  it('选中表加入 chip 并清除 @token', async () => {
    wrap(<AIPanel onClose={() => {}} mode="sql" conn={dbConn} connId="d1" engine="postgres"
      attachment={null} onClearAttachment={() => {}} conversation={conv([])} onSend={() => {}} />)
    const ta = screen.getByRole('textbox') as HTMLTextAreaElement
    fireEvent.change(ta, { target: { value: 'explain @or' } })
    fireEvent.click(await screen.findByText('orders'))
    // token removed from the draft, leaving the leading text
    expect(ta.value).toBe('explain ')
    // a removable chip now represents the picked table
    expect(screen.getByTitle('移除表')).toBeTruthy()
  })

  it('发送时对所选表调用 tableStructure 并把 DDL 上下文追加到消息,发送后清空 chip', async () => {
    const onSend = vi.fn()
    wrap(<AIPanel onClose={() => {}} mode="sql" conn={dbConn} connId="d1" engine="postgres"
      attachment={null} onClearAttachment={() => {}} conversation={conv([])} onSend={onSend} />)
    fireEvent.change(screen.getByRole('textbox'), { target: { value: 'explain @' } })
    fireEvent.click(await screen.findByText('orders'))
    fireEvent.click(screen.getByTitle('发送'))
    await waitFor(() => expect(onSend).toHaveBeenCalled())
    expect(tableStructure).toHaveBeenCalledWith('d1', 'public', 'orders')
    const sent = onSend.mock.calls[0][0] as string
    expect(sent).toContain('explain')
    expect(sent).toContain('CREATE TABLE')
    // one-time context: chip cleared after send
    expect(screen.queryByTitle('移除表')).toBeNull()
  })

  it('shell 模式输入 @ 不弹表名下拉', () => {
    wrap(<AIPanel onClose={() => {}} mode="shell" conn={hostConn} connId="d1" engine="postgres"
      attachment={null} onClearAttachment={() => {}} conversation={conv([])} onSend={() => {}} />)
    fireEvent.change(screen.getByRole('textbox'), { target: { value: '@' } })
    expect(screen.queryByText('orders')).toBeNull()
  })

  it('运行只读 SQL → 直接派发 catio-run,不弹确认框', () => {
    const onRun = vi.fn()
    window.addEventListener('catio-run', onRun)
    wrap(<AIPanel onClose={() => {}} mode="sql" conn={dbConn} connId="d1" engine="postgres"
      attachment={null} onClearAttachment={() => {}}
      conversation={conv([{ role: 'assistant', content: '```sql\nSELECT * FROM orders\n```' }])} />)
    fireEvent.click(screen.getByTitle('执行'))
    expect(onRun).toHaveBeenCalledTimes(1)
    expect((onRun.mock.calls[0][0] as CustomEvent).detail.text).toBe('SELECT * FROM orders')
    window.removeEventListener('catio-run', onRun)
  })

  it('运行危险 SQL(DELETE)→ 先弹确认框,确认后才派发 catio-run', () => {
    const onRun = vi.fn()
    window.addEventListener('catio-run', onRun)
    wrap(<AIPanel onClose={() => {}} mode="sql" conn={dbConn} connId="d1" engine="postgres"
      attachment={null} onClearAttachment={() => {}}
      conversation={conv([{ role: 'assistant', content: '```sql\nDELETE FROM orders WHERE id = 1\n```' }])} />)
    fireEvent.click(screen.getByTitle('执行'))
    // 未确认前不派发
    expect(onRun).not.toHaveBeenCalled()
    expect(screen.getByText('确认执行 SQL')).toBeTruthy()
    fireEvent.click(screen.getByText('确认执行'))
    expect(onRun).toHaveBeenCalledTimes(1)
    window.removeEventListener('catio-run', onRun)
  })

  it('运行危险 SQL 后取消 → 不派发 catio-run', () => {
    const onRun = vi.fn()
    window.addEventListener('catio-run', onRun)
    wrap(<AIPanel onClose={() => {}} mode="sql" conn={dbConn} connId="d1" engine="postgres"
      attachment={null} onClearAttachment={() => {}}
      conversation={conv([{ role: 'assistant', content: '```sql\nDELETE FROM orders WHERE id = 1\n```' }])} />)
    fireEvent.click(screen.getByTitle('执行'))
    fireEvent.click(screen.getByText('取消'))
    expect(onRun).not.toHaveBeenCalled()
    window.removeEventListener('catio-run', onRun)
  })

  it('运行被阻断的 SQL(DROP)→ 不派发 catio-run,展示阻断提示', () => {
    const onRun = vi.fn()
    window.addEventListener('catio-run', onRun)
    wrap(<AIPanel onClose={() => {}} mode="sql" conn={dbConn} connId="d1" engine="postgres"
      attachment={null} onClearAttachment={() => {}}
      conversation={conv([{ role: 'assistant', content: '```sql\nDROP TABLE orders\n```' }])} />)
    fireEvent.click(screen.getByTitle('执行'))
    expect(onRun).not.toHaveBeenCalled()
    expect(screen.getByText(/已阻断/)).toBeTruthy()
    // 阻断弹窗没有「确认执行」按钮,只有关闭/知道了
    expect(screen.queryByText('确认执行')).toBeNull()
    window.removeEventListener('catio-run', onRun)
  })

  it('shell 模式运行命令 → 直接派发 catio-run(不经 SQL 分级)', () => {
    const onRun = vi.fn()
    window.addEventListener('catio-run', onRun)
    wrap(<AIPanel onClose={() => {}} mode="shell" conn={hostConn}
      attachment={null} onClearAttachment={() => {}}
      conversation={conv([{ role: 'assistant', content: '```sh\nrm -rf /tmp/x\n```' }])} />)
    fireEvent.click(screen.getByTitle('运行'))
    expect(onRun).toHaveBeenCalledTimes(1)
    window.removeEventListener('catio-run', onRun)
  })

  it('shows the no-model hint and wires the configure button', () => {
    mockConfig = { ...baseConfig(), model: '' }
    const onOpenSettings = vi.fn()
    wrap(<AIPanel onClose={() => {}} mode="shell" conn={hostConn} attachment={null} onClearAttachment={() => {}}
      conversation={conv([])} onOpenSettings={onOpenSettings} />)
    expect(screen.getByText(/未配置模型/)).toBeTruthy()
    fireEvent.click(screen.getByText('去配置模型'))
    expect(onOpenSettings).toHaveBeenCalled()
  })

  it('shows a clickable workspace setup prompt only when workspace is unset on desktop', () => {
    Object.assign(window, { __TAURI_INTERNALS__: {} })
    localStorage.clear()
    setAgentWorkspaceScope('__open', true)
    const onOpenWorkspaceSettings = vi.fn()
    const { rerender } = wrap(
      <AIPanel onClose={() => {}} mode="shell" conn={hostConn} attachment={null} onClearAttachment={() => {}}
        conversation={conv([])} onOpenWorkspaceSettings={onOpenWorkspaceSettings} />,
    )

    const promptBtn = screen.getByRole('button', { name: /本机工作目录：未设置 · 前往设置/ })
    expect(promptBtn).toBeTruthy()
    fireEvent.click(promptBtn)
    expect(onOpenWorkspaceSettings).toHaveBeenCalledTimes(1)

    // Once configured, the top workspace banner is no longer shown in the chat panel.
    localStorage.setItem('catio-agent-workspace:__open', 'M:\\catio-workspace')
    setAgentWorkspaceScope('__open', true)
    rerender(
      <LanguageProvider>
        <AIPanel onClose={() => {}} mode="shell" conn={hostConn} attachment={null} onClearAttachment={() => {}}
          conversation={conv([])} onOpenWorkspaceSettings={onOpenWorkspaceSettings} />
      </LanguageProvider>,
    )
    expect(screen.queryByText(/本机工作目录/)).toBeNull()
  })

  it('constrains and wraps long unbroken paths in user bubbles, assistant markdown, and code blocks', () => {
    const longPath = '/home/lululemon/Desktop/xagent_3.0.11_amd64.deb'
    const userPrompt = `帮我安装 ${longPath}`
    const assistantReply = [
      `<think>Inspect ${longPath}</think>`,
      '',
      `先确认安装包 \`${longPath}\` 是否存在：`,
      '',
      '```sh',
      `ls -lh ${longPath}`,
      '```',
      '',
      '```text',
      `report:${longPath}`,
      '```',
      '',
      '| Command | File | Status |',
      '| --- | --- | --- |',
      `| \`dpkg\` | \`${longPath}\` | ready |`,
    ].join('\n')

    const { container } = wrap(
      <AIPanel onClose={() => {}} mode="shell" conn={hostConn} attachment={null} onClearAttachment={() => {}}
        conversation={conv([
          { role: 'user', content: userPrompt },
          { role: 'assistant', content: assistantReply },
        ])} />,
    )

    const userBubble = screen.getByText(userPrompt)
    expect(userBubble.style.maxWidth).toBe('100%')
    expect(userBubble.style.minWidth).toBe('0')
    expect(userBubble.style.whiteSpace).toBe('pre-wrap')
    expect(userBubble.style.overflowWrap).toBe('anywhere')

    const userWrap = userBubble.parentElement as HTMLElement
    expect(userWrap.style.maxWidth).toBe('88%')
    expect(userWrap.style.minWidth).toBe('0')

    const msgRow = userWrap.parentElement as HTMLElement
    expect(msgRow.style.minWidth).toBe('0')

    const scrollArea = msgRow.parentElement as HTMLElement
    expect(scrollArea.style.overflowY).toBe('auto')
    expect(scrollArea.style.overflowX).toBe('hidden')

    const scopeTarget = screen.getByText(`跟随激活标签 · ${hostConn.name}`)
    expect(scopeTarget).toHaveClass('ell')
    expect((scopeTarget.parentElement as HTMLElement).style.minWidth).toBe('0')
    expect((scopeTarget.parentElement?.parentElement as HTMLElement).style.minWidth).toBe('0')

    // Inline code inherits overflow-wrap from its container (anywhere in prose, normal inside GFM tables).
    const proseInlineCode = container.querySelector('p code') as HTMLElement
    expect(proseInlineCode).not.toBeNull()
    expect(proseInlineCode.style.overflowWrap).toBe('')

    const preNodes = Array.from(container.querySelectorAll('pre'))
    expect(preNodes).toHaveLength(2)
    const [shellPre, plainPre] = preNodes
    expect(shellPre.style.whiteSpace).toBe('pre-wrap')
    expect(shellPre.style.overflowWrap).toBe('anywhere')
    const codeCard = shellPre.parentElement as HTMLElement
    expect(codeCard.style.minWidth).toBe('0')
    expect(codeCard.style.maxWidth).toBe('100%')

    expect(plainPre.style.minWidth).toBe('0')
    expect(plainPre.style.maxWidth).toBe('100%')
    expect(plainPre.style.whiteSpace).toBe('pre-wrap')
    expect(plainPre.style.overflowWrap).toBe('anywhere')

    const table = container.querySelector('table') as HTMLElement
    expect(table).not.toBeNull()
    expect(table.style.overflowWrap).toBe('normal')
    const tableInlineCode = table.querySelector('code') as HTMLElement
    expect(tableInlineCode).not.toBeNull()
    expect(tableInlineCode.style.overflowWrap).toBe('')
    const tableWrap = table.parentElement as HTMLElement
    expect(tableWrap).toHaveClass('scrollon')
    expect(tableWrap.style.overflowX).toBe('auto')
    expect(tableWrap.style.maxWidth).toBe('100%')
    expect(tableWrap.style.minWidth).toBe('0')

    const thinkingDetails = container.querySelector('details') as HTMLElement
    expect(thinkingDetails).not.toBeNull()
    expect(thinkingDetails.style.minWidth).toBe('0')
    const thinkingBody = thinkingDetails.lastElementChild as HTMLElement
    expect(thinkingBody.style.minWidth).toBe('0')
    expect(thinkingBody.style.overflowWrap).toBe('anywhere')

    const assistantWrap = tableWrap.parentElement as HTMLElement
    expect(assistantWrap.style.maxWidth).toBe('94%')
    expect(assistantWrap.style.minWidth).toBe('0')
    expect(assistantWrap.style.overflowWrap).toBe('anywhere')
  })
})
