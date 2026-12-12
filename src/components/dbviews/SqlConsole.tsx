/* ported from ref-ui/_extract/blob5.txt — verbatim per plan T1-T7; E6 wires the live query path */
import { useState, useEffect, useMemo, useRef } from 'react'
import { useTranslation } from 'react-i18next'
import { Icon } from '../Icon'
import { Btn } from '../atoms'
import { ConfirmModal } from '../modals/ConfirmModal'
import { useData } from '../../state/DataContext'
import { isServer } from '../../services/transport'
import { runQuery, splitQuery, exportFile, cancelQuery, runExplain, getSchema, loadSchemaNamespace, preferredNamespace, SCHEMA_INVALIDATED_EVENT, schemaColumnCatalog, tablePreview, erRelations, dbErrMsg } from '../../services/db'
import type { QueryResult, Schema, ErRelation } from '../../services/types'
import { classifyAiSqlExecution } from '../../services/aiSqlExecutionPolicy'
import { sqlAdvancedCompletion, type JoinTable } from './sqlAdvancedCompletion'
import { SqlEditor, type SqlEditorHandle } from './SqlEditor'
import type { SqlExecutionTarget, SqlTargetResult } from './sqlExecutionTarget'
import { MetadataNodeActions,type MetadataAction } from '../workbench/MetadataNodeActions'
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
import { QueryExecutionLog,receiptRowImpact,type QueryStatementReceipt } from './QueryExecutionLog'
import '../workbench/databaseWorkspace.css'
import { cacheMetadataRequest } from '../../services/dbMetadata'
import { referencedNamespaces } from './metadataReferences'
import { completionSchema } from './sqlCompletionSchema'
import { buildJoinTables } from './sqlJoinCatalog'
import { ExplainPlanViewer } from './ExplainPlanViewer'
import { DatabaseStructurePeek } from './DatabaseStructurePeek'
import { SqlFileDialog } from './SqlFileDialog'
import { parseExplainResult, supportsExplainPlan, type ParsedExplainPlan, type ExplainDatabaseType } from './explainPlan'
import { readHiddenSchemas, HIDDEN_SCHEMAS_EVENT } from '../../state/schemaFilter'
import type { DbType } from '../../services/db'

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
  /**
   * One-shot "seed-and-run" signal from the parent (history "执行" with no active
   * SQL console, 功能#3). When `seq` changes (per dispatch) AND this console is the
   * active one, the text is inserted and run once. Identity-stable seqs are not
   * re-run, so a re-render won't trigger a duplicate execution.
   */
  autoRun?: { text: string; seq: number }
  /**
   * True when this console is the currently-shown query tab. Consoles stay
   * MOUNTED while hidden, so only the active one may consume the global
   * `catio-insert` / `catio-run` (sql) window events — otherwise every open
   * query tab would insert the same text.
   */
  active?: boolean
  /** 连接引擎(conn.engine = dbType)。mongodb/elasticsearch → plain 模式(Task 10 实装)。 */
  engine?: string
  /** Specific catalog profile for editor syntax; transport and capabilities still use engine. */
  engineId?: string
  /** 连接名,用于"正在 X 上执行…"提示。缺省回落到当前默认命名空间。 */
  connName?: string
  /** 保存档 profile id — 随历史记录持久化,使历史可按连接删除/友好显示。 */
  profileId?: string
  /**
   * 上报"是否处于最大化"(paneMode !== 'split')给父级 DbWorkbench,
   * 用于最大化时联动收起左侧侧栏(功能#6)。仅当前活动 tab 的态影响侧栏。
   */
  onFullscreenChange?: (fullscreen: boolean) => void
}

type CompletedStatement = QueryStatementReceipt
type ColumnMap=Record<string,Record<string,string[]>>
interface ColumnSnapshot {connId:string;revision:number;namespaces:string;values:ColumnMap;complete:ColumnMap}
const EMPTY_COLUMNS:ColumnMap={}

