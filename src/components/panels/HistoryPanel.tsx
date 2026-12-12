/* ported from ref-ui/_extract/blob9.txt — verbatim per plan T1-T7;
 * upgraded in WU-08 (keeping right PanelShell drawer per §0.2B #2) with status/activity/time
 * filters and read-only-guarded rollback SQL preview & execution via `useWriteGuard()`. */
import React, { useState, useMemo } from 'react'
import { useTranslation } from 'react-i18next'
import { Icon } from '../Icon'
import { IconBtn, ConnGlyph, Btn, Segmented } from '../atoms'
import { useData } from '../../state/DataContext'
import type { Snippet, HistoryItem, Connection } from '../../services/types'
import type { PromptHistoryEntry } from '../../services/automation'
import { runQuery, dbErrMsg } from '../../services/db'
import { useWriteGuard } from '../dbviews/WriteUnlockModal'
import { PanelShell } from './PanelShell'
import { ConfirmModal } from '../modals/ConfirmModal'
import { useCopyFeedback } from '../useCopyFeedback'

export interface HistoryPanelProps {
  onClose: () => void
  onAddSnippet?: (s: Snippet) => void
  /** Live history items from the real store (H4 will use this; H3 passes it in). */
  items?: HistoryItem[]
  /** Called when the user confirms clearing all history. */
  onClear?: () => void
  /** Called when the user clicks the insert button on a history row. */
  onInsert?: (text: string) => void
  /** Whether the focused tab is an active SSH terminal (gates 插入终端). */
  canInsert?: boolean
  /** Whether the focused tab is an active DB workbench (gates 插入编辑器). */
  canInsertEditor?: boolean
  /** Called when the user deletes a single history row. */
  onDelete?: (h: HistoryItem) => void
  /** Kind of the active tab. When set, the panel hides the kind filter tabs and
   *  auto-scopes the list to this kind (shell ↔ host terminal, sql ↔ DB). */
  activeKind?: 'shell' | 'sql'
  /** Engine/dbType of the active DB tab. When set, DB rows are further filtered
   *  to this database type (so a MySQL tab doesn't show MongoDB history). */
  activeEngine?: string
  /** True when no tab is active — the panel shows a "connect first" hint instead. */
  noActiveConnection?: boolean
  /** Delete the given history-entry ids belonging to connections that no longer
   *  exist (legacy rows still showing a raw `conn-N` id). */
  onPruneOrphans?: (ids: string[]) => void
  /** Prompt execution history (scheduled tasks + in-app Agent chats), shown as
   *  a distinct section above the shell/SQL rows. */
  promptItems?: PromptHistoryEntry[]
  /** Active live DB connection metadata for read-only-guarded rollback SQL execution (WU-08). */
  activeConnId?: string | null
  activeConnName?: string
  activeReadOnly?: boolean
  activeIsProduction?: boolean
  activeSavePassword?: boolean
  /** Optional custom rollback executor (tested or wired by parent); always runs inside `useWriteGuard()`. */
  onExecuteRollback?: (sql: string, item: HistoryItem) => Promise<void>
}

interface MenuItemProps {
  active: boolean
  onClick: () => void
  conn?: Connection
  kind?: string
  icon?: string
  label: string
  count: number
}

function MenuItem({ active, onClick, conn, kind, icon, label, count }: MenuItemProps) {
  return (
    <button onClick={onClick} className="row gap8" style={{ width: '100%', padding: '7px 9px', borderRadius: 8, background: active ? 'var(--accent-soft)' : 'transparent', color: active ? 'var(--accent-primary)' : 'var(--text-secondary)' }}
      onMouseEnter={e => { if (!active) (e.currentTarget as HTMLButtonElement).style.background = 'var(--surface-sunken)' }}
      onMouseLeave={e => { if (!active) (e.currentTarget as HTMLButtonElement).style.background = 'transparent' }}>
      {conn ? <ConnGlyph conn={conn} size={20} radius={6} /> : <div className="icon-badge" style={{ width: 20, height: 20, borderRadius: 6, background: 'var(--surface-sunken)', color: 'var(--text-tertiary)' }}><Icon name={icon || (kind === 'sql' ? 'database' : 'terminal')} size={12} /></div>}
      <span className="ell" style={{ fontSize: 12.5, fontWeight: active ? 600 : 500, flex: 1, textAlign: 'left' }}>{label}</span>
      <span className="mono" style={{ fontSize: 10, color: 'var(--text-faint)' }}>{count}</span>
      {active && <Icon name="check" size={14} />}
    </button>
  )
}

