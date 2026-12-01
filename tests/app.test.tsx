import { act, cleanup, render, screen, fireEvent, waitFor, within } from '@testing-library/react'
import { clearMocks, mockIPC } from '@tauri-apps/api/mocks'
import { afterEach, describe, vi, beforeEach } from 'vitest'
import * as ssh from '../src/services/ssh'
import * as capture from '../src/services/terminalCapture'
import { setAgentConfig } from '../src/state/agentConfig'
import { LanguageProvider } from '../src/state/LanguageContext'
import { DataProvider } from '../src/state/DataContext'
import { saveProfile } from '../src/state/connections'
import { saveOpenTabs } from '../src/state/tabPersistence'
import App from '../src/App'

// Mock the Rust AgentRuntime transport: subscribe captures the event handler,
// start returns a fixed turn id, respond/cancel record calls. The real
// `isAgentEventEnvelope` guard + projector + App effect runner run against
// scripted envelopes.
const agentRuntimeMock = vi.hoisted(() => {
  return {
    subscribeAgentEvents: vi.fn(),
    startAgentTurn: vi.fn(),
    respondToAgentTurn: vi.fn(),
    cancelAgentTurn: vi.fn(),
  }
})
vi.mock('../src/services/agentRuntime', async () => {
  const actual = await vi.importActual<typeof import('../src/services/agentRuntime')>('../src/services/agentRuntime')
  return {
    ...actual,
    subscribeAgentEvents: agentRuntimeMock.subscribeAgentEvents,
    startAgentTurn: agentRuntimeMock.startAgentTurn,
    respondToAgentTurn: agentRuntimeMock.respondToAgentTurn,
    cancelAgentTurn: agentRuntimeMock.cancelAgentTurn,
  }
})
// Automation workbench: keep the real transport functions but return NO skills
// so Agent-panel messages aren't auto-injected with skill instructions in tests.
vi.mock('../src/services/automation', async () => {
  const actual = await vi.importActual<typeof import('../src/services/automation')>('../src/services/automation')
  return {
    ...actual,
    automationListSkills: vi.fn().mockResolvedValue([]),
    automationSetProvider: vi.fn().mockResolvedValue(undefined),
  }
})
vi.mock('../src/services/terminalCapture', async () => ({
  ...await vi.importActual<typeof import('../src/services/terminalCapture')>('../src/services/terminalCapture'),
  runTerminalCommandAndCapture: vi.fn(async () => ({ status: 'completed', exitCode: 0, output: '/tmp' })),
  buildTerminalResultPrompt: () => '',
}))

// Records whether subscribe completed before start (the required ordering).
const agentOrder: string[] = []
let agentEventHandler: ((payload: unknown) => void) | null = null
let turnCounter = 0

beforeEach(() => {
  localStorage.clear()
  agentRuntimeMock.subscribeAgentEvents.mockReset()
  agentRuntimeMock.startAgentTurn.mockReset()
  agentRuntimeMock.respondToAgentTurn.mockReset()
  agentRuntimeMock.cancelAgentTurn.mockReset()
  agentOrder.length = 0
  agentEventHandler = null
  turnCounter = 0
  agentRuntimeMock.subscribeAgentEvents.mockImplementation(async handler => {
    agentOrder.push('subscribe')
    agentEventHandler = handler
    return () => { agentEventHandler = null }
  })
  agentRuntimeMock.startAgentTurn.mockImplementation(async () => {
    agentOrder.push('start')
    turnCounter += 1
    return { turnId: `turn-${turnCounter}` }
  })
  agentRuntimeMock.respondToAgentTurn.mockResolvedValue(undefined)
  agentRuntimeMock.cancelAgentTurn.mockResolvedValue(undefined)
})

// The conversation id is generated at send time; read it from the persisted
// store (the user message is written synchronously before startAgentTurn).
function currentConversationId(): string {
  const raw = localStorage.getItem('catio-conversations') ?? '[]'
  const convs = JSON.parse(raw) as Array<{ id: string }>
  return convs[0].id
}

function conversationIdAt(index: number): string {
  const raw = localStorage.getItem('catio-conversations') ?? '[]'
  const convs = JSON.parse(raw) as Array<{ id: string }>
  return convs[index].id
}

function emitAgent(sequence: number, event: unknown, turnId = 'turn-1', conversationId?: string): void {
  agentEventHandler?.({
    ownerId: 'local',
    conversationId: conversationId ?? currentConversationId(),
    turnId,
    sequence,
    event,
  })
}

// Mock xterm so the real library doesn't run in jsdom (avoids HTMLCanvasElement.getContext errors).
vi.mock('@xterm/xterm', () => ({
  Terminal: class {
    cols = 80
    rows = 24
    open() {}
    write() {}
    onData() {}
    onSelectionChange() {}
    clearSelection() {}
    clear() {}
    getSelection() { return '' }
    loadAddon() {}
    dispose() {}
    focus() {}
    onResize() {}
  },
}))
vi.mock('@xterm/addon-fit', () => ({
  FitAddon: class { fit() {} activate() {} dispose() {} },
}))
vi.mock('@xterm/addon-webgl', () => ({
  WebglAddon: class { onContextLoss() {} dispose() {} },
}))
// xterm.css import — stub so the bundler/test doesn't choke
vi.mock('@xterm/xterm/css/xterm.css', () => ({}))

const wrap = () => render(<LanguageProvider><DataProvider><App /></DataProvider></LanguageProvider>)

it('renders home view by default with hero', () => {
  wrap()
  // stable zh string from HomeView hero (home.heroTitle)
  expect(screen.getAllByText(/服务器与数据库/).length).toBeGreaterThan(0)
})

it('boots clean: no demo tabs and Agent panel collapsed', () => {
  wrap()
  // No demo tab titles should be present (workbench shows nothing; we're on home).
  expect(screen.queryByText(/prod-orders · orders/)).toBeNull()
  // Agent panel is collapsed on boot → its composer placeholder is not rendered.
  expect(screen.queryByText('SQL 模式')).toBeNull()
})

it('vault is empty on a fresh install, and renders a saved profile', () => {
  // Fresh: no profiles → empty-state in the sidebar.
  const fresh = wrap()
  fireEvent.click(screen.getByRole('button', { name: '主机' }))
  expect(screen.getByText('还没有连接')).toBeTruthy()
  fresh.unmount()

  // With a saved profile in localStorage, the vault renders it.
  saveProfile({ id: 'live-1.2.3.4:22-deploy', name: 'my-server', host: '1.2.3.4', port: 22, user: 'deploy', auth: { method: 'password' } })
  wrap()
  fireEvent.click(screen.getByRole('button', { name: '主机' }))
  expect(screen.getAllByText('my-server').length).toBeGreaterThan(0)
})

it('clicking a vault card opens the connection details (not a terminal tab)', () => {
  saveProfile({ id: 'live-1.2.3.4:22-deploy', name: 'my-server', host: '1.2.3.4', port: 22, user: 'deploy', auth: { method: 'password' } })
  wrap()
  fireEvent.click(screen.getByRole('button', { name: '主机' }))
  // Click the saved card in the sidebar (first occurrence of the name).
  fireEvent.click(screen.getAllByText('my-server')[0])
  // Details panel header should appear (panels.detailsTitle zh).
  expect(screen.getByText('连接详情')).toBeTruthy()
  // The DetailsPanel Connect button is present; no terminal tab was opened.
  expect(screen.getByText('连接')).toBeTruthy()
})

it('opens the active terminal connection from the details rail button', () => {
  const connId = 'live-1.2.3.4:22-deploy'
  saveProfile({ id: connId, name: 'active-server', host: '1.2.3.4', port: 22, user: 'deploy', auth: { method: 'password' } })
  saveOpenTabs([{ id: 'tab-active', kind: 'terminal', connId, title: 'active-server' }], 'tab-active')

  wrap()
  fireEvent.click(screen.getByTitle('详情'))

  const panel = screen.getByText('连接详情').closest('.card-surface') as HTMLElement
  expect(within(panel).getAllByText('active-server').length).toBeGreaterThan(0)
  expect(within(panel).queryByText('个人工作区')).toBeNull()
})

