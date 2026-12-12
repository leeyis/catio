import { MetadataSearch } from './MetadataSearch'
import { LazyTableColumns } from './LazyTableColumns'
import { SqlLibraryTree } from './SqlLibraryTree'
import type { SqlLibraryFile } from '../../services/db'
/* ported from ref-ui/_extract/blob7.txt — verbatim per plan T1-T7; live multi-schema tree wired in E-series */
import { useEffect, useRef, useState } from 'react'
import { useTranslation } from 'react-i18next'
import { Icon } from '../Icon'
import { MetadataNodeActions, type MetadataAction } from './MetadataNodeActions'
import { ConnGlyph, StatusDot } from '../atoms'
import { useData } from '../../state/DataContext'
import { readHiddenSchemas, resolveVisibleSchemas, writeHiddenSchemas } from '../../state/schemaFilter'
import { subscribeDbLiveness, type DbConnectionLivenessEvent } from '../../services/dbEvents'
import { formatUnlockCountdown, useWriteGuard } from '../dbviews/WriteUnlockModal'
import type { Connection, ExtendedObjectItem, SchemaNamespace, SchemaTable } from '../../services/types'
import type { ObjectAdminOp } from '../dbviews/ObjectAdminModal'
import type { DbObjectType } from '../../services/db'

export interface SchemaBrowserProps {
  /** Hidden workbenches must not retain an actionable portaled menu. */
  visible?: boolean
  width?:number
  connId?: string
  onLoadNamespace?: (name:string,force?:boolean)=>void
  /** Pick a table/view — carries BOTH the schema namespace and the object name (names are ambiguous across schemas). */
  onPick: (schema: string, name: string) => void
  onPin?: (schema:string,name:string)=>void
  onPinObject?: (schema:string,name:string,kind:'view'|'function'|'procedure')=>void
  /** Pick a view / function / procedure to show its definition (DDL/source) in the main panel. */
  onPickObject?: (schema: string, name: string, kind: 'view' | 'function' | 'procedure') => void
  /** Currently-selected object as schema+table, or null when not viewing a table. */
  active: { schema: string; table: string } | null
  onNewQuery: (schema?: string) => void
  /** Open the ER diagram. With no arg → current namespace; with a schema name → that schema's ER. */
  onOpenER: (schema?: string) => void
  /** Open the Data Compare tab. */
  onOpenCompare?: () => void
  /** WU-11: Open the Schema Diff workbench tab scoped to `schema`. */
  onOpenSchemaDiff?: (schema: string) => void
  /** WU-15: Open the unified Cross-DB Transfer workbench tab scoped to `schema`. */
  onOpenTransfer?: (schema: string) => void
  onOpenCommands?: () => void
  /** Open a fresh query tab seeded with a CREATE TABLE/VIEW template for the given schema. */
  onNewObjectTemplate?: (schema: string, kind: 'table' | 'view') => void
  /** Re-introspect the schema tree (drives both the header refresh button and the per-schema 刷新). */
  onRefresh?: () => void
  /**
   * Whole-database SQL export — invoked from a schema node's "..." menu. The parent
   * (DbWorkbench) opens the export dialog scoped to this schema. Omitted on the
   * mock/demo path and for engines without a DDL/INSERT concept (menu item hidden).
   */
  onExportDatabase?: (schema: string) => void
  /**
   * Object administration entry — invoked from a table/view/extended leaf's "..." menu. The
   * parent (DbWorkbench) opens the confirmation modal and runs the operation
   * against the live connection. Omitted on the mock/demo path (menu hidden).
   */
  onObjectAdmin?: (op: ObjectAdminOp, objectType: DbObjectType, schema: string, name: string) => void
  /** WU-09: Direct refresh of a materialized view (still guarded by useWriteGuard). */
  onRefreshMaterializedView?: (schema: string, name: string) => void
  /** WU-09: Schema / database level admin operations (create/drop/alter DB, attach DB, create/drop schema). */
  onSchemaAdmin?: (op: 'createDatabase' | 'dropDatabase' | 'alterDatabase' | 'attachDatabase' | 'createSchema' | 'dropSchema', schema: string) => void
  /** WU-09: Inspect object dependencies and/or table statistics. */
  onInspectObject?: (schema: string, name: string, objectType: string, initialTab?: 'deps' | 'stats') => void
  /** WU-09: Open ProcedureRunModal directly from function/procedure menu. */
  onExecuteProcedure?: (schema: string, name: string, kind: 'function' | 'procedure') => void
  /**
   * 跨库/跨表数据迁移入口 — 由表叶节点的"..."菜单触发。父级(DbWorkbench)以该
   * schema.table 为迁移源打开 DataTransferDialog。仅 live 连接提供(mock/演示路径隐藏)。
   */
  onTransferData?: (schema: string, table: string) => void
  erActive: boolean
  sqlActive: boolean
  disabledSql?: boolean
  disabledEr?: boolean
  /** Engine capability flags — hide unsupported "..." menu items. Default true keeps the mock/demo path unchanged. */
  canSqlConsole?: boolean
  canEr?: boolean
  canStructureEdit?: boolean
  /** Engine has a "view" concept — false hides the Views tree node entirely (Redis/Mongo/ES). */
  canViews?: boolean
  /** Engine has a "stored function/procedure" concept — false hides the Functions node (SQLite/Mongo/ES/Redis…). */
  canFunctions?: boolean
  /** Engine supports Data Compare — defaults true to preserve mock/test callers. */
  canDataCompare?: boolean
  /** WU-11: Engine supports Schema Diff — defaults true to preserve mock/test callers. */
  canSchemaDiff?: boolean
  /** WU-15: Engine supports Cross-DB Structure/Data Transfer — defaults true to preserve mock/test callers. */
  canStructureTransfer?: boolean
  /** WU-09: Engine supports schema namespace DDL (CREATE/DROP SCHEMA). */
  canSchemas?: boolean
  /** WU-09: Engine supports materialized views. */
  canMaterializedViews?: boolean
  /** WU-09: Engine supports sequences. */
  canSequences?: boolean
  /** WU-09: True for embedded file DBs (SQLite / DuckDB) -> shows Attach DB instead of Create/Drop DB. */
  isFileDb?: boolean
  /**
   * When connected to a live backend, ALL real schema namespaces to render the
   * tree from (each becomes its own collapsible top-level DB node). Omitted on
   * the mock/demo path → falls back to the seeded mock schema so the demo stays
   * pixel-identical.
   */
  schemas?: SchemaNamespace[]
  /** Real connection (live path) — drives the header name + engine label. Omitted on mock. */
  conn?: Connection
  /** True when connected to a live backend (hides the mock column-expansion affordance). */
  live?: boolean
  /** True while the schema tree is being re-introspected — spins the refresh icon. */
  refreshing?: boolean
  /** True while the INITIAL introspection is in flight — shows a skeleton instead of a blank tree. */
  loading?: boolean
  /** 整栏收起态:由父级 DbWorkbench 持有(含最大化联动)。收起后只剩一条窄边 + 展开按钮。 */
  collapsed?: boolean
  /** 切换收起/展开(收起按钮与窄边展开按钮都调用它)。 */
  onToggleCollapse?: () => void
  /** 点击底栏连接状态条时打开当前连接的编辑弹窗（可直达 `transport` 页签）。 */
  onEditConnection?: (tab?: 'basic' | 'transport' | 'ssl' | 'safety') => void
  /** WU-08: Explorer mode (`objects` | `library`), persisted per connection. */
  explorerMode?: 'objects' | 'library'
  onExplorerModeChange?: (mode: 'objects' | 'library') => void
  /** WU-08: Open a SQL library file in a query tab. */
  onOpenSqlFile?: (file: SqlLibraryFile) => void
  /** WU-08: Surface loaded SQL library files for ⌘K quick open. */
  onSqlFilesLoaded?: (files: SqlLibraryFile[]) => void
  /** WU-08: Open Dual-Mode Full-DB Search modal from Schema menu. */
  onOpenDbSearch?: (schema: string) => void
}

