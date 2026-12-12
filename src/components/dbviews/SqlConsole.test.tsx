import { EditorState } from '@codemirror/state'
import { sql } from '@codemirror/lang-sql'
import { ensureSyntaxTree } from '@codemirror/language'
import { sqlExecutionTarget } from './sqlExecutionTarget'
import { describe, it, expect, vi, beforeAll, beforeEach } from 'vitest'
import { forwardRef, useImperativeHandle } from 'react'
import { render, screen, fireEvent, within, waitFor } from '@testing-library/react'
import { LanguageProvider } from '../../state/LanguageContext'
import { DataProvider } from '../../state/DataContext'
import i18n from '../../i18n'
import { WriteGuardProvider } from './WriteUnlockModal'
import { setActiveDbConnection, removeActiveDbConnection } from '../../state/dbConnections'
import { SqlConsole } from './SqlConsole'
import { writeHiddenSchemas } from '../../state/schemaFilter'

// CodeMirror 在 jsdom 下难以稳定挂载,且本测试只关心 SqlConsole 自身的分屏/最大化布局,
// 故把 SqlEditor 替换成一个轻量桩件。
// 测试可通过此变量给桩件设定「当前选中文本」,以验证 EXPLAIN 走选中优先逻辑。
let stubSelectedText = ''
beforeEach(()=>{stubSelectedText=''})
vi.mock('./SqlEditor', () => ({
  // 桩件回显 code,使格式化按钮的接线(对编辑器内容做格式化替换)可被断言;
  // 同时暴露 getSelectedText 句柄,模拟用户选中片段的场景。
  SqlEditor: forwardRef<{ getSelectedText: () => string }, { code?: string; onRunSelection?: (sql: string) => void }>((props, ref) => {
    useImperativeHandle(ref, () => ({
      getExecutionTarget:(scope:'current'|'selection'|'all') => {
        if (scope === 'selection' || scope === 'current' && !!stubSelectedText) return stubSelectedText ? {target:{sql:stubSelectedText,from:0,to:stubSelectedText.length,kind:'selection'}} : {target:null,reason:'empty'}
        const state = EditorState.create({doc:props.code??'',extensions:[sql()]})
        // This stub tests console dispatch, not the production parser's short scheduling budget.
        ensureSyntaxTree(state, state.doc.length, 100)
        return sqlExecutionTarget(state, scope)
      },
      getSelectedText: () => stubSelectedText,
      insertAtCursor: (t: string) => t,
    }), [props.code])
    return <>
      <div data-testid="sql-editor-stub">{props.code}</div>
      {props.onRunSelection && (
        <button data-testid="sql-selection-run-stub" onClick={() => {stubSelectedText='select 2';props.onRunSelection?.('select 2')}}>
          run selection
        </button>
      )}
    </>
  }),
}))

// db 服务在非 connId(mock)路径下不会被调用,但 import 时仍需存在。
const runExplainMock = vi.fn(() =>
  Promise.resolve({
    columns: [{ name: 'QUERY PLAN', type: 'json' }],
    rows: [[JSON.stringify([{ Plan: { 'Node Type': 'Seq Scan', 'Relation Name': 'orders' } }])]],
  }),
)
// 可按用例覆盖的 getSchema(用于「库/Schema 下拉联动漏斗筛选」测试)。
type StubNs = { name: string; tables: unknown[]; views: unknown[]; functions: unknown[] }
const getSchemaMock = vi.fn((): Promise<{schemas:StubNs[];defaultNamespace?:string}> => Promise.resolve({ schemas: [] }))

const runQueryMock = vi.fn()
const transferQueryResultMock = vi.fn()
const unlockWritesMock = vi.fn()
const openQuerySessionMock = vi.fn()
const querySessionTransactionMock = vi.fn()
const querySessionStatusMock = vi.fn()
const closeQuerySessionMock = vi.fn()