it('drops an old sidebar selection before reopening details from the rail', () => {
  const activeId = 'live-1.2.3.4:22-deploy'
  saveProfile({ id: activeId, name: 'active-server', host: '1.2.3.4', port: 22, user: 'deploy', auth: { method: 'password' } })
  saveProfile({ id: 'live-5.6.7.8:22-admin', name: 'other-server', host: '5.6.7.8', port: 22, user: 'admin', auth: { method: 'password' } })
  saveOpenTabs([{ id: 'tab-active', kind: 'terminal', connId: activeId, title: 'active-server' }], 'tab-active')

  wrap()
  fireEvent.click(screen.getByRole('button', { name: '主机' }))
  fireEvent.click(screen.getAllByText('other-server')[0])

  fireEvent.click(screen.getByTitle('详情'))
  fireEvent.click(screen.getByTitle('详情'))

  const panel = screen.getByText('连接详情').closest('.card-surface') as HTMLElement
  expect(within(panel).getAllByText('active-server').length).toBeGreaterThan(0)
  expect(within(panel).queryByText('other-server')).toBeNull()
})

it('clicking 新建连接 opens the New Connection modal', () => {
  wrap()
  fireEvent.click(screen.getAllByText('新建连接')[0])
  // modal subtitle is a stable, unique zh string
  expect(screen.getByText('主机与数据库统一管理 · 凭据加密存储')).toBeTruthy()
})

it('theme toggle changes data-theme attribute', () => {
  wrap()
  const before = document.documentElement.getAttribute('data-theme')
  // find the theme toggle button by its title (shell.toggleTheme zh '切换主题')
  const btn = screen.getByTitle('切换主题')
  fireEvent.click(btn)
  const after = document.documentElement.getAttribute('data-theme')
  expect(after).not.toBe(before)
})

// ORCH: in jsdom (no Tauri) the modal's "Save & connect" for a HOST opens a
// demo terminal tab via the onConnect→connectProfile demo path (no IPC, no crash).
it('new host connection opens a demo terminal tab without Tauri', () => {
  wrap()
  // open the New Connection modal (home view has a "新建连接" CTA)
  fireEvent.click(screen.getAllByText('新建连接')[0])
  // switch to the host/terminal kind so the SSH connect path is active
  fireEvent.click(screen.getByText('主机 / 终端'))
  // create defaults are empty now — fill in the host (the name falls back to it).
  // "主机" appears as both a tab and a field label; pick the label with an input.
  const hostLabel = screen.getAllByText('主机').map(el => el.parentElement)
    .find(p => p?.querySelector('input')) as HTMLElement
  const host = hostLabel.querySelector('input') as HTMLInputElement
  fireEvent.input(host, { target: { value: 'edge-01' } })
  // submit — "保存并连接" lives in the modal footer
  fireEvent.click(screen.getByText('保存并连接'))
  // a terminal tab should now exist, titled by the host we typed.
  expect(screen.getAllByText(/edge-01/).length).toBeGreaterThan(0)
})

it('does not add empty Agent conversations when opening tabs or starting over', () => {
  wrap()
  fireEvent.click(screen.getAllByText('新建连接')[0])
  fireEvent.click(screen.getByText('主机 / 终端'))
  const hostLabel = screen.getAllByText('主机').map(el => el.parentElement)
    .find(p => p?.querySelector('input')) as HTMLElement
  fireEvent.input(hostLabel.querySelector('input') as HTMLInputElement, { target: { value: 'edge-01' } })
  fireEvent.click(screen.getByText('保存并连接'))

  fireEvent.click(screen.getByTitle('Catio Agent · 跨终端与数据库'))
  fireEvent.click(screen.getByTitle('新建对话'))
  fireEvent.click(screen.getByTitle('新建对话'))
  fireEvent.click(screen.getByTitle('会话历史'))

  expect(screen.getByText('暂无历史会话')).toBeTruthy()
  expect(JSON.parse(localStorage.getItem('catio-conversations') ?? '[]')).toEqual([])
})

// PERSISTENCE: the workbench body (incl. the terminal pane) stays MOUNTED when
// switching to Settings and back — the body is no longer torn down on view change,
// so the live PTY + xterm buffer survive. We assert the pane container persists by
// checking the tab/pane DOM nodes remain present across the view switch.
it('persists the terminal pane across a view switch (settings overlay, body stays mounted)', () => {
  wrap()
  // open a demo terminal tab (no Tauri → demo path, no IPC)
  fireEvent.click(screen.getAllByText('新建连接')[0])
  fireEvent.click(screen.getByText('主机 / 终端'))
  const hostLabel = screen.getAllByText('主机').map(el => el.parentElement)
    .find(p => p?.querySelector('input')) as HTMLElement
  const host = hostLabel.querySelector('input') as HTMLInputElement
  fireEvent.input(host, { target: { value: 'edge-01' } })
  fireEvent.click(screen.getByText('保存并连接'))
  // tab + pane are present in workbench
  const beforeCount = screen.getAllByText(/edge-01/).length
  expect(beforeCount).toBeGreaterThan(0)

  // switch to Settings (overlay on top — must NOT unmount the body/pane)
  fireEvent.click(screen.getByTitle('设置'))
  // Settings is showing (its title appears)…
  expect(screen.getAllByText('设置').length).toBeGreaterThan(0)
  // …and the terminal pane/tab is STILL in the DOM underneath the overlay.
  expect(screen.getAllByText(/edge-01/).length).toBeGreaterThan(0)

  // switch back to the workbench — same tab/pane is still there (never remounted)
  fireEvent.click(screen.getByTitle('设置'))
  expect(screen.getAllByText(/edge-01/).length).toBeGreaterThan(0)
})

// REGRESSION: a streamed agent reply must be PERSISTED in full (not just the
// conversation title). The Rust runtime streams ordered envelopes; the App
// projector appends text deltas to the trailing assistant message.
it('persists the full streamed assistant reply, not just the conversation title', async () => {
  // a model must be configured for the composer to allow sending
  localStorage.setItem('catio-agent-config', JSON.stringify({
    provider: 'ollama', baseUrl: 'http://localhost:11434', apiKey: '',
    anthropicAuthMode: 'api-key', model: 'llama3', executionMode: 'manual',
  }))

  wrap()
  // open a demo terminal tab so there's an active host context for the Agent
  fireEvent.click(screen.getAllByText('新建连接')[0])
  fireEvent.click(screen.getByText('主机 / 终端'))
  const hostLabel = screen.getAllByText('主机').map(el => el.parentElement)
    .find(p => p?.querySelector('input')) as HTMLElement
  const host = hostLabel.querySelector('input') as HTMLInputElement
  fireEvent.input(host, { target: { value: 'edge-01' } })
  fireEvent.click(screen.getByText('保存并连接'))

  // open the Agent panel via the icon rail
  fireEvent.click(screen.getByTitle('Catio Agent · 跨终端与数据库'))

  // type a prompt + send
  const composer = screen.getByPlaceholderText(/生成 shell 命令/) as HTMLTextAreaElement
  fireEvent.change(composer, { target: { value: 'list files' } })
  fireEvent.click(screen.getByTitle('发送'))

  // subscribe must resolve before startAgentTurn is issued.
  await waitFor(() => expect(agentOrder).toEqual(['subscribe', 'start']))

  // Script the ordered envelopes of a text-only turn.
  emitAgent(1, { type: 'turnStarted' })
  emitAgent(2, { type: 'assistantMessageStarted', messageId: 'm0', round: 0 })
  emitAgent(3, { type: 'textDelta', messageId: 'm0', delta: 'Hello' })
  emitAgent(4, { type: 'textDelta', messageId: 'm0', delta: ', ' })
  emitAgent(5, { type: 'textDelta', messageId: 'm0', delta: 'world!' })
  emitAgent(6, { type: 'assistantMessageFinished', messageId: 'm0' })
  emitAgent(7, { type: 'turnFinished' })

  // the conversation in localStorage must contain the FULL assistant reply
  await waitFor(() => {
    const raw = localStorage.getItem('catio-conversations') ?? '[]'
    const convs = JSON.parse(raw) as Array<{ messages: Array<{ role: string; content: string }> }>
    const assistant = convs.flatMap(c => c.messages).find(m => m.role === 'assistant')
    expect(assistant?.content).toBe('Hello, world!')
  })
  // and the user message is persisted too
  const raw = localStorage.getItem('catio-conversations') ?? '[]'
  expect(raw).toContain('list files')
})