export function SchemaBrowser({ visible = true, width=216, connId, onLoadNamespace, onPick, onPickObject, onPin, onPinObject, active, onNewQuery, onOpenER, onOpenCompare, onOpenSchemaDiff, onOpenTransfer, onOpenCommands, onNewObjectTemplate, onRefresh, onObjectAdmin, onRefreshMaterializedView, onSchemaAdmin, onInspectObject, onExecuteProcedure, onTransferData, onExportDatabase, schemas, conn, live, refreshing, loading, collapsed, onToggleCollapse, onEditConnection, explorerMode: controlledMode, onExplorerModeChange, onOpenSqlFile, onSqlFilesLoaded, onOpenDbSearch, sqlActive, canSqlConsole = true, canEr = true, canStructureEdit = true, canViews = true, canFunctions = true, canDataCompare = true, canSchemaDiff = true, canStructureTransfer = true, canSchemas = false, canMaterializedViews = false, canSequences = false, isFileDb = false }: SchemaBrowserProps) {
  const { t } = useTranslation()
  const D = useData()
  const guard = useWriteGuard()
  const [uncontrolledMode, setUncontrolledMode] = useState<'objects' | 'library'>('objects')
  const explorerMode = controlledMode ?? uncontrolledMode
  const setExplorerMode = (mode: 'objects' | 'library') => {
    setUncontrolledMode(mode)
    onExplorerModeChange?.(mode)
  }
  // Live path: render every supplied namespace; mock path: the single seeded schema (pixel-identical).
  const namespaces: SchemaNamespace[] = schemas ?? D.schema.schemas
  const [q, setQ] = useState('')
  const query = q.toLowerCase()
  const globalSearch = !!live && !!connId && !!q.trim()

  // Liveness indicator updated via user-isolated `db://connection-liveness` event stream.
  const [liveness, setLiveness] = useState<'up' | 'down'>('up')
  useEffect(() => {
    setLiveness('up')
    if (!connId) return
    let unsub: (() => void) | undefined
    let cancelled = false
    void subscribeDbLiveness((payload: DbConnectionLivenessEvent) => {
      if (payload.connId !== connId) return
      setLiveness(payload.status === 'disconnected' || payload.status === 'idle_disconnected' ? 'down' : 'up')
    }).then(fn => {
      if (cancelled) fn()
      else unsub = fn
    })
    return () => {
      cancelled = true
      unsub?.()
    }
  }, [connId])

  const guardConnId = connId ?? conn?.id ?? null
  const roState = guardConnId
    ? guard.getState(guardConnId, { readOnly: conn?.readOnly, isProduction: conn?.prod })
    : null
  const showRoStrip = Boolean(guardConnId && (conn?.readOnly || roState?.readOnly))

  // Schema/database visibility filter (persisted per connection). Default = show all.
  // Connection-level `visibleDatabasePatterns` whitelist filters first; the tree funnel
  // (retaining Select All / Clear All) filters temporarily on top of the whitelist result.
  const connKey = conn?.id ?? 'demo'
  const [hidden, setHidden] = useState<Set<string>>(() => new Set(readHiddenSchemas(connKey)))
  useEffect(() => { setHidden(new Set(readHiddenSchemas(connKey))) }, [connKey])
  const [filterOpen, setFilterOpen] = useState(false)
  const filterRef = useRef<HTMLDivElement>(null)
  useEffect(() => {
    if (!filterOpen) return
    function onDown(e: MouseEvent) {
      if (filterRef.current && !filterRef.current.contains(e.target as Node)) setFilterOpen(false)
    }
    document.addEventListener('mousedown', onDown)
    return () => document.removeEventListener('mousedown', onDown)
  }, [filterOpen])
  function applyHidden(next: Set<string>) {
    setHidden(next)
    writeHiddenSchemas(connKey, [...next])
  }
  function toggleSchema(name: string) {
    const next = new Set(hidden)
    if (next.has(name)) next.delete(name); else next.add(name)
    applyHidden(next)
  }
  const { whitelisted: whitelistFiltered, visible: visibleNamespaces } = resolveVisibleSchemas(
    namespaces,
    conn?.visibleDatabasePatterns,
    hidden,
  )

  // Header: real connection when available, else the demo connection / text.
  const headerName = conn?.name ?? 'prod-orders'
  const headerEngine = conn ? (conn.engine ?? conn.sub) : 'PostgreSQL 16.2'
  const headerGlyph = conn ?? D.byId['d-orders']

  // 收起态:窄边 + 居中"展开"按钮,隐藏 header 文字/搜索/树/footer。
  if (collapsed) {
    return (
      <div className="col" style={{ width: 36, flex: 'none', alignItems: 'center', paddingTop: 10, borderRight: '1px solid var(--border-hairline)', background: 'var(--surface-card)' }}>
        <button className="icon-btn bare" data-testid="wb-expand-sidebar" style={{ width: 26, height: 26 }}
          title={t('workbench.expandSidebar')} aria-label={t('workbench.expandSidebar')} onClick={onToggleCollapse}>
          <Icon name="panel-left" size={15} style={{ color: 'var(--text-tertiary)' }} />
        </button>
      </div>
    )
  }

  return (
    <div className="col db-explorer" style={{ width, flex: 'none', borderRight: '1px solid var(--border-hairline)' }}>
      <div className="db-explorer-caption"><Icon name="database" size={12}/>{t('dbviews.workspace.explorer')}
        {onOpenCommands&&<button type="button" className="icon-btn bare db-explorer-commands" data-testid="wb-commands" aria-label={t('dbviews.commands')} title={`${t('dbviews.commands')} · Ctrl / ⌘ + K / Shift + P`} aria-keyshortcuts="Control+K Meta+K Control+Shift+P Meta+Shift+P" onClick={onOpenCommands}><Icon name="command" size={13}/></button>}
      </div>
      {/* Compact Objects | SQL Library switcher (WU-08) */}
      <div className="exp-seg" role="tablist" aria-label={t('sqlLib.switcherLabel')}>
        <button
          type="button"
          role="tab"
          aria-selected={explorerMode === 'objects'}
          data-testid="explorer-seg-objects"
          className={explorerMode === 'objects' ? 'on' : ''}
          onClick={() => setExplorerMode('objects')}
        >
          {t('sqlLib.tabObjects')}
        </button>
        <button
          type="button"
          role="tab"
          aria-selected={explorerMode === 'library'}
          data-testid="explorer-seg-library"
          className={explorerMode === 'library' ? 'on' : ''}
          onClick={() => setExplorerMode('library')}
        >
          {t('sqlLib.tabLibrary')}
        </button>
      </div>
      {/* header */}
      <div className="row" style={{ padding: '10px 10px 8px', justifyContent: 'space-between' }}>
        <div className="row gap6" style={{ minWidth: 0 }}><ConnGlyph conn={headerGlyph} size={24} radius={7} /><div className="col" style={{ lineHeight: 1.2, minWidth: 0 }}><span className="ell" style={{ fontSize: 12.5, fontWeight: 700 }}>{headerName}</span><span className="mono ell" style={{ fontSize: 9.5, color: 'var(--text-faint)' }}>{headerEngine}</span></div></div>
        <div className="row gap2">
          <button className="icon-btn bare" data-testid="wb-refresh" style={{ width: 26, height: 26 }} title={t('dbviews.workspace.refreshObjects')} onClick={onRefresh} disabled={refreshing}>
            <Icon name="refresh-cw" size={13} style={refreshing ? { animation: 'spin 1s linear infinite' } : undefined} />
          </button>
          {onToggleCollapse && (
            <button className="icon-btn bare" data-testid="wb-collapse-sidebar" style={{ width: 26, height: 26 }}
              title={t('workbench.collapseSidebar')} aria-label={t('workbench.collapseSidebar')} onClick={onToggleCollapse}>
              <Icon name="chevron-left" size={15} style={{ color: 'var(--text-tertiary)' }} />
            </button>
          )}
        </div>
      </div>
      <div className="db-explorer-actions">
        <button className="btn btn-secondary sm db-new-query" data-testid="wb-new-query" title={t('workbench.newQuery')} disabled={!canSqlConsole} onClick={()=>onNewQuery()}><Icon name="plus" size={14}/>{t('workbench.newQuery')}</button>
      </div>
      {/* Neutral read-only protection / timed write-unlock countdown strip */}
      {showRoStrip && guardConnId && (
        <div
          id="ro-strip"
          data-testid="ro-strip"
          data-unlocked={roState?.unlocked ? 'true' : 'false'}
          className={roState?.unlocked ? 'ro-strip unlocked' : 'ro-strip'}
        >
          <div className="row gap6" style={{ minWidth: 0 }}>
            <Icon
              name={roState?.unlocked ? 'unlock' : 'lock'}
              size={12}
              className="ro-lock-icon"
            />
            <span className="ell mono" style={{ fontSize: 11 }}>
              {roState?.unlocked
                ? t('safety.roStripUnlocked', { time: formatUnlockCountdown(roState.remainingSecs) })
                : t('safety.roStripLocked')}
            </span>
          </div>
          <button
            type="button"
            data-testid={roState?.unlocked ? 'ro-lock-btn' : 'ro-unlock-btn'}
            onClick={() => {
              if (roState?.unlocked) {
                void guard.lockNow(guardConnId)
              } else {
                void guard.openUnlockModal({
                  connId: guardConnId,
                  connName: conn?.name,
                  actionLabel: t('safety.manualUnlockAction'),
                  risk: 'standard',
                  savePassword: conn?.savePassword !== false,
                })
              }
            }}
          >
            {roState?.unlocked ? t('safety.roStripLockBtn') : t('safety.roStripUnlockBtn')}
          </button>
        </div>
      )}
      {/* Mode switch: SQL Library vs Object Tree */}
      {explorerMode === 'library' ? (
        <SqlLibraryTree
          connId={connId}
          connName={headerName}
          defaultSchema={visibleNamespaces[0]?.name ?? namespaces[0]?.name}
          onOpenFile={file => onOpenSqlFile?.(file)}
          onFilesLoaded={onSqlFilesLoaded}
        />
      ) : (
      <>
      {/* search + schema/database visibility filter */}
      <div className="row gap6" style={{ margin: '0 10px 8px', position: 'relative' }}>
        <div className="row gap6" style={{ flex: 1, minWidth: 0, height: 30, padding: '0 9px', background: 'var(--surface-sunken)', border: '1px solid var(--border-hairline)', borderRadius: 9 }}>
          <Icon name="search" size={13} style={{ color: 'var(--text-faint)' }} />
          <input value={q} onChange={e => setQ(e.target.value)} placeholder={t('workbench.searchTablesViews')} style={{ flex: 1, minWidth: 0, border: 'none', outline: 'none', background: 'transparent', fontSize: 12, color: 'var(--text-primary)' }} />
        </div>
        {whitelistFiltered.length > 1 && (
          <button className="icon-btn bare" data-testid="schema-filter-btn" title={t('workbench.filterSchemas')} aria-label={t('workbench.filterSchemas')}
            onClick={() => setFilterOpen(o => !o)} data-active={filterOpen ? '1' : undefined}
            style={{ width: 30, height: 30, flex: 'none', position: 'relative', color: hidden.size ? 'var(--accent-primary)' : 'var(--text-tertiary)' }}>
            <Icon name="filter" size={14} />
            {hidden.size > 0 && <span style={{ position: 'absolute', top: 3, right: 3, width: 6, height: 6, borderRadius: '50%', background: 'var(--accent-primary)' }} />}
          </button>
        )}
        {filterOpen && (
          <div ref={filterRef} data-testid="schema-filter-popover" className="col" style={{ position: 'absolute', top: '100%', right: 0, zIndex: 200, marginTop: 4, width: 224, background: 'var(--surface-card)', border: '1px solid var(--border-hairline)', borderRadius: 10, boxShadow: 'var(--shadow-dropdown)', overflow: 'hidden' }}>
            <div className="row" style={{ justifyContent: 'space-between', alignItems: 'center', padding: '8px 10px', borderBottom: '1px solid var(--border-hairline)' }}>
              <span style={{ fontSize: 11.5, fontWeight: 700, color: 'var(--text-tertiary)' }}>{t('workbench.filterSchemas')}</span>
              <div className="row gap8">
                <button onClick={() => applyHidden(new Set())} style={{ border: 'none', background: 'transparent', fontSize: 11, color: 'var(--accent-primary)', cursor: 'pointer', padding: 0 }}>{t('workbench.selectAll')}</button>
                <button onClick={() => applyHidden(new Set(whitelistFiltered.map(n => n.name)))} style={{ border: 'none', background: 'transparent', fontSize: 11, color: 'var(--text-tertiary)', cursor: 'pointer', padding: 0 }}>{t('workbench.clearAll')}</button>
              </div>
            </div>
            <div className="col scrollon" style={{ maxHeight: 264, overflowY: 'auto', padding: '4px 0' }}>
              {whitelistFiltered.map(ns => {
                const shown = !hidden.has(ns.name)
                return (
                  <button key={ns.name} data-testid={`schema-filter-item:${ns.name}`} onClick={() => toggleSchema(ns.name)} className="row gap8"
                    style={{ width: '100%', textAlign: 'left', padding: '6px 10px', border: 'none', background: 'transparent', cursor: 'pointer', alignItems: 'center' }}
                    onMouseEnter={e => { (e.currentTarget as HTMLButtonElement).style.background = 'var(--surface-sunken)' }}
                    onMouseLeave={e => { (e.currentTarget as HTMLButtonElement).style.background = 'transparent' }}>
                    <span style={{ width: 15, height: 15, borderRadius: 4, flex: 'none', display: 'grid', placeItems: 'center', border: `1.5px solid ${shown ? 'var(--accent-primary)' : 'var(--border-hairline-alt)'}`, background: shown ? 'var(--accent-primary)' : 'transparent' }}>
                      {shown && <Icon name="check" size={10} style={{ color: '#fff' }} />}
                    </span>
                    <Icon name="database" size={12} style={{ color: 'var(--signal-blue)', flex: 'none' }} />
                    <span className="ell" style={{ fontSize: 12.5, color: 'var(--text-primary)' }}>{ns.name}</span>
                    <span className="mono" style={{ marginLeft: 'auto', fontSize: 9.5, color: 'var(--text-faint)', flex: 'none' }}>{ns.tables.length}</span>
                  </button>
                )
              })}
            </div>
          </div>
        )}
      </div>
      {/* New query / ER moved into each schema's "⋯" hover menu (see SchemaNode). */}
      {/* tree — one collapsible top-level DB node per schema namespace.
          Live connection: skeleton while introspecting, empty-state when it returns
          nothing, otherwise the real tree. Mock path always has namespaces. */}
      <div className="grow scrollon" style={{ overflowY: 'auto', padding: '0 6px 10px' }}>
        {globalSearch && connId && <MetadataSearch connId={connId} query={q} onPick={onPick} onPickObject={onPickObject} onPin={onPin} onPinObject={onPinObject}/>}
        <div style={{display:globalSearch?'none':undefined}}>
        {loading && namespaces.length === 0 ? (
          <div className="col" style={{ gap: 9, padding: '8px 6px' }} aria-busy="true" data-testid="schema-skeleton">
            {[0, 1, 2, 3, 4, 5, 6].map(i => (
              <div key={i} className="row gap8" style={{ alignItems: 'center', paddingLeft: i % 3 === 0 ? 0 : 22 }}>
                <div className="skel" style={{ width: 13, height: 13, borderRadius: 4, flex: 'none' }} />
                <div className="skel" style={{ height: 10, width: i % 3 === 0 ? 110 : 140, maxWidth: '70%' }} />
              </div>
            ))}
          </div>
        ) : live && namespaces.length === 0 ? (
          <div className="col" style={{ alignItems: 'center', justifyContent: 'center', gap: 6, padding: '34px 12px', color: 'var(--text-faint)', textAlign: 'center' }}>
            <Icon name="database" size={22} />
            <span style={{ fontSize: 11.5 }}>{t('workbench.noSchemas')}</span>
          </div>
        ) : namespaces.length > 0 && visibleNamespaces.length === 0 ? (
          // Every schema is filtered out — offer a one-click "show all" escape hatch.
          <div className="col" style={{ alignItems: 'center', justifyContent: 'center', gap: 8, padding: '34px 12px', color: 'var(--text-faint)', textAlign: 'center' }}>
            <Icon name="filter" size={20} />
            <span style={{ fontSize: 11.5 }}>{t('workbench.allSchemasHidden')}</span>
            <button onClick={() => applyHidden(new Set())} style={{ border: '1px solid var(--border-hairline)', background: 'transparent', borderRadius: 7, padding: '4px 10px', fontSize: 11.5, color: 'var(--accent-primary)', cursor: 'pointer' }}>{t('workbench.showAllSchemas')}</button>
          </div>
        ) : visibleNamespaces.map(ns => (
          <SchemaNode key={ns.name} connId={connId} engine={conn?.engineId??conn?.engine} ownerKey={JSON.stringify([connId ?? connKey,visible,!globalSearch])} ns={ns} query={query} active={active} onPick={onPick} onPickObject={onPickObject} onPin={onPin} onPinObject={onPinObject} live={!!live}
            onNewQuery={onNewQuery} onOpenER={onOpenER} onOpenCompare={onOpenCompare} onOpenSchemaDiff={onOpenSchemaDiff} onOpenTransfer={onOpenTransfer} onOpenDbSearch={onOpenDbSearch} onNewObjectTemplate={onNewObjectTemplate} onRefresh={onRefresh} onObjectAdmin={onObjectAdmin} onRefreshMaterializedView={onRefreshMaterializedView} onSchemaAdmin={onSchemaAdmin} onInspectObject={onInspectObject} onExecuteProcedure={onExecuteProcedure} onTransferData={onTransferData} onExportDatabase={onExportDatabase}
            sqlActive={sqlActive} canSqlConsole={canSqlConsole} canEr={canEr} canStructureEdit={canStructureEdit}
            canViews={canViews} canFunctions={canFunctions} canDataCompare={canDataCompare} canSchemaDiff={canSchemaDiff} canStructureTransfer={canStructureTransfer}
            canSchemas={canSchemas} canMaterializedViews={canMaterializedViews} canSequences={canSequences} isFileDb={isFileDb}
            onLoadNamespace={onLoadNamespace} />
        ))}
        </div>
      </div>
      </>
      )}
      {/* footer */}
      <button
        type="button"
        data-testid="explorer-conn-footer"
        className={onEditConnection ? 'db-exp-foot clickable' : 'db-exp-foot'}
        onClick={onEditConnection ? () => onEditConnection('transport') : undefined}
        title={onEditConnection ? t('workbench.connectedFooterEditTitle') : undefined}
      >
        <StatusDot status={liveness} size={6} />
        <span className="ell" style={{ fontSize: 10.5, color: 'var(--text-faint)' }}>{live
          ? t('workbench.connectedLiveFooter', { target: conn?.name ?? conn?.engine ?? '—' })
          : t('workbench.connectedFooter')}</span>
        {onEditConnection && (
          <Icon name="settings" size={11} style={{ marginLeft: 'auto', color: 'var(--text-faint)', flex: 'none' }} />
        )}
      </button>
    </div>
  )
}

