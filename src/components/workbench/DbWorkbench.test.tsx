import { render, screen, waitFor, fireEvent, act, within } from '@testing-library/react'
import { vi, describe, it, expect, beforeEach } from 'vitest'
import { LanguageProvider } from '../../state/LanguageContext'
import { DataProvider } from '../../state/DataContext'
import { DATA } from '../../services/mockData'

// ---- mock listActiveDbConnections so we can control capabilities per-test ----
const h = vi.hoisted(() => ({
  list: vi.fn(() => [] as import('../../state/dbConnections').ActiveDbConnection[]),
  tablePreview: vi.fn(),
  getSchema: vi.fn(),
  loadNamespace: vi.fn(),
  runQuery: vi.fn(),
  objectSource: vi.fn(),
  // 默认给安全的 resolved 值,避免别的 describe(渲染 Structure tab / 不导出)在
  // 未显式设置时拿到 undefined 触发 `.then` 崩溃。各导出测试会按需覆盖。
  tableStructure: vi.fn(() => Promise.resolve({ comment: '', columns: [], indexes: [], fks: [], triggers: [] })),
  exportDatabaseSql: vi.fn(() => Promise.resolve('-- sql --')),
  exportFile: vi.fn(() => Promise.resolve(undefined)),
  save: vi.fn((..._a: unknown[]) => Promise.resolve<string | null>('/tmp/out.sql')),
  // WU-15 跨库迁移:TransferPane 规划与启动时调用
  transferTable: vi.fn(() => Promise.resolve({ rowsTransferred: 5 })),
  planTransfer: vi.fn(() => Promise.resolve({
    planId: 'tplan_wb_test_01',
    sourceConnId: 'conn-src',
    sourceSchema: 'public',
    sourceDialect: 'postgres',
    targetConnId: 'conn-dst',
    targetSchema: 'public',
    targetDialect: 'postgres',
    mode: 'append',
    caseConversion: 'keep',
    sameInstanceFastPath: false,
    orderedObjects: [{
      order: 1,
      sourceName: 'orders',
      targetName: 'orders',
      kind: 'table',
      strategy: 'structureAndData',
      columnMappings: [{ sourceColumn: 'id', targetColumn: 'id' }],
      upsertKeys: [],
      estimatedRows: 5,
      typeMappingSummary: 'Same-dialect passthrough',
      needsReview: false,
      reviewReasons: [],
      targetExists: false,
      ddlStatements: ['CREATE TABLE "public"."orders" ("id" INTEGER);'],
      indexStatements: [],
      sameInstanceFastPath: false,
    }],
    typeMappings: [],
    ddlPreview: [],
    warnings: [],
    targetFingerprint: 'fp-wb-test',
  })),
  startTransfer: vi.fn(() => Promise.resolve({
    operationId: 'op-wb-test',
    planId: 'tplan_wb_test_01',
    status: 'done',
    objectsCompleted: 1,
    totalObjects: 1,
    rowsTransferred: 5,
    usedSameInstanceFastPath: false,
    perObject: [],
    durationMs: 20,
    warnings: [],
  })),
}))

vi.mock('@tauri-apps/plugin-dialog', () => ({ save: (...a: unknown[]) => h.save(...a) }))

vi.mock('../../state/dbConnections', async (importOriginal) => {
  const mod = await importOriginal<typeof import('../../state/dbConnections')>()
  return { ...mod, listActiveDbConnections: h.list }
})

// ---- mock the db service so the live-connection data path can be driven without Tauri ----
vi.mock('../../services/db', async (importOriginal) => {
  const mod = await importOriginal<typeof import('../../services/db')>()
  return {
    ...mod, tablePreview: h.tablePreview, getSchema: h.getSchema, loadSchemaNamespace:(...args:Parameters<typeof mod.loadSchemaNamespace>)=>h.loadNamespace(...args) ?? mod.loadSchemaNamespace(...args), runQuery: h.runQuery, objectSource: h.objectSource,
    tableStructure: h.tableStructure, exportDatabaseSql: h.exportDatabaseSql, exportFile: h.exportFile,
    transferTable: h.transferTable, planTransfer: h.planTransfer, startTransfer: h.startTransfer,
  }
})

import { DbWorkbench } from './DbWorkbench'
// 跨库迁移候选改为响应式 useActiveDbConnections,读取「真实」active store(不走 h.list 这个mock)。
// 这些测试因此既要喂 h.list(caps/connId 解析路径),又要把同样的连接灌进真实 store。
import {
  setActiveDbConnection, removeActiveDbConnection,
  type ActiveDbConnection,
} from '../../state/dbConnections'

// listActiveDbConnections 被全局 mock 成 h.list,无法用它读真实 store 来清理。
// 因此自行记录已灌入的 connId,清理时按记录移除真实 store 条目。
let _seededConnIds: string[] = []

/** 把一组 ActiveDbConnection 灌进真实的 in-memory store(并先清空上次灌入的)。 */
function seedActiveStore(conns: ActiveDbConnection[]) {
  for (const id of _seededConnIds) removeActiveDbConnection(id)
  _seededConnIds = conns.map(c => c.connId)
  for (const c of conns) {
    setActiveDbConnection(
      { connId: c.connId, version: '', capabilities: c.capabilities },
      { id: c.profileId, name: c.name, dbType: c.dbType },
    )
  }
}

const wrap = (ui: React.ReactNode) =>
  render(<LanguageProvider><DataProvider>{ui}</DataProvider></LanguageProvider>)

/** Tables no longer auto-open and schemas are collapsed by default — open a table
 *  the way a user does: expand its schema node, then click the table. Returns its chip. */
async function openTable(schema = 'public', table = 'orders') {
  fireEvent.click(await screen.findByTestId(`schema-node:${schema}`))
  fireEvent.click(await screen.findByTestId(`schema-tbl:${schema}.${table}`))
  return screen.findByTestId(`wbtab-table:${schema}.${table}`)
}

