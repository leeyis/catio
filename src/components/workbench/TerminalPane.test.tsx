import { render, waitFor, act, fireEvent, screen } from '@testing-library/react'
import { vi, describe, it, expect, beforeEach, afterEach } from 'vitest'
import { LanguageProvider } from '../../state/LanguageContext'
import { DataProvider } from '../../state/DataContext'
import { DATA } from '../../services/mockData'

// ---- ssh service mock ----
const h = vi.hoisted(() => ({
  termOpen: vi.fn().mockResolvedValue('chan-1'),
  termWrite: vi.fn(),
  termResize: vi.fn(),
  termClose: vi.fn(),
  listen: vi.fn().mockResolvedValue(() => {}),
  getTermBuffer: vi.fn().mockResolvedValue([]),
  isSshSessionLostError: vi.fn((e: unknown) => {
    const msg = e instanceof Error ? e.message : String(e)
    return msg.toLowerCase().includes('channel closed') || msg.toLowerCase().includes('session not found')
  }),
  xtermWrite: vi.fn(),
  xtermPaste: vi.fn(),
  xtermDispose: vi.fn(),
  dataCb: { fn: null as ((d: string) => void) | null },
  termEventCb: { fn: null as ((d: { bytesBase64?: string; closed?: boolean; inputStart?: boolean; execStart?: boolean }) => void) | null },
  keyHandler: { fn: null as ((ev: KeyboardEvent) => boolean) | null },
  selectionText: '',
  bufferText: '',
  cursorX: 0,
}))
const { termOpen, termWrite, termResize, termClose, listen, xtermWrite, xtermPaste, xtermDispose } = h

vi.mock('../../services/ssh', () => ({
  termOpen: h.termOpen,
  termWrite: h.termWrite,
  termResize: h.termResize,
  termClose: h.termClose,
  listen: h.listen,
  getTermBuffer: h.getTermBuffer,
  isSshSessionLostError: h.isSshSessionLostError,
}))

// ---- xterm mock (jsdom can't render a real terminal) ----
vi.mock('@xterm/xterm', () => ({
  Terminal: class {
    cols = 80
    rows = 24
    open() {}
    // 真实 xterm 的 write(data, cb?) 在写入被解析后回调 cb。合帧后前端用该回调驱动
    // beginInputCapture(提示符字节写完才捕获 marker),mock 必须忠实触发,否则 marker 永不设置。
    write(...a: unknown[]) { h.xtermWrite(...a); const cb = a[a.length - 1]; if (typeof cb === 'function') (cb as () => void)() }
    paste(data: string) { h.xtermPaste(data); h.dataCb.fn?.(data.replace(/\r?\n/g, '\r')) }
    onData(cb: (d: string) => void) { h.dataCb.fn = cb }
    onSelectionChange() {}
    clearSelection() {}
    clear() {}
    getSelection() { return h.selectionText }
    getSelectionPosition() { return { start: { x: 0, y: 0 }, end: { x: 4, y: 0 } } }
    buffer = {
      active: {
        viewportY: 0,
        baseY: 0,
        get cursorX() { return h.cursorX },
        get cursorY() { return 0 },
        getLine() { return { translateToString: () => h.bufferText } },
      },
    }
    registerMarker() { return { line: 0, isDisposed: false, dispose: vi.fn() } }
    loadAddon() {}
    attachCustomKeyEventHandler(cb: (ev: KeyboardEvent) => boolean) { h.keyHandler.fn = cb }
    dispose() { h.xtermDispose() }
    focus() {}
    onResize() {}
  },
}))
vi.mock('@xterm/addon-fit', () => ({
  FitAddon: class { fit() {} activate() {} dispose() {} },
}))
// addon-webgl touches a real canvas at module load (jsdom has no WebGL) — stub it.
vi.mock('@xterm/addon-webgl', () => ({
  WebglAddon: class { onContextLoss() {} activate() {} dispose() {} },
}))
// xterm.css import — stub so the bundler/test doesn't choke
vi.mock('@xterm/xterm/css/xterm.css', () => ({}))

import { TerminalPane } from './TerminalPane'
import { SplitTerminal } from './SplitTerminal'
import { setPrefs } from '../../state/preferences'

const wrap = (ui: React.ReactNode) =>
  render(<LanguageProvider><DataProvider>{ui}</DataProvider></LanguageProvider>)

