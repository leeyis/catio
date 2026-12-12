import { describe, it, expect, vi, beforeEach, beforeAll } from 'vitest'
import { render, screen, fireEvent, waitFor, within } from '@testing-library/react'
import { LanguageProvider } from '../../state/LanguageContext'
import i18n from '../../i18n'
import { DataGrid } from './DataGrid'
import type { ResultColumn } from '../../services/types'

// Mock the db service so the preview/apply flow is exercised without Tauri.
const previewDml = vi.fn()
const applyEdits = vi.fn()
const queryPage = vi.fn()
const tablePreview = vi.fn()
const tableQuery = vi.fn()
const exportFile = vi.fn()
const exportXlsx = vi.fn()
const readLargeValueChunk = vi.fn()
const downloadLargeValue = vi.fn()
const releaseLargeValue = vi.fn()
const analyzeQueryEditability = vi.fn()
const executeConditionalUpdate = vi.fn()
const columnDistinctValues = vi.fn()
const fetchFkPreview = vi.fn()
vi.mock('../../services/db', () => ({
  previewDml: (...a: unknown[]) => previewDml(...a),
  applyEdits: (...a: unknown[]) => applyEdits(...a),
  queryPage: (...a: unknown[]) => queryPage(...a),
  tablePreview: (...a: unknown[]) => tablePreview(...a),
  tableQuery: (...a: unknown[]) => tableQuery(...a),
  exportFile: (...a: unknown[]) => exportFile(...a),
  exportXlsx: (...a: unknown[]) => exportXlsx(...a),
  readLargeValueChunk: (...a: unknown[]) => readLargeValueChunk(...a),
  downloadLargeValue: (...a: unknown[]) => downloadLargeValue(...a),
  releaseLargeValue: (...a: unknown[]) => releaseLargeValue(...a),
  analyzeQueryEditability: (...a: unknown[]) => analyzeQueryEditability(...a),
  executeConditionalUpdate: (...a: unknown[]) => executeConditionalUpdate(...a),
  columnDistinctValues: (...a: unknown[]) => columnDistinctValues(...a),
  fetchFkPreview: (...a: unknown[]) => fetchFkPreview(...a),
  dbErrMsg: (e: unknown) => (e instanceof Error ? e.message : String(e)),
}))

const dialogSave = vi.fn()
vi.mock('@tauri-apps/plugin-dialog', () => ({ save: (...a: unknown[]) => dialogSave(...a) }))

const wrap = (ui: React.ReactNode) => render(<LanguageProvider>{ui}</LanguageProvider>)

