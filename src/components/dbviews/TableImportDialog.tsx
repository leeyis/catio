import { useEffect, useMemo, useRef, useState } from 'react'
import { useTranslation } from 'react-i18next'
import { useReportDatabaseWork } from '../../state/databaseDraftWork'
import { useActiveDbConnections, useDbConnections } from '../../state/dbConnections'
import { Icon } from '../Icon'
import { Btn } from '../atoms'
import { useWriteGuard } from './WriteUnlockModal'
import * as dbApi from '../../services/db'
import {
  importPreview, importTable, importPreviewBytes, importTableBytes,
  tableStructure, dbErrMsg,
  type ImportPreview, type BrowserImportFile, type ImportSummary, type ImportParseOptions,
  type ImportTargetMode, type ImportConflictStrategy, type InferredColumn,
} from '../../services/db'

function optionalDbFn<K extends keyof typeof dbApi>(key: K): (typeof dbApi)[K] | undefined {
  try {
    const fn = dbApi[key]
    return typeof fn === 'function' ? fn : undefined
  } catch {
    return undefined
  }
}
import { isServer, isTauri } from '../../services/transport'
import { autoMapImportColumns, engineSupportsImportTransaction } from './tableImport'
import { DatabaseFileFlow } from './DatabaseFileFlow'
import {
  defaultImportOptions, defaultExcelImportOptions, validImportOptions,
  importPreviewMatches, mapImportByPosition,
} from './importParsing'
import { ImportParsingOptions, ImportParsingSummary } from './ImportParsingOptions'

export interface TableImportDialogProps {
  connId: string
  connName?: string
  schema?: string
  table: string
  engine?: string
  transactions?: boolean
  readOnly?: boolean
  isProduction?: boolean
  savePassword?: boolean
  onClose: () => void
  onImported?: (rowsImported: number) => void
}

function sanitizeTableStem(fileName: string): string {
  const stem = fileName.replace(/\.[^.]+$/, '').replace(/[^A-Za-z0-9_]+/g, '_').replace(/^_+|_+$/g, '')
  if (!stem) return 'imported_table'
  return /^[0-9]/.test(stem) ? `t_${stem}` : stem
}

function quoteIdentLocal(name: string, engine?: string): string {
  const e = (engine ?? '').toLowerCase()
  if (e === 'mysql' || e === 'mariadb' || e === 'clickhouse') return `\`${name.replace(/`/g, '``')}\``
  if (e === 'mssql' || e === 'sqlserver') return `[${name.replace(/]/g, ']]')}]`
  return `"${name.replace(/"/g, '""')}"`
}

function formatLocalCreateTableDdl(
  engine: string | undefined,
  schema: string | undefined,
  tableName: string,
  cols: InferredColumn[],
): string {
  const cleanName = tableName.trim() || 'imported_table'
  const qual = schema?.trim()
    ? `${quoteIdentLocal(schema.trim(), engine)}.${quoteIdentLocal(cleanName, engine)}`
    : quoteIdentLocal(cleanName, engine)
  const defs = cols.map(c =>
    `  ${quoteIdentLocal(c.name.trim() || 'col', engine)} ${c.sqlType.trim() || 'TEXT'}${c.nullable ? '' : ' NOT NULL'}`
  )
  return `CREATE TABLE ${qual} (\n${defs.join(',\n')}\n);`
}

