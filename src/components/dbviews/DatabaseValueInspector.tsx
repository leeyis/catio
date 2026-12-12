import { useEffect, useMemo, useRef, useState } from 'react'
import { useTranslation } from 'react-i18next'
import { Icon } from '../Icon'
import { copyTextToClipboard } from '../../services/clipboard'
import { downloadLargeValue, readLargeValueChunk, dbErrMsg } from '../../services/db'
import { isTauri } from '../../services/transport'
import type { LargeValueRef } from '../../services/types'
import { base64ToBytes, formatByteSize, formatHexDump } from './binaryValue'
import { rawValueText, formatJsonValue } from './valueInspector'
import { DataGridHexViewer } from './DataGridHexViewer'
import { DataGridJsonDiff, tryParseStructuredJson, type JsonCompareOption } from './DataGridJsonDiff'

const LARGE_VALUE_CHUNK_SIZE = 64 * 1024

export interface InspectedDatabaseValue {
  label: string
  value: unknown
  type: string
  binary: boolean
  binaryKnown: boolean
  connId?: string
  largeValue?: LargeValueRef
  compareOptions?: JsonCompareOption[]
}

function mergeByteChunks(chunks: Uint8Array[]): Uint8Array {
  const total = chunks.reduce((sum, c) => sum + c.length, 0)
  const out = new Uint8Array(total)
  let offset = 0
  for (const chunk of chunks) {
    out.set(chunk, offset)
    offset += chunk.length
  }
  return out
}

function defaultDownloadFilename(label: string, mimeHint: string): string {
  const safeBase = label.replace(/[^a-zA-Z0-9_-]+/g, '_') || 'value'
  const mime = mimeHint.split(';')[0].trim()
  const extMap: Record<string, string> = {
    'image/png': 'png',
    'image/jpeg': 'jpg',
    'image/gif': 'gif',
    'image/webp': 'webp',
    'application/pdf': 'pdf',
    'application/zip': 'zip',
    'application/gzip': 'gz',
    'application/json': 'json',
    'application/xml': 'xml',
    'text/plain': 'txt',
  }
  return `${safeBase}.${extMap[mime] ?? 'bin'}`
}

type InspectViewMode = 'raw' | 'formatted' | 'hex' | 'json-diff'