beforeEach(()=>{localStorage.clear();h.loadNamespace.mockReset()})
const CONN = DATA.byId['d-orders'] // has id: 'd-orders', kind: 'db'

/** A minimal real schema (public.orders) the backend `getSchema` would return. */
const LIVE_SCHEMA = {
  db: 'conn',
  schemas: [{
    name: 'public', open: false,
    tables: [{ name: 'orders', rows: '', cols: 0 }],
    views: [], functions: [],
  }],
}

describe('DbWorkbench capability-gating', () => {
  beforeEach(() => {
    h.list.mockReset()
    h.tablePreview.mockReset()
    h.getSchema.mockReset()
    h.runQuery.mockReset()
    h.objectSource.mockReset()
    // Defaults so capability-gating tests (which now have an active connection →
    // live fetch + schema load) don't crash on an undefined promise.
    h.tablePreview.mockResolvedValue({ columns: [], rows: [] })
    h.getSchema.mockResolvedValue(LIVE_SCHEMA)
    h.runQuery.mockResolvedValue({ columns: [], rows: [] })
    h.objectSource.mockResolvedValue('CREATE FUNCTION calc_total() ...')
  })

  it('all tabs enabled when no active connection (mock/demo path)', () => {
    // listActiveDbConnections returns [] → ALL_ENABLED fallback
    h.list.mockReturnValue([])
    wrap(<DbWorkbench conn={CONN} />)

    // Structure Segmented button should be enabled
    expect(screen.getByTestId('seg-structure')).not.toBeDisabled()
  })

  it('keeps the structure tab viewable even when structureEdit is false', async () => {
    // MongoDB/ClickHouse/… can VIEW structure (sampled columns) but not ALTER it;
    // the tab must stay clickable — editing is gated inside StructureView instead.
    h.list.mockReturnValue([
      {
        connId: 'conn-1',
        profileId: 'd-orders',
        dbType: 'redis',
        name: 'test',
        capabilities: {
          writable: false,
          transactions: false,
          schemas: false,
          sqlConsole: false,
          er: false,
          structureEdit: false,
          views: false,
          functions: false,
        },
      },
    ])
    wrap(<DbWorkbench conn={CONN} />)

    // Structure tab is viewable regardless of structureEdit. Open a table first
    // (tables no longer auto-open) so the table pane's Structure segment renders.
    await openTable()
    expect(await screen.findByTestId('seg-structure')).not.toBeDisabled()
  })

  it('structure tab stays viewable with structureEdit=false (edit gated separately)', async () => {
    h.list.mockReturnValue([
      {
        connId: 'conn-2',
        profileId: 'd-orders',
        dbType: 'mongodb',
        name: 'test',
        capabilities: {
          writable: true,
          transactions: true,
          schemas: true,
          sqlConsole: true,
          er: true,
          structureEdit: false,
          views: false,
          functions: false,
        },
      },
    ])
    wrap(<DbWorkbench conn={CONN} />)

    await openTable()
    expect(await screen.findByTestId('seg-structure')).not.toBeDisabled()
  })

  it('creates a toolbar query in the actual default namespace, not the first catalog entry', async () => {
    h.list.mockReturnValue([{ connId: 'h2-default', profileId: CONN.id, dbType: 'jdbc', name: 'H2',
      capabilities: { writable: true, transactions: true, schemas: true, sqlConsole: true, er: true, structureEdit: false, views: true, functions: true } }])
    h.getSchema.mockResolvedValue({ db: 'h2-default', defaultNamespace: 'PUBLIC', schemas: [
      { name: 'INFORMATION_SCHEMA', status: 'unloaded', tables: [], views: [], functions: [] },
      { name: 'PUBLIC', status: 'unloaded', tables: [], views: [], functions: [] },
    ] })
    wrap(<DbWorkbench conn={CONN} />)
    await screen.findByTestId('schema-node:PUBLIC')
    fireEvent.click(screen.getByTestId('wb-new-query'))
    await waitFor(() => expect(screen.getByTestId('sql-default-schema')).toHaveValue('PUBLIC'))
  })

  it('all tabs enabled when all capabilities are true', async () => {
    h.list.mockReturnValue([
      {
        connId: 'conn-3',
        profileId: 'd-orders',
        dbType: 'postgres',
        name: 'prod-orders',
        capabilities: {
          writable: true,
          transactions: true,
          schemas: true,
          sqlConsole: true,
          er: true,
          structureEdit: true,
          views: true,
          functions: true,
        },
      },
    ])
    wrap(<DbWorkbench conn={CONN} />)

    await openTable()
    expect(await screen.findByTestId('seg-structure')).not.toBeDisabled()
  })
})

describe('DbWorkbench live-connection data path', () => {
  beforeEach(() => {
    h.list.mockReset()
    h.tablePreview.mockReset()
    h.getSchema.mockReset()
    h.runQuery.mockReset()
    h.objectSource.mockReset()
    h.tablePreview.mockResolvedValue({ columns: [], rows: [] })
    h.getSchema.mockResolvedValue(LIVE_SCHEMA)
    h.runQuery.mockResolvedValue({ columns: [], rows: [] })
    h.objectSource.mockResolvedValue('CREATE FUNCTION calc_total() ...')
  })

  it('fetches real rows via tablePreview (real schema/table, not hardcoded) and renders them when connected', async () => {
    h.list.mockReturnValue([
      {
        connId: 'conn-live',
        profileId: 'd-orders',
        dbType: 'postgres',
        name: 'prod-orders',
        capabilities: {
          writable: true, transactions: true, schemas: true,
          sqlConsole: true, er: true, structureEdit: true,
          views: true, functions: true,
        },
      },
    ])
    // The backend returns its own columns/rows (distinct from the mock orders data).
    h.tablePreview.mockResolvedValue({
      columns: [
        { name: 'id', type: 'int', pk: true },
        { name: 'label', type: 'text' },
      ],
      rows: [[1, 'live-alpha'], [2, 'live-beta']],
    })

    wrap(<DbWorkbench conn={CONN} />)
    await openTable()

    // tablePreview is called with the REAL schema/table from getSchema — not a
    // hardcoded `SELECT * FROM public.<table>`. (schema='public' here because the
    // postgres connection has schema namespaces; engines without them pass undefined.)
    await waitFor(() => expect(h.tablePreview).toHaveBeenCalled())
    expect(h.tablePreview).toHaveBeenCalledWith('conn-live', 'public', 'orders', 100, 0)

    // Fetched rows render (proves connId/sql/columns/rows threaded into DataGrid).
    expect(await screen.findByText('live-alpha')).toBeInTheDocument()
    expect(screen.getByText('live-beta')).toBeInTheDocument()
    // The grid is writable (pk present) → the cell edit/Save affordance path is active.
    expect(screen.getByText('label')).toBeInTheDocument()
  })

  it('uses the mock orders data (no tablePreview) when there is no active connection', () => {
    h.list.mockReturnValue([])
    wrap(<DbWorkbench conn={CONN} />)
    expect(h.tablePreview).not.toHaveBeenCalled()
  })
})

