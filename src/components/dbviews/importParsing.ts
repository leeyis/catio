import type {ImportParseOptions, ImportPreview} from '../../services/db'

const VALID_ENCODINGS = new Set(['utf-8', 'gbk', 'gb18030', 'utf-16le', 'shift_jis'])

export function isExcelImportPath(path?: string | null): boolean {
  return !!path && /\.(xlsx|xlsm|xls)$/i.test(path)
}

export function isDelimitedImportPath(path?: string | null): boolean {
  return !!path && /\.(csv|tsv)$/i.test(path)
}

export function defaultImportOptions(path: string): ImportParseOptions | undefined {
  if (!isDelimitedImportPath(path)) return undefined
  return {delimiter:/\.tsv$/i.test(path)?'\t':',',headerRow:1,dataStartRow:2,trimValues:false,emptyStringAsNull:true}
}

export function defaultExcelImportOptions(sheetName?: string): ImportParseOptions {
  return {
    headerRow: 1,
    dataStartRow: 2,
    trimValues: false,
    emptyStringAsNull: true,
    ...(sheetName ? { sheetName } : {}),
  }
}

export function validImportOptions(o?: ImportParseOptions): boolean {
  if (!o) return true
  const isExcel = o.delimiter === undefined
  const delimiterOk = isExcel
    ? o.encoding === undefined
    : typeof o.delimiter==='string' && o.delimiter.length===1 && o.delimiter.charCodeAt(0)<128 && !['\0','\r','\n','"'].includes(o.delimiter)
      && (o.encoding === undefined || VALID_ENCODINGS.has(o.encoding.toLowerCase()))
      && o.sheetName === undefined
  const endRowOk = o.endRow === undefined || (Number.isSafeInteger(o.endRow) && o.endRow >= o.dataStartRow && o.endRow <= 10_000_000)
  return delimiterOk && typeof o.trimValues==='boolean' && typeof o.emptyStringAsNull==='boolean'
    && Number.isSafeInteger(o.headerRow) && o.headerRow>=0 && o.headerRow<=1_000_000
    && Number.isSafeInteger(o.dataStartRow) && o.dataStartRow>o.headerRow && o.dataStartRow<=1_000_001
    && endRowOk
}

/** A legacy server must not silently ignore options selected in the new UI. */
export function importPreviewMatches(preview: ImportPreview, options?: ImportParseOptions): boolean {
  if (!preview || !/^[a-f0-9]{64}$/.test(preview.sourceFingerprint ?? '')) return false
  const actual=preview.parseOptions
  if (!options) return actual==null
  if (!actual || !validImportOptions(actual)) return false
  const keys: (keyof ImportParseOptions)[] = ['delimiter', 'headerRow', 'dataStartRow', 'trimValues', 'emptyStringAsNull', 'encoding', 'sheetName', 'endRow']
  return keys.every(k => {
    if (k === 'encoding') {
      return (actual.encoding ?? 'utf-8').toLowerCase() === (options.encoding ?? 'utf-8').toLowerCase()
    }
    return (actual[k] ?? undefined) === (options[k] ?? undefined)
  })
}

export function mapImportByPosition(source: string[], target: string[]): Record<string,string> {
  return Object.fromEntries(source.map((name,index)=>[name,target[index]??'']))
}
