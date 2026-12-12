import { beforeEach, describe, expect, it, vi } from 'vitest'
import { fireEvent, render, screen, waitFor } from '@testing-library/react'
import { LanguageProvider } from '../../state/LanguageContext'
import i18n from '../../i18n'
import { DataGrid } from './DataGrid'

const api=vi.hoisted(()=>({
  tablePreview:vi.fn(),
  previewDml:vi.fn(),
  applyEdits:vi.fn(),
  readLargeValueChunk:vi.fn(),
  downloadLargeValue:vi.fn(),
  releaseLargeValue:vi.fn(),
}))
vi.mock('../../services/db',async original=>({...await original<typeof import('../../services/db')>(),...api}))
const wrap=(node:React.ReactNode)=>render(<LanguageProvider>{node}</LanguageProvider>)
function change(value:string,next:string) {
  fireEvent.doubleClick(screen.getAllByText(value).find(e=>e.closest('.gridrow'))!)
  const input=screen.getByDisplayValue(value)
  fireEvent.change(input,{target:{value:next}})
  fireEvent.keyDown(input,{key:'Enter'})
}
beforeEach(async()=>{localStorage.clear();Object.values(api).forEach(m=>m.mockReset());api.previewDml.mockResolvedValue('-- SQL');await i18n.changeLanguage('en')})