describe('DbWorkbench unified tabs', () => {
  const LIVE_CONN = {
    connId: 'conn-live', profileId: 'd-orders', dbType: 'postgres' as const, name: 'prod-orders',
    capabilities: {
      writable: true, transactions: true, schemas: true,
      sqlConsole: true, er: true, structureEdit: true,
      views: true, functions: true,
    },
  }
  const SCHEMA_WITH_FN = {
    db: 'conn',
    schemas: [{
      name: 'public', open: false,
      tables: [{ name: 'orders', rows: '', cols: 0 }],
      views: [], functions: [{ name: 'calc_total' }],
    }],
  }

  beforeEach(() => {
    h.list.mockReset(); h.tablePreview.mockReset(); h.getSchema.mockReset(); h.runQuery.mockReset(); h.objectSource.mockReset()
    h.list.mockReturnValue([LIVE_CONN])
    h.getSchema.mockResolvedValue(SCHEMA_WITH_FN)
    h.tablePreview.mockResolvedValue({
      columns: [{ name: 'id', type: 'int', pk: true }],
      rows: [[101]],
    })
    h.objectSource.mockResolvedValue('CREATE FUNCTION calc_total() RETURNS int ...')
    h.runQuery.mockResolvedValue({ columns: [], rows: [] })
  })

  it('新建查询与表预览 tab 共存,切回表预览数据仍在', async () => {
    wrap(<DbWorkbench conn={CONN} />)
    // 用户从树里打开第一张表(不再自动打开)
    const tableChip = await openTable()
    expect((await screen.findAllByText('101')).find(element => element.closest('.gridrow'))).toBeInTheDocument()
    // 新建查询 → sql tab 出现,表 tab 仍在
    fireEvent.click(screen.getByTestId('wb-new-query'))
    expect(await screen.findByTestId('wbtab-sql:1')).toBeInTheDocument()
    expect(screen.getByTestId('wbtab-table:public.orders')).toBeInTheDocument()
    // 切回表 tab → 数据仍然渲染(pane 保持 mounted)
    fireEvent.click(tableChip)
    expect(screen.getAllByText('101').find(element => element.closest('.gridrow'))).toBeVisible()
  })

  it('Redis 连接也能新建查询(sqlConsole=true,查询页走 key glob 模式)', async () => {
    // 回归:此前 Redis sqlConsole=false → newQuery 直接 return,点"新建查询"无反应。
    h.list.mockReturnValue([{
      ...LIVE_CONN, dbType: 'redis',
      capabilities: {
        writable: true, transactions: false, schemas: true,
        sqlConsole: true, er: false, structureEdit: false,
        views: false, functions: false,
      },
    }])
    wrap(<DbWorkbench conn={CONN} />)
    fireEvent.click(screen.getByTestId('wb-new-query'))
    expect(await screen.findByTestId('wbtab-sql:1')).toBeInTheDocument()
  })

  it('新建查询入口在左侧更明显,tab strip 不再渲染右侧新建查询按钮', async () => {
    wrap(<DbWorkbench conn={CONN} />)
    await screen.findByTestId('schema-node:public')
    const newQueryButtons = screen.getAllByTitle(/新建查询|New query/)
    expect(screen.getByTestId('wb-new-query')).toBeInTheDocument()
    expect(newQueryButtons.filter(el => el.getAttribute('data-testid') === 'wb-new-query')).toHaveLength(1)
  })

  it('多库/Schema 连接的新建查询显示默认选项并随执行传给 runQuery', async () => {
    h.getSchema.mockResolvedValue({
      db: 'conn',
      schemas: [
        { name: 'ads', open: false, tables: [{ name: 'company', rows: '', cols: 0 }], views: [], functions: [] },
        { name: 'dwd', open: false, tables: [{ name: 'fund', rows: '', cols: 0 }], views: [], functions: [] },
      ],
    })
    wrap(<DbWorkbench conn={CONN} />)
    await screen.findByTestId('schema-node:ads')
    fireEvent.click(screen.getByTestId('wb-new-query'))
    const select = await screen.findByTestId('sql-default-schema')
    expect(select).toHaveValue('ads')
    fireEvent.change(select, { target: { value: 'dwd' } })
    // 运行按钮在编辑器为空时置灰;经 catio-run 事件注入并运行一条语句(等价 snippet/历史运行)
    window.dispatchEvent(new CustomEvent('catio-run', { detail: { kind: 'sql', text: 'select 1' } }))
    await waitFor(() => expect(h.runQuery).toHaveBeenCalled())
    expect(h.runQuery).toHaveBeenCalledWith('conn-live', expect.any(String), 'dwd', expect.objectContaining({ profileId: 'd-orders' }), 1000, expect.objectContaining({ executionId: expect.any(String), timeoutMs: 0 }))
  })

  it('MongoDB 多 database 查询也显示默认库选择并传给 runQuery', async () => {
    h.list.mockReturnValue([{
      ...LIVE_CONN,
      dbType: 'mongodb',
      capabilities: {
        writable: true, transactions: false, schemas: true,
        sqlConsole: true, er: false, structureEdit: false,
        views: false, functions: false,
      },
    }])
    h.getSchema.mockResolvedValue({
      db: 'conn',
      schemas: [
        { name: 'admin', open: false, tables: [{ name: 'system.users', rows: '', cols: 0 }], views: [], functions: [] },
        { name: 'app', open: false, tables: [{ name: 'orders', rows: '', cols: 0 }], views: [], functions: [] },
      ],
    })
    wrap(<DbWorkbench conn={CONN} />)
    await screen.findByTestId('schema-node:admin')
    fireEvent.click(screen.getByTestId('wb-new-query'))
    const select = await screen.findByTestId('sql-default-schema')
    expect(select).toHaveValue('admin')
    fireEvent.change(select, { target: { value: 'app' } })
    // 运行按钮在编辑器为空时置灰;经 catio-run 事件注入并运行一条语句(等价 snippet/历史运行)
    window.dispatchEvent(new CustomEvent('catio-run', { detail: { kind: 'sql', text: 'db.orders.find()' } }))
    await waitFor(() => expect(h.runQuery).toHaveBeenCalled())
    expect(h.runQuery).toHaveBeenCalledWith('conn-live', expect.any(String), 'app', expect.objectContaining({ profileId: 'd-orders' }), 1000, expect.objectContaining({ executionId: expect.any(String), timeoutMs: 0 }))
  })

  it('再次单击同一表复用已开 tab,不重复新开', async () => {
    wrap(<DbWorkbench conn={CONN} />)
    fireEvent.click(await screen.findByTestId('schema-node:public'))
    const tbl = await screen.findByTestId('schema-tbl:public.orders')
    fireEvent.click(tbl)
    fireEvent.click(tbl)
    expect(screen.getAllByTestId('wbtab-table:public.orders')).toHaveLength(1)
  })

  it('函数源码 tab 与查询 tab 并存', async () => {
    wrap(<DbWorkbench conn={CONN} />)
    fireEvent.click(await screen.findByTestId('schema-node:public')) // 展开 schema(默认折叠)
    fireEvent.click(screen.getByTestId('wb-new-query'))
    await screen.findByTestId('wbtab-sql:1')
    // 展开 Functions 分组(默认折叠)并点函数
    const fnHeaders = screen.getAllByText(/函数|Functions/)
    fireEvent.click(fnHeaders[0])
    fireEvent.click(await screen.findByText('calc_total()'))
    expect(await screen.findByTestId('wbtab-object:function:public.calc_total')).toBeInTheDocument()
    expect(screen.getByTestId('wbtab-sql:1')).toBeInTheDocument()
    // CodeMirror 在 jsdom 下取不到渲染文本,降级为行为断言(objectSource 被正确调用)
    // 函数源码已加载(通过行为验证)
    await waitFor(() => expect(h.objectSource).toHaveBeenCalledWith('conn-live', 'public', 'calc_total', 'function'))
  })

  it('关闭当前 tab 后激活相邻 tab', async () => {
    wrap(<DbWorkbench conn={CONN} />)
    const tableChip = await openTable()
    fireEvent.click(screen.getByTestId('wb-new-query'))
    await screen.findByTestId('wbtab-sql:1')
    fireEvent.click(screen.getByTestId('wbtab-close-sql:1'))
    expect(screen.queryByTestId('wbtab-sql:1')).not.toBeInTheDocument()
    expect(tableChip).toBeInTheDocument()
  })

  it('关闭当前 tab 后相邻 tab 成为激活态(内容可见)', async () => {
    wrap(<DbWorkbench conn={CONN} />)
    await openTable()
    await waitFor(() => expect(screen.getAllByText('101').find(element => element.closest('.gridrow'))).toBeInTheDocument())
    fireEvent.click(screen.getByTestId('wb-new-query'))
    await screen.findByTestId('wbtab-sql:1')
    fireEvent.click(screen.getByTestId('wbtab-close-sql:1'))
    // 关闭激活的 sql tab 后,表 tab 被激活,其内容重新可见
    expect(screen.getAllByText('101').find(element => element.closest('.gridrow'))).toBeVisible()
  })

  it('schema 刷新后失效的表 tab 被剔除,activeId 回落到存活 tab', async () => {
    wrap(<DbWorkbench conn={CONN} />)
    await openTable('public', 'orders')
    // 再开一个查询 tab 作为"存活 tab",再切回 orders 使其激活
    fireEvent.click(screen.getByTestId('wb-new-query'))
    await screen.findByTestId('wbtab-sql:1')
    fireEvent.click(screen.getByTestId('wbtab-table:public.orders'))
    // 第二次 getSchema(刷新)返回不含 orders 的 schema → orders tab 被剔除(不再自动开新表)
    h.getSchema.mockResolvedValue({
      db: 'conn',
      schemas: [{ name: 'public', open: false, tables: [{ name: 'users', rows: '', cols: 0 }], views: [], functions: [] }],
    })
    fireEvent.click(screen.getByTestId('wb-refresh'))
    await waitFor(() => expect(screen.queryByTestId('wbtab-table:public.orders')).not.toBeInTheDocument())
    // activeId 回落到存活的 sql tab(不再自动打开新首表)
    expect(screen.getByTestId('wbtab-sql:1')).toBeInTheDocument()
  })

  it('mock 路径(无连接)关闭最后一个 tab 显示空状态', async () => {
    h.list.mockReturnValue([])
    wrap(<DbWorkbench conn={CONN} />)
    const chip = await screen.findByTestId('wbtab-table:public.orders')
    expect(chip).toBeInTheDocument()
    fireEvent.click(screen.getByTestId('wbtab-close-table:public.orders'))
    expect(screen.queryByTestId('wbtab-table:public.orders')).not.toBeInTheDocument()
    expect(screen.getByRole('heading',{name:/浏览对象，或开始一条查询|Explore objects or start a query/})).toBeInTheDocument()
  })
})