function csvEscapeCell(val: unknown): string {
  const text = val == null ? '' : typeof val === 'object' ? JSON.stringify(val) : String(val)
  if (/[",\r\n]/.test(text)) return `"${text.replace(/"/g, '""')}"`
  return text
}

function buildFallbackErrorCsv(summary: ImportSummary, sourceColumns: string[]): string {
  if (summary.errorCsvContent) return summary.errorCsvContent
  const header = ['row_number', 'error', ...sourceColumns].map(csvEscapeCell).join(',')
  const lines = (summary.errorRows ?? []).map(r =>
    [r.rowNumber, r.error, ...r.values].map(csvEscapeCell).join(',')
  )
  return `${[header, ...lines].join('\r\n')}\r\n`
}

function triggerDownloadUrl(url: string, fileName: string) {
  const a = document.createElement('a')
  a.href = url
  a.download = fileName
  document.body.appendChild(a)
  a.click()
  a.remove()
}

function triggerBlobDownload(content: string, fileName: string) {
  const blob = new Blob([content], { type: 'text/csv;charset=utf-8' })
  const url = URL.createObjectURL(blob)
  triggerDownloadUrl(url, fileName)
  setTimeout(() => URL.revokeObjectURL(url), 1000)
}

export function TableImportDialog(props: TableImportDialogProps) {
  // Target changes invalidate the entire review, file preparation and late callbacks.
  return <TableImportFlow key={JSON.stringify([props.connId, props.schema ?? '', props.table, props.engine])} {...props}/>
}

function TableImportFlow({ connId, connName, schema, table, engine, transactions, readOnly, isProduction, savePassword, onClose, onImported }: TableImportDialogProps) {
  const { t } = useTranslation()
  const guard = useWriteGuard()
  const active = useActiveDbConnections()
  const profiles = useDbConnections()
  const activeConn = active.find(c => c.connId === connId)
  const connProfile = activeConn ? profiles.find(p => p.id === activeConn.profileId) : undefined
  const connectionName = connName ?? activeConn?.name ?? connId
  const resolvedReadOnly = readOnly ?? (connProfile?.readOnly ? true : undefined)
  const resolvedIsProduction = isProduction ?? (connProfile?.isProduction ? true : undefined)
  const resolvedSavePassword = savePassword ?? connProfile?.savePassword
  const noRollback = !(transactions ?? engineSupportsImportTransaction(engine))
  const [step, setStep] = useState(0)
  const [filePath, setFilePath] = useState<string | null>(null)
  const [preview, setPreview] = useState<ImportPreview | null>(null)
  const [parseOptions, setParseOptions] = useState<ImportParseOptions>()
  const [webFile, setWebFile] = useState<BrowserImportFile | null>(null)
  const fileInput = useRef<HTMLInputElement>(null)
  const [targetColumns, setTargetColumns] = useState<{name:string;type:string;key?:string}[]>([])
  const [metadata, setMetadata] = useState<'loading'|'ready'|'error'>('loading')
  const [metadataError, setMetadataError] = useState(''), [reload, setReload] = useState(0)
  const [mapping, setMapping] = useState<Record<string,string>>(()=>Object.create(null))
  const [mode, setMode] = useState<'append'|'truncate'>('append')
  const [targetMode, setTargetMode] = useState<ImportTargetMode>('existing')
  const [newTableName, setNewTableName] = useState('')
  const [createColumns, setCreateColumns] = useState<InferredColumn[]>([])
  const [ddlPreview, setDdlPreview] = useState('')
  const [ddlLoading, setDdlLoading] = useState(false)
  const [conflictStrategy, setConflictStrategy] = useState<ImportConflictStrategy>('abort')
  const [conflictKeys, setConflictKeys] = useState<string[]>([])
  const [continueOnError, setContinueOnError] = useState(false)
  const [confirmation, setConfirmation] = useState('')
  const [busy, setBusy] = useState(false), lock = useRef(false), generation = useRef(0)
  const [cancelling, setCancelling] = useState(false), opIdRef = useRef<string | null>(null)
  const [err, setErr] = useState<string | null>(null)
  const [summary, setSummary] = useState<ImportSummary | null>(null)
  const [refreshError, setRefreshError] = useState<string | null>(null)

  const displayTable = targetMode === 'createNewTable' && newTableName.trim() ? newTableName.trim() : table
  const target = `${connectionName} · ${schema ? `${schema}.` : ''}${displayTable}`

  useEffect(() => () => { generation.current++ }, [])
  useReportDatabaseWork('import', !!filePath && step !== 3, busy)

  useEffect(() => {
    let alive = true
    setMetadata('loading'); setMetadataError(''); setTargetColumns([])
    tableStructure(connId, schema ?? '', table).then(st => {
      if (alive) {
        setTargetColumns(st.columns)
        const pks = st.columns.filter(c => c.key === 'PK').map(c => c.name)
        setConflictKeys(pks)
        setMetadata('ready')
      }
    }).catch(e => { if (alive) { setMetadata('error'); setMetadataError(dbErrMsg(e)) } })
    return () => { alive = false }
  }, [connId, schema, table, reload])

  useEffect(() => {
    if (!preview) return
    setMapping(autoMapImportColumns(preview.columns, targetColumns.map(c => c.name)))
  }, [preview, targetColumns])

  useEffect(() => {
    if (!preview) return
    setNewTableName(prev => prev || sanitizeTableStem(preview.fileName))
    const cols: InferredColumn[] = preview.inferredColumns?.length
      ? preview.inferredColumns.map(c => ({ ...c }))
      : preview.columns.map(name => ({ name, inferredType: 'text', sqlType: 'TEXT', nullable: true }))
    setCreateColumns(cols)
  }, [preview])

  const localDdl = useMemo(
    () => formatLocalCreateTableDdl(engine, schema, newTableName, createColumns),
    [engine, schema, newTableName, createColumns],
  )

  useEffect(() => {
    if (targetMode !== 'createNewTable' || !createColumns.length) {
      setDdlPreview('')
      setDdlLoading(false)
      return
    }
    setDdlPreview(localDdl)
    const previewDdlFn = optionalDbFn('previewImportDdl')
    if (!previewDdlFn || (!isTauri() && !isServer()) || !newTableName.trim()) {
      setDdlLoading(false)
      return
    }
    let alive = true
    setDdlLoading(true)
    previewDdlFn({ connId, schema, table: newTableName.trim(), columns: createColumns })
      .then(sql => { if (alive && typeof sql === 'string' && sql.trim()) setDdlPreview(sql) })
      .catch(() => { /* keep dialect fallback DDL */ })
      .finally(() => { if (alive) setDdlLoading(false) })
    return () => { alive = false }
  }, [targetMode, connId, schema, newTableName, createColumns, localDdl])

  const binaryCells = useMemo(() => new Set((preview?.binaryCells ?? []).map(([r,c]) => `${r}:${c}`)), [preview])
  const pairs = (preview?.columns ?? []).map(sourceColumn => ({sourceColumn, targetColumn: mapping[sourceColumn] ?? ''})).filter(m => m.targetColumn.trim() !== '')
  const createPairs = (preview?.columns ?? []).map((sourceColumn, idx) => ({
    sourceColumn,
    targetColumn: createColumns[idx]?.name?.trim() ?? sourceColumn,
  })).filter(m => m.targetColumn !== '')

  const effectivePairs = targetMode === 'createNewTable' ? createPairs : pairs
  const sourceUnique = !preview || new Set(preview.columns).size === preview.columns.length
  const mappingProblem = !sourceUnique ? t('dbflow.duplicateSource')
    : new Set(pairs.map(p => p.targetColumn)).size !== pairs.length ? t('dbflow.duplicateTarget')
    : pairs.some(p => !targetColumns.some(c => c.name === p.targetColumn)) ? t('dbflow.unknownTarget')
    : pairs.length === 0 ? t('dbflow.noMapping') : null

  const mappedTargetNames = useMemo(() => new Set(pairs.map(p => p.targetColumn)), [pairs])
  const activeConflictKeys = useMemo(
    () => conflictKeys.filter(k => mappedTargetNames.has(k)),
    [conflictKeys, mappedTargetNames],
  )
  const upsertKeyProblem = targetMode === 'existing' && conflictStrategy === 'upsert' && activeConflictKeys.length === 0
    ? t('dbImportV2.conflictKeysRequired')
    : null

  const newTableTrimmed = newTableName.trim()
  const newTableValid = /^[A-Za-z_][A-Za-z0-9_$]*$/.test(newTableTrimmed)
    && createColumns.length > 0
    && createColumns.every(c => c.name.trim() !== '' && c.sqlType.trim() !== '')
    && new Set(createColumns.map(c => c.name.trim().toLowerCase())).size === createColumns.length

  const sourceReady = !!preview && metadata === 'ready' && targetColumns.length > 0 && sourceUnique
  const mappingReady = targetMode === 'createNewTable'
    ? sourceReady && newTableValid
    : sourceReady && !mappingProblem && !upsertKeyProblem && (mode !== 'truncate' || !noRollback)
  const canRun = targetMode === 'createNewTable'
    ? mappingReady
    : mappingReady && (mode !== 'truncate' || confirmation === table)

  const excelSheetNames = preview?.sheetNames
  const showParsingOptions = !!parseOptions || (excelSheetNames !== undefined && excelSheetNames.length > 0)
  const effectiveParseOptions = parseOptions ?? (excelSheetNames?.length ? defaultExcelImportOptions(preview?.activeSheet ?? excelSheetNames[0]) : undefined)

  function close() { if (!lock.current) onClose() }

  async function prepare(read: () => Promise<{path:string;web?:BrowserImportFile} | null>, requested?: ImportParseOptions) {
    if (lock.current || step !== 0) return
    lock.current = true; setBusy(true); setErr(null)
    const token = ++generation.current
    try {
      const source = await read()
      if (token !== generation.current || !source) return
      // Keep the selected bytes/path after parse failure, so settings can be corrected.
      const options = requested ?? defaultImportOptions(source.path)
      setFilePath(source.path); setWebFile(source.web ?? null); setPreview(null); setParseOptions(options)
      setMapping(Object.create(null)); setConfirmation(''); setSummary(null); setNewTableName('')
      if (!validImportOptions(options)) throw new Error(t('dbimport.invalidOptions'))
      const result = source.web ? await importPreviewBytes(source.web, options) : await importPreview(source.path, options)
      if (token !== generation.current) return
      if (!importPreviewMatches(result, options)) throw new Error(t('dbimport.incompatiblePreview'))
      setPreview(result)
    } catch (error) {
      if (token === generation.current) { setPreview(null); setErr(dbErrMsg(error)) }
    } finally {
      if (token === generation.current) { lock.current = false; setBusy(false) }
    }
  }

  function changeParsing(options: ImportParseOptions) {
    if (lock.current || step !== 0) return
    generation.current++; setParseOptions(options); setPreview(null); setMapping(Object.create(null)); setConfirmation(''); setErr(null)
  }

  function reloadPreview() {
    if (!filePath || !validImportOptions(parseOptions)) return
    void prepare(async()=>({path:filePath,...(webFile?{web:webFile}:{})}), parseOptions)
  }

  function pickFile() {
    if (lock.current) return
    if (isServer()) { fileInput.current?.click(); return }
    void prepare(async () => {
      const { open } = await import('@tauri-apps/plugin-dialog')
      const picked = await open({ multiple:false, filters:[{name:t('dbviews.importFileFilter'),extensions:['csv','tsv','json','xlsx','xlsm','xls']}] })
      const path = Array.isArray(picked) ? picked[0] : picked
      if (!path) return null
      return {path}
    })
  }

  function pickBrowserFile(file?: File) {
    if (!file) return
    void prepare(async () => {
      if (file.size > 8 * 1024 * 1024) throw new Error(t('dbviews.webImportLimit'))
      const bytes = new Uint8Array(await file.arrayBuffer())
      let binary = ''
      for (let offset = 0; offset < bytes.length; offset += 32768) binary += String.fromCharCode(...bytes.subarray(offset, offset + 32768))
      const web = {fileName:file.name, dataBase64:btoa(binary)}
      return {path:file.name, web}
    })
  }

  async function cancelImport() {
    const cancelFn = optionalDbFn('cancelDbTask')
    if (!opIdRef.current || cancelling || !cancelFn) return
    setCancelling(true)
    try { await cancelFn(opIdRef.current) }
    catch { /* backend will finish or fail naturally */ }
  }

  async function runImport() {
    if (lock.current || step !== 2 || !canRun || !filePath || !preview) return
    lock.current = true; setBusy(true); setErr(null); setCancelling(false)
    const token = ++generation.current
    const canTrackOp = !!optionalDbFn('cancelDbTask') && (isTauri() || isServer())
    const operationId = canTrackOp
      ? (globalThis.crypto?.randomUUID?.() ?? `import-${Date.now()}-${Math.random().toString(36).slice(2)}`)
      : undefined
    opIdRef.current = operationId ?? null
    try {
      const effectiveTable = targetMode === 'createNewTable' ? newTableTrimmed : table
      const effectiveMode: 'append' | 'truncate' = targetMode === 'createNewTable' ? 'append' : mode
      const args = {
        connId,
        schema,
        table: effectiveTable,
        mappings: effectivePairs,
        mode: effectiveMode,
        parseOptions: preview.parseOptions ?? undefined,
        sourceFingerprint: preview.sourceFingerprint,
        ...(effectiveMode === 'truncate' ? { allowDestructive: true } : {}),
        ...(targetMode === 'createNewTable' ? { targetMode, createColumns } : {}),
        ...(targetMode === 'existing' && conflictStrategy !== 'abort' ? { conflictStrategy } : {}),
        ...(targetMode === 'existing' && conflictStrategy === 'upsert' ? { conflictKeys: activeConflictKeys } : {}),
        ...(continueOnError ? { continueOnError: true } : {}),
        ...(operationId ? { operationId } : {}),
      }
      const outcome = await guard.runGuarded(
        {
          connId,
          connName: connectionName,
          actionLabel: `${t('dbviews.importTitle')}: ${displayTable}`,
          risk: effectiveMode === 'truncate' ? 'high' : 'standard',
          readOnly: resolvedReadOnly,
          isProduction: resolvedIsProduction,
          savePassword: resolvedSavePassword,
        },
        async () => {
          setStep(3)
          return webFile ? await importTableBytes({ ...args, ...webFile }) : await importTable({ ...args, filePath })
        },
      )
      if (token !== generation.current) return
      if (!outcome.executed) {
        setStep(2)
        return
      }
      const result = outcome.result
      if (!Number.isSafeInteger(result?.rowsImported) || result!.rowsImported < 0) throw new Error(t('dbflow.noReceipt'))
      setSummary(result!)
      // Refresh failure must not turn a confirmed write into a retryable import failure.
      try { await onImported?.(result!.rowsImported) }
      catch (error) { if (token === generation.current) setRefreshError(dbErrMsg(error)) }
    } catch (error) { if (token === generation.current) { setStep(3); setErr(dbErrMsg(error)) } }
    finally {
      if (token === generation.current) {
        lock.current = false; setBusy(false); setCancelling(false); opIdRef.current = null
      }
    }
  }

  function exportErrorCsv() {
    if (!summary) return
    const fileName = `${displayTable}_import_errors.csv`
    if (summary.errorCsvDownloadUrl) {
      triggerDownloadUrl(summary.errorCsvDownloadUrl, fileName)
      return
    }
    const csv = buildFallbackErrorCsv(summary, preview?.columns ?? [])
    triggerBlobDownload(csv, fileName)
  }

  function toggleConflictKey(colName: string) {
    setConflictKeys(prev => prev.includes(colName) ? prev.filter(c => c !== colName) : [...prev, colName])
  }

  function updateInferredColumn(index: number, patch: Partial<InferredColumn>) {
    setCreateColumns(prev => prev.map((c, i) => i === index ? { ...c, ...patch } : c))
  }

  const hasErrorExport = !!summary && (
    !!summary.errorCsvDownloadUrl ||
    !!summary.errorCsvContent ||
    (summary.errorRows !== undefined && summary.errorRows.length > 0) ||
    (summary.rowsFailed ?? 0) > 0
  )

  const steps = [t('dbflow.source'), t('dbflow.mapping'), t('dbflow.review'), t('dbflow.receipt')]
  return <DatabaseFileFlow title={t('dbviews.importTitle')} target={target} steps={steps} step={step} busy={busy} onClose={close}
    footer={<>
      <Btn variant="ghost" disabled={busy} onClick={close}>{step === 3 ? t('dbviews.close') : t('dbviews.cancel')}</Btn>
      {step > 0 && step < 3 && <Btn variant="secondary" testId="dbflow-back" disabled={busy} onClick={() => { setStep(step-1); setConfirmation('') }}>{t('dbflow.back')}</Btn>}
      {step < 2 && <Btn variant="primary" testId="dbflow-next" disabled={busy || !(step === 0 ? sourceReady : mappingReady)} onClick={() => setStep(step+1)}>{t('dbflow.next')}</Btn>}
      {step === 2 && <Btn variant={targetMode === 'existing' && mode === 'truncate' ? 'danger' : 'primary'} testId="dbimport-run" icon="upload" disabled={busy || !canRun} onClick={runImport}>{t('dbviews.importApply',{count:effectivePairs.length})}</Btn>}
    </>}>
    {step === 0 && <>
      <h3>{t('dbflow.source')}</h3>
      <div className="db-flow-file"><Icon name="file" size={24}/><div><strong>{preview?.fileName ?? filePath?.split(/[\\/]/).pop() ?? t('dbflow.chooseSource')}</strong>
        <p className="db-flow-muted">{preview ? `${preview.fileType.toUpperCase()} · ${preview.sizeBytes} bytes · ${t('dbviews.importRowCount',{count:preview.totalRows})}` : t('dbviews.importSupported')}</p></div>
        <Btn size="sm" variant="secondary" icon="upload" onClick={pickFile} disabled={busy}>{t('dbviews.importChooseFile')}</Btn>
        {isServer() && <input ref={fileInput} type="file" hidden accept=".csv,.tsv,.json,.xlsx,.xlsm,.xls" data-testid="browser-import-file" onChange={e => { const file=e.currentTarget.files?.[0]; e.currentTarget.value=''; pickBrowserFile(file) }}/>}</div>
      <p className="db-flow-muted">{isServer() ? t('dbflow.webSource') : t('dbflow.desktopSource')}</p>
      {filePath && <div className="db-import-parsing">
        {showParsingOptions && effectiveParseOptions && (
          <ImportParsingOptions
            value={effectiveParseOptions}
            onChange={changeParsing}
            busy={busy}
            fileType={preview?.fileType}
            sheetNames={excelSheetNames}
          />
        )}
        {!validImportOptions(parseOptions) && <p role="alert" className="db-flow-notice" data-danger="true">{t('dbimport.invalidOptions')}</p>}
        {!preview && <p className="db-flow-muted">{t('dbimport.previewRequired')}</p>}
        <Btn size="sm" variant="secondary" disabled={busy || !validImportOptions(parseOptions)} onClick={reloadPreview}>{t('dbimport.updatePreview')}</Btn>
      </div>}
      {busy && <p role="status">{t('dbflow.preparing')}</p>}
      {metadata === 'loading' && <p role="status" className="db-flow-muted">{t('dbflow.loadingColumns')}</p>}
      {(metadata === 'error' || (metadata === 'ready' && !targetColumns.length)) && <div className="db-flow-notice" role="alert" data-danger="true">{metadataError || t('dbflow.noTargetColumns')} <Btn size="sm" disabled={busy} onClick={() => setReload(v=>v+1)}>{t('dbflow.reloadColumns')}</Btn></div>}
      {preview && <section><h3>{t('dbviews.importPreview')}</h3><p className="db-flow-muted">{t('dbflow.previewScope',{shown:preview.rows.length,total:preview.totalRows})}</p>
        <div className="db-flow-scroll"><table><thead><tr>{preview.columns.map((c,i)=><th key={i} className="mono">{c}</th>)}</tr></thead><tbody>{preview.rows.map((row,ri)=><tr key={ri}>{preview.columns.map((_,ci)=><td key={ci} className="mono"><span className="db-flow-cell">{row[ci] == null ? 'NULL' : row[ci] === '' ? t('dbflow.emptyString') : typeof row[ci] === 'object' ? JSON.stringify(row[ci]) : String(row[ci])}</span>{binaryCells.has(`${ri}:${ci}`) && <small> HEX</small>}</td>)}</tr>)}</tbody></table></div>
        {!sourceUnique && <p role="alert" className="db-flow-notice" data-danger="true">{t('dbflow.duplicateSource')}</p>}
      </section>}
      {err && <p role="alert" className="db-flow-notice" data-danger="true">{err}</p>}
    </>}
    {step === 1 && preview && <>
      <section>
        <h3>{t('dbImportV2.targetMode')}</h3>
        <div className="db-flow-mode">
          <button type="button" className="btn btn-secondary sm" data-testid="dbimport-mode-existing" aria-pressed={targetMode === 'existing'} onClick={() => { setTargetMode('existing'); setConfirmation('') }}>{t('dbImportV2.targetExisting')}</button>
          <button type="button" className="btn btn-secondary sm" data-testid="dbimport-mode-create" aria-pressed={targetMode === 'createNewTable'} onClick={() => { setTargetMode('createNewTable'); setConfirmation('') }}>{t('dbImportV2.targetCreateNew')}</button>
        </div>
      </section>
      {targetMode === 'existing' ? <>
        <section>
          <h3>{t('dbviews.importMapping')}</h3>
          <Btn size="sm" variant="secondary" onClick={()=>{setMapping(mapImportByPosition(preview.columns,targetColumns.map(c=>c.name)));setConfirmation('')}}>{t('dbimport.byPosition')}</Btn>
          <p className="db-flow-muted">{t('dbimport.positionHint')}</p>
          <div className="db-flow-scroll"><table className="db-flow-mapping"><thead><tr><th>{t('dbviews.importSourceColumn')}</th><th>{t('dbviews.importTargetColumn')}</th></tr></thead><tbody>
            {preview.columns.map(src=><tr key={src}><td className="mono">{src}</td><td><select aria-label={t('dbflow.mapColumn',{column:src})} value={mapping[src] ?? ''} onChange={e=>setMapping(m=>({...m,[src]:e.target.value}))}>
              <option value="">{t('dbviews.importSkipColumn')}</option>{targetColumns.map(c=><option key={c.name} value={c.name}>{c.name} · {c.type}</option>)}</select></td></tr>)}
          </tbody></table></div>
          <p className="db-flow-muted">{t('dbflow.mappingCount',{mapped:pairs.length,skipped:preview.columns.length-pairs.length})}</p>
          {mappingProblem && <p role="alert" className="db-flow-notice" data-danger="true">{mappingProblem}</p>}
        </section>
        <section>
          <h3>{t('dbviews.importMode')}</h3>
          <div className="db-flow-mode">{(['append','truncate'] as const).map(m=><button type="button" className="btn btn-secondary sm" key={m} aria-pressed={m === mode} onClick={()=>{setMode(m);setConfirmation('')}}>{m === 'append' ? t('dbviews.importModeAppend') : t('dbflow.replaceMode')}</button>)}</div>
          {mode === 'truncate' && <p className="db-flow-notice" data-danger="true">{noRollback ? t('dbviews.importAtomicUnavailable') : t('dbflow.replaceWarning')}</p>}
          <div className="db-flow-fields">
            <label>{t('dbImportV2.conflictStrategy')}
              <select data-testid="dbimport-conflict-strategy" value={conflictStrategy} onChange={e=>setConflictStrategy(e.target.value as ImportConflictStrategy)}>
                <option value="abort">{t('dbImportV2.conflictAbort')}</option>
                <option value="skip">{t('dbImportV2.conflictSkip')}</option>
                <option value="upsert">{t('dbImportV2.conflictUpsert')}</option>
              </select>
            </label>
          </div>
          {conflictStrategy === 'upsert' && (
            <div className="db-import-conflict-keys">
              <p className="db-flow-muted">{t('dbImportV2.conflictKeysHint')}</p>
              <div className="db-import-key-grid">
                {pairs.map(p => (
                  <label key={p.targetColumn} className="db-import-check">
                    <input type="checkbox" checked={conflictKeys.includes(p.targetColumn)} onChange={() => toggleConflictKey(p.targetColumn)}/>
                    <span className="mono">{p.targetColumn}</span>
                  </label>
                ))}
              </div>
              {upsertKeyProblem && <p role="alert" className="db-flow-notice" data-danger="true">{upsertKeyProblem}</p>}
            </div>
          )}
          <div className="db-flow-fields">
            <label className="db-import-check">
              <input type="checkbox" data-testid="dbimport-continue-on-error" checked={continueOnError} onChange={e=>setContinueOnError(e.target.checked)}/>
              {t('dbImportV2.continueOnError')}
            </label>
          </div>
        </section>
      </> : <>
        <section>
          <h3>{t('dbImportV2.inferredColumns')}</h3>
          <div className="db-flow-fields">
            <label>{t('dbImportV2.newTableName')}
              <input type="text" data-testid="dbimport-new-table-name" value={newTableName} placeholder={t('dbImportV2.newTableNamePlaceholder')} onChange={e=>setNewTableName(e.target.value)}/>
            </label>
          </div>
          {!newTableValid && <p role="alert" className="db-flow-notice" data-danger="true">{t('dbImportV2.newTableNameRequired')}</p>}
          <div className="db-flow-scroll" style={{ marginTop: 10 }}>
            <table className="db-import-inferred-table">
              <thead><tr><th>{t('dbImportV2.inferredColumnName')}</th><th>{t('dbImportV2.inferredSqlType')}</th><th>{t('dbImportV2.inferredNullable')}</th></tr></thead>
              <tbody>
                {createColumns.map((col, idx) => (
                  <tr key={idx}>
                    <td><input type="text" className="mono" value={col.name} onChange={e=>updateInferredColumn(idx, { name: e.target.value })}/></td>
                    <td><input type="text" className="mono" value={col.sqlType} onChange={e=>updateInferredColumn(idx, { sqlType: e.target.value })}/></td>
                    <td><label className="db-import-check"><input type="checkbox" checked={col.nullable} onChange={e=>updateInferredColumn(idx, { nullable: e.target.checked })}/></label></td>
                  </tr>
                ))}
              </tbody>
            </table>
          </div>
        </section>
        <section>
          <h3>{t('dbImportV2.ddlPreview')}</h3>
          {ddlLoading && <p className="db-flow-muted">{t('dbImportV2.ddlLoading')}</p>}
          <pre className="db-import-ddl-preview mono" data-testid="dbimport-ddl-preview">{ddlPreview || localDdl}</pre>
          <div className="db-flow-fields">
            <label className="db-import-check">
              <input type="checkbox" data-testid="dbimport-continue-on-error" checked={continueOnError} onChange={e=>setContinueOnError(e.target.checked)}/>
              {t('dbImportV2.continueOnError')}
            </label>
          </div>
        </section>
      </>}
    </>}
    {step === 2 && preview && <section data-testid="dbimport-review"><h3>{t('dbflow.review')}</h3>
      <dl className="db-flow-summary">
        <dt>{t('dbviews.importFile')}</dt><dd>{preview.fileName} · {preview.fileType.toUpperCase()}</dd>
        <dt>{t('dbflow.target')}</dt><dd className="mono">{target}</dd>
        <dt>{t('dbImportV2.targetMode')}</dt><dd>{targetMode === 'createNewTable' ? t('dbImportV2.targetCreateNew') : (mode === 'append' ? t('dbviews.importModeAppend') : t('dbflow.replaceMode'))}</dd>
        {targetMode === 'existing' && <>
          <dt>{t('dbImportV2.conflictStrategy')}</dt>
          <dd>{conflictStrategy === 'skip' ? t('dbImportV2.conflictSkip') : conflictStrategy === 'upsert' ? `${t('dbImportV2.conflictUpsert')} (${activeConflictKeys.join(', ')})` : t('dbImportV2.conflictAbort')}</dd>
        </>}
        <dt>{t('dbflow.rows')}</dt><dd>{preview.totalRows} · {continueOnError ? t('dbImportV2.continueOnErrorShort') : t('dbImportV2.abortOnErrorShort')}</dd>
        <dt>{t('dbviews.importMapping')}</dt><dd>{t('dbflow.mappingCount',{mapped:effectivePairs.length,skipped:preview.columns.length-effectivePairs.length})}</dd>
      </dl>
      {targetMode === 'createNewTable' ? (
        <pre className="db-import-ddl-preview mono" data-testid="dbimport-review-ddl">{ddlPreview || localDdl}</pre>
      ) : (
        <div className="db-flow-scroll"><table><tbody>{pairs.map(p=><tr key={p.sourceColumn}><td className="mono">{p.sourceColumn}</td><td aria-hidden="true">→</td><td className="mono">{p.targetColumn}</td></tr>)}</tbody></table></div>
      )}
      {preview.parseOptions && <ImportParsingSummary value={preview.parseOptions}/>}
      <p className="db-flow-muted">{t('dbimport.integrity')}</p>
      <p className="db-flow-notice">{t('dbflow.importBoundary')}</p>
      {!isServer() && <p className="db-flow-muted">{t('dbflow.desktopSource')}</p>}
      {targetMode === 'existing' && mode === 'truncate' && <><p className="db-flow-notice" data-danger="true">{t('dbflow.replaceWarning')}</p><label>{t('dbviews.importConfirmTable',{table})}<input aria-label={t('dbviews.importConfirmTable',{table})} value={confirmation} onChange={e=>setConfirmation(e.target.value)}/></label></>}
    </section>}
    {step === 3 && <section className="db-flow-receipt" data-testid="dbflow-receipt" data-error={!!err} aria-live="polite">
      <Icon name={busy ? 'loader' : err ? 'alert-triangle' : 'circle-check'} size={28}/>
      <h3>{summary ? t('dbviews.importDone',{count:summary.rowsImported}) : busy ? t('dbviews.importing') : t('dbflow.unconfirmed')}</h3>
      <p className="mono">{target}</p><p>{preview?.fileName}</p>
      {busy && <>
        <p className="db-flow-notice">{t('dbflow.waitReceipt')}</p>
        {opIdRef.current && !!optionalDbFn('cancelDbTask') && (
          <Btn variant="danger" size="sm" testId="dbimport-cancel" disabled={cancelling} onClick={cancelImport}>
            {t(cancelling ? 'dbImportV2.cancellingImport' : 'dbImportV2.cancelImport')}
          </Btn>
        )}
      </>}
      {err && <><p role="alert" className="db-flow-notice" data-danger="true">{err}</p><p className="db-flow-notice">{t('dbflow.checkTarget')}</p></>}
      {summary && <>
        {(summary.usedCopy || summary.createdTable) && (
          <div className="db-import-badges">
            {summary.createdTable && <span className="db-import-badge">{t('dbImportV2.createdTableBadge')}</span>}
            {summary.usedCopy && <span className="db-import-badge">{t('dbImportV2.usedCopyBadge')}</span>}
          </div>
        )}
        {((summary.rowsFailed ?? 0) > 0 || (summary.rowsSkipped ?? 0) > 0) && (
          <p className="db-flow-notice">
            {t('dbImportV2.errorRowsSummary', {
              imported: summary.rowsImported,
              skipped: summary.rowsSkipped ?? 0,
              failed: summary.rowsFailed ?? 0,
            })}
          </p>
        )}
        {summary.errorRowsTruncated && (
          <p className="db-flow-notice" data-danger="true">{t('dbImportV2.errorRowsTruncated')}</p>
        )}
        {summary.errorRows && summary.errorRows.length > 0 && (
          <div className="db-flow-scroll" style={{ marginTop: 10, maxHeight: 160 }}>
            <table>
              <thead><tr><th>{t('dbImportV2.errorRowNumber')}</th><th>{t('dbImportV2.errorReason')}</th></tr></thead>
              <tbody>
                {summary.errorRows.slice(0, 20).map((er, i) => (
                  <tr key={i}><td className="mono">#{er.rowNumber}</td><td>{er.error}</td></tr>
                ))}
              </tbody>
            </table>
          </div>
        )}
        {hasErrorExport && (
          <div className="db-import-receipt-actions">
            <Btn size="sm" variant="secondary" icon="download" testId="dbimport-export-errors" onClick={exportErrorCsv}>
              {t('dbImportV2.exportErrorCsv')}
            </Btn>
          </div>
        )}
        <p className="db-flow-muted">{t('dbflow.importReceiptHint')}</p>
      </>}
      {refreshError && <p role="alert" className="db-flow-notice" data-danger="true">{t('dbflow.refreshFailed',{error:refreshError})}</p>}
    </section>}
  </DatabaseFileFlow>
}
