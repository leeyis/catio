/* ported from ref-ui/_extract/blob5.txt — upgraded in WU-07 with 5-mode Run menu,
 * 3-layer Web Worker integration, parameterization, DML preview, SELECT * expand,
 * SQL minify, multi-result sets, server messages/timing/error jump, and Multi-DB UNION execution. */
import { useState, useEffect, useMemo, useRef } from 'react'
import { useTranslation } from 'react-i18next'
import { Icon } from '../Icon'
import { Btn } from '../atoms'
import { ConfirmModal } from '../modals/ConfirmModal'
import { useData } from '../../state/DataContext'
import { isServer } from '../../services/transport'
import {
  runQuery,
  splitQuery,
  exportFile,
  exportXlsx,
  exportXlsxBytes,
  cancelQuery,
  runExplain,
  getSchema,
  loadSchemaNamespace,
  preferredNamespace,
  SCHEMA_INVALIDATED_EVENT,
  schemaColumnCatalog,
  tablePreview,
  erRelations,
  dbErrKind,
  dbErrMsg,
  previewDmlChanges,
  expandWildcard,
  type DmlChangePreviewResult,
  type TransactionAction,
} from '../../services/db'
import type { ErrorPosition, QueryResult, Schema, ErRelation } from '../../services/types'
import { classifyAiSqlExecution } from '../../services/aiSqlExecutionPolicy'
import { sqlAdvancedCompletion, type JoinTable } from './sqlAdvancedCompletion'
import { SqlEditor, type SqlEditorHandle, type SqlHoverTableInfo } from './SqlEditor'
import type { SqlExecutionTarget, SqlTargetResult } from './sqlExecutionTarget'
import { MetadataNodeActions, type MetadataAction } from '../workbench/MetadataNodeActions'
import { mongoCompletion } from './mongoCompletion'
import { redisCompletion } from './redisCompletion'
import { redisLinter } from './redisDiagnostics'
import { sqlLinter } from './sqlDiagnostics'
import { formatSql } from './sqlFormatter'
import { DatabaseEditorSettings } from './DatabaseEditorSettings'
import { ResultInsights } from './ResultInsights'
import { useDatabaseEditorPreferences } from '../../state/databaseEditorPreferences'
import type { SQLNamespace } from '@codemirror/lang-sql'
import { DataGrid } from './DataGrid'
import { useQuerySession } from './useQuerySession'
import { useReportDatabaseWork } from '../../state/databaseDraftWork'
import { QuerySessionToolbar } from './QuerySessionToolbar'
import { QueryExecutionLog, receiptRowImpact, type QueryStatementReceipt } from './QueryExecutionLog'
import '../workbench/databaseWorkspace.css'
import { cacheMetadataRequest } from '../../services/dbMetadata'
import { referencedNamespaces } from './metadataReferences'
import { completionSchema } from './sqlCompletionSchema'
import { buildJoinTables } from './sqlJoinCatalog'
import { ExplainPlanViewer } from './ExplainPlanViewer'
import { DatabaseStructurePeek } from './DatabaseStructurePeek'
import { SqlFileDialog } from './SqlFileDialog'
import { QueryResultTransferModal } from './QueryResultTransferModal'
import { parseExplainResult, supportsExplainPlan, type ParsedExplainPlan, type ExplainDatabaseType } from './explainPlan'
import { readHiddenSchemas, HIDDEN_SCHEMAS_EVENT } from '../../state/schemaFilter'
import type { DbType } from '../../services/db'
import {
  extractSqlParameters,
  substituteSqlParameters,
  type SqlParameterBinding,
} from './sqlParameters'
import { minifySql, scanSqlDocument, type SqlStatementSpan } from './sqlAnalysisCore'
import { SqlParameterDialog } from './SqlParameterDialog'
import { MultiDbExecuteDialog } from './MultiDbExecuteDialog'
import { QueryTimingPanel } from './QueryTimingPanel'
import { useWriteGuard } from './WriteUnlockModal'
import type { SqlDiagnosticSchema } from './sqlDiagnosticAnalysis'

export interface SqlConsoleProps {
  density?: 'comfortable' | 'compact'
  fresh?: boolean
  queryN?: number
  /** Capabilities of the active connection (writable gates the result grid's editing). */
  writable?: boolean
  /** When set, Run executes the typed SQL against the live backend instead of mock. */
  connId?: string
  querySessions?: boolean
  workbenchId?: string
  sessionOwnerId?: string
  /** Seed text for a fresh console (e.g. a CREATE TABLE/VIEW template). Falls back to empty. */
  initialCode?: string
  /** Namespace selected when this query tab is opened from a scoped action. */
  initialDefaultSchema?: string
  /** One-shot "seed-and-run" signal from the parent. */
  autoRun?: { text: string; seq: number }
  /** True when this console is the currently-shown query tab. */
  active?: boolean
  /** 连接引擎(conn.engine = dbType)。 */
  engine?: string
  /** Specific catalog profile for editor syntax; transport and capabilities still use engine. */
  engineId?: string
  /** 连接名,用于上下文栏与"正在 X 上执行…"提示。 */
  connName?: string
  /** 保存档 profile id — 随历史记录持久化。 */
  profileId?: string
  /** Optional safety metadata for write-guarded transaction COMMIT / writes. */
  readOnly?: boolean
  isProduction?: boolean
  savePassword?: boolean
  /** Optional callback for Ctrl/Cmd+Click object navigation in the SQL editor. */
  onNavigateObject?: (schema: string | undefined, table: string) => void
  /** 上报"是否处于最大化"(paneMode !== 'split')给父级 DbWorkbench。 */
  onFullscreenChange?: (fullscreen: boolean) => void
  /** WU-08: Optional workspace draft persistence & SQL library binding. */
  sqlFilePath?: string
  initialCursorOffset?: number
  onDraftChange?: (sql: string, cursorOffset: number) => void
  onSaveSqlFile?: (path: string, sql: string) => Promise<void>
}

type CompletedStatement = QueryStatementReceipt
type ColumnMap = Record<string, Record<string, string[]>>
interface ColumnSnapshot {
  connId: string
  revision: number
  namespaces: string
  values: ColumnMap
  complete: ColumnMap
}
interface LiveResultState extends QueryResult {
  sql: string
  querySessionId?: string
  defaultNamespace?: string
}
interface PinnedResultSlot {
  id: number
  label: string
  result: LiveResultState
}
interface PendingParamRun {
  sql: string
  target?: SqlExecutionTarget
  newTab?: boolean
}

const EMPTY_COLUMNS: ColumnMap = {}

function parseClientErrorPosition(sql: string, errorMessage: string): ErrorPosition | undefined {
  const lower = errorMessage.toLowerCase()
  const lc = lower.match(/line\s+(\d+)(?:,\s*col(?:umn)?\s+|\s+col(?:umn)?\s+|:)(\d+)/)
  if (lc) {
    const line = Math.max(1, Number(lc[1]))
    const column = Math.max(1, Number(lc[2]))
    const lines = sql.split('\n')
    let offset = 0
    for (let i = 0; i < Math.min(line - 1, lines.length); i++) offset += lines[i].length + 1
    offset += Math.max(0, column - 1)
    return { line, column, offset }
  }
  const posMatch = lower.match(/\bposition\s+(\d+)/)
  if (posMatch) {
    const oneBased = Number(posMatch[1])
    if (oneBased > 0) {
      const targetOffset = oneBased - 1
      let line = 1
      let column = 1
      for (let i = 0; i < Math.min(targetOffset, sql.length); i++) {
        if (sql[i] === '\n') {
          line++
          column = 1
        } else {
          column++
        }
      }
      return { line, column, offset: targetOffset }
    }
  }
  const lineOnly = lower.match(/(?:at\s+)?line\s+(\d+)/)
  if (lineOnly) {
    const line = Math.max(1, Number(lineOnly[1]))
    const lines = sql.split('\n')
    let offset = 0
    for (let i = 0; i < Math.min(line - 1, lines.length); i++) offset += lines[i].length + 1
    return { line, column: 1, offset }
  }
  const nearMatch = errorMessage.match(/near\s+"([^"]+)"/)
  if (nearMatch?.[1]) {
    const idx = sql.indexOf(nearMatch[1])
    if (idx >= 0) {
      let line = 1
      let column = 1
      for (let i = 0; i < idx; i++) {
        if (sql[i] === '\n') {
          line++
          column = 1
        } else {
          column++
        }
      }
      return { line, column, offset: idx }
    }
  }
  return undefined
}

/** Detect `SELECT * FROM [schema.]table [alias]` in a SQL snippet for wildcard expansion. */
function detectWildcardTarget(sql: string): { starOffset: number; schema?: string; table: string; alias?: string } | null {
  const starMatch = /\bSELECT\s+(?:DISTINCT\s+)?(?:([A-Za-z_"`[\]0-9$]+)\s*\.\s*)?\*/i.exec(sql)
  if (!starMatch) return null
  const starIdx = starMatch.index + starMatch[0].lastIndexOf('*')
  const fromMatch = /\bFROM\s+((?:["`[][^"`\]]+["`\]]|[A-Za-z_][A-Za-z0-9_$]*)(?:\s*\.\s*(?:["`[][^"`\]]+["`\]]|[A-Za-z_][A-Za-z0-9_$]*))?)(?:\s+(?:AS\s+)?([A-Za-z_][A-Za-z0-9_$]*))?/i.exec(
    sql.slice(starIdx),
  )
  if (!fromMatch) return null
  const cleanIdent = (s: string) => s.trim().replace(/^["`[]|["`\]]$/g, '')
  const rawParts = fromMatch[1].split('.').map(cleanIdent)
  const schema = rawParts.length === 2 ? rawParts[0] : undefined
  const table = rawParts[rawParts.length - 1]
  const rawAlias = fromMatch[2]
  const stopWords = new Set(['where', 'join', 'inner', 'left', 'right', 'full', 'cross', 'group', 'order', 'limit', 'having', 'union', 'on'])
  const alias = rawAlias && !stopWords.has(rawAlias.toLowerCase()) ? rawAlias : starMatch[1] ? cleanIdent(starMatch[1]) : undefined
  return { starOffset: starIdx, schema, table, alias }
}

function resultToCsv(res: QueryResult): string {
  const esc = (v: unknown): string => {
    if (v === null || v === undefined) return ''
    const s = typeof v === 'object' ? JSON.stringify(v) : String(v)
    return /[",\r\n]/.test(s) ? `"${s.replace(/"/g, '""')}"` : s
  }
  return [res.columns.map(c => esc(c.name)).join(','), ...res.rows.map(r => r.map(esc).join(','))].join('\r\n')
}

function resultToJson(res: QueryResult): string {
  const objs = res.rows.map(row => {
    const o: Record<string, unknown> = {}
    res.columns.forEach((col, i) => {
      o[col.name] = row[i] ?? null
    })
    return o
  })
  return JSON.stringify(objs, null, 2)
}