interface HistoryRowProps {
  h: HistoryItem
  onSave: (h: HistoryItem) => void
  onInsert?: (text: string) => void
  canInsert?: boolean
  canInsertEditor?: boolean
  onDelete?: (h: HistoryItem) => void
  onRollback?: (h: HistoryItem) => void
}

function HistoryRow({ h, onSave, onInsert, canInsert, canInsertEditor, onDelete, onRollback }: HistoryRowProps) {
  const { t } = useTranslation()
  const [hover, setHover] = useState(false)
  const { copy: copyText, copied, copyError, copying } = useCopyFeedback(h.text)
  const isSql = h.kind === 'sql'
  const hasFailed = (h.exitCode != null && h.exitCode !== 0) || h.success === false
  function copy(e: React.MouseEvent) {
    e.stopPropagation()
    void copyText()
  }
  function run(e: React.MouseEvent) {
    e.stopPropagation()
    window.dispatchEvent(new CustomEvent('catio-run', { detail: { kind: h.kind, text: h.text } }))
  }
  const showInsert = isSql ? !!canInsertEditor : !!canInsert
  function insert(e: React.MouseEvent) {
    e.stopPropagation()
    if (!isSql && onInsert) onInsert(h.text)
    else window.dispatchEvent(new CustomEvent('catio-insert', { detail: { kind: h.kind, text: h.text } }))
  }
  return (
    <div onMouseEnter={() => setHover(true)} onMouseLeave={() => setHover(false)}
      className="col" style={{ padding: '9px 10px', borderRadius: 10, gap: 6, cursor: 'pointer', background: hover ? 'var(--surface-sunken)' : 'transparent' }}>
      <div className="row gap6" style={{ minWidth: 0 }}>
        <Icon name={h.kind === 'sql' ? 'database' : 'terminal'} size={12} style={{ color: h.kind === 'sql' ? 'var(--signal-blue)' : 'var(--signal-amber)', flex: 'none' }} />
        <span style={{ fontSize: 11, color: 'var(--text-tertiary)' }}>{h.target}</span>
        {isSql && h.activityKind && h.activityKind !== 'query' && (
          <span className="mono" style={{ fontSize: 9.5, color: 'var(--text-tertiary)', background: 'var(--surface-sunken)', borderRadius: 4, padding: '1px 5px', flex: 'none' }}>
            {t(`historyExt.kind.${h.activityKind}`)}
          </span>
        )}
        {isSql && h.affectedRows !== undefined && (
          <span className="mono" style={{ fontSize: 9.5, color: 'var(--text-faint)', flex: 'none' }}>
            {t('historyExt.rowsAffected', { count: h.affectedRows })}
          </span>
        )}
        <span className="grow" />
        <span className="mono" style={{ fontSize: 10, color: h.dur === 'live' ? 'var(--signal-green)' : 'var(--text-faint)' }}>{h.dur}</span>
        <span style={{ fontSize: 10.5, color: 'var(--text-disabled)' }}>{h.when}</span>
      </div>
      <div className="row gap6" style={{ minWidth: 0 }}>
        <span className="ell mono" style={{ fontSize: 11.5, color: hasFailed ? 'var(--danger-fg)' : 'var(--text-secondary)', flex: 1 }}>{h.text}</span>
        {h.exitCode != null && h.exitCode !== 0 && (
          <span className="mono" style={{ fontSize: 9.5, color: 'var(--danger-fg)', background: 'color-mix(in srgb, var(--danger-fg) 12%, transparent)', borderRadius: 4, padding: '1px 5px', flex: 'none' }}>
            exit {h.exitCode}
          </span>
        )}
        {isSql && h.success === false && (
          <span className="mono" style={{ fontSize: 9.5, color: 'var(--danger-fg)', background: 'var(--danger-soft)', borderRadius: 4, padding: '1px 5px', flex: 'none' }}>
            {t('historyExt.statusFailed')}
          </span>
        )}
        {isSql && h.rollbackSql && onRollback && (
          <button
            type="button"
            data-testid={`history-rollback-${h.id}`}
            className="btn btn-ghost sm"
            style={{ height: 22, padding: '0 6px', fontSize: 10.5, flex: 'none' }}
            title={t('historyExt.rollbackPreview')}
            onClick={e => {
              e.stopPropagation()
              onRollback(h)
            }}
          >
            <Icon name="rotate-ccw" size={11} />
            {t('historyExt.rollbackBtn')}
          </button>
        )}
        {/* action order (per spec): 复制 / 插入 / 执行(运行) / 保存 / 删除 */}
        <div className="row gap2" style={{ flex: 'none', opacity: hover || copied || copyError || copying ? 1 : 0, transition: 'opacity .12s' }}>
          <button className="icon-btn bare" style={{ width: 22, height: 22, color: copied ? 'var(--signal-green)' : 'var(--text-tertiary)' }} title={copied ? t('panels.copied') : t('panels.copy')} disabled={copying} onClick={copy}>
            <Icon name={copied ? 'check' : 'copy'} size={13} />
          </button>
          {showInsert && (
            <button className="icon-btn bare" style={{ width: 22, height: 22 }} title={isSql ? t('panels.insertEditor') : t('panels.insertTerminal')} onClick={insert}>
              <Icon name={isSql ? 'arrow-right-to-line' : 'terminal'} size={13} />
            </button>
          )}
          <button className="icon-btn bare" style={{ width: 22, height: 22 }} title={isSql ? t('panels.execSql') : t('panels.runItem')} onClick={run}>
            <Icon name="play" size={13} />
          </button>
          <button className="icon-btn bare" style={{ width: 22, height: 22 }} title={isSql ? t('panels.saveToSnippets') : t('panels.saveToCodeLib')} onClick={e => { e.stopPropagation(); onSave && onSave(h) }}>
            <Icon name="snippet" size={13} />
          </button>
          {onDelete && (
            <button className="icon-btn bare" style={{ width: 22, height: 22, color: 'var(--danger-fg)' }} title={t('panels.deleteHistoryItem')} onClick={e => { e.stopPropagation(); onDelete(h) }}>
              <Icon name="trash-2" size={13} />
            </button>
          )}
        </div>
      </div>
      {h.error && (
        <span className="ell mono" title={h.error} style={{ fontSize: 10.5, color: 'var(--danger-fg)' }}>
          {h.error}
        </span>
      )}
      {copyError && <span role="alert" style={{ fontSize: 11, color: 'var(--danger-fg)' }}>{t('panels.copyReceiptFailed')}</span>}
    </div>
  )
}

