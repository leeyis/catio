import { describe, it, expect, vi, beforeAll, beforeEach } from 'vitest'
import { render, screen, fireEvent, waitFor } from '@testing-library/react'
import { LanguageProvider } from '../../state/LanguageContext'
import i18n from '../../i18n'
import { ObjectPane } from './ObjectPane'

// Backend object-source fetch/save are mocked so we control the rendered src
// string and observe the save call.
const objectSource = vi.fn()
const saveObjectSource = vi.fn()
const executeProcedure = vi.fn()
const objectDependencies = vi.fn()
const tableStats = vi.fn()
vi.mock('../../services/db', () => ({
  objectSource: (...a: unknown[]) => objectSource(...a),
  saveObjectSource: (...a: unknown[]) => saveObjectSource(...a),
  executeProcedure: (...a: unknown[]) => executeProcedure(...a),
  objectDependencies: (...a: unknown[]) => objectDependencies(...a),
  tableStats: (...a: unknown[]) => tableStats(...a),
  dbErrMsg: (e: unknown) => (e instanceof Error ? e.message : String(e)),
}))

// CodeMirror does not run under jsdom; stub the editor to a controlled textarea
// so tests can both read `code` and drive `onChange` (edits).
vi.mock('../dbviews/SqlEditor', () => ({
  SqlEditor: ({ code, onChange }: { code: string; onChange: (v: string) => void }) => (
    <textarea data-testid="sql-editor" value={code} onChange={e => onChange(e.target.value)} />
  ),
}))

const wrap = (ui: React.ReactNode) => render(<LanguageProvider>{ui}</LanguageProvider>)

describe('ObjectPane 源码复制', () => {
  beforeAll(async () => { await i18n.changeLanguage('en') })

  it('copies the object source to the clipboard', async () => {
    const writeText = vi.fn()
    Object.defineProperty(navigator, 'clipboard', { value: { writeText }, configurable: true })
    objectSource.mockResolvedValue('select 1 as one;')
    wrap(<ObjectPane connId="c1" schema="public" name="v_orders" objKind="view" />)
    const editor = await screen.findByTestId('sql-editor')
    expect(editor).toHaveValue('select 1 as one;')
    const copyBtn = screen.getByTitle('Copy DDL')
    fireEvent.click(copyBtn)
    expect(writeText).toHaveBeenCalledWith('select 1 as one;')
    // Copy feedback: tooltip switches to the translated 'Copied' (not a raw i18n key).
    expect(await screen.findByTitle('Copied')).toBeInTheDocument()
    expect(screen.queryByTitle('common.copied')).toBeNull()
  })
})

describe('ObjectPane 源码编辑保存', () => {
  beforeAll(async () => { await i18n.changeLanguage('en') })
  beforeEach(() => { objectSource.mockReset(); saveObjectSource.mockReset() })

  it('saves the edited source via the backend save command', async () => {
    objectSource.mockResolvedValue('CREATE OR REPLACE VIEW v AS SELECT 1;')
    saveObjectSource.mockResolvedValue(0)
    wrap(<ObjectPane connId="c1" schema="public" name="v_orders" objKind="view" />)

    const editor = await screen.findByTestId('sql-editor')
    // 用户编辑源码。
    fireEvent.change(editor, { target: { value: 'CREATE OR REPLACE VIEW v AS SELECT 2;' } })

    const saveBtn = screen.getByRole('button', { name: 'Save' })
    fireEvent.click(saveBtn)

    await waitFor(() => expect(saveObjectSource).toHaveBeenCalledWith(
      'c1', 'public', 'v_orders', 'view', 'CREATE OR REPLACE VIEW v AS SELECT 2;'))
    // 保存成功后给出反馈。
    expect(await screen.findByText('Saved')).toBeInTheDocument()
  })

  it('disables Save until the source is edited and again after a successful save', async () => {
    objectSource.mockResolvedValue('CREATE OR REPLACE VIEW v AS SELECT 1;')
    saveObjectSource.mockResolvedValue(0)
    wrap(<ObjectPane connId="c1" schema="public" name="v_orders" objKind="view" />)

    const editor = await screen.findByTestId('sql-editor')
    const saveBtn = screen.getByRole('button', { name: 'Save' }) as HTMLButtonElement
    // 未编辑(pristine):保存按钮禁用,避免误触发 DDL 重跑。
    expect(saveBtn).toBeDisabled()

    // 用户编辑后变 dirty:按钮可用。
    fireEvent.change(editor, { target: { value: 'CREATE OR REPLACE VIEW v AS SELECT 2;' } })
    expect(saveBtn).toBeEnabled()

    fireEvent.click(saveBtn)
    await waitFor(() => expect(saveObjectSource).toHaveBeenCalledTimes(1))
    expect(await screen.findByText('Saved')).toBeInTheDocument()

    // 保存成功后回到 pristine:按钮再次禁用,重复点击不会重跑 DDL。
    await waitFor(() => expect(saveBtn).toBeDisabled())
  })

  it('retains the editor after clearing a loaded definition and protects read-only capabilities',async()=>{
    objectSource.mockResolvedValue('SELECT 1')
    wrap(<ObjectPane connId="c1" schema="public" name="v" objKind="view" canEdit={false}/>)
    const editor=await screen.findByTestId('sql-editor')
    fireEvent.change(editor,{target:{value:''}})
    expect(screen.getByTestId('sql-editor')).toBe(editor)
    fireEvent.change(editor,{target:{value:'SELECT 2'}})
    expect(screen.getByRole('button',{name:'Save'})).toBeDisabled()
    expect(saveObjectSource).not.toHaveBeenCalled()
  })

  it('surfaces a save error from the backend', async () => {
    objectSource.mockResolvedValue('CREATE OR REPLACE VIEW v AS SELECT 1;')
    saveObjectSource.mockRejectedValue(new Error('boom'))
    wrap(<ObjectPane connId="c1" schema="public" name="v_orders" objKind="view" />)

    const editor = await screen.findByTestId('sql-editor')
    fireEvent.change(editor, { target: { value: 'CREATE OR REPLACE VIEW v AS SELECT 2;' } })
    fireEvent.click(screen.getByRole('button', { name: 'Save' }))

    expect(await screen.findByText(/Save failed: boom/)).toBeInTheDocument()
  })
})