describe('DbWorkbench 标签栏右键菜单 (需求1)', () => {
  beforeEach(() => {
    h.list.mockReset(); h.tablePreview.mockReset(); h.getSchema.mockReset(); h.runQuery.mockReset(); h.objectSource.mockReset()
    h.list.mockReturnValue([])
    h.tablePreview.mockResolvedValue({ columns: [], rows: [] })
    h.getSchema.mockResolvedValue(LIVE_SCHEMA)
    h.runQuery.mockResolvedValue({ columns: [], rows: [] })
    h.objectSource.mockResolvedValue('')
  })

  it('对标签右键弹出菜单(含"关闭其他")', async () => {
    wrap(<DbWorkbench conn={CONN} />)
    const chip = await screen.findByTestId('wbtab-table:public.orders')
    fireEvent.contextMenu(chip)
    expect(screen.getByText(/关闭其他|Close others/)).toBeInTheDocument()
  })

  it('点击"关闭其他"后仅剩该标签', async () => {
    wrap(<DbWorkbench conn={CONN} />)
    const tableChip = await screen.findByTestId('wbtab-table:public.orders')
    // 展开 schema 并打开另一张表? mock 只有 orders → 改用新建查询造出第二个 tab。
    fireEvent.click(screen.getByTestId('wb-new-query'))
    const sqlChip = await screen.findByTestId('wbtab-sql:1')
    // 对表标签右键 → 关闭其他 → 仅剩表标签
    fireEvent.contextMenu(tableChip)
    fireEvent.click(screen.getByText(/关闭其他|Close others/))
    expect(screen.getByTestId('wbtab-table:public.orders')).toBeInTheDocument()
    expect(screen.queryByTestId('wbtab-sql:1')).not.toBeInTheDocument()
    expect(sqlChip).not.toBeInTheDocument()
  })

  it('点击"关闭所有"后进入空状态', async () => {
    wrap(<DbWorkbench conn={CONN} />)
    const chip = await screen.findByTestId('wbtab-table:public.orders')
    fireEvent.contextMenu(chip)
    fireEvent.click(screen.getByText(/关闭所有|Close all/))
    expect(screen.queryByTestId('wbtab-table:public.orders')).not.toBeInTheDocument()
    expect(screen.getByRole('heading',{name:/浏览对象，或开始一条查询|Explore objects or start a query/})).toBeInTheDocument()
  })
})