it('shows Agent command permission target and command as separately labelled regions', async () => {
  localStorage.setItem('catio-agent-config', JSON.stringify({
    provider: 'ollama', baseUrl: 'http://localhost:11434', apiKey: '',
    anthropicAuthMode: 'api-key', model: 'llama3', executionMode: 'ask',
  }))
  const command = 'sudo systemctl start ollama.service'

  wrap()
  fireEvent.click(screen.getAllByText('新建连接')[0])
  fireEvent.click(screen.getByText('主机 / 终端'))
  const hostLabel = screen.getAllByText('主机').map(el => el.parentElement)
    .find(parent => parent?.querySelector('input')) as HTMLElement
  fireEvent.input(hostLabel.querySelector('input') as HTMLInputElement, { target: { value: 'edge-01' } })
  fireEvent.click(screen.getByText('保存并连接'))
  fireEvent.click(screen.getByTitle('Catio Agent · 跨终端与数据库'))
  fireEvent.change(screen.getByPlaceholderText(/生成 shell 命令/), { target: { value: 'start Ollama' } })
  fireEvent.click(screen.getByTitle('发送'))
  await waitFor(() => expect(agentOrder).toEqual(['subscribe', 'start']))

  // Script a sensitive tool proposal + approval request.
  emitAgent(1, { type: 'turnStarted' })
  emitAgent(2, { type: 'assistantMessageStarted', messageId: 'm0', round: 0 })
  emitAgent(3, { type: 'toolProposed', toolUseId: 'tool-1', name: 'terminal_exec', input: { command }, risk: ['service'] })
  emitAgent(4, { type: 'approvalRequested', toolUseId: 'tool-1', reason: 'sensitiveCommand' })

  expect(await screen.findByText('允许 Agent 执行命令？')).toBeInTheDocument()
  const targetRegion = screen.getByRole('group', { name: /执行节点/ })
  const commandRegion = screen.getByRole('group', { name: /执行命令/ })
  expect(targetRegion).toHaveTextContent('edge-01')
  expect(targetRegion).not.toHaveTextContent(command)
  expect(within(commandRegion).getByText(command)).toHaveClass('mono')

  // Deny flows back to the engine as an approvalDecision.
  fireEvent.click(screen.getByRole('button', { name: '取消' }))
  await waitFor(() => expect(screen.queryByText('允许 Agent 执行命令？')).toBeNull())
  await waitFor(() => {
    expect(agentRuntimeMock.respondToAgentTurn).toHaveBeenCalledWith('turn-1', {
      type: 'approvalDecision',
      toolUseId: 'tool-1',
      decision: 'deny',
    })
  })
})

it('executes each ToolExecutionRequested exactly once and replies with the outcome', async () => {
  localStorage.setItem('catio-agent-config', JSON.stringify({
    provider: 'ollama', baseUrl: 'http://localhost:11434', apiKey: '',
    anthropicAuthMode: 'api-key', model: 'llama3', executionMode: 'manual',
  }))
  wrap()
  fireEvent.click(screen.getAllByText('新建连接')[0])
  fireEvent.click(screen.getByText('主机 / 终端'))
  const hostLabel = screen.getAllByText('主机').map(el => el.parentElement)
    .find(parent => parent?.querySelector('input')) as HTMLElement
  fireEvent.input(hostLabel.querySelector('input') as HTMLInputElement, { target: { value: 'edge-01' } })
  fireEvent.click(screen.getByText('保存并连接'))
  fireEvent.click(screen.getByTitle('Catio Agent · 跨终端与数据库'))
  fireEvent.change(screen.getByPlaceholderText(/生成 shell 命令/), { target: { value: 'run pwd' } })
  fireEvent.click(screen.getByTitle('发送'))
  await waitFor(() => expect(agentOrder).toEqual(['subscribe', 'start']))

  emitAgent(1, { type: 'turnStarted' })
  emitAgent(2, { type: 'assistantMessageStarted', messageId: 'm0', round: 0 })
  emitAgent(3, { type: 'toolProposed', toolUseId: 'tool-1', name: 'terminal_exec', input: { command: 'pwd' }, risk: [] })
  emitAgent(4, { type: 'toolExecutionRequested', toolUseId: 'tool-1', target: 'target-1', input: { command: 'pwd' } })

  await waitFor(() => {
    expect(agentRuntimeMock.respondToAgentTurn).toHaveBeenCalledWith('turn-1', expect.objectContaining({
      type: 'toolExecutionResult',
      toolUseId: 'tool-1',
      outcome: expect.objectContaining({ content: expect.stringContaining('exitCode') }),
    }))
  })
  expect(agentRuntimeMock.respondToAgentTurn).toHaveBeenCalledTimes(1)
})

it('abort cancels the backend turn and outcome-unknown shows a localized warning', async () => {
  localStorage.setItem('catio-agent-config', JSON.stringify({
    provider: 'ollama', baseUrl: 'http://localhost:11434', apiKey: '',
    anthropicAuthMode: 'api-key', model: 'llama3', executionMode: 'manual',
  }))
  wrap()
  fireEvent.click(screen.getAllByText('新建连接')[0])
  fireEvent.click(screen.getByText('主机 / 终端'))
  const hostLabel = screen.getAllByText('主机').map(el => el.parentElement)
    .find(parent => parent?.querySelector('input')) as HTMLElement
  fireEvent.input(hostLabel.querySelector('input') as HTMLInputElement, { target: { value: 'edge-01' } })
  fireEvent.click(screen.getByText('保存并连接'))
  fireEvent.click(screen.getByTitle('Catio Agent · 跨终端与数据库'))
  fireEvent.change(screen.getByPlaceholderText(/生成 shell 命令/), { target: { value: 'run pwd' } })
  fireEvent.click(screen.getByTitle('发送'))
  await waitFor(() => expect(agentOrder).toEqual(['subscribe', 'start']))

  // Stop button → backend cancel.
  fireEvent.click(await screen.findByTitle('停止'))
  await waitFor(() => expect(agentRuntimeMock.cancelAgentTurn).toHaveBeenCalledWith('turn-1'))

  // A tool dispatch that arrives after abort must report outcomeUnknown, never "cancelled".
  emitAgent(1, { type: 'turnStarted' })
  emitAgent(2, { type: 'assistantMessageStarted', messageId: 'm0', round: 0 })
  emitAgent(3, { type: 'toolExecutionRequested', toolUseId: 'tool-1', target: 'target-1', input: { command: 'pwd' } })

  await waitFor(() => {
    expect(agentRuntimeMock.respondToAgentTurn).toHaveBeenCalledWith('turn-1', {
      type: 'toolExecutionResult',
      toolUseId: 'tool-1',
      outcome: { status: 'outcomeUnknown', content: 'aborted; outcome unknown' },
    })
  })
  await waitFor(() => expect(screen.getByText(/命令可能仍在目标终端运行/)).toBeInTheDocument())
})

interface RequestMessage { role: string; content: Array<{ type: string; text: string }> }

