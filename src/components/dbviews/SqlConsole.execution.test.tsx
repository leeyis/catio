import { act, fireEvent, render, screen, waitFor } from '@testing-library/react'
import { beforeAll, beforeEach, describe, expect, it, vi } from 'vitest'
import { LanguageProvider } from '../../state/LanguageContext'
import { DataProvider } from '../../state/DataContext'
import i18n from '../../i18n'
import { SqlConsole } from './SqlConsole'
import { EditorView } from '@codemirror/view'
import type { DataGridProps } from './DataGrid'
import { mergeMultiDbResults, mergedResultToCsv, mergedResultToJson } from './MultiDbExecuteDialog'

const api = vi.hoisted(() => ({ runQuery: vi.fn(), splitQuery: vi.fn(), cancelQuery: vi.fn(), grid: null as DataGridProps | null }))
vi.mock('../../services/db', async original => ({
  ...await original<typeof import('../../services/db')>(),
  runQuery: api.runQuery, splitQuery: api.splitQuery, cancelQuery: api.cancelQuery,
  getSchema: vi.fn().mockResolvedValue({ db: 'c1', schemas: [] }),
  schemaColumns: vi.fn().mockResolvedValue([]), erRelations: vi.fn().mockResolvedValue([]),
}))
// Keep the real CodeMirror execution-target contract; only the backend and grid are mocked.
vi.mock('./DataGrid', () => ({ DataGrid: (props: DataGridProps) => {
  api.grid = props
  return <div data-testid="result-grid">{props.loadError && <span role="alert">{props.loadError}</span>}</div>
} }))
const wrap = (engine = 'postgres', sql = 'SELECT 1') => render(
  <LanguageProvider><DataProvider><SqlConsole fresh connId="c1" engine={engine} initialCode={sql} /></DataProvider></LanguageProvider>,
)
beforeAll(async () => { await i18n.changeLanguage('en') })
beforeEach(() => { api.runQuery.mockReset(); api.splitQuery.mockReset().mockImplementation((_id: string, sql: string) => Promise.resolve([sql])); api.cancelQuery.mockReset(); api.grid = null })