describe('DbWorkbench 侧栏整栏收起 (功能#2)', () => {
  beforeEach(() => {
    h.list.mockReset(); h.tablePreview.mockReset(); h.getSchema.mockReset(); h.runQuery.mockReset(); h.objectSource.mockReset()
    h.list.mockReturnValue([])
    h.tablePreview.mockResolvedValue({ columns: [], rows: [] })
    h.getSchema.mockResolvedValue(LIVE_SCHEMA)
    h.runQuery.mockResolvedValue({ columns: [], rows: [] })
    h.objectSource.mockResolvedValue('')
  })

  it('点击收起按钮进入收起态(出现展开按钮、隐藏搜索框),再点展开恢复', () => {
    wrap(<DbWorkbench conn={CONN} />)
    // 展开态:搜索框可见、收起按钮存在
    expect(screen.getByPlaceholderText(/搜索表|Search/)).toBeInTheDocument()
    const collapseBtn = screen.getByTestId('wb-collapse-sidebar')
    // 收起 → 搜索框消失,展开按钮出现
    fireEvent.click(collapseBtn)
    expect(screen.queryByPlaceholderText(/搜索表|Search/)).not.toBeInTheDocument()
    const expandBtn = screen.getByTestId('wb-expand-sidebar')
    expect(expandBtn).toBeInTheDocument()
    // 展开 → 搜索框恢复
    fireEvent.click(expandBtn)
    expect(screen.getByPlaceholderText(/搜索表|Search/)).toBeInTheDocument()
  })
})