interface SaveSnippetModalProps {
  row: HistoryItem
  onClose: () => void
  onSave: (s: Omit<Snippet, 'id'>) => void
}

function SaveSnippetModal({ row, onClose, onSave }: SaveSnippetModalProps) {
  const { t } = useTranslation()
  const isSql = row.kind === 'sql'
  const [desc, setDesc] = useState('')
  const [code, setCode] = useState(row.text)
  const field: React.CSSProperties = { height: 36, padding: '0 11px', borderRadius: 9, border: '1px solid var(--border-hairline-alt)', background: 'var(--surface-sunken)', fontSize: 13, color: 'var(--text-primary)', outline: 'none', width: '100%' }
  function save() {
    if (!code.trim()) return
    onSave({ desc: desc.trim(), scope: isSql ? 'SQL' : 'Shell', icon: isSql ? 'database' : 'terminal', code })
  }
  return (
    <div onClick={onClose} style={{ position: 'absolute', inset: 0, zIndex: 70, background: 'var(--backdrop-bg)', backdropFilter: 'blur(3px)', display: 'grid', placeItems: 'center', padding: 16 }}>
      <div onClick={e => e.stopPropagation()} className="pop-in col" style={{ width: '100%', maxWidth: 320, background: 'var(--surface-card)', border: '1px solid var(--border-hairline)', borderRadius: 16, boxShadow: 'var(--shadow-window)', overflow: 'hidden' }}>
        <div className="row" style={{ justifyContent: 'space-between', padding: '14px 16px 10px' }}>
          <div className="row gap8">
            <div className="icon-badge" style={{ width: 28, height: 28, borderRadius: 8, background: 'var(--accent-soft)', color: 'var(--accent-primary)' }}><Icon name="snippet" size={15} /></div>
            <div className="col" style={{ lineHeight: 1.2 }}>
              <span style={{ fontSize: 14, fontWeight: 700 }}>{t('panels.saveToSnippetsTitle')}</span>
              <span style={{ fontSize: 10.5, color: 'var(--text-faint)' }}>{isSql ? 'SQL' : 'Shell'} · {t('panels.saveFromTarget', { target: row.target })}</span>
            </div>
          </div>
          <IconBtn name="x" size={15} variant="bare" onClick={onClose} />
        </div>
        <div className="col gap10" style={{ padding: '4px 16px 8px' }}>
          <label className="col gap5"><span style={{ fontSize: 11.5, fontWeight: 600, color: 'var(--text-tertiary)' }}>{isSql ? t('panels.sqlCodeLabel') : t('panels.shellCommandLabel')}</span>
            <textarea autoFocus value={code} onChange={e => setCode(e.target.value)} rows={3} className="mono" style={{ ...field, height: 'auto', padding: '8px 11px', lineHeight: 1.5, resize: 'none' }} /></label>
          <label className="col gap5"><span style={{ fontSize: 11.5, fontWeight: 600, color: 'var(--text-tertiary)' }}>{t('panels.descLabel')} <span style={{ color: 'var(--text-faint)', fontWeight: 400 }}>({t('panels.descOptional')})</span></span>
            <input value={desc} onChange={e => setDesc(e.target.value)} placeholder={t('panels.descPlaceholder')} style={field}
              onKeyDown={e => { if (e.key === 'Enter') save() }} /></label>
        </div>
        <div className="row gap8" style={{ padding: '10px 16px 14px', justifyContent: 'flex-end' }}>
          <Btn variant="ghost" size="sm" onClick={onClose}>{t('panels.cancel')}</Btn>
          <Btn variant="primary" size="sm" icon="check" onClick={save}>{t('panels.confirm')}</Btn>
        </div>
      </div>
    </div>
  )
}