export function SqlConsole({ density, fresh, connId, initialCode, initialDefaultSchema, autoRun, active, engine, engineId, connName, profileId, onFullscreenChange, querySessions = false, workbenchId, sessionOwnerId }: SqlConsoleProps) {
  const { t } = useTranslation()
  const session = useQuerySession(connId, querySessions, {profileId,workbenchId,ownerId:sessionOwnerId})
  const runBusy = useRef(false)
  // mongodb/elasticsearch/redis 用各自语法(mongo shell / REST+SQL / Redis 命令),
  // 编辑器走 plain 模式:不挂 SQL 补全、显示语法占位提示、结果网格只读(mongo 的 _id
  // 带 pk 标记会让 DataGrid 误开 SQL DML 编辑——对这些引擎必然失败)。
  // Redis 把输入当真实 Redis 命令执行(GET/HGETALL/SCAN…,见 redis driver 的 query())。
  const plain = engine === 'mongodb' || engine === 'elasticsearch' || engine === 'redis'
  // Redis 命令在连接时选定的 default_db 上执行(查询页不传库),故不显示库选择器,
  // 避免"选了 db 却不生效"的误导(ES 本就无多库概念)。
  const supportsDefaultNamespace = !['elasticsearch', 'redis', 'sqlserver'].includes(engine ?? '')
  const editorPlaceholder = engine === 'mongodb' ? t('dbviews.mongoPlaceholder')
    : engine === 'elasticsearch' ? t('dbviews.esPlaceholder')
    : engine === 'redis' ? t('dbviews.redisPlaceholder')
    : undefined
  const D = useData()
  const [code, setCode] = useState(
    // A fresh query starts with its optional seed template (or EMPTY when none).
    // The editor shows its own placeholder hint when empty.
    fresh ? (initialCode ?? '') : D.sampleSQL
  )
  const [phase, setPhase] = useState<'idle' | 'running' | 'done'>(fresh ? 'idle' : 'done')
  // Live result of the last successful run (only used when connId is set).
  const [result, setResult] = useState<(QueryResult & {
    sql: string
    querySessionId?: string
    defaultNamespace?: string
  }) | null>(null)
  const [runErr, setRunErr] = useState<string | null>(null)
  const [cancelRequested, setCancelRequested] = useState(false)
  const [timeoutMs, setTimeoutMs] = useState(0)
  const [resultLimit, setResultLimit] = useState(1000)
  const [statementResults, setStatementResults] = useState<CompletedStatement[]>([])
  const [selectedStatement, setSelectedStatement] = useState(0)
  const [statementProgress, setStatementProgress] = useState({ current: 0, total: 0 })
  const stopAfterStatement = useRef(false)
  const nativeCancellation = querySessions && session.info ? session.info.canCancel : ['postgres', 'mysql', 'sqlite', 'duckdb'].includes(engine ?? '')
  // T12 执行计划(EXPLAIN):非空时结果区显示 ExplainPlanViewer(树/表/JSON),关闭后回到普通结果。
  // 仅 PG/MySQL 且已连接(connId)支持(supportsExplainPlan + connId 门控)。
  const [explain, setExplain] = useState<{ source?:{document:string;target:SqlExecutionTarget};plan?: ParsedExplainPlan; loading: boolean; error?: string } | null>(null)
  const canExplain = !!connId && supportsExplainPlan(engine as DbType | undefined)
  // 编辑区是否需要让出空间给下方结果区:普通运行(phase!=='idle')或正在/已展示执行计划。
  const hasResults = !plain || phase !== 'idle' || !!explain
  const [outputView,setOutputView]=useState<'result'|'messages'|'plan'|'insights'>('result')
  const [splitAxis,setSplitAxis]=useState<'rows'|'columns'>('rows')
  // 每次出结果(成功或失败)自增,用作 DataGrid 的 key:换 key → 重新挂载 →
  // 清掉上一次查询残留的分页(serverRows)/编辑/排序状态。
  const [runSeq, setRunSeq] = useState(0)
  // Live schema/database namespaces (table names) fetched from the backend when connected.
  const [liveSchema, setLiveSchema] = useState<Schema | null>(null)
  const [defaultNamespace, setDefaultNamespace] = useState(initialDefaultSchema ?? '')
  const [schemaError, setSchemaError] = useState<string | null>(null)
  const [metadataRevision,setMetadataRevision]=useState(0)
  const [completionErrors,setCompletionErrors]=useState<Record<string,string>>({})
  // Live columns per schema namespace: { [schemaName]: { [table]: columns } }.
  const [columnSnapshot,setColumnSnapshot]=useState<ColumnSnapshot|null>(null)
  const columnGeneration=useRef(0)
  // Live foreign-key relations per schema namespace (S3 外键 JOIN 建议的数据源)。
  // 形如 { [schemaName]: ErRelation[] }(from.fromCol → to.toCol)。
  const [liveRelations, setLiveRelations] = useState<Record<string, ErRelation[]>>({})
  // Imperative handle to the CodeMirror editor for cursor-aware insertion.
  const editorRef = useRef<SqlEditorHandle>(null)
  const editorPreferences = useDatabaseEditorPreferences()
  const editorPreferencesRef = useRef(editorPreferences); editorPreferencesRef.current = editorPreferences
  const [editorSettingsOpen, setEditorSettingsOpen] = useState(false)
  const [hasSelection, setHasSelection] = useState(false)
  const [editorTarget,setEditorTarget]=useState<SqlTargetResult|null>(null)
  const [scopeError,setScopeError]=useState<string|null>(null)
  const [clearConfirm, setClearConfirm] = useState(false)
  const [peekOpen,setPeekOpen]=useState(false)
  useEffect(()=>{setPeekOpen(false)},[connId,active])
  useEffect(() => {setClearConfirm(false)},[connId,active,code])
  function targetFor(scope:'current'|'selection'|'all'):SqlExecutionTarget|null {
    const result=editorRef.current?.getExecutionTarget?.(scope)
    if(result?.target){setScopeError(null);return result.target}
    // Whole-document execution is explicit and remains available in max-results mode.
    if(scope==='all'&&code.trim())return {from:0,to:code.length,sql:code,kind:'all'}
    setScopeError(t('dbviews.scopeUnavailable.'+(result?.reason??'notReady')));return null
  }
  function runScope(scope:'current'|'selection'|'all') {const target=targetFor(scope);if(target)run(target.sql,target)}
  function runSelected() {runScope('selection')}
  function runCurrent() {runScope('current')}
  // 编辑区/结果区上下分隔(功能#5):编辑区占比,仅会话内存。
  const [splitRatio, setSplitRatio] = useState(0.41)
  // 一键最大化(功能#6):'split' 上下分屏 / 'maxEditor' 编辑区占满 / 'maxResults' 结果区占满。
  const [paneMode, setPaneMode] = useState<'split' | 'maxEditor' | 'maxResults'>('split')
  const [locateRequest,setLocateRequest]=useState<{document:string;from:number;to:number}|null>(null)
  const locateSource=(source:{document:string;from:number;to:number})=>{if(source.document!==code)return;setLocateRequest(source);setPaneMode('split')}
  useEffect(()=>{if(!locateRequest||paneMode==='maxResults')return;if(active!==false&&locateRequest.document===code)editorRef.current?.selectRange(locateRequest.from,locateRequest.to);setLocateRequest(null)},[locateRequest,paneMode,code,active])
  // 外层容器引用 — 拖动分隔条时按容器高度把位移换算成比例增量。
  const splitContainerRef = useRef<HTMLDivElement>(null)
  // 分隔条 hover/拖动高亮(不依赖外部 CSS 文件,内联实现,保证主题切换正常)。
  const [splitHot, setSplitHot] = useState(false)
  // T16 SQL 文件批量执行对话框开关。仅已连接(connId)时可用。
  const [sqlFileOpen, setSqlFileOpen] = useState(false)
  const [savedCode,setSavedCode]=useState(''),[savingQuery,setSavingQuery]=useState(false)
  useReportDatabaseWork('sql',code!==savedCode,phase==='running'||session.actionBusy||!!explain?.loading||savingQuery)
  async function saveQuery(){
    if(savingQuery)return
    const text=editorRef.current?.getExecutionTarget?.('all').target?.sql??code
    if(!text.trim())return
    setSavingQuery(true)
    try {
      if(isServer()){const url=URL.createObjectURL(new Blob([text],{type:'text/plain;charset=utf-8'}));const link=document.createElement('a');link.href=url;link.download=plain?'query.txt':'query.sql';link.click();setTimeout(()=>URL.revokeObjectURL(url),1000)}
      else {const {save}=await import('@tauri-apps/plugin-dialog');const path=await save({defaultPath:plain?'query.txt':'query.sql'});if(!path)return;await exportFile(path,text)}
      setSavedCode(text)
    }catch(error){setScopeError(dbErrMsg(error))}finally{setSavingQuery(false)}
  }

  // 上报最大化态给父级(功能#6 父子契约):非 split 即视为占满,父级据此联动收起侧栏。
  useEffect(() => { onFullscreenChange?.(paneMode !== 'split') }, [paneMode, onFullscreenChange])

  const splitDragCleanup=useRef<(()=>void)|null>(null)
  useEffect(()=>{if(active===false)splitDragCleanup.current?.();return()=>splitDragCleanup.current?.()},[active,connId])
  // The measured box is the actual editor/output body, excluding toolbars.
  function onSplitDragStart(e: React.MouseEvent) {
    e.preventDefault()
    const container = splitContainerRef.current
    if (!container) return
    splitDragCleanup.current?.()
    const total = container.getBoundingClientRect()[splitAxis==='rows'?'height':'width']
    if (total <= 0) return
    const startY = splitAxis==='rows'?e.clientY:e.clientX
    const startRatio = splitRatio
    const onMove = (ev: MouseEvent) => {
      const delta = ((splitAxis==='rows'?ev.clientY:ev.clientX) - startY) / total
      const next = Math.min(0.85, Math.max(0.15, startRatio + delta))
      setSplitRatio(next)
    }
    const onUp = () => {
      setSplitHot(false)
      document.removeEventListener('mousemove', onMove)
      document.removeEventListener('mouseup', onUp)
      splitDragCleanup.current=null
    }
    splitDragCleanup.current=onUp
    setSplitHot(true)
    document.addEventListener('mousemove', onMove)
    document.addEventListener('mouseup', onUp)
  }
  // Live collection names for the plain-mode mongo completion source. Held in a
  // ref so the (stable-identity) completion source reads the latest list without
  // rebuilding the editor extension on every schema change.
  const collectionsRef = useRef<string[]>([])
  // Sampled Redis key names for the plain-mode redis completion source (key args).
  const redisKeysRef = useRef<string[]>([])

  useEffect(()=>{
    if(!connId||(plain&&!supportsDefaultNamespace)){setLiveSchema(null);return}
    let alive=true,request=0
    setLiveSchema(null);setSchemaError(null);setCompletionErrors({})
    const load=()=>{const current=++request;void getSchema(connId,{lazy:true}).then(value=>{
      if(alive&&current===request){setLiveSchema(value);setSchemaError(value.defaultNamespaceError??null)}
    }).catch(e=>{if(alive&&current===request)setSchemaError(dbErrMsg(e))})}
    load()
    let timer:ReturnType<typeof setTimeout>|undefined
    const changed=(event:Event)=>{const detail=(event as CustomEvent<{connId?:string}>).detail
      if(detail?.connId&&detail.connId!==connId)return
      // Stop treating old columns as evidence before the catalog reload debounce.
      columnGeneration.current++;setColumnSnapshot(null)
      clearTimeout(timer);timer=setTimeout(()=>{setCompletionErrors({});setMetadataRevision(v=>v+1);load()},100)
    }
    window.addEventListener(SCHEMA_INVALIDATED_EVENT,changed)
    return()=>{alive=false;clearTimeout(timer);window.removeEventListener(SCHEMA_INVALIDATED_EVENT,changed)}
  },[connId,supportsDefaultNamespace,plain])

  // Plain-mode (redis) key-name sample for argument completion. SCAN-based
  // preview of the connected default DB (the pseudo-table "keys"); best-effort.
  useEffect(() => {
    if (!connId || engine !== 'redis') { redisKeysRef.current = []; return }
    let alive = true
    tablePreview(connId, undefined, 'keys', 300, 0)
      .then(res => {
        if (!alive) return
        const ki = res.columns.findIndex(c => c.name === 'key')
        redisKeysRef.current = ki >= 0 ? res.rows.map(r => String(r[ki])).filter(Boolean) : []
      })
      .catch(() => { if (alive) redisKeysRef.current = [] })
    return () => { alive = false }
  }, [connId, engine])

  // Stable completion source for the editor (mongo + redis). Identity is keyed on
  // engine so the editor extension isn't rebuilt as the live name lists load.
  const completion = useMemo(
    () => (engine === 'mongodb' ? mongoCompletion(() => collectionsRef.current)
      : engine === 'redis' ? redisCompletion(() => redisKeysRef.current)
      : undefined),
    [engine],
  )
  // Stable identity of the schema namespaces (names only) so the column fetch
  // re-runs when connId or the schema list changes, but NOT on every keystroke.
  const completionNamespace = supportsDefaultNamespace
    ? defaultNamespace || initialDefaultSchema || liveSchema?.defaultNamespace
    : liveSchema?.defaultNamespace
  const namespaceNames = useMemo(
    () => (liveSchema ? referencedNamespaces(plain ? '' : code, liveSchema.schemas.map(ns => ns.name), completionNamespace, engineId ?? engine) : []),
    [liveSchema, code, completionNamespace, engineId, engine, plain],
  )
  const namespaceKey = JSON.stringify(namespaceNames)
  const metadataScopeKey=namespaceNames.map(name=>liveSchema?.schemas.find(ns=>ns.name===name)?.status??'loaded').join(',')
  useEffect(()=>{
    if(!connId||namespaceNames.length===0)return
    let alive=true
    for(const name of namespaceNames){
      const ns=liveSchema?.schemas.find(item=>item.name===name)
      if(!ns||ns.status!=='unloaded')continue
      void loadSchemaNamespace(connId,name).then(value=>{if(alive)setLiveSchema(current=>current?{...current,schemas:current.schemas.map(item=>item.name===name?value:item)}:current)})
        .catch(e=>{if(alive)setCompletionErrors(current=>({...current,['objects:'+name]:name+': '+dbErrMsg(e)}))})
    }
    return()=>{alive=false}
    // Namespace identity and invalidation, not object identity, drive the request.
    // eslint-disable-next-line react-hooks/exhaustive-deps
  },[connId,namespaceKey,metadataScopeKey,metadataRevision])
  useEffect(()=>{
    if(engine!=='mongodb'){collectionsRef.current=[];return}
    const ns=liveSchema?.schemas.find(item=>item.name===defaultNamespace)
    collectionsRef.current=ns?[...ns.tables,...ns.views].map(item=>item.name):[]
  },[engine,liveSchema,defaultNamespace])

  // 结构面板漏斗筛掉的库/Schema,这里也只保留筛选后的(联动)。key 与 SchemaBrowser 一致
  // (conn.id 即此处的 profileId);监听变更事件,做到切换漏斗时库下拉实时刷新。
  const [hiddenSchemas, setHiddenSchemas] = useState<Set<string>>(
    () => new Set(profileId ? readHiddenSchemas(profileId) : []),
  )
  useEffect(() => {
    const refresh = () => setHiddenSchemas(new Set(profileId ? readHiddenSchemas(profileId) : []))
    refresh()
    if (typeof window === 'undefined') return
    window.addEventListener(HIDDEN_SCHEMAS_EVENT, refresh)
    return () => window.removeEventListener(HIDDEN_SCHEMAS_EVENT, refresh)
  }, [profileId])

  const schemaOptions = useMemo(
    () => (liveSchema ?? (connId ? { db: connId, schemas: [] } : D.schema)).schemas.map(ns => ns.name).filter(Boolean).filter(name => !hiddenSchemas.has(name)),
    [liveSchema, D.schema, hiddenSchemas],
  )
  const schemaOptionsKey = schemaOptions.join('\u0000')

  useEffect(() => {
    if (!supportsDefaultNamespace || schemaOptions.length === 0) { setDefaultNamespace(''); return }
    setDefaultNamespace(cur => {
      if (cur && schemaOptions.includes(cur)) return cur
      if (initialDefaultSchema && schemaOptions.includes(initialDefaultSchema)) return initialDefaultSchema
      return preferredNamespace(schemaOptions,initialDefaultSchema,liveSchema?.defaultNamespace)
    })
    // schemaOptionsKey captures option identity; avoid re-running just because
    // the memoized array identity changed.
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [supportsDefaultNamespace, schemaOptionsKey, initialDefaultSchema, liveSchema?.defaultNamespace])

  // Fetch REAL column names for each schema namespace from the live backend.
  // Best-effort: on rejection we leave that namespace out (editor falls back to
  // table-names-only). Re-runs only when connId or the namespace list changes.
  useEffect(() => {
    const generation=++columnGeneration.current
    if (!connId || plain || namespaceNames.length === 0) { setColumnSnapshot(null); return }
    let alive = true
    const current=()=>alive&&generation===columnGeneration.current
    Promise.all(
      namespaceNames.map(name =>
        schemaColumnCatalog(connId, name)
          .then(catalog => {
            if (current()) setCompletionErrors(current => {
              const next = { ...current }
              const errors = catalog.errors.map(error => error.schema + ': ' + error.message)
              if (catalog.truncated) errors.push(t('workbench.columnMetadataTruncated', { schema: name }))
              if (errors.length) next['columns:' + name] = errors.join('; ')
              else delete next['columns:' + name]
              return next
            })
            return [name, Object.fromEntries(catalog.tables),!catalog.truncated&&catalog.errors.length===0] as const
          })
          .catch(e => {if(current())setCompletionErrors(current=>({...current,['columns:'+name]:name+': '+dbErrMsg(e)}));return [name, {} as Record<string, string[]>,false] as const}),
      ),
    )
      .then(entries => { if (current()) setColumnSnapshot({connId,revision:metadataRevision,namespaces:namespaceKey,
        values:Object.fromEntries(entries.map(([name,columns])=>[name,columns])),
        complete:Object.fromEntries(entries.filter(([, ,complete])=>complete).map(([name,columns])=>[name,columns])),
      }) })
      .catch(() => { if (current()) setColumnSnapshot(null) })
    return () => { alive = false }
    // namespaceKey captures the namespace-name identity; intentionally not on liveSchema object.
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [connId, plain, namespaceKey, metadataRevision])

  const currentColumns=columnSnapshot&&columnSnapshot.connId===connId&&columnSnapshot.revision===metadataRevision&&columnSnapshot.namespaces===namespaceKey?columnSnapshot:null
  const liveColumns=currentColumns?.values??EMPTY_COLUMNS
  // Names and complete columns carry the same connection/namespace/revision.
  // Fresh metadata or locale changes schedule lint without changing the document.
  const lintSource = useMemo(() => engine === 'redis' ? redisLinter : plain ? undefined : sqlLinter(
    () => ({defaultSchema:completionNamespace,namespaces:connId
      ? liveSchema?.db===connId ? liveSchema.schemas : [] : D.schema.schemas,
      columnCatalogs:connId?currentColumns?.complete:undefined}),
    {engine:engineId??engine,checkReferences:editorPreferences.referenceDiagnostics,translate:(code,values)=>t('dbviews.sqlDiagnostics.'+code,values??{})},
  ), [engine,engineId,plain,connId,liveSchema,D.schema,completionNamespace,currentColumns,editorPreferences.referenceDiagnostics,t])

  // S3:每个库/Schema 的外键关系(JOIN 建议数据源)。复用 ER 图的 erRelations
  // (每库一次调用,廉价)。best-effort:失败的库留空,JOIN 建议对其降级为无候选。
  useEffect(() => {
    if (!connId || plain || namespaceNames.length === 0) { setLiveRelations({}); return }
    let alive = true
    Promise.all(
      namespaceNames.map(name =>
        cacheMetadataRequest(connId,`relations:${name}`,()=>erRelations(connId,name))
          .then(rels => {
            if (alive) setCompletionErrors(current => { const next = { ...current }; delete next['relations:' + name]; return next })
            return [name, rels] as const
          })
          .catch(e => {if(alive)setCompletionErrors(current=>({...current,['relations:'+name]:name+': '+dbErrMsg(e)}));return [name, [] as ErRelation[]] as const}),
      ),
    )
      .then(entries => { if (alive) setLiveRelations(Object.fromEntries(entries)) })
      .catch(() => { if (alive) setLiveRelations({}) })
    return () => { alive = false }
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [connId, plain, namespaceKey, metadataRevision])

  // Keep per-schema identity; unqualified names resolve through the editor's actual defaultSchema.
  const editorSchema = useMemo<SQLNamespace>(() => {
    const namespaces = (liveSchema ?? (connId ? { db: connId, schemas: [] } : D.schema)).schemas
    return completionSchema(namespaces, (ns, table) => connId
      ? liveColumns[ns]?.[table] ?? []
      : D.tableStructures[table]?.columns.map(c => c.name) ?? [], engineId ?? engine)
  }, [connId, liveSchema, liveColumns, D.schema, D.tableStructures, engineId, engine])

  const joinTablesRef = useRef<JoinTable[]>([])
  joinTablesRef.current = useMemo(() => buildJoinTables(
    (liveSchema ?? (connId ? { schemas: [] } : D.schema)).schemas,
    (ns, table) => connId ? liveColumns[ns]?.[table] ?? [] : D.tableStructures[table]?.columns.map(c => c.name) ?? [],
    connId ? liveRelations : Object.fromEntries(D.schema.schemas.map(ns => [ns.name, D.erModel.relations])),
  ), [connId, liveSchema, liveColumns, liveRelations, D.schema, D.tableStructures, D.erModel])
  const completionNamespaceRef = useRef(completionNamespace)
  completionNamespaceRef.current = completionNamespace

  // 引擎也以 ref 暴露给补全源,避免方言变化重建编辑器扩展。
  const engineRef = useRef(engine)
  engineRef.current = engineId ?? engine
  // 高级 SQL 补全源(函数签名补全 + 外键 JOIN 建议)。plain 引擎不挂(无 SQL 语义)。
  // 标识稳定:惰性读取 engine/joinTables,故 schema/外键加载不触发编辑器重建。
  const advancedCompletion = useMemo(
    () => (plain ? undefined : sqlAdvancedCompletion(() => engineRef.current, () => joinTablesRef.current, () => completionNamespaceRef.current, () => editorPreferencesRef.current.functionParameters)),
    [plain],
  )

  // 自增运行令牌：每次运行/停止都 +1，在途的 then/catch 只有令牌仍匹配时才落地。
  // 这样"停止"或被新一次运行取代时，旧结果会被丢弃,UI 立即交还控制权。
  const runToken = useRef(0)
  const activeExecution = useRef<string | null>(null)
  const executionSession = useRef<string | undefined>(undefined)
  useEffect(() => () => {
    runToken.current++
    runBusy.current=false
    if (connId && activeExecution.current) void (executionSession.current
      ? cancelQuery(connId,activeExecution.current,executionSession.current)
      : cancelQuery(connId,activeExecution.current)).catch(()=>{})
    activeExecution.current = null
  }, [connId])

  function run(sqlOverride?: string, target?:SqlExecutionTarget) {
    // 运行中不重复触发（避免 Alt↵ 在执行中再起一次）。
    if (phase === 'running' || runBusy.current || session.actionBusy) return
    setRunErr(null)
    // 普通运行接管结果区:清掉可能正在展示的执行计划,回到数据网格。
    setExplain(null);setOutputView('result')
    // A selection-run passes just the highlighted SQL; otherwise run the whole editor.
    const sql = sqlOverride ?? code
    // 空 / 纯空白 SQL 不执行：拦在所有入口（按钮 / Alt+Enter / 片段运行）之前，
    // 避免把空语句发给后端报错，或 mock 路径空转出现"执行中"。
    if (!sql.trim()) return
    const runDefaultNamespace = supportsDefaultNamespace && (defaultNamespace || initialDefaultSchema)
      ? (defaultNamespace || initialDefaultSchema)
      : undefined
    const sourceDocument=code
    const myToken = ++runToken.current
    runBusy.current=true
    if (connId) {
      setPhase('running'); setCancelRequested(false); setStatementResults([]); setStatementProgress({current:0,total:0}); setResult(null)
      stopAfterStatement.current = false
      const runId = globalThis.crypto?.randomUUID?.() ?? `query-${Date.now().toString(36)}-${Math.random().toString(36).slice(2)}`
      void (async () => {
        try {
          const ownedSession=querySessions ? await session.ensure() : undefined
          if(myToken!==runToken.current || stopAfterStatement.current)return
          executionSession.current=ownedSession?.id
          session.markBusy(true)
          const statements = plain ? [sql] : await splitQuery(connId, sql)
          const completed: CompletedStatement[] = []
          let sourceOffset=0
          for (let index = 0; index < statements.length; index++) {
            if (myToken !== runToken.current || stopAfterStatement.current) break
            const executionId = `${runId}-${index}`
            activeExecution.current = executionId
            setStatementProgress({ current: index + 1, total: statements.length })
            let entry: CompletedStatement
            const started=performance.now()
            try {
              const res = await runQuery(connId, statements[index], runDefaultNamespace,
                { name: connName, engine, profileId }, resultLimit,
                { executionId, timeoutMs: nativeCancellation ? timeoutMs : 0, ...(ownedSession ? {querySessionId:ownedSession.id} : {}) })
              entry = { sql: statements[index], defaultNamespace: runDefaultNamespace, querySessionId:ownedSession?.id, result: res }
            } catch (e) { entry = { sql: statements[index], defaultNamespace: runDefaultNamespace, querySessionId:ownedSession?.id, error: dbErrMsg(e) } }
            if (myToken !== runToken.current) return
            entry.durationMs=Math.max(0,Math.round(performance.now()-started))
            if(target){const offset=sql.indexOf(statements[index],sourceOffset);if(offset>=0){entry.source={document:sourceDocument,from:target.from+offset,to:target.from+offset+statements[index].length};sourceOffset=offset+statements[index].length}}
            completed.push(entry)
            setStatementResults([...completed]); setSelectedStatement(index)
            setResult(entry.result ? { ...entry.result, sql: entry.sql, defaultNamespace: entry.defaultNamespace, querySessionId: entry.querySessionId } : null)
            setRunErr(entry.error ?? null); setRunSeq(sequence => sequence + 1)
            if (entry.error || stopAfterStatement.current) break // never execute the remainder after failure/stop
          }
        } catch (e) {
          if (myToken === runToken.current) { setResult(null); setRunErr(dbErrMsg(e)) }
        } finally {
          if(myToken===runToken.current) {
            activeExecution.current=null;executionSession.current=undefined
            await session.refresh()
            if(myToken===runToken.current){runBusy.current=false;setCancelRequested(false);setPhase('done')}
          }
        }
      })()
      return
    }
    // Mock path: unchanged demo timing.
    setPhase('running')
    setTimeout(() => { if (myToken === runToken.current) {runBusy.current=false;setPhase('done')} }, 450)
  }

  // Do not release the UI or claim "stopped" before the backend query terminates.
  async function stop() {
    if (!connId) { runToken.current++; runBusy.current=false;setPhase('idle'); return }
    if (cancelRequested) return
    stopAfterStatement.current = true
    const executionId = activeExecution.current
    setCancelRequested(true)
    if (!executionId) return // split/dispatch phase: no statement is allowed to start afterward
    try { await (executionSession.current ? cancelQuery(connId,executionId,executionSession.current) : cancelQuery(connId, executionId)) }
    catch (e) {
      if (activeExecution.current === executionId) { setRunErr(dbErrMsg(e)); setCancelRequested(false) }
    }
  }

  // T12「解释」:对当前(或选中)SQL 取执行计划。复用 runToken 令牌,使其与
  // 普通运行/停止互斥(在途的 explain 被新运行/停止取代时丢弃),并切到 split 态
  // 让结果区可见。失败时把后端报错原样展示在查看器里(不污染普通结果)。
  function runExplainPlan() {
    if (!canExplain || runBusy.current || session.actionBusy) return
    // 选中优先:与普通 run() 一致 —— 编辑区选中片段时只对选中文本取计划,
    // 避免在多语句编辑区里对整段 code 运行 EXPLAIN(多语句会拼出非法 EXPLAIN)。
    const target=targetFor('current')
    if(!target)return
    const sql=target.sql
    if (!sql.trim()) return
    const myToken = ++runToken.current
    setPaneMode('split')
    const source={document:code,target}
    setExplain({ loading: true,source });setOutputView('plan');runBusy.current=true
    // 与普通 run() 一致:把选中的默认库/Schema 传给 EXPLAIN,否则后端落连接默认库报表不存在。
    const explainNamespace = supportsDefaultNamespace && (defaultNamespace || initialDefaultSchema)
      ? (defaultNamespace || initialDefaultSchema)
      : undefined
    ;(async()=>{
      const owned=querySessions ? await session.ensure() : undefined
      if(myToken!==runToken.current)throw new Error('SQL session owner changed')
      session.markBusy(true)
      return owned ? runExplain(connId!,sql,explainNamespace,owned.id) : runExplain(connId!,sql,explainNamespace)
    })()
      .then(res => {
        if (myToken !== runToken.current) return
        // engine 已被 canExplain 收窄为 PG/MySQL 之一。
        const plan = parseExplainResult(engine as ExplainDatabaseType, res)
        setExplain({ loading: false, plan,source })
      })
      .catch(e => {
        if (myToken !== runToken.current) return
        setExplain({ loading: false, error: dbErrMsg(e),source })
      }).finally(async()=>{await session.refresh();if(myToken===runToken.current)runBusy.current=false})
  }

  // Keep the latest run() in a ref so the (active-gated) event listener always
  // calls the current closure without re-subscribing on every keystroke.
  const runRef = useRef(run)
  runRef.current = run

  // 功能#3:父级派发的一次性"seed + run"(历史「执行」无激活 SQL 控制台时,
  // 由 DbWorkbench 新建/切换到本控制台并下发)。仅当本控制台为激活态、且 seq 未消费过
  // 才执行一次:插入文本到编辑器(jsdom 下编辑器未挂载则降级 setCode),再运行该语句。
  // 初值 -1(无效 seq):autoRun 仅在父级有意下发时才传入,故首个非空 autoRun 必然触发
  // (新建控制台挂载即带 autoRun 的分支也需要在挂载后运行)。
  const autoRunSeqRef = useRef(-1)
  useEffect(() => {
    if (active === false) return
    if (!autoRun || autoRun.seq === autoRunSeqRef.current) return
    autoRunSeqRef.current = autoRun.seq
    if (editorRef.current) editorRef.current.insertAtCursor(autoRun.text, true)
    else setCode(prev => (prev.trim() ? prev.replace(/\s*$/, '') + '\n\n' : '') + autoRun.text)
    runRef.current(autoRun.text)
  }, [autoRun, active])

  // Snippet / history / AI "insert" + "run" into the SQL editor.
  // GATING: only the ACTIVE query console consumes these global events, so N
  // mounted (hidden) tabs don't all insert the same text. When active is
  // undefined (e.g. a standalone console with no tab strip) we still respond so
  // existing single-console usages keep working.
  useEffect(() => {
    if (active === false) return
    const onInsert = (e: Event) => {
      const ce = e as CustomEvent<{ kind?: string; text?: string }>
      if (!ce.detail || ce.detail.kind !== 'sql' || typeof ce.detail.text !== 'string') return
      // Insert at the caret / replace the selection via the CodeMirror view.
      // Fall back to the previous append behavior if the editor isn't mounted yet.
      if (editorRef.current) editorRef.current.insertAtCursor(ce.detail.text)
      else setCode(prev => (prev.trim() ? prev.replace(/\s*$/, '') + '\n\n' : '') + ce.detail.text)
    }
    const onRun = (e: Event) => {
      const ce = e as CustomEvent<{ kind?: string; text?: string }>
      if (!ce.detail || ce.detail.kind !== 'sql' || typeof ce.detail.text !== 'string') return
      // Insert on a NEW LINE at the caret (so the statement is visible in the
      // editor), then run ONLY that statement — NOT the whole document. Running
      // the full buffer would concatenate it with any existing query and throw a
      // syntax error (`…WHERE…select * …`). Run the snippet text in isolation.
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

  const actionBusy=phase==='running'||session.loading||session.actionBusy||!!explain?.loading
  const editorMenu:MetadataAction[]=[
    {id:'current',label:t(plain?'dbviews.runSql':'dbviews.runCurrentSql'),icon:'play',disabled:!code.trim()||actionBusy,action:runCurrent},
    {id:'selection',label:t('dbviews.runSelectedSql'),icon:'snippet',disabled:!hasSelection||actionBusy,action:runSelected},
    ...(canExplain?[{id:'analyze',label:t('dbviews.analyze'),icon:'git-branch',disabled:!code.trim()||actionBusy,action:runExplainPlan}]:[]),
    {id:'all',label:t('dbviews.runEntireScript'),icon:'play',disabled:!code.trim()||actionBusy,action:()=>runScope('all')},
    {id:'find',label:t('dbviews.findReplace'),icon:'search',action:()=>editorRef.current?.openSearch?.()},
    ...(!plain ? [{ id:'editorSettings', label:t('dbEditor.title'), icon:'settings', action:()=>setEditorSettingsOpen(true) }] : []),
    ...(!plain&&connId?[{id:'peek',label:t('dbviews.structurePeek'),icon:'columns',disabled:!schemaOptions.length,action:()=>setPeekOpen(true)}]:[]),
    ...(!plain?[{id:'format',label:t('dbviews.format'),icon:'wrench',disabled:!code.trim()||actionBusy,action:()=>setCode(previous=>formatSql(previous,engineId??engine,editorPreferences))}]:[]),
    {id:'save',label:t('dbviews.saveQuery'),icon:'save',disabled:!code.trim()||savingQuery,action:()=>{void saveQuery()}},
    ...(connId&&!plain?[{id:'file',label:t('dbviews.sqlFileRunFile'),icon:'file-code',testId:'sql-run-file',disabled:actionBusy,action:()=>setSqlFileOpen(true)}]:[]),
    {id:'clear',label:t('dbviews.clearEditor'),icon:'eraser',danger:true,disabled:!code.trim()||actionBusy,action:()=>setClearConfirm(true)},
  ]
  const menuOwner=JSON.stringify([connId,active,code,phase,defaultNamespace,engineId??engine,editorTarget?.target?.from,editorTarget?.target?.to])
  return (
    <div className="col db-sql-console" style={{ position:'relative', height: '100%', width: '100%', minHeight: 0, minWidth: 0 }}>
      {editorSettingsOpen && active !== false && <DatabaseEditorSettings onClose={() => setEditorSettingsOpen(false)}/>}
      {peekOpen&&active!==false&&connId&&<DatabaseStructurePeek key={connId} connId={connId} schemas={schemaOptions} defaultSchema={completionNamespace} onClose={()=>setPeekOpen(false)}/>}
      {Object.keys(completionErrors).length>0&&<details style={{padding:'5px 12px',fontSize:11.5,color:'var(--signal-amber)'}}>
        <summary>{t('workbench.completionMetadataNotices',{count:Object.keys(completionErrors).length})}</summary>
        {Object.entries(completionErrors).map(([key,message])=><div key={key}>{message}</div>)}
      </details>}
      {schemaError && <div role="alert" style={{ padding: '6px 12px', color: 'var(--danger-fg)', fontSize: 12 }}>{t('dbviews.loadError', { message: schemaError })}</div>}
      {scopeError&&<div role="alert" style={{padding:'6px 12px',fontSize:12,color:'var(--signal-amber)'}}>{scopeError}</div>}
      {/* console toolbar — the query name lives in the tab strip above, so it's not
          repeated here; just the editor actions, right-aligned. */}
      <div className="db-query-toolbar">
        <div className="db-query-actions">
          <div className="db-run-group">
          {phase === 'running' ? (
            <Btn size="sm" variant="danger" icon="square" disabled={cancelRequested} onClick={stop}>
              {t(cancelRequested ? 'dbviews.cancelling' : 'dbviews.stop')}
            </Btn>
          ) : (
            <Btn size="sm" variant="primary" testId="sql-run" disabled={!code.trim() || session.loading || session.actionBusy || !!explain?.loading} icon="play" onClick={hasSelection?runSelected:runCurrent}>
              {t(hasSelection?'dbviews.runSelectedSql':plain?'dbviews.runSql':'dbviews.runCurrentSql')} <span style={{ opacity: .6, fontSize: 10, marginLeft: 2 }}>Alt↵</span>
            </Btn>
          )}
          <MetadataNodeActions className="db-run-menu" ownerKey={menuOwner} items={editorMenu.filter(item=>item.id==='all')} title={t('dbviews.workspace.runOptions')} triggerIcon="chevron-down"><span/></MetadataNodeActions>
          </div>
          {/* T12 执行计划入口:仅 PG/MySQL 且已连接时出现,空 SQL 时禁用。纯 icon + 悬浮提示
              「查看执行计划」(与右侧格式化/清除等工具按钮一致;\"解释\"二字易误解,去掉文字)。 */}
          {canExplain && (
            <button className="btn btn-secondary sm db-secondary-action" aria-label={t('dbviews.analyze')} data-testid="sql-explain" disabled={!code.trim() || phase==='running' || session.loading || session.actionBusy || !!explain?.loading}
              title={t('dbviews.explainTitle')} onClick={runExplainPlan}>
              <Icon name="git-branch" size={15} /><span className="db-action-label">{t('dbviews.analyze')}</span>
            </button>
          )}
          <div style={{ width: 1, height: 18, background: 'var(--border-hairline)' }} />
          <button className="btn btn-secondary sm db-secondary-action" aria-label={t('dbviews.format')} title={t('dbviews.format')} disabled={plain || !code.trim() || actionBusy}
            onClick={() => setCode(prev => formatSql(prev, engineId ?? engine, editorPreferences))}><Icon name="wrench" size={15} /><span className="db-action-label">{t('dbviews.format')}</span></button>
          <button className="btn btn-secondary sm db-secondary-action" aria-label={t('dbviews.saveQuery')} title={t('dbviews.saveQuery')} disabled={savingQuery||!code.trim()} onClick={()=>{void saveQuery()}}><Icon name="save" size={14}/><span className="db-action-label">{t('dbviews.saveQuery')}</span></button>
          <MetadataNodeActions className="db-action-menu" ownerKey={menuOwner} items={editorMenu.filter(item=>!['current','selection','all','analyze','format','save'].includes(item.id))} title={t('dbviews.moreActions')} triggerLabel={t('dbviews.moreActions')}><span/></MetadataNodeActions>
        </div>
        {querySessions&&connId&&<QuerySessionToolbar ownerKey={menuOwner} info={session.info} loading={session.loading} busy={actionBusy} error={session.error}
          onAction={action=>{void session.transact(action)}} onReconnect={()=>{void session.reconnect()}}/>}
      </div>
        <div className="db-query-options" data-testid="sql-query-target">
        <div className="db-query-identity"><Icon name="database" size={13} style={{color:'var(--accent-primary)',flex:'none'}}/>
          <strong className="ell" title={connName||connId||t('dbviews.demoTarget')}>{connName||connId||t('dbviews.demoTarget')}</strong>
          {engine&&<span className="mono" style={{color:'var(--text-faint)',fontSize:10}}>{engineId||engine}</span>}
          {completionNamespace&&<Icon name="chevron-right" size={11}/>}
          {supportsDefaultNamespace&&schemaOptions.length>1?<select className="db-namespace-control" data-testid="sql-default-schema" aria-label={t('workbench.defaultSchema')} title={t('workbench.defaultSchema')} value={defaultNamespace} disabled={phase==='running'} onChange={event=>setDefaultNamespace(event.target.value)}>
            {schemaOptions.map(schema=><option key={schema} value={schema}>{schema}</option>)}
          </select>:completionNamespace&&<span className="mono ell" title={completionNamespace}>{completionNamespace}</span>}
        </div>

          {!querySessions && ['postgres', 'mysql', 'sqlite', 'duckdb', 'sqlserver', 'jdbc'].includes(engine ?? '') && connId && <span className="chip" title={t('dbviews.sqlSessionHint')} style={{ fontSize: 11, color: 'var(--text-tertiary)' }}>{t('dbviews.sqlSession')}</span>}
          {connId && <label className="row gap6" style={{ fontSize: 11, color: 'var(--text-tertiary)' }}>
            {t('dbviews.resultLimit')}
            <select aria-label={t('dbviews.resultLimit')} value={resultLimit} disabled={phase === 'running'} onChange={e => setResultLimit(Number(e.target.value))}
              style={{ backgroundColor: 'var(--surface-sunken)', color: 'var(--text-primary)', border: '1px solid var(--border-hairline)', borderRadius: 6, padding: '3px 24px 3px 6px' }}>
              {[100, 1000, 10000, 100000].map(limit => <option key={limit} value={limit}>{limit.toLocaleString()}</option>)}
            </select>
          </label>}
          {nativeCancellation && <label className="row gap6" style={{ fontSize: 11, color: 'var(--text-tertiary)' }}>
            {t('dbviews.queryTimeout')}
            <select aria-label={t('dbviews.queryTimeout')} value={timeoutMs} disabled={phase === 'running'} onChange={e => setTimeoutMs(Number(e.target.value))}
              style={{ backgroundColor: 'var(--surface-sunken)', color: 'var(--text-primary)', border: '1px solid var(--border-hairline)', borderRadius: 6, padding: '3px 24px 3px 6px' }}>
              <option value={0}>{t('dbviews.noTimeout')}</option><option value={30000}>30 s</option><option value={60000}>60 s</option><option value={300000}>5 min</option>
            </select>
          </label>}
          <div className="db-layout-toggle" aria-label={t('dbviews.workspace.layout')}>
            <button className="icon-btn bare" aria-label={t('dbviews.workspace.stacked')} title={t('dbviews.workspace.stacked')} aria-pressed={splitAxis==='rows'} onClick={()=>setSplitAxis('rows')}><Icon name="rows" size={14}/></button>
            <button className="icon-btn bare" aria-label={t('dbviews.workspace.sideBySide')} title={t('dbviews.workspace.sideBySide')} aria-pressed={splitAxis==='columns'} onClick={()=>setSplitAxis('columns')}><Icon name="columns" size={14}/></button>
          </div>

          {hasResults && (
            paneMode === 'maxEditor'
              ? <button className="icon-btn bare" title={t('dbviews.restorePane')} onClick={() => setPaneMode('split')}><Icon name="minimize-2" size={15} /></button>
              : <button className="icon-btn bare" title={t('dbviews.maximizeEditor')} onClick={() => setPaneMode('maxEditor')}><Icon name="maximize-2" size={15} /></button>
          )}
        </div>
      <div ref={splitContainerRef} className="db-query-panes" data-testid="sql-query-panes" data-axis={splitAxis}>
      {/* editor — always grows to fill the available area (full width + height).
          When there are no results yet it fills the whole console; once a run
          starts it shares the space with the results region below (a split).
          功能#5/#6:split 态按 splitRatio 分配高度;maxEditor 占满;maxResults 时隐藏。 */}
      <div style={{
          display: paneMode === 'maxResults' ? 'none' : undefined,
          flexGrow: !hasResults || paneMode === 'maxEditor' ? 1 : splitRatio,
          flexBasis: 0,
          minHeight: splitAxis==='rows'?140:0,
          minWidth: splitAxis==='columns'?160:0,
          overflow:'hidden',
          borderBottom: !hasResults ? 'none' : '1px solid var(--border-hairline)',
        }}>
          <SqlEditor ref={editorRef} target={connName || connId || 'SQL'} code={code} onChange={setCode} schema={editorSchema} engine={engineId ?? engine} defaultSchema={completionNamespace} contextActions={editorMenu} contextKey={menuOwner} onRun={runCurrent} onRunAll={()=>runScope('all')} onRunSelection={runSelected} onTargetChange={setEditorTarget} onSelectionChange={setHasSelection} placeholder={editorPlaceholder} plain={plain} completion={completion} lintSource={lintSource} extraCompletion={advancedCompletion} />
        </div>
      {/* 功能#5:编辑区与结果区之间的水平拖动分隔条。仅在 split 态且有结果区时显示。 */}
      {hasResults && paneMode === 'split' && (
        <div
          className="db-pane-separator" data-active={splitHot}
          role="separator" tabIndex={0}
          aria-orientation={splitAxis==='rows'?'horizontal':'vertical'}
          aria-label={t('dbviews.workspace.resizePanes')} aria-valuemin={15} aria-valuemax={85} aria-valuenow={Math.round(splitRatio*100)}
          onKeyDown={event=>{const keys=splitAxis==='rows'?['ArrowUp','ArrowDown']:['ArrowLeft','ArrowRight'];if(keys.includes(event.key)){event.preventDefault();setSplitRatio(n=>Math.max(.15,Math.min(.85,n+(event.key===keys[0]?-.04:.04))))}}}
          onMouseDown={onSplitDragStart}
          onMouseEnter={() => setSplitHot(true)}
          onMouseLeave={() => setSplitHot(false)}

        />
      )}
      {hasResults&&<section className="col db-output-dock" data-testid="sql-output-dock" style={{display:paneMode==='maxEditor'?'none':undefined,flexGrow:paneMode==='maxResults'?1:1-splitRatio,flexBasis:0,minHeight:0}}>
        <div className="db-output-toolbar">
          <nav className="db-output-nav" aria-label={t('dbviews.workspace.outputs')}>
            <button aria-pressed={outputView==='result'} onClick={()=>setOutputView('result')}><Icon name="table-2" size={13}/>{t('dbviews.workspace.results')}</button>
            <button aria-label={t('dbviews.workspace.messages')} aria-pressed={outputView==='messages'} onClick={()=>setOutputView('messages')}><Icon name="terminal" size={13}/>{t('dbviews.workspace.messages')}{statementResults.length>0&&<span className="db-output-count">{statementResults.length}</span>}</button>
            {!plain && <button disabled={!result?.columns.length || result.rowsAffected != null || phase === 'running' || !!runErr} aria-pressed={outputView === 'insights'} onClick={() => setOutputView('insights')}><Icon name="columns" size={13}/>{t('resultInsights.title')}</button>}
            <button disabled={!explain} aria-pressed={outputView==='plan'} onClick={()=>setOutputView('plan')}><Icon name="git-branch" size={13}/>{t('dbviews.workspace.plan')}</button>
          </nav>
          <div className="db-output-tools">
            {outputView==='result'&&statementResults[selectedStatement]?.source&&<button className="btn btn-ghost sm" aria-label={t('dbviews.locateSqlSource')} disabled={statementResults[selectedStatement].source!.document!==code} title={t('dbviews.locateSqlSource')} onClick={()=>{const range=statementResults[selectedStatement]?.source;if(range)locateSource(range)}}><Icon name="code" size={13}/><span className="db-action-label">{t('dbviews.locateSqlSource')}</span></button>}
            <button className="icon-btn bare" title={t(paneMode==='maxResults'?'dbviews.restorePane':'dbviews.maximizeResults')} onClick={()=>setPaneMode(paneMode==='maxResults'?'split':'maxResults')}><Icon name={paneMode==='maxResults'?'minimize-2':'maximize-2'} size={14}/></button>
          </div>
        </div>
        {result&&outputView==='result'&&<div className="db-output-metrics">
          {result.rowsAffected!=null?<span role="status" style={{color:'var(--signal-green)'}}>{receiptRowImpact(result.sql,result)!==undefined?t('dbviews.rowsAffected',{count:receiptRowImpact(result.sql,result)}):t('dbviews.workspace.commandReceipt')}</span>:<span>{t('dbviews.workspace.returned')} <strong className="mono">{result.rows.length.toLocaleString()}{result.truncated?'+':''}</strong></span>}
          <span>{t('dbviews.workspace.columns')} <strong className="mono">{result.columns.length}</strong></span>
          {statementResults[selectedStatement]?.durationMs!==undefined&&<span>{t('dbviews.workspace.roundTrip')} <strong className="mono">{statementResults[selectedStatement].durationMs} ms</strong></span>}
        </div>}
          {statementResults.length > 1 && outputView!=='plan' && <div role="tablist" aria-label={t('dbviews.statementResults')} className="row scrollon" style={{ gap: 4, flex: 'none', overflowX: 'auto', padding: '4px 8px', borderBottom: '1px solid var(--border-hairline)' }}>
            {statementResults.map((entry, index) => <button key={index} role="tab" aria-selected={selectedStatement === index}
              title={entry.error ?? entry.sql} onClick={() => {
                setSelectedStatement(index); setRunErr(entry.error ?? null);setOutputView('result')
                setResult(entry.result ? { ...entry.result, sql: entry.sql, defaultNamespace: entry.defaultNamespace, querySessionId: entry.querySessionId } : null)
                setRunSeq(sequence => sequence + 1)
              }} style={{ flex: 'none', border: '1px solid var(--border-hairline)', borderRadius: 6, padding: '4px 8px', cursor: 'pointer', fontSize: 11,
                background: selectedStatement === index ? 'var(--accent-soft)' : 'var(--surface-sunken)', color: entry.error ? 'var(--danger-fg)' : 'var(--text-primary)' }}>
              {t('dbviews.statementNumber', { number: index + 1 })}{entry.error ? ' !' : ''}
            </button>)}
          </div>}

        <div style={{flex:1,minHeight:0,minWidth:0}}>
          {outputView === 'insights' && result && <ResultInsights key={runSeq} result={result}/>}
          {outputView==='messages'&&<QueryExecutionLog entries={statementResults} running={phase==='running'} error={runErr} total={statementProgress.total} document={code} onLocate={locateSource}/>}
          {explain&&<div style={{height:'100%',display:outputView==='plan'?'block':'none'}}><ExplainPlanViewer plan={explain.plan} loading={explain.loading} error={explain.error} sourceSql={explain.source?.target.sql} onLocateSource={explain.source?.document===code?()=>{const source=explain.source;if(source)locateSource({document:source.document,from:source.target.from,to:source.target.to})}:undefined} onClose={()=>setOutputView('result')}/></div>}
          <div style={{height:'100%',minHeight:0,display:outputView==='result'?'block':'none'}}>
            {phase==='idle'?<div className="db-output-empty"><Icon name="table-2" size={28}/><strong>{t('dbviews.workspace.emptyResults')}</strong><p>{t('dbviews.workspace.emptyResultsHint')}</p></div>
              :phase==='running'?<div className="db-output-empty"><Icon name="loader" size={24} style={{animation:'spin 1s linear infinite'}}/><strong>{t('dbviews.executingOn',{target:connName||defaultNamespace||'—'})}</strong>{statementProgress.total>1&&<span>{t('dbviews.statementProgress',statementProgress)}</span>}{runErr&&<span role="alert" style={{color:'var(--danger-fg)'}}>{runErr}</span>}</div>
              :(connId
                ? <DataGrid
                    key={runSeq}
                    columns={result?.columns ?? []}
                    rows={result?.rows ?? []}
                    binaryCells={result?.binaryCells}
                    largeValues={result?.largeValues}
                    statusTones={D.statusTones} density={density}
                    writable={false} connId={connId} engine={engine} truncated={result?.truncated}
                    // plain 引擎(mongo/es)不传 sql:服务端分页会拼 SQL LIMIT/OFFSET 必败,回落客户端分页。
                    sql={plain || !result?.sql || result.rowsAffected != null || classifyAiSqlExecution(result.sql).category !== 'read' || classifyAiSqlExecution(result.sql).reasons.includes('multi_statement') ? undefined : result.sql}
                    defaultNamespace={result?.defaultNamespace}
                    querySessionId={result?.querySessionId}
                    resultLabel={t('dbviews.queryResult')}
                    loadError={runErr ?? undefined} />
                : <DataGrid
                    columns={D.ordersColumns.map(c => ({ name: c.name, type: c.type, pk: c.pk, fk: c.fk, icon: c.icon }))}
                    rows={D.ordersRows.map(r => D.ordersColumns.map(c => (r as unknown as Record<string, unknown>)[c.name]))}
                    statusTones={D.statusTones} density={density} />)}
          </div>
        </div>
      </section>}
      </div>
      {clearConfirm && <ConfirmModal title={t('dbviews.clearEditor')} message={t('dbviews.clearEditorWarning')} confirmLabel={t('dbviews.clearEditor')} cancelLabel={t('dbviews.keepSql')} onCancel={()=>setClearConfirm(false)} onConfirm={()=>{setClearConfirm(false);setCode('');setHasSelection(false)}} />}
      {/* T16 SQL 文件批量执行对话框。 */}
      {sqlFileOpen && connId && (
        <SqlFileDialog connId={connId} connName={connName} onClose={() => setSqlFileOpen(false)} />
      )}
    </div>
  )
}