vi.mock('../../services/db', async original => ({
  ...await original<typeof import('../../services/db')>(),
  runQuery: (...args: unknown[]) => runQueryMock(...(args as [])),
  transferQueryResult: (...args: unknown[]) => transferQueryResultMock(...(args as [])),
  unlockWrites: (...args: unknown[]) => unlockWritesMock(...(args as [])),
  openQuerySession: (...args: unknown[]) => openQuerySessionMock(...(args as [])),
  querySessionTransaction: (...args: unknown[]) => querySessionTransactionMock(...(args as [])),
  querySessionStatus: (...args: unknown[]) => querySessionStatusMock(...(args as [])),
  closeQuerySession: (...args: unknown[]) => closeQuerySessionMock(...(args as [])),
  pingQuerySession: vi.fn(() => Promise.resolve()),
  splitQuery: vi.fn((_id: string, sql: string) => Promise.resolve([sql])),
  cancelQuery: vi.fn(() => Promise.resolve()),
  runExplain: (...args: unknown[]) => runExplainMock(...(args as [])),
  getSchema: (...args: unknown[]) => getSchemaMock(...(args as [])),
  schemaColumns: vi.fn(() => Promise.resolve([])),
  erRelations: vi.fn(() => Promise.resolve([])),
  tablePreview: vi.fn(() => Promise.resolve({ columns: [], rows: [] })),
  dbErrMsg: (e: unknown) => (e instanceof Error ? e.message : typeof e === 'object' && e !== null && 'message' in e ? String((e as { message?: unknown }).message) : String(e)),
}))

const wrap = (ui: React.ReactNode) =>
  render(<LanguageProvider><DataProvider>{ui}</DataProvider></LanguageProvider>)

describe('SqlConsole 选区运行入口', () => {
  beforeAll(async () => { await i18n.changeLanguage('en') })

  it('mock/demo 路径也向编辑器提供选区运行能力', () => {
    wrap(<SqlConsole fresh initialCode="select 1" />)
    fireEvent.click(screen.getByTestId('sql-selection-run-stub'))
    expect(screen.getByText('Stop')).toBeInTheDocument()
  })
})

describe('SqlConsole 分屏与最大化', () => {
  beforeAll(async () => { await i18n.changeLanguage('en') })

  // fresh 未设 → phase 初始为 'done' → 结果区与最大化按钮立即可见(mock 路径)。
  it('有结果区时显示编辑区/结果区最大化按钮与拖动分隔条', () => {
    wrap(<SqlConsole />)
    expect(screen.getByTitle('Maximize editor')).toBeInTheDocument()
    expect(screen.getByTitle('Maximize results')).toBeInTheDocument()
    // 分隔条以 role=separator + 水平朝向呈现。
    expect(screen.getByRole('separator')).toBeInTheDocument()
  })

  it('点击最大化编辑区后:结果区隐藏,按钮变为恢复', () => {
    wrap(<SqlConsole />)
    fireEvent.click(screen.getByTitle('Maximize editor'))
    // maxEditor 态:结果区(及其最大化按钮)隐藏,编辑区按钮变为"恢复"。
    expect(screen.getByTitle('Restore size')).toBeInTheDocument()
    // Keep the result subtree mounted so pagination/selection/record details survive.
    expect(screen.getByTitle('Maximize results')).not.toBeVisible()
    expect(screen.queryByTitle('Maximize editor')).toBeNull()
    // split 专属的分隔条在最大化态下消失。
    expect(screen.queryByRole('separator')).toBeNull()
  })

  it('点击最大化结果区后:结果区按钮变为恢复,分隔条消失', () => {
    wrap(<SqlConsole />)
    fireEvent.click(screen.getByTitle('Maximize results'))
    // 结果区工具条上的按钮变为"恢复";其自身的"最大化结果区"入口消失。
    expect(screen.getByTitle('Restore size')).toBeInTheDocument()
    expect(screen.queryByTitle('Maximize results')).toBeNull()
    // 编辑区工具栏的"最大化编辑区"按钮仍在顶部条上(顶部条始终可见),不受 maxResults 影响。
    expect(screen.getByTitle('Maximize editor')).toBeInTheDocument()
    // split 专属的分隔条消失。
    expect(screen.queryByRole('separator')).toBeNull()
  })

  it('恢复后回到 split,两个最大化按钮与分隔条重新出现', () => {
    wrap(<SqlConsole />)
    fireEvent.click(screen.getByTitle('Maximize editor'))
    fireEvent.click(screen.getByTitle('Restore size'))
    expect(screen.getByTitle('Maximize editor')).toBeInTheDocument()
    expect(screen.getByTitle('Maximize results')).toBeInTheDocument()
    expect(screen.getByRole('separator')).toBeInTheDocument()
  })

  // 父子契约(功能#6):paneMode !== 'split' 时上报 true,回 split 时上报 false。
  it('paneMode 变化时通过 onFullscreenChange 上报最大化态', () => {
    const onFs = vi.fn()
    wrap(<SqlConsole onFullscreenChange={onFs} />)
    // 初始挂载即上报一次(split → false)。
    expect(onFs).toHaveBeenLastCalledWith(false)
    fireEvent.click(screen.getByTitle('Maximize editor'))
    expect(onFs).toHaveBeenLastCalledWith(true)
    fireEvent.click(screen.getByTitle('Restore size'))
    expect(onFs).toHaveBeenLastCalledWith(false)
  })

  // 拖动分隔条:jsdom 下 getBoundingClientRect().height 为 0,拖动会被 total<=0 早退,
  // 故这里只断言分隔条可接收 mousedown 而不抛错(交互的真实换算留给手动/集成验证)。
  it('分隔条 mousedown 不抛错', () => {
    wrap(<SqlConsole />)
    const bar = screen.getByRole('separator')
    expect(() => fireEvent.mouseDown(bar, { clientY: 100 })).not.toThrow()
  })
})