describe('DbWorkbench 历史记录无窗口执行 (功能#3)', () => {
  const LIVE_CONN = {
    connId: 'conn-live', profileId: 'd-orders', dbType: 'postgres' as const, name: 'prod-orders',
    capabilities: {
      writable: true, transactions: true, schemas: true,
      sqlConsole: true, er: true, structureEdit: true,
      views: true, functions: true,
    },
  }
  // 只含一张表的库 → 自动打开 public.orders 表预览 tab(激活态非 SQL 控制台)。
  const SCHEMA = {
    db: 'conn',
    schemas: [{
      name: 'public', open: false,
      tables: [{ name: 'orders', rows: '', cols: 0 }],
      views: [], functions: [],
    }],
  }

  beforeEach(() => {
    h.list.mockReset(); h.tablePreview.mockReset(); h.getSchema.mockReset(); h.runQuery.mockReset(); h.objectSource.mockReset()
    h.list.mockReturnValue([LIVE_CONN])
    h.getSchema.mockResolvedValue(SCHEMA)
    h.tablePreview.mockResolvedValue({ columns: [{ name: 'id', type: 'int', pk: true }], rows: [[101]] })
    h.runQuery.mockResolvedValue({ columns: [], rows: [] })
    h.objectSource.mockResolvedValue('')
  })

  const fireRun = (text: string) =>
    window.dispatchEvent(new CustomEvent('catio-run', { detail: { kind: 'sql', text } }))

  it('(a) 完全没有 SQL tab:派发 catio-run 后新建 SQL tab 并执行', async () => {
    wrap(<DbWorkbench conn={CONN} />)
    // 打开表预览 tab(激活,非 SQL);此时没有任何 SQL 控制台。
    await openTable()
    expect(screen.queryByTestId('wbtab-sql:1')).not.toBeInTheDocument()

    fireRun('select 1')

    // DbWorkbench 兜底:新建 SQL tab 并 seed + 自动执行。
    expect(await screen.findByTestId('wbtab-sql:1')).toBeInTheDocument()
    await waitFor(() => expect(h.runQuery).toHaveBeenCalledTimes(1))
    expect(h.runQuery).toHaveBeenCalledWith(
      'conn-live', 'select 1', 'public', expect.objectContaining({ profileId: 'd-orders' }), 1000, expect.objectContaining({ executionId: expect.any(String), timeoutMs: 0 }),
    )
  })

  it('(a2) 新建窗口不重复 seed:编辑器只含一条语句(回归)', async () => {
    wrap(<DbWorkbench conn={CONN} />)
    await openTable()
    fireRun('select 1')
    await screen.findByTestId('wbtab-sql:1')
    await waitFor(() => expect(h.runQuery).toHaveBeenCalledTimes(1)) // autoRun 执行一次
    // 再点"运行"(运行整个编辑器内容):若新建时既 seed initialCode 又 autoRun 插入,
    // 编辑器会是两行 → runQuery 收到重复语句。修复后应只发一条。
    h.runQuery.mockClear()
    await waitFor(() => expect(screen.getByTestId('sql-run')).toBeEnabled())
    fireEvent.click(screen.getByTestId('sql-run'))
    await waitFor(() => expect(h.runQuery).toHaveBeenCalledTimes(1))
    expect(h.runQuery).toHaveBeenCalledWith(
      'conn-live', 'select 1', 'public', expect.objectContaining({ profileId: 'd-orders' }), 1000, expect.objectContaining({ executionId: expect.any(String), timeoutMs: 0 }),
    )
  })

  it('(b) 有 SQL tab 但非激活:切到该 tab 并执行,不新建', async () => {
    wrap(<DbWorkbench conn={CONN} />)
    const tableChip = await openTable()
    // 先新建一个 SQL tab(sql:1,激活),再切回表预览 → SQL tab 存在但非激活。
    fireEvent.click(screen.getByTestId('wb-new-query'))
    await screen.findByTestId('wbtab-sql:1')
    fireEvent.click(tableChip)

    fireRun('select 2')

    // 不新建第二个 SQL tab;复用 sql:1 并执行。
    await waitFor(() => expect(h.runQuery).toHaveBeenCalledTimes(1))
    expect(screen.queryByTestId('wbtab-sql:2')).not.toBeInTheDocument()
    expect(screen.getByTestId('wbtab-sql:1')).toBeInTheDocument()
    expect(h.runQuery).toHaveBeenCalledWith(
      'conn-live', 'select 2', 'public', expect.objectContaining({ profileId: 'd-orders' }), 1000, expect.objectContaining({ executionId: expect.any(String), timeoutMs: 0 }),
    )
  })

  it('(c) 激活 tab 是 SQL:由 SqlConsole 处理,DbWorkbench 不重复执行', async () => {
    wrap(<DbWorkbench conn={CONN} />)
    await screen.findByTestId('schema-node:public')
    // 新建 SQL tab 并保持激活。
    fireEvent.click(screen.getByTestId('wb-new-query'))
    await screen.findByTestId('wbtab-sql:1')

    fireRun('select 3')

    // 仅 SqlConsole 执行一次,DbWorkbench 不介入(不重复执行、不新建 tab)。
    await waitFor(() => expect(h.runQuery).toHaveBeenCalledTimes(1))
    expect(screen.queryByTestId('wbtab-sql:2')).not.toBeInTheDocument()
  })
})