export function HistoryPanel({
  onClose,
  onAddSnippet,
  items,
  onClear,
  onInsert,
  canInsert,
  canInsertEditor,
  onDelete,
  activeKind,
  activeEngine,
  noActiveConnection,
  onPruneOrphans,
  promptItems,
  activeConnId,
  activeConnName,
  activeReadOnly,
  activeIsProduction,
  activeSavePassword,
  onExecuteRollback,
}: HistoryPanelProps) {
  const { t } = useTranslation()
  const D = useData()
  const guard = useWriteGuard()
  const [kindTab, setKindTab] = useState<'shell' | 'prompt' | 'sql'>(activeKind ?? 'shell')
  const effectiveKind: 'shell' | 'prompt' | 'sql' = activeKind ?? kindTab
  const [q, setQ] = useState('')
  const [target, setTarget] = useState('all')
  const [statusFilter, setStatusFilter] = useState<'all' | 'success' | 'failed'>('all')
  const [activityFilter, setActivityFilter] = useState<'all' | 'query' | 'data_change' | 'schema_change' | 'import' | 'transfer'>('all')
  const [timeFilter, setTimeFilter] = useState<'all' | '1h' | '24h' | '7d'>('all')
  const [menuOpen, setMenuOpen] = useState(false)
  const [saveRow, setSaveRow] = useState<HistoryItem | null>(null)
  const [rollbackRow, setRollbackRow] = useState<HistoryItem | null>(null)
  const [rollbackBusy, setRollbackBusy] = useState(false)
  const [rollbackMsg, setRollbackMsg] = useState<{ kind: 'ok' | 'err'; text: string } | null>(null)
  const [confirmClear, setConfirmClear] = useState(false)
  const [confirmPrune, setConfirmPrune] = useState(false)

  const byName = useMemo(() => Object.fromEntries(D.connections.map(c => [c.name, c])), [D.connections])
  const historyItems = items ?? D.history
  const orphanIds = useMemo(
    () => historyItems.filter(h => h.kind === 'sql' && /^conn-\d+$/.test(h.target)).map(h => h.id),
    [historyItems],
  )
  const scopedItems = useMemo(() => historyItems.filter(h => {
    if (activeKind && h.kind !== activeKind) return false
    if (activeKind === 'sql' && activeEngine && h.engine && h.engine !== activeEngine) return false
    return true
  }), [historyItems, activeKind, activeEngine])

  const targets = useMemo(() => {
    const seen: Array<{ name: string; kind: string }> = []
    scopedItems.forEach(h => { if (!seen.find(t2 => t2.name === h.target)) seen.push({ name: h.target, kind: h.kind }) })
    return seen
  }, [scopedItems])

  const hasSqlRows = effectiveKind === 'sql' || scopedItems.some(h => h.kind === 'sql')
  const rows = scopedItems.filter(h => {
    if (target !== 'all' && h.target !== target) return false
    if (statusFilter !== 'all') {
      const failed = (h.exitCode != null && h.exitCode !== 0) || h.success === false
      if (statusFilter === 'failed' && !failed) return false
      if (statusFilter === 'success' && failed) return false
    }
    if (activityFilter !== 'all' && h.kind === 'sql') {
      const ak = h.activityKind ?? 'query'
      if (ak !== activityFilter) return false
    }
    if (timeFilter !== 'all') {
      const nowSecs = Date.now() / 1000
      const windowSecs = timeFilter === '1h' ? 3600 : timeFilter === '24h' ? 86400 : 86400 * 7
      if (h.ts == null || nowSecs - h.ts > windowSecs) return false
    }
    if (q) {
      const needle = q.toLowerCase()
      const hit =
        h.text.toLowerCase().includes(needle) ||
        h.target.toLowerCase().includes(needle) ||
        (h.error?.toLowerCase().includes(needle) ?? false)
      if (!hit) return false
    }
    return true
  })

  const promptRows = (promptItems ?? []).filter(p =>
    !q || p.text.toLowerCase().includes(q.toLowerCase()) || p.target.toLowerCase().includes(q.toLowerCase()),
  )

  async function executeRollback() {
    if (!rollbackRow?.rollbackSql || rollbackBusy) return
    const sql = rollbackRow.rollbackSql
    const targetConnId = activeConnId ?? rollbackRow.target
    setRollbackBusy(true)
    setRollbackMsg(null)
    try {
      const outcome = await guard.runGuarded(
        {
          connId: targetConnId,
          connName: activeConnName ?? rollbackRow.target,
          actionLabel: t('historyExt.rollbackGuardAction'),
          risk: 'high',
          readOnly: activeReadOnly,
          isProduction: activeIsProduction,
          savePassword: activeSavePassword,
        },
        async () => {
          if (onExecuteRollback) {
            await onExecuteRollback(sql, rollbackRow)
          } else {
            await runQuery(targetConnId, sql)
          }
        },
      )
      if (!outcome.executed) return
      setRollbackRow(null)
      setRollbackMsg({ kind: 'ok', text: t('historyExt.rollbackDone') })
    } catch (e) {
      setRollbackMsg({ kind: 'err', text: dbErrMsg(e) })
    } finally {
      setRollbackBusy(false)
    }
  }

  const selectStyle: React.CSSProperties = {
    height: 26,
    padding: '0 26px 0 8px',
    borderRadius: 7,
    border: '1px solid var(--border-hairline)',
    backgroundColor: 'var(--surface-sunken)',
    color: 'var(--text-secondary)',
    fontSize: 11,
    flex: 1,
    minWidth: 0,
  }

  const emptyList = (
    <div className="col" style={{ alignItems: 'center', justifyContent: 'center', padding: '30px 0', gap: 8, color: 'var(--text-faint)' }}>
      <Icon name="search" size={22} /><span style={{ fontSize: 12.5 }}>{t('panels.noHistory')}</span>
    </div>
  )

  if (noActiveConnection) {
    return (
      <PanelShell icon="history" title={t('panels.historyTitle')} sub={t('panels.historySub')} onClose={onClose}
        actions={<IconBtn name="download" size={15} variant="bare" title={t('panels.export')} />}>
        <div className="grow col" style={{ alignItems: 'center', justifyContent: 'center', padding: '30px 0', gap: 10, color: 'var(--text-faint)' }}>
          <Icon name="history" size={26} />
          <span style={{ fontSize: 12.5 }}>{t('panels.noActiveConnection')}</span>
        </div>
      </PanelShell>
    )
  }

  return (
    <PanelShell icon="history" title={t('panels.historyTitle')} sub={t('panels.historySub')} onClose={onClose}
      actions={<IconBtn name="download" size={15} variant="bare" title={t('panels.export')} />}>
      {/* search + filters */}
      <div style={{ padding: '8px 12px 8px', borderBottom: '1px solid var(--border-hairline)' }}>
        <div style={{ marginBottom: 8 }}>
          <Segmented size="sm" value={effectiveKind} onChange={v => setKindTab(v as 'shell' | 'prompt' | 'sql')}
            options={[{ value: 'shell', label: 'shell' }, { value: 'prompt', label: 'prompt' }, { value: 'sql', label: t('panels.historySql') }]} />
        </div>
        <div className="row gap6" style={{ height: 30, padding: '0 10px', background: 'var(--surface-sunken)', border: '1px solid var(--border-hairline)', borderRadius: 9, marginBottom: 8 }}>
          <Icon name="search" size={13} style={{ color: 'var(--text-faint)' }} />
          <input value={q} onChange={e => setQ(e.target.value)} placeholder={t('panels.historySearch')} style={{ flex: 1, border: 'none', outline: 'none', background: 'transparent', fontSize: 12.5, color: 'var(--text-primary)' }} />
          {q && <button className="icon-btn bare" style={{ width: 20, height: 20 }} onClick={() => setQ('')}><Icon name="x" size={12} /></button>}
        </div>
        {effectiveKind !== 'prompt' && (
          <div className="col gap6">
            <div className="row gap8">
              <div style={{ position: 'relative', flex: 1, minWidth: 0 }}>
                <button onClick={() => setMenuOpen(o => !o)} className="row gap6"
                  style={{ width: '100%', height: 30, padding: '0 8px 0 10px', background: 'var(--surface-sunken)', border: `1px solid ${menuOpen ? 'var(--accent-border)' : 'var(--border-hairline)'}`, borderRadius: 9, color: 'var(--text-secondary)' }}>
                  {target === 'all'
                    ? <><Icon name="filter" size={12} style={{ color: 'var(--text-faint)' }} /><span style={{ fontSize: 12, fontWeight: 500 }}>{t('panels.allConnections')}</span></>
                    : <>{byName[target] ? <ConnGlyph conn={byName[target]} size={16} radius={5} /> : null}<span className="ell" style={{ fontSize: 12, fontWeight: 600, color: 'var(--text-primary)' }}>{target}</span></>}
                  <span className="grow" />
                  <Icon name="chevron-down" size={13} style={{ color: 'var(--text-faint)', transition: 'transform .15s', transform: menuOpen ? 'rotate(180deg)' : 'none' }} />
                </button>
                {menuOpen && (
                  <>
                    <div style={{ position: 'fixed', inset: 0, zIndex: 40 }} onClick={() => setMenuOpen(false)} />
                    <div className="pop-in" style={{ position: 'absolute', top: 34, left: 0, right: 0, zIndex: 50, background: 'var(--surface-elevated)', border: '1px solid var(--border-hairline-alt)', borderRadius: 10, boxShadow: 'var(--shadow-dropdown)', padding: 5, maxHeight: 260, overflowY: 'auto' }}>
                      <MenuItem active={target === 'all'} onClick={() => { setTarget('all'); setMenuOpen(false) }} icon="filter" label={t('panels.allConnections')} count={scopedItems.length} />
                      {targets.map(t2 => {
                        const conn = byName[t2.name]
                        const n = scopedItems.filter(h => h.target === t2.name).length
                        return <MenuItem key={t2.name} active={target === t2.name} onClick={() => { setTarget(t2.name); setMenuOpen(false) }} conn={conn} kind={t2.kind} label={t2.name} count={n} />
                      })}
                    </div>
                  </>
                )}
              </div>
            </div>
            {/* WU-08 enhanced filters: status / activity kind / time window */}
            {hasSqlRows && (
              <div className="row gap6" data-testid="history-ext-filters">
                <select
                  aria-label={t('historyExt.filterStatus')}
                  data-testid="history-filter-status"
                  value={statusFilter}
                  onChange={e => setStatusFilter(e.target.value as typeof statusFilter)}
                  style={selectStyle}
                >
                  <option value="all">{t('historyExt.statusAll')}</option>
                  <option value="success">{t('historyExt.statusSuccess')}</option>
                  <option value="failed">{t('historyExt.statusFailed')}</option>
                </select>
                <select
                  aria-label={t('historyExt.filterKind')}
                  data-testid="history-filter-kind"
                  value={activityFilter}
                  onChange={e => setActivityFilter(e.target.value as typeof activityFilter)}
                  style={selectStyle}
                >
                  <option value="all">{t('historyExt.kindAll')}</option>
                  <option value="query">{t('historyExt.kind.query')}</option>
                  <option value="data_change">{t('historyExt.kind.data_change')}</option>
                  <option value="schema_change">{t('historyExt.kind.schema_change')}</option>
                  <option value="import">{t('historyExt.kind.import')}</option>
                  <option value="transfer">{t('historyExt.kind.transfer')}</option>
                </select>
                <select
                  aria-label={t('historyExt.filterTime')}
                  data-testid="history-filter-time"
                  value={timeFilter}
                  onChange={e => setTimeFilter(e.target.value as typeof timeFilter)}
                  style={selectStyle}
                >
                  <option value="all">{t('historyExt.timeAll')}</option>
                  <option value="1h">{t('historyExt.time1h')}</option>
                  <option value="24h">{t('historyExt.time24h')}</option>
                  <option value="7d">{t('historyExt.time7d')}</option>
                </select>
              </div>
            )}
          </div>
        )}
      </div>

      {rollbackMsg && (
        <div
          role={rollbackMsg.kind === 'err' ? 'alert' : 'status'}
          className="row gap6"
          style={{
            margin: '8px 10px 0',
            padding: '7px 10px',
            borderRadius: 8,
            fontSize: 11.5,
            background: rollbackMsg.kind === 'err' ? 'var(--danger-soft)' : 'var(--surface-subtle)',
            color: rollbackMsg.kind === 'err' ? 'var(--danger-fg)' : 'var(--text-primary)',
            border: '1px solid var(--border-hairline)',
          }}
        >
          <Icon name={rollbackMsg.kind === 'err' ? 'alert-triangle' : 'check'} size={13} />
          <span className="grow">{rollbackMsg.text}</span>
          <button type="button" className="icon-btn bare" style={{ width: 18, height: 18 }} onClick={() => setRollbackMsg(null)}>
            <Icon name="x" size={11} />
          </button>
        </div>
      )}

      {/* list */}
      <div className="grow" style={{ overflowY: 'auto', padding: 10, display: 'flex', flexDirection: 'column', gap: 4 }}>
        {effectiveKind === 'prompt' ? (
          promptRows.length ? promptRows.map(p => (
            <div key={p.id} className="row gap8" style={{ padding: '8px 10px', borderRadius: 8, background: 'var(--surface-card)', border: '1px solid var(--border-hairline)' }}>
              <Icon name={p.source === 'task' ? 'alarm-clock' : 'wand'} size={13} style={{ color: p.source === 'task' ? 'var(--signal-amber)' : 'var(--accent-primary)', flex: 'none' }} />
              <div className="col grow" style={{ minWidth: 0 }}>
                <div className="row gap6" style={{ minWidth: 0 }}>
                  <span className="ell" style={{ fontSize: 12, fontWeight: 600 }}>{p.target}</span>
                  <span className="chip mono">{p.outcome}</span>
                </div>
                <span className="ell" style={{ fontSize: 11, color: 'var(--text-tertiary)' }}>{p.text}</span>
              </div>
            </div>
          )) : emptyList
        ) : (
          rows.length ? rows.map(h => (
            <HistoryRow
              key={h.id}
              h={h}
              onSave={setSaveRow}
              onInsert={onInsert}
              canInsert={canInsert}
              canInsertEditor={canInsertEditor}
              onDelete={onDelete}
              onRollback={h.rollbackSql ? setRollbackRow : undefined}
            />
          )) : emptyList
        )}
      </div>

      {/* footer */}
      {(onClear && historyItems.length > 0) || (onPruneOrphans && orphanIds.length > 0) ? (
        <div className="row gap6" style={{ padding: '8px 12px', borderTop: '1px solid var(--border-hairline)', justifyContent: 'space-between', alignItems: 'center' }}>
          {onPruneOrphans && orphanIds.length > 0 ? (
            <Btn variant="ghost" size="sm" icon="broom" onClick={() => setConfirmPrune(true)}>
              {t('panels.pruneOrphans', { count: orphanIds.length })}
            </Btn>
          ) : <span />}
          {onClear && historyItems.length > 0 && (
            <Btn variant="ghost" size="sm" icon="trash-2" onClick={() => setConfirmClear(true)}>
              {t('panels.clearHistory')}
            </Btn>
          )}
        </div>
      ) : null}

      {saveRow && (
        <SaveSnippetModal
          row={saveRow}
          onClose={() => setSaveRow(null)}
          onSave={s => {
            onAddSnippet?.({ ...s, id: 'sn-' + Date.now() })
            setSaveRow(null)
          }}
        />
      )}

      {rollbackRow && rollbackRow.rollbackSql && (
        <div
          data-modal-backdrop="true"
          data-testid="history-rollback-modal"
          onClick={() => !rollbackBusy && setRollbackRow(null)}
          style={{
            position: 'fixed',
            inset: 0,
            zIndex: 110,
            background: 'var(--backdrop-bg)',
            backdropFilter: 'blur(3px)',
            display: 'grid',
            placeItems: 'center',
            padding: 16,
          }}
        >
          <section
            role="dialog"
            aria-modal="true"
            aria-label={t('historyExt.rollbackPreviewTitle')}
            className="pop-in col"
            onClick={e => e.stopPropagation()}
            style={{
              width: 520,
              maxWidth: '100%',
              background: 'var(--surface-card)',
              border: '1px solid var(--border-hairline)',
              borderRadius: 16,
              boxShadow: 'var(--shadow-window)',
              overflow: 'hidden',
            }}
          >
            <div className="row" style={{ justifyContent: 'space-between', padding: '14px 16px', borderBottom: '1px solid var(--border-hairline)' }}>
              <div className="row gap8">
                <Icon name="rotate-ccw" size={15} style={{ color: 'var(--danger-fg)' }} />
                <span style={{ fontSize: 14, fontWeight: 700 }}>{t('historyExt.rollbackPreviewTitle')}</span>
              </div>
              <IconBtn name="x" size={15} variant="bare" onClick={() => setRollbackRow(null)} />
            </div>
            <div className="col gap8" style={{ padding: '12px 16px' }}>
              <span style={{ fontSize: 12, color: 'var(--text-tertiary)' }}>
                {t('historyExt.rollbackPreviewHint')}
              </span>
              <pre
                className="mono scrollon"
                data-testid="history-rollback-sql"
                style={{
                  margin: 0,
                  padding: '10px 12px',
                  borderRadius: 10,
                  border: '1px solid var(--border-hairline)',
                  background: 'var(--surface-sunken)',
                  color: 'var(--text-primary)',
                  fontSize: 12,
                  lineHeight: 1.55,
                  maxHeight: 220,
                  overflow: 'auto',
                  whiteSpace: 'pre-wrap',
                }}
              >
                {rollbackRow.rollbackSql}
              </pre>
            </div>
            <div className="row gap8" style={{ padding: '10px 16px 14px', justifyContent: 'flex-end', borderTop: '1px solid var(--border-hairline)' }}>
              <Btn variant="ghost" size="sm" onClick={() => setRollbackRow(null)} disabled={rollbackBusy}>
                {t('panels.cancel')}
              </Btn>
              <Btn
                variant="danger"
                size="sm"
                icon="rotate-ccw"
                testId="history-rollback-confirm"
                disabled={rollbackBusy}
                onClick={() => void executeRollback()}
              >
                {t('historyExt.rollbackExecute')}
              </Btn>
            </div>
          </section>
        </div>
      )}

      {confirmClear && (
        <ConfirmModal
          title={t('panels.clearHistoryTitle')}
          message={t('panels.clearHistoryMsg')}
          confirmLabel={t('panels.clearHistory')}
          danger
          onConfirm={() => { onClear?.(); setConfirmClear(false) }}
          onCancel={() => setConfirmClear(false)}
        />
      )}
      {confirmPrune && (
        <ConfirmModal
          title={t('panels.pruneOrphansTitle')}
          message={t('panels.pruneOrphansMsg', { count: orphanIds.length })}
          confirmLabel={t('panels.pruneOrphans', { count: orphanIds.length })}
          danger
          onConfirm={() => { onPruneOrphans?.(orphanIds); setConfirmPrune(false) }}
          onCancel={() => setConfirmPrune(false)}
        />
      )}
    </PanelShell>
  )
}