describe('binary grid protocol',()=>{
  it('edits binary values and uses a binary primary key without guessing text',async()=>{
    wrap(<DataGrid connId="c" table="mixed" engine="sqlite" livePreview
      columns={[{name:'id',type:'TEXT',pk:true},{name:'payload',type:'BLOB'}]}
      rows={[["0x00ff","0x1122"]]} binaryCells={[[0,0],[0,1]]} />)
    change('0x1122','0xaabb')
    fireEvent.click(screen.getByTitle('Save edits'))
    await waitFor(()=>expect(api.previewDml).toHaveBeenCalledWith('c',expect.objectContaining({
      pk:[['id','0x00ff']],cells:[['payload','0xaabb']],binaryPkColumns:['id'],binaryColumns:['payload'],
    })))
  })
  it('explicitly identifies a hex-looking TEXT key as non-binary',async()=>{
    wrap(<DataGrid connId="c" table="mixed" engine="sqlite" livePreview
      columns={[{name:'id',type:'TEXT',pk:true},{name:'payload',type:'TEXT'}]}
      rows={[["0x00ff","original"]]} binaryCells={[]} />)
    change('original','changed')
    fireEvent.click(screen.getByTitle('Save edits'))
    await waitFor(()=>expect(api.previewDml).toHaveBeenCalledWith('c',expect.objectContaining({binaryPkColumns:[],binaryColumns:[]})))
  })
  it('rejects malformed hex before preview or save',()=>{
    wrap(<DataGrid connId="c" table="mixed" engine="sqlite" livePreview
      columns={[{name:'id',type:'INT',pk:true},{name:'payload',type:'BLOB'}]}
      rows={[[1,'0x1122']]} binaryCells={[[0,1]]} />)
    change('0x1122','0xf')
    expect(screen.getByRole('alert')).toHaveTextContent('hexadecimal')
    expect(api.previewDml).not.toHaveBeenCalled()
    expect(screen.queryByTitle('Save edits')).not.toBeInTheDocument()
  })
  it('remaps binary coordinates after a ctid column is removed on a later page',async()=>{
    api.tablePreview.mockResolvedValue({columns:[{name:'__ctid',type:'tid'},{name:'id',type:'bytea'},{name:'v',type:'text'}],
      rows:[['(0,2)','0x00ff','second']],binaryCells:[[0,1]],truncated:false})
    wrap(<DataGrid connId="c" table="mixed" engine="postgres" livePreview truncated
      columns={[{name:'id',type:'bytea',pk:true},{name:'v',type:'text'}]}
      rows={[["0x0001","first"]]} binaryCells={[[0,0]]} />)
    fireEvent.click(screen.getByRole('button',{name:'Next page'}))
    await screen.findByText('second')
    change('second','changed')
    fireEvent.click(screen.getByTitle('Save edits'))
    await waitFor(()=>expect(api.previewDml).toHaveBeenCalledWith('c',expect.objectContaining({binaryPkColumns:['id'],pk:[['id','0x00ff']]})))
  })

  it('renders BYTEA/TEXT large value capsules, loads chunks in inspector, and releases handleId on unmount', async () => {
    api.releaseLargeValue.mockResolvedValue(undefined)
    api.readLargeValueChunk
      .mockResolvedValueOnce({
        handleId: 'h-bin-1',
        offset: 0,
        length: 4,
        totalBytes: 43827,
        isBinary: true,
        mimeHint: 'application/octet-stream',
        hasMore: true,
        dataBase64: btoa('\xde\xad\xbe\xef'),
      })
      .mockResolvedValueOnce({
        handleId: 'h-bin-1',
        offset: 4,
        length: 2,
        totalBytes: 43827,
        isBinary: true,
        mimeHint: 'application/octet-stream',
        hasMore: false,
        dataBase64: btoa('\xca\xfe'),
      })

    const { unmount } = wrap(
      <DataGrid
        connId="c"
        table="blobs"
        engine="postgres"
        livePreview
        columns={[
          { name: 'id', type: 'int', pk: true },
          { name: 'payload', type: 'bytea' },
          { name: 'doc', type: 'text' },
        ]}
        rows={[[1, '0xdeadbeef', 'Long preview...']]}
        binaryCells={[[0, 1]]}
        largeValues={[
          { row: 0, column: 1, handleId: 'h-bin-1', byteLength: 43827, mimeHint: 'application/octet-stream', isBinary: true },
          { row: 0, column: 2, handleId: 'h-txt-2', byteLength: 131072, mimeHint: 'text/plain; charset=utf-8', isBinary: false },
        ]}
      />,
    )

    const byteaPill = screen.getByText(/BYTEA · 42\.8 KB/)
    const textPill = screen.getByText(/TEXT · 128\.0 KB/)
    expect(byteaPill).toBeInTheDocument()
    expect(textPill).toBeInTheDocument()

    // Clicking the BYTEA capsule opens the right-hand inspector and fetches chunk 0
    fireEvent.click(byteaPill)
    await waitFor(() => expect(api.readLargeValueChunk).toHaveBeenCalledWith('c', 'h-bin-1', 0, 65536))
    expect(await screen.findByTestId('db-value-content')).toHaveTextContent(/de\s*ad\s*be\s*ef/i)

    // Clicking "Load next chunk" fetches the subsequent offset
    fireEvent.click(screen.getByTestId('large-value-load-more'))
    await waitFor(() => expect(api.readLargeValueChunk).toHaveBeenCalledWith('c', 'h-bin-1', 4, 65536))
    expect(screen.getByTestId('db-value-content')).toHaveTextContent(/ca\s*fe/i)

    // Clicking "Download full value" in Web/non-Tauri mode calls downloadLargeValue without a path
    api.downloadLargeValue.mockResolvedValue({
      byteLength: 43827,
      mimeHint: 'application/octet-stream',
      downloadToken: 'tok-web-1',
      downloadUrl: '/api/db/large-value/tok-web-1',
    })
    fireEvent.click(screen.getByTestId('large-value-download'))
    await waitFor(() => expect(api.downloadLargeValue).toHaveBeenCalledWith('c', 'h-bin-1'))

    // Unmounting releases all active handles for this connection
    unmount()
    await waitFor(() => {
      expect(api.releaseLargeValue).toHaveBeenCalledWith('c', 'h-bin-1')
      expect(api.releaseLargeValue).toHaveBeenCalledWith('c', 'h-txt-2')
    })
  })
})