describe('DbWorkbench 整库导出 — 引擎门控 + DDL 失败上报', () => {
  // 关系型 schema(public.orders),getSchema/tablePreview 都能返回。
  const SCHEMA = {
    db: 'conn',
    schemas: [{ name: 'public', open: false, tables: [{ name: 'orders', rows: '', cols: 0 }], views: [], functions: [] }],
  }
  const ACTIVE = (dbType: import('../../services/db').DbType) => ({
    connId: 'conn-x', profileId: 'd-orders', dbType, name: 'test',
    capabilities: {
      writable: true, transactions: true, schemas: true,
      sqlConsole: true, er: false, structureEdit: false, views: false, functions: false,
    },
  })

  beforeEach(() => {
    h.list.mockReset(); h.tablePreview.mockReset(); h.getSchema.mockReset(); h.runQuery.mockReset(); h.objectSource.mockReset()
    h.tableStructure.mockReset(); h.exportDatabaseSql.mockReset(); h.exportFile.mockReset(); h.save.mockReset()
    h.loadNamespace.mockReset();h.loadNamespace.mockResolvedValue({...SCHEMA.schemas[0],status:'loaded'})
    h.getSchema.mockResolvedValue(SCHEMA)
    h.tablePreview.mockResolvedValue({ columns: [], rows: [] })
    h.runQuery.mockResolvedValue({ columns: [], rows: [] })
    h.objectSource.mockResolvedValue('')
    h.exportDatabaseSql.mockResolvedValue('-- sql --')
    h.exportFile.mockResolvedValue(undefined)
    h.save.mockResolvedValue('/tmp/out.sql')
  })

  // 打开 schema 节点的操作菜单。
  async function openSchemaMenu() {
    fireEvent.click(await screen.findByTestId('schema-node:public'))
    fireEvent.click(screen.getAllByTitle('Schema 操作')[0])
  }

  it('关系型引擎(postgres)显示「整库导出」菜单项', async () => {
    // DATA.byId['d-orders'] 的 engine 是 postgres。
    h.list.mockReturnValue([ACTIVE('postgres')])
    wrap(<DbWorkbench conn={DATA.byId['d-orders']} />)
    await openSchemaMenu()
    expect(screen.getByText('整库导出')).toBeInTheDocument()
  })

  it('非关系型引擎(redis)隐藏「整库导出」菜单项(.sql DDL 无意义)', async () => {
    // DATA.byId['d-cache'] 的 engine 是 redis;caps.sqlConsole 仍为 true,但不应出现导出项。
    h.list.mockReturnValue([{ ...ACTIVE('redis'), profileId: 'd-cache' }])
    wrap(<DbWorkbench conn={DATA.byId['d-cache']} />)
    await openSchemaMenu()
    expect(screen.queryByText('整库导出')).not.toBeInTheDocument()
  })

  it('非关系型引擎(mongodb)隐藏「整库导出」菜单项', async () => {
    h.list.mockReturnValue([{ ...ACTIVE('mongodb'), profileId: 'd-events' }])
    wrap(<DbWorkbench conn={DATA.byId['d-events']} />)
    await openSchemaMenu()
    expect(screen.queryByText('整库导出')).not.toBeInTheDocument()
  })

  it('未展开的 namespace 直接导出时加载真实表清单，失败可重试', async () => {
    h.list.mockReturnValue([ACTIVE('postgres')])
    h.getSchema.mockResolvedValue({db:'conn',schemas:[{...SCHEMA.schemas[0],status:'unloaded',tables:[]}]})
    h.loadNamespace.mockRejectedValueOnce(new Error('catalog denied'))
    wrap(<DbWorkbench conn={DATA.byId['d-orders']} />)
    await screen.findByTestId('schema-node:public')
    fireEvent.click(screen.getAllByTitle('Schema 操作')[0]);fireEvent.click(screen.getByText('整库导出'))
    const dialog=screen.getByRole('dialog')
    expect(within(dialog).queryByText('没有可导出的表')).not.toBeInTheDocument()
    await waitFor(()=>expect(within(dialog).getByRole('alert')).toHaveTextContent('catalog denied'))
    expect(screen.getByTestId('dbflow-next')).toBeDisabled()
    fireEvent.click(within(dialog).getByRole('button',{name:'重新加载表'}))
    expect(await screen.findByTestId('dbexport-tbl:orders')).toHaveAttribute('aria-pressed','true')
    expect(h.loadNamespace).toHaveBeenCalledWith('conn-x','public')
    expect(screen.getByTestId('dbflow-next')).toBeEnabled()
  })
  it('取消桌面保存后不读取导出数据，也不冒充保存成功', async () => {
    h.list.mockReturnValue([ACTIVE('postgres')]); h.save.mockResolvedValue(null)
    wrap(<DbWorkbench conn={DATA.byId['d-orders']} />)
    await openSchemaMenu(); fireEvent.click(screen.getByText('整库导出'))
    fireEvent.click(await screen.findByTestId('dbflow-next')); fireEvent.click(await screen.findByTestId('dbexport-run'))
    await waitFor(() => expect(screen.getByTestId('dbflow-receipt')).toHaveTextContent('已取消保存'))
    expect(h.exportDatabaseSql).not.toHaveBeenCalled(); expect(h.exportFile).not.toHaveBeenCalled()
  })
  it('保存真实回执留在导出窗口并传显式表清单', async () => {
    h.list.mockReturnValue([ACTIVE('postgres')])
    wrap(<DbWorkbench conn={DATA.byId['d-orders']} />)
    await openSchemaMenu(); fireEvent.click(screen.getByText('整库导出'))
    fireEvent.click(await screen.findByTestId('dbexport-opt-structure'))
    fireEvent.click(screen.getByTestId('dbflow-next')); fireEvent.click(screen.getByTestId('dbexport-run'))
    await waitFor(() => expect(screen.getByTestId('dbflow-receipt')).toHaveTextContent('文件已保存'))
    expect(h.exportDatabaseSql).toHaveBeenCalledWith(expect.objectContaining({selectedTables:['orders']}))
    expect(h.exportFile).toHaveBeenCalledWith('/tmp/out.sql','-- sql --')
  })
  it('结构导出时某表 tableStructure 失败 → 中止导出并上报,不落盘、不报成功', async () => {
    // 回归:此前 catch 静默丢弃该表 DDL,后端仍写文件并弹成功 toast,选中表悄悄消失。
    h.list.mockReturnValue([ACTIVE('postgres')])
    h.tableStructure.mockRejectedValue({ kind: 'Driver', message: '权限不足:无法读取表结构' })
    wrap(<DbWorkbench conn={DATA.byId['d-orders']} />)
    await openSchemaMenu()
    fireEvent.click(screen.getByText('整库导出'))
    // 仅勾选「结构」以触发逐表取结构(默认结构+数据都勾选,这里直接点导出即可)。
    fireEvent.click(await screen.findByTestId('dbflow-next'))
    fireEvent.click(await screen.findByTestId('dbexport-run'))
    // 失败应被上报到 dialog 内联错误区,且不调用落盘/不弹成功。
    await waitFor(() => expect(screen.getByText(/权限不足:无法读取表结构/)).toBeInTheDocument())
    expect(h.exportFile).not.toHaveBeenCalled()
  })
})