export function DatabaseValueInspector({
  cell,
  onClose,
  embedded = false,
}: {
  cell: InspectedDatabaseValue
  onClose: () => void
  embedded?: boolean
}) {
  const { t } = useTranslation()
  const root = useRef<HTMLElement>(null)
  const [viewMode, setViewMode] = useState<InspectViewMode>('raw')
  const [copied, setCopied] = useState(false)
  const [error, setError] = useState(false)

  // Streaming large-value chunk state
  const [chunks, setChunks] = useState<Uint8Array[]>([])
  const [loadedBytes, setLoadedBytes] = useState(0)
  const [totalBytes, setTotalBytes] = useState(cell.largeValue?.byteLength ?? 0)
  const [hasMore, setHasMore] = useState(false)
  const [loadingChunk, setLoadingChunk] = useState(false)
  const [chunkErr, setChunkErr] = useState<string | null>(null)
  const [downloading, setDownloading] = useState(false)
  const [downloadNote, setDownloadNote] = useState<string | null>(null)

  const lv = cell.largeValue
  const lvConnId = cell.connId

  useEffect(() => {
    if (embedded) return
    const before = document.activeElement as HTMLElement | null
    root.current?.querySelector<HTMLButtonElement>('button')?.focus()
    return () => {
      if (before?.isConnected) before.focus()
    }
  }, [embedded])

  useEffect(() => {
    setViewMode('raw')
    setCopied(false)
    setError(false)
    setChunks([])
    setLoadedBytes(0)
    setTotalBytes(cell.largeValue?.byteLength ?? 0)
    setHasMore(false)
    setChunkErr(null)
    setDownloading(false)
    setDownloadNote(null)

    if (!cell.largeValue || !cell.connId) return
    let cancelled = false
    setLoadingChunk(true)
    readLargeValueChunk(cell.connId, cell.largeValue.handleId, 0, LARGE_VALUE_CHUNK_SIZE)
      .then((res) => {
        if (cancelled) return
        const bytes = base64ToBytes(res.dataBase64)
        setChunks([bytes])
        setLoadedBytes(res.offset + res.length)
        setTotalBytes(res.totalBytes)
        setHasMore(res.hasMore)
      })
      .catch((err) => {
        if (!cancelled) setChunkErr(dbErrMsg(err))
      })
      .finally(() => {
        if (!cancelled) setLoadingChunk(false)
      })
    return () => {
      cancelled = true
    }
  }, [cell])

  async function loadNextChunk() {
    if (!lv || !lvConnId || loadingChunk || !hasMore) return
    setLoadingChunk(true)
    setChunkErr(null)
    try {
      const res = await readLargeValueChunk(lvConnId, lv.handleId, loadedBytes, LARGE_VALUE_CHUNK_SIZE)
      const bytes = base64ToBytes(res.dataBase64)
      setChunks(prev => [...prev, bytes])
      setLoadedBytes(res.offset + res.length)
      setTotalBytes(res.totalBytes)
      setHasMore(res.hasMore)
    } catch (err) {
      setChunkErr(dbErrMsg(err))
    } finally {
      setLoadingChunk(false)
    }
  }

  async function handleDownload() {
    if (!lv || !lvConnId || downloading) return
    setDownloading(true)
    setChunkErr(null)
    setDownloadNote(null)
    try {
      if (isTauri()) {
        const { save } = await import('@tauri-apps/plugin-dialog')
        const dest = await save({
          defaultPath: defaultDownloadFilename(cell.label, lv.mimeHint),
        })
        if (!dest) return
        const res = await downloadLargeValue(lvConnId, lv.handleId, dest)
        setDownloadNote(t('dbviews.largeValueDownloaded', { size: formatByteSize(res.byteLength) }))
      } else {
        // Web server mode: NEVER pass a filesystem path; server returns a one-time downloadToken URL.
        const res = await downloadLargeValue(lvConnId, lv.handleId)
        const url = res.downloadUrl ?? (res.downloadToken ? `/api/db/large-value/${res.downloadToken}` : null)
        if (url) {
          const a = document.createElement('a')
          a.href = url
          a.download = defaultDownloadFilename(cell.label, res.mimeHint || lv.mimeHint)
          a.click()
        }
        setDownloadNote(t('dbviews.largeValueDownloadStarted', { size: formatByteSize(res.byteLength) }))
      }
    } catch (err) {
      setChunkErr(dbErrMsg(err))
    } finally {
      setDownloading(false)
    }
  }

  const mergedBytes = useMemo(() => (chunks.length > 0 ? mergeByteChunks(chunks) : null), [chunks])

  const streamedRaw = useMemo(() => {
    if (!lv) return null
    if (!mergedBytes) return rawValueText(cell.value)
    if (lv.isBinary) {
      return formatHexDump(mergedBytes, 0)
    }
    return new TextDecoder('utf-8', { fatal: false }).decode(mergedBytes)
  }, [lv, mergedBytes, cell.value])

  const raw = useMemo(() => (streamedRaw !== null ? streamedRaw : rawValueText(cell.value)), [streamedRaw, cell.value])
  const isBinary = lv ? lv.isBinary : cell.binary
  const formatted = useMemo(() => (!isBinary && cell.value != null ? formatJsonValue(raw) : null), [raw, isBinary, cell.value])
  const hasJsonObject = useMemo(() => !isBinary && tryParseStructuredJson(raw) !== undefined, [raw, isBinary])

  const length = lv
    ? lv.byteLength
    : cell.value == null
      ? null
      : cell.binary && /^0x(?:[0-9a-f]{2})*$/i.test(raw)
        ? (raw.length - 2) / 2
        : raw.length

  const body = (
    <>
      {!embedded && (
        <div className="row gap8" style={{ padding: '12px 14px', borderBottom: '1px solid var(--border-hairline)' }}>
          <Icon name="panel-right" size={16} />
          <strong className="ell" style={{ fontSize: 13 }}>{t('dbviews.cellContent')}</strong>
          <button className="icon-btn bare" aria-label={t('shell.close')} onClick={onClose} style={{ marginLeft: 'auto' }}>
            <Icon name="x" size={15} />
          </button>
        </div>
      )}
      <div className="col" style={{ padding: '10px 12px', gap: 5, fontSize: 12 }}>
        <strong className="mono" style={{ overflowWrap: 'anywhere' }}>{cell.label}</strong>
        <span>{t('dbviews.valueType')}: <span className="mono">{cell.type || '—'}</span></span>
        <div className="row gap6" style={{ flexWrap: 'wrap' }}>
          <span className="chip" style={{ alignSelf: 'flex-start' }}>
            {t(
              cell.value == null
                ? 'dbviews.valueNull'
                : !cell.binaryKnown && !lv
                  ? 'dbviews.valueUnknown'
                  : isBinary
                    ? 'dbviews.valueBinary'
                    : 'dbviews.valueText',
            )}
          </span>
          {lv && <span className="chip mono">{lv.mimeHint}</span>}
        </div>
        <span>
          {t('dbviews.valueLength')}: {length?.toLocaleString() ?? '—'}
          {isBinary || lv ? ' B' : ''}
          {lv && ` (${formatByteSize(lv.byteLength)})`}
        </span>
        {lv && (
          <span className="mono" style={{ fontSize: 11, color: 'var(--text-tertiary)' }} data-testid="large-value-progress">
            {t('dbviews.largeValueLoaded', {
              loaded: formatByteSize(loadedBytes),
              total: formatByteSize(totalBytes),
            })}
          </span>
        )}
      </div>
      <div className="row gap6" style={{ padding: '0 12px 10px', flexWrap: 'wrap' }}>
        <button type="button" className="btn btn-secondary sm" aria-pressed={viewMode === 'raw'} onClick={() => setViewMode('raw')}>
          {t('dbviews.valueRaw')}
        </button>
        {formatted !== null && (
          <button type="button" className="btn btn-secondary sm" aria-pressed={viewMode === 'formatted'} onClick={() => setViewMode('formatted')}>
            {t('dbviews.valueFormatted')}
          </button>
        )}
        <button type="button" className="btn btn-secondary sm" data-testid="value-mode-hex" aria-pressed={viewMode === 'hex'} onClick={() => setViewMode('hex')}>
          Hex
        </button>
        {hasJsonObject && (
          <button type="button" className="btn btn-secondary sm" data-testid="value-mode-json-diff" aria-pressed={viewMode === 'json-diff'} onClick={() => setViewMode('json-diff')}>
            JSON Diff
          </button>
        )}
        <button
          type="button"
          className="btn btn-ghost sm"
          onClick={() => {
            void copyTextToClipboard(viewMode === 'formatted' ? formatted ?? raw : raw).then((ok) => {
              setCopied(ok)
              setError(!ok)
            })
          }}
        >
          <Icon name={copied ? 'check' : 'copy'} size={13} />
          {t(copied ? 'dbviews.copied' : 'dbviews.copySel')}
        </button>
        {lv && lvConnId && hasMore && (
          <button
            type="button"
            className="btn btn-secondary sm"
            data-testid="large-value-load-more"
            disabled={loadingChunk}
            onClick={loadNextChunk}
          >
            <Icon name="chevron-down" size={13} />
            {loadingChunk ? t('dbviews.largeValueLoading') : t('dbviews.largeValueLoadMore')}
          </button>
        )}
        {lv && lvConnId && (
          <button
            type="button"
            className="btn btn-secondary sm"
            data-testid="large-value-download"
            disabled={downloading}
            onClick={handleDownload}
          >
            <Icon name="download" size={13} />
            {t('dbviews.largeValueDownload')}
          </button>
        )}
      </div>
      {error && (
        <div role="alert" style={{ padding: '4px 12px', color: 'var(--danger-fg)', fontSize: 12 }}>
          {t('dbviews.copyFailed')}
        </div>
      )}
      {chunkErr && (
        <div role="alert" style={{ padding: '4px 12px', color: 'var(--danger-fg)', fontSize: 12 }}>
          {chunkErr}
        </div>
      )}
      {downloadNote && (
        <div style={{ padding: '4px 12px', color: 'var(--text-secondary)', fontSize: 11.5 }}>
          {downloadNote}
        </div>
      )}
      {viewMode === 'hex' ? (
        <div className="grow scrollon" style={{ padding: '0 12px 12px', minHeight: 0, overflow: 'auto' }}>
          <DataGridHexViewer
            bytes={mergedBytes}
            rawValue={cell.value}
            isBinary={isBinary}
            totalBytes={lv ? lv.byteLength : undefined}
          />
        </div>
      ) : viewMode === 'json-diff' ? (
        <div className="grow scrollon" style={{ padding: '0 12px 12px', minHeight: 0, overflow: 'auto' }}>
          <DataGridJsonDiff
            value={raw}
            compareOptions={cell.compareOptions ?? []}
          />
        </div>
      ) : (
        <pre
          className="mono grow scrollon"
          data-testid="db-value-content"
          style={{
            margin: 0,
            padding: 12,
            fontSize: 12,
            lineHeight: 1.6,
            overflow: 'auto',
            whiteSpace: isBinary && lv ? 'pre' : 'pre-wrap',
            overflowWrap: isBinary && lv ? 'normal' : 'anywhere',
            color: 'var(--text-primary)',
            background: 'var(--surface-subtle)',
          }}
        >
          {viewMode === 'formatted' ? formatted : raw}
        </pre>
      )}
    </>
  )

  if (embedded) {
    return (
      <div className="col grow" data-testid="dg-inspect-embedded" style={{ minHeight: 0, overflow: 'hidden' }}>
        {body}
      </div>
    )
  }

  return (
    <aside
      ref={root}
      role="complementary"
      aria-label={t('dbviews.cellContent')}
      className="col"
      onKeyDown={(event) => {
        event.stopPropagation()
        if (event.key === 'Escape') {
          event.preventDefault()
          event.stopPropagation()
          onClose()
        }
      }}
      style={{
        position: 'absolute',
        right: 0,
        top: 0,
        bottom: 0,
        zIndex: 65,
        width: 420,
        maxWidth: '95%',
        background: 'var(--surface-card)',
        borderLeft: '1px solid var(--border-hairline-alt)',
        boxShadow: 'var(--shadow-dropdown)',
        minHeight: 0,
      }}
    >
      {body}
    </aside>
  )
}
