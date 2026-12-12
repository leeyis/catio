import { useEffect, useState } from 'react'
import { useTranslation } from 'react-i18next'
import { Icon } from '../Icon'
import {
  clearRecentFinishedJobs,
  refreshDataJobHistory,
  requestCancelDataJob,
  useDataJobs,
  type DataJobItem,
} from '../../state/dataJobs'
import type { TaskHistoryEntry } from '../../services/db'

export interface DataJobsPopoverProps {
  anchorRect?: { top: number; bottom: number; right: number } | null
  onClose: () => void
}

function formatBytes(bytes?: number | null): string {
  if (bytes == null || !Number.isFinite(bytes)) return ''
  if (bytes < 1024) return `${bytes} B`
  if (bytes < 1024 * 1024) return `${(bytes / 1024).toFixed(1)} KB`
  return `${(bytes / (1024 * 1024)).toFixed(2)} MB`
}

function shortOpId(id: string): string {
  return id.length > 14 ? `${id.slice(0, 12)}…` : id
}

function triggerUrlDownload(url: string, fileName?: string | null) {
  const link = document.createElement('a')
  link.href = url
  if (fileName) link.download = fileName
  link.rel = 'noopener'
  document.body.appendChild(link)
  link.click()
  link.remove()
}

export function DataJobsPopover({ anchorRect, onClose }: DataJobsPopoverProps) {
  const { t } = useTranslation()
  const { jobs, history, historyLoading, historyError, cancellingIds } = useDataJobs()
  const [tab, setTab] = useState<'current' | 'history'>('current')

  useEffect(() => {
    void refreshDataJobHistory(50)
  }, [])

  useEffect(() => {
    const onKey = (e: KeyboardEvent) => {
      if (e.key === 'Escape') onClose()
    }
    window.addEventListener('keydown', onKey)
    return () => window.removeEventListener('keydown', onKey)
  }, [onClose])

  const hasRunning = jobs.some(j => j.status === 'running')
  const hasFinished = jobs.some(j => j.status !== 'running')

  const kindLabel = (kind: DataJobItem['kind']): string => {
    switch (kind) {
      case 'export': return t('jobs.kindExport')
      case 'import': return t('jobs.kindImport')
      case 'sql_file': return t('jobs.kindSqlFile')
      case 'compare': return t('jobs.kindCompare')
      case 'transfer': return t('jobs.kindTransfer')
      default: return kind
    }
  }

  const phaseLabel = (phase?: string | null): string => {
    switch (phase) {
      case 'preparing': return t('jobs.phasePreparing')
      case 'snapshot': return t('jobs.phaseSnapshot')
      case 'counting': return t('jobs.phaseCounting')
      case 'writing': return t('jobs.phaseWriting')
      case 'finalizing': return t('jobs.phaseFinalizing')
      default: return phase ?? ''
    }
  }

  const statusLabel = (status: DataJobItem['status']): string => {
    switch (status) {
      case 'running': return t('jobs.statusRunning')
      case 'done': return t('jobs.statusDone')
      case 'cancelled': return t('jobs.statusCancelled')
      case 'failed': return t('jobs.statusFailed')
    }
  }

  const top = anchorRect ? Math.min(anchorRect.bottom + 6, Math.max(12, window.innerHeight - 160)) : 52
  const right = anchorRect ? Math.max(12, window.innerWidth - anchorRect.right) : 12

  const renderCard = (
    item: {
      operationId: string
      kind: DataJobItem['kind']
      status: DataJobItem['status']
      title: string
      phase?: string | null
      processedRows: number
      totalRows?: number | null
      bytesWritten?: number | null
      fileName?: string | null
      error?: string | null
      downloadUrl?: string | null
    },
    allowCancel: boolean,
  ) => {
    const isRunning = item.status === 'running'
    const isCancelling = Boolean(cancellingIds[item.operationId])
    const hasTotal = typeof item.totalRows === 'number' && item.totalRows > 0
    const pct = hasTotal
      ? Math.min(100, Math.round((item.processedRows / item.totalRows!) * 100))
      : null
    const rowDetail = hasTotal
      ? t('jobs.rowsProgress', {
          processed: item.processedRows.toLocaleString(),
          total: item.totalRows!.toLocaleString(),
        })
      : t('jobs.rowsProcessed', { processed: item.processedRows.toLocaleString() })
    const ph = phaseLabel(item.phase)
    const sizeText = formatBytes(item.bytesWritten)
    const detailLine = [ph, rowDetail, sizeText].filter(Boolean).join(' · ')

    return (
      <div
        key={item.operationId}
        data-testid={`job-card-${item.operationId}`}
        data-status={item.status}
        style={{
          padding: '9px 10px',
          borderRadius: 8,
          border: '1px solid var(--border-hairline)',
          background: isRunning ? 'var(--surface-subtle)' : 'transparent',
          display: 'flex',
          flexDirection: 'column',
          gap: 6,
        }}
      >
        <div className="row" style={{ justifyContent: 'space-between', alignItems: 'center', gap: 8 }}>
          <div className="row gap6" style={{ minWidth: 0, flex: 1 }}>
            <span
              className="mono"
              style={{
                fontSize: 10.5,
                padding: '1px 5px',
                borderRadius: 4,
                border: '1px solid var(--border-hairline)',
                background: 'var(--surface-sunken)',
                color: 'var(--text-secondary)',
                flex: 'none',
              }}
            >
              {kindLabel(item.kind)}
            </span>
            <span
              className="ell"
              title={item.title}
              style={{
                fontSize: 12,
                fontWeight: isRunning ? 600 : 500,
                color: 'var(--text-primary)',
              }}
            >
              {item.title}
            </span>
          </div>
          {isRunning && allowCancel ? (
            <button
              type="button"
              data-testid={`job-cancel-${item.operationId}`}
              className="btn sm btn-secondary"
              disabled={isCancelling}
              onClick={() => { void requestCancelDataJob(item.operationId) }}
              style={{ height: 22, padding: '0 8px', fontSize: 11, flex: 'none' }}
            >
              {isCancelling ? t('jobs.cancelling') : t('jobs.cancel')}
            </button>
          ) : (
            <span
              data-testid={`job-status-${item.operationId}`}
              className="mono"
              style={{
                fontSize: 11,
                padding: '1px 6px',
                borderRadius: 4,
                border: '1px solid var(--border-hairline)',
                background: item.status === 'failed' ? 'var(--danger-soft)' : 'var(--surface-sunken)',
                color: item.status === 'failed' ? 'var(--danger-fg)' : 'var(--text-secondary)',
                flex: 'none',
              }}
            >
              {statusLabel(item.status)}
            </span>
          )}
        </div>

        {isRunning && (
          <div className="prog-track" role="progressbar" aria-valuenow={pct ?? undefined} aria-valuemin={0} aria-valuemax={100}>
            <div
              className={`prog-fill${pct === null ? ' indeterminate' : ''}`}
              style={pct !== null ? { width: `${pct}%` } : undefined}
            />
          </div>
        )}

        <div
          className="row mono"
          style={{
            justifyContent: 'space-between',
            alignItems: 'center',
            gap: 8,
            fontSize: 11,
            color: 'var(--text-secondary)',
          }}
        >
          <span className="ell" title={detailLine}>{detailLine}</span>
          <span title={item.operationId} style={{ color: 'var(--text-tertiary)', flex: 'none' }}>
            {shortOpId(item.operationId)}
          </span>
        </div>

        {item.status === 'done' && item.downloadUrl && (
          <div className="row" style={{ justifyContent: 'flex-end' }}>
            <button
              type="button"
              data-testid={`job-download-${item.operationId}`}
              className="btn sm btn-secondary"
              onClick={() => triggerUrlDownload(item.downloadUrl!, item.fileName)}
              style={{ height: 22, padding: '0 8px', fontSize: 11, gap: 4 }}
            >
              <Icon name="download" size={11} />
              {t('jobs.download')}
            </button>
          </div>
        )}

        {item.status === 'failed' && item.error && (
          <div
            role="alert"
            style={{
              fontSize: 11,
              color: 'var(--danger-fg)',
              background: 'var(--danger-soft)',
              border: '1px solid var(--danger-border)',
              borderRadius: 6,
              padding: '4px 7px',
              overflowWrap: 'anywhere',
            }}
          >
            {item.error}
          </div>
        )}
      </div>
    )
  }

  return (
    <div
      id="pop-jobs"
      data-testid="data-jobs-popover"
      role="dialog"
      aria-label={t('jobs.title')}
      className="data-jobs-popover pop-in"
      style={{ top, right }}
      onClick={e => e.stopPropagation()}
      onMouseDown={e => e.stopPropagation()}
    >
      <div
        className="row"
        style={{
          justifyContent: 'space-between',
          alignItems: 'center',
          padding: '10px 12px',
          borderBottom: '1px solid var(--border-hairline)',
          gap: 8,
        }}
      >
        <strong style={{ fontSize: 12.5, color: 'var(--text-primary)' }}>{t('jobs.title')}</strong>
        <div className="row gap4" style={{ alignItems: 'center' }}>
          {tab === 'current' && hasFinished && !hasRunning && (
            <button
              type="button"
              data-testid="jobs-clear-recent"
              className="btn sm btn-ghost"
              style={{ height: 22, padding: '0 6px', fontSize: 11 }}
              onClick={() => {
                clearRecentFinishedJobs()
                onClose()
              }}
            >
              {t('jobs.clearRecent')}
            </button>
          )}
          <button
            type="button"
            className="icon-btn"
            aria-label={t('dbviews.close')}
            style={{ width: 22, height: 22 }}
            onClick={onClose}
          >
            <Icon name="x" size={12} />
          </button>
        </div>
      </div>

      <div
        className="row gap4"
        style={{
          padding: '6px 10px',
          borderBottom: '1px solid var(--border-hairline)',
          background: 'var(--surface-subtle)',
        }}
      >
        <button
          type="button"
          data-testid="jobs-tab-current"
          className={`btn sm ${tab === 'current' ? 'btn-secondary' : 'btn-ghost'}`}
          style={{ height: 24, fontSize: 11.5 }}
          onClick={() => setTab('current')}
        >
          {t('jobs.tabCurrent')} ({jobs.length})
        </button>
        <button
          type="button"
          data-testid="jobs-tab-history"
          className={`btn sm ${tab === 'history' ? 'btn-secondary' : 'btn-ghost'}`}
          style={{ height: 24, fontSize: 11.5 }}
          onClick={() => {
            setTab('history')
            void refreshDataJobHistory(50)
          }}
        >
          {t('jobs.tabHistory')} ({history.length})
        </button>
      </div>

      <div
        id="jobs-list-body"
        style={{
          padding: 10,
          display: 'flex',
          flexDirection: 'column',
          gap: 8,
          maxHeight: 340,
          overflowY: 'auto',
        }}
      >
        {tab === 'current' ? (
          jobs.length === 0 ? (
            <p style={{ margin: '12px 0', textAlign: 'center', fontSize: 12, color: 'var(--text-secondary)' }}>
              {t('jobs.empty')}
            </p>
          ) : (
            jobs.map(job => renderCard(job, true))
          )
        ) : historyLoading ? (
          <p style={{ margin: '12px 0', textAlign: 'center', fontSize: 12, color: 'var(--text-secondary)' }}>
            {t('jobs.loadingHistory')}
          </p>
        ) : historyError ? (
          <p role="alert" style={{ margin: '8px 0', fontSize: 11.5, color: 'var(--danger-fg)' }}>
            {historyError}
          </p>
        ) : history.length === 0 ? (
          <p style={{ margin: '12px 0', textAlign: 'center', fontSize: 12, color: 'var(--text-secondary)' }}>
            {t('jobs.emptyHistory')}
          </p>
        ) : (
          history.map((entry: TaskHistoryEntry) =>
            renderCard(
              {
                operationId: entry.operationId,
                kind: entry.kind,
                status: entry.status,
                title: entry.title,
                phase: entry.phase,
                processedRows: entry.processedRows,
                totalRows: entry.totalRows,
                bytesWritten: entry.bytesWritten,
                fileName: entry.fileName,
                error: entry.error,
                downloadUrl: null,
              },
              entry.status === 'running',
            ),
          )
        )}
      </div>
    </div>
  )
}
