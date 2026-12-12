import { render, screen, fireEvent, act } from '@testing-library/react'
import { beforeEach, describe, it, expect, vi } from 'vitest'
import { LanguageProvider } from '../../state/LanguageContext'
import { DatabaseExportDialog } from './DatabaseExportDialog'

const TABLES = ['orders', 'order_items', 'customers']
beforeEach(()=>localStorage.clear())

function renderDialog(overrides: Omit<Partial<React.ComponentProps<typeof DatabaseExportDialog>>, 'onExport'> = {}) {
  const onExport = vi.fn().mockResolvedValue({ kind: 'saved', name: '/qa/public.sql' })
  const onClose = overrides.onClose ?? vi.fn()
  render(
    <LanguageProvider>
      <DatabaseExportDialog
        schema="public"
        allTables={TABLES}
        onClose={onClose}
        onExport={onExport}
        {...overrides}
      />
    </LanguageProvider>,
  )
  return { onExport, onClose }
}

describe('DatabaseExportDialog', () => {
  it('lists every table, all selected by default', () => {
    renderDialog()
    for (const tbl of TABLES) {
      const cb = screen.getByTestId(`dbexport-tbl:${tbl}`)
      expect(cb).toHaveAttribute('aria-pressed', 'true')
    }
  })

  it('toggling a table deselects it', () => {
    renderDialog()
    fireEvent.click(screen.getByTestId('dbexport-tbl:orders'))
    expect(screen.getByTestId('dbexport-tbl:orders')).toHaveAttribute('aria-pressed', 'false')
    expect(screen.getByTestId('dbexport-tbl:customers')).toHaveAttribute('aria-pressed', 'true')
  })

  it('filter narrows the visible table list', () => {
    renderDialog()
    fireEvent.change(screen.getByTestId('dbexport-filter'), { target: { value: 'order' } })
    expect(screen.getByTestId('dbexport-tbl:orders')).toBeInTheDocument()
    expect(screen.getByTestId('dbexport-tbl:order_items')).toBeInTheDocument()
    expect(screen.queryByTestId('dbexport-tbl:customers')).not.toBeInTheDocument()
  })

  it('clear-all then a single toggle reduces the export payload to the chosen subset', async () => {
    const { onExport } = renderDialog()
    fireEvent.click(screen.getByTestId('dbexport-clear'))
    fireEvent.click(screen.getByTestId('dbexport-tbl:orders'))
    fireEvent.click(screen.getByTestId('dbflow-next'))
    await act(async () => { fireEvent.click(screen.getByTestId('dbexport-run')) })
    expect(onExport).toHaveBeenCalledTimes(1)
    expect(onExport.mock.calls[0][0].selectedTables).toEqual(['orders'])
  })

  it('export button is disabled when no table is selected', () => {
    renderDialog()
    fireEvent.click(screen.getByTestId('dbexport-clear'))
    expect(screen.getByTestId('dbflow-next')).toBeDisabled()
  })

  it('export button is disabled when neither structure nor data is included', () => {
    renderDialog()
    fireEvent.click(screen.getByTestId('dbexport-opt-structure'))
    fireEvent.click(screen.getByTestId('dbexport-opt-data'))
    expect(screen.getByTestId('dbflow-next')).toBeDisabled()
  })

  it('surfaces a DbError plain-object reason instead of [object Object]', async () => {
    // 回归:Tauri 命令以 { kind, message } reject 时,旧实现用 String(e) → '[object Object]'。
    const onExport = vi.fn().mockRejectedValue({ kind: 'Driver', message: '权限不足:无法读取表结构' })
    render(
      <LanguageProvider>
        <DatabaseExportDialog schema="public" allTables={TABLES} onClose={vi.fn()} onExport={onExport} />
      </LanguageProvider>,
    )
    fireEvent.click(screen.getByTestId('dbflow-next'))
    await act(async () => { fireEvent.click(screen.getByTestId('dbexport-run')) })
    expect(screen.getByText(/权限不足:无法读取表结构/)).toBeInTheDocument()
    expect(screen.queryByText(/\[object Object\]/)).not.toBeInTheDocument()
  })

  it('passes the chosen options through to onExport', async () => {
    const { onExport } = renderDialog()
    fireEvent.click(screen.getByTestId('dbexport-opt-data')) // turn data OFF (structure-only)
    fireEvent.click(screen.getByTestId('dbflow-next'))
    await act(async () => { fireEvent.click(screen.getByTestId('dbexport-run')) })
    expect(onExport).toHaveBeenCalledTimes(1)
    const arg = onExport.mock.calls[0][0]
    expect(arg.includeStructure).toBe(true)
    expect(arg.includeData).toBe(false)
    // Review fixes an explicit list, even when every currently listed table was selected.
    expect(arg.selectedTables).toEqual(['customers','order_items','orders'])
  })

  it('strictly preserves 3 steps and passes streaming export options (format, split ZIP, snapshot, bigint, comments)', async () => {
    const { onExport } = renderDialog()
    // 3 steps must be rendered (Scope -> Review -> Receipt), never reduced to 2 steps (§0.2B #7)
    expect(document.querySelectorAll('.db-file-flow-steps li')).toHaveLength(3)

    fireEvent.change(screen.getByTestId('dbexport-format'), { target: { value: 'xlsx' } })
    fireEvent.change(screen.getByTestId('dbexport-packaging'), { target: { value: 'split_100' } })
    fireEvent.click(screen.getByTestId('dbexport-opt-comments'))

    fireEvent.click(screen.getByTestId('dbflow-next'))
    expect(screen.getByTestId('dbexport-review')).toHaveTextContent('Excel (.xlsx)')

    await act(async () => { fireEvent.click(screen.getByTestId('dbexport-run')) })
    expect(onExport).toHaveBeenCalledTimes(1)
    const arg = onExport.mock.calls[0][0]
    expect(arg.format).toBe('xlsx')
    expect(arg.zipByTable).toBe(true)
    expect(arg.splitMaxMb).toBe(100)
    expect(arg.consistentSnapshot).toBe(true)
    expect(arg.bigintAsText).toBe(true)
    expect(arg.includeColumnComments).toBe(true)
    expect(typeof arg.operationId).toBe('string')
  })

  it('shows Web download wording (已发起下载) instead of saved-to-disk and supports cancelling in-flight export', async () => {
    let finish!: (res: { kind: 'download'; name: string; operationId?: string }) => void
    const onExport = vi.fn().mockImplementation(
      () => new Promise(resolve => { finish = resolve }),
    )
    const onCancelJob = vi.fn().mockResolvedValue(true)
    render(
      <LanguageProvider>
        <DatabaseExportDialog
          schema="public"
          allTables={TABLES}
          onClose={vi.fn()}
          onExport={onExport}
          onCancelJob={onCancelJob}
        />
      </LanguageProvider>,
    )

    fireEvent.click(screen.getByTestId('dbflow-next'))
    fireEvent.click(screen.getByTestId('dbexport-run'))

    const cancelBtn = await screen.findByTestId('dbexport-cancel')
    fireEvent.click(cancelBtn)
    expect(onCancelJob).toHaveBeenCalledTimes(1)

    await act(async () => {
      finish({ kind: 'download', name: 'public.zip', operationId: 'op_web_1' })
    })
    expect(screen.getByTestId('dbflow-receipt')).toHaveTextContent('已发起下载')
    expect(screen.getByTestId('dbflow-receipt')).not.toHaveTextContent('文件已保存')
  })
})
