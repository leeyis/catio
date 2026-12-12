import { describe, it, expect, vi, beforeEach, beforeAll } from 'vitest'
import { render, screen, fireEvent, waitFor } from '@testing-library/react'
import { LanguageProvider } from '../../state/LanguageContext'
import i18n from '../../i18n'
import { TableImportDialog } from './TableImportDialog'
import { WriteGuardProvider } from './WriteUnlockModal'

const importPreview=vi.fn(), importTable=vi.fn(), tableStructure=vi.fn(), dialogOpen=vi.fn(), unlockWrites=vi.fn()
vi.mock('../../services/db',()=>({
  importPreview:(...a:unknown[])=>importPreview(...a),importTable:(...a:unknown[])=>importTable(...a),
  tableStructure:(...a:unknown[])=>tableStructure(...a),unlockWrites:(...a:unknown[])=>unlockWrites(...a),
  dbErrKind:(e:unknown)=>typeof e==='object'&&e!==null&&'kind' in e?String((e as {kind?:unknown}).kind):null,
  dbErrMsg:(e:unknown)=>e instanceof Error?e.message:typeof e==='object'&&e!==null&&'message' in e?String((e as {message?:unknown}).message):String(e),
}))
vi.mock('@tauri-apps/plugin-dialog',()=>({open:(...a:unknown[])=>dialogOpen(...a)}))
const wrap=(ui:React.ReactNode)=>render(<LanguageProvider>{ui}</LanguageProvider>)
const next=()=>fireEvent.click(screen.getByTestId('dbflow-next'))