it('sends the current user message as the last request message (new + existing conversations)', async () => {
  localStorage.setItem('catio-agent-config', JSON.stringify({
    provider: 'ollama', baseUrl: 'http://localhost:11434', apiKey: '',
    anthropicAuthMode: 'api-key', model: 'llama3', executionMode: 'manual',
  }))
  wrap()
  fireEvent.click(screen.getAllByText('新建连接')[0])
  fireEvent.click(screen.getByText('主机 / 终端'))
  const hostLabel = screen.getAllByText('主机').map(el => el.parentElement)
    .find(parent => parent?.querySelector('input')) as HTMLElement
  fireEvent.input(hostLabel.querySelector('input') as HTMLInputElement, { target: { value: 'edge-01' } })
  fireEvent.click(screen.getByText('保存并连接'))
  fireEvent.click(screen.getByTitle('Catio Agent · 跨终端与数据库'))

  const composer = screen.getByPlaceholderText(/生成 shell 命令/) as HTMLTextAreaElement
  fireEvent.change(composer, { target: { value: 'first message' } })
  fireEvent.click(screen.getByTitle('发送'))
  await waitFor(() => expect(agentOrder).toEqual(['subscribe', 'start']))

  // New conversation: the outgoing request must carry the CURRENT user message
  // as its last message — never the empty assistant placeholder.
  const firstRequest = agentRuntimeMock.startAgentTurn.mock.calls[0][0] as { messages: RequestMessage[] }
  const firstMessages = firstRequest.messages
  expect(firstMessages[firstMessages.length - 1]).toEqual({
    role: 'user',
    content: [{ type: 'text', text: 'first message' }],
  })
  expect(firstMessages.some(m => m.role === 'assistant' && m.content.length === 0)).toBe(false)

  // Settle turn 1 so a second send is accepted.
  emitAgent(1, { type: 'turnStarted' })
  emitAgent(2, { type: 'assistantMessageStarted', messageId: 'm0', round: 0 })
  emitAgent(3, { type: 'textDelta', messageId: 'm0', delta: 'ok' })
  emitAgent(4, { type: 'assistantMessageFinished', messageId: 'm0' })
  emitAgent(5, { type: 'turnFinished' })
  await waitFor(() => expect(screen.queryByTitle('停止')).toBeNull())

  // Existing conversation: prior history + current user message, still no placeholder.
  fireEvent.change(composer, { target: { value: 'second message' } })
  fireEvent.click(screen.getByTitle('发送'))
  await waitFor(() => expect(agentRuntimeMock.startAgentTurn).toHaveBeenCalledTimes(2))

  const secondRequest = agentRuntimeMock.startAgentTurn.mock.calls[1][0] as { messages: RequestMessage[] }
  const secondMessages = secondRequest.messages
  expect(secondMessages[secondMessages.length - 1]).toEqual({
    role: 'user',
    content: [{ type: 'text', text: 'second message' }],
  })
  expect(secondMessages.some(m => m.role === 'user' && m.content[0]?.text === 'first message')).toBe(true)
  expect(secondMessages.some(m => m.role === 'assistant' && m.content.length === 0)).toBe(false)
})

it('drops malformed envelopes before they touch the conversation', async () => {
  localStorage.setItem('catio-agent-config', JSON.stringify({
    provider: 'ollama', baseUrl: 'http://localhost:11434', apiKey: '',
    anthropicAuthMode: 'api-key', model: 'llama3', executionMode: 'manual',
  }))
  wrap()
  fireEvent.click(screen.getAllByText('新建连接')[0])
  fireEvent.click(screen.getByText('主机 / 终端'))
  const hostLabel = screen.getAllByText('主机').map(el => el.parentElement)
    .find(parent => parent?.querySelector('input')) as HTMLElement
  fireEvent.input(hostLabel.querySelector('input') as HTMLInputElement, { target: { value: 'edge-01' } })
  fireEvent.click(screen.getByText('保存并连接'))
  fireEvent.click(screen.getByTitle('Catio Agent · 跨终端与数据库'))
  fireEvent.change(screen.getByPlaceholderText(/生成 shell 命令/), { target: { value: 'list' } })
  fireEvent.click(screen.getByTitle('发送'))
  await waitFor(() => expect(agentOrder).toEqual(['subscribe', 'start']))

  const convId = currentConversationId()
  // Malformed: missing sequence, NaN sequence, unknown event type, missing field.
  agentEventHandler?.({ ownerId: 'local', conversationId: convId, turnId: 'turn-1', event: { type: 'turnStarted' } } as never)
  agentEventHandler?.({ ownerId: 'local', conversationId: convId, turnId: 'turn-1', sequence: NaN, event: { type: 'turnStarted' } } as never)
  agentEventHandler?.({ ownerId: 'local', conversationId: convId, turnId: 'turn-1', sequence: 1, event: { type: 'teleport' } } as never)
  agentEventHandler?.({ ownerId: 'local', conversationId: convId, turnId: 'turn-1', sequence: 2, event: { type: 'textDelta', messageId: 'm0' } } as never)

  // A valid turn still streams normally after the malformed payloads.
  emitAgent(1, { type: 'turnStarted' })
  emitAgent(2, { type: 'assistantMessageStarted', messageId: 'm0', round: 0 })
  emitAgent(3, { type: 'textDelta', messageId: 'm0', delta: 'ok' })
  emitAgent(4, { type: 'turnFinished' })
  await waitFor(() => expect(screen.queryByTitle('停止')).toBeNull())

  const raw = localStorage.getItem('catio-conversations') ?? '[]'
  const convs = JSON.parse(raw) as Array<{ messages: Array<{ role: string; content: string }> }>
  const assistant = convs.flatMap(c => c.messages).filter(m => m.role === 'assistant')
  // Exactly one assistant message, fed only by the valid deltas.
  expect(assistant).toHaveLength(1)
  expect(assistant[0].content).toBe('ok')
})

it('ignores duplicate text deltas without double-appending', async () => {
  localStorage.setItem('catio-agent-config', JSON.stringify({
    provider: 'ollama', baseUrl: 'http://localhost:11434', apiKey: '',
    anthropicAuthMode: 'api-key', model: 'llama3', executionMode: 'manual',
  }))
  wrap()
  fireEvent.click(screen.getAllByText('新建连接')[0])
  fireEvent.click(screen.getByText('主机 / 终端'))
  const hostLabel = screen.getAllByText('主机').map(el => el.parentElement)
    .find(parent => parent?.querySelector('input')) as HTMLElement
  fireEvent.input(hostLabel.querySelector('input') as HTMLInputElement, { target: { value: 'edge-01' } })
  fireEvent.click(screen.getByText('保存并连接'))
  fireEvent.click(screen.getByTitle('Catio Agent · 跨终端与数据库'))
  fireEvent.change(screen.getByPlaceholderText(/生成 shell 命令/), { target: { value: 'list' } })
  fireEvent.click(screen.getByTitle('发送'))
  await waitFor(() => expect(agentOrder).toEqual(['subscribe', 'start']))

  emitAgent(1, { type: 'turnStarted' })
  emitAgent(2, { type: 'assistantMessageStarted', messageId: 'm0', round: 0 })
  emitAgent(3, { type: 'textDelta', messageId: 'm0', delta: 'Hello' })
  // Duplicate sequence: the projector rejects it, so the text must NOT append again.
  emitAgent(3, { type: 'textDelta', messageId: 'm0', delta: 'Hello' })
  emitAgent(4, { type: 'assistantMessageFinished', messageId: 'm0' })
  emitAgent(5, { type: 'turnFinished' })
  await waitFor(() => expect(screen.queryByTitle('停止')).toBeNull())

  const raw = localStorage.getItem('catio-conversations') ?? '[]'
  const convs = JSON.parse(raw) as Array<{ messages: Array<{ role: string; content: string }> }>
  const assistant = convs.flatMap(c => c.messages).filter(m => m.role === 'assistant')
  expect(assistant).toHaveLength(1)
  expect(assistant[0].content).toBe('Hello')
  expect(assistant[0].content).not.toBe('HelloHello')
})