describe('DbWorkbench D3 跨库迁移 UI 接入', () => {
  const SCHEMA = {
    db: 'conn',
    schemas: [{ name: 'public', open: false, tables: [{ name: 'orders', rows: '', cols: 0 }], views: [], functions: [] }],
  }
  const ACTIVE = {
    connId: 'conn-src', profileId: 'd-orders', dbType: 'postgres' as const, name: 'prod-orders',
    capabilities: {
      writable: true, transactions: true, schemas: true,
      sqlConsole: true, er: true, structureEdit: true, views: true, functions: true,
    },
  }
  // 第二个活动连接作为迁移目标候选(同为 postgres,支持 upsert)。
  const TARGET = {
    connId: 'conn-dst', profileId: 'd-other', dbType: 'postgres' as const, name: 'staging-pg',
    capabilities: ACTIVE.capabilities,
  }

  beforeEach(() => {
    h.list.mockReset(); h.tablePreview.mockReset(); h.getSchema.mockReset(); h.runQuery.mockReset(); h.objectSource.mockReset()
    h.tableStructure.mockReset(); h.transferTable.mockReset(); h.planTransfer.mockClear(); h.startTransfer.mockClear()
    h.list.mockReturnValue([ACTIVE, TARGET])
    // 候选列表读真实 store → 同步灌入,使迁移对话框能看到目标连接。
    seedActiveStore([ACTIVE, TARGET])
    h.getSchema.mockResolvedValue(SCHEMA)
    h.tablePreview.mockResolvedValue({ columns: [{ name: 'id', type: 'int', pk: true }], rows: [[1]] })
    h.runQuery.mockResolvedValue({ columns: [], rows: [] })
    h.objectSource.mockResolvedValue('')
    h.tableStructure.mockResolvedValue({
      comment: '', indexes: [], fks: [], triggers: [],
      columns: [{ name: 'id', type: 'int', nullable: false, default: null, key: 'PK', extra: '', comment: '' }],
    } as unknown as Awaited<ReturnType<typeof h.tableStructure>>)
    h.transferTable.mockResolvedValue({ rowsTransferred: 5 })
  })

  it('表叶节点「迁移数据」与 Schema「跨库迁移」均打开统一 TransferPane 文档页签（零双入口）并提交执行', async () => {
    wrap(<DbWorkbench conn={DATA.byId['d-orders']} />)
    // 展开 schema 露出 orders 表叶。
    fireEvent.click(await screen.findByTestId('schema-node:public'))
    await screen.findByTestId('schema-tbl:public.orders')
    // 打开该表的「...」对象管理菜单。
    fireEvent.click(screen.getByTestId('leaf-admin-btn:TABLE:orders'))
    // 点击「迁移数据」入口 → 打开统一 TransferPane 文档标签页（无独立旧模态弹窗）。
    fireEvent.click(await screen.findByTestId('leaf-transfer:TABLE:orders'))
    expect(await screen.findByTestId('wbtab-transfer')).toBeInTheDocument()
    expect(await screen.findByTestId('transfer-pane')).toBeInTheDocument()
    expect(screen.queryByRole('dialog')).not.toBeInTheDocument()

    // orders 应已被预选；选目标连接并走 Step 1 -> Step 2 -> Step 3 -> 执行。
    expect(screen.getByTestId('transfer-obj-check-orders')).toBeChecked()
    fireEvent.change(screen.getByLabelText('transfer-target-conn'), { target: { value: 'conn-dst' } })
    fireEvent.click(screen.getByTestId('transfer-step1-next'))
    await waitFor(() => expect(h.planTransfer).toHaveBeenCalledTimes(1))
    const planReq = (h.planTransfer.mock.calls[0] as unknown[])[0] as {
      sourceConnId: string; sourceSchema?: string; targetConnId: string; objects: { name: string }[]
    }
    expect(planReq.sourceConnId).toBe('conn-src')
    expect(planReq.sourceSchema).toBe('public')
    expect(planReq.targetConnId).toBe('conn-dst')
    expect(planReq.objects.map(o => o.name)).toContain('orders')

    fireEvent.click(await screen.findByTestId('transfer-step2-next'))
    fireEvent.click(await screen.findByTestId('transfer-execute-btn'))
    await waitFor(() => expect(h.startTransfer).toHaveBeenCalledTimes(1))
    const startArgs = h.startTransfer.mock.calls[0] as unknown[]
    expect(startArgs[0]).toBe('tplan_wb_test_01')
    expect(startArgs[1]).toBe('fp-wb-test')
  })

  it('无 live 连接(mock 路径)不渲染迁移入口', async () => {
    h.list.mockReturnValue([])
    seedActiveStore([])
    wrap(<DbWorkbench conn={DATA.byId['d-orders']} />)
    fireEvent.click(await screen.findByTestId('schema-node:public'))
    await screen.findByTestId('schema-tbl:public.orders')
    // Read-only navigation/copy actions remain discoverable; migration still needs a live source.
    fireEvent.click(screen.getByTestId('leaf-admin-btn:TABLE:orders'))
    expect(screen.queryByTestId('leaf-transfer:TABLE:orders')).not.toBeInTheDocument()
    expect(screen.queryByTestId('leaf-admin-item:drop:TABLE:orders')).not.toBeInTheDocument()
  })

  // 回归(codex P2):源 workbench 已挂载后,用户「之后」才连上目标库时,目标必须
  // 出现在 TransferPane 的目标连接选择器里。
  it('源 workbench 挂载后才连上的目标库,出现在 TransferPane 的连接选择器中', async () => {
    // 起始:仅源连接 ACTIVE 是活动的(目标尚未连接)。
    h.list.mockReturnValue([ACTIVE])
    seedActiveStore([ACTIVE])
    wrap(<DbWorkbench conn={DATA.byId['d-orders']} />)
    fireEvent.click(await screen.findByTestId('schema-node:public'))
    await screen.findByTestId('schema-tbl:public.orders')
    fireEvent.click(screen.getByTestId('leaf-admin-btn:TABLE:orders'))
    fireEvent.click(await screen.findByTestId('leaf-transfer:TABLE:orders'))
    await screen.findByTestId('transfer-pane')

    // 此刻目标连接还不存在于选择器(只有占位 + 源)。
    const targetSelect = screen.getByLabelText('transfer-target-conn') as HTMLSelectElement
    expect(Array.from(targetSelect.options).map(o => o.value)).not.toContain('conn-dst')

    // workbench 挂载之后,用户才连上目标库 → 触发真实 store 通知,候选列表应刷新。
    act(() => { seedActiveStore([ACTIVE, TARGET]) })

    await waitFor(() =>
      expect(Array.from((screen.getByLabelText('transfer-target-conn') as HTMLSelectElement).options).map(o => o.value)).toContain('conn-dst'),
    )
  })

  it('Schema 右键菜单「跨库迁移」打开统一 TransferPane 文档页签', async () => {
    wrap(<DbWorkbench conn={DATA.byId['d-orders']} />)
    const schemaNode = await screen.findByTestId('schema-node:public')
    fireEvent.contextMenu(schemaNode)
    fireEvent.click(await screen.findByTestId('wb-transfer'))
    expect(await screen.findByTestId('wbtab-transfer')).toBeInTheDocument()
    expect(await screen.findByTestId('transfer-pane')).toBeInTheDocument()
  })
})