describe('TableImportDialog',()=>{
  beforeAll(async()=>{await i18n.changeLanguage('en')})
  beforeEach(()=>{
    importPreview.mockReset();importTable.mockReset();tableStructure.mockReset();dialogOpen.mockReset();unlockWrites.mockReset()
    tableStructure.mockResolvedValue({comment:'',indexes:[],fks:[],columns:[
      {name:'user_id',type:'int',nullable:false,default:null,key:'PK',extra:'',comment:''},
      {name:'display_name',type:'text',nullable:true,default:null,key:'',extra:'',comment:''},
    ]})
  })
  it('previews, reviews the mapping, and imports exactly the mapped pairs',async()=>{
    dialogOpen.mockResolvedValue('/data/users.csv')
    importPreview.mockResolvedValue({fileName:'users.csv',fileType:'csv',sourceFingerprint:'a'.repeat(64),parseOptions:{delimiter:',',headerRow:1,dataStartRow:2,trimValues:false,emptyStringAsNull:true},sizeBytes:100,columns:['user_id','display_name'],rows:[['1','Ada'],['2','Linus']],totalRows:2,truncated:false})
    importTable.mockResolvedValue({rowsImported:2,totalRows:2})
    wrap(<TableImportDialog connId="c1" schema="public" table="users" onClose={()=>{}} />)
    expect(screen.getByTestId('dbflow-next')).toBeDisabled()
    fireEvent.click(screen.getByRole('button',{name:'Choose file'}));await screen.findByText('Ada')
    next();expect(screen.getByLabelText('Map user_id')).toHaveValue('user_id');expect(screen.getByLabelText('Map display_name')).toHaveValue('display_name')
    next();const run=screen.getByRole('button',{name:/Import 2 column/i});expect(run).toBeEnabled();fireEvent.click(run)
    await waitFor(()=>expect(importTable).toHaveBeenCalledTimes(1))
    expect(importTable).toHaveBeenCalledWith({connId:'c1',schema:'public',table:'users',filePath:'/data/users.csv',mode:'append',sourceFingerprint:'a'.repeat(64),parseOptions:{delimiter:',',headerRow:1,dataStartRow:2,trimValues:false,emptyStringAsNull:true},mappings:[{sourceColumn:'user_id',targetColumn:'user_id'},{sourceColumn:'display_name',targetColumn:'display_name'}]})
    expect(await screen.findByText(/Imported 2 row/i)).toBeInTheDocument()
  })
  it('skips unmapped columns and requires exact target confirmation for replacement',async()=>{
    dialogOpen.mockResolvedValue('/data/x.csv')
    importPreview.mockResolvedValue({fileName:'x.csv',fileType:'csv',sourceFingerprint:'a'.repeat(64),parseOptions:{delimiter:',',headerRow:1,dataStartRow:2,trimValues:false,emptyStringAsNull:true},sizeBytes:50,columns:['user_id','junk'],rows:[['1','z']],totalRows:1,truncated:false})
    importTable.mockResolvedValue({rowsImported:1,totalRows:1})
    wrap(<TableImportDialog connId="c1" schema="public" table="users" onClose={()=>{}} />)
    fireEvent.click(screen.getByRole('button',{name:'Choose file'}));await screen.findByText('z');next()
    expect(screen.getByLabelText('Map junk')).toHaveValue('')
    fireEvent.click(screen.getByRole('button',{name:'Replace existing rows'}));next()
    const run=screen.getByRole('button',{name:/Import 1 column/i});expect(run).toBeDisabled();expect(importTable).not.toHaveBeenCalled()
    fireEvent.change(screen.getByRole('textbox',{name:/Type users to confirm/i}),{target:{value:'users'}});fireEvent.click(run)
    await waitFor(()=>expect(importTable).toHaveBeenCalledTimes(1))
    expect(importTable.mock.calls[0][0]).toMatchObject({mode:'truncate',allowDestructive:true,mappings:[{sourceColumn:'user_id',targetColumn:'user_id'}]})
  })
  it('offers Excel extensions in the file picker',async()=>{
    dialogOpen.mockResolvedValue(null)
    wrap(<TableImportDialog connId="c1" table="users" onClose={()=>{}} />)
    fireEvent.click(screen.getByRole('button',{name:'Choose file'}));await waitFor(()=>expect(dialogOpen).toHaveBeenCalledTimes(1))
    expect(dialogOpen.mock.calls[0][0].filters[0].extensions).toEqual(expect.arrayContaining(['csv','tsv','json','xlsx','xlsm','xls']))
  })
  it('surfaces a preview error without writing',async()=>{
    dialogOpen.mockResolvedValue('/data/bad.xlsx');importPreview.mockRejectedValue(new Error('Excel import not supported'))
    wrap(<TableImportDialog connId="c1" table="users" onClose={()=>{}} />)
    fireEvent.click(screen.getByRole('button',{name:'Choose file'}))
    expect(await screen.findByText(/Excel import not supported/)).toBeInTheDocument();expect(importTable).not.toHaveBeenCalled()
  })
  it('keeps strict 4-step wizard, supports encoding/new-table/conflict/continue-on-error and error CSV export with no second run button',async()=>{
    dialogOpen.mockResolvedValue('/data/orders_gbk.csv')
    const basePreview={
      fileName:'orders_gbk.csv',fileType:'csv',sourceFingerprint:'c'.repeat(64),
      parseOptions:{delimiter:',',headerRow:1,dataStartRow:2,trimValues:false,emptyStringAsNull:true},
      sizeBytes:120,columns:['id','amount'],rows:[['1','99.5'],['2','bad']],totalRows:2,truncated:false,
      inferredColumns:[
        {name:'id',inferredType:'integer',sqlType:'INTEGER',nullable:false},
        {name:'amount',inferredType:'text',sqlType:'TEXT',nullable:false},
      ],
    }
    importPreview
      .mockResolvedValueOnce(basePreview)
      .mockResolvedValueOnce({...basePreview,sourceFingerprint:'d'.repeat(64),parseOptions:{...basePreview.parseOptions,encoding:'gb18030'}})
    importTable.mockResolvedValue({
      rowsImported:1,totalRows:2,rowsFailed:1,rowsSkipped:0,
      errorRows:[{rowNumber:2,error:'invalid integer',values:['2','bad']}],
      errorRowsTruncated:false,errorCsvContent:'row_number,error,id,amount\n2,invalid integer,2,bad\n',
    })
    wrap(<TableImportDialog connId="c1" schema="public" table="users" onClose={()=>{}} />)
    // Strictly 4 steps (§0.2B #7)
    expect(document.querySelectorAll('.db-file-flow-steps li')).toHaveLength(4)
    fireEvent.click(screen.getByRole('button',{name:'Choose file'}))
    await screen.findByText('99.5')
    // Encoding select is rendered in Step 1 and re-previews cleanly with gb18030
    const encSelect=screen.getByTestId('dbimport-encoding')
    expect(encSelect).toBeInTheDocument()
    fireEvent.change(encSelect,{target:{value:'gb18030'}})
    fireEvent.click(screen.getByRole('button',{name:'Update preview'}))
    await screen.findByText('99.5')
    expect(importPreview).toHaveBeenLastCalledWith('/data/orders_gbk.csv',expect.objectContaining({encoding:'gb18030'}))
    next()
    // Step 2: switch to Create new table mode -> DDL preview renders, then back to existing with conflict strategy + continue on error
    fireEvent.click(screen.getByTestId('dbimport-mode-create'))
    expect(screen.getByTestId('dbimport-new-table-name')).toBeInTheDocument()
    expect(screen.getByTestId('dbimport-ddl-preview')).toBeInTheDocument()
    fireEvent.click(screen.getByTestId('dbimport-mode-existing'))
    fireEvent.change(screen.getByLabelText('Map id'),{target:{value:'user_id'}})
    fireEvent.change(screen.getByLabelText('Map amount'),{target:{value:'display_name'}})
    fireEvent.change(screen.getByTestId('dbimport-conflict-strategy'),{target:{value:'skip'}})
    fireEvent.click(screen.getByTestId('dbimport-continue-on-error'))
    next()
    fireEvent.click(screen.getByTestId('dbimport-run'))
    await screen.findByTestId('dbimport-export-errors')
    expect(importTable.mock.calls[0][0]).toMatchObject({conflictStrategy:'skip',continueOnError:true,sourceFingerprint:'d'.repeat(64)})
    // Step 4 MUST NEVER render a second run button
    expect(screen.queryByTestId('dbimport-run')).not.toBeInTheDocument()
  })

  it('guards import execution via useWriteGuard on ReadOnlyBlocked and retries after unlock', async () => {
    dialogOpen.mockResolvedValue('/data/users.csv')
    importPreview.mockResolvedValue({
      fileName: 'users.csv', fileType: 'csv', sourceFingerprint: 'a'.repeat(64),
      parseOptions: { delimiter: ',', headerRow: 1, dataStartRow: 2, trimValues: false, emptyStringAsNull: true },
      sizeBytes: 100, columns: ['user_id', 'display_name'], rows: [['1', 'Ada']], totalRows: 1, truncated: false,
    })
    importTable
      .mockRejectedValueOnce({ kind: 'ReadOnlyBlocked', message: 'connection is read-only' })
      .mockResolvedValueOnce({ rowsImported: 1, totalRows: 1 })
    unlockWrites.mockResolvedValue({
      connId: 'ro-imp', readOnly: true, isProduction: true, unlocked: true,
      remainingSecs: 900, expiresAtUnixMs: Date.now() + 900_000, reason: null, auditId: 'u-imp',
    })

    render(
      <LanguageProvider>
        <WriteGuardProvider>
          <TableImportDialog connId="ro-imp" schema="public" table="users" onClose={() => {}} />
        </WriteGuardProvider>
      </LanguageProvider>,
    )
    fireEvent.click(screen.getByRole('button', { name: 'Choose file' }))
    await screen.findByText('Ada')
    next()
    next()
    fireEvent.click(screen.getByTestId('dbimport-run'))
    expect(await screen.findByTestId('modal-unlock')).toBeInTheDocument()
    fireEvent.click(screen.getByTestId('unlock-confirm-btn'))
    expect(await screen.findByText(/Imported 1 row/i)).toBeInTheDocument()
    expect(unlockWrites).toHaveBeenCalledTimes(1)
    expect(importTable).toHaveBeenCalledTimes(2)
  })
})