it('shows the order warning on sequence gaps without applying the gapped event', async () => {
  localStorage.setItem('catio-agent-config', JSON.stringify({
    provider: 'ollama', baseUrl: 'http://localhost:11434', apiKey: '',
    anthropicAuthMode: 'api-key', model: 'llama3', executionMode: 'manual',
  }))
  wrap()
  fireEvent.click(screen.getAllByText('新建连接')[0])
  fireEvent.click(screen.getByText('主机 / 终端'))
  const hostLabel = screen.getAllByText('主机').map(el => el.parentElement)
    .find(parent => parent?.querySelector('input')) as HTMLElement
  fireEvent.input(hostLabel.querySelector('input') as HTMLInputElement, { target: { value: 'edge-01' } })
  fireEvent.click(screen.getByText('保存并连接'))
  fireEvent.click(screen.getByTitle('Catio Agent · 跨终端与数据库'))
  fireEvent.change(screen.getByPlaceholderText(/生成 shell 命令/), { target: { value: 'list' } })
  fireEvent.click(screen.getByTitle('发送'))
  await waitFor(() => expect(agentOrder).toEqual(['subscribe', 'start']))

  emitAgent(1, { type: 'turnStarted' })
  emitAgent(2, { type: 'assistantMessageStarted', messageId: 'm0', round: 0 })
  // Gap: sequence jumps to 7. The warning MUST surface and the gapped delta
  // must NOT be appended to the conversation.
  emitAgent(7, { type: 'textDelta', messageId: 'm0', delta: 'should-not-apply' })
  await waitFor(() => expect(screen.getByText(/乱序或缺失/)).toBeInTheDocument())

  emitAgent(8, { type: 'textDelta', messageId: 'm0', delta: 'ok' })
  emitAgent(9, { type: 'assistantMessageFinished', messageId: 'm0' })
  emitAgent(10, { type: 'turnFinished' })
  await waitFor(() => expect(screen.queryByTitle('停止')).toBeNull())

  const raw = localStorage.getItem('catio-conversations') ?? '[]'
  const convs = JSON.parse(raw) as Array<{ messages: Array<{ role: string; content: string }> }>
  const assistant = convs.flatMap(c => c.messages).filter(m => m.role === 'assistant')
  // The gapped delta was dropped; the warning + later deltas are present.
  expect(assistant[0].content).not.toContain('should-not-apply')
  expect(assistant[0].content).toContain('ok')
  expect(assistant[0].content).toContain('乱序或缺失')
})

it('scopes tool inputs by turn: a later turn with the same toolUseId cannot corrupt an earlier approval', async () => {
  localStorage.setItem('catio-agent-config', JSON.stringify({
    provider: 'ollama', baseUrl: 'http://localhost:11434', apiKey: '',
    anthropicAuthMode: 'api-key', model: 'llama3', executionMode: 'ask',
  }))
  saveProfile({ id: 'live-1.2.3.4:22-edge01', name: 'edge-01', host: '1.2.3.4', port: 22, user: 'deploy', auth: { method: 'password' } })
  saveProfile({ id: 'live-1.2.3.4:22-edge02', name: 'edge-02', host: '1.2.3.5', port: 22, user: 'deploy', auth: { method: 'password' } })
  wrap()

  // tab 1 (edge-01) → turn-1
  fireEvent.click(screen.getByRole('button', { name: '主机' }))
  fireEvent.click(screen.getAllByText('edge-01')[0])
  fireEvent.click(screen.getByText('连接'))
  fireEvent.click(screen.getByTitle('Catio Agent · 跨终端与数据库'))
  const composer = screen.getByPlaceholderText(/生成 shell 命令/) as HTMLTextAreaElement
  fireEvent.change(composer, { target: { value: 'one' } })
  fireEvent.click(screen.getByTitle('发送'))
  await waitFor(() => expect(agentRuntimeMock.startAgentTurn).toHaveBeenCalledTimes(1))
  const conv1 = currentConversationId()

  // tab 2 (edge-02) → turn-2
  fireEvent.click(screen.getByRole('button', { name: '主机' }))
  fireEvent.click(screen.getAllByText('edge-02')[0])
  fireEvent.click(screen.getByText('连接'))
  fireEvent.click(screen.getByTitle('Catio Agent · 跨终端与数据库'))
  const composer2 = screen.getByPlaceholderText(/生成 shell 命令/) as HTMLTextAreaElement
  fireEvent.change(composer2, { target: { value: 'two' } })
  fireEvent.click(screen.getByTitle('发送'))
  await waitFor(() => expect(agentRuntimeMock.startAgentTurn).toHaveBeenCalledTimes(2))
  const conv2 = conversationIdAt(1)

  // Interleaved arrivals: turn-1 proposes tool-1 ('pwd'), turn-2 proposes the
  // SAME toolUseId with a different command, then turn-1's approval arrives.
  emitAgent(1, { type: 'turnStarted' }, 'turn-1', conv1)
  emitAgent(2, { type: 'assistantMessageStarted', messageId: 'm0', round: 0 }, 'turn-1', conv1)
  emitAgent(3, { type: 'toolProposed', toolUseId: 'tool-1', name: 'terminal_exec', input: { command: 'pwd' }, risk: [] }, 'turn-1', conv1)
  emitAgent(1, { type: 'turnStarted' }, 'turn-2', conv2)
  emitAgent(2, { type: 'assistantMessageStarted', messageId: 'm0', round: 0 }, 'turn-2', conv2)
  emitAgent(3, { type: 'toolProposed', toolUseId: 'tool-1', name: 'terminal_exec', input: { command: 'rm -rf /tmp/x' }, risk: ['fileDelete'] }, 'turn-2', conv2)
  emitAgent(4, { type: 'approvalRequested', toolUseId: 'tool-1', reason: 'sensitiveCommand' }, 'turn-1', conv1)

  // The approval modal for turn-1 must show turn-1's own command.
  await waitFor(() => expect(screen.getByText('允许 Agent 执行命令？')).toBeInTheDocument())
  expect(within(screen.getByRole('group', { name: /执行命令/ })).getByText('pwd')).toBeInTheDocument()
  emitAgent(4, { type: 'textDelta', messageId: 'm0', delta: 'other turn still responsive' }, 'turn-2', conv2)
  expect(await screen.findByText('other turn still responsive')).toBeVisible()
})

async function openAgentForFileTest() {
  localStorage.setItem('catio-agent-config', JSON.stringify({ provider: 'ollama', baseUrl: 'http://localhost:11434', model: 'llama3' }))
  wrap()
  fireEvent.click(screen.getAllByText('新建连接')[0])
  fireEvent.click(screen.getByText('主机 / 终端'))
  const hostLabel = screen.getAllByText('主机').map(el => el.parentElement).find(parent => parent?.querySelector('input')) as HTMLElement
  fireEvent.input(hostLabel.querySelector('input') as HTMLInputElement, { target: { value: 'report-host' } })
  fireEvent.click(screen.getByText('保存并连接'))
  fireEvent.click(screen.getByTitle('Catio Agent · 跨终端与数据库'))
  fireEvent.change(screen.getByPlaceholderText(/生成 shell 命令/), { target: { value: '汇总并保存报告' } })
  fireEvent.click(screen.getByTitle('发送'))
  await waitFor(() => expect(agentRuntimeMock.startAgentTurn).toHaveBeenCalled())
  emitAgent(1, { type: 'turnStarted' })
  emitAgent(2, { type: 'assistantMessageStarted', messageId: 'm0', round: 0 })
}