describe('SqlConsole 格式化按钮接线', () => {
  beforeAll(async () => { await i18n.changeLanguage('en') })

  it('点击格式化按钮:按引擎方言重写编辑器内容(关键字大写、多行缩进)', () => {
    wrap(<SqlConsole fresh engine="postgres" initialCode="select a,b from t where x=1" />)
    fireEvent.click(screen.getByTitle('Format'))
    const stub = screen.getByTestId('sql-editor-stub')
    expect(stub.textContent).toContain('SELECT')
    expect(stub.textContent).toContain('FROM')
    expect(stub.textContent).toMatch(/SELECT\n\s+a,/)
  })

  it('无内容时格式化按钮禁用', () => {
    wrap(<SqlConsole fresh engine="postgres" />)
    expect(screen.getByTitle('Format')).toBeDisabled()
  })

  it('非 SQL 引擎(redis)plain 模式下格式化按钮禁用', () => {
    wrap(<SqlConsole fresh engine="redis" initialCode="GET foo" />)
    expect(screen.getByTitle('Format')).toBeDisabled()
  })
})

describe('SqlConsole 执行计划(EXPLAIN)入口', () => {
  beforeAll(async () => { await i18n.changeLanguage('en') })
  beforeEach(() => { runExplainMock.mockClear(); stubSelectedText = '' })

  it('已连接且引擎支持(postgres)时显示「解释」按钮', () => {
    wrap(<SqlConsole connId="c1" engine="postgres" initialCode="select 1" fresh />)
    expect(screen.getByTitle('Show execution plan')).toBeInTheDocument()
  })

  it('引擎不支持(redis)或未连接时不显示「解释」按钮', () => {
    const { rerender } = wrap(<SqlConsole connId="c1" engine="redis" initialCode="GET k" fresh />)
    expect(screen.queryByTitle('Show execution plan')).toBeNull()
    // 未连接(mock 路径)也不显示。
    rerender(<LanguageProvider><DataProvider><SqlConsole engine="postgres" initialCode="select 1" fresh /></DataProvider></LanguageProvider>)
    expect(screen.queryByTitle('Show execution plan')).toBeNull()
  })

  it('无 SQL 时「解释」按钮禁用', () => {
    wrap(<SqlConsole connId="c1" engine="postgres" fresh />)
    expect(screen.getByTitle('Show execution plan')).toBeDisabled()
  })

  it('点击「解释」调用 runExplain 并渲染执行计划查看器', async () => {
    wrap(<SqlConsole connId="c1" engine="postgres" initialCode="select * from orders" fresh />)
    fireEvent.click(screen.getByTitle('Show execution plan'))
    // Metadata has not loaded a namespace: use the connection default, never a demo schema.
    expect(runExplainMock).toHaveBeenCalledWith('c1', 'select * from orders', undefined)
    // 解析后的计划树出现在结果区(节点标题含表名)。
    expect(await screen.findByText('Seq Scan on orders')).toBeInTheDocument()
  })

  it('编辑区有选中片段时「解释」仅对选中的 SQL 取计划(与普通运行选中优先一致)', () => {
    // 多语句编辑区,用户选中其中一条 SELECT —— EXPLAIN 应只对选中文本执行,
    // 而不是对整段 code 运行(否则多语句会拼出非法 EXPLAIN)。
    stubSelectedText = 'select * from orders'
    wrap(<SqlConsole connId="c1" engine="postgres" initialCode="select 1;\nselect * from orders;" fresh />)
    fireEvent.click(screen.getByTitle('Show execution plan'))
    // Metadata has not loaded a namespace: use the connection default, never a demo schema.
    expect(runExplainMock).toHaveBeenCalledWith('c1', 'select * from orders', undefined)
  })
})