describe('ObjectPane WU-09 存储过程执行与依赖关系面板', () => {
  beforeAll(async () => { await i18n.changeLanguage('en') })
  beforeEach(() => {
    objectSource.mockReset()
    executeProcedure.mockReset()
    objectDependencies.mockReset()
    tableStats.mockReset()
  })

  it('opens ProcedureRunModal for functions/procedures, executes with typed params, and renders results', async () => {
    objectSource.mockResolvedValue('CREATE FUNCTION calc_tax(amount numeric) RETURNS numeric AS $$ SELECT amount * 0.1 $$ LANGUAGE sql;')
    executeProcedure.mockResolvedValue({ columns: [{ name: 'calc_tax', type: 'numeric' }], rows: [[42.5]] })
    wrap(<ObjectPane connId="c1" schema="public" name="calc_tax" objKind="function" />)
    await screen.findByTestId('sql-editor')

    fireEvent.click(screen.getByTestId('obj-execute-btn'))
    expect(await screen.findByTestId('procedure-run-modal')).toBeInTheDocument()
    fireEvent.click(screen.getByTestId('proc-add-param'))
    fireEvent.change(screen.getByTestId('proc-param-name-0'), { target: { value: 'amount' } })
    fireEvent.change(screen.getByTestId('proc-param-type-0'), { target: { value: 'number' } })
    fireEvent.change(screen.getByTestId('proc-param-val-0'), { target: { value: '425' } })
    fireEvent.click(screen.getByTestId('proc-run-submit'))

    await waitFor(() => expect(executeProcedure).toHaveBeenCalledWith('c1', {
      schema: 'public',
      name: 'calc_tax',
      kind: 'function',
      params: [{ name: 'amount', value: 425, sqlType: 'NUMERIC' }],
    }))
    expect(await screen.findByTestId('proc-run-result')).toHaveTextContent('42.5')
  })

  it('opens ObjectDependenciesPanel and renders depends_on and referenced_by items', async () => {
    objectSource.mockResolvedValue('CREATE VIEW v_orders AS SELECT * FROM orders;')
    objectDependencies.mockResolvedValue([
      { direction: 'depends_on', schema: 'public', name: 'orders', objectType: 'TABLE' },
      { direction: 'referenced_by', schema: 'public', name: 'v_orders_summary', objectType: 'VIEW' },
    ])
    wrap(<ObjectPane connId="c1" schema="public" name="v_orders" objKind="view" />)
    await screen.findByTestId('sql-editor')
    expect(screen.queryByTestId('obj-execute-btn')).toBeNull()

    fireEvent.click(screen.getByTestId('obj-deps-btn'))
    const modal = await screen.findByTestId('object-dependencies-modal')
    expect(modal).toHaveTextContent('public.orders')
    expect(modal).toHaveTextContent('public.v_orders_summary')
  })
})