it('streams public reasoning into one disclosure per round without replaying it in queued questions', async () => {
  await openAgentForFileTest()
  const firstSummary = screen.getByText('思考中…').closest('summary')
  expect(firstSummary).not.toBeNull()
  const first = firstSummary!.parentElement!
  expect(first).not.toHaveAttribute('open')
  fireEvent.click(firstSummary!)
  act(() => {
    emitAgent(3, { type: 'thinkingDelta', messageId: 'm0', delta: '正在分析' })
    emitAgent(3, { type: 'thinkingDelta', messageId: 'm0', delta: '重复' })
  })
  expect(await within(first).findByText('正在分析')).toBeVisible()
  fireEvent.click(firstSummary!)
  await waitFor(() => expect(within(first).queryByText('正在分析')).toBeNull())
  act(() => emitAgent(4, { type: 'thinkingDelta', messageId: 'm0', delta: '第一批数据' }))
  expect(first).not.toHaveAttribute('open')
  fireEvent.click(firstSummary!)
  expect(await within(first).findByText('正在分析第一批数据')).toBeVisible()
  act(() => {
    emitAgent(5, { type: 'assistantMessageFinished', messageId: 'm0' })
    emitAgent(6, { type: 'toolProposed', toolUseId: 'read-1', name: 'local_read_file', input: { path: 'test.txt' }, risk: [] })
  })
  expect(within(first).getByText('思考过程')).toBeVisible()
  expect(screen.queryByText('思考中…')).toBeNull()
  act(() => {
    emitAgent(7, { type: 'assistantMessageStarted', messageId: 'm1', round: 1 })
    emitAgent(8, { type: 'thinkingDelta', messageId: 'm0', delta: '过期的片段' })
    emitAgent(9, { type: 'thinkingDelta', messageId: 'm1', delta: '汇总工具结果' })
  })
  const second = screen.getByText('思考中…').closest('details')!
  expect(second).not.toBe(first)
  expect(second).not.toHaveAttribute('open')
  expect(first).toHaveAttribute('open')
  fireEvent.click(second.querySelector('summary')!)
  expect(await within(second).findByText('汇总工具结果')).toBeVisible()
  const composer = screen.getByPlaceholderText(/生成 shell 命令/)
  fireEvent.change(composer, { target: { value: '继续汇总' } })
  fireEvent.keyDown(composer, { key: 'Enter' })
  act(() => {
    emitAgent(10, { type: 'textDelta', messageId: 'm1', delta: '汇总完毕' })
    emitAgent(11, { type: 'assistantMessageFinished', messageId: 'm1' })
    emitAgent(12, { type: 'turnFinished' })
  })
  expect(screen.getByText('汇总完毕')).toBeVisible()
  expect(second).toHaveAttribute('open')
  await waitFor(() => expect(agentRuntimeMock.startAgentTurn).toHaveBeenCalledTimes(2))
  const outgoing = agentRuntimeMock.startAgentTurn.mock.calls[1][0].messages
  expect(outgoing.map((message: { content: { text: string }[] }) => message.content[0].text)).toEqual(['汇总并保存报告', '汇总完毕', '继续汇总'])
  expect(localStorage.getItem('catio-conversations')).not.toMatch(/正在分析|汇总工具结果|过期的片段/)
})

describe('busy desktop SSH terminal', () => {
  const command = 'du -sh /tmp'
  let originalPty = '', opens = 0
  afterEach(() => {
    cleanup()
    capture.markTerminalChannelExecution(originalPty, false)
    clearMocks()
    Reflect.deleteProperty(window, '__TAURI_INTERNALS__')
    for (const spy of [ssh.sshConnect, ssh.termOpen, ssh.termClose, ssh.listen]) vi.mocked(spy).mockRestore()
  })

  async function openChoice(busy = true) {
    mockIPC(async () => [], { shouldMockEvents: true })
    vi.spyOn(ssh, 'sshConnect').mockResolvedValue({ sessionId: 'ssh-1', hostKeyTrusted: true, hostKeyFingerprint: '' })
    let nextPty = 0
    vi.spyOn(ssh, 'termOpen').mockImplementation(async () => `pty-${++nextPty}`)
    vi.mocked(capture.runTerminalCommandAndCapture).mockClear()
    vi.spyOn(ssh, 'termClose').mockResolvedValue(undefined)
    vi.spyOn(ssh, 'listen').mockResolvedValue(() => {})
    localStorage.setItem('catio-agent-config', JSON.stringify({ provider: 'ollama', model: 'fixture' }))
    wrap()
    fireEvent.click(screen.getAllByText('新建连接')[0])
    fireEvent.click(screen.getByText('主机 / 终端'))
    const host = screen.getAllByText('主机').map(el => el.parentElement).find(el => el?.querySelector('input'))!
    fireEvent.change(host.querySelector('input')!, { target: { value: 'fixture.invalid' } })
    fireEvent.change(document.querySelector('input[type=password]')!, { target: { value: 'fixture' } })
    fireEvent.click(screen.getByText('保存并连接'))
    await waitFor(() => expect(ssh.termOpen).toHaveBeenCalled())
    fireEvent.click(screen.getByTitle('Catio Agent · 跨终端与数据库'))
    act(() => setAgentConfig({ executionMode: 'ask' }))
    const composer = screen.getByPlaceholderText(/生成 shell 命令/)
    fireEvent.change(composer, { target: { value: 'check disk usage' } })
    fireEvent.click(screen.getByTitle('发送'))
    await waitFor(() => expect(agentRuntimeMock.startAgentTurn).toHaveBeenCalledWith(expect.objectContaining({ targetRef: expect.stringMatching(/^pty-/), executionMode: 'ask' }), expect.anything()))
    originalPty = agentRuntimeMock.startAgentTurn.mock.calls[0][0].targetRef
    opens = nextPty
    capture.markTerminalChannelExecution(originalPty, busy)
    emitAgent(1, { type: 'turnStarted' })
    emitAgent(2, { type: 'assistantMessageStarted', messageId: 'm0', round: 0 })
    emitAgent(3, { type: 'toolProposed', toolUseId: 'disk', name: 'terminal_exec', input: { command }, risk: [] })
    emitAgent(4, { type: 'toolExecutionRequested', toolUseId: 'disk', target: originalPty, input: { command } })
    if (busy) await screen.findByRole('group', { name: /执行命令/ })
    return composer
  }

  it('runs only the approved new command in background without creating a pane, and drains the queued follow-up once', async () => {
    const composer = await openChoice()
    fireEvent.change(composer, { target: { value: '共多大磁盘空间' } })
    fireEvent.keyDown(composer, { key: 'Enter' })
    expect(await screen.findByText('共多大磁盘空间')).toBeVisible()
    fireEvent.click(screen.getByRole('button', { name: '后台执行' }))
    await waitFor(() => expect(agentRuntimeMock.respondToAgentTurn).toHaveBeenCalledWith('turn-1', { type: 'runInBackground', toolUseId: 'disk', sessionId: 'ssh-1' }))
    expect(ssh.termOpen).toHaveBeenCalledTimes(opens)
    expect(capture.runTerminalCommandAndCapture).not.toHaveBeenCalled()
    expect(capture.isTerminalChannelBusy(originalPty)).toBe(true)
    emitAgent(5, { type: 'toolFinished', toolUseId: 'disk', result: { toolUseId: 'disk', status: 'succeeded', content: '{"captureStatus":"completed","output":"42M","exitCode":0}' } })
    emitAgent(6, { type: 'turnFinished' })
    await waitFor(() => expect(agentRuntimeMock.startAgentTurn).toHaveBeenCalledTimes(2))
    expect(agentRuntimeMock.startAgentTurn.mock.calls[1][0].messages.at(-1).content[0].text).toBe('共多大磁盘空间')
  })

  it('opens a visible split only when selected and submits once to that new PTY', async () => {
    await openChoice()
    fireEvent.click(screen.getByRole('button', { name: '分屏执行' }))
    await waitFor(() => expect(capture.runTerminalCommandAndCapture).toHaveBeenCalledWith({ kind: 'ssh', chanId: `pty-${opens + 1}`, sessionId: 'ssh-1' }, command, expect.anything()))
    expect(ssh.termOpen).toHaveBeenCalledTimes(opens + 1)
    expect(agentRuntimeMock.respondToAgentTurn).not.toHaveBeenCalledWith('turn-1', expect.objectContaining({ type: 'runInBackground' }))
  })

  it('discards an unanswered choice when the backend already finished that tool', async () => {
    await openChoice()
    emitAgent(5, { type: 'toolFinished', toolUseId: 'disk', result: { toolUseId: 'disk', status: 'outcomeUnknown', content: 'tool bridge timed out' } })
    await waitFor(() => expect(screen.queryByRole('group', { name: /执行命令/ })).not.toBeInTheDocument())
    expect(ssh.termOpen).toHaveBeenCalledTimes(opens)
    expect(agentRuntimeMock.respondToAgentTurn).not.toHaveBeenCalled()
  })

  it('does not run either route after cancel', async () => {
    await openChoice()
    fireEvent.click(screen.getByRole('button', { name: '取消' }))
    await waitFor(() => expect(agentRuntimeMock.respondToAgentTurn).toHaveBeenCalledWith('turn-1', expect.objectContaining({ outcome: expect.objectContaining({ status: 'blocked' }) })))
    expect(ssh.termOpen).toHaveBeenCalledTimes(opens)
    expect(capture.runTerminalCommandAndCapture).not.toHaveBeenCalled()
  })

  it.each([true, false])('only a verified live sample releases the queue (still running: %s)', async running => {
    vi.mocked(capture.runTerminalCommandAndCapture).mockResolvedValueOnce({ status: running ? 'streaming' : 'closed', output: '', exitCode: null, stillRunning: running })
    const composer = await openChoice(false)
    await waitFor(() => expect(agentRuntimeMock.respondToAgentTurn).toHaveBeenCalledTimes(1))
    fireEvent.change(composer, { target: { value: '查看容量' } })
    fireEvent.keyDown(composer, { key: 'Enter' })
    const { outcome } = agentRuntimeMock.respondToAgentTurn.mock.calls[0][1]
    act(() => {
      emitAgent(5, { type: 'toolFinished', toolUseId: 'disk', result: { toolUseId: 'disk', ...outcome } })
      emitAgent(6, { type: 'turnFinished' })
    })
    if (running) await waitFor(() => expect(agentRuntimeMock.startAgentTurn).toHaveBeenCalledTimes(2))
    else {
      expect(await screen.findByRole('button', { name: '继续队列' })).toBeVisible()
      expect(agentRuntimeMock.startAgentTurn).toHaveBeenCalledTimes(1)
    }
  })
})