describe('SqlConsole 库/Schema 下拉联动漏斗筛选', () => {
  beforeAll(async () => { await i18n.changeLanguage('en') })
  beforeEach(() => {
    localStorage.clear()
    getSchemaMock.mockReset()
  })

  it('prefers the actual user namespace over the first system namespace', async () => {
    getSchemaMock.mockResolvedValue({defaultNamespace:'PUBLIC',schemas:[
      {name:'INFORMATION_SCHEMA',tables:[],views:[],functions:[]},
      {name:'PUBLIC',tables:[],views:[],functions:[]},
    ]})
    wrap(<SqlConsole connId="c1" engine="jdbc" fresh />)
    const select=await screen.findByTestId('sql-default-schema')
    await waitFor(()=>expect(select).toHaveValue('PUBLIC'))
  })

  it('被漏斗隐藏的 schema 不出现在默认库/Schema 下拉中', async () => {
    // 真机反馈:结构面板漏斗筛掉的库,SQL 控制台的「默认库/Schema」下拉也只应保留筛选后的。
    getSchemaMock.mockResolvedValue({
      schemas: [
        { name: 'public', tables: [], views: [], functions: [] },
        { name: 'esales', tables: [], views: [], functions: [] },
        { name: 'eastmoney', tables: [], views: [], functions: [] },
      ],
    })
    // 与 SchemaBrowser 同一 key(conn.id 即 SqlConsole 的 profileId)隐藏 esales。
    writeHiddenSchemas('prof-1', ['esales'])

    wrap(<SqlConsole connId="c1" profileId="prof-1" engine="postgres" fresh />)

    const select = await screen.findByTestId('sql-default-schema')
    await waitFor(() => {
      const values = within(select as HTMLElement).getAllByRole('option').map(o => (o as HTMLOptionElement).value)
      expect(values).toContain('public')
      expect(values).toContain('eastmoney')
      expect(values).not.toContain('esales')
    })
  })
})

describe('SqlConsole 输出栏「传至目标表」(WU-15)', () => {
  beforeAll(async () => { await i18n.changeLanguage('en') })

  beforeEach(() => {
    runQueryMock.mockReset()
    transferQueryResultMock.mockReset()
    getSchemaMock.mockResolvedValue({
      schemas: [{ name: 'public', tables: [{ name: 'existing_summary', kind: 'table' }], views: [], functions: [] }],
    })
    setActiveDbConnection(
      { connId: 'c1', capabilities: { sql: true, schema: true, tables: true, explain: true, transactions: true, cancel: true } } as never,
      { id: 'prof-1', name: 'prod-pg', dbType: 'postgres' },
    )
  })

  it('opens QueryResultTransferModal with prefilled columns from result set and submits transfer', async () => {
    runQueryMock.mockResolvedValue({
      columns: [
        { name: 'customer_id', type: 'int4' },
        { name: 'total_amount', type: 'numeric' },
      ],
      rows: [
        [101, 240.5],
        [102, 88.0],
      ],
      durationMs: 12,
    })
    transferQueryResultMock.mockResolvedValue({
      operationId: 'op-qr-1',
      status: 'done',
      rowsTransferred: 2,
      tableCreated: true,
      targetTable: 'daily_summary',
      durationMs: 15,
    })

    render(
      <LanguageProvider>
        <DataProvider>
          <WriteGuardProvider>
            <SqlConsole connId="c1" profileId="prof-1" engine="postgres" initialCode="SELECT customer_id, total_amount FROM orders" />
          </WriteGuardProvider>
        </DataProvider>
      </LanguageProvider>,
    )

    fireEvent.click(screen.getByTestId('sql-selection-run-stub'))
    const transferBtn = await screen.findByTestId('sql-transfer-result-btn')
    fireEvent.click(transferBtn)

    const modal = await screen.findByTestId('query-result-transfer-modal')
    expect(modal).toBeInTheDocument()
    const colsTable = within(modal).getByTestId('qr-columns-table')
    expect(within(colsTable).getByDisplayValue('customer_id')).toBeInTheDocument()
    expect(within(colsTable).getByDisplayValue('total_amount')).toBeInTheDocument()

    fireEvent.change(within(modal).getByTestId('qr-target-table-input'), { target: { value: 'daily_summary' } })
    fireEvent.click(within(modal).getByTestId('qr-execute-btn'))

    await waitFor(() => expect(transferQueryResultMock).toHaveBeenCalledTimes(1))
    const reqArg = transferQueryResultMock.mock.calls[0][0]
    expect(reqArg.targetConnId).toBe('c1')
    expect(reqArg.targetTable).toBe('daily_summary')
    expect(reqArg.columns).toHaveLength(2)
    expect(reqArg.rows).toHaveLength(2)
    removeActiveDbConnection('c1')
  })
})