describe('DataGrid generic rows', () => {
  beforeAll(async () => { await i18n.changeLanguage('en'); Object.defineProperty(window, 'isSecureContext', { configurable: true, value: true }) })
  beforeEach(() => {
    localStorage.clear()
    previewDml.mockReset()
    applyEdits.mockReset()
    queryPage.mockReset()
    tablePreview.mockReset()
    tableQuery.mockReset()
    exportFile.mockReset()
    analyzeQueryEditability.mockReset()
    executeConditionalUpdate.mockReset()
    columnDistinctValues.mockReset()
    fetchFkPreview.mockReset()
  })

  it('renders columns and indexed row values', () => {
    const columns: ResultColumn[] = [
      { name: 'id', type: 'int', pk: true },
      { name: 'name', type: 'text' },
    ]
    const rows: unknown[][] = [[1, 'alice'], [2, 'bob']]
    wrap(<DataGrid columns={columns} rows={rows} statusTones={{}} density="comfortable" />)
    expect(screen.getByText('alice')).toBeInTheDocument()
    expect(screen.getByText('bob')).toBeInTheDocument()
    expect(screen.getByText('id')).toBeInTheDocument()
  })

  it('refreshes headers and row values together after a schema change', async () => {
    const initial: ResultColumn[] = [{ name: 'id', type: 'int', pk: true }, { name: 'old_name', type: 'text' }]
    tablePreview.mockResolvedValue({ columns: [{ name: 'note', type: 'text' }, { name: 'id', type: 'int' }, { name: 'payload', type: 'BLOB' }], rows: [['new text', 7, '0x0001']], binaryCells: [[0, 2]] })
    wrap(<DataGrid columns={initial} rows={[[7, 'old text']]} connId="c1" table="t" livePreview />)
    fireEvent.click(screen.getByTitle('Refresh'))
    expect(await screen.findByText('note')).toBeInTheDocument()
    expect(screen.queryByText('old_name')).not.toBeInTheDocument()
    expect(document.querySelector('[data-grid-header]')?.textContent).toMatch(/note.*id.*payload/)
    expect(screen.getAllByText('new text').length).toBeGreaterThan(0)
    expect(screen.getByText('0x0001')).toBeInTheDocument()
    expect(screen.getByText('HEX')).toBeInTheDocument()
  })

  it('uses freshly loaded key metadata and stops trusting a removed primary key', async () => {
    const loadColumnMetadata = vi.fn().mockResolvedValue([])
    const initial: ResultColumn[] = [{ name: 'id', type: 'int', pk: true }, { name: 'name', type: 'text' }]
    tablePreview.mockResolvedValue({ columns: [{ name: 'code', type: 'text' }, { name: 'name', type: 'text' }], rows: [['A', 'after']] })
    wrap(<DataGrid columns={initial} rows={[[7, 'before']]} connId="c1" table="t" livePreview loadColumnMetadata={loadColumnMetadata} />)
    fireEvent.click(screen.getByTitle('Refresh'))
    await screen.findByText('after')
    expect(loadColumnMetadata).toHaveBeenCalledTimes(1)
    expect(screen.getByTitle('Delete row')).toBeDisabled()
    loadColumnMetadata.mockResolvedValue([{ name: 'code', type: 'text', pk: true }])
    fireEvent.click(screen.getByTitle('Refresh'))
    await waitFor(() => expect(screen.getByTitle('Delete row')).toBeEnabled())
  })

  it('keeps refreshed data readable but prevents row edits when key metadata fails', async () => {
    const loadColumnMetadata = vi.fn().mockRejectedValue(new Error('metadata unavailable'))
    tablePreview.mockResolvedValue({ columns: [{ name: 'id', type: 'int' }], rows: [[8]] })
    wrap(<DataGrid columns={[{ name: 'id', type: 'int', pk: true }]} rows={[[7]]} connId="c1" table="t" livePreview loadColumnMetadata={loadColumnMetadata} />)
    fireEvent.click(screen.getByTitle('Refresh'))
    expect(await screen.findByText(/Fresh column key metadata could not be loaded/)).toBeInTheDocument()
    expect(screen.getByTitle('Delete row')).toBeDisabled()
    expect(screen.getAllByText('8').length).toBeGreaterThan(0)
  })

  it('replaces a fetched page schema when the parent supplies a new result', async () => {
    tablePreview.mockResolvedValue({ columns: [{ name: 'temporary', type: 'text' }], rows: [['page']] })
    const ui = wrap(<DataGrid columns={[{ name: 'old', type: 'text' }]} rows={[]} connId="c1" table="t" livePreview />)
    fireEvent.click(screen.getByTitle('Refresh')); await screen.findByText('temporary')
    ui.rerender(<LanguageProvider><DataGrid columns={[{ name: 'fresh', type: 'int' }]} rows={[[999]]} connId="c1" table="t" livePreview /></LanguageProvider>)
    expect(screen.queryByText('temporary')).not.toBeInTheDocument()
    expect(screen.getByText('fresh')).toBeInTheDocument()
    expect(screen.getAllByText('999').length).toBeGreaterThan(0)
  })

  it('renders nested objects/arrays as JSON, not "[object Object]" (MongoDB sub-docs)', () => {
    const columns: ResultColumn[] = [
      { name: '_id', type: 'string', pk: true },
      { name: 'data', type: 'object' },
      { name: 'variables', type: 'array' },
    ]
    const rows: unknown[][] = [['abc', { ip: '127.0.0.1', ok: true }, [{ k: 1 }, { k: 2 }]]]
    wrap(<DataGrid columns={columns} rows={rows} statusTones={{}} density="comfortable" />)
    expect(screen.getByText('{"ip":"127.0.0.1","ok":true}')).toBeInTheDocument()
    expect(screen.getByText('[{"k":1},{"k":2}]')).toBeInTheDocument()
    expect(screen.queryByText('[object Object]')).toBeNull()
  })

  it('Save opens a preview gate showing the DML, then apply commits and clears edits', async () => {
    previewDml.mockResolvedValue('UPDATE orders SET status = $1 WHERE id = $2')
    applyEdits.mockResolvedValue(2)
    const columns: ResultColumn[] = [
      { name: 'id', type: 'int', pk: true },
      { name: 'name', type: 'text' },
    ]
    const rows: unknown[][] = [[1, 'alice'], [2, 'bob']]
    wrap(<DataGrid columns={columns} rows={rows} writable connId="c1" table="orders" />)

    // Edit a real cell (the seeded default edits reference rows absent from this
    // result, so they'd build no requests). Double-click "alice" → type → Enter.
    const cell = screen.getByText('alice')
    fireEvent.doubleClick(cell)
    const input = screen.getByDisplayValue('alice')
    fireEvent.change(input, { target: { value: 'ALICE' } })
    fireEvent.keyDown(input, { key: 'Enter' })

    const saveBtn = screen.getByTitle(/Save edits/i)
    fireEvent.click(saveBtn)

    // preview modal renders the SQL returned by previewDml
    await waitFor(() => expect(previewDml).toHaveBeenCalled())
    expect(await screen.findByText(/Review changes/i)).toBeInTheDocument()
    expect(screen.getByText(/UPDATE orders SET status/i)).toBeInTheDocument()

    // confirm → applyEdits called, modal closes, success message shows
    fireEvent.click(screen.getByText(/^Apply$/i))
    await waitFor(() => expect(applyEdits).toHaveBeenCalled())
  })

  it('surfaces a failed apply in the preview modal instead of failing silently', async () => {
    previewDml.mockResolvedValue('UPDATE orders SET name = $1 WHERE id = $2')
    applyEdits.mockRejectedValue(new Error('permission denied for table orders'))
    const columns: ResultColumn[] = [
      { name: 'id', type: 'int', pk: true },
      { name: 'name', type: 'text' },
    ]
    const rows: unknown[][] = [[1, 'alice'], [2, 'bob']]
    wrap(<DataGrid columns={columns} rows={rows} writable connId="c1" table="orders" />)

    const cell = screen.getByText('alice')
    fireEvent.doubleClick(cell)
    const input = screen.getByDisplayValue('alice')
    fireEvent.change(input, { target: { value: 'ALICE' } })
    fireEvent.keyDown(input, { key: 'Enter' })

    fireEvent.click(screen.getByTitle(/Save edits/i))
    await screen.findByText(/Review changes/i)
    fireEvent.click(screen.getByText(/^Apply$/i))

    // error message rendered; modal stays open (preview SQL still visible)
    expect(await screen.findByText(/permission denied for table orders/i)).toBeInTheDocument()
    expect(screen.getByText(/UPDATE orders SET name/i)).toBeInTheDocument()
  })

  it('read-only engines (writable=false) hide the Save affordance', () => {
    const columns: ResultColumn[] = [{ name: 'id', type: 'int', pk: true }]
    const rows: unknown[][] = [[1], [2]]
    wrap(<DataGrid columns={columns} rows={rows} writable={false} />)
    expect(screen.queryByTitle(/Save edits/i)).not.toBeInTheDocument()
  })

  it('results with no primary key disable editing (no Save)', () => {
    const columns: ResultColumn[] = [{ name: 'name', type: 'text' }]
    const rows: unknown[][] = [['alice'], ['bob']]
    wrap(<DataGrid columns={columns} rows={rows} writable />)
    expect(screen.queryByTitle(/Save edits/i)).not.toBeInTheDocument()
  })

  it('copies the selected cell full text on Ctrl+C', async () => {
    const writeText = vi.fn().mockResolvedValue(undefined)
    Object.assign(navigator, { clipboard: { writeText } })
    const columns: ResultColumn[] = [
      { name: 'id', type: 'int', pk: true },
      { name: 'name', type: 'text' },
    ]
    const rows: unknown[][] = [[1, 'alice'], [2, 'bob']]
    wrap(<DataGrid columns={columns} rows={rows} statusTones={{}} density="comfortable" />)

    // Select the "alice" cell, then dispatch Ctrl+C on the focusable grid container.
    fireEvent.click(screen.getByText('alice'))
    const grid = document.querySelector('.scrollon') as HTMLElement
    expect(grid).toBeTruthy()
    fireEvent.keyDown(grid, { key: 'c', ctrlKey: true })
    await waitFor(() => expect(writeText).toHaveBeenCalledWith('alice'))
  })

  it('drag-resizing a column header updates the grid template width', () => {
    const columns: ResultColumn[] = [
      { name: 'id', type: 'int', pk: true },
      { name: 'name', type: 'text' },
    ]
    const rows: unknown[][] = [[1, 'alice'], [2, 'bob']]
    wrap(<DataGrid columns={columns} rows={rows} statusTones={{}} density="comfortable" />)

    const handle = screen.getAllByTitle(/resize/i)[0] // 'id' 列的拖动手柄
    const header = document.querySelector('[data-grid-header]') as HTMLElement
    const before = header.style.gridTemplateColumns
    fireEvent.mouseDown(handle, { clientX: 200 })
    fireEvent.mouseMove(document, { clientX: 260 })
    fireEvent.mouseUp(document)
    const after = header.style.gridTemplateColumns
    expect(after).not.toBe(before)
    // 'id' default width is 160 → +60px drag = 220px.
    expect(after).toContain('220px')
  })

  it('reuses the default namespace for raw-query pagination', async () => {
    queryPage.mockResolvedValue({ columns: [{ name: 'id', type: 'int' }], rows: [[101]], truncated: false })
    const columns: ResultColumn[] = [{ name: 'id', type: 'int' }]
    wrap(
      <DataGrid
        columns={columns}
        rows={Array.from({ length: 100 }, (_, i) => [i + 1])}
        connId="c1"
        sql="SELECT id FROM orders ORDER BY id"
        defaultNamespace="dwd"
        truncated
      />,
    )
    const buttons = screen.getAllByRole('button')
    fireEvent.click(buttons[buttons.length - 1])
    await waitFor(() => expect(queryPage).toHaveBeenCalledWith(
      'c1',
      'SELECT id FROM orders ORDER BY id',
      100,
      100,
      'dwd',
    ))
  })

  it('comment toggle: hidden when no column has a comment (e.g. ad-hoc SQL results)', () => {
    const columns: ResultColumn[] = [
      { name: 'id', type: 'int', pk: true },
      { name: 'name', type: 'text' },
    ]
    const rows: unknown[][] = [[1, 'alice']]
    wrap(<DataGrid columns={columns} rows={rows} statusTones={{}} density="comfortable" />)
    expect(screen.queryByTitle(/Show comments/i)).toBeNull()
    expect(screen.queryByTitle(/Show column names/i)).toBeNull()
  })

  it('comment toggle: shown when any column has a comment, and flips header text to comments and back', () => {
    const columns: ResultColumn[] = [
      { name: 'id', type: 'int', pk: true, comment: '主键' },
      { name: 'status', type: 'text' }, // no comment → falls back to name in comment mode
    ]
    const rows: unknown[][] = [[1, 'open']]
    wrap(<DataGrid columns={columns} rows={rows} statusTones={{}} density="comfortable" />)

    // default: english names visible, comment not shown as a header
    const header = document.querySelector('[data-grid-header]') as HTMLElement
    expect(header.textContent).toContain('id')
    expect(header.textContent).not.toContain('主键')

    // toggle on → comment mode: 'id' header shows its comment; 'status' (no comment) falls back to name
    fireEvent.click(screen.getByTitle(/Show comments/i))
    const headerOn = document.querySelector('[data-grid-header]') as HTMLElement
    expect(headerOn.textContent).toContain('主键')
    expect(headerOn.textContent).toContain('status')

    // toggle back → english names again
    fireEvent.click(screen.getByTitle(/Show column names/i))
    const headerOff = document.querySelector('[data-grid-header]') as HTMLElement
    expect(headerOff.textContent).toContain('id')
    expect(headerOff.textContent).not.toContain('主键')
  })

  it('comment toggle: long comment is truncated with a title carrying the full text', () => {
    const longComment = '这是一个非常非常非常长的列注释用于验证省略号截断与 title 悬浮显示全文的行为'
    const columns: ResultColumn[] = [
      { name: 'id', type: 'int', pk: true, comment: longComment },
    ]
    const rows: unknown[][] = [[1]]
    wrap(<DataGrid columns={columns} rows={rows} statusTones={{}} density="comfortable" />)
    fireEvent.click(screen.getByTitle(/Show comments/i))
    // the comment-mode header label carries the full comment as a title for hover
    const labelled = screen.getByTitle(longComment)
    expect(labelled).toBeInTheDocument()
    expect(labelled.className).toContain('ell')
  })

  it('row detail: opens a vertical detail modal, renders URL values as links, and prev/next navigate within the page', () => {
    const columns: ResultColumn[] = [
      { name: 'id', type: 'int', pk: true },
      { name: 'site', type: 'text' },
    ]
    const rows: unknown[][] = [[1, 'https://example.com'], [2, 'plain value']]
    wrap(<DataGrid columns={columns} rows={rows} statusTones={{}} density="comfortable" />)
    // 每行行号处都有一个"查看明细"按钮
    const detailBtns = screen.getAllByTitle('View detail')
    expect(detailBtns.length).toBe(2)
    fireEvent.click(detailBtns[0])
    // 弹窗标题携带行号；URL 值渲染为可点击链接
    expect(screen.getByText('Row detail[1]')).toBeInTheDocument()
    const link = screen.getByRole('link', { name: 'https://example.com' })
    expect(link).toHaveAttribute('href', 'https://example.com')
    // 下一条 → 第 2 行，标题变为 [2]，纯文本不是链接
    fireEvent.click(screen.getByTitle('Next'))
    expect(screen.getByText('Row detail[2]')).toBeInTheDocument()
    // 第 2 行没有 URL，明细里不应再出现可点击链接（网格单元格本身不会渲染成链接）
    expect(screen.queryByRole('link')).toBeNull()
  })

  it('keeps a docked record inspector and the selected grid row in sync', () => {
    wrap(<DataGrid columns={[{name:'id',type:'int'},{name:'note',type:'text'}]} rows={[[1,'first-marker'],[2,'second-marker']]} connId="c1" writable={false}/>)
    fireEvent.click(screen.getByTestId('db-record-toggle'))
    expect(screen.getByText('Row detail[1]')).toBeInTheDocument()
    fireEvent.click(screen.getByTitle('Next'))
    expect(screen.getByText('R2 · C1')).toBeInTheDocument()
    fireEvent.click(screen.getAllByText('first-marker')[0])
    expect(screen.getByText('Row detail[1]')).toBeInTheDocument()
    expect(within(screen.getByRole('complementary',{name:'Row detail'})).getByText('first-marker')).toBeInTheDocument()
  })

  it('right-click on a cell opens a context menu with Copy and (when editable) Bulk edit', () => {
    const columns: ResultColumn[] = [
      { name: 'id', type: 'int', pk: true },
      { name: 'name', type: 'text' },
    ]
    const rows: unknown[][] = [[1, 'alice'], [2, 'bob']]
    wrap(<DataGrid columns={columns} rows={rows} writable connId="c1" table="orders" />)
    // 右键 "alice" 单元格 → 上下文菜单出现，含「复制」与「批量编辑」
    fireEvent.contextMenu(screen.getByText('alice'))
    const menu = screen.getByRole('menu')
    expect(menu).toBeInTheDocument()
    expect(within(menu).getByText('Copy')).toBeInTheDocument()
    expect(within(menu).getByText(/Bulk edit/i)).toBeInTheDocument()
  })

  it('Copy from the context menu writes the selected cell text to the clipboard', async () => {
    const writeText = vi.fn().mockResolvedValue(undefined)
    Object.assign(navigator, { clipboard: { writeText } })
    const columns: ResultColumn[] = [
      { name: 'id', type: 'int', pk: true },
      { name: 'name', type: 'text' },
    ]
    const rows: unknown[][] = [[1, 'alice'], [2, 'bob']]
    wrap(<DataGrid columns={columns} rows={rows} writable connId="c1" table="orders" />)
    fireEvent.contextMenu(screen.getByText('bob'))
    fireEvent.click(within(screen.getByRole('menu')).getByText('Copy'))
    await waitFor(() => expect(writeText).toHaveBeenCalledWith('bob'))
  })

  it('shift-clicking row numbers selects a range; Delete rows marks them for deletion', () => {
    const columns: ResultColumn[] = [
      { name: 'id', type: 'int', pk: true },
      { name: 'name', type: 'text' },
    ]
    const rows: unknown[][] = [[1, 'a'], [2, 'b'], [3, 'c']]
    wrap(<DataGrid columns={columns} rows={rows} writable connId="c1" table="orders" />)
    // 行号单元格带 data-row-select 钩子；点首行再 shift+点末行 → 选中 3 行
    const rowSel = document.querySelectorAll('[data-row-select]')
    expect(rowSel.length).toBe(3)
    fireEvent.click(rowSel[0])
    fireEvent.click(rowSel[2], { shiftKey: true })
    // 右键任一选中行 → 菜单「删除选中行」对 3 行生效（删除计数圆点 tooltip 显示 3）
    fireEvent.contextMenu(rowSel[1])
    fireEvent.click(within(screen.getByRole('menu')).getByText(/Delete .*rows?/i))
    expect(screen.getByTitle('3 deleted')).toBeInTheDocument()
  })

  it('row-number "View detail" button does not cover the whole row-number cell (must be icon-sized)', () => {
    const columns: ResultColumn[] = [
      { name: 'id', type: 'int', pk: true },
      { name: 'name', type: 'text' },
    ]
    const rows: unknown[][] = [[1, 'a'], [2, 'b']]
    wrap(<DataGrid columns={columns} rows={rows} statusTones={{}} density="comfortable" />)
    const btn = screen.getAllByTitle('View detail')[0] as HTMLElement
    // codex P2-1: 悬浮态 pointer-events:auto 时,inset:0 + 100% 尺寸会铺满行号单元格,
    // 拦截「点行号选行」。修复后按钮应缩到图标尺寸,不再 inset:0/100% 铺满整格。
    expect(btn.style.width).not.toBe('100%')
    expect(btn.style.height).not.toBe('100%')
    expect(btn.style.inset).not.toBe('0px')
    expect(btn.style.inset).not.toBe('0')
  })

  it('multi-cell Copy reflects pending edits, not the original values', async () => {
    const writeText = vi.fn().mockResolvedValue(undefined)
    Object.assign(navigator, { clipboard: { writeText } })
    const columns: ResultColumn[] = [
      { name: 'id', type: 'int', pk: true },
      { name: 'name', type: 'text' },
    ]
    const rows: unknown[][] = [[1, 'a'], [2, 'b']]
    wrap(<DataGrid columns={columns} rows={rows} writable connId="c1" table="orders" />)
    // 先编辑 (row0,name) a→A2(pending edit,未保存)
    fireEvent.doubleClick(screen.getByText('a'))
    const input = screen.getByDisplayValue('a')
    fireEvent.change(input, { target: { value: 'A2' } })
    fireEvent.keyDown(input, { key: 'Enter' })
    // 选中 name 列两行的矩形:点 A2 再 shift+点 b(在网格体内取,避免状态栏回显歧义)
    const grid = document.querySelector('.scrollon') as HTMLElement
    fireEvent.click(within(grid).getByText('A2'))
    fireEvent.click(within(grid).getByText('b'), { shiftKey: true })
    fireEvent.contextMenu(within(grid).getByText('b'))
    fireEvent.click(within(screen.getByRole('menu')).getByText('Copy'))
    // codex P2-2: 复制应反映 pending edit 后的 A2,而非原始值 a
    await waitFor(() => expect(writeText).toHaveBeenCalledWith('A2\nb'))
  })

  it('Copy from a row-header right-click copies the selected rows, not the last single cell', async () => {
    const writeText = vi.fn().mockResolvedValue(undefined)
    Object.assign(navigator, { clipboard: { writeText } })
    const columns: ResultColumn[] = [
      { name: 'id', type: 'int', pk: true },
      { name: 'name', type: 'text' },
    ]
    const rows: unknown[][] = [[1, 'a'], [2, 'b'], [3, 'c']]
    wrap(<DataGrid columns={columns} rows={rows} writable connId="c1" table="orders" />)
    const rowSel = document.querySelectorAll('[data-row-select]')
    // 先单格点一下 (留一个 selCell 残影),再做行多选
    fireEvent.click(screen.getByText('c'))
    fireEvent.click(rowSel[0])
    fireEvent.click(rowSel[1], { shiftKey: true })
    fireEvent.contextMenu(rowSel[0])
    fireEvent.click(within(screen.getByRole('menu')).getByText('Copy'))
    // codex P2-3: 行多选场景复制应拼接选中行 (前两行的整行 TSV),而非残留的单格 'c'
    await waitFor(() => expect(writeText).toHaveBeenCalledWith('1\ta\n2\tb'))
  })

  it('Bulk edit dialog writes the same value into every selected cell as pending edits', () => {
    const columns: ResultColumn[] = [
      { name: 'id', type: 'int', pk: true },
      { name: 'name', type: 'text' },
    ]
    const rows: unknown[][] = [[1, 'a'], [2, 'b'], [3, 'c']]
    wrap(<DataGrid columns={columns} rows={rows} writable connId="c1" table="orders" />)
    // 在 name 列选一个范围：点 (row0,name) 再 shift+点 (row2,name)
    fireEvent.click(screen.getByText('a'))
    fireEvent.click(screen.getByText('c'), { shiftKey: true })
    fireEvent.contextMenu(screen.getByText('b'))
    fireEvent.click(within(screen.getByRole('menu')).getByText(/Bulk edit/i))
    const input = screen.getByPlaceholderText(/value/i)
    fireEvent.change(input, { target: { value: 'ZZZ' } })
    fireEvent.click(screen.getByText(/^Apply$/i))
    // 三行 name 单元格都变为 ZZZ（在网格体内计数，状态栏的选中格回显不计入）
    const grid = document.querySelector('.scrollon') as HTMLElement
    expect(within(grid).getAllByText('ZZZ').length).toBe(3)
    expect(screen.getByTitle('3 edited')).toBeInTheDocument()
  })

  it('range Copy skips a hidden column sitting between two visible columns', async () => {
    const writeText = vi.fn().mockResolvedValue(undefined)
    Object.assign(navigator, { clipboard: { writeText } })
    const columns: ResultColumn[] = [
      { name: 'id', type: 'int', pk: true },
      { name: 'name', type: 'text' },
      { name: 'email', type: 'text' },
    ]
    const rows: unknown[][] = [[10, 'alice', 'a@x.io'], [20, 'bob', 'b@x.io']]
    wrap(<DataGrid columns={columns} rows={rows} writable connId="c1" table="orders" />)
    // 隐藏中间的 name 列:点眼睛图标 → 点 name 复选项
    fireEvent.click(screen.getByTitle('Column visibility'))
    fireEvent.click(within(screen.getByRole('menuitemcheckbox', { name: /name/i })).getByText('name'))
    fireEvent.click(screen.getByTitle('Column visibility')) // 关闭菜单
    // 在网格体内做矩形选择:点 id 单元格 '10' → shift+点 email 单元格 'a@x.io'
    const grid = document.querySelector('.scrollon') as HTMLElement
    fireEvent.click(within(grid).getByText('10'))
    fireEvent.click(within(grid).getByText('a@x.io'), { shiftKey: true })
    fireEvent.contextMenu(within(grid).getByText('a@x.io'))
    fireEvent.click(within(screen.getByRole('menu')).getByText('Copy'))
    // 隐藏的 name 列('alice')不应混入复制内容 —— 只拼接可见的 id + email
    await waitFor(() => expect(writeText).toHaveBeenCalledWith('10\ta@x.io'))
  })

  it('Bulk edit skips a hidden column sitting between two visible columns', () => {
    const columns: ResultColumn[] = [
      { name: 'id', type: 'int', pk: true },
      { name: 'name', type: 'text' },
      { name: 'email', type: 'text' },
    ]
    const rows: unknown[][] = [[10, 'alice', 'a@x.io'], [20, 'bob', 'b@x.io']]
    wrap(<DataGrid columns={columns} rows={rows} writable connId="c1" table="orders" />)
    // 隐藏中间的 name 列
    fireEvent.click(screen.getByTitle('Column visibility'))
    fireEvent.click(within(screen.getByRole('menuitemcheckbox', { name: /name/i })).getByText('name'))
    fireEvent.click(screen.getByTitle('Column visibility'))
    // 选中跨越隐藏列的矩形:row0 的 id → row0 的 email
    const grid = document.querySelector('.scrollon') as HTMLElement
    fireEvent.click(within(grid).getByText('10'))
    fireEvent.click(within(grid).getByText('a@x.io'), { shiftKey: true })
    fireEvent.contextMenu(within(grid).getByText('a@x.io'))
    fireEvent.click(within(screen.getByRole('menu')).getByText(/Bulk edit/i))
    const input = screen.getByPlaceholderText(/value/i)
    fireEvent.change(input, { target: { value: 'ZZZ' } })
    fireEvent.click(screen.getByText(/^Apply$/i))
    // 重新显示全部列,核对隐藏的 name 列('alice')未被批量编辑波及。
    fireEvent.click(screen.getByTitle('Column visibility'))
    fireEvent.click(screen.getByText('Show all columns'))
    const body = document.querySelector('.scrollon') as HTMLElement
    // 可见的 id + email 被改为 ZZZ(2 处);隐藏期间被跨越的 name 仍是 'alice'。
    expect(within(body).getAllByText('ZZZ').length).toBe(2)
    expect(within(body).getByText('alice')).toBeInTheDocument()
  })

  it('column filter builder filters the grid by a structured rule', () => {
    const columns: ResultColumn[] = [
      { name: 'id', type: 'int', pk: true },
      { name: 'name', type: 'text' },
    ]
    const rows: unknown[][] = [[1, 'alice'], [2, 'bob'], [3, 'carol']]
    wrap(<DataGrid columns={columns} rows={rows} statusTones={{}} density="comfortable" />)
    // 打开筛选 → 添加一条规则 → name equals bob
    fireEvent.click(screen.getByTitle('Filter'))
    fireEvent.click(screen.getByText('Add condition'))
    fireEvent.change(screen.getByLabelText('filter-column'), { target: { value: 'name' } })
    fireEvent.change(screen.getByLabelText('filter-mode'), { target: { value: 'equals' } })
    fireEvent.change(screen.getByLabelText('filter-value'), { target: { value: 'bob' } })
    const grid = document.querySelector('.scrollon') as HTMLElement
    expect(within(grid).getByText('bob')).toBeInTheDocument()
    expect(within(grid).queryByText('alice')).toBeNull()
    expect(within(grid).queryByText('carol')).toBeNull()
  })

  it('is-null filter hides the value input and keeps null rows', () => {
    const columns: ResultColumn[] = [
      { name: 'id', type: 'int', pk: true },
      { name: 'note', type: 'text' },
    ]
    const rows: unknown[][] = [[1, 'x'], [2, null], [3, 'y']]
    wrap(<DataGrid columns={columns} rows={rows} statusTones={{}} density="comfortable" />)
    fireEvent.click(screen.getByTitle('Filter'))
    fireEvent.click(screen.getByText('Add condition'))
    fireEvent.change(screen.getByLabelText('filter-column'), { target: { value: 'note' } })
    fireEvent.change(screen.getByLabelText('filter-mode'), { target: { value: 'is-null' } })
    // is-null 不需要值输入框
    expect(screen.queryByLabelText('filter-value')).toBeNull()
    const grid = document.querySelector('.scrollon') as HTMLElement
    expect(within(grid).queryByText('x')).toBeNull()
    expect(within(grid).queryByText('y')).toBeNull()
    // null 行(id=2)仍在
    expect(within(grid).getByText('2')).toBeInTheDocument()
  })

  it('Export → SQL writes batched INSERT statements for the displayed rows', async () => {
    // T13: SQL 导出选项 —— 把当前显示行渲染成 INSERT 语句,经 exportFile 落盘。
    Object.defineProperty(window, '__TAURI_INTERNALS__', { value: {}, configurable: true })
    dialogSave.mockReset()
    dialogSave.mockResolvedValue('/tmp/export.sql')
    const columns: ResultColumn[] = [
      { name: 'id', type: 'int', pk: true },
      { name: 'name', type: 'text' },
    ]
    const rows: unknown[][] = [[1, 'alice'], [2, "O'Hara"]]
    wrap(<DataGrid columns={columns} rows={rows} connId="c1" table="orders" engine="postgres" />)

    // 打开导出菜单 → 出现 SQL 选项
    fireEvent.click(screen.getByText('Export'))
    const sqlBtn = screen.getByText('SQL')
    expect(sqlBtn).toBeInTheDocument()
    fireEvent.click(sqlBtn)

    await waitFor(() => expect(exportFile).toHaveBeenCalledTimes(1))
    const [path, contents] = exportFile.mock.calls[0] as [string, string]
    expect(path).toBe('/tmp/export.sql')
    expect(contents).toContain('INSERT INTO "orders" ("id", "name") VALUES (1, \'alice\');')
    // 单引号转义为加倍单引号(对齐 dml.rs)
    expect(contents).toContain("(2, 'O''Hara')")
    delete (window as unknown as Record<string, unknown>).__TAURI_INTERNALS__
  })

  it('S2: Markdown 导出 —— 当前显示行渲染成管道表格,经 exportFile 落盘', async () => {
    Object.defineProperty(window, '__TAURI_INTERNALS__', { value: {}, configurable: true })
    dialogSave.mockReset()
    dialogSave.mockResolvedValue('/tmp/export.md')
    exportFile.mockReset()
    const columns: ResultColumn[] = [
      { name: 'id', type: 'int', pk: true },
      { name: 'name', type: 'text' },
    ]
    const rows: unknown[][] = [[1, 'a|b'], [2, 'x']]
    wrap(<DataGrid columns={columns} rows={rows} connId="c1" table="orders" engine="postgres" />)

    fireEvent.click(screen.getByText('Export'))
    const mdBtn = screen.getByText('Markdown')
    expect(mdBtn).toBeInTheDocument()
    fireEvent.click(mdBtn)

    await waitFor(() => expect(exportFile).toHaveBeenCalledTimes(1))
    const [path, contents] = exportFile.mock.calls[0] as [string, string]
    expect(path).toBe('/tmp/export.md')
    expect(contents).toContain('| id  | name')
    expect(contents).toContain('| --- |')
    // 管道符转义为 \|
    expect(contents).toContain('a\\|b')
    delete (window as unknown as Record<string, unknown>).__TAURI_INTERNALS__
  })

  it('S2: Excel 导出 —— 二进制走后端 exportXlsx(列/行/sheetName/path)而非 exportFile', async () => {
    Object.defineProperty(window, '__TAURI_INTERNALS__', { value: {}, configurable: true })
    dialogSave.mockReset()
    dialogSave.mockResolvedValue('/tmp/export.xlsx')
    exportFile.mockReset()
    exportXlsx.mockReset()
    const columns: ResultColumn[] = [
      { name: 'id', type: 'int', pk: true },
      { name: 'name', type: 'text' },
    ]
    const rows: unknown[][] = [[1, 'alice'], [2, 'bob']]
    wrap(<DataGrid columns={columns} rows={rows} connId="c1" table="orders" engine="postgres" />)

    fireEvent.click(screen.getByText('Export'))
    const xlsxBtn = screen.getByText('Excel')
    expect(xlsxBtn).toBeInTheDocument()
    fireEvent.click(xlsxBtn)

    await waitFor(() => expect(exportXlsx).toHaveBeenCalledTimes(1))
    expect(exportFile).not.toHaveBeenCalled()
    const [arg] = exportXlsx.mock.calls[0] as [{ columns: string[]; rows: unknown[][]; sheetName?: string; path: string }]
    expect(arg.path).toBe('/tmp/export.xlsx')
    expect(arg.columns).toEqual(['id', 'name'])
    expect(arg.rows).toEqual([[1, 'alice'], [2, 'bob']])
    expect(arg.sheetName).toBe('orders')
    delete (window as unknown as Record<string, unknown>).__TAURI_INTERNALS__
  })

  it('列显隐:勾选切换可隐藏单列,头部不再渲染该列名', () => {
    const columns: ResultColumn[] = [
      { name: 'id', type: 'int', pk: true },
      { name: 'name', type: 'text' },
      { name: 'note', type: 'text' },
    ]
    const rows: unknown[][] = [[1, 'alice', 'x'], [2, 'bob', 'y']]
    wrap(<DataGrid columns={columns} rows={rows} statusTones={{}} density="comfortable" />)

    const header = document.querySelector('[data-grid-header]') as HTMLElement
    expect(within(header).getByText('note')).toBeInTheDocument()

    // 打开列显隐菜单 → 在菜单内点击 note 隐藏它
    fireEvent.click(screen.getByTitle('Column visibility'))
    const menuNote = screen.getAllByText('note').find(el => el.closest('[role="menuitemcheckbox"]'))!
    fireEvent.click(menuNote)

    // 头部不再有 note 列(其余列仍在)
    expect(within(header).queryByText('note')).toBeNull()
    expect(within(header).getByText('name')).toBeInTheDocument()
  })

  it('列显隐:一键隐藏空列只隐藏整列为 NULL 的列', () => {
    const columns: ResultColumn[] = [
      { name: 'id', type: 'int', pk: true },
      { name: 'name', type: 'text' },
      { name: 'empty', type: 'text' },
    ]
    const rows: unknown[][] = [[1, 'alice', null], [2, 'bob', null]]
    wrap(<DataGrid columns={columns} rows={rows} statusTones={{}} density="comfortable" />)

    const header = document.querySelector('[data-grid-header]') as HTMLElement
    expect(within(header).getByText('empty')).toBeInTheDocument()

    fireEvent.click(screen.getByTitle('Column visibility'))
    fireEvent.click(screen.getByText('Hide empty columns'))

    expect(within(header).queryByText('empty')).toBeNull()
    expect(within(header).getByText('name')).toBeInTheDocument()
    expect(within(header).getByText('id')).toBeInTheDocument()
  })

  // ── 服务端 WHERE / ORDER BY ────────────────────────────────────────────────
  describe('服务端 WHERE / ORDER BY', () => {
    const columns: ResultColumn[] = [
      { name: 'id', type: 'int', pk: true },
      { name: 'name', type: 'text' },
    ]
    const rows: unknown[][] = [[1, 'alice'], [2, 'bob']]

    it('livePreview 下显示 WHERE / ORDER BY 输入框', () => {
      wrap(<DataGrid columns={columns} rows={rows} connId="c1" table="orders" schema="public" livePreview />)
      expect(screen.getByPlaceholderText('WHERE')).toBeInTheDocument()
      expect(screen.getByPlaceholderText('ORDER BY')).toBeInTheDocument()
    })

    it('非 livePreview(SQL 结果或 mock)不显示 WHERE / ORDER BY 输入框', () => {
      wrap(<DataGrid columns={columns} rows={rows} statusTones={{}} />)
      expect(screen.queryByPlaceholderText('WHERE')).toBeNull()
      expect(screen.queryByPlaceholderText('ORDER BY')).toBeNull()
    })

    it('WHERE 输入框聚焦不弹候选;输入前缀匹配字段后才弹,点击插入', () => {
      wrap(<DataGrid columns={columns} rows={rows} connId="c1" table="orders" schema="public" livePreview />)
      const where = screen.getByPlaceholderText('WHERE') as HTMLInputElement
      // 聚焦(空输入)不弹候选:关键字 AND 只在候选下拉出现,此时应不存在。
      fireEvent.focus(where)
      expect(screen.queryByText('AND')).toBeNull()
      // 输入前缀 'i' → 匹配列 id → 弹候选,点击插入。
      fireEvent.change(where, { target: { value: 'i' } })
      const idOpt = screen.getAllByText('id').find(el => el.closest('button'))!
      expect(idOpt).toBeTruthy()
      fireEvent.mouseDown(idOpt)
      expect(where.value).toBe('"id"')
    })

    it('非 SQL 引擎(mongodb/redis/es)即使 livePreview 也不显示 WHERE / ORDER BY 输入框', () => {
      // 这类引擎不支持 SQL WHERE/ORDER BY,后端会拒绝;前端按 engine 直接隐藏,避免误导。
      for (const engine of ['mongodb', 'redis', 'elasticsearch']) {
        const { unmount } = wrap(
          <DataGrid columns={columns} rows={rows} connId="c1" table="orders" schema="db" engine={engine} livePreview />,
        )
        expect(screen.queryByPlaceholderText('WHERE')).toBeNull()
        expect(screen.queryByPlaceholderText('ORDER BY')).toBeNull()
        unmount()
      }
    })

    it('提交 WHERE / ORDER BY 经服务端 tableQuery 重查并渲染返回行', async () => {
      tableQuery.mockResolvedValue({
        columns: [{ name: 'id', type: 'int' }, { name: 'name', type: 'text' }],
        rows: [[2, 'bob']],
      })
      wrap(<DataGrid columns={columns} rows={rows} connId="c1" table="orders" schema="public" livePreview />)

      const where = screen.getByPlaceholderText('WHERE')
      fireEvent.change(where, { target: { value: "name = 'bob'" } })
      const order = screen.getByPlaceholderText('ORDER BY')
      fireEvent.change(order, { target: { value: 'id DESC' } })
      // Enter 触发服务端重查(从首页 offset=0 开始)。
      fireEvent.keyDown(where, { key: 'Enter' })

      await waitFor(() => expect(tableQuery).toHaveBeenCalled())
      const call = tableQuery.mock.calls[0]
      // (connId, schema, table, whereClause, orderBy, limit, offset)
      expect(call[0]).toBe('c1')
      expect(call[1]).toBe('public')
      expect(call[2]).toBe('orders')
      expect(call[3]).toBe("name = 'bob'")
      expect(call[4]).toBe('id DESC')
      expect(call[6]).toBe(0)
      // 返回的服务端行替换网格内容
      expect(await screen.findByText('bob')).toBeInTheDocument()
      expect(screen.queryByText('alice')).toBeNull()
    })

    it('补全只改草稿，明确提交完整条件时才发起 tableQuery', async () => {
      tableQuery.mockResolvedValue({columns,rows:[[2,'bob']]})
      wrap(<DataGrid columns={columns} rows={rows} connId="c1" table="orders" schema="public" engine="postgres" livePreview />)
      const where=screen.getByPlaceholderText('WHERE') as HTMLInputElement
      fireEvent.change(where,{target:{value:'name li'}})
      expect(screen.getByRole('option',{name:'LIKE'})).toBeInTheDocument()
      fireEvent.keyDown(where,{key:'Enter'})
      expect(where.value).toBe('name LIKE');expect(tableQuery).not.toHaveBeenCalled()
      fireEvent.change(where,{target:{value:"name LIKE 'b%'"}})
      fireEvent.keyDown(where,{key:'Enter',keyCode:229})
      expect(tableQuery).not.toHaveBeenCalled()
      fireEvent.keyDown(where,{key:'Enter'})
      await waitFor(()=>expect(tableQuery).toHaveBeenCalledTimes(1))
      expect(tableQuery.mock.calls[0].slice(0,5)).toEqual(['c1','public','orders',"name LIKE 'b%'",undefined])
    })

    it('清空 WHERE/ORDER BY 提交回落 tablePreview(无条件全量)', async () => {
      tablePreview.mockResolvedValue({
        columns: [{ name: 'id', type: 'int' }, { name: 'name', type: 'text' }],
        rows: [[1, 'alice'], [2, 'bob']],
      })
      wrap(<DataGrid columns={columns} rows={rows} connId="c1" table="orders" schema="public" livePreview />)
      const where = screen.getByPlaceholderText('WHERE')
      // 提交空 WHERE(无条件):走 tablePreview,不走 tableQuery。
      fireEvent.keyDown(where, { key: 'Enter' })
      await waitFor(() => expect(tablePreview).toHaveBeenCalled())
      expect(tableQuery).not.toHaveBeenCalled()
    })
  })

  describe('virtual scrolling (.gridrow) and monochrome restraint (WU-04)', () => {
    it('virtualizes 10,000 rows with clientHeight=600 keeping mounted [data-testid="grid-row"] > 0 && < 120 and slides on scrollTop', () => {
      const cols: ResultColumn[] = [
        { name: 'id', type: 'int', pk: true },
        { name: 'label', type: 'text' },
      ]
      const bigRows: unknown[][] = Array.from({ length: 10_000 }, (_, i) => [i + 1, `item-${i + 1}`])
      const { container } = wrap(<DataGrid columns={cols} rows={bigRows} density="comfortable" />)

      const scrollEl = container.querySelector('[data-testid="grid-scroll-container"]') as HTMLElement
      expect(scrollEl).toBeTruthy()
      Object.defineProperty(scrollEl, 'clientHeight', { configurable: true, value: 600 })
      Object.defineProperty(scrollEl, 'clientWidth', { configurable: true, value: 900 })
      scrollEl.scrollTop = 0
      fireEvent.scroll(scrollEl)

      const initialRows = container.querySelectorAll('[data-testid="grid-row"]')
      expect(initialRows.length).toBeGreaterThan(0)
      expect(initialRows.length).toBeLessThan(120)
      expect(initialRows[0].classList.contains('gridrow')).toBe(true)
      expect(initialRows[0].getAttribute('data-row-index')).toBe('0')

      // Scroll deep into the 10,000-row table (row ~5000: 5000 * 36px = 180000px)
      scrollEl.scrollTop = 5_000 * 36
      fireEvent.scroll(scrollEl)

      const scrolledRows = container.querySelectorAll('[data-testid="grid-row"]')
      expect(scrolledRows.length).toBeGreaterThan(0)
      expect(scrolledRows.length).toBeLessThan(120)
      const firstMountedIdx = Number(scrolledRows[0].getAttribute('data-row-index'))
      const lastMountedIdx = Number(scrolledRows[scrolledRows.length - 1].getAttribute('data-row-index'))
      expect(firstMountedIdx).toBeGreaterThan(4_900)
      expect(firstMountedIdx).toBeLessThanOrEqual(5_000)
      expect(lastMountedIdx).toBeGreaterThanOrEqual(5_010)
      expect(screen.getByText('item-5001')).toBeInTheDocument()
      expect(screen.queryByText('item-1')).toBeNull()
    })

    it('renders monochrome cells without colored status dots or blue customer_id (§1.1 #3)', () => {
      const cols: ResultColumn[] = [
        { name: 'id', type: 'int', pk: true },
        { name: 'customer_id', type: 'int', fk: true },
        { name: 'status', type: 'text' },
      ]
      const { container } = wrap(
        <DataGrid
          columns={cols}
          rows={[[101, 42, 'paid']]}
          statusTones={{ paid: '#22c55e' }}
          density="comfortable"
        />,
      )
      const row = container.querySelector('[data-testid="grid-row"]') as HTMLElement
      expect(row).toBeTruthy()
      expect(row.querySelector('.dot')).toBeNull()
      const customerSpan = within(row).getByText('42')
      expect(customerSpan.style.color).not.toContain('signal-blue')
    })
  })

  describe('WU-05 DataGrid editing depth enhancements', () => {
    it('supports single-cell revert via hover button, context menu, and Cmd/Ctrl+Z', () => {
      const columns: ResultColumn[] = [
        { name: 'id', type: 'int', pk: true },
        { name: 'name', type: 'text' },
      ]
      const rows: unknown[][] = [[1, 'alice'], [2, 'bob']]
      const { container } = wrap(<DataGrid columns={columns} rows={rows} writable connId="c1" table="users" />)

      // Edit alice -> ALICE
      fireEvent.doubleClick(screen.getByText('alice'))
      const input = screen.getByDisplayValue('alice')
      fireEvent.change(input, { target: { value: 'ALICE' } })
      fireEvent.keyDown(input, { key: 'Enter' })

      const dirtyCell = container.querySelector('.db-grid-cell-edited') as HTMLElement
      expect(dirtyCell).toBeTruthy()
      expect(dirtyCell.querySelector('.cell-revert')).toBeTruthy()
      expect(screen.getByTitle('1 edited')).toBeInTheDocument()

      // Revert via Ctrl+Z on the selected dirty cell
      const grid = container.querySelector('[data-testid="grid-scroll-container"]') as HTMLElement
      fireEvent.keyDown(grid, { key: 'z', ctrlKey: true })
      expect(container.querySelector('.db-grid-cell-edited')).toBeNull()
      expect(screen.getByTitle('0 edited')).toBeInTheDocument()

      // Re-edit bob -> BOB and revert via context menu item
      fireEvent.doubleClick(screen.getByText('bob'))
      const input2 = screen.getByDisplayValue('bob')
      fireEvent.change(input2, { target: { value: 'BOB' } })
      fireEvent.keyDown(input2, { key: 'Enter' })
      expect(screen.getByTitle('1 edited')).toBeInTheDocument()

      fireEvent.contextMenu(within(grid).getByText('BOB'))
      fireEvent.click(within(screen.getByRole('menu')).getByText(/Revert cell edit/i))
      expect(screen.getByTitle('0 edited')).toBeInTheDocument()
      expect(within(grid).getByText('bob')).toBeInTheDocument()
    })

    it('pastes TSV/CSV into pending draft newRows on Cmd+V without directly writing to DB, and Cmd+S opens preview', async () => {
      previewDml.mockResolvedValue('INSERT INTO "users" ("id", "name") VALUES (3, \'carol\')')
      const columns: ResultColumn[] = [
        { name: 'id', type: 'int', pk: true },
        { name: 'name', type: 'text' },
      ]
      const rows: unknown[][] = [[1, 'alice']]
      const { container } = wrap(<DataGrid columns={columns} rows={rows} writable connId="c1" table="users" />)
      const grid = container.querySelector('[data-testid="grid-scroll-container"]') as HTMLElement

      // Select column 0 so pasted 2-column TSV aligns with id, name
      const firstCell = container.querySelector('[data-testid="grid-row"] [data-col-index="0"]') as HTMLElement
      fireEvent.click(firstCell)
      fireEvent.paste(grid, {
        clipboardData: { getData: () => '3\tcarol\n4\tdave' },
      })

      // Never writes directly to DB
      expect(applyEdits).not.toHaveBeenCalled()
      expect(screen.getByTitle('2 new')).toBeInTheDocument()
      expect(within(grid).getByText('carol')).toBeInTheDocument()
      expect(within(grid).getByText('dave')).toBeInTheDocument()

      // Cmd+S / Ctrl+S opens preview modal
      fireEvent.keyDown(grid, { key: 's', ctrlKey: true })
      await waitFor(() => expect(previewDml).toHaveBeenCalledTimes(2))
      expect(await screen.findByText(/Review changes/i)).toBeInTheDocument()
      expect(applyEdits).not.toHaveBeenCalled()
    })

    it('Cmd+F opens floating find & replace bar, highlights matches, and batch-replaces into draft edits', () => {
      const columns: ResultColumn[] = [
        { name: 'id', type: 'int', pk: true },
        { name: 'status', type: 'text' },
        { name: 'note', type: 'text' },
      ]
      const rows: unknown[][] = [
        [1, 'pending', 'pending review'],
        [2, 'paid', 'settled'],
        [3, 'pending', 'pending check'],
      ]
      const { container } = wrap(<DataGrid columns={columns} rows={rows} writable connId="c1" table="orders" />)
      const grid = container.querySelector('[data-testid="grid-scroll-container"]') as HTMLElement

      // Select status column so "column" scope targets status only
      fireEvent.click(within(grid).getAllByText('pending')[0])
      fireEvent.keyDown(grid, { key: 'f', ctrlKey: true })

      const bar = screen.getByTestId('dg-find-bar')
      expect(bar).toBeInTheDocument()

      fireEvent.change(screen.getByTestId('dg-find-input'), { target: { value: 'pending' } })
      expect(screen.getByTestId('dg-find-count')).toHaveTextContent('1 / 4')
      expect(container.querySelectorAll('[data-find-hit="true"]').length).toBe(4)

      // Replace only in current column ("status")
      fireEvent.change(screen.getByTestId('dg-replace-scope'), { target: { value: 'column' } })
      fireEvent.change(screen.getByTestId('dg-replace-input'), { target: { value: 'queued' } })
      fireEvent.click(screen.getByTestId('dg-replace-btn'))

      expect(within(grid).getAllByText('queued').length).toBe(2)
      // note column values remain untouched because scope=column
      expect(within(grid).getByText('pending review')).toBeInTheDocument()
      expect(within(grid).getByText('pending check')).toBeInTheDocument()
      expect(screen.getByTitle('2 edited')).toBeInTheDocument()
    })

    it('opens custom copy extractor modal and copies formatted output via clipboard', async () => {
      const writeText = vi.fn().mockResolvedValue(undefined)
      Object.assign(navigator, { clipboard: { writeText } })
      const columns: ResultColumn[] = [
        { name: 'id', type: 'int', pk: true },
        { name: 'name', type: 'text' },
      ]
      const rows: unknown[][] = [[1, 'alice'], [2, 'bob']]
      wrap(<DataGrid columns={columns} rows={rows} writable connId="c1" table="users" engine="postgres" />)

      fireEvent.contextMenu(screen.getByText('alice'))
      fireEvent.click(within(screen.getByRole('menu')).getByText(/Copy with custom extractor/i))

      const modal = screen.getByTestId('dg-extractor-modal')
      expect(modal).toBeInTheDocument()
      fireEvent.change(screen.getByTestId('dg-extractor-format'), { target: { value: 'custom' } })
      fireEvent.change(screen.getByTestId('dg-extractor-row-template'), { target: { value: '{{id}}={{name}}' } })
      expect(screen.getByTestId('dg-extractor-preview')).toHaveTextContent('1=alice')

      fireEvent.click(screen.getByText(/Copy extracted output/i))
      await waitFor(() => expect(writeText).toHaveBeenCalledWith('1=alice'))
    })

    it('allows switching virtual row ID on PK-less tables between physical locator, verified UNIQUE index, and read-only', async () => {
      previewDml.mockResolvedValue('UPDATE "logs" SET "note" = \'updated\' WHERE "email" = \'a@x.io\'')
      const columns: ResultColumn[] = [
        { name: 'email', type: 'text', nullable: false },
        { name: 'note', type: 'text', nullable: true },
      ]
      const rows: unknown[][] = [['a@x.io', 'old']]
      const tableIndexes = [{ name: 'idx_uniq_email', cols: 'email', unique: true, method: 'btree' }]
      const { container } = wrap(
        <DataGrid
          columns={columns}
          rows={rows}
          writable
          connId="c1"
          table="logs"
          engine="sqlite"
          keyColumn="_rowid_"
          rowKeys={['42']}
          tableIndexes={tableIndexes}
        />,
      )

      const picker = screen.getByTestId('dg-virtual-rowid-select') as HTMLSelectElement
      expect(picker).toBeInTheDocument()
      // Default selects physical _rowid_
      expect(picker.value).toBe('physical:_rowid_')

      // Switch to verified non-null UNIQUE index
      fireEvent.change(picker, { target: { value: 'unique:email' } })
      fireEvent.doubleClick(screen.getByText('old'))
      const input = screen.getByDisplayValue('old')
      fireEvent.change(input, { target: { value: 'updated' } })
      fireEvent.keyDown(input, { key: 'Enter' })
      fireEvent.click(screen.getByTitle(/Save edits/i))

      await waitFor(() => expect(previewDml).toHaveBeenCalledWith(
        'c1',
        expect.objectContaining({
          pk: [['email', 'a@x.io']],
          cells: [['note', 'updated']],
          originalCells: [['note', 'old']],
        }),
      ))

      // Close preview, discard, and switch to read-only ("none") -> editing disabled
      fireEvent.click(screen.getByText(/^Cancel$/i))
      fireEvent.click(screen.getByTitle('Discard changes'))
      fireEvent.change(picker, { target: { value: 'none' } })
      const gridBody = container.querySelector('[data-testid="grid-scroll-container"]') as HTMLElement
      fireEvent.doubleClick(within(gridBody).getByText('old'))
      expect(screen.queryByDisplayValue('old')).toBeNull()
    })

    it('renders dedicated enum and temporal cell editors with --select-arrow compatible styling', () => {
      const columns: ResultColumn[] = [
        { name: 'id', type: 'int', pk: true },
        { name: 'status', type: "enum('open','closed')", nullable: false },
        { name: 'due_date', type: 'date', nullable: true },
      ]
      const rows: unknown[][] = [[1, 'open', '2026-12-12']]
      wrap(<DataGrid columns={columns} rows={rows} writable connId="c1" table="tasks" />)

      // Enum editor opens as <select> using backgroundColor (not background shorthand)
      fireEvent.doubleClick(screen.getByText('open'))
      const enumSel = screen.getByTestId('grid-enum-editor') as HTMLSelectElement
      expect(enumSel).toBeInTheDocument()
      expect(enumSel.style.backgroundColor).toContain('var(--surface-card)')
      fireEvent.change(enumSel, { target: { value: 'closed' } })
      expect(screen.getByTitle('1 edited')).toBeInTheDocument()

      // Temporal editor opens with Now quick-fill button
      fireEvent.doubleClick(screen.getByText('2026-12-12'))
      expect(screen.getByTestId('grid-temporal-editor')).toBeInTheDocument()
      fireEvent.mouseDown(screen.getByTitle(/Fill current date\/time/i))
      expect(screen.queryByTestId('grid-temporal-editor')).toBeNull()
    })

    it('groups JOIN query edits by owning base table and blocks editing computed expression columns', async () => {
      previewDml.mockResolvedValue('UPDATE ...')
      const columns: ResultColumn[] = [
        { name: 'order_id', type: 'int' },
        { name: 'status', type: 'text' },
        { name: 'customer_id', type: 'int' },
        { name: 'customer_name', type: 'text' },
        { name: 'upper_status', type: 'text' },
      ]
      const rows: unknown[][] = [[10, 'pending', 7, 'Alice', 'PENDING']]
      const queryEditability = {
        editable: true,
        isJoin: true,
        tables: [
          { alias: 'o', schema: null, table: 'orders', pkColumns: ['id'], pkResultIndexes: [0], rowIdColumn: null, rowIdResultIndex: null, editable: true, reason: null },
          { alias: 'c', schema: null, table: 'customers', pkColumns: ['id'], pkResultIndexes: [2], rowIdColumn: null, rowIdResultIndex: null, editable: true, reason: null },
        ],
        columns: [
          { resultIndex: 0, outputName: 'order_id', tableAlias: 'o', columnName: 'id', isPk: true, editable: true, reason: null },
          { resultIndex: 1, outputName: 'status', tableAlias: 'o', columnName: 'status', isPk: false, editable: true, reason: null },
          { resultIndex: 2, outputName: 'customer_id', tableAlias: 'c', columnName: 'id', isPk: true, editable: true, reason: null },
          { resultIndex: 3, outputName: 'customer_name', tableAlias: 'c', columnName: 'name', isPk: false, editable: true, reason: null },
          { resultIndex: 4, outputName: 'upper_status', tableAlias: null, columnName: null, isPk: false, editable: false, reason: 'computed expression' },
        ],
        reason: null,
      }

      wrap(
        <DataGrid
          columns={columns}
          rows={rows}
          writable
          connId="c1"
          sql="SELECT o.id AS order_id, o.status, c.id AS customer_id, c.name AS customer_name, UPPER(o.status) AS upper_status FROM orders o JOIN customers c ON o.customer_id = c.id"
          queryEditability={queryEditability}
        />,
      )

      expect(screen.getByTestId('dg-join-editable-badge')).toBeInTheDocument()

      // Computed column cannot be edited
      fireEvent.doubleClick(screen.getByText('PENDING'))
      expect(screen.queryByDisplayValue('PENDING')).toBeNull()

      // Edit column from orders + column from customers on the same row
      fireEvent.doubleClick(screen.getByText('pending'))
      fireEvent.change(screen.getByDisplayValue('pending'), { target: { value: 'paid' } })
      fireEvent.keyDown(screen.getByDisplayValue('paid'), { key: 'Enter' })

      fireEvent.doubleClick(screen.getByText('Alice'))
      fireEvent.change(screen.getByDisplayValue('Alice'), { target: { value: 'Alicia' } })
      fireEvent.keyDown(screen.getByDisplayValue('Alicia'), { key: 'Enter' })

      fireEvent.click(screen.getByTitle(/Save edits/i))
      await waitFor(() => expect(previewDml).toHaveBeenCalledTimes(2))

      const reqs = previewDml.mock.calls.map(c => c[1])
      expect(reqs).toEqual(expect.arrayContaining([
        expect.objectContaining({
          table: 'orders',
          kind: 'update',
          pk: [['id', 10]],
          cells: [['status', 'paid']],
          originalCells: [['status', 'pending']],
        }),
        expect.objectContaining({
          table: 'customers',
          kind: 'update',
          pk: [['id', 7]],
          cells: [['name', 'Alicia']],
          originalCells: [['name', 'Alice']],
        }),
      ]))
    })

    it('runs conditional batch update with dry-run preview before executing', async () => {
      executeConditionalUpdate
        .mockResolvedValueOnce({
          sql: 'UPDATE "orders" SET "status" = \'archived\' WHERE "status" = \'pending\'',
          matchedRows: 12,
          affectedRows: 0,
          dryRun: true,
        })
        .mockResolvedValueOnce({
          sql: 'UPDATE "orders" SET "status" = \'archived\' WHERE "status" = \'pending\'',
          matchedRows: 12,
          affectedRows: 12,
          dryRun: false,
        })
      const columns: ResultColumn[] = [
        { name: 'id', type: 'int', pk: true },
        { name: 'status', type: 'text' },
      ]
      const rows: unknown[][] = [[1, 'pending']]
      wrap(<DataGrid columns={columns} rows={rows} writable connId="c1" table="orders" engine="postgres" livePreview />)

      fireEvent.contextMenu(screen.getByText('pending'))
      fireEvent.click(within(screen.getByRole('menu')).getByText(/Conditional batch update/i))

      expect(screen.getByTestId('dg-cond-update-modal')).toBeInTheDocument()
      fireEvent.change(screen.getByLabelText(/New value/i), { target: { value: 'archived' } })
      fireEvent.click(screen.getByText(/Preview affected rows/i))

      expect(await screen.findByText(/Estimated 12 matching row/i)).toBeInTheDocument()
      expect(executeConditionalUpdate).toHaveBeenCalledWith('c1', expect.objectContaining({ dryRun: true, table: 'orders' }))

      fireEvent.click(screen.getByText(/Execute batch update/i))
      await waitFor(() => expect(executeConditionalUpdate).toHaveBeenCalledWith('c1', expect.objectContaining({ dryRun: false, table: 'orders' })))
    })
  })

  describe('WU-06 DataGrid pro features', () => {
    it('hides metrics pill on single-cell selection, reveals 9 metrics on multi-cell selection, and copies + remembers default metric', async () => {
      const writeText = vi.fn().mockResolvedValue(undefined)
      Object.assign(navigator, { clipboard: { writeText } })
      const columns: ResultColumn[] = [
        { name: 'id', type: 'int', pk: true },
        { name: 'amount', type: 'numeric' },
      ]
      const rows: unknown[][] = [
        [1, 10.5],
        [2, 20.25],
        [3, 30.25],
      ]
      wrap(<DataGrid columns={columns} rows={rows} />)
      const grid = screen.getByTestId('grid-scroll-container')

      // Single-cell selection hides #dg-metrics-pill
      fireEvent.click(within(grid).getByText('10.5'))
      expect(screen.queryByTestId('dg-metrics-pill')).toBeNull()

      // Multi-cell Shift+click shows #dg-metrics-pill with Sum = 61
      fireEvent.click(within(grid).getByText('30.25'), { shiftKey: true })
      const pill = screen.getByTestId('dg-metrics-pill')
      expect(pill).toHaveTextContent('Sum: 61')

      // Expand 9-metric popover & verify all 9 rows exist
      fireEvent.click(pill)
      const pop = screen.getByTestId('pop-metrics')
      for (const k of ['sum', 'average', 'median', 'min', 'max', 'count', 'distinct', 'cells', 'rows']) {
        expect(within(pop).getByTestId(`dg-metric-row-${k}`)).toBeInTheDocument()
      }
      expect(within(pop).getByTestId('dg-metric-row-median')).toHaveTextContent('20.25')

      // Click Median -> copies value and remembers Median as default label
      fireEvent.click(within(pop).getByTestId('dg-metric-row-median'))
      await waitFor(() => expect(writeText).toHaveBeenCalledWith('20.25'))
      expect(screen.getByTestId('dg-metrics-pill')).toHaveTextContent('Median: 20.25')
    })

    it('auto-refreshes on interval and automatically pauses while dirty drafts or active editing exist', async () => {
      vi.useFakeTimers()
      try {
        const columns: ResultColumn[] = [
          { name: 'id', type: 'int', pk: true },
          { name: 'status', type: 'text' },
        ]
        const rows: unknown[][] = [[1, 'paid']]
        tablePreview.mockResolvedValue({ columns, rows, truncated: false })
        wrap(<DataGrid columns={columns} rows={rows} writable connId="c1" table="orders" livePreview />)

        // Enable 5s auto-refresh
        fireEvent.click(screen.getByTestId('dg-autorefresh-btn'))
        fireEvent.click(screen.getByTestId('dg-autorefresh-opt-5'))
        expect(screen.getByTestId('dg-autorefresh-badge')).toHaveTextContent('Auto: 5s')

        // Advance 5s -> triggers refresh once
        await vi.advanceTimersByTimeAsync(5000)
        expect(tablePreview).toHaveBeenCalledTimes(1)

        // Create a dirty cell edit -> auto-refresh pauses and badge shows Paused
        fireEvent.doubleClick(screen.getByText('paid'))
        const inp = screen.getByDisplayValue('paid')
        fireEvent.change(inp, { target: { value: 'shipped' } })
        fireEvent.keyDown(inp, { key: 'Enter' })
        expect(screen.getByTestId('dg-autorefresh-badge')).toHaveTextContent(/Paused/i)

        await vi.advanceTimersByTimeAsync(15000)
        expect(tablePreview).toHaveBeenCalledTimes(1)

        // Discard draft -> auto-refresh resumes cleanly
        fireEvent.click(screen.getByTitle('Discard changes'))
        await vi.advanceTimersByTimeAsync(5000)
        expect(tablePreview).toHaveBeenCalledTimes(2)
      } finally {
        vi.useRealTimers()
      }
    })

    it('FK cell text click selects without jumping, while trailing arrow button opens #pop-fk and navigates on action', async () => {
      fetchFkPreview.mockResolvedValue({
        columns: [
          { name: 'id', type: 'bigint', pk: true },
          { name: 'company', type: 'text' },
          { name: 'tier', type: 'text' },
        ],
        rows: [[42, 'Acme Cloud', 'enterprise']],
      })
      const onNavigate = vi.fn()
      const columns: ResultColumn[] = [
        { name: 'id', type: 'bigint', pk: true },
        { name: 'customer_id', type: 'bigint', fk: true },
      ]
      const rows: unknown[][] = [[1001, 42]]
      wrap(
        <DataGrid
          columns={columns}
          rows={rows}
          connId="c1"
          schema="public"
          table="orders"
          engine="postgres"
          livePreview
          tableFks={[{ col: 'customer_id', ref: 'public.customers.id', onDelete: 'RESTRICT', onUpdate: 'NO ACTION', name: 'fk_orders_customer' }]}
          onNavigateToTable={onNavigate}
        />,
      )

      // Clicking the FK text selects the cell without opening popover or jumping
      const grid = screen.getByTestId('grid-scroll-container')
      fireEvent.click(within(grid).getByText('42'))
      expect(fetchFkPreview).not.toHaveBeenCalled()
      expect(screen.queryByTestId('pop-fk')).toBeNull()
      expect(onNavigate).not.toHaveBeenCalled()

      // Clicking trailing arrow opens #pop-fk and fetches referenced row
      fireEvent.click(screen.getByTestId('fk-jump-0-customer_id'))
      await waitFor(() =>
        expect(fetchFkPreview).toHaveBeenCalledWith('c1', 'public', 'customers', [['id', 42]]),
      )
      const pop = await screen.findByTestId('pop-fk')
      expect(within(pop).getByText('Acme Cloud')).toBeInTheDocument()
      expect(within(pop).getByText('enterprise')).toBeInTheDocument()

      // Clicking Open referenced table invokes callback with target table + predicate
      fireEvent.click(within(pop).getByTestId('fk-open-target-btn'))
      expect(onNavigate).toHaveBeenCalledWith({
        schema: 'public',
        table: 'customers',
        whereClause: '"id" = 42',
      })
    })

    it('synchronizes Filter/Sort bidirectionally with WHERE/ORDER BY and supports Distinct popover + Filter by value + highlights', async () => {
      columnDistinctValues.mockResolvedValue({
        column: 'status',
        items: [
          { value: 'paid', count: 2 },
          { value: null, count: 1 },
        ],
        truncated: false,
        limit: 200,
      })
      tableQuery.mockResolvedValue({
        columns: [
          { name: 'id', type: 'int', pk: true },
          { name: 'status', type: 'text' },
        ],
        rows: [[1, 'paid']],
      })
      const columns: ResultColumn[] = [
        { name: 'id', type: 'int', pk: true },
        { name: 'status', type: 'text' },
      ]
      const rows: unknown[][] = [
        [1, 'paid'],
        [2, 'paid'],
        [3, null],
      ]
      wrap(<DataGrid columns={columns} rows={rows} connId="c1" schema="public" table="orders" engine="postgres" livePreview />)

      // Column header sort -> syncs ORDER BY input (ASC -> DESC -> cleared)
      const orderInput = screen.getByPlaceholderText('ORDER BY') as HTMLInputElement
      const header = document.querySelector('[data-grid-header]') as HTMLElement
      fireEvent.click(within(header).getByText('status'))
      expect(orderInput.value).toBe('"status" ASC')
      fireEvent.click(within(header).getByText('status'))
      expect(orderInput.value).toBe('"status" DESC')
      fireEvent.click(within(header).getByText('status'))
      expect(orderInput.value).toBe('')

      // Distinct value popover loads server distinct values (incl. NULL), applies to WHERE + tableQuery
      fireEvent.click(screen.getByTestId('col-distinct-btn-status'))
      const distinctPop = await screen.findByTestId('dg-distinct-popover')
      expect(columnDistinctValues).toHaveBeenCalledWith('c1', 'public', 'orders', 'status', undefined, 200)
      const paidCheckbox = within(distinctPop).getByLabelText(/paid/i)
      fireEvent.click(paidCheckbox)
      fireEvent.click(within(distinctPop).getByTestId('dg-distinct-apply'))
      const whereInput = screen.getByPlaceholderText('WHERE') as HTMLInputElement
      expect(whereInput.value).toBe(`"status" = 'paid'`)
      await waitFor(() => expect(tableQuery).toHaveBeenCalledWith('c1', 'public', 'orders', `"status" = 'paid'`, undefined, 100, 0))
    })

    it('supports highlight duplicates/NULL, hide identical columns, freeze first column, column layout persistence, and 3-tab drawer', () => {
      const columns: ResultColumn[] = [
        { name: 'id', type: 'int', pk: true },
        { name: 'currency', type: 'text' },
        { name: 'status', type: 'text' },
        { name: 'ts', type: 'bigint' },
        { name: 'note', type: 'text' },
      ]
      const rows: unknown[][] = [
        [1, 'USD', 'paid', 1768465845, null],
        [2, 'USD', 'paid', 1768465845, 'ok'],
      ]
      const first = wrap(<DataGrid columns={columns} rows={rows} connId="c-layout" schema="public" table="orders" />)

      // Context menu -> highlight duplicates & highlight NULLs
      const grid = screen.getByTestId('grid-scroll-container')
      fireEvent.contextMenu(within(grid).getAllByText('paid')[0])
      fireEvent.click(within(screen.getByRole('menu')).getByText(/Highlight duplicate values/i))
      expect(grid.querySelectorAll('[data-dup-hit="true"]').length).toBeGreaterThanOrEqual(2)

      fireEvent.contextMenu(within(grid).getAllByText('paid')[0])
      fireEvent.click(within(screen.getByRole('menu')).getByText(/Highlight NULL values/i))
      expect(grid.querySelectorAll('[data-null-hit="true"]').length).toBe(1)

      // Eye dropdown -> hide identical columns & freeze first column
      fireEvent.click(screen.getByTitle('Column visibility'))
      fireEvent.click(screen.getByTestId('dg-hide-same-cols-btn'))
      const header = document.querySelector('[data-grid-header]') as HTMLElement
      expect(within(header).queryByText('currency')).toBeNull()
      fireEvent.click(screen.getByTestId('dg-freeze-first-btn'))
      expect(header.querySelector('[data-frozen="true"]')).not.toBeNull()

      // Open Column Finder tab in 3-tab drawer, then switch to Record & Hex/JSON tabs
      fireEvent.click(screen.getByTestId('dg-open-col-finder-btn'))
      expect(screen.getByTestId('dg-drawer')).toBeInTheDocument()
      expect(screen.getByTestId('dg-column-finder')).toBeInTheDocument()

      fireEvent.click(screen.getByTestId('dg-drawer-tab-record'))
      expect(screen.getByText('Row detail[1]')).toBeInTheDocument()
      expect(screen.getByTitle('Next')).toBeEnabled()

      fireEvent.click(screen.getByTestId('dg-drawer-tab-inspect'))
      expect(screen.getByTestId('dg-inspect-embedded')).toBeInTheDocument()

      // Status-bar external-link button opens Hex / JSON drawer tab even when closed
      fireEvent.click(within(screen.getByTestId('dg-drawer')).getByLabelText('Close'))
      expect(screen.queryByTestId('dg-drawer')).toBeNull()
      fireEvent.click(screen.getByTestId('dg-status-inspect-btn'))
      expect(screen.getByTestId('dg-inspect-embedded')).toBeInTheDocument()

      // Remount same (connId, schema, table) -> freezeFirst layout restored from localStorage
      first.unmount()
      wrap(<DataGrid columns={columns} rows={rows} connId="c-layout" schema="public" table="orders" />)
      const header2 = document.querySelector('[data-grid-header]') as HTMLElement
      expect(header2.querySelector('[data-frozen="true"]')).not.toBeNull()
    })

    it('keeps column 0 mounted and sticky when horizontally scrolling a >30-column table with freezeFirst enabled (P1-6)', () => {
      const wideCols: ResultColumn[] = Array.from({ length: 32 }, (_, i) => ({
        name: `col_${i}`,
        type: i === 0 ? 'int' : 'text',
        pk: i === 0,
      }))
      const wideRows: unknown[][] = [
        Array.from({ length: 32 }, (_, i) => (i === 0 ? 'PINNED_ROW_0' : `val_${i}`)),
      ]

      wrap(<DataGrid columns={wideCols} rows={wideRows} />)
      fireEvent.click(screen.getByTitle('Column visibility'))
      fireEvent.click(screen.getByTestId('dg-freeze-first-btn'))

      const scroller = screen.getByTestId('grid-scroll-container') as HTMLDivElement
      Object.defineProperty(scroller, 'scrollLeft', { configurable: true, writable: true, value: 3200 })
      fireEvent.scroll(scroller)

      const header = document.querySelector('[data-grid-header]') as HTMLElement
      const frozenHeader = header.querySelector('[data-col-index="0"][data-frozen="true"]') as HTMLElement | null
      expect(frozenHeader).not.toBeNull()
      expect(frozenHeader?.textContent).toContain('col_0')
      expect(frozenHeader?.style.position).toBe('sticky')
      expect(frozenHeader?.style.left).toBe('46px')

      const firstRow = screen.getAllByTestId('grid-row')[0]
      const frozenCell = firstRow.querySelector('[data-col-index="0"][data-frozen="true"]') as HTMLElement | null
      expect(frozenCell).not.toBeNull()
      expect(frozenCell?.textContent).toContain('PINNED_ROW_0')
      expect(frozenCell?.style.position).toBe('sticky')
      expect(frozenCell?.style.left).toBe('46px')

      // Horizontal virtualization must still slice early scrollable columns and mount far-right columns
      expect(header.querySelector('[data-col-index="1"]')).toBeNull()
      expect(header.querySelector('[data-col-index="25"]')).not.toBeNull()
      // Header and body row gridTemplateColumns stay strictly aligned
      expect(firstRow.style.gridTemplateColumns).toBe(header.style.gridTemplateColumns)
    })
  })
})