it('queues follow-ups without interrupting, removes one, then starts the next exactly once in the same conversation', async () => {
  await openAgentForFileTest()
  const composer = screen.getByPlaceholderText(/生成 shell 命令/)
  for (const value of ['撤回这条', '汇总上一步']) {
    fireEvent.change(composer, { target: { value } })
    fireEvent.keyDown(composer, { key: 'Enter' })
    fireEvent.keyDown(composer, { key: 'Enter', repeat: true })
  }
  expect(agentRuntimeMock.startAgentTurn).toHaveBeenCalledTimes(1)
  fireEvent.click(screen.getAllByRole('button', { name: '移出队列' })[0])
  expect(screen.queryByText('撤回这条')).toBeNull()
  emitAgent(3, { type: 'textDelta', messageId: 'm0', delta: '第一轮结果' })
  emitAgent(4, { type: 'assistantMessageFinished', messageId: 'm0' })
  emitAgent(5, { type: 'turnFinished' })
  await waitFor(() => expect(agentRuntimeMock.startAgentTurn).toHaveBeenCalledTimes(2))
  const request = agentRuntimeMock.startAgentTurn.mock.calls[1][0]
  expect(request.conversationId).toBe(currentConversationId())
  expect(request.messages.slice(-2).map((message: { content: { text: string }[] }) => message.content[0].text)).toEqual(['第一轮结果', '汇总上一步'])
  expect(agentRuntimeMock.cancelAgentTurn).not.toHaveBeenCalled()
})

it('cancels a late start acknowledgement when Stop was pressed while the HTTP call was pending', async () => {
  let resolve!: (value: { turnId: string }) => void
  agentRuntimeMock.startAgentTurn.mockImplementationOnce(() => new Promise<{ turnId: string }>(r => { resolve = r }))
  await openAgentForFileTest()
  fireEvent.click(screen.getByTitle('停止'))
  resolve({ turnId: 'turn-1' })
  await waitFor(() => expect(agentRuntimeMock.cancelAgentTurn).toHaveBeenCalledWith('turn-1'))
  emitAgent(3, { type: 'turnCancelled' })
  await waitFor(() => expect(screen.queryByTitle('停止')).toBeNull())
})

it('holds the queue on Stop even when a late normal finish arrives; ignores IME Enter', async () => {
  await openAgentForFileTest()
  const composer = screen.getByPlaceholderText(/生成 shell 命令/)
  fireEvent.change(composer, { target: { value: '继续分析' } })
  fireEvent.keyDown(composer, { key: 'Enter', isComposing: true, keyCode: 229 })
  expect(composer).toHaveValue('继续分析')
  fireEvent.keyDown(composer, { key: 'Enter' })
  fireEvent.click(screen.getByTitle('停止'))
  emitAgent(3, { type: 'turnFinished' })
  await screen.findByText('继续队列')
  expect(agentRuntimeMock.startAgentTurn).toHaveBeenCalledTimes(1)
  fireEvent.click(screen.getByText('继续队列'))
  await waitFor(() => expect(agentRuntimeMock.startAgentTurn).toHaveBeenCalledTimes(2))
  emitAgent(4, { type: 'textDelta', messageId: 'm0', delta: '迟到的旧消息' })
  expect(screen.queryByText('迟到的旧消息')).toBeNull()
})

it('edits queued text without replacing the composer draft or accidentally dispatching it', async () => {
  await openAgentForFileTest()
  const composer = screen.getByPlaceholderText(/生成 shell 命令/)
  fireEvent.change(composer, { target: { value: '原问题' } })
  fireEvent.keyDown(composer, { key: 'Enter' })
  fireEvent.change(composer, { target: { value: '未发送的想法' } })
  fireEvent.click(screen.getByTitle('编辑排队消息'))
  fireEvent.change(screen.getByLabelText('排队消息内容'), { target: { value: '修改后的问题' } })
  emitAgent(3, { type: 'turnFinished' })
  fireEvent.click(screen.getByText('保存修改'))
  expect(composer).toHaveValue('未发送的想法')
  expect(agentRuntimeMock.startAgentTurn).toHaveBeenCalledTimes(1)
  fireEvent.click(screen.getByText('继续队列'))
  await waitFor(() => expect(agentRuntimeMock.startAgentTurn).toHaveBeenCalledTimes(2))
  expect(agentRuntimeMock.startAgentTurn.mock.calls[1][0].messages.at(-1).content[0].text).toBe('修改后的问题')
})

it('coalesces stream persistence and ignores envelopes attributed to a different conversation', async () => {
  await openAgentForFileTest()
  const writes = vi.spyOn(Storage.prototype, 'setItem')
  try {
    emitAgent(3, { type: 'textDelta', messageId: 'm0', delta: '错会话' }, 'turn-1', 'different')
    for (let sequence = 3; sequence < 33; sequence++) emitAgent(sequence, { type: 'textDelta', messageId: 'm0', delta: '字' })
    emitAgent(33, { type: 'turnFinished' })
    expect(await screen.findByText('字'.repeat(30))).toBeVisible()
    expect(writes.mock.calls.filter(([key]) => key.includes('conversation')).length).toBeLessThan(5)
    expect(screen.queryByText('错会话')).toBeNull()
  } finally { writes.mockRestore() }
})