export function SqlConsole({
  density,
  fresh,
  connId,
  initialCode,
  initialDefaultSchema,
  autoRun,
  active,
  engine,
  engineId,
  connName,
  profileId,
  readOnly,
  isProduction,
  savePassword,
  onNavigateObject,
  onFullscreenChange,
  sqlFilePath,
  initialCursorOffset,
  onDraftChange,
  onSaveSqlFile,
  querySessions = false,
  workbenchId,
  sessionOwnerId,
}: SqlConsoleProps) {
  const { t } = useTranslation()
  const guard = useWriteGuard()
  const session = useQuerySession(connId, querySessions, { profileId, workbenchId, ownerId: sessionOwnerId })
  const runBusy = useRef(false)
  const plain = engine === 'mongodb' || engine === 'elasticsearch' || engine === 'redis'
  const supportsDefaultNamespace = !['elasticsearch', 'redis', 'sqlserver'].includes(engine ?? '')
  const editorPlaceholder =
    engine === 'mongodb'
      ? t('dbviews.mongoPlaceholder')
      : engine === 'elasticsearch'
        ? t('dbviews.esPlaceholder')
        : engine === 'redis'
          ? t('dbviews.redisPlaceholder')
          : undefined
  const D = useData()
  const [code, setCode] = useState(fresh ? (initialCode ?? '') : D.sampleSQL)
  useEffect(() => {
    onDraftChange?.(code, initialCursorOffset ?? code.length)
  }, [code, initialCursorOffset, onDraftChange])
  useEffect(() => {
    if (!sqlFilePath || !onSaveSqlFile || !active) return
    const onSaveKey = (e: KeyboardEvent) => {
      if ((e.metaKey || e.ctrlKey) && !e.shiftKey && e.key.toLowerCase() === 's') {
        e.preventDefault()
        void onSaveSqlFile(sqlFilePath, code)
      }
    }
    window.addEventListener('keydown', onSaveKey)
    return () => window.removeEventListener('keydown', onSaveKey)
  }, [sqlFilePath, onSaveSqlFile, active, code])
  const [phase, setPhase] = useState<'idle' | 'running' | 'done'>(fresh ? 'idle' : 'done')
  const [result, setResult] = useState<LiveResultState | null>(null)
  // Pinned result tabs created by "Run in new result tab" (mode #5).
  const [pinnedTabs, setPinnedTabs] = useState<PinnedResultSlot[]>([])
  const [activePinnedIdx, setActivePinnedIdx] = useState(0)
  // Active sub-result-set index when a single statement returns `result.resultSets` (length > 1).
  const [activeResultSetIdx, setActiveResultSetIdx] = useState(0)
  const nextPinnedId = useRef(1)

  const [runErr, setRunErr] = useState<string | null>(null)
  const [errorPos, setErrorPos] = useState<ErrorPosition | null>(null)
  const [cancelRequested, setCancelRequested] = useState(false)
  const [timeoutMs, setTimeoutMs] = useState(0)
  const [resultLimit, setResultLimit] = useState(1000)
  const [statementResults, setStatementResults] = useState<CompletedStatement[]>([])
  const [selectedStatement, setSelectedStatement] = useState(0)
  const [statementProgress, setStatementProgress] = useState({ current: 0, total: 0 })
  const stopAfterStatement = useRef(false)
  const nativeCancellation =
    querySessions && session.info
      ? session.info.canCancel
      : ['postgres', 'mysql', 'sqlite', 'duckdb'].includes(engine ?? '')
  const [explain, setExplain] = useState<{
    source?: { document: string; target: SqlExecutionTarget }
    plan?: ParsedExplainPlan
    loading: boolean
    error?: string
  } | null>(null)
  const canExplain = !!connId && supportsExplainPlan(engine as DbType | undefined)
  const hasResults = !plain || phase !== 'idle' || !!explain
  const [outputView, setOutputView] = useState<'result' | 'insights' | 'messages' | 'timing' | 'plan'>('result')
  const [splitAxis, setSplitAxis] = useState<'rows' | 'columns'>('rows')
  const [runSeq, setRunSeq] = useState(0)

  // Parameters state
  const detectedParams = useMemo(() => (plain ? { occurrences: [], uniqueNames: [] } : extractSqlParameters(code)), [code, plain])
  const [paramBindings, setParamBindings] = useState<Record<string, SqlParameterBinding>>({})
  const [paramDialogOpen, setParamDialogOpen] = useState(false)
  const [paramDialogNames, setParamDialogNames] = useState<string[]>([])
  const [pendingParamRun, setPendingParamRun] = useState<PendingParamRun | null>(null)

  // Multi-DB execution modal
  const [multiDbOpen, setMultiDbOpen] = useState(false)

  // DML change preview modal
  const [dmlPreviewState, setDmlPreviewState] = useState<{
    loading: boolean
    data?: DmlChangePreviewResult
    error?: string
  } | null>(null)

  // Live schema/database namespaces
  const [liveSchema, setLiveSchema] = useState<Schema | null>(null)
  const [defaultNamespace, setDefaultNamespace] = useState(initialDefaultSchema ?? '')
  const [schemaError, setSchemaError] = useState<string | null>(null)
  const [metadataRevision, setMetadataRevision] = useState(0)
  const [completionErrors, setCompletionErrors] = useState<Record<string, string>>({})
  const [columnSnapshot, setColumnSnapshot] = useState<ColumnSnapshot | null>(null)
  const columnGeneration = useRef(0)
  const [liveRelations, setLiveRelations] = useState<Record<string, ErRelation[]>>({})
  const editorRef = useRef<SqlEditorHandle>(null)
  const editorPreferences = useDatabaseEditorPreferences()
  const editorPreferencesRef = useRef(editorPreferences)
  editorPreferencesRef.current = editorPreferences
  const [editorSettingsOpen, setEditorSettingsOpen] = useState(false)
  const [hasSelection, setHasSelection] = useState(false)
  const [editorTarget, setEditorTarget] = useState<SqlTargetResult | null>(null)
  const [scopeError, setScopeError] = useState<string | null>(null)
  const [clearConfirm, setClearConfirm] = useState(false)
  const [peekOpen, setPeekOpen] = useState(false)

  useEffect(() => {
    setPeekOpen(false)
  }, [connId, active])
  useEffect(() => {
    setClearConfirm(false)
  }, [connId, active, code])

  function targetFor(scope: 'current' | 'selection' | 'all'): SqlExecutionTarget | null {
    const res = editorRef.current?.getExecutionTarget?.(scope)
    if (res?.target) {
      setScopeError(null)
      return res.target
    }
    if (scope === 'all' && code.trim()) return { from: 0, to: code.length, sql: code, kind: 'all' }
    setScopeError(t('dbviews.scopeUnavailable.' + (res?.reason ?? 'notReady')))
    return null
  }

  function targetFromCursorDown(): SqlExecutionTarget | null {
    const cursor = editorRef.current?.getCursorOffset?.() ?? 0
    const statements = editorRef.current?.getStatements?.() ?? scanSqlDocument(code, false).statements
    const remaining = statements.filter(s => s.to >= cursor)
    if (remaining.length === 0) {
      const slice = code.slice(cursor)
      if (!slice.trim()) {
        setScopeError(t('dbviews.scopeUnavailable.empty'))
        return null
      }
      setScopeError(null)
      return { from: cursor, to: code.length, sql: slice, kind: 'all' }
    }
    const from = remaining[0].from
    const to = remaining[remaining.length - 1].to
    setScopeError(null)
    return { from, to, sql: code.slice(from, to), kind: 'all' }
  }

  function dispatchWithParameterCheck(sqlText: string, target?: SqlExecutionTarget, opts?: { newTab?: boolean }) {
    if (!sqlText.trim()) return
    if (!plain) {
      const { uniqueNames } = extractSqlParameters(sqlText)
      if (uniqueNames.length > 0) {
        const sub = substituteSqlParameters(sqlText, paramBindings)
        if (sub.missing.length > 0) {
          setParamDialogNames(uniqueNames)
          setPendingParamRun({ sql: sqlText, target, newTab: opts?.newTab })
          setParamDialogOpen(true)
          return
        }
        run(sub.sql, target, opts)
        return
      }
    }
    run(sqlText, target, opts)
  }

  function runScope(scope: 'current' | 'selection' | 'all' | 'fromCursor' | 'newTab') {
    if (scope === 'fromCursor') {
      const target = targetFromCursorDown()
      if (target) dispatchWithParameterCheck(target.sql, target)
      return
    }
    if (scope === 'newTab') {
      const target = targetFor(hasSelection ? 'selection' : 'current')
      if (target) dispatchWithParameterCheck(target.sql, target, { newTab: true })
      return
    }
    const target = targetFor(scope)
    if (target) dispatchWithParameterCheck(target.sql, target)
  }

  function runSelected() {
    runScope('selection')
  }
  function runCurrent() {
    runScope('current')
  }

  function handleGutterRunStatement(stmtSql: string, span: SqlStatementSpan) {
    dispatchWithParameterCheck(stmtSql, { from: span.from, to: span.to, sql: stmtSql, kind: 'current' })
  }

  const [splitRatio, setSplitRatio] = useState(0.41)
  const [paneMode, setPaneMode] = useState<'split' | 'maxEditor' | 'maxResults'>('split')
  const [locateRequest, setLocateRequest] = useState<{ document: string; from: number; to: number } | null>(null)
  const locateSource = (source: { document: string; from: number; to: number }) => {
    if (source.document !== code) return
    setLocateRequest(source)
    setPaneMode('split')
  }
  useEffect(() => {
    if (!locateRequest || paneMode === 'maxResults') return
    if (active !== false && locateRequest.document === code) {
      editorRef.current?.selectRange(locateRequest.from, locateRequest.to)
    }
    setLocateRequest(null)
  }, [locateRequest, paneMode, code, active])

  const splitContainerRef = useRef<HTMLDivElement>(null)
  const [splitHot, setSplitHot] = useState(false)
  const [sqlFileOpen, setSqlFileOpen] = useState(false)
  const [transferResultOpen, setTransferResultOpen] = useState(false)
  const [savedCode, setSavedCode] = useState('')
  const [savingQuery, setSavingQuery] = useState(false)
  useReportDatabaseWork('sql', code !== savedCode, phase === 'running' || session.actionBusy || !!explain?.loading || savingQuery)

  async function saveQuery() {
    if (savingQuery) return
    const text = editorRef.current?.getExecutionTarget?.('all').target?.sql ?? code
    if (!text.trim()) return
    setSavingQuery(true)
    try {
      if (isServer()) {
        const url = URL.createObjectURL(new Blob([text], { type: 'text/plain;charset=utf-8' }))
        const link = document.createElement('a')
        link.href = url
        link.download = plain ? 'query.txt' : 'query.sql'
        link.click()
        setTimeout(() => URL.revokeObjectURL(url), 1000)
      } else {
        const { save } = await import('@tauri-apps/plugin-dialog')
        const path = await save({ defaultPath: plain ? 'query.txt' : 'query.sql' })
        if (!path) return
        await exportFile(path, text)
      }
      setSavedCode(text)
    } catch (error) {
      setScopeError(dbErrMsg(error))
    } finally {
      setSavingQuery(false)
    }
  }

  async function handleDmlPreview() {
    if (!connId || plain) return
    const target = targetFor(hasSelection ? 'selection' : 'current')
    if (!target) return
    const resolvedSql = substituteSqlParameters(target.sql, paramBindings).sql
    setDmlPreviewState({ loading: true })
    try {
      const ns = supportsDefaultNamespace && (defaultNamespace || initialDefaultSchema) ? (defaultNamespace || initialDefaultSchema) : undefined
      const data = await previewDmlChanges(connId, resolvedSql, ns, 100)
      setDmlPreviewState({ loading: false, data })
    } catch (err) {
      setDmlPreviewState({ loading: false, error: dbErrMsg(err) })
    }
  }

  async function handleExpandWildcard() {
    if (!connId || plain) return
    const target = targetFor(hasSelection ? 'selection' : 'current')
    const baseSql = target?.sql ?? code
    const baseFrom = target?.from ?? 0
    const detected = detectWildcardTarget(baseSql)
    if (!detected) {
      setScopeError(t('sqlPro.expandWildcardNotFound'))
      return
    }
    try {
      const schemaArg = detected.schema || (supportsDefaultNamespace ? defaultNamespace || initialDefaultSchema : undefined)
      const expanded = await expandWildcard(connId, schemaArg, detected.table, detected.alias)
      const absStar = baseFrom + detected.starOffset
      const replaceFrom = detected.alias && code.slice(Math.max(0, absStar - detected.alias.length - 1), absStar) === `${detected.alias}.`
        ? absStar - detected.alias.length - 1
        : absStar
      const nextCode = code.slice(0, replaceFrom) + expanded.columnListSql + code.slice(absStar + 1)
      setCode(nextCode)
      setScopeError(null)
    } catch (err) {
      setScopeError(dbErrMsg(err))
    }
  }

  function handleMinifySql() {
    if (plain || !code.trim()) return
    setCode(prev => minifySql(prev, engineId ?? engine))
  }

  async function handleTransactionAction(action: TransactionAction) {
    if (!connId) return
    if (action === 'commit' || action === 'begin') {
      const outcome = await guard.runGuarded(
        {
          connId,
          connName,
          actionLabel: t(action === 'commit' ? 'dbviews.txCommit' : 'dbviews.txBegin'),
          risk: action === 'commit' ? 'high' : 'standard',
          readOnly,
          isProduction,
          savePassword,
        },
        () => session.transact(action, { rethrowReadOnly: true }),
      )
      if (!outcome.executed) return
      return
    }
    await session.transact(action)
  }

  useEffect(() => {
    onFullscreenChange?.(paneMode !== 'split')
  }, [paneMode, onFullscreenChange])

  const splitDragCleanup = useRef<(() => void) | null>(null)
  useEffect(() => {
    if (active === false) splitDragCleanup.current?.()
    return () => splitDragCleanup.current?.()
  }, [active, connId])

  function onSplitDragStart(e: React.MouseEvent) {
    e.preventDefault()
    const container = splitContainerRef.current
    if (!container) return
    splitDragCleanup.current?.()
    const total = container.getBoundingClientRect()[splitAxis === 'rows' ? 'height' : 'width']
    if (total <= 0) return
    const startY = splitAxis === 'rows' ? e.clientY : e.clientX
    const startRatio = splitRatio
    const onMove = (ev: MouseEvent) => {
      const delta = ((splitAxis === 'rows' ? ev.clientY : ev.clientX) - startY) / total
      const next = Math.min(0.85, Math.max(0.15, startRatio + delta))
      setSplitRatio(next)
    }
    const onUp = () => {
      setSplitHot(false)
      document.removeEventListener('mousemove', onMove)
      document.removeEventListener('mouseup', onUp)
      splitDragCleanup.current = null
    }
    splitDragCleanup.current = onUp
    setSplitHot(true)
    document.addEventListener('mousemove', onMove)
    document.addEventListener('mouseup', onUp)
  }

  const collectionsRef = useRef<string[]>([])
  const redisKeysRef = useRef<string[]>([])

  useEffect(() => {
    if (!connId || (plain && !supportsDefaultNamespace)) {
      setLiveSchema(null)
      return
    }
    let alive = true,
      request = 0
    setLiveSchema(null)
    setSchemaError(null)
    setCompletionErrors({})
    const load = () => {
      const current = ++request
      void getSchema(connId, { lazy: true })
        .then(value => {
          if (alive && current === request) {
            setLiveSchema(value)
            setSchemaError(value.defaultNamespaceError ?? null)
          }
        })
        .catch(e => {
          if (alive && current === request) setSchemaError(dbErrMsg(e))
        })
    }
    load()
    let timer: ReturnType<typeof setTimeout> | undefined
    const changed = (event: Event) => {
      const detail = (event as CustomEvent<{ connId?: string }>).detail
      if (detail?.connId && detail.connId !== connId) return
      columnGeneration.current++
      setColumnSnapshot(null)
      clearTimeout(timer)
      timer = setTimeout(() => {
        setCompletionErrors({})
        setMetadataRevision(v => v + 1)
        load()
      }, 100)
    }
    window.addEventListener(SCHEMA_INVALIDATED_EVENT, changed)
    return () => {
      alive = false
      clearTimeout(timer)
      window.removeEventListener(SCHEMA_INVALIDATED_EVENT, changed)
    }
  }, [connId, supportsDefaultNamespace, plain])

  useEffect(() => {
    if (!connId || engine !== 'redis') {
      redisKeysRef.current = []
      return
    }
    let alive = true
    tablePreview(connId, undefined, 'keys', 300, 0)
      .then(res => {
        if (!alive) return
        const ki = res.columns.findIndex(c => c.name === 'key')
        redisKeysRef.current = ki >= 0 ? res.rows.map(r => String(r[ki])).filter(Boolean) : []
      })
      .catch(() => {
        if (alive) redisKeysRef.current = []
      })
    return () => {
      alive = false
    }
  }, [connId, engine])

  const completion = useMemo(
    () =>
      engine === 'mongodb'
        ? mongoCompletion(() => collectionsRef.current)
        : engine === 'redis'
          ? redisCompletion(() => redisKeysRef.current)
          : undefined,
    [engine],
  )
  const completionNamespace = supportsDefaultNamespace
    ? defaultNamespace || initialDefaultSchema || liveSchema?.defaultNamespace
    : liveSchema?.defaultNamespace
  const namespaceNames = useMemo(
    () =>
      liveSchema
        ? referencedNamespaces(plain ? '' : code, liveSchema.schemas.map(ns => ns.name), completionNamespace, engineId ?? engine)
        : [],
    [liveSchema, code, completionNamespace, engineId, engine, plain],
  )
  const namespaceKey = JSON.stringify(namespaceNames)
  const metadataScopeKey = namespaceNames.map(name => liveSchema?.schemas.find(ns => ns.name === name)?.status ?? 'loaded').join(',')
  useEffect(() => {
    if (!connId || namespaceNames.length === 0) return
    let alive = true
    for (const name of namespaceNames) {
      const ns = liveSchema?.schemas.find(item => item.name === name)
      if (!ns || ns.status !== 'unloaded') continue
      void loadSchemaNamespace(connId, name)
        .then(value => {
          if (alive) {
            setLiveSchema(current =>
              current ? { ...current, schemas: current.schemas.map(item => (item.name === name ? value : item)) } : current,
            )
          }
        })
        .catch(e => {
          if (alive) setCompletionErrors(current => ({ ...current, ['objects:' + name]: name + ': ' + dbErrMsg(e) }))
        })
    }
    return () => {
      alive = false
    }
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [connId, namespaceKey, metadataScopeKey, metadataRevision])

  useEffect(() => {
    if (engine !== 'mongodb') {
      collectionsRef.current = []
      return
    }
    const ns = liveSchema?.schemas.find(item => item.name === defaultNamespace)
    collectionsRef.current = ns ? [...ns.tables, ...ns.views].map(item => item.name) : []
  }, [engine, liveSchema, defaultNamespace])

  const [hiddenSchemas, setHiddenSchemas] = useState<Set<string>>(() => new Set(profileId ? readHiddenSchemas(profileId) : []))
  useEffect(() => {
    const refresh = () => setHiddenSchemas(new Set(profileId ? readHiddenSchemas(profileId) : []))
    refresh()
    if (typeof window === 'undefined') return
    window.addEventListener(HIDDEN_SCHEMAS_EVENT, refresh)
    return () => window.removeEventListener(HIDDEN_SCHEMAS_EVENT, refresh)
  }, [profileId])

  const schemaOptions = useMemo(
    () =>
      (liveSchema ?? (connId ? { db: connId, schemas: [] } : D.schema)).schemas
        .map(ns => ns.name)
        .filter(Boolean)
        .filter(name => !hiddenSchemas.has(name)),
    [liveSchema, connId, D.schema, hiddenSchemas],
  )
  const schemaOptionsKey = schemaOptions.join('\u0000')

  useEffect(() => {
    if (!supportsDefaultNamespace || schemaOptions.length === 0) {
      setDefaultNamespace('')
      return
    }
    setDefaultNamespace(cur => {
      if (cur && schemaOptions.includes(cur)) return cur
      if (initialDefaultSchema && schemaOptions.includes(initialDefaultSchema)) return initialDefaultSchema
      return preferredNamespace(schemaOptions, initialDefaultSchema, liveSchema?.defaultNamespace)
    })
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [supportsDefaultNamespace, schemaOptionsKey, initialDefaultSchema, liveSchema?.defaultNamespace])

  useEffect(() => {
    const generation = ++columnGeneration.current
    if (!connId || plain || namespaceNames.length === 0) {
      setColumnSnapshot(null)
      return
    }
    let alive = true
    const current = () => alive && generation === columnGeneration.current
    Promise.all(
      namespaceNames.map(name =>
        schemaColumnCatalog(connId, name)
          .then(catalog => {
            if (current()) {
              setCompletionErrors(cur => {
                const next = { ...cur }
                const errors = catalog.errors.map(error => error.schema + ': ' + error.message)
                if (catalog.truncated) errors.push(t('workbench.columnMetadataTruncated', { schema: name }))
                if (errors.length) next['columns:' + name] = errors.join('; ')
                else delete next['columns:' + name]
                return next
              })
            }
            return [name, Object.fromEntries(catalog.tables), !catalog.truncated && catalog.errors.length === 0] as const
          })
          .catch(e => {
            if (current()) setCompletionErrors(cur => ({ ...cur, ['columns:' + name]: name + ': ' + dbErrMsg(e) }))
            return [name, {} as Record<string, string[]>, false] as const
          }),
      ),
    )
      .then(entries => {
        if (current()) {
          setColumnSnapshot({
            connId,
            revision: metadataRevision,
            namespaces: namespaceKey,
            values: Object.fromEntries(entries.map(([name, columns]) => [name, columns])),
            complete: Object.fromEntries(entries.filter(([, , complete]) => complete).map(([name, columns]) => [name, columns])),
          })
        }
      })
      .catch(() => {
        if (current()) setColumnSnapshot(null)
      })
    return () => {
      alive = false
    }
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [connId, plain, namespaceKey, metadataRevision])

  const currentColumns =
    columnSnapshot &&
    columnSnapshot.connId === connId &&
    columnSnapshot.revision === metadataRevision &&
    columnSnapshot.namespaces === namespaceKey
      ? columnSnapshot
      : null
  const liveColumns = currentColumns?.values ?? EMPTY_COLUMNS

  const diagnosticSchema = useMemo<SqlDiagnosticSchema>(
    () => ({
      defaultSchema: completionNamespace,
      namespaces: connId ? (liveSchema?.db === connId ? liveSchema.schemas : []) : D.schema.schemas,
      columnCatalogs: connId ? currentColumns?.complete : undefined,
    }),
    [completionNamespace, connId, liveSchema, D.schema.schemas, currentColumns],
  )

  const hoverCatalog = useMemo<Record<string, SqlHoverTableInfo>>(() => {
    const map: Record<string, SqlHoverTableInfo> = {}
    const namespaces = (liveSchema ?? (connId ? { schemas: [] } : D.schema)).schemas
    for (const ns of namespaces) {
      const rels = connId ? liveRelations[ns.name] ?? [] : D.erModel.relations
      for (const tbl of [...ns.tables, ...ns.views]) {
        const cols = connId ? liveColumns[ns.name]?.[tbl.name] ?? [] : D.tableStructures[tbl.name]?.columns.map(c => c.name) ?? []
        const fks = rels
          .filter(r => r.from.toLowerCase() === tbl.name.toLowerCase())
          .map(r => `${r.fromCol} → ${r.to}.${r.toCol}`)
        const info: SqlHoverTableInfo = {
          schema: ns.name,
          table: tbl.name,
          columns: cols,
          fks,
          rows: 'rows' in tbl && typeof tbl.rows === 'string' ? tbl.rows : undefined,
        }
        map[`${ns.name.toLowerCase()}.${tbl.name.toLowerCase()}`] = info
        if (!map[tbl.name.toLowerCase()]) map[tbl.name.toLowerCase()] = info
      }
    }
    return map
  }, [liveSchema, connId, D.schema, liveRelations, D.erModel, liveColumns, D.tableStructures])

  const lintSource = useMemo(
    () =>
      engine === 'redis'
        ? redisLinter
        : plain
          ? undefined
          : sqlLinter(() => diagnosticSchema, {
              engine: engineId ?? engine,
              checkReferences: editorPreferences.referenceDiagnostics,
              translate: (c, values) => t('dbviews.sqlDiagnostics.' + c, values ?? {}),
            }),
    [engine, engineId, plain, diagnosticSchema, editorPreferences.referenceDiagnostics, t],
  )

  useEffect(() => {
    if (!connId || plain || namespaceNames.length === 0) {
      setLiveRelations({})
      return
    }
    let alive = true
    Promise.all(
      namespaceNames.map(name =>
        cacheMetadataRequest(connId, `relations:${name}`, () => erRelations(connId, name))
          .then(rels => {
            if (alive) {
              setCompletionErrors(cur => {
                const next = { ...cur }
                delete next['relations:' + name]
                return next
              })
            }
            return [name, rels] as const
          })
          .catch(e => {
            if (alive) setCompletionErrors(cur => ({ ...cur, ['relations:' + name]: name + ': ' + dbErrMsg(e) }))
            return [name, [] as ErRelation[]] as const
          }),
      ),
    )
      .then(entries => {
        if (alive) setLiveRelations(Object.fromEntries(entries))
      })
      .catch(() => {
        if (alive) setLiveRelations({})
      })
    return () => {
      alive = false
    }
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [connId, plain, namespaceKey, metadataRevision])

  const editorSchema = useMemo<SQLNamespace>(() => {
    const namespaces = (liveSchema ?? (connId ? { db: connId, schemas: [] } : D.schema)).schemas
    return completionSchema(
      namespaces,
      (ns, table) => (connId ? liveColumns[ns]?.[table] ?? [] : D.tableStructures[table]?.columns.map(c => c.name) ?? []),
      engineId ?? engine,
    )
  }, [connId, liveSchema, liveColumns, D.schema, D.tableStructures, engineId, engine])

  const joinTablesRef = useRef<JoinTable[]>([])
  joinTablesRef.current = useMemo(
    () =>
      buildJoinTables(
        (liveSchema ?? (connId ? { schemas: [] } : D.schema)).schemas,
        (ns, table) => (connId ? liveColumns[ns]?.[table] ?? [] : D.tableStructures[table]?.columns.map(c => c.name) ?? []),
        connId ? liveRelations : Object.fromEntries(D.schema.schemas.map(ns => [ns.name, D.erModel.relations])),
      ),
    [connId, liveSchema, liveColumns, liveRelations, D.schema, D.tableStructures, D.erModel],
  )
  const completionNamespaceRef = useRef(completionNamespace)
  completionNamespaceRef.current = completionNamespace

  const engineRef = useRef(engine)
  engineRef.current = engineId ?? engine
  const advancedCompletion = useMemo(
    () =>
      plain
        ? undefined
        : sqlAdvancedCompletion(
            () => engineRef.current,
            () => joinTablesRef.current,
            () => completionNamespaceRef.current,
            () => editorPreferencesRef.current.functionParameters,
          ),
    [plain],
  )

  const runToken = useRef(0)
  const activeExecution = useRef<string | null>(null)
  const executionSession = useRef<string | undefined>(undefined)
  useEffect(
    () => () => {
      runToken.current++
      runBusy.current = false
      if (connId && activeExecution.current) {
        void (executionSession.current
          ? cancelQuery(connId, activeExecution.current, executionSession.current)
          : cancelQuery(connId, activeExecution.current)
        ).catch(() => {})
      }
      activeExecution.current = null
    },
    [connId],
  )

  function run(sqlOverride?: string, target?: SqlExecutionTarget, opts?: { newTab?: boolean }) {
    if (phase === 'running' || runBusy.current || session.actionBusy) return
    setRunErr(null)
    setErrorPos(null)
    setExplain(null)
    setOutputView('result')
    setActiveResultSetIdx(0)
    const sql = sqlOverride ?? code
    if (!sql.trim()) return
    const runDefaultNamespace =
      supportsDefaultNamespace && (defaultNamespace || initialDefaultSchema) ? defaultNamespace || initialDefaultSchema : undefined
    const sourceDocument = code
    const myToken = ++runToken.current
    runBusy.current = true
    if (connId) {
      setPhase('running')
      setCancelRequested(false)
      setStatementResults([])
      setStatementProgress({ current: 0, total: 0 })
      if (!opts?.newTab) {
        setResult(null)
        setPinnedTabs([])
        setActivePinnedIdx(0)
      }
      stopAfterStatement.current = false
      const runId = globalThis.crypto?.randomUUID?.() ?? `query-${Date.now().toString(36)}-${Math.random().toString(36).slice(2)}`
      void (async () => {
        try {
          const ownedSession = querySessions ? await session.ensure() : undefined
          if (myToken !== runToken.current || stopAfterStatement.current) return
          executionSession.current = ownedSession?.id
          session.markBusy(true)
          const statements = plain ? [sql] : await splitQuery(connId, sql)
          const completed: CompletedStatement[] = []
          let sourceOffset = 0
          for (let index = 0; index < statements.length; index++) {
            if (myToken !== runToken.current || stopAfterStatement.current) break
            const executionId = `${runId}-${index}`
            activeExecution.current = executionId
            setStatementProgress({ current: index + 1, total: statements.length })
            let entry: CompletedStatement
            const started = performance.now()
            const stmtText = statements[index]
            const stmtPreview = stmtText.replace(/\s+/g, ' ').trim().slice(0, 80)
            const riskInfo = plain ? null : classifyAiSqlExecution(stmtText)
            const isWriteStmt = !!riskInfo && riskInfo.category !== 'read'
            const stmtRisk: 'standard' | 'high' =
              riskInfo?.category === 'dangerous' || riskInfo?.category === 'schema_change' ? 'high' : 'standard'
            const execStatement = () =>
              runQuery(connId, stmtText, runDefaultNamespace, { name: connName, engine, profileId }, resultLimit, {
                executionId,
                timeoutMs: nativeCancellation ? timeoutMs : 0,
                ...(ownedSession ? { querySessionId: ownedSession.id } : {}),
              })
            try {
              let res: QueryResult
              if (isWriteStmt) {
                const outcome = await guard.runGuarded(
                  {
                    connId,
                    connName,
                    actionLabel: stmtPreview || t('dbviews.runSql'),
                    risk: stmtRisk,
                    readOnly,
                    isProduction,
                    savePassword,
                  },
                  execStatement,
                )
                if (!outcome.executed) {
                  if (myToken === runToken.current) {
                    setRunErr(
                      outcome.requiresReconfirm
                        ? t('safety.unlockHighRiskReconfirm', { action: stmtPreview || t('dbviews.runSql') })
                        : null,
                    )
                  }
                  break
                }
                res = outcome.result!
              } else {
                try {
                  res = await execStatement()
                } catch (firstErr) {
                  if (dbErrKind(firstErr) === 'ReadOnlyBlocked') {
                    const outcome = await guard.runGuarded(
                      {
                        connId,
                        connName,
                        actionLabel: stmtPreview || t('dbviews.runSql'),
                        risk: 'standard',
                        readOnly: true,
                        isProduction,
                        savePassword,
                      },
                      execStatement,
                    )
                    if (!outcome.executed) {
                      if (myToken === runToken.current) setRunErr(null)
                      break
                    }
                    res = outcome.result!
                  } else {
                    throw firstErr
                  }
                }
              }
              entry = { sql: stmtText, defaultNamespace: runDefaultNamespace, querySessionId: ownedSession?.id, result: res }
            } catch (e) {
              const errMsg = dbErrMsg(e)
              const ep = parseClientErrorPosition(stmtText, errMsg)
              entry = {
                sql: stmtText,
                defaultNamespace: runDefaultNamespace,
                querySessionId: ownedSession?.id,
                error: errMsg,
                errorPosition: ep,
              }
            }
            if (myToken !== runToken.current) return
            entry.durationMs = Math.max(0, Math.round(performance.now() - started))
            if (target) {
              const offset = sql.indexOf(statements[index], sourceOffset)
              if (offset >= 0) {
                entry.source = {
                  document: sourceDocument,
                  from: target.from + offset,
                  to: target.from + offset + statements[index].length,
                }
                sourceOffset = offset + statements[index].length
              }
            }
            completed.push(entry)
            setStatementResults([...completed])
            setSelectedStatement(index)
            const liveRes: LiveResultState | null = entry.result
              ? { ...entry.result, sql: entry.sql, defaultNamespace: entry.defaultNamespace, querySessionId: entry.querySessionId }
              : null
            if (opts?.newTab && liveRes) {
              setPinnedTabs(prev => {
                const seed: PinnedResultSlot[] =
                  prev.length === 0 && result
                    ? [{ id: nextPinnedId.current++, label: t('sqlPro.resultNumber', { index: 1 }), result }]
                    : prev
                const nextSlot: PinnedResultSlot = {
                  id: nextPinnedId.current++,
                  label: t('sqlPro.resultNumber', { index: seed.length + 1 }),
                  result: liveRes,
                }
                const nextAll = [...seed, nextSlot]
                setActivePinnedIdx(nextAll.length - 1)
                return nextAll
              })
            }
            setResult(liveRes)
            setRunErr(entry.error ?? null)
            setErrorPos(entry.errorPosition ?? entry.result?.errorPosition ?? null)
            setRunSeq(sequence => sequence + 1)
            if (entry.error || stopAfterStatement.current) break
          }
        } catch (e) {
          if (myToken === runToken.current) {
            const msg = dbErrMsg(e)
            setResult(null)
            setRunErr(msg)
            setErrorPos(parseClientErrorPosition(sql, msg) ?? null)
          }
        } finally {
          if (myToken === runToken.current) {
            activeExecution.current = null
            executionSession.current = undefined
            await session.refresh()
            if (myToken === runToken.current) {
              runBusy.current = false
              setCancelRequested(false)
              setPhase('done')
            }
          }
        }
      })()
      return
    }
    setPhase('running')
    setTimeout(() => {
      if (myToken === runToken.current) {
        runBusy.current = false
        setPhase('done')
      }
    }, 450)
  }

  async function stop() {
    if (!connId) {
      runToken.current++
      runBusy.current = false
      setPhase('idle')
      return
    }
    if (cancelRequested) return
    stopAfterStatement.current = true
    const executionId = activeExecution.current
    setCancelRequested(true)
    if (!executionId) return
    try {
      await (executionSession.current
        ? cancelQuery(connId, executionId, executionSession.current)
        : cancelQuery(connId, executionId))
    } catch (e) {
      if (activeExecution.current === executionId) {
        setRunErr(dbErrMsg(e))
        setCancelRequested(false)
      }
    }
  }

  function runExplainPlan() {
    if (!canExplain || runBusy.current || session.actionBusy) return
    const target = targetFor('current')
    if (!target) return
    const sql = plain ? target.sql : substituteSqlParameters(target.sql, paramBindings).sql
    if (!sql.trim()) return
    const myToken = ++runToken.current
    setPaneMode('split')
    const source = { document: code, target }
    setExplain({ loading: true, source })
    setOutputView('plan')
    runBusy.current = true
    const explainNamespace =
      supportsDefaultNamespace && (defaultNamespace || initialDefaultSchema) ? defaultNamespace || initialDefaultSchema : undefined
    ;(async () => {
      const owned = querySessions ? await session.ensure() : undefined
      if (myToken !== runToken.current) throw new Error('SQL session owner changed')
      session.markBusy(true)
      return owned ? runExplain(connId!, sql, explainNamespace, owned.id) : runExplain(connId!, sql, explainNamespace)
    })()
      .then(res => {
        if (myToken !== runToken.current) return
        const plan = parseExplainResult(engine as ExplainDatabaseType, res)
        setExplain({ loading: false, plan, source })
      })
      .catch(e => {
        if (myToken !== runToken.current) return
        setExplain({ loading: false, error: dbErrMsg(e), source })
      })
      .finally(async () => {
        await session.refresh()
        if (myToken === runToken.current) runBusy.current = false
      })
  }

  const runRef = useRef(run)
  runRef.current = run

  const autoRunSeqRef = useRef(-1)
  useEffect(() => {
    if (active === false) return
    if (!autoRun || autoRun.seq === autoRunSeqRef.current) return
    autoRunSeqRef.current = autoRun.seq
    if (editorRef.current) editorRef.current.insertAtCursor(autoRun.text, true)
    else setCode(prev => (prev.trim() ? prev.replace(/\s*$/, '') + '\n\n' : '') + autoRun.text)
    runRef.current(autoRun.text)
  }, [autoRun, active])

  useEffect(() => {
    if (active === false) return
    const onInsert = (e: Event) => {
      const ce = e as CustomEvent<{ kind?: string; text?: string }>
      if (!ce.detail || ce.detail.kind !== 'sql' || typeof ce.detail.text !== 'string') return
      if (editorRef.current) editorRef.current.insertAtCursor(ce.detail.text)
      else setCode(prev => (prev.trim() ? prev.replace(/\s*$/, '') + '\n\n' : '') + ce.detail.text)
    }
    const onRun = (e: Event) => {
      const ce = e as CustomEvent<{ kind?: string; text?: string }>
      if (!ce.detail || ce.detail.kind !== 'sql' || typeof ce.detail.text !== 'string') return
      if (editorRef.current) editorRef.current.insertAtCursor(ce.detail.text, true)
      else setCode(prev => (prev.trim() ? prev.replace(/\s*$/, '') + '\n\n' : '') + ce.detail.text)
      runRef.current(ce.detail.text)
    }
    window.addEventListener('catio-insert', onInsert)
    window.addEventListener('catio-run', onRun)
    return () => {
      window.removeEventListener('catio-insert', onInsert)
      window.removeEventListener('catio-run', onRun)
    }
  }, [active])

  const actionBusy = phase === 'running' || session.loading || session.actionBusy || !!explain?.loading

  // 5-mode Run dropdown items (strictly in `Run options`, never duplicated in `More actions`)
  const runMenuItems: MetadataAction[] = [
    { id: 'current', label: t(plain ? 'dbviews.runSql' : 'dbviews.runCurrentSql'), icon: 'play', disabled: !code.trim() || actionBusy, action: runCurrent },
    { id: 'selection', label: t('dbviews.runSelectedSql'), icon: 'snippet', disabled: !hasSelection || actionBusy, action: runSelected },
    { id: 'fromCursor', label: t('sqlPro.runFromCursorDown'), icon: 'arrow-down', disabled: !code.trim() || actionBusy, action: () => runScope('fromCursor') },
    { id: 'all', label: t('dbviews.runEntireScript'), icon: 'play-circle', disabled: !code.trim() || actionBusy, action: () => runScope('all') },
    { id: 'newTab', label: t('sqlPro.runInNewTab'), icon: 'plus', disabled: !code.trim() || actionBusy, action: () => runScope('newTab') },
  ]

  // More actions menu (retains all 4 required §0.2B #4 items + WU-07 additions; hides SQL-file on non-SQL engines)
  const moreMenuItems: MetadataAction[] = [
    { id: 'find', label: t('dbviews.findReplace'), icon: 'search', action: () => editorRef.current?.openSearch?.() },
    ...(!plain ? [{ id: 'editorSettings', label: t('dbEditor.title'), icon: 'settings', action: () => setEditorSettingsOpen(true) }] : []),
    ...(!plain && connId ? [{ id: 'peek', label: t('dbviews.structurePeek'), icon: 'columns', disabled: !schemaOptions.length, action: () => setPeekOpen(true) }] : []),
    ...(!plain && connId ? [{ id: 'dmlPreview', label: t('sqlPro.dmlPreview'), icon: 'eye', disabled: !code.trim() || actionBusy, action: () => { void handleDmlPreview() } }] : []),
    ...(!plain && connId ? [{ id: 'expandWildcard', label: t('sqlPro.expandWildcard'), icon: 'code', disabled: !code.trim() || actionBusy, action: () => { void handleExpandWildcard() } }] : []),
    ...(!plain ? [{ id: 'minify', label: t('sqlPro.minifySql'), icon: 'minimize-2', disabled: !code.trim() || actionBusy, action: handleMinifySql }] : []),
    ...(connId && !plain ? [{ id: 'file', label: t('dbviews.sqlFileRunFile'), icon: 'file-code', testId: 'sql-run-file', disabled: actionBusy, action: () => setSqlFileOpen(true) }] : []),
    { id: 'clear', label: t('dbviews.clearEditor'), icon: 'eraser', danger: true, disabled: !code.trim() || actionBusy, action: () => setClearConfirm(true) },
  ]

  const editorContextMenu: MetadataAction[] = [
    ...runMenuItems,
    ...(canExplain ? [{ id: 'analyze', label: t('dbviews.analyze'), icon: 'git-branch', disabled: !code.trim() || actionBusy, action: runExplainPlan }] : []),
    ...(!plain ? [{ id: 'format', label: t('dbviews.format'), icon: 'wrench', disabled: !code.trim() || actionBusy, action: () => setCode(previous => formatSql(previous, engineId ?? engine, editorPreferences)) }] : []),
    { id: 'save', label: t('dbviews.saveQuery'), icon: 'save', disabled: !code.trim() || savingQuery, action: () => { void saveQuery() } },
    ...moreMenuItems,
  ]

  const menuOwner = JSON.stringify([connId, active, code, phase, defaultNamespace, engineId ?? engine, editorTarget?.target?.from, editorTarget?.target?.to])

  // Resolve active result set / pinned result tab for DataGrid & Insights & Export
  const effectiveSlotResult: LiveResultState | null =
    pinnedTabs.length > 0 ? (pinnedTabs[activePinnedIdx]?.result ?? result) : result
  const multiResultSets = effectiveSlotResult?.resultSets && effectiveSlotResult.resultSets.length > 1 ? effectiveSlotResult.resultSets : null
  const activeGridResult: LiveResultState | null = useMemo(() => {
    if (!effectiveSlotResult) return null
    if (multiResultSets && multiResultSets[activeResultSetIdx]) {
      const page = multiResultSets[activeResultSetIdx]
      return {
        ...effectiveSlotResult,
        columns: page.columns,
        rows: page.rows,
        binaryCells: page.binaryCells,
        largeValues: page.largeValues,
        rowsAffected: page.rowsAffected,
        truncated: page.truncated,
      }
    }
    return effectiveSlotResult
  }, [effectiveSlotResult, multiResultSets, activeResultSetIdx])

  const totalServerMsgCount = useMemo(
    () => statementResults.reduce((acc, s) => acc + (s.result?.messages?.length ?? 0), 0),
    [statementResults],
  )
  const messageBadgeCount = statementResults.length + totalServerMsgCount
  const currentTiming = statementResults[selectedStatement]?.result?.timing ?? activeGridResult?.timing ?? null
  const currentDurationMs = statementResults[selectedStatement]?.durationMs

  async function handleExportActiveResult(format: 'csv' | 'json' | 'xlsx') {
    if (!activeGridResult || activeGridResult.columns.length === 0) return
    try {
      if (format === 'xlsx') {
        const cols = activeGridResult.columns.map(c => c.name)
        if (isServer()) {
          const bytes = await exportXlsxBytes({ columns: cols, rows: activeGridResult.rows, sheetName: 'QueryResult' })
          const copy = new Uint8Array(bytes.byteLength)
          copy.set(bytes)
          const url = URL.createObjectURL(new Blob([copy], { type: 'application/vnd.openxmlformats-officedocument.spreadsheetml.sheet' }))
          const a = document.createElement('a')
          a.href = url
          a.download = 'query-result.xlsx'
          a.click()
          setTimeout(() => URL.revokeObjectURL(url), 1000)
        } else {
          const { save } = await import('@tauri-apps/plugin-dialog')
          const path = await save({ defaultPath: 'query-result.xlsx' })
          if (!path) return
          await exportXlsx({ columns: cols, rows: activeGridResult.rows, sheetName: 'QueryResult', path })
        }
      } else {
        const content = format === 'csv' ? resultToCsv(activeGridResult) : resultToJson(activeGridResult)
        const fileName = `query-result.${format}`
        if (isServer()) {
          const url = URL.createObjectURL(new Blob([content], { type: format === 'csv' ? 'text/csv;charset=utf-8' : 'application/json;charset=utf-8' }))
          const a = document.createElement('a')
          a.href = url
          a.download = fileName
          a.click()
          setTimeout(() => URL.revokeObjectURL(url), 1000)
        } else {
          const { save } = await import('@tauri-apps/plugin-dialog')
          const path = await save({ defaultPath: fileName })
          if (!path) return
          await exportFile(path, content)
        }
      }
    } catch (err) {
      setScopeError(dbErrMsg(err))
    }
  }

  const outputExportItems: MetadataAction[] = activeGridResult?.columns.length
    ? [
        { id: 'csv', label: t('sqlPro.exportCsv'), icon: 'file-text', action: () => { void handleExportActiveResult('csv') } },
        { id: 'json', label: t('sqlPro.exportJson'), icon: 'file-code', action: () => { void handleExportActiveResult('json') } },
        { id: 'xlsx', label: t('sqlPro.exportXlsx'), icon: 'table-2', action: () => { void handleExportActiveResult('xlsx') } },
      ]
    : []

  return (
    <div className="col db-sql-console" style={{ position: 'relative', height: '100%', width: '100%', minHeight: 0, minWidth: 0 }}>
      {editorSettingsOpen && active !== false && <DatabaseEditorSettings onClose={() => setEditorSettingsOpen(false)} />}
      {peekOpen && active !== false && connId && (
        <DatabaseStructurePeek key={connId} connId={connId} schemas={schemaOptions} defaultSchema={completionNamespace} onClose={() => setPeekOpen(false)} />
      )}
      {paramDialogOpen && active !== false && (
        <SqlParameterDialog
          parameterNames={paramDialogNames.length > 0 ? paramDialogNames : detectedParams.uniqueNames}
          bindings={paramBindings}
          onSave={next => setParamBindings(next)}
          onExecute={resolved => {
            setParamBindings(resolved)
            setParamDialogOpen(false)
            const pending = pendingParamRun
            setPendingParamRun(null)
            const targetSql = pending?.sql ?? targetFor(hasSelection ? 'selection' : 'current')?.sql ?? code
            const sub = substituteSqlParameters(targetSql, resolved)
            run(sub.sql, pending?.target, { newTab: pending?.newTab })
          }}
          onClose={() => {
            setParamDialogOpen(false)
            setPendingParamRun(null)
          }}
        />
      )}
      {multiDbOpen && active !== false && (
        <MultiDbExecuteDialog
          sql={
            plain
              ? code
              : substituteSqlParameters(
                  editorRef.current?.getExecutionTarget?.(hasSelection ? 'selection' : 'current')?.target?.sql ?? code,
                  paramBindings,
                ).sql
          }
          currentConnId={connId}
          currentConnName={connName}
          currentEngine={engine}
          maxRows={resultLimit}
          onClose={() => setMultiDbOpen(false)}
        />
      )}
      {dmlPreviewState && active !== false && (
        <div
          data-modal-backdrop="true"
          data-testid="sql-dml-preview-modal"
          role="dialog"
          aria-modal="true"
          aria-label={t('sqlPro.dmlPreviewTitle')}
          onMouseDown={e => {
            if (e.target === e.currentTarget) setDmlPreviewState(null)
          }}
          style={{
            position: 'fixed',
            inset: 0,
            zIndex: 100,
            display: 'grid',
            placeItems: 'center',
            padding: 20,
            backgroundColor: 'var(--backdrop-bg)',
          }}
        >
          <div
            className="col"
            style={{
              width: 'min(680px, calc(100vw - 32px))',
              maxHeight: 'min(82vh, 620px)',
              borderRadius: 14,
              overflow: 'hidden',
              backgroundColor: 'var(--surface-card)',
              border: '1px solid var(--border-hairline-alt)',
              boxShadow: 'var(--shadow-modal, var(--shadow-dropdown))',
            }}
          >
            <div className="row" style={{ justifyContent: 'space-between', alignItems: 'center', padding: '13px 16px', borderBottom: '1px solid var(--border-hairline)' }}>
              <div className="row gap8" style={{ alignItems: 'center' }}>
                <Icon name="eye" size={15} style={{ color: 'var(--accent-primary)' }} />
                <h3 style={{ margin: 0, fontSize: 14, fontWeight: 600, color: 'var(--text-primary)' }}>{t('sqlPro.dmlPreviewTitle')}</h3>
              </div>
              <button type="button" className="icon-btn bare" aria-label={t('sqlPro.close')} onClick={() => setDmlPreviewState(null)}>
                <Icon name="x" size={15} />
              </button>
            </div>
            <div className="col scrollon" style={{ padding: 16, gap: 10, overflowY: 'auto' }}>
              {dmlPreviewState.loading ? (
                <div className="row gap8" style={{ color: 'var(--text-tertiary)', padding: 12 }}>
                  <Icon name="loader" size={16} style={{ animation: 'spin 1s linear infinite' }} />
                  <span>{t('sqlPro.dmlPreviewLoading')}</span>
                </div>
              ) : dmlPreviewState.error ? (
                <div role="alert" style={{ color: 'var(--danger-fg)', fontSize: 12.5 }}>
                  {dmlPreviewState.error}
                </div>
              ) : dmlPreviewState.data ? (
                <>
                  <div className="row" style={{ gap: 12, alignItems: 'center', fontSize: 12.5 }}>
                    <span className="mono" style={{ fontWeight: 600, color: 'var(--text-primary)' }}>
                      {dmlPreviewState.data.operation} · {dmlPreviewState.data.targetTable}
                    </span>
                    <span style={{ color: 'var(--text-secondary)' }}>
                      {t('sqlPro.dmlPreviewEstimated', { count: dmlPreviewState.data.estimatedRows })}
                    </span>
                  </div>
                  {dmlPreviewState.data.warnings.map((w, i) => (
                    <div key={i} className="row gap6" style={{ padding: '7px 10px', borderRadius: 6, backgroundColor: 'var(--surface-subtle)', border: '1px solid var(--border-hairline)', color: 'var(--signal-amber)', fontSize: 12 }}>
                      <Icon name="alert-triangle" size={14} style={{ flex: 'none' }} />
                      <span>{w}</span>
                    </div>
                  ))}
                  <pre className="mono" style={{ margin: 0, padding: '8px 10px', borderRadius: 8, backgroundColor: 'var(--surface-sunken)', border: '1px solid var(--border-hairline)', fontSize: 11.5, overflow: 'auto', color: 'var(--text-secondary)' }}>
                    {dmlPreviewState.data.previewSql}
                  </pre>
                  {dmlPreviewState.data.sample.columns.length > 0 && (
                    <div style={{ maxHeight: 220, overflow: 'auto', border: '1px solid var(--border-hairline)', borderRadius: 6 }}>
                      <table style={{ width: '100%', borderCollapse: 'collapse', fontSize: 11.5, textAlign: 'left' }}>
                        <thead>
                          <tr style={{ backgroundColor: 'var(--surface-subtle)', color: 'var(--text-tertiary)', borderBottom: '1px solid var(--border-hairline)' }}>
                            {dmlPreviewState.data.sample.columns.map(col => (
                              <th key={col.name} style={{ padding: '5px 8px', fontWeight: 500, whiteSpace: 'nowrap' }}>{col.name}</th>
                            ))}
                          </tr>
                        </thead>
                        <tbody className="mono">
                          {dmlPreviewState.data.sample.rows.slice(0, 50).map((row, rIdx) => (
                            <tr key={rIdx} style={{ borderBottom: '1px solid var(--border-hairline)' }}>
                              {row.map((val, cIdx) => (
                                <td key={cIdx} style={{ padding: '4px 8px', maxWidth: 160, overflow: 'hidden', textOverflow: 'ellipsis', whiteSpace: 'nowrap', color: val === null ? 'var(--text-faint)' : 'var(--text-primary)' }}>
                                  {val === null ? 'NULL' : typeof val === 'object' ? JSON.stringify(val) : String(val)}
                                </td>
                              ))}
                            </tr>
                          ))}
                        </tbody>
                      </table>
                    </div>
                  )}
                </>
              ) : null}
            </div>
            <div className="row" style={{ justifyContent: 'flex-end', padding: '12px 16px', borderTop: '1px solid var(--border-hairline)', backgroundColor: 'var(--surface-subtle)' }}>
              <button type="button" className="btn btn-primary sm" onClick={() => setDmlPreviewState(null)}>
                {t('sqlPro.close')}
              </button>
            </div>
          </div>
        </div>
      )}

      {Object.keys(completionErrors).length > 0 && (
        <details style={{ padding: '5px 12px', fontSize: 11.5, color: 'var(--signal-amber)' }}>
          <summary>{t('workbench.completionMetadataNotices', { count: Object.keys(completionErrors).length })}</summary>
          {Object.entries(completionErrors).map(([key, message]) => (
            <div key={key}>{message}</div>
          ))}
        </details>
      )}
      {schemaError && (
        <div role="alert" style={{ padding: '6px 12px', color: 'var(--danger-fg)', fontSize: 12 }}>
          {t('dbviews.loadError', { message: schemaError })}
        </div>
      )}
      {scopeError && (
        <div role="alert" style={{ padding: '6px 12px', fontSize: 12, color: 'var(--signal-amber)' }}>
          {scopeError}
        </div>
      )}

      {/* Row 1: compact query toolbar (ACTION-MAP.md + §0.2A/B #4) */}
      <div className="db-query-toolbar">
        <div className="db-query-actions">
          <div className="db-run-group">
            {phase === 'running' ? (
              <Btn size="sm" variant="danger" icon="square" disabled={cancelRequested} onClick={stop}>
                {t(cancelRequested ? 'dbviews.cancelling' : 'dbviews.stop')}
              </Btn>
            ) : (
              <Btn
                size="sm"
                variant="primary"
                testId="sql-run"
                disabled={!code.trim() || session.loading || session.actionBusy || !!explain?.loading}
                icon="play"
                onClick={hasSelection ? runSelected : runCurrent}
              >
                {t(hasSelection ? 'dbviews.runSelectedSql' : plain ? 'dbviews.runSql' : 'dbviews.runCurrentSql')}{' '}
                <span style={{ opacity: 0.6, fontSize: 10, marginLeft: 2 }}>Alt↵</span>
              </Btn>
            )}
            <MetadataNodeActions
              className="db-run-menu"
              ownerKey={menuOwner}
              items={runMenuItems}
              title={t('dbviews.workspace.runOptions')}
              triggerIcon="chevron-down"
            >
              <span />
            </MetadataNodeActions>
          </div>

          {canExplain && (
            <button
              className="btn btn-secondary sm db-secondary-action"
              aria-label={t('dbviews.analyze')}
              data-testid="sql-explain"
              disabled={!code.trim() || phase === 'running' || session.loading || session.actionBusy || !!explain?.loading}
              title={t('dbviews.explainTitle')}
              onClick={runExplainPlan}
            >
              <Icon name="git-branch" size={15} />
              <span className="db-action-label">{t('dbviews.analyze')}</span>
            </button>
          )}
          <div style={{ width: 1, height: 18, background: 'var(--border-hairline)' }} />
          <button
            className="btn btn-secondary sm db-secondary-action"
            aria-label={t('dbviews.format')}
            title={t('dbviews.format')}
            disabled={plain || !code.trim() || actionBusy}
            onClick={() => setCode(prev => formatSql(prev, engineId ?? engine, editorPreferences))}
          >
            <Icon name="wrench" size={15} />
            <span className="db-action-label">{t('dbviews.format')}</span>
          </button>
          {!plain && (
            <button
              className="btn btn-secondary sm db-secondary-action"
              data-testid="sql-params-btn"
              aria-label={t('sqlPro.paramsButton', { count: detectedParams.uniqueNames.length })}
              title={t('sqlPro.paramsButton', { count: detectedParams.uniqueNames.length })}
              onClick={() => {
                setParamDialogNames(detectedParams.uniqueNames)
                setPendingParamRun(null)
                setParamDialogOpen(true)
              }}
            >
              <Icon name="sliders" size={14} />
              <span className="db-action-label">{t('sqlPro.paramsButton', { count: detectedParams.uniqueNames.length })}</span>
            </button>
          )}
          {!plain && connId && (
            <button
              className="btn btn-secondary sm db-secondary-action"
              data-testid="sql-multidb-btn"
              aria-label={t('sqlPro.multiDbButton')}
              title={t('sqlPro.multiDbButton')}
              disabled={!code.trim() || actionBusy}
              onClick={() => setMultiDbOpen(true)}
            >
              <Icon name="layers" size={14} />
              <span className="db-action-label">{t('sqlPro.multiDbButton')}</span>
            </button>
          )}
          <button
            className="btn btn-secondary sm db-secondary-action"
            aria-label={t('dbviews.saveQuery')}
            title={t('dbviews.saveQuery')}
            disabled={savingQuery || !code.trim()}
            onClick={() => {
              void saveQuery()
            }}
          >
            <Icon name="save" size={14} />
            <span className="db-action-label">{t('dbviews.saveQuery')}</span>
          </button>
          <MetadataNodeActions
            className="db-action-menu"
            ownerKey={menuOwner}
            items={moreMenuItems}
            title={t('dbviews.moreActions')}
            triggerLabel={t('dbviews.moreActions')}
          >
            <span />
          </MetadataNodeActions>
        </div>
        {querySessions && connId && (
          <QuerySessionToolbar
            ownerKey={menuOwner}
            info={session.info}
            loading={session.loading}
            busy={actionBusy}
            error={session.error}
            onAction={action => {
              void handleTransactionAction(action)
            }}
            onReconnect={() => {
              void session.reconnect()
            }}
          />
        )}
      </div>

      {/* Row 2: context bar (connection / schema / limit / timeout + layout & maximize editor) */}
      <div className="db-query-options" data-testid="sql-query-target">
        <div className="db-query-identity">
          <Icon name="database" size={13} style={{ color: 'var(--accent-primary)', flex: 'none' }} />
          <strong className="ell" title={connName || connId || t('dbviews.demoTarget')}>
            {connName || connId || t('dbviews.demoTarget')}
          </strong>
          {engine && (
            <span className="mono" style={{ color: 'var(--text-faint)', fontSize: 10 }}>
              {engineId || engine}
            </span>
          )}
          {completionNamespace && <Icon name="chevron-right" size={11} />}
          {supportsDefaultNamespace && schemaOptions.length > 1 ? (
            <select
              className="db-namespace-control"
              data-testid="sql-default-schema"
              aria-label={t('workbench.defaultSchema')}
              title={t('workbench.defaultSchema')}
              value={defaultNamespace}
              disabled={phase === 'running'}
              onChange={event => setDefaultNamespace(event.target.value)}
            >
              {schemaOptions.map(schema => (
                <option key={schema} value={schema}>
                  {schema}
                </option>
              ))}
            </select>
          ) : (
            completionNamespace && (
              <span className="mono ell" title={completionNamespace}>
                {completionNamespace}
              </span>
            )
          )}
        </div>

        {!querySessions && ['postgres', 'mysql', 'sqlite', 'duckdb', 'sqlserver', 'jdbc'].includes(engine ?? '') && connId && (
          <span className="chip" title={t('dbviews.sqlSessionHint')} style={{ fontSize: 11, color: 'var(--text-tertiary)' }}>
            {t('dbviews.sqlSession')}
          </span>
        )}
        {connId && (
          <label className="row gap6" style={{ fontSize: 11, color: 'var(--text-tertiary)' }}>
            {t('dbviews.resultLimit')}
            <select
              aria-label={t('dbviews.resultLimit')}
              value={resultLimit}
              disabled={phase === 'running'}
              onChange={e => setResultLimit(Number(e.target.value))}
              style={{
                backgroundColor: 'var(--surface-sunken)',
                color: 'var(--text-primary)',
                border: '1px solid var(--border-hairline)',
                borderRadius: 6,
                padding: '3px 24px 3px 6px',
              }}
            >
              {[100, 1000, 10000, 100000].map(limit => (
                <option key={limit} value={limit}>
                  {limit.toLocaleString()}
                </option>
              ))}
            </select>
          </label>
        )}
        {nativeCancellation && (
          <label className="row gap6" style={{ fontSize: 11, color: 'var(--text-tertiary)' }}>
            {t('dbviews.queryTimeout')}
            <select
              aria-label={t('dbviews.queryTimeout')}
              value={timeoutMs}
              disabled={phase === 'running'}
              onChange={e => setTimeoutMs(Number(e.target.value))}
              style={{
                backgroundColor: 'var(--surface-sunken)',
                color: 'var(--text-primary)',
                border: '1px solid var(--border-hairline)',
                borderRadius: 6,
                padding: '3px 24px 3px 6px',
              }}
            >
              <option value={0}>{t('dbviews.noTimeout')}</option>
              <option value={30000}>30 s</option>
              <option value={60000}>60 s</option>
              <option value={300000}>5 min</option>
            </select>
          </label>
        )}
        <div className="db-layout-toggle" aria-label={t('dbviews.workspace.layout')}>
          <button
            className="icon-btn bare"
            aria-label={t('dbviews.workspace.stacked')}
            title={t('dbviews.workspace.stacked')}
            aria-pressed={splitAxis === 'rows'}
            onClick={() => setSplitAxis('rows')}
          >
            <Icon name="rows" size={14} />
          </button>
          <button
            className="icon-btn bare"
            aria-label={t('dbviews.workspace.sideBySide')}
            title={t('dbviews.workspace.sideBySide')}
            aria-pressed={splitAxis === 'columns'}
            onClick={() => setSplitAxis('columns')}
          >
            <Icon name="columns" size={14} />
          </button>
        </div>

        {hasResults &&
          (paneMode === 'maxEditor' ? (
            <button className="icon-btn bare" title={t('dbviews.restorePane')} onClick={() => setPaneMode('split')}>
              <Icon name="minimize-2" size={15} />
            </button>
          ) : (
            <button className="icon-btn bare" title={t('dbviews.maximizeEditor')} onClick={() => setPaneMode('maxEditor')}>
              <Icon name="maximize-2" size={15} />
            </button>
          ))}
      </div>

      {/* Main split: Editor + Separator + 5-tab Output Dock */}
      <div ref={splitContainerRef} className="db-query-panes" data-testid="sql-query-panes" data-axis={splitAxis}>
        <div
          style={{
            display: paneMode === 'maxResults' ? 'none' : undefined,
            flexGrow: !hasResults || paneMode === 'maxEditor' ? 1 : splitRatio,
            flexBasis: 0,
            minHeight: splitAxis === 'rows' ? 140 : 0,
            minWidth: splitAxis === 'columns' ? 160 : 0,
            overflow: 'hidden',
            borderBottom: !hasResults ? 'none' : '1px solid var(--border-hairline)',
          }}
        >
          <SqlEditor
            ref={editorRef}
            target={connName || connId || 'SQL'}
            code={code}
            onChange={setCode}
            schema={editorSchema}
            diagnosticSchema={diagnosticSchema}
            hoverCatalog={hoverCatalog}
            engine={engineId ?? engine}
            defaultSchema={completionNamespace}
            contextActions={editorContextMenu}
            contextKey={menuOwner}
            onRun={runCurrent}
            onRunAll={() => runScope('all')}
            onRunSelection={runSelected}
            onRunStatement={handleGutterRunStatement}
            onParamClick={() => {
              setParamDialogNames(detectedParams.uniqueNames)
              setPendingParamRun(null)
              setParamDialogOpen(true)
            }}
            onNavigateObject={onNavigateObject}
            errorPosition={errorPos}
            onTargetChange={setEditorTarget}
            onSelectionChange={setHasSelection}
            placeholder={editorPlaceholder}
            plain={plain}
            completion={completion}
            lintSource={lintSource}
            extraCompletion={advancedCompletion}
          />
        </div>

        {hasResults && paneMode === 'split' && (
          <div
            className="db-pane-separator"
            data-active={splitHot}
            role="separator"
            tabIndex={0}
            aria-orientation={splitAxis === 'rows' ? 'horizontal' : 'vertical'}
            aria-label={t('dbviews.workspace.resizePanes')}
            aria-valuemin={15}
            aria-valuemax={85}
            aria-valuenow={Math.round(splitRatio * 100)}
            onKeyDown={event => {
              const keys = splitAxis === 'rows' ? ['ArrowUp', 'ArrowDown'] : ['ArrowLeft', 'ArrowRight']
              if (keys.includes(event.key)) {
                event.preventDefault()
                setSplitRatio(n => Math.max(0.15, Math.min(0.85, n + (event.key === keys[0] ? -0.04 : 0.04))))
              }
            }}
            onMouseDown={onSplitDragStart}
            onMouseEnter={() => setSplitHot(true)}
            onMouseLeave={() => setSplitHot(false)}
          />
        )}

        {hasResults && (
          <section
            className="col db-output-dock"
            data-testid="sql-output-dock"
            style={{
              display: paneMode === 'maxEditor' ? 'none' : undefined,
              flexGrow: paneMode === 'maxResults' ? 1 : 1 - splitRatio,
              flexBasis: 0,
              minHeight: 0,
            }}
          >
            {/* 5-Tab Output Bar: 结果 1..N | 洞察 | 消息 | 耗时 | 执行计划 */}
            <div className="db-output-toolbar">
              <nav className="db-output-nav" aria-label={t('dbviews.workspace.outputs')}>
                {pinnedTabs.length > 1 ? (
                  pinnedTabs.map((slot, idx) => (
                    <button
                      key={slot.id}
                      data-testid={`sql-result-tab-${idx + 1}`}
                      aria-pressed={outputView === 'result' && activePinnedIdx === idx}
                      onClick={() => {
                        setActivePinnedIdx(idx)
                        setActiveResultSetIdx(0)
                        setOutputView('result')
                        setRunSeq(s => s + 1)
                      }}
                    >
                      <Icon name="table-2" size={13} />
                      {slot.label}
                      <span className="db-output-count">{slot.result.rows.length}</span>
                    </button>
                  ))
                ) : multiResultSets ? (
                  multiResultSets.map((page, idx) => (
                    <button
                      key={idx}
                      aria-label={t('sqlPro.resultNumber', { index: idx + 1 })}
                      data-testid={`sql-result-tab-${idx + 1}`}
                      aria-pressed={outputView === 'result' && activeResultSetIdx === idx}
                      onClick={() => {
                        setActiveResultSetIdx(idx)
                        setOutputView('result')
                        setRunSeq(s => s + 1)
                      }}
                    >
                      <Icon name="table-2" size={13} />
                      {t('sqlPro.resultNumber', { index: idx + 1 })}
                      <span className="db-output-count">{page.rows.length}</span>
                    </button>
                  ))
                ) : (
                  <button
                    aria-label={t('dbviews.workspace.results')}
                    aria-pressed={outputView === 'result'}
                    onClick={() => setOutputView('result')}
                  >
                    <Icon name="table-2" size={13} />
                    {t('dbviews.workspace.results')}
                    {activeGridResult && activeGridResult.rowsAffected == null && (
                      <span className="db-output-count">{activeGridResult.rows.length}</span>
                    )}
                  </button>
                )}

                {!plain && (
                  <button
                    disabled={!activeGridResult?.columns.length || activeGridResult.rowsAffected != null || phase === 'running' || !!runErr}
                    aria-pressed={outputView === 'insights'}
                    onClick={() => setOutputView('insights')}
                  >
                    <Icon name="bar-chart-2" size={13} />
                    {t('resultInsights.title')}
                  </button>
                )}

                <button
                  aria-label={t('sqlPro.tabMessages')}
                  data-testid="sql-tab-messages"
                  aria-pressed={outputView === 'messages'}
                  onClick={() => setOutputView('messages')}
                >
                  <Icon name="terminal" size={13} />
                  {t('sqlPro.tabMessages')}
                  {messageBadgeCount > 0 && <span className="db-output-count">{messageBadgeCount}</span>}
                </button>

                <button
                  aria-label={t('sqlPro.tabTiming')}
                  data-testid="sql-tab-timing"
                  aria-pressed={outputView === 'timing'}
                  onClick={() => setOutputView('timing')}
                >
                  <Icon name="clock" size={13} />
                  {t('sqlPro.tabTiming')}
                  {(currentTiming?.totalMs ?? currentDurationMs) !== undefined && (
                    <span className="db-output-count">{currentTiming?.totalMs ?? currentDurationMs}ms</span>
                  )}
                </button>

                <button
                  disabled={!explain}
                  aria-pressed={outputView === 'plan'}
                  onClick={() => setOutputView('plan')}
                >
                  <Icon name="git-branch" size={13} />
                  {t('dbviews.workspace.plan')}
                </button>
              </nav>

              <div className="db-output-tools">
                {outputView === 'result' && statementResults[selectedStatement]?.source && (
                  <button
                    className="btn btn-ghost sm"
                    aria-label={t('dbviews.locateSqlSource')}
                    disabled={statementResults[selectedStatement].source!.document !== code}
                    title={t('dbviews.locateSqlSource')}
                    onClick={() => {
                      const range = statementResults[selectedStatement]?.source
                      if (range) locateSource(range)
                    }}
                  >
                    <Icon name="code" size={13} />
                    <span className="db-action-label">{t('dbviews.locateSqlSource')}</span>
                  </button>
                )}
                {outputView === 'result' && outputExportItems.length > 0 && (
                  <MetadataNodeActions
                    className="db-action-menu"
                    ownerKey={`sql-out-export-${runSeq}`}
                    items={outputExportItems}
                    title={t('sqlPro.exportResult')}
                    triggerIcon="download"
                    triggerLabel={t('sqlPro.exportResult')}
                  >
                    <span />
                  </MetadataNodeActions>
                )}
                {outputView === 'result' && !plain && (
                  (activeGridResult && activeGridResult.columns.length > 0 && activeGridResult.rowsAffected == null) ||
                  (!connId && phase === 'done')
                ) && (
                  <button
                    type="button"
                    className="btn btn-ghost sm"
                    data-testid="sql-transfer-result-btn"
                    title={t('transferPane.queryResultBtn')}
                    onClick={() => setTransferResultOpen(true)}
                  >
                    <Icon name="arrow-right" size={13} />
                    <span className="db-action-label">{t('transferPane.queryResultBtn')}</span>
                  </button>
                )}
                <button
                  className="icon-btn bare"
                  title={t(paneMode === 'maxResults' ? 'dbviews.restorePane' : 'dbviews.maximizeResults')}
                  onClick={() => setPaneMode(paneMode === 'maxResults' ? 'split' : 'maxResults')}
                >
                  <Icon name={paneMode === 'maxResults' ? 'minimize-2' : 'maximize-2'} size={14} />
                </button>
              </div>
            </div>

            {activeGridResult && outputView === 'result' && (
              <div className="db-output-metrics">
                {activeGridResult.rowsAffected != null ? (
                  <span role="status" style={{ color: 'var(--signal-green)' }}>
                    {receiptRowImpact(activeGridResult.sql, activeGridResult) !== undefined
                      ? t('dbviews.rowsAffected', { count: receiptRowImpact(activeGridResult.sql, activeGridResult) })
                      : t('dbviews.workspace.commandReceipt')}
                  </span>
                ) : (
                  <span>
                    {t('dbviews.workspace.returned')}{' '}
                    <strong className="mono">
                      {activeGridResult.rows.length.toLocaleString()}
                      {activeGridResult.truncated ? '+' : ''}
                    </strong>
                  </span>
                )}
                <span>
                  {t('dbviews.workspace.columns')} <strong className="mono">{activeGridResult.columns.length}</strong>
                </span>
                {statementResults[selectedStatement]?.durationMs !== undefined && (
                  <span>
                    {t('dbviews.workspace.roundTrip')}{' '}
                    <strong className="mono">{statementResults[selectedStatement].durationMs} ms</strong>
                  </span>
                )}
              </div>
            )}

            {/* Preserved Statement 1 / 2 secondary tablist (§0.2B #4) */}
            {statementResults.length > 1 && outputView !== 'plan' && (
              <div
                role="tablist"
                aria-label={t('dbviews.statementResults')}
                className="row scrollon"
                style={{ gap: 4, flex: 'none', overflowX: 'auto', padding: '4px 8px', borderBottom: '1px solid var(--border-hairline)' }}
              >
                {statementResults.map((entry, index) => (
                  <button
                    key={index}
                    role="tab"
                    aria-selected={selectedStatement === index}
                    title={entry.error ?? entry.sql}
                    onClick={() => {
                      setSelectedStatement(index)
                      setActiveResultSetIdx(0)
                      setRunErr(entry.error ?? null)
                      setErrorPos(entry.errorPosition ?? entry.result?.errorPosition ?? null)
                      setOutputView('result')
                      setResult(
                        entry.result
                          ? { ...entry.result, sql: entry.sql, defaultNamespace: entry.defaultNamespace, querySessionId: entry.querySessionId }
                          : null,
                      )
                      setRunSeq(sequence => sequence + 1)
                    }}
                    style={{
                      flex: 'none',
                      border: '1px solid var(--border-hairline)',
                      borderRadius: 6,
                      padding: '4px 8px',
                      cursor: 'pointer',
                      fontSize: 11,
                      background: selectedStatement === index ? 'var(--accent-soft)' : 'var(--surface-sunken)',
                      color: entry.error ? 'var(--danger-fg)' : 'var(--text-primary)',
                    }}
                  >
                    {t('dbviews.statementNumber', { number: index + 1 })}
                    {entry.error ? ' !' : ''}
                  </button>
                ))}
              </div>
            )}

            <div style={{ flex: 1, minHeight: 0, minWidth: 0 }}>
              {/* Mount existing ResultInsights untouched (WU-06 owns ResultInsights internals) */}
              {outputView === 'insights' && activeGridResult && <ResultInsights key={runSeq} result={activeGridResult} />}
              {outputView === 'messages' && (
                <QueryExecutionLog
                  entries={statementResults}
                  running={phase === 'running'}
                  error={runErr}
                  total={statementProgress.total}
                  document={code}
                  onLocate={locateSource}
                  onJumpToPosition={pos => {
                    setErrorPos(pos)
                    setPaneMode('split')
                    editorRef.current?.jumpToPosition?.(pos.line, pos.column)
                  }}
                />
              )}
              {outputView === 'timing' && (
                <QueryTimingPanel
                  timing={currentTiming}
                  durationMs={currentDurationMs}
                  entries={statementResults.map((s, idx) => ({
                    label: t('dbviews.statementNumber', { number: idx + 1 }),
                    sql: s.sql,
                    timing: s.result?.timing,
                    durationMs: s.durationMs,
                    rows: s.result?.rows.length,
                    error: s.error,
                  }))}
                />
              )}
              {explain && (
                <div style={{ height: '100%', display: outputView === 'plan' ? 'block' : 'none' }}>
                  <ExplainPlanViewer
                    plan={explain.plan}
                    loading={explain.loading}
                    error={explain.error}
                    sourceSql={explain.source?.target.sql}
                    onLocateSource={
                      explain.source?.document === code
                        ? () => {
                            const source = explain.source
                            if (source) locateSource({ document: source.document, from: source.target.from, to: source.target.to })
                          }
                        : undefined
                    }
                    onClose={() => setOutputView('result')}
                  />
                </div>
              )}
              <div style={{ height: '100%', minHeight: 0, display: outputView === 'result' ? 'block' : 'none' }}>
                {phase === 'idle' ? (
                  <div className="db-output-empty">
                    <Icon name="table-2" size={28} />
                    <strong>{t('dbviews.workspace.emptyResults')}</strong>
                    <p>{t('dbviews.workspace.emptyResultsHint')}</p>
                  </div>
                ) : phase === 'running' ? (
                  <div className="db-output-empty">
                    <Icon name="loader" size={24} style={{ animation: 'spin 1s linear infinite' }} />
                    <strong>{t('dbviews.executingOn', { target: connName || defaultNamespace || '—' })}</strong>
                    {statementProgress.total > 1 && <span>{t('dbviews.statementProgress', statementProgress)}</span>}
                    {runErr && (
                      <span role="alert" style={{ color: 'var(--danger-fg)' }}>
                        {runErr}
                      </span>
                    )}
                  </div>
                ) : connId ? (
                  <DataGrid
                    key={runSeq}
                    columns={activeGridResult?.columns ?? []}
                    rows={activeGridResult?.rows ?? []}
                    binaryCells={activeGridResult?.binaryCells}
                    largeValues={activeGridResult?.largeValues}
                    statusTones={D.statusTones}
                    density={density}
                    writable={false}
                    connId={connId}
                    engine={engine}
                    truncated={activeGridResult?.truncated}
                    sql={
                      plain ||
                      !activeGridResult?.sql ||
                      activeGridResult.rowsAffected != null ||
                      !!multiResultSets ||
                      classifyAiSqlExecution(activeGridResult.sql).category !== 'read' ||
                      classifyAiSqlExecution(activeGridResult.sql).reasons.includes('multi_statement')
                        ? undefined
                        : activeGridResult.sql
                    }
                    defaultNamespace={activeGridResult?.defaultNamespace}
                    querySessionId={activeGridResult?.querySessionId}
                    resultLabel={t('dbviews.queryResult')}
                    loadError={runErr ?? undefined}
                  />
                ) : (
                  <DataGrid
                    columns={D.ordersColumns.map(c => ({ name: c.name, type: c.type, pk: c.pk, fk: c.fk, icon: c.icon }))}
                    rows={D.ordersRows.map(r => D.ordersColumns.map(c => (r as unknown as Record<string, unknown>)[c.name]))}
                    statusTones={D.statusTones}
                    density={density}
                  />
                )}
              </div>
            </div>
          </section>
        )}
      </div>

      {sqlFileOpen && connId && (
        <SqlFileDialog
          connId={connId}
          connName={connName}
          readOnly={readOnly}
          isProduction={isProduction}
          savePassword={savePassword}
          onClose={() => setSqlFileOpen(false)}
        />
      )}
      {transferResultOpen && active !== false && (
        <QueryResultTransferModal
          sourceConnId={connId}
          sourceConnName={connName}
          sourceEngine={engine}
          defaultSchema={defaultNamespace || completionNamespace}
          columns={
            activeGridResult?.columns.length
              ? activeGridResult.columns
              : D.ordersColumns.map(c => ({ name: c.name, type: c.type, pk: c.pk, fk: c.fk, icon: c.icon }))
          }
          rows={
            activeGridResult?.columns.length
              ? activeGridResult.rows
              : D.ordersRows.map(r => D.ordersColumns.map(c => (r as unknown as Record<string, unknown>)[c.name]))
          }
          binaryCells={activeGridResult?.binaryCells}
          onClose={() => setTransferResultOpen(false)}
        />
      )}
      {clearConfirm && (
        <ConfirmModal
          title={t('dbviews.clearEditor')}
          message={t('dbviews.clearEditorWarning')}
          confirmLabel={t('dbviews.clearEditor')}
          cancelLabel={t('dbviews.keepSql')}
          danger
          confirmIcon="eraser"
          onCancel={() => setClearConfirm(false)}
          onConfirm={() => {
            setClearConfirm(false)
            setCode('')
          }}
        />
      )}
    </div>
  )
}
