import { useReportDatabaseWork } from '../../state/databaseDraftWork'
import { useActiveDbConnections, useDbConnections } from '../../state/dbConnections'
import { isServer, isTauri } from '../../services/transport'
import { ConfirmModal } from '../modals/ConfirmModal'
import { useEffect, useMemo, useRef, useState } from 'react'
import { createPortal } from 'react-dom'
import { useTranslation } from 'react-i18next'
import { Icon } from '../Icon'
import { Btn, IconBtn } from '../atoms'
import { useWriteGuard } from './WriteUnlockModal'
import * as dbApi from '../../services/db'
import {
  sqlFilePreview, sqlFilePreviewBytes, runSqlFile,
  cancelSqlFile, onSqlFileProgress, dbErrMsg,
  type SqlFilePreview, type SqlFileBytes, type SqlFileTablesInspection,
} from '../../services/db'

function optionalSqlDbFn<K extends keyof typeof dbApi>(key: K): (typeof dbApi)[K] | undefined {
  try {
    const fn = dbApi[key]
    return typeof fn === 'function' ? fn : undefined
  } catch {
    return undefined
  }
}
import {
  initialRunState, isTerminalStatus, reduceProgress, progressPercent,
  type SqlFileRunState, type SqlFileProgress,
} from './sqlFileRun'

export interface SqlFileDialogProps {
  connId: string
  /** 连接名,用于「正在 X 上执行…」提示。 */
  connName?: string
  readOnly?: boolean
  isProduction?: boolean
  savePassword?: boolean
  onClose: () => void
}

interface QueuedSqlFile {
  path: string
  bytes?: SqlFileBytes
  preview: SqlFilePreview
}