it('unmount removes the Agent subscription and cannot repersist old-owner history after a late start', async () => {
  let resolve!: (value: { turnId: string }) => void
  agentRuntimeMock.startAgentTurn.mockImplementationOnce(() => new Promise<{ turnId: string }>(r => { resolve = r }))
  await openAgentForFileTest()
  // AuthGate removes App on logout. Clearing storage models its owner-data cleanup.
  const { cleanup } = await import('@testing-library/react')
  cleanup(); localStorage.clear()
  const subscribedAfterUnmount = agentEventHandler !== null
  resolve({ turnId: 'turn-1' })
  await new Promise(r => setTimeout(r, 30))
  expect(subscribedAfterUnmount).toBe(false)
  expect(localStorage.getItem('catio-conversations')).toBeNull()
})

it('shows actual saved file results and never dispatches file content to the terminal', async () => {
  const capture = await import('../src/services/terminalCapture')
  vi.mocked(capture.runTerminalCommandAndCapture).mockClear()
  await openAgentForFileTest()
  emitAgent(3, { type: 'toolProposed', toolUseId: 'file-1', name: 'local_write_file', input: { path: '今日.md', content: '# Audit' }, risk: [] })
  emitAgent(4, { type: 'toolStarted', toolUseId: 'file-1' })
  emitAgent(5, { type: 'toolFinished', toolUseId: 'file-1', result: { toolUseId: 'file-1', status: 'succeeded', content: JSON.stringify({ path: '/reports/今日.md', bytes: 7, action: 'created' }) } })
  await waitFor(() => expect(screen.getByText('/reports/今日.md')).toBeTruthy())
  expect(screen.getByText('保存文件 · 成功')).toBeTruthy()
  expect(capture.runTerminalCommandAndCapture).not.toHaveBeenCalled()
  expect(agentRuntimeMock.respondToAgentTurn).not.toHaveBeenCalled()

  emitAgent(6, { type: 'toolProposed', toolUseId: 'file-2', name: 'local_read_file', input: { path: 'template.md' }, risk: [] })
  emitAgent(7, { type: 'toolFinished', toolUseId: 'file-2', result: { toolUseId: 'file-2', status: 'succeeded', content: JSON.stringify({ path: '/reports/template.md', content: 'private-template-marker' }) } })
  await waitFor(() => expect(screen.getByText('/reports/template.md')).toBeTruthy())
  expect(screen.queryByText('private-template-marker')).toBeNull()
  expect(localStorage.getItem('catio-conversations') ?? '').not.toContain('private-template-marker')
})

it('previews the local path and old/new contents before replacing a report', async () => {
  await openAgentForFileTest()
  emitAgent(3, { type: 'toolProposed', toolUseId: 'file-1', name: 'local_write_file', input: { path: 'report.md', resolvedPath: '/reports/report.md', mode: 'replace', content: 'new report', previousContent: 'previous report' }, risk: ['localFileReplace'] })
  emitAgent(4, { type: 'approvalRequested', toolUseId: 'file-1', reason: 'localFileReplace' })
  await screen.findByText('允许替换本机文件？')
  expect(screen.getByRole('group', { name: '本机文件：' }).textContent).toContain('/reports/report.md')
  expect(screen.getByText('previous report')).toBeTruthy()
  expect(screen.getByText('new report')).toBeTruthy()
  fireEvent.click(screen.getByText('允许执行'))
  await waitFor(() => expect(agentRuntimeMock.respondToAgentTurn).toHaveBeenCalledWith('turn-1', { type: 'approvalDecision', toolUseId: 'file-1', decision: 'allow' }))
})

it('rejects a file tool wrongly sent to the client execution branch', async () => {
  const capture = await import('../src/services/terminalCapture')
  vi.mocked(capture.runTerminalCommandAndCapture).mockClear()
  await openAgentForFileTest()
  emitAgent(3, { type: 'toolProposed', toolUseId: 'file-1', name: 'local_write_file', input: { path: 'report.md', content: 'do not run' }, risk: [] })
  emitAgent(4, { type: 'toolExecutionRequested', toolUseId: 'file-1', target: 'ssh', input: { command: 'do not run' } })
  await waitFor(() => expect(agentRuntimeMock.respondToAgentTurn).toHaveBeenCalledWith('turn-1', expect.objectContaining({ outcome: expect.objectContaining({ status: 'unsupported' }) })))
  expect(capture.runTerminalCommandAndCapture).not.toHaveBeenCalled()
})

describe('SSH key-file multi-step auth flow', () => {
  afterEach(() => {
    cleanup()
    clearMocks()
    Reflect.deleteProperty(window, '__TAURI_INTERNALS__')
    for (const spy of [ssh.sshConnect, ssh.termOpen, ssh.termClose, ssh.listen]) vi.mocked(spy).mockRestore()
  })

  it('connects keyFile directly without pre-prompting, then handles PassphraseRequired and AdditionalAuthRequired in sequence', async () => {
    mockIPC(async () => [], { shouldMockEvents: true })
    const connectSpy = vi.spyOn(ssh, 'sshConnect')
      .mockRejectedValueOnce({ kind: 'PassphraseRequired', message: 'private key requires a passphrase' })
      .mockRejectedValueOnce({ kind: 'AdditionalAuthRequired', message: 'public key accepted; password required to complete authentication' })
      .mockResolvedValueOnce({ sessionId: 'ssh-mfa-1', hostKeyTrusted: true, hostKeyFingerprint: 'SHA256:test' })
    vi.spyOn(ssh, 'termOpen').mockResolvedValue('pty-mfa-1')
    vi.spyOn(ssh, 'termClose').mockResolvedValue(undefined)
    vi.spyOn(ssh, 'listen').mockResolvedValue(() => {})

    wrap()
    fireEvent.click(screen.getAllByText('新建连接')[0])
    fireEvent.click(screen.getByText('主机 / 终端'))
    const host = screen.getAllByText('主机').map(el => el.parentElement).find(el => el?.querySelector('input'))!
    const user = screen.getAllByText('用户名').map(el => el.parentElement).find(el => el?.querySelector('input'))!
    fireEvent.input(host.querySelector('input')!, { target: { value: 'mfa.example.invalid' } })
    fireEvent.input(user.querySelector('input')!, { target: { value: 'admin' } })
    fireEvent.click(screen.getByText('密钥文件'))
    fireEvent.change(screen.getByLabelText('密钥路径'), { target: { value: '/tmp/temp.key' } })
    fireEvent.click(screen.getByText('保存并连接'))

    // 1st attempt: direct connect without pre-prompting; backend asks for passphrase.
    const passInput = await screen.findByLabelText('输入密钥口令')
    expect(connectSpy).toHaveBeenCalledTimes(1)
    expect(connectSpy.mock.calls[0][0]).toMatchObject({
      host: 'mfa.example.invalid',
      user: 'admin',
      auth: { method: 'keyFile', path: '/tmp/temp.key' },
      secret: undefined,
    })

    // Submit key passphrase -> backend accepts publickey (partial success) and asks for account password.
    fireEvent.change(passInput, { target: { value: 'key-pass-1' } })
    fireEvent.click(screen.getByText('确认'))
    const secondInput = await screen.findByLabelText('公钥已通过，请输入账号密码')
    expect(connectSpy).toHaveBeenCalledTimes(2)
    expect(connectSpy.mock.calls[1][0]).toMatchObject({
      secret: 'key-pass-1',
    })

    // Submit 2FA account password -> backend receives BOTH passphrase and secondFactor and succeeds!
    fireEvent.change(secondInput, { target: { value: 'linux-pw-2' } })
    fireEvent.click(screen.getByText('确认'))
    await waitFor(() => expect(ssh.termOpen).toHaveBeenCalled())
    expect(connectSpy).toHaveBeenCalledTimes(3)
    expect(connectSpy.mock.calls[2][0]).toMatchObject({
      secret: 'key-pass-1',
      secondFactor: 'linux-pw-2',
    })
  })
})