function pasteEvent(text: string): ClipboardEvent {
  const ev = new Event('paste', { bubbles: true, cancelable: true }) as ClipboardEvent
  Object.defineProperty(ev, 'clipboardData', {
    value: { getData: (kind: string) => kind === 'text/plain' ? text : '' },
  })
  return ev
}

describe('TerminalPane (xterm wiring)', () => {
  beforeEach(() => {
    termOpen.mockClear(); termWrite.mockClear(); termResize.mockClear(); termClose.mockClear(); h.isSshSessionLostError.mockClear()
    listen.mockClear(); xtermWrite.mockClear(); xtermPaste.mockClear(); xtermDispose.mockClear(); h.dataCb.fn = null
    listen.mockImplementation(async (_event: string, cb: (d: { bytesBase64?: string; closed?: boolean; inputStart?: boolean; execStart?: boolean }) => void) => {
      h.termEventCb.fn = cb
      return () => {}
    })
    h.keyHandler.fn = null
    h.termEventCb.fn = null
    h.selectionText = ''
    h.bufferText = ''
    h.cursorX = 0
    localStorage.clear()
    setPrefs({ historySuggestMode: 'live' })
    ;(window as unknown as Record<string, unknown>).__TAURI_INTERNALS__ = {}
  })
  afterEach(() => {
    setPrefs({ historySuggestMode: 'live' })
    delete (window as unknown as Record<string, unknown>).__TAURI_INTERNALS__
    delete (window as unknown as Record<string, unknown>).__CATIO_SERVER__
  })

  it('opens a terminal channel and subscribes to term:// events when given a live sessionId', async () => {
    wrap(<TerminalPane conn={DATA.byId['h-bastion']} sessionId="sess-1" />)
    await waitFor(() => expect(termOpen).toHaveBeenCalled())
    expect(termOpen).toHaveBeenCalledWith('sess-1', expect.any(Number), expect.any(Number))
    await waitFor(() => expect(listen).toHaveBeenCalled())
    expect(listen.mock.calls[0][0]).toMatch(/^term:\/\//)
    expect(listen.mock.calls[0][0]).toBe('term://chan-1')
  })

  it('forwards keystrokes via termWrite (base64) in live mode', async () => {
    wrap(<TerminalPane conn={DATA.byId['h-bastion']} sessionId="sess-1" />)
    await waitFor(() => expect(h.dataCb.fn).not.toBeNull())
    h.dataCb.fn!('a')
    expect(termWrite).toHaveBeenCalledWith('sess-1', 'chan-1', btoa('a'))
  })

  it('reopens a PTY on the same logical SSH session when a channel dies', async () => {
    const onSessionClosed = vi.fn()
    termWrite.mockRejectedValueOnce(new Error('channel closed'))
    wrap(<TerminalPane conn={DATA.byId['h-bastion']} sessionId="sess-1" onSessionClosed={onSessionClosed} />)
    await waitFor(() => expect(h.dataCb.fn).not.toBeNull())

    await act(async () => {
      h.dataCb.fn?.('a')
      await Promise.resolve()
    })

    await waitFor(() => expect(onSessionClosed).toHaveBeenCalledWith('sess-1'))
    expect(termClose).toHaveBeenCalledWith('sess-1', 'chan-1')
    await waitFor(() => expect(termOpen).toHaveBeenCalledTimes(2))
    expect(termOpen).toHaveBeenLastCalledWith('sess-1', expect.any(Number), expect.any(Number))
  })

  it('pastes clipboard text into the live PTY in desktop mode', async () => {
    wrap(<TerminalPane conn={DATA.byId['h-bastion']} sessionId="sess-1" active />)
    await waitFor(() => expect(h.dataCb.fn).not.toBeNull())
    termWrite.mockClear()

    const ev = pasteEvent('echo hi')
    window.dispatchEvent(ev)

    expect(ev.defaultPrevented).toBe(true)
    expect(xtermPaste).toHaveBeenCalledWith('echo hi')
    expect(termWrite).toHaveBeenCalledWith('sess-1', 'chan-1', btoa('echo hi'))
  })

  it('pastes clipboard text into the live PTY in server mode', async () => {
    delete (window as unknown as Record<string, unknown>).__TAURI_INTERNALS__
    ;(window as unknown as Record<string, unknown>).__CATIO_SERVER__ = true
    wrap(<TerminalPane conn={DATA.byId['h-bastion']} sessionId="sess-1" active />)
    await waitFor(() => expect(h.dataCb.fn).not.toBeNull())
    termWrite.mockClear()

    const ev = pasteEvent('pwd')
    window.dispatchEvent(ev)

    expect(ev.defaultPrevented).toBe(true)
    expect(xtermPaste).toHaveBeenCalledWith('pwd')
    expect(termWrite).toHaveBeenCalledWith('sess-1', 'chan-1', btoa('pwd'))
  })

  it('blocks ctrl+v from being sent to the PTY as a control character', async () => {
    wrap(<TerminalPane conn={DATA.byId['h-bastion']} sessionId="sess-1" active />)
    await waitFor(() => expect(h.dataCb.fn).not.toBeNull())
    await waitFor(() => expect(h.keyHandler.fn).not.toBeNull())
    termWrite.mockClear()

    const ev = new KeyboardEvent('keydown', { key: 'v', ctrlKey: true, bubbles: true, cancelable: true })
    const shouldProcess = h.keyHandler.fn!(ev)

    expect(shouldProcess).toBe(false)
    expect(termWrite).not.toHaveBeenCalledWith('sess-1', 'chan-1', btoa('\x16'))
  })

  it('filters candidates by the optimistic input when PTY echo lags behind', async () => {
    localStorage.setItem('catio-history', JSON.stringify([
      { id: 'h1', kind: 'shell', target: 'bastion.catio.io', text: 'docker ps', when: 'now', dur: '0ms', ts: 30 },
      { id: 'h2', kind: 'shell', target: 'bastion.catio.io', text: 'docker logs -f api', when: 'now', dur: '0ms', ts: 20 },
      { id: 'h3', kind: 'shell', target: 'bastion.catio.io', text: 'docker images', when: 'now', dur: '0ms', ts: 10 },
    ]))
    wrap(<TerminalPane conn={DATA.byId['h-bastion']} sessionId="sess-1" active />)
    await waitFor(() => expect(h.dataCb.fn).not.toBeNull())
    await waitFor(() => expect(h.termEventCb.fn).not.toBeNull())

    act(() => { h.termEventCb.fn?.({ inputStart: true }) })
    // 屏幕缓冲只回显到 `docker `(cursorX=7),但用户已敲下 `p` → optimistic 累积为 `docker p`。
    h.bufferText = 'docker '
    h.cursorX = 7
    act(() => { h.dataCb.fn?.('docker ') })
    await waitFor(() => expect(document.querySelector('[title="docker ps"]')).not.toBeNull())
    act(() => { h.dataCb.fn?.('p') }) // 屏幕未更新,仅 optimistic 推进到 `docker p`
    await act(async () => { await new Promise<void>(r => setTimeout(r, 60)) })

    // 用 optimistic `docker p` 过滤:只保留 docker ps,logs/images 不应出现。
    expect(document.querySelector('[title="docker ps"]')).not.toBeNull()
    expect(document.querySelector('[title="docker logs -f api"]')).toBeNull()
    expect(document.querySelector('[title="docker images"]')).toBeNull()
  })

  it('backspace then space does not drift the input (no double-space / stale candidates)', async () => {
    localStorage.setItem('catio-history', JSON.stringify([
      { id: 'h1', kind: 'shell', target: 'bastion.catio.io', text: 'docker ps', when: 'now', dur: '0ms', ts: 30 },
      { id: 'h2', kind: 'shell', target: 'bastion.catio.io', text: 'docker images', when: 'now', dur: '0ms', ts: 20 },
    ]))
    wrap(<TerminalPane conn={DATA.byId['h-bastion']} sessionId="sess-1" active />)
    await waitFor(() => expect(h.dataCb.fn).not.toBeNull())
    await waitFor(() => expect(h.termEventCb.fn).not.toBeNull())

    act(() => { h.termEventCb.fn?.({ inputStart: true }) })
    h.bufferText = 'docker '; h.cursorX = 7
    act(() => { h.dataCb.fn?.('docker ') })
    await waitFor(() => expect(document.querySelector('[title="docker ps"]')).not.toBeNull())

    // 退格:optimistic 退回 `docker`,但屏幕回显滞后仍停在 `docker `(7 列)。
    act(() => { h.dataCb.fn?.('\x7f') })
    await act(async () => { await new Promise<void>(r => setTimeout(r, 60)) })
    // 再空格:若发生漂移,optimistic 会变成 `docker  `(两空格)→ 无候选。
    act(() => { h.dataCb.fn?.(' ') })
    await act(async () => { await new Promise<void>(r => setTimeout(r, 60)) })

    // 输入应回到单空格 `docker `,候选恢复(ps 与 images 都在),而非空/漂移。
    expect(document.querySelector('[title="docker ps"]')).not.toBeNull()
    expect(document.querySelector('[title="docker images"]')).not.toBeNull()
  })

  it('adopts the screen text on history recall when the optimistic model is empty', async () => {
    localStorage.setItem('catio-history', JSON.stringify([
      { id: 'h1', kind: 'shell', target: 'bastion.catio.io', text: 'kubectl get pods -A', when: 'now', dur: '0ms', ts: 10 },
    ]))
    wrap(<TerminalPane conn={DATA.byId['h-bastion']} sessionId="sess-1" active />)
    await waitFor(() => expect(h.dataCb.fn).not.toBeNull())
    await waitFor(() => expect(h.termEventCb.fn).not.toBeNull())

    act(() => { h.termEventCb.fn?.({ inputStart: true }) })
    // ↑ 调回历史:PTY 整行回填 `kubectl get pods`,但 Up 的转义序列被 applyInputDelta 忽略
    // → optimistic 仍为空。屏幕才是唯一真相,应据此匹配。
    h.bufferText = 'kubectl get pods'; h.cursorX = 16
    act(() => { h.dataCb.fn?.('\x1b[A') })
    await act(async () => { await new Promise<void>(r => setTimeout(r, 60)) })

    expect(document.querySelector('[title="kubectl get pods -A"]')).not.toBeNull()
  })

  it('accepting a substring match rewrites the whole line (backspaces + full command)', async () => {
    localStorage.setItem('catio-history', JSON.stringify([{
      id: 'h1', kind: 'shell', target: 'bastion.catio.io', text: 'docker ps', when: 'now', dur: '0ms', ts: 10,
    }]))
    wrap(<TerminalPane conn={DATA.byId['h-bastion']} sessionId="sess-1" active />)
    await waitFor(() => expect(h.dataCb.fn).not.toBeNull())
    await waitFor(() => expect(h.termEventCb.fn).not.toBeNull())
    await waitFor(() => expect(h.keyHandler.fn).not.toBeNull())

    act(() => { h.termEventCb.fn?.({ inputStart: true }) })
    // 输入 `ps`——它是 `docker ps` 的子串命中(非前缀)。
    h.bufferText = 'ps'; h.cursorX = 2
    act(() => { h.dataCb.fn?.('ps') })
    await waitFor(() => expect(document.querySelector('[title="docker ps"]')).not.toBeNull())
    termWrite.mockClear()

    const ev = new KeyboardEvent('keydown', { key: 'ArrowRight', bubbles: true, cancelable: true })
    act(() => { h.keyHandler.fn!(ev) })

    // 互不为前缀:退格清空当前 `ps`(2 次),再写入完整 `docker ps`。
    expect(termWrite).toHaveBeenCalledWith('sess-1', 'chan-1', btoa('\x7f\x7f'))
    expect(termWrite).toHaveBeenCalledWith('sess-1', 'chan-1', btoa('docker ps'))
  })

  it('Esc suppresses the dropdown until the input text changes', async () => {
    localStorage.setItem('catio-history', JSON.stringify([{
      id: 'h1', kind: 'shell', target: 'bastion.catio.io', text: 'docker ps', when: 'now', dur: '0ms', ts: 10,
    }]))
    wrap(<TerminalPane conn={DATA.byId['h-bastion']} sessionId="sess-1" active />)
    await waitFor(() => expect(h.dataCb.fn).not.toBeNull())
    await waitFor(() => expect(h.termEventCb.fn).not.toBeNull())
    await waitFor(() => expect(h.keyHandler.fn).not.toBeNull())

    act(() => { h.termEventCb.fn?.({ inputStart: true }) })
    h.bufferText = 'docker'; h.cursorX = 6
    act(() => { h.dataCb.fn?.('docker') })
    await waitFor(() => expect(document.querySelector('[title="docker ps"]')).not.toBeNull())

    // Esc:隐藏候选并抑制当前输入。
    const esc = new KeyboardEvent('keydown', { key: 'Escape', bubbles: true, cancelable: true })
    act(() => { h.keyHandler.fn!(esc) })
    expect(document.querySelector('[title="docker ps"]')).toBeNull()

    // 输入未变(再次刷新)仍抑制。
    await act(async () => { await new Promise<void>(r => setTimeout(r, 60)) })
    expect(document.querySelector('[title="docker ps"]')).toBeNull()
  })

  it('execStart clears the suggestion dropdown', async () => {
    localStorage.setItem('catio-history', JSON.stringify([{
      id: 'h1', kind: 'shell', target: 'bastion.catio.io', text: 'docker ps', when: 'now', dur: '0ms', ts: 10,
    }]))
    wrap(<TerminalPane conn={DATA.byId['h-bastion']} sessionId="sess-1" active />)
    await waitFor(() => expect(h.dataCb.fn).not.toBeNull())
    await waitFor(() => expect(h.termEventCb.fn).not.toBeNull())

    act(() => { h.termEventCb.fn?.({ inputStart: true }) })
    h.bufferText = 'docker'; h.cursorX = 6
    act(() => { h.dataCb.fn?.('docker') })
    await waitFor(() => expect(document.querySelector('[title="docker ps"]')).not.toBeNull())

    // 命令提交执行 → 清标记 + 隐藏候选。
    act(() => { h.termEventCb.fn?.({ execStart: true }) })
    expect(document.querySelector('[title="docker ps"]')).toBeNull()
  })

  it('does not duplicate the last typed character when accepting a stale history suggestion', async () => {
    localStorage.setItem('catio-history', JSON.stringify([{
      id: 'hist-1',
      kind: 'shell',
      target: 'bastion.catio.io',
      text: 'docker ps',
      when: 'now',
      dur: '0ms',
      ts: 10,
    }]))
    wrap(<TerminalPane conn={DATA.byId['h-bastion']} sessionId="sess-1" active />)
    await waitFor(() => expect(h.dataCb.fn).not.toBeNull())
    await waitFor(() => expect(h.termEventCb.fn).not.toBeNull())
    await waitFor(() => expect(h.keyHandler.fn).not.toBeNull())

    act(() => { h.termEventCb.fn?.({ inputStart: true }) })
    h.bufferText = 'docke'
    h.cursorX = 5
    act(() => { h.dataCb.fn?.('docke') })
    await waitFor(() => expect(document.querySelector('[title="docker ps"]')).not.toBeNull())
    termWrite.mockClear()

    act(() => { h.dataCb.fn?.('r') })
    const ev = new KeyboardEvent('keydown', { key: 'ArrowRight', bubbles: true, cancelable: true })
    let shouldProcess = true
    act(() => { shouldProcess = h.keyHandler.fn!(ev) })

    expect(shouldProcess).toBe(false)
    expect(termWrite).toHaveBeenCalledWith('sess-1', 'chan-1', btoa('r'))
    expect(termWrite).toHaveBeenCalledWith('sess-1', 'chan-1', btoa(' ps'))
    expect(termWrite).not.toHaveBeenCalledWith('sess-1', 'chan-1', btoa('r ps'))
  })

  it('completes on ArrowRight by writing the tail when input is a strict prefix', async () => {
    localStorage.setItem('catio-history', JSON.stringify([{
      id: 'hist-1',
      kind: 'shell',
      target: 'bastion.catio.io',
      text: 'docker save -o out.tar img',
      when: 'now',
      dur: '0ms',
      ts: 10,
    }]))
    wrap(<TerminalPane conn={DATA.byId['h-bastion']} sessionId="sess-1" active />)
    await waitFor(() => expect(h.dataCb.fn).not.toBeNull())
    await waitFor(() => expect(h.termEventCb.fn).not.toBeNull())
    await waitFor(() => expect(h.keyHandler.fn).not.toBeNull())

    act(() => { h.termEventCb.fn?.({ inputStart: true }) })
    h.bufferText = 'docker s'
    h.cursorX = 8
    act(() => { h.dataCb.fn?.('docker s') })
    await waitFor(() => expect(document.querySelector('[title="docker save -o out.tar img"]')).not.toBeNull())
    termWrite.mockClear()

    const ev = new KeyboardEvent('keydown', { key: 'ArrowRight', bubbles: true, cancelable: true })
    let shouldProcess = true
    act(() => { shouldProcess = h.keyHandler.fn!(ev) })

    expect(shouldProcess).toBe(false)
    // 前缀命中:只补尾部差额,把命令行补成完整命令。
    expect(termWrite).toHaveBeenCalledWith('sess-1', 'chan-1', btoa('ave -o out.tar img'))
  })

  it('does not accept a history suggestion on Tab or Enter (only ArrowRight completes)', async () => {
    localStorage.setItem('catio-history', JSON.stringify([{
      id: 'hist-1',
      kind: 'shell',
      target: 'bastion.catio.io',
      text: 'docker ps',
      when: 'now',
      dur: '0ms',
      ts: 10,
    }]))
    wrap(<TerminalPane conn={DATA.byId['h-bastion']} sessionId="sess-1" active />)
    await waitFor(() => expect(h.dataCb.fn).not.toBeNull())
    await waitFor(() => expect(h.termEventCb.fn).not.toBeNull())
    await waitFor(() => expect(h.keyHandler.fn).not.toBeNull())

    act(() => { h.termEventCb.fn?.({ inputStart: true }) })
    h.bufferText = 'docke'
    h.cursorX = 5
    act(() => { h.dataCb.fn?.('docke') })
    await waitFor(() => expect(document.querySelector('[title="docker ps"]')).not.toBeNull())
    termWrite.mockClear()

    // Tab 与 Enter 都不再补全:放行给 PTY(返回 true),且不写入补全差额。
    for (const key of ['Tab', 'Enter']) {
      const ev = new KeyboardEvent('keydown', { key, bubbles: true, cancelable: true })
      let shouldProcess = false
      act(() => { shouldProcess = h.keyHandler.fn!(ev) })
      expect(shouldProcess).toBe(true)
    }
    expect(termWrite).not.toHaveBeenCalledWith('sess-1', 'chan-1', btoa(' ps'))
  })

  it('does not show or accept history suggestions when disabled for the tab', async () => {
    localStorage.setItem('catio-history', JSON.stringify([{
      id: 'hist-1',
      kind: 'shell',
      target: 'bastion.catio.io',
      text: 'docker ps',
      when: 'now',
      dur: '0ms',
      ts: 10,
    }]))
    wrap(<TerminalPane conn={DATA.byId['h-bastion']} sessionId="sess-1" active historySuggestEnabled={false} />)
    await waitFor(() => expect(h.dataCb.fn).not.toBeNull())
    await waitFor(() => expect(h.termEventCb.fn).not.toBeNull())
    await waitFor(() => expect(h.keyHandler.fn).not.toBeNull())

    act(() => { h.termEventCb.fn?.({ inputStart: true }) })
    h.bufferText = 'docke'
    h.cursorX = 5
    act(() => { h.dataCb.fn?.('docke') })
    await act(async () => { await new Promise<void>(r => setTimeout(r, 60)) })
    expect(document.querySelector('[title="docker ps"]')).toBeNull()
    termWrite.mockClear()

    const ev = new KeyboardEvent('keydown', { key: 'Tab', bubbles: true, cancelable: true })
    let shouldProcess = false
    act(() => { shouldProcess = h.keyHandler.fn!(ev) })

    expect(shouldProcess).toBe(true)
    expect(termWrite).not.toHaveBeenCalledWith('sess-1', 'chan-1', btoa('r'))
    expect(termWrite).not.toHaveBeenCalledWith('sess-1', 'chan-1', btoa(' ps'))
  })

  it('copies selected terminal text with a fallback when Clipboard API is unavailable', async () => {
    const previousExec = document.execCommand
    const exec = vi.fn().mockReturnValue(true)
    Object.defineProperty(document, 'execCommand', { value: exec, configurable: true })
    Object.defineProperty(window, 'isSecureContext', { value: false, configurable: true })
    Object.defineProperty(navigator, 'clipboard', { value: undefined, configurable: true })
    h.selectionText = 'docker ps'
    const { container } = wrap(<TerminalPane conn={DATA.byId['h-bastion']} sessionId="sess-1" active />)
    await waitFor(() => expect(h.dataCb.fn).not.toBeNull())

    for (const el of Array.from(container.querySelectorAll('div'))) fireEvent.mouseUp(el)
    const copyLabel = await screen.findByText(/copy|复制/i)
    const copyButton = copyLabel.closest('button')
    expect(copyButton).not.toBeNull()
    fireEvent.click(copyButton!)

    expect(exec).toHaveBeenCalledWith('copy')
    if (previousExec) Object.defineProperty(document, 'execCommand', { value: previousExec, configurable: true })
    else Reflect.deleteProperty(document, 'execCommand')
  })

  it('does not hijack paste events from regular inputs outside the terminal surface', async () => {
    wrap(<TerminalPane conn={DATA.byId['h-bastion']} sessionId="sess-1" active />)
    await waitFor(() => expect(h.dataCb.fn).not.toBeNull())
    termWrite.mockClear()

    const input = document.createElement('input')
    document.body.appendChild(input)
    const ev = pasteEvent('do-not-paste')
    input.dispatchEvent(ev)

    expect(ev.defaultPrevented).toBe(false)
    expect(termWrite).not.toHaveBeenCalled()
    input.remove()
  })

  it('uses the latest active state when deciding which mounted pane may paste', async () => {
    const { rerender } = wrap(<TerminalPane conn={DATA.byId['h-bastion']} sessionId="sess-1" active={false} />)
    await waitFor(() => expect(h.dataCb.fn).not.toBeNull())
    termWrite.mockClear()

    window.dispatchEvent(pasteEvent('hidden'))
    expect(termWrite).not.toHaveBeenCalled()

    rerender(<LanguageProvider><DataProvider><TerminalPane conn={DATA.byId['h-bastion']} sessionId="sess-1" active /></DataProvider></LanguageProvider>)
    window.dispatchEvent(pasteEvent('shown'))

    expect(termWrite).toHaveBeenCalledWith('sess-1', 'chan-1', btoa('shown'))
  })

  it('refits + resizes the live PTY when the pane becomes active (shown after being hidden)', async () => {
    const { rerender } = wrap(<TerminalPane conn={DATA.byId['h-bastion']} sessionId="sess-1" active={false} />)
    // wait for the channel to open so chanIdRef is set
    await waitFor(() => expect(termOpen).toHaveBeenCalled())
    termResize.mockClear()
    // flip to active → the effect fires fit() + termResize() on the next frame
    rerender(<LanguageProvider><DataProvider><TerminalPane conn={DATA.byId['h-bastion']} sessionId="sess-1" active={true} /></DataProvider></LanguageProvider>)
    // requestAnimationFrame is async in jsdom; flush it.
    await act(async () => { await new Promise<void>(r => requestAnimationFrame(() => r())) })
    expect(termResize).toHaveBeenCalledWith('sess-1', 'chan-1', expect.any(Number), expect.any(Number))
  })

  it('does not open a channel in demo mode (no sessionId)', async () => {
    wrap(<TerminalPane conn={DATA.byId['h-bastion']} />)
    // give effects a tick
    await waitFor(() => expect(xtermWrite).toHaveBeenCalled())
    expect(termOpen).not.toHaveBeenCalled()
  })

  it('cycles the toolbar command suggestion icon through live -> onDemand -> off -> live with exact labels', async () => {
    wrap(<SplitTerminal conn={DATA.byId['h-bastion']} sessionId="sess-1" active />)
    await waitFor(() => expect(h.dataCb.fn).not.toBeNull())

    const btn = screen.getByTitle('实时指令提示')
    expect(btn).toHaveAttribute('data-suggest-mode', 'live')
    expect(btn).toHaveAttribute('aria-pressed', 'true')

    fireEvent.click(btn)
    expect(btn).toHaveAttribute('title', '按需指令提示(单击Alt/⌥)')
    expect(btn).toHaveAttribute('data-suggest-mode', 'onDemand')
    expect(btn).toHaveAttribute('aria-pressed', 'mixed')

    fireEvent.click(btn)
    expect(btn).toHaveAttribute('title', '关闭指令提示')
    expect(btn).toHaveAttribute('data-suggest-mode', 'off')
    expect(btn).toHaveAttribute('aria-pressed', 'false')

    fireEvent.click(btn)
    expect(btn).toHaveAttribute('title', '实时指令提示')
    expect(btn).toHaveAttribute('data-suggest-mode', 'live')
    expect(btn).toHaveAttribute('aria-pressed', 'true')
  })

  it('stays quiet while typing in onDemand mode and opens/toggles suggestions on solo Alt/⌥ tap', async () => {
    localStorage.setItem('catio-history', JSON.stringify([
      {
        id: 'hist-1',
        kind: 'shell',
        target: 'bastion.catio.io',
        text: 'docker ps',
        when: 'now',
        dur: '0ms',
        ts: 20,
      },
      {
        id: 'hist-2',
        kind: 'shell',
        target: 'bastion.catio.io',
        text: 'uptime',
        when: 'now',
        dur: '0ms',
        ts: 10,
      },
    ]))
    wrap(<TerminalPane conn={DATA.byId['h-bastion']} sessionId="sess-1" active historySuggestMode="onDemand" />)
    await waitFor(() => expect(h.dataCb.fn).not.toBeNull())
    await waitFor(() => expect(h.termEventCb.fn).not.toBeNull())
    await waitFor(() => expect(h.keyHandler.fn).not.toBeNull())

    // Prompt ready + user types 'docke' -> must remain quiet in onDemand mode.
    act(() => { h.termEventCb.fn?.({ inputStart: true }) })
    h.bufferText = 'docke'
    h.cursorX = 5
    act(() => { h.dataCb.fn?.('docke') })
    await act(async () => { await new Promise<void>(r => setTimeout(r, 60)) })
    expect(document.querySelector('[title="docker ps"]')).toBeNull()

    // Alt+b shortcut must NOT trigger on-demand suggestions.
    act(() => {
      h.keyHandler.fn!(new KeyboardEvent('keydown', { key: 'Alt', altKey: true, bubbles: true, cancelable: true }))
      h.keyHandler.fn!(new KeyboardEvent('keydown', { key: 'b', altKey: true, bubbles: true, cancelable: true }))
      h.keyHandler.fn!(new KeyboardEvent('keyup', { key: 'b', altKey: true, bubbles: true, cancelable: true }))
      h.keyHandler.fn!(new KeyboardEvent('keyup', { key: 'Alt', altKey: false, bubbles: true, cancelable: true }))
    })
    expect(document.querySelector('[title="docker ps"]')).toBeNull()

    // Solo Alt/⌥ tap opens matching candidates immediately.
    let keyUpResult = true
    act(() => {
      h.keyHandler.fn!(new KeyboardEvent('keydown', { key: 'Alt', altKey: true, bubbles: true, cancelable: true }))
      keyUpResult = h.keyHandler.fn!(new KeyboardEvent('keyup', { key: 'Alt', altKey: false, bubbles: true, cancelable: true }))
    })
    expect(keyUpResult).toBe(false)
    await waitFor(() => expect(document.querySelector('[title="docker ps"]')).not.toBeNull())

    // Solo Alt tap while already open toggles suggestions closed.
    act(() => {
      h.keyHandler.fn!(new KeyboardEvent('keydown', { key: 'Alt', altKey: true, bubbles: true, cancelable: true }))
      h.keyHandler.fn!(new KeyboardEvent('keyup', { key: 'Alt', altKey: false, bubbles: true, cancelable: true }))
    })
    expect(document.querySelector('[title="docker ps"]')).toBeNull()

    // Re-open with solo Alt tap, then accept with ArrowRight.
    termWrite.mockClear()
    act(() => {
      h.keyHandler.fn!(new KeyboardEvent('keydown', { key: 'Alt', altKey: true, bubbles: true, cancelable: true }))
      h.keyHandler.fn!(new KeyboardEvent('keyup', { key: 'Alt', altKey: false, bubbles: true, cancelable: true }))
    })
    await waitFor(() => expect(document.querySelector('[title="docker ps"]')).not.toBeNull())
    act(() => {
      h.keyHandler.fn!(new KeyboardEvent('keydown', { key: 'ArrowRight', bubbles: true, cancelable: true }))
    })
    expect(termWrite).toHaveBeenCalledWith('sess-1', 'chan-1', btoa('r ps'))
    expect(document.querySelector('[title="docker ps"]')).toBeNull()

    // At an empty prompt, solo Alt tap shows recent history commands.
    act(() => { h.termEventCb.fn?.({ inputStart: true }) })
    h.bufferText = ''
    h.cursorX = 0
    act(() => {
      h.keyHandler.fn!(new KeyboardEvent('keydown', { key: 'Alt', altKey: true, bubbles: true, cancelable: true }))
      h.keyHandler.fn!(new KeyboardEvent('keyup', { key: 'Alt', altKey: false, bubbles: true, cancelable: true }))
    })
    await waitFor(() => expect(document.querySelector('[title="docker ps"]')).not.toBeNull())
    expect(document.querySelector('[title="uptime"]')).not.toBeNull()
  })
})