function csvEscape(v: unknown): string {
  const s = v == null ? '' : String(v)
  return /[",\r\n]/.test(s) ? `"${s.replace(/"/g, '""')}"` : s
}

function buildFallbackFailureLog(run: SqlFileRunState, fileName: string): string {
  if (run.failureLog) return run.failureLog
  const rows = run.errors.map(e => [fileName, e.statementIndex, e.summary, e.message].map(csvEscape).join(','))
  return `file,statement_index,statement_summary,error\r\n${rows.join('\r\n')}\r\n`
}

function triggerDownload(url: string, fileName: string) {
  const a = document.createElement('a')
  a.href = url
  a.download = fileName
  document.body.appendChild(a)
  a.click()
  a.remove()
}

/**
 * SQL 文件批量执行对话框:选文件（单文件或多文件）→ 预览(语句数/表清单) → 选错误策略 → 执行 → 进度/错误与失败日志导出。
 * 语句切分 + 逐句执行 + Desktop Include 沙箱 + 错误恢复在后端(sql_file.rs / sql_file_io.rs / server_sql_file.rs);
 * 进度折叠在 sqlFileRun.ts(纯函数,已单测),这里只做对话框编排与事件订阅。
 */
export function SqlFileDialog({ connId, connName, readOnly, isProduction, savePassword, onClose }: SqlFileDialogProps) {
  const { t } = useTranslation()
  const guard = useWriteGuard()
  const activeConns = useActiveDbConnections()
  const profiles = useDbConnections()
  const connSafety = useMemo(() => {
    const active = activeConns.find(c => c.connId === connId)
    const profile = active ? profiles.find(p => p.id === active.profileId) : undefined
    return {
      connName: connName ?? active?.name,
      readOnly: readOnly ?? (profile?.readOnly ? true : undefined),
      isProduction: isProduction ?? (profile?.isProduction ? true : undefined),
      savePassword: savePassword ?? profile?.savePassword,
    }
  }, [activeConns, profiles, connId, connName, readOnly, isProduction, savePassword])
  const webMode=isServer()&&!isTauri()
  const [confirmRerun,setConfirmRerun]=useState(false)
  const [fileQueue, setFileQueue] = useState<QueuedSqlFile[]>([])
  const fileInput=useRef<HTMLInputElement>(null)
  const [tablesInfo, setTablesInfo] = useState<SqlFileTablesInspection | null>(null)
  const [selectedTables, setSelectedTables] = useState<string[]>([])
  const [continueOnError, setContinueOnError] = useState(false)
  const [busy, setBusy] = useState(false)
  const [err, setErr] = useState<string | null>(null)
  const [running, setRunning] = useState(false)
  const [run, setRun] = useState<SqlFileRunState | null>(null)

  const primary = fileQueue[0] ?? null
  const totalStatements = fileQueue.reduce((sum, item) => sum + item.preview.statementCount, 0)
  useReportDatabaseWork('sql-file', fileQueue.length > 0, busy || running)

  const execIdRef = useRef<string | null>(null)
  const unlistenRef = useRef<(() => void) | null>(null)
  const generation = useRef(0), picking = useRef(false), executing = useRef(false)
  const dispatched = useRef(false), stopBeforeDispatch = useRef(false)
  const [cancelling,setCancelling]=useState(false)

  useEffect(()=>{
    generation.current++;picking.current=false;executing.current=false;dispatched.current=false;setConfirmRerun(false)
    setFileQueue([]);setTablesInfo(null);setSelectedTables([]);setRun(null);setRunning(false);setBusy(false);setErr(null);setCancelling(false)
    return()=>{generation.current++;unlistenRef.current?.();unlistenRef.current=null;if(dispatched.current&&execIdRef.current)void cancelSqlFile(execIdRef.current,connId).catch(()=>{});execIdRef.current=null}
  },[connId])

  async function inspectDumpIfAvailable(owner: number, item: QueuedSqlFile) {
    try {
      const inspectBytes = optionalSqlDbFn('inspectSqlFileTablesBytes')
      const inspectPath = optionalSqlDbFn('inspectSqlFileTables')
      const info = item.bytes
        ? (inspectBytes ? await inspectBytes(connId, item.bytes) : null)
        : (inspectPath ? await inspectPath(connId, item.path) : null)
      if (owner === generation.current && info && Array.isArray(info.tables) && info.tables.length > 0) {
        setTablesInfo(info)
      }
    } catch {
      /* dump table inspection is advisory — ignore errors */
    }
  }

  async function loadFiles(resolveFiles:()=>Promise<{path:string;bytes?:SqlFileBytes}[] | null>) {
    if(picking.current||executing.current)return
    picking.current=true;const owner=generation.current;setBusy(true);setErr(null)
    setFileQueue([]);setTablesInfo(null);setSelectedTables([]);setRun(null);setConfirmRerun(false)
    try {
      const sources=await resolveFiles()
      if(owner!==generation.current||!sources||sources.length===0)return
      const loaded: QueuedSqlFile[] = []
      for (const source of sources) {
        const pv = source.bytes
          ? await sqlFilePreviewBytes(connId, source.bytes)
          : await sqlFilePreview(connId, source.path)
        if (owner !== generation.current) return
        loaded.push({ path: source.path, bytes: source.bytes, preview: pv })
      }
      if (owner === generation.current) {
        setFileQueue(loaded)
        if (loaded.length === 1) {
          void inspectDumpIfAvailable(owner, loaded[0])
        }
      }
    }catch(e){if(owner===generation.current)setErr(dbErrMsg(e))}
    finally{if(owner===generation.current){picking.current=false;setBusy(false)}}
  }

  async function pickFile() {
    if(webMode){fileInput.current?.click();return}
    await loadFiles(async()=>{
      const {open}=await import('@tauri-apps/plugin-dialog')
      const picked=await open({multiple:true,filters:[{name:t('dbviews.sqlFileFilter'),extensions:['sql']}]})
      if (!picked) return null
      const paths = Array.isArray(picked) ? picked : [picked]
      return paths.filter(Boolean).map(path => ({ path }))
    })
  }

  async function pickBrowserFiles(files: File[]) {
    if (files.length === 0) return
    await loadFiles(async()=>{
      let totalSize = 0
      for (const file of files) totalSize += file.size
      if (totalSize > 8 * 1024 * 1024) throw new Error(t('dbviews.webImportLimit'))
      const sources: { path: string; bytes: SqlFileBytes }[] = []
      for (const file of files) {
        const data = new Uint8Array(await file.arrayBuffer())
        let binary = ''
        for (let offset = 0; offset < data.length; offset += 32768) {
          binary += String.fromCharCode(...data.subarray(offset, offset + 32768))
        }
        sources.push({ path: file.name, bytes: { fileName: file.name, dataBase64: btoa(binary) } })
      }
      return sources
    })
  }

  function moveFile(index: number, delta: -1 | 1) {
    const targetIdx = index + delta
    if (targetIdx < 0 || targetIdx >= fileQueue.length) return
    setFileQueue(prev => {
      const next = [...prev]
      const [item] = next.splice(index, 1)
      next.splice(targetIdx, 0, item)
      return next
    })
  }

  function removeFile(index: number) {
    setFileQueue(prev => prev.filter((_, i) => i !== index))
    setTablesInfo(null)
    setSelectedTables([])
  }

  function toggleTable(name: string) {
    setSelectedTables(prev => prev.includes(name) ? prev.filter(n => n !== name) : [...prev, name])
  }

  useEffect(() => {
    const onKey = (e: KeyboardEvent) => {
      if (e.key !== 'Escape') return
      if (document.getElementById('modal-unlock')) return
      e.preventDefault()
      e.stopPropagation()
      if (confirmRerun) {
        setConfirmRerun(false)
        return
      }
      if (!running && !busy) onClose()
    }
    window.addEventListener('keydown', onKey, true)
    return () => window.removeEventListener('keydown', onKey, true)
  }, [confirmRerun, running, busy, onClose])

  async function start() {
    if(fileQueue.length===0||totalStatements===0||picking.current||executing.current)return
    executing.current=true
    const owner=generation.current
    setErr(null)
    const actionTarget = fileQueue.length === 1
      ? fileQueue[0].preview.fileName
      : t('dbSqlFileV2.fileListTitle', { count: fileQueue.length })
    try {
      const outcome = await guard.runGuarded(
        {
          connId,
          connName: connSafety.connName,
          actionLabel: `${t('dbviews.sqlFileTitle')}: ${actionTarget}`,
          risk: 'standard',
          readOnly: connSafety.readOnly,
          isProduction: connSafety.isProduction,
          savePassword: connSafety.savePassword,
        },
        async () => {
          dispatched.current=false;stopBeforeDispatch.current=false
          const executionId=globalThis.crypto?.randomUUID?.()??('sqlfile-'+Date.now()+'-'+Math.random().toString(36).slice(2))
          execIdRef.current=executionId;setRun(initialRunState());setRunning(true);setCancelling(false)
          let terminalReceipt=false
          const receive=(p:SqlFileProgress)=>{
            if(owner!==generation.current||execIdRef.current!==executionId||p.executionId!==executionId||terminalReceipt)return
            setRun(prev=>reduceProgress(prev??initialRunState(),p))
            if(isTerminalStatus(p.status)){terminalReceipt=true;setErr(p.status==='cancelled'?null:p.error)}
          }
          try {
            const unlisten=await onSqlFileProgress(receive)
            if(owner!==generation.current){unlisten();return}
            unlistenRef.current=unlisten
            if(stopBeforeDispatch.current){setRun({...initialRunState(),status:'cancelled'});return}
            dispatched.current=true
            if (fileQueue.length === 1) {
              const single = fileQueue[0]
              const receipt = await runSqlFile({
                executionId,
                connId,
                filePath: single.path,
                continueOnError,
                expectedFingerprint: single.preview.fingerprint,
                ...(single.bytes ? { webFile: single.bytes } : {}),
                ...(selectedTables.length > 0 ? { selectedTables } : {}),
              })
              if (receipt) receive(receipt)
            } else {
              const runMulti = optionalSqlDbFn('runSqlFiles')
              if (!runMulti) throw new Error('Multi-file SQL runner is unavailable')
              const multiReceipt = await runMulti({
                executionId,
                connId,
                continueOnError,
                ...(selectedTables.length > 0 ? { selectedTables } : {}),
                files: fileQueue.map(item => ({
                  filePath: item.path,
                  expectedFingerprint: item.preview.fingerprint,
                  ...(item.bytes ? { webFile: item.bytes } : {}),
                })),
              })
              if (multiReceipt) {
                receive({
                  executionId: multiReceipt.executionId,
                  status: multiReceipt.status,
                  statementIndex: multiReceipt.totalStatements,
                  total: multiReceipt.totalStatements,
                  successCount: multiReceipt.successCount,
                  failureCount: multiReceipt.failureCount,
                  affectedRows: multiReceipt.affectedRows,
                  elapsedMs: multiReceipt.elapsedMs,
                  statementSummary: '',
                  fileIndex: multiReceipt.completedFiles,
                  totalFiles: multiReceipt.totalFiles,
                  failureLog: multiReceipt.failureLog,
                  failureLogDownloadToken: multiReceipt.failureLogDownloadToken,
                  failureLogDownloadUrl: multiReceipt.failureLogDownloadUrl,
                  error: multiReceipt.error,
                })
              }
            }
            if(owner===generation.current&&!terminalReceipt)setErr(t('dbviews.sqlFileMissingReceipt'))
          } finally {
            if(owner===generation.current){unlistenRef.current?.();unlistenRef.current=null;execIdRef.current=null;dispatched.current=false;setRunning(false);setCancelling(false)}
          }
        },
      )
      if (owner === generation.current && !outcome.executed) {
        setRun(null)
      }
    }catch(e){if(owner===generation.current)setErr(dbErrMsg(e))}
    finally{if(owner===generation.current){executing.current=false}}
  }

  async function cancel() {
    if(!executing.current||cancelling)return
    const owner=generation.current,id=execIdRef.current
    setCancelling(true)
    if(!dispatched.current){stopBeforeDispatch.current=true;return}
    try{if(id)await cancelSqlFile(id,connId)}catch(e){if(owner===generation.current){setErr(dbErrMsg(e));setCancelling(false)}}
    // A cancellation request is not a terminal receipt or a rollback.
  }

  function exportFailureLog() {
    if (!run) return
    const fileName = 'sql-file-failures.csv'
    if (run.failureLogDownloadUrl) {
      triggerDownload(run.failureLogDownloadUrl, fileName)
      return
    }
    const csv = buildFallbackFailureLog(run, primary?.preview.fileName ?? 'script.sql')
    const blob = new Blob([csv], { type: 'text/csv;charset=utf-8' })
    const url = URL.createObjectURL(blob)
    triggerDownload(url, fileName)
    setTimeout(() => URL.revokeObjectURL(url), 1000)
  }

  const labelStyle: React.CSSProperties = { fontSize: 11.5, fontWeight: 600, color: 'var(--text-tertiary)' }
  const terminal = run != null && isTerminalStatus(run.status)
  const pct = run ? progressPercent(run) : 0
  const hasFailureExport = !!run && (run.failureCount > 0 || !!run.failureLog || !!run.failureLogDownloadUrl)

  return createPortal(<>
    <div data-modal-backdrop="true" onClick={running || busy ? undefined : onClose}
      onKeyDown={e => { e.stopPropagation() }}
      style={{ position: 'fixed', inset: 0, zIndex: 100, background: 'var(--backdrop-bg)', backdropFilter: 'blur(3px)', display: 'grid', placeItems: 'center' }}>
      <div role="dialog" aria-modal="true" data-testid="sqlfile-dialog" tabIndex={-1} onClick={e => e.stopPropagation()} className="pop-in"
        style={{ width: 660, maxWidth: '92%', maxHeight: '88%', background: 'var(--surface-card)', borderRadius: 18, border: '1px solid var(--border-hairline)', boxShadow: 'var(--shadow-window)', overflow: 'hidden', display: 'flex', flexDirection: 'column' }}>
        {/* header */}
        <div className="row" style={{ justifyContent: 'space-between', padding: '18px 20px 14px', borderBottom: '1px solid var(--border-hairline)', flex: 'none' }}>
          <div className="col" style={{ gap: 2 }}>
            <span style={{ fontSize: 15, fontWeight: 700, letterSpacing: '-0.2px' }}>{t('dbviews.sqlFileTitle')}</span>
            {connName && <span className="mono" style={{ fontSize: 11.5, color: 'var(--text-tertiary)' }}>{connName}</span>}
          </div>
          <IconBtn name="x" size={16} variant="bare" onClick={running || busy ? () => { /* 执行中不可关闭 */ } : onClose} />
        </div>

        {/* body */}
        <div className="col" style={{ gap: 14, padding: '16px 20px', overflow: 'auto', flex: 1, minHeight: 0 }}>
          {/* include sandbox / web security notice */}
          <p data-testid="sqlfile-include-notice" className="db-sqlfile-include-notice">
            {t(webMode ? 'dbSqlFileV2.webIncludeDisabled' : 'dbSqlFileV2.desktopIncludeHint')}
          </p>

          {/* file picker */}
          <div className="col" style={{ gap: 6 }}>
            <span style={labelStyle}>{t('dbviews.sqlFileFile')}</span>
            <div className="row gap8" style={{ alignItems: 'center' }}>
              {webMode&&<input ref={fileInput} type="file" accept=".sql" multiple hidden data-testid="browser-sql-file" onChange={event=>{const files=Array.from(event.currentTarget.files??[]);event.currentTarget.value='';void pickBrowserFiles(files)}}/>}
              <Btn size="sm" variant="secondary" icon="upload" onClick={pickFile} disabled={busy || running}>
                {t('dbviews.sqlFileChoose')}
              </Btn>
              {primary && fileQueue.length === 1 && (
                <span className="mono ell" style={{ fontSize: 12, color: 'var(--text-secondary)', minWidth: 0 }}>
                  {primary.preview.fileName} · {primary.preview.sizeBytes.toLocaleString()} B · {t('dbviews.sqlFileStmtCount', { count: primary.preview.statementCount })}{primary.preview.encoding?` · ${primary.preview.encoding}`:''}
                </span>
              )}
              {fileQueue.length > 1 && (
                <span className="mono ell" style={{ fontSize: 12, color: 'var(--text-secondary)', minWidth: 0 }}>
                  {t('dbSqlFileV2.fileListTitle', { count: fileQueue.length })} · {t('dbviews.sqlFileStmtCount', { count: totalStatements })}
                </span>
              )}
            </div>
            {primary && fileQueue.length === 1 && primary.preview.includedFiles && primary.preview.includedFiles.length > 0 && (
              <span className="mono" style={{ fontSize: 11, color: 'var(--text-tertiary)' }}>
                {t('dbSqlFileV2.includedFilesLabel', { files: primary.preview.includedFiles.join(', ') })}
              </span>
            )}
            <span style={{ fontSize: 11, color: 'var(--text-faint)' }}>{t(webMode?'dbviews.sqlFileWebHint':'dbviews.sqlFileHint')}</span>
          </div>

          {/* multi-file queue */}
          {fileQueue.length > 1 && (
            <div className="db-sqlfile-queue" data-testid="sqlfile-queue">
              {fileQueue.map((item, idx) => (
                <div key={`${item.path}-${idx}`} className="db-sqlfile-queue-item">
                  <span className="mono ell">{idx + 1}. {item.preview.fileName}</span>
                  <span className="db-sqlfile-queue-meta">{t('dbviews.sqlFileStmtCount', { count: item.preview.statementCount })}</span>
                  <div className="row gap4">
                    <Btn size="sm" variant="ghost" disabled={running || idx === 0} onClick={() => moveFile(idx, -1)}>{t('dbSqlFileV2.moveUp')}</Btn>
                    <Btn size="sm" variant="ghost" disabled={running || idx === fileQueue.length - 1} onClick={() => moveFile(idx, 1)}>{t('dbSqlFileV2.moveDown')}</Btn>
                    <Btn size="sm" variant="ghost" disabled={running} onClick={() => removeFile(idx)}>{t('dbSqlFileV2.removeFile')}</Btn>
                  </div>
                </div>
              ))}
            </div>
          )}

          {/* selective single-table restore */}
          {tablesInfo && tablesInfo.tables.length > 0 && (
            <section className="db-sqlfile-table-restore" data-testid="sqlfile-table-restore">
              <div className="row" style={{ justifyContent: 'space-between', alignItems: 'center', marginBottom: 6 }}>
                <span style={labelStyle}>{t('dbSqlFileV2.tableRestoreTitle')}</span>
                <div className="row gap6">
                  <Btn size="sm" variant="ghost" disabled={running} onClick={() => setSelectedTables(tablesInfo.tables.map(tb => tb.name))}>{t('dbSqlFileV2.tableRestoreAll')}</Btn>
                  <Btn size="sm" variant="ghost" disabled={running || selectedTables.length === 0} onClick={() => setSelectedTables([])}>{t('dbSqlFileV2.tableRestoreClear')}</Btn>
                </div>
              </div>
              <p style={{ margin: '0 0 8px', fontSize: 11, color: 'var(--text-tertiary)' }}>
                {selectedTables.length > 0
                  ? t('dbSqlFileV2.tableRestoreSelected', { selected: selectedTables.length, total: tablesInfo.tables.length })
                  : t('dbSqlFileV2.tableRestoreHint', { count: tablesInfo.tables.length })}
              </p>
              <div className="db-sqlfile-table-grid">
                {tablesInfo.tables.map(tb => (
                  <label key={tb.name} className="db-sqlfile-table-item">
                    <input type="checkbox" disabled={running} checked={selectedTables.includes(tb.name)} onChange={() => toggleTable(tb.name)}/>
                    <span className="mono">{tb.schema ? `${tb.schema}.${tb.name}` : tb.name}</span>
                    <small>({tb.totalStatements})</small>
                  </label>
                ))}
              </div>
            </section>
          )}

          {/* error policy */}
          {fileQueue.length > 0 && (
            <div className="col" style={{ gap: 6 }}>
              <span style={labelStyle}>{t('dbviews.sqlFileErrorPolicy')}</span>
              <div className="row gap8">
                {([false, true] as const).map(v => (
                  <button key={String(v)} className="row" onClick={() => setContinueOnError(v)} disabled={running}
                    style={{ gap: 6, padding: '6px 12px', borderRadius: 8, border: `1px solid ${continueOnError === v ? 'var(--accent-primary)' : 'var(--border-hairline-alt)'}`, background: continueOnError === v ? 'var(--accent-soft)' : 'transparent', color: continueOnError === v ? 'var(--accent-primary)' : 'var(--text-secondary)', cursor: running ? 'default' : 'pointer', fontSize: 12.5 }}>
                    <Icon name={v ? 'arrow-right' : 'square'} size={13} />
                    {t(v ? 'dbviews.sqlFileContinue' : 'dbviews.sqlFileAbort')}
                  </button>
                ))}
              </div>
            </div>
          )}

          {/* progress */}
          {run && (
            <div className="col" style={{ gap: 8 }}>
              <span style={labelStyle}>{t('dbviews.sqlFileProgress')}</span>
              {run.totalFiles && run.totalFiles > 1 && run.currentFile && (
                <span className="mono" style={{ fontSize: 11.5, color: 'var(--text-secondary)' }}>
                  {t('dbSqlFileV2.fileProgressLabel', { index: run.fileIndex ?? 1, total: run.totalFiles, name: run.currentFile })}
                </span>
              )}
              {running&&run.phase==='preparing'&&<span role="status" style={{fontSize:12,color:'var(--text-secondary)'}}>{t('dbviews.sqlFilePreparing',{bytes:run.bytesRead??0})}</span>}
              {run.errors.length<run.failureCount&&<span style={{fontSize:11,color:'var(--text-tertiary)'}}>{t('dbviews.sqlFileRecentErrors',{count:run.errors.length})}</span>}
              <div style={{ height: 8, borderRadius: 6, background: 'var(--surface-sunken)', overflow: 'hidden' }}>
                <div style={{ height: '100%', width: `${pct}%`, background: run.status === 'error' ? 'var(--danger, #d9534f)' : 'var(--accent-primary)', transition: 'width .15s' }} />
              </div>
              <div className="row" style={{ justifyContent: 'space-between', fontSize: 11.5, color: 'var(--text-tertiary)' }}>
                <span>{t('dbviews.sqlFileCounts', { done: run.statementIndex, total: run.total, ok: run.successCount, fail: run.failureCount })}</span>
                <span>{t('dbviews.sqlFileAffected', { count: run.affectedRows })}</span>
              </div>
              {running && run.currentStatement && (
                <span className="mono ell" style={{ fontSize: 11.5, color: 'var(--text-secondary)', minWidth: 0 }}>{run.currentStatement}</span>
              )}
              {/* failures */}
              {run.errors.length > 0 && (
                <div className="col" style={{ gap: 4, border: '1px solid var(--border-hairline-alt)', borderRadius: 10, padding: '8px 10px', maxHeight: 160, overflow: 'auto' }}>
                  {run.errors.map((e, i) => (
                    <div key={i} className="col" style={{ gap: 2 }}>
                      <span className="mono ell" style={{ fontSize: 11.5, color: 'var(--text-tertiary)' }}>#{e.statementIndex} {e.summary}</span>
                      <span style={{ fontSize: 11.5, color: 'var(--danger, #d9534f)' }}>{e.message}</span>
                    </div>
                  ))}
                </div>
              )}
              {/* terminal banner */}
              {terminal && run.status === 'done' && (
                <div className="row gap8" style={{ alignItems: 'center', color: 'var(--accent-primary)', fontSize: 12.5 }}>
                  <Icon name="circle-check" size={14} />
                  <span>{run.totalFiles && run.totalFiles > 1
                    ? t('dbSqlFileV2.multiFileDone', { files: run.totalFiles, ok: run.successCount, fail: run.failureCount })
                    : t('dbviews.sqlFileDone', { ok: run.successCount, fail: run.failureCount })}</span>
                </div>
              )}
              {terminal && run.status === 'cancelled' && (
                <div className="row gap8" style={{ alignItems: 'center', color: 'var(--text-tertiary)', fontSize: 12.5 }}>
                  <Icon name="square" size={14} />
                  <span>{t('dbviews.sqlFileCancelled')}</span><span>{t('dbviews.sqlFileCancelBoundary')}</span>
                </div>
              )}
              {terminal && run.status === 'error' && (
                <div className="row gap8" style={{ alignItems: 'center', color: 'var(--danger, #d9534f)', fontSize: 12.5 }}>
                  <Icon name="alert-triangle" size={14} />
                  <span>{t('dbviews.sqlFileAborted')}</span>
                </div>
              )}
              {terminal && hasFailureExport && (
                <div style={{ marginTop: 4 }}>
                  <Btn size="sm" variant="secondary" icon="download" testId="sqlfile-export-failures" onClick={exportFailureLog}>
                    {t('dbSqlFileV2.exportFailureLog')}
                  </Btn>
                </div>
              )}
            </div>
          )}

          {err && (
            <div role="alert" className="row gap8" style={{ alignItems: 'center', color: 'var(--danger, #d9534f)', fontSize: 12 }}>
              <Icon name="alert-triangle" size={14} />
              <span>{err}</span>
            </div>
          )}
        </div>

        {/* footer */}
        <div className="row gap8" style={{ justifyContent: 'flex-end', padding: '14px 20px 18px', borderTop: '1px solid var(--border-hairline)', flex: 'none' }}>
          {running ? (
            <Btn variant="danger" icon="square" disabled={cancelling} onClick={cancel}>{t(cancelling?'dbviews.cancelling':'dbviews.sqlFileCancel')}</Btn>
          ) : (
            <>
              <Btn variant="ghost" disabled={busy} onClick={onClose}>{terminal ? t('dbviews.close') : t('dbviews.cancel')}</Btn>
              <Btn variant="primary" icon="play" onClick={()=>{if(run)setConfirmRerun(true);else void start()}} disabled={busy || fileQueue.length === 0 || totalStatements === 0}>
                {t('dbviews.sqlFileRun', { count: totalStatements })}
              </Btn>
            </>
          )}
        </div>
      </div>
    </div>
    {confirmRerun&&(
      <div style={{ position: 'fixed', inset: 0, zIndex: 110 }} onKeyDown={e => { e.stopPropagation() }}>
        <ConfirmModal title={t('dbviews.sqlFileRerunTitle')} message={t('dbviews.sqlFileRerunBody')} confirmLabel={t('dbviews.sqlFileRerunConfirm')} danger confirmIcon="play" onCancel={()=>setConfirmRerun(false)} onConfirm={()=>{setConfirmRerun(false);void start()}}/>
      </div>
    )}
  </>, document.body)
}