describe('SQL execution truthfulness', () => {
  it('keeps the editor and undo history mounted when locating source from maximized results', async () => {
    api.runQuery.mockResolvedValue({ columns: [{ name: 'n', type: 'int' }], rows: [[2]] })
    const view=wrap('sqlite','SELECT 1; SELECT 2;')
    const editor=EditorView.findFromDOM(view.container.querySelector('.cm-editor')!)!
    act(()=>editor.dispatch({selection:{anchor:15}}))
    fireEvent.click(screen.getByTestId('sql-run'))
    await screen.findByTestId('result-grid')
    fireEvent.click(screen.getByTitle('Maximize results'))
    expect(EditorView.findFromDOM(view.container.querySelector('.cm-editor')!)).toBe(editor)
    fireEvent.click(screen.getByRole('button',{name:'Locate source SQL'}))
    expect(editor.state.sliceDoc(editor.state.selection.main.from,editor.state.selection.main.to)).toBe('SELECT 2;')
  })
  it('does not run a current statement from an explicitly whitespace-only selection',async()=>{
    const view=wrap('sqlite','SELECT   1;')
    const editor=EditorView.findFromDOM(view.container.querySelector('.cm-editor')!)!
    act(()=>editor.dispatch({selection:{anchor:6,head:9}}))
    fireEvent.click(screen.getByTestId('sql-run'))
    await screen.findByRole('alert')
    expect(api.runQuery).not.toHaveBeenCalled()
    expect(api.splitQuery).not.toHaveBeenCalled()
  })
  it('waits for the backend terminal result after requesting cancellation', async () => {
    let reject!: (e: Error) => void
    api.runQuery.mockReturnValue(new Promise((_, no) => { reject = no }))
    api.cancelQuery.mockResolvedValue(undefined)
    wrap()
    fireEvent.click(screen.getByTestId('sql-run'))
    await waitFor(() => expect(api.runQuery).toHaveBeenCalledTimes(1))
    const execution = api.runQuery.mock.calls[0][5] as { executionId: string }
    expect(execution.executionId).toMatch(/^[\w-]+$/)
    fireEvent.click(screen.getByRole('button', { name: 'Stop' }))
    await waitFor(() => expect(api.cancelQuery).toHaveBeenCalledWith('c1', execution.executionId))
    expect(screen.getByRole('button', { name: 'Cancelling…' })).toBeDisabled()
    expect(screen.queryByTestId('result-grid')).not.toBeInTheDocument()
    await act(async () => { reject(new Error('query cancelled')) })
    expect(screen.getByRole('alert')).toHaveTextContent('query cancelled')
    expect(screen.getByTestId('sql-run')).toBeEnabled()
  })

  it('does not claim an unsupported cancellation stopped the server query', async () => {
    let resolve!: (value: unknown) => void
    api.runQuery.mockReturnValue(new Promise(ok => { resolve = ok }))
    api.cancelQuery.mockRejectedValue(new Error('native cancellation not supported; still executing'))
    wrap('jdbc')
    fireEvent.click(screen.getByTestId('sql-run'))
    await waitFor(() => expect(api.runQuery).toHaveBeenCalledTimes(1))
    fireEvent.click(screen.getByRole('button', { name: 'Stop' }))
    expect(await screen.findByRole('alert')).toHaveTextContent('still executing')
    expect(screen.queryByTestId('sql-run')).not.toBeInTheDocument()
    await act(async () => { resolve({ columns: [{ name: 'n', type: 'int' }], rows: [[1]] }) })
    expect(screen.getByTestId('sql-run')).toBeEnabled()
  })

  it('shows affected rows and never gives a mutation to the paging/refresh replay path', async () => {
    api.runQuery.mockResolvedValue({ columns: [], rows: [], rowsAffected: 2, truncated: false })
    wrap('postgres', 'UPDATE items SET active=true')
    fireEvent.click(screen.getByTestId('sql-run'))
    await screen.findByTestId('result-grid')
    expect(screen.getByRole('status')).toHaveTextContent('2')
    expect(api.grid?.sql).toBeUndefined()
    expect(api.grid?.writable).toBe(false)
  })

  it('runs multiple statements once, exposes each result, and stops before later writes after an error', async () => {
    api.splitQuery.mockResolvedValue(['SELECT 1', 'bad statement', 'DELETE FROM items'])
    api.runQuery.mockResolvedValueOnce({ columns: [{ name: 'n', type: 'int' }], rows: [[1]] })
      .mockRejectedValueOnce(new Error('syntax error'))
    wrap('postgres', 'SELECT 1; bad statement; DELETE FROM items')
    fireEvent.click(screen.getByRole('button', { name: 'Run options' }))
    fireEvent.click(screen.getByRole('menuitem', { name: 'Run entire script' }))
    await screen.findByText('syntax error')
    expect(api.runQuery).toHaveBeenCalledTimes(2)
    expect(screen.getAllByRole('tab')).toHaveLength(2)
    fireEvent.click(screen.getByRole('tab', { name: 'Statement 1' }))
    expect(api.grid?.rows).toEqual([[1]])
    expect(api.grid?.loadError).toBeUndefined()
  })

  it('preserves the result cap indicator and engine for a read result', async () => {
    api.runQuery.mockResolvedValue({ columns: [{ name: 'n', type: 'int' }], rows: [[1]], truncated: true })
    wrap()
    fireEvent.click(screen.getByTestId('sql-run'))
    await screen.findByTestId('result-grid')
    expect(api.grid?.truncated).toBe(true)
    expect(api.grid?.engine).toBe('postgres')
  })

  it('prompts for unbound SQL parameters before executing and substitutes bound values', async () => {
    api.runQuery.mockResolvedValue({ columns: [{ name: 'id', type: 'int' }], rows: [[42]] })
    wrap('postgres', 'SELECT * FROM orders WHERE id = :order_id AND amount::numeric > 0')
    expect(screen.getByTestId('sql-params-btn')).toHaveTextContent('Parameters (1)')
    fireEvent.click(screen.getByTestId('sql-run'))
    const dialog = await screen.findByTestId('sql-params-modal')
    expect(api.runQuery).not.toHaveBeenCalled()
    fireEvent.change(screen.getByTestId('sql-param-input-order_id'), { target: { value: '42' } })
    fireEvent.click(screen.getByTestId('sql-params-execute'))
    await waitFor(() => expect(api.runQuery).toHaveBeenCalledTimes(1))
    expect(api.runQuery.mock.calls[0][1]).toBe('SELECT * FROM orders WHERE id = 42 AND amount::numeric > 0')
    expect(dialog).not.toBeInTheDocument()
  })

  it('renders multiple result sets, server messages, and timing breakdown tabs', async () => {
    api.runQuery.mockResolvedValue({
      columns: [{ name: 'a', type: 'int' }],
      rows: [[1]],
      resultSets: [
        { name: 'Result 1', columns: [{ name: 'a', type: 'int' }], rows: [[1]] },
        { name: 'Result 2', columns: [{ name: 'b', type: 'text' }], rows: [['two']] },
      ],
      messages: [{ severity: 'notice', message: 'pg notice: index used' }],
      timing: { totalMs: 28, connectMs: 3, parseMs: 2, executeMs: 18, fetchMs: 5 },
    })
    wrap('postgres', 'SELECT 1; SELECT 2')
    fireEvent.click(screen.getByTestId('sql-run'))
    await screen.findByTestId('result-grid')
    expect(screen.getByRole('button', { name: 'Result 1' })).toBeInTheDocument()
    const rs2 = screen.getByRole('button', { name: 'Result 2' })
    fireEvent.click(rs2)
    expect(api.grid?.rows).toEqual([['two']])

    fireEvent.click(screen.getByRole('button', { name: /Messages/ }))
    expect(screen.getByTestId('sql-execution-log')).toHaveTextContent('pg notice: index used')

    fireEvent.click(screen.getByRole('button', { name: 'Timing' }))
    expect(screen.getByTestId('sql-timing-panel')).toHaveTextContent('28 ms')
    expect(screen.getByTestId('sql-timing-panel')).toHaveTextContent('18 ms')
  })

  it('merges multi-DB query results by column name (UNION) and serializes CSV/JSON', () => {
    const merged = mergeMultiDbResults([
      {
        target: { connId: 'c1', name: 'db-east', engine: 'postgres' },
        status: 'ok',
        durationMs: 12,
        result: {
          columns: [{ name: 'id', type: 'int' }, { name: 'region', type: 'text' }],
          rows: [[1, 'us-east']],
        },
      },
      {
        target: { connId: 'c2', name: 'db-west', engine: 'postgres' },
        status: 'ok',
        durationMs: 15,
        result: {
          columns: [{ name: 'region', type: 'text' }, { name: 'id', type: 'int' }, { name: 'extra', type: 'text' }],
          rows: [['us-west', 2, 'ok']],
        },
      },
    ])
    expect(merged.sourceCount).toBe(2)
    expect(merged.columns).toEqual(['__source_db', 'id', 'region', 'extra'])
    expect(merged.rows).toEqual([
      ['db-east', 1, 'us-east', null],
      ['db-west', 2, 'us-west', 'ok'],
    ])
    expect(mergedResultToCsv(merged)).toContain('db-east,1,us-east,')
    expect(JSON.parse(mergedResultToJson(merged))[1]).toEqual({
      __source_db: 'db-west',
      id: 2,
      region: 'us-west',
      extra: 'ok',
    })
  })

  it('opens Multi-DB execution dialog from toolbar and renders target selection', async () => {
    wrap('postgres', 'SELECT 1')
    fireEvent.click(screen.getByTestId('sql-multidb-btn'))
    const modal = await screen.findByTestId('sql-multidb-modal')
    expect(modal).toBeVisible()
    expect(modal).toHaveAttribute('id', 'modal-multidb')
  })
})
