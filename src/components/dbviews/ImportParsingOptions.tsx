import {useTranslation} from 'react-i18next'
import type {ImportParseOptions} from '../../services/db'

const ENCODINGS = [
  ['utf-8', 'UTF-8'],
  ['gbk', 'GBK'],
  ['gb18030', 'GB18030'],
  ['utf-16le', 'UTF-16LE'],
  ['shift_jis', 'Shift_JIS'],
] as const

export function ImportParsingOptions({
  value,
  onChange,
  busy,
  fileType,
  sheetNames,
}: {
  value: ImportParseOptions
  onChange: (v: ImportParseOptions) => void
  busy: boolean
  fileType?: string
  sheetNames?: string[]
}) {
  const {t}=useTranslation()
  const isExcel = value.delimiter === undefined || fileType === 'xlsx' || fileType === 'xlsm' || fileType === 'xls'
  return <section aria-label={t('dbimport.parsing')}>
    <h3>{t('dbimport.parsing')}</h3>
    <div className="db-flow-fields">
      {!isExcel && (
        <label>{t('dbImportV2.encoding')}<select data-testid="dbimport-encoding" disabled={busy} value={(value.encoding ?? 'utf-8').toLowerCase()} onChange={e=>{
          const next={...value}
          if (e.target.value === 'utf-8') delete next.encoding
          else next.encoding = e.target.value
          onChange(next)
        }}>
          {ENCODINGS.map(([v, label])=><option key={v} value={v}>{label}</option>)}
        </select></label>
      )}
      {!isExcel && (
        <label>{t('dbimport.delimiter')}<select data-testid="dbimport-delimiter" disabled={busy} value={value.delimiter ?? ','} onChange={e=>onChange({...value,delimiter:e.target.value})}>
          {[[',','comma'],['\t','tab'],[';','semicolon'],['|','pipe']].map(([v,k])=><option key={k} value={v}>{t(`dbimport.${k}`)}</option>)}
        </select></label>
      )}
      {isExcel && sheetNames && sheetNames.length > 0 && (
        <label>{t('dbImportV2.sheet')}<select data-testid="dbimport-sheet" disabled={busy} value={value.sheetName ?? sheetNames[0]} onChange={e=>onChange({...value,sheetName:e.target.value})}>
          {sheetNames.map(name=><option key={name} value={name}>{name}</option>)}
        </select></label>
      )}
      <label>{t('dbimport.headerRow')}<input type="number" disabled={busy} min={0} max={1_000_000} step={1} value={Number.isFinite(value.headerRow)?value.headerRow:''} onChange={e=>{
        const headerRow=e.target.value===''?NaN:Number(e.target.value)
        onChange({...value,headerRow,dataStartRow:headerRow+1})
      }}/></label>
      <label>{t('dbimport.dataStartRow')}<input type="number" disabled={busy} min={1} max={1_000_001} step={1} value={Number.isFinite(value.dataStartRow)?value.dataStartRow:''} onChange={e=>onChange({...value,dataStartRow:e.target.value===''?NaN:Number(e.target.value)})}/></label>
      <label>{t('dbImportV2.endRow')}<input type="number" data-testid="dbimport-end-row" disabled={busy} min={1} max={10_000_000} step={1} placeholder={t('dbImportV2.endRowPlaceholder')} value={value.endRow!==undefined&&Number.isFinite(value.endRow)?value.endRow:''} onChange={e=>{
        const next={...value}
        if (e.target.value==='') delete next.endRow
        else next.endRow=Number(e.target.value)
        onChange(next)
      }}/></label>
    </div>
    <div className="db-flow-fields">
      <label className="db-import-check"><input type="checkbox" disabled={busy} checked={value.trimValues} onChange={e=>onChange({...value,trimValues:e.target.checked})}/>{t('dbimport.trim')}</label>
      <label className="db-import-check"><input type="checkbox" disabled={busy} checked={!value.emptyStringAsNull} onChange={e=>onChange({...value,emptyStringAsNull:!e.target.checked})}/>{t('dbimport.keepEmpty')}</label>
    </div>
    <p className="db-flow-muted">{t('dbimport.recordHint')}</p>
  </section>
}

export function ImportParsingSummary({value}:{value:ImportParseOptions}) {
  const {t}=useTranslation()
  const separator=value.delimiter!==undefined?{',':'comma','\t':'tab',';':'semicolon','|':'pipe'}[value.delimiter]:undefined
  const headParts: string[] = []
  if (value.sheetName) headParts.push(t('dbImportV2.sheetSummary', { sheet: value.sheetName }))
  if (value.delimiter !== undefined) {
    headParts.push(separator ? t(`dbimport.${separator}`) : value.delimiter)
    if (value.encoding) headParts.push(t('dbImportV2.encodingSummary', { encoding: value.encoding.toUpperCase() }))
  }
  headParts.push(value.headerRow === 0 ? t('dbimport.noHeader') : t('dbimport.headerSummary', { row: value.headerRow }))
  headParts.push(t('dbimport.dataSummary', { row: value.dataStartRow }))
  if (value.endRow !== undefined) headParts.push(t('dbImportV2.endRowSummary', { row: value.endRow }))
  return <p className="db-flow-notice">{t('dbimport.parsing')}: {headParts.join(' · ')}<br/>
    {value.trimValues?t('dbimport.trim'):t('dbimport.keepWhitespace')} · {value.emptyStringAsNull?t('dbimport.emptyNull'):t('dbimport.keepEmpty')}
  </p>
}