interface SchemaNodeProps {
  connId?:string
  engine?:string
  ownerKey: string
  onLoadNamespace?: (name:string,force?:boolean)=>void
  ns: SchemaNamespace
  onPin?:SchemaBrowserProps['onPin']
  onPinObject?:SchemaBrowserProps['onPinObject']
  query: string
  active: { schema: string; table: string } | null
  onPick: (schema: string, name: string) => void
  onPickObject?: (schema: string, name: string, kind: 'view' | 'function' | 'procedure') => void
  live: boolean
  onNewQuery: (schema?: string) => void
  onOpenER: (schema?: string) => void
  onOpenCompare?: () => void
  onOpenSchemaDiff?: (schema: string) => void
  onOpenTransfer?: (schema: string) => void
  onOpenDbSearch?: (schema: string) => void
  onNewObjectTemplate?: (schema: string, kind: 'table' | 'view') => void
  onRefresh?: () => void
  onObjectAdmin?: SchemaBrowserProps['onObjectAdmin']
  onRefreshMaterializedView?: SchemaBrowserProps['onRefreshMaterializedView']
  onSchemaAdmin?: SchemaBrowserProps['onSchemaAdmin']
  onInspectObject?: SchemaBrowserProps['onInspectObject']
  onExecuteProcedure?: SchemaBrowserProps['onExecuteProcedure']
  onTransferData?: (schema: string, table: string) => void
  onExportDatabase?: (schema: string) => void
  sqlActive: boolean
  canSqlConsole: boolean
  canEr: boolean
  canStructureEdit: boolean
  canViews: boolean
  canFunctions: boolean
  canDataCompare: boolean
  canSchemaDiff: boolean
  canStructureTransfer: boolean
  canSchemas: boolean
  canMaterializedViews: boolean
  canSequences: boolean
  isFileDb: boolean
}