describe('SqlConsole useWriteGuard 接线 (P1-4)', () => {
  beforeAll(async () => { await i18n.changeLanguage('en') })

  beforeEach(() => {
    runQueryMock.mockReset()
    unlockWritesMock.mockReset()
    openQuerySessionMock.mockReset()
    querySessionTransactionMock.mockReset()
    querySessionStatusMock.mockReset()
    closeQuerySessionMock.mockReset()
    getSchemaMock.mockResolvedValue({ schemas: [] })
    unlockWritesMock.mockResolvedValue({
      connId: 'c-ro',
      readOnly: true,
      isProduction: true,
      unlocked: true,
      remainingSecs: 900,
      expiresAtUnixMs: Date.now() + 900_000,
      reason: null,
      auditId: 'u-sql',
    })
  })

  it('guards write SQL in run() on read-only connection and retries after unlock', async () => {
    runQueryMock.mockResolvedValue({ columns: [], rows: [], rowsAffected: 1, durationMs: 5 })
    render(
      <LanguageProvider>
        <DataProvider>
          <WriteGuardProvider>
            <SqlConsole
              fresh
              connId="c-ro"
              connName="prod-ro"
              engine="postgres"
              readOnly
              isProduction
              initialCode="UPDATE users SET name = 'a' WHERE id = 1"
            />
          </WriteGuardProvider>
        </DataProvider>
      </LanguageProvider>,
    )

    fireEvent.click(screen.getByRole('button', { name: /Run current/i }))
    expect(await screen.findByTestId('modal-unlock')).toBeInTheDocument()
    expect(runQueryMock).not.toHaveBeenCalled()

    fireEvent.click(screen.getByTestId('unlock-confirm-btn'))
    await waitFor(() => expect(runQueryMock).toHaveBeenCalledTimes(1))
    expect(unlockWritesMock).toHaveBeenCalledTimes(1)
  })

  it('opens #modal-unlock and retries when a read-classified query hits backend ReadOnlyBlocked', async () => {
    runQueryMock
      .mockRejectedValueOnce({ kind: 'ReadOnlyBlocked', message: 'connection is read-only' })
      .mockResolvedValueOnce({ columns: [{ name: 'ok', type: 'int4' }], rows: [[1]], durationMs: 4 })
    render(
      <LanguageProvider>
        <DataProvider>
          <WriteGuardProvider>
            <SqlConsole
              fresh
              connId="c-ro"
              connName="prod-ro"
              engine="postgres"
              readOnly
              initialCode="SELECT do_write()"
            />
          </WriteGuardProvider>
        </DataProvider>
      </LanguageProvider>,
    )

    fireEvent.click(screen.getByRole('button', { name: /Run current/i }))
    expect(await screen.findByTestId('modal-unlock')).toBeInTheDocument()
    expect(runQueryMock).toHaveBeenCalledTimes(1)

    fireEvent.click(screen.getByTestId('unlock-confirm-btn'))
    await waitFor(() => expect(runQueryMock).toHaveBeenCalledTimes(2))
  })

  it('guards Begin transaction on read-only connection via useWriteGuard', async () => {
    const idleInfo = { id: 'sess-1', transactionState: 'idle' as const, busy: false, canCancel: true, supportsTransactions: true, leaseSeconds: 1800 }
    const activeInfo = { ...idleInfo, transactionState: 'active' as const }
    openQuerySessionMock.mockResolvedValue(idleInfo)
    querySessionStatusMock.mockResolvedValue(idleInfo)
    querySessionTransactionMock.mockResolvedValue(activeInfo)
    closeQuerySessionMock.mockResolvedValue(undefined)

    render(
      <LanguageProvider>
        <DataProvider>
          <WriteGuardProvider>
            <SqlConsole
              connId="c-ro"
              connName="prod-ro"
              engine="postgres"
              querySessions
              readOnly
              initialCode="SELECT 1"
            />
          </WriteGuardProvider>
        </DataProvider>
      </LanguageProvider>,
    )

    const txTrigger = await screen.findByRole('button', { name: /Transaction actions/i })
    await waitFor(() => expect(openQuerySessionMock).toHaveBeenCalledTimes(1))
    fireEvent.click(txTrigger)
    fireEvent.click(await screen.findByRole('menuitem', { name: /Begin transaction/i }))

    expect(await screen.findByTestId('modal-unlock')).toBeInTheDocument()
    expect(querySessionTransactionMock).not.toHaveBeenCalled()

    fireEvent.click(screen.getByTestId('unlock-confirm-btn'))
    await waitFor(() => expect(querySessionTransactionMock).toHaveBeenCalledWith('c-ro', 'sess-1', 'begin'))
  })
})