/** One schema namespace rendered as a collapsible DB tree node (Tables / Views / Functions / Extended objects). */
function SchemaNode({ connId,engine,ownerKey, onLoadNamespace, ns, query, active, onPick, onPickObject, onPin, onPinObject, live, onNewQuery, onOpenER, onOpenCompare, onOpenSchemaDiff, onOpenTransfer, onOpenDbSearch, onNewObjectTemplate, onRefresh, onObjectAdmin, onRefreshMaterializedView, onSchemaAdmin, onInspectObject, onExecuteProcedure, onTransferData, onExportDatabase, sqlActive, canSqlConsole, canEr, canStructureEdit, canViews, canFunctions, canDataCompare, canSchemaDiff, canStructureTransfer, canSchemas, canMaterializedViews, canSequences, isFileDb }: SchemaNodeProps) {
  const { t } = useTranslation()
  const D = useData()
  // Schemas start COLLAPSED — a freshly-connected DB shows nothing expanded until the
  // user picks a schema (esp. important for connections with dozens of databases).
  // `tables` is pre-opened so that expanding a schema reveals its tables in one click.
  const [open, setOpen] = useState({
    schema: false,
    tables: true,
    views: false,
    fns: false,
    matviews: false,
    sequences: false,
    types: false,
    events: false,
    extensions: false,
    rules: false,
    synonyms: false,
  })
  const [expanded, setExpanded] = useState<Record<string, boolean>>({})
  useEffect(()=>{if(open.schema && ns.status==='unloaded')onLoadNamespace?.(ns.name)},[open.schema,ns.status,ns.name,onLoadNamespace])
  const countLabel=ns.status==='unloaded'?t('workbench.metadataNotLoaded'):ns.status==='loading'?t('workbench.metadataLoading'):ns.status==='error'?t('workbench.metadataUnavailable'):t('dbviews.workspace.tableCount',{count:ns.tables.length})
  // 复制节点名后的短暂反馈:被复制的节点名,~1.2s 后清空(图标 copy→check)。
  const [copiedName, setCopiedName] = useState<string | null>(null)
  const copyTimer = useRef<ReturnType<typeof setTimeout> | null>(null)
  useEffect(() => () => { if (copyTimer.current) clearTimeout(copyTimer.current) }, [])
  function copyName(name: string) {
    navigator.clipboard?.writeText(name)
    setCopiedName(name)
    if (copyTimer.current) clearTimeout(copyTimer.current)
    copyTimer.current = setTimeout(() => setCopiedName(null), 1200)
  }
  const tables: SchemaTable[] = ns.tables.filter(tbl => tbl.name.toLowerCase().includes(query))
  const filterExt = (list?: ExtendedObjectItem[]) => (list ?? []).filter(it => it.name.toLowerCase().includes(query))
  const matviews = filterExt(ns.extended?.materializedViews)
  const sequences = filterExt(ns.extended?.sequences)
  const customTypes = filterExt(ns.extended?.customTypes)
  const events = filterExt(ns.extended?.events)
  const extensions = filterExt(ns.extended?.extensions)
  const rules = filterExt(ns.extended?.rules)
  const synonyms = filterExt(ns.extended?.synonyms)
  const keyTone: Record<string, string> = { PK: 'var(--signal-amber)', FK: 'var(--signal-blue)', UNI: 'var(--signal-violet)' }

  // 按引擎能力动态构建:不支持的项直接隐藏(而非禁用)。严守 §0.2B #3 必留项！
  const schemaItems: { icon: string; label: string; action: () => void; testId?: string; danger?: boolean }[] = [
    ...(canSqlConsole ? [{ icon: 'terminal', label: t('workbench.newQuery'), action: () => onNewQuery(ns.name) }] : []),
    ...(canEr ? [{ icon: 'network', label: t('workbench.erDiagram'), action: () => onOpenER(ns.name) }] : []),
    ...(live && canSqlConsole && canSchemaDiff && onOpenSchemaDiff ? [{ icon: 'git-compare', label: t('schemaDiff.title'), testId: 'wb-schema-diff', action: () => onOpenSchemaDiff(ns.name) }] : []),
    ...(live&&canSqlConsole&&canDataCompare&&onOpenCompare ? [{ icon:'git-compare', label:t('compare.title'), testId:'wb-compare', action:onOpenCompare }] : []),
    ...(live&&canSqlConsole&&canStructureTransfer&&onOpenTransfer ? [{ icon:'arrow-right', label:t('transferPane.title'), testId:'wb-transfer', action:()=>onOpenTransfer(ns.name) }] : []),
    ...(live&&onOpenDbSearch ? [{ icon: 'search', label: t('dbSearch.menuEntry'), testId: 'wb-db-search', action: () => onOpenDbSearch(ns.name) }] : []),
    ...(canStructureEdit && onNewObjectTemplate ? [
      { icon: 'table-2', label: t('workbench.newTable'), action: () => onNewObjectTemplate(ns.name, 'table') },
      ...(canViews ? [{ icon: 'eye', label: t('workbench.newView'), action: () => onNewObjectTemplate(ns.name, 'view') }] : []),
    ] : []),
    ...(live && canStructureEdit && onSchemaAdmin ? [
      ...(isFileDb
        ? [{ icon: 'plug', label: t('workbench.objAdmin.attachDatabase'), testId: 'schema-admin-attach:' + ns.name, action: () => onSchemaAdmin('attachDatabase', ns.name) }]
        : [
            { icon: 'database', label: t('workbench.objAdmin.createDatabase'), testId: 'schema-admin-create-db:' + ns.name, action: () => onSchemaAdmin('createDatabase', ns.name) },
            { icon: 'pencil', label: t('workbench.objAdmin.alterDatabase'), testId: 'schema-admin-alter-db:' + ns.name, action: () => onSchemaAdmin('alterDatabase', ns.name) },
            { icon: 'trash-2', label: t('workbench.objAdmin.dropDatabase'), danger: true, testId: 'schema-admin-drop-db:' + ns.name, action: () => onSchemaAdmin('dropDatabase', ns.name) },
          ]),
      ...(canSchemas ? [
        { icon: 'folder-plus', label: t('workbench.objAdmin.createSchema'), testId: 'schema-admin-create-schema:' + ns.name, action: () => onSchemaAdmin('createSchema', ns.name) },
        { icon: 'trash-2', label: t('workbench.objAdmin.dropSchema'), danger: true, testId: 'schema-admin-drop-schema:' + ns.name, action: () => onSchemaAdmin('dropSchema', ns.name) },
      ] : []),
    ] : []),
    ...(onExportDatabase ? [{ icon: 'download', label: t('dbexport.title'), action: () => onExportDatabase(ns.name) }] : []),
    ...((onRefresh||onLoadNamespace) ? [{ icon: 'refresh-cw', label: t('workbench.refresh'), action: () => onLoadNamespace ? onLoadNamespace(ns.name,true) : onRefresh?.() }] : []),
  ]

  const menuItems: MetadataAction[] = schemaItems.map(item=>({...item,id:item.testId ?? item.label}))
  const folderItems=(kind:'tables'|'views'|'functions')=>menuItems.filter(item=>['terminal','refresh-cw',...(kind==='tables'?['table-2']:kind==='views'?['eye']:[])].includes(item.icon))
  const leafMenuItems = (objectType:'TABLE'|'VIEW'|'FUNCTION'|'MATERIALIZED_VIEW'|'SEQUENCE',name:string):MetadataAction[] => {
    const key=objectType+':'+name
    const actions:MetadataAction[] = []
    if (objectType === 'TABLE' || objectType === 'VIEW' || objectType === 'FUNCTION' || objectType === 'MATERIALIZED_VIEW') {
      actions.push({
        id:'open',
        icon:'eye',
        label:t('workbench.previewObject'),
        disabled:(objectType==='VIEW'||objectType==='FUNCTION')&&!onPickObject,
        action:()=>(objectType==='TABLE'||objectType==='MATERIALIZED_VIEW')?onPick(ns.name,name):onPickObject?.(ns.name,name,objectType==='VIEW'?'view':'function'),
      })
    }
    actions.push({id:'copy',icon:'copy',label:t('workbench.copyName'),action:()=>copyName(name)})
    if (objectType==='TABLE'||objectType==='MATERIALIZED_VIEW') {
      if (onPin) actions.push({id:'pin',icon:'pin',label:t('dbviews.pinTab'),action:()=>onPin(ns.name,name)})
    } else if ((objectType==='VIEW'||objectType==='FUNCTION') && onPinObject) {
      actions.push({id:'pin',icon:'pin',label:t('dbviews.pinTab'),action:()=>onPinObject(ns.name,name,objectType==='VIEW'?'view':'function')})
    }
    if (sqlActive) {
      actions.push({id:'insert',icon:'arrow-right-to-line',label:t('workbench.insertName'),action:()=>window.dispatchEvent(new CustomEvent('catio-insert',{detail:{kind:'sql',text:name}}))})
    }
    if (live && objectType === 'FUNCTION' && onExecuteProcedure) {
      actions.push({id:'execute',icon:'play',label:t('dbviews.objExecute'),testId:'leaf-exec:'+key,action:()=>onExecuteProcedure(ns.name,name,'function')})
    }
    if (live && onInspectObject && (objectType === 'TABLE' || objectType === 'VIEW' || objectType === 'FUNCTION' || objectType === 'MATERIALIZED_VIEW')) {
      actions.push({id:'deps',icon:'git-branch',label:t('workbench.objAdmin.dependencies'),testId:'leaf-deps:'+key,action:()=>onInspectObject(ns.name,name,objectType,'deps')})
      if (objectType === 'TABLE') {
        actions.push({id:'stats',icon:'bar-chart-2',label:t('workbench.objAdmin.tableStats'),testId:'leaf-stats:'+key,action:()=>onInspectObject(ns.name,name,'TABLE','stats')})
      }
    }
    if (live && canStructureEdit && objectType === 'MATERIALIZED_VIEW' && onRefreshMaterializedView) {
      actions.push({id:'refreshMview',icon:'refresh-cw',label:t('workbench.objAdmin.refreshMview'),testId:'leaf-refresh-mview:'+key,action:()=>onRefreshMaterializedView(ns.name,name)})
    }
    if(live&&canStructureEdit&&onObjectAdmin&&objectType!=='FUNCTION') {
      const admin:[ObjectAdminOp,string,boolean?][] = objectType === 'TABLE'
        ? [
            ['rename','pencil'],
            ['duplicate','copy'],
            ['duplicateWithData','layers'],
            ['empty','broom',true],
            ['truncate','eraser',true],
            ['vacuum','wrench'],
            ['drop','trash-2',true],
          ]
        : objectType === 'VIEW'
          ? [['rename','pencil'], ['drop','trash-2',true]]
          : [['drop','trash-2',true]]
      actions.push(...admin.map(([op,icon,danger])=>({id:op,icon,label:t('workbench.objAdmin.'+op),danger,testId:'leaf-admin-item:'+op+':'+key,action:()=>onObjectAdmin(op,objectType,ns.name,name)})))
    }
    if(live&&objectType==='TABLE'&&onTransferData)actions.push({id:'transfer',icon:'arrow-up-down',label:t('workbench.objAdmin.transferData'),testId:'leaf-transfer:'+key,action:()=>onTransferData(ns.name,name)})
    return actions
  }

  // Hover-revealed copy/insert actions for a leaf node (table/view/function).
  // Insert is only offered when the active tab is a SQL console (catio-insert is a no-op otherwise).
  const leafActions = (name: string) => {
    const copied = copiedName === name
    return (
      // 行内布局(非绝对定位):hover 时出现并挤压名字使其省略号截断,避免遮挡表名。
      <span className="treerow-actions" style={{ gap: 2, alignItems: 'center', marginLeft: 'auto' }}>
        <button className="icon-btn bare" title={copied ? t('dbviews.copied') : t('workbench.copyName')} aria-label={t('workbench.copyName')}
          onClick={e => { e.stopPropagation(); copyName(name) }}
          style={{ width: 20, height: 20 }}>
          <Icon name={copied ? 'check' : 'copy'} size={12} style={{ color: copied ? 'var(--signal-green)' : 'var(--text-tertiary)' }} />
        </button>
        {sqlActive && (
          <button className="icon-btn bare" title={t('workbench.insertName')} aria-label={t('workbench.insertName')}
            onClick={e => { e.stopPropagation(); window.dispatchEvent(new CustomEvent('catio-insert', { detail: { kind: 'sql', text: name } })) }}
            style={{ width: 20, height: 20 }}>
            <Icon name="arrow-right-to-line" size={12} style={{ color: 'var(--accent-primary)' }} />
          </button>
        )}
      </span>
    )
  }

  return (
    <>
      <MetadataNodeActions ownerKey={ownerKey+JSON.stringify([ns.name,'schema'])} items={menuItems} title={t('workbench.schemaMenu')} className="row" style={{alignItems:'center'}}>
        <div style={{flex:1,minWidth:0}}><TreeNode icon="database" iconColor="var(--signal-blue)" label={ns.name} count={countLabel} open={open.schema} onToggle={()=>setOpen(o=>({...o,schema:!o.schema}))} depth={0} testId={'schema-node:'+ns.name}/></div>
      </MetadataNodeActions>
      {open.schema && <>
        {ns.status==='loading'&&<div role="status" style={{padding:'8px 18px',fontSize:11.5,color:'var(--text-tertiary)'}}>{t('workbench.metadataLoading')}</div>}
        {(ns.error||ns.routineError)&&<div role="alert" style={{padding:'8px 18px',fontSize:11.5,color:'var(--danger-fg)',overflowWrap:'anywhere'}}>
          <div>{ns.error??ns.routineError}</div>
          {onLoadNamespace&&<button className="btn btn-ghost sm" onClick={()=>onLoadNamespace(ns.name,true)}>{t('workbench.metadataRetry')}</button>}
        </div>}
        <MetadataNodeActions ownerKey={JSON.stringify([ownerKey,ns.name,'tables'])} items={folderItems('tables')} title={t('workbench.schemaMenu')} className="row" triggerTestId={'folder-menu:tables:'+ns.name}><TreeNode icon="folder" label={t('workbench.tables')} count={tables.length} open={open.tables} onToggle={() => setOpen(o => ({ ...o, tables: !o.tables }))} depth={1} /></MetadataNodeActions>
        {open.tables && tables.map(tbl => {
          const st = D.tableStructures[tbl.name]
          const isOpen = expanded[tbl.name]
          const isActive = active != null && active.schema === ns.name && active.table === tbl.name
          // In live mode we never show mock column expansion (the Structure tab covers columns).
          const showExpand = !!connId || (!live && !!st)
          return (
            <div key={tbl.name}>
              <MetadataNodeActions ownerKey={ownerKey+JSON.stringify([ns.name,'TABLE',tbl.name])} items={leafMenuItems('TABLE',tbl.name)} title={t('workbench.schemaMenu')} triggerTestId={'leaf-admin-btn:TABLE:'+tbl.name} className="row treeleaf treerow" style={{ position: 'relative', alignItems: 'center', gap: 2, paddingLeft: 22, paddingRight: 6, borderRadius: 8, background: isActive ? 'var(--accent-soft)' : 'transparent' }}>
                {showExpand
                  ? <button onClick={() => setExpanded(e => ({ ...e, [tbl.name]: !e[tbl.name] }))} style={{ width: 18, height: 26, display: 'grid', placeItems: 'center', flex: 'none' }} title={t('workbench.expandColumns')}>
                      <Icon name="chevron-right" size={11} style={{ color: 'var(--text-faint)', transition: 'transform .15s', transform: isOpen ? 'rotate(90deg)' : 'none' }} />
                    </button>
                  : <span style={{ width: 18, height: 26, flex: 'none' }} />}
                <button data-testid={`schema-tbl:${ns.name}.${tbl.name}`} onDoubleClick={()=>onPin?.(ns.name,tbl.name)} onClick={() => onPick(ns.name, tbl.name)} style={{ flex: 1, display: 'flex', alignItems: 'center', gap: 7, padding: '5px 6px 5px 0', minWidth: 0, color: isActive ? 'var(--accent-primary)' : 'var(--text-secondary)' }}>
                  <Icon name="table-2" size={13} style={{ color: isActive ? 'var(--accent-primary)' : 'var(--text-tertiary)', flex: 'none' }} />
                  <span className="ell mono" style={{ fontSize: 12, fontWeight: isActive ? 600 : 400 }}>{tbl.name}</span>
                  {tbl.pinned && <Icon name="star" size={10} style={{ color: 'var(--signal-amber)', fill: 'var(--signal-amber)', flex: 'none' }} />}
                  <span className="rowcount mono" style={{ marginLeft: 'auto', fontSize: 9.5, color: 'var(--text-faint)', flex: 'none' }}>{tbl.rows}</span>
                </button>
                {leafActions(tbl.name)}
              </MetadataNodeActions>
              {connId&&isOpen&&<LazyTableColumns ownerKey={ownerKey} connId={connId} schema={ns.name} table={tbl.name} engine={engine} sqlActive={sqlActive}/>}
              {!connId && showExpand && isOpen && st && (
                <div className="col" style={{ paddingLeft: 40, paddingBottom: 4 }}>
                  {st.columns.map(c => (
                    <div key={c.name} className="row gap6" style={{ padding: '3px 6px', minWidth: 0 }}>
                      <Icon name={c.key === 'PK' ? 'key' : c.key === 'FK' ? 'link' : 'hash'} size={10} style={{ color: c.key ? keyTone[c.key] : 'var(--text-disabled)', flex: 'none' }} />
                      <span className="ell mono" style={{ fontSize: 11, color: 'var(--text-tertiary)' }}>{c.name}</span>
                      <span className="mono" style={{ marginLeft: 'auto', fontSize: 9.5, color: 'var(--text-disabled)', flex: 'none' }}>{c.type.replace(/\(.*\)/, '')}</span>
                    </div>
                  ))}
                </div>
              )}
            </div>
          )
        })}
        {canViews && <>
        <MetadataNodeActions ownerKey={JSON.stringify([ownerKey,ns.name,'views'])} items={folderItems('views')} title={t('workbench.schemaMenu')} className="row" triggerTestId={'folder-menu:views:'+ns.name}><TreeNode icon="eye" label={t('workbench.views')} count={ns.views.length} open={open.views} onToggle={() => setOpen(o => ({ ...o, views: !o.views }))} depth={1} /></MetadataNodeActions>
        {open.views && ns.views.map(v => {
          const isActive = active != null && active.schema === ns.name && active.table === v.name
          return (
            <MetadataNodeActions key={v.name} ownerKey={ownerKey+JSON.stringify([ns.name,'VIEW',v.name])} items={leafMenuItems('VIEW',v.name)} title={t('workbench.schemaMenu')} triggerTestId={'leaf-admin-btn:VIEW:'+v.name} className="row treeleaf treerow" style={{ position: 'relative', alignItems: 'center', gap: 2, paddingRight: 6, borderRadius: 8, background: isActive ? 'var(--accent-soft)' : 'transparent' }}>
              <button onDoubleClick={()=>onPinObject?.(ns.name,v.name,'view')} onClick={() => onPickObject?.(ns.name, v.name, 'view')} style={{ flex: 1, display: 'flex', alignItems: 'center', gap: 7, padding: '5px 8px 5px 40px', minWidth: 0, color: isActive ? 'var(--accent-primary)' : 'var(--text-tertiary)' }}>
                <Icon name="eye" size={12} style={{ color: 'var(--signal-violet)', flex: 'none' }} /><span className="ell mono" style={{ fontSize: 12 }}>{v.name}</span>
              </button>
              {leafActions(v.name)}
            </MetadataNodeActions>
          )
        })}
        </>}
        {canFunctions && <>
        <MetadataNodeActions ownerKey={JSON.stringify([ownerKey,ns.name,'functions'])} items={folderItems('functions')} title={t('workbench.schemaMenu')} className="row" triggerTestId={'folder-menu:functions:'+ns.name}><TreeNode icon="function-square" label={t('workbench.functions')} count={ns.functions.length} open={open.fns} onToggle={() => setOpen(o => ({ ...o, fns: !o.fns }))} depth={1} /></MetadataNodeActions>
        {open.fns && ns.functions.map(f => (
          <MetadataNodeActions key={f.name} ownerKey={ownerKey+JSON.stringify([ns.name,'FUNCTION',f.name])} items={leafMenuItems('FUNCTION',f.name)} title={t('workbench.schemaMenu')} triggerTestId={'leaf-admin-btn:FUNCTION:'+f.name} className="row treeleaf treerow" style={{ position: 'relative', alignItems: 'center', gap: 2, paddingRight: 6, borderRadius: 8, background: 'transparent' }}>
            <button onDoubleClick={()=>onPinObject?.(ns.name,f.name,'function')} onClick={() => onPickObject?.(ns.name, f.name, 'function')} style={{ flex: 1, display: 'flex', alignItems: 'center', gap: 7, padding: '5px 8px 5px 40px', minWidth: 0, color: 'var(--text-tertiary)' }}>
              <Icon name="function-square" size={12} style={{ color: 'var(--signal-green)', flex: 'none' }} /><span className="ell mono" style={{ fontSize: 12 }}>{f.name}()</span>
            </button>
            {leafActions(f.name)}
          </MetadataNodeActions>
        ))}
        </>}
        {/* WU-09: Dynamic extended object folders gated by Capabilities / loaded objects */}
        {(canMaterializedViews || matviews.length > 0) && <>
          <TreeNode icon="layers" label={t('workbench.materializedViews')} count={matviews.length} open={open.matviews} onToggle={() => setOpen(o => ({ ...o, matviews: !o.matviews }))} depth={1} testId={'ext-folder:matviews:'+ns.name} />
          {open.matviews && matviews.map(mv => (
            <MetadataNodeActions key={mv.name} ownerKey={ownerKey+JSON.stringify([ns.name,'MATERIALIZED_VIEW',mv.name])} items={leafMenuItems('MATERIALIZED_VIEW',mv.name)} title={t('workbench.schemaMenu')} triggerTestId={'leaf-admin-btn:MATERIALIZED_VIEW:'+mv.name} className="row treeleaf treerow" style={{ position: 'relative', alignItems: 'center', gap: 2, paddingRight: 6, borderRadius: 8 }}>
              <button onDoubleClick={()=>onPin?.(ns.name,mv.name)} onClick={() => onPick(ns.name, mv.name)} style={{ flex: 1, display: 'flex', alignItems: 'center', gap: 7, padding: '5px 8px 5px 40px', minWidth: 0, color: 'var(--text-tertiary)' }}>
                <Icon name="layers" size={12} style={{ color: 'var(--signal-violet)', flex: 'none' }} />
                <span className="ell mono" style={{ fontSize: 12 }}>{mv.name}</span>
              </button>
              {leafActions(mv.name)}
            </MetadataNodeActions>
          ))}
        </>}
        {(canSequences || sequences.length > 0) && <>
          <TreeNode icon="hash" label={t('workbench.sequences')} count={sequences.length} open={open.sequences} onToggle={() => setOpen(o => ({ ...o, sequences: !o.sequences }))} depth={1} testId={'ext-folder:sequences:'+ns.name} />
          {open.sequences && sequences.map(seq => (
            <MetadataNodeActions key={seq.name} ownerKey={ownerKey+JSON.stringify([ns.name,'SEQUENCE',seq.name])} items={leafMenuItems('SEQUENCE',seq.name)} title={t('workbench.schemaMenu')} triggerTestId={'leaf-admin-btn:SEQUENCE:'+seq.name} className="row treeleaf treerow" style={{ position: 'relative', alignItems: 'center', gap: 2, paddingRight: 6, borderRadius: 8 }}>
              <div style={{ flex: 1, display: 'flex', alignItems: 'center', gap: 7, padding: '5px 8px 5px 40px', minWidth: 0, color: 'var(--text-tertiary)' }} title={seq.detail ?? seq.name}>
                <Icon name="hash" size={12} style={{ color: 'var(--signal-amber)', flex: 'none' }} />
                <span className="ell mono" style={{ fontSize: 12 }}>{seq.name}</span>
              </div>
              {leafActions(seq.name)}
            </MetadataNodeActions>
          ))}
        </>}
        {([
          ['types', 'sliders', t('workbench.customTypes'), customTypes, 'var(--signal-blue)'],
          ['events', 'activity', t('workbench.events'), events, 'var(--signal-amber)'],
          ['extensions', 'box', t('workbench.extensions'), extensions, 'var(--signal-green)'],
          ['rules', 'shield', t('workbench.rules'), rules, 'var(--signal-violet)'],
          ['synonyms', 'link', t('workbench.synonyms'), synonyms, 'var(--text-tertiary)'],
        ] as const).map(([key, icon, label, items, tone]) => items.length > 0 ? (
          <div key={key}>
            <TreeNode icon={icon} label={label} count={items.length} open={open[key]} onToggle={() => setOpen(o => ({ ...o, [key]: !o[key] }))} depth={1} testId={`ext-folder:${key}:${ns.name}`} />
            {open[key] && items.map(it => (
              <div key={it.name} className="row treeleaf treerow" style={{ position: 'relative', alignItems: 'center', gap: 2, paddingRight: 6, borderRadius: 8 }}>
                <div style={{ flex: 1, display: 'flex', alignItems: 'center', gap: 7, padding: '5px 8px 5px 40px', minWidth: 0, color: 'var(--text-tertiary)' }} title={it.detail ?? it.comment ?? it.name}>
                  <Icon name={icon} size={12} style={{ color: tone, flex: 'none' }} />
                  <span className="ell mono" style={{ fontSize: 12 }}>{it.name}</span>
                </div>
                {leafActions(it.name)}
              </div>
            ))}
          </div>
        ) : null)}
      </>}
    </>
  )
}

interface TreeNodeProps {
  icon: string
  iconColor?: string
  label: string
  count: number | string
  open: boolean
  onToggle: () => void
  depth: number
  testId?: string
}

function TreeNode({ icon, iconColor, label, count, open, onToggle, depth, testId }: TreeNodeProps) {
  return (
    <button onClick={onToggle} data-testid={testId} className="treeleaf" style={{ width: '100%', display: 'flex', alignItems: 'center', gap: 6, padding: '6px 8px', paddingLeft: 6 + depth * 16, borderRadius: 8, color: 'var(--text-secondary)' }}>
      <Icon name="chevron-right" size={11} style={{ transition: 'transform .15s', transform: open ? 'rotate(90deg)' : 'none', color: 'var(--text-faint)', flex: 'none' }} />
      <Icon name={icon} size={13} style={{ color: iconColor || 'var(--text-tertiary)', flex: 'none' }} />
      <span style={{ fontSize: 12.5, fontWeight: 600 }}>{label}</span>
      <span className="mono" style={{ marginLeft: 'auto', fontSize: 9.5, color: 'var(--text-faint)' }}>{count}</span>
    </button>
  )
}
