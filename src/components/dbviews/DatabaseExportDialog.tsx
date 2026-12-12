import { useEffect, useMemo, useRef, useState } from 'react'
import { useTranslation } from 'react-i18next'
import { Btn } from '../atoms'
import { Icon } from '../Icon'
import { filterTables, toggleSelected, selectAllFiltered, clearFiltered, exportReady } from './databaseExport'
import { dbErrMsg, type StreamingExportFormat } from '../../services/db'
import { useReportDatabaseWork } from '../../state/databaseDraftWork'
import { DatabaseFileFlow } from './DatabaseFileFlow'
import { readDatabaseExportPreferences, saveDatabaseExportPreferences, sortExportTables } from '../../state/databaseExportPreferences'
import { canRevealExport, revealExportedFile } from '../../services/exportReveal'
import { createClientOperationId, requestCancelDataJob, useDataJob } from '../../state/dataJobs'

export type ExportPackagingMode = 'single' | 'zip_by_table' | 'split_50' | 'split_100'

export interface DatabaseExportRequest {
  selectedTables: string[] | undefined
  includeStructure: boolean
  includeData: boolean
  batchSize?: number
  rowLimit?: number
  format?: StreamingExportFormat
  useNativeDdl?: boolean
  includeStorage?: boolean
  consistentSnapshot?: boolean
  zipByTable?: boolean
  splitMaxMb?: number
  bigintAsText?: boolean
  includeColumnComments?: boolean
  encoding?: 'utf-8' | 'utf-8-bom'
  operationId?: string
}

export type DatabaseExportOutcome =
  | {
      kind: 'saved' | 'download'
      name: string
      operationId?: string
      exportedRows?: number
      bytesWritten?: number
      downloadUrl?: string
    }
  | {
      kind: 'cancelled'
      operationId?: string
    }

export interface DatabaseExportDialogProps {
  schema: string
  connectionName?: string
  /** Connection identity isolates a previous target's review and callbacks. */
  connId?: string
  allTables: string[]
  /** Optional subset of tables to preselect (e.g. single table from DataGrid "Advanced export…"). */
  initialSelectedTables?: string[]
  /** Optional initial format (defaults to `'sql'`). */
  initialFormat?: StreamingExportFormat
  tablesState?: 'ready' | 'loading' | 'error'
  tableError?: string
  onReloadTables?: () => void
  onClose: () => void
  onExport: (req: DatabaseExportRequest) => Promise<DatabaseExportOutcome>
  onCancelJob?: (operationId: string) => Promise<unknown>
}

export function DatabaseExportDialog(props: DatabaseExportDialogProps) {
  return <DatabaseExportFlow key={JSON.stringify([props.connId, props.schema])} {...props} />
}

function positiveOption(raw: string, max: number): number | undefined | null {
  if (!raw.trim()) return undefined
  const n = Number(raw)
  return /^\d+$/.test(raw.trim()) && Number.isSafeInteger(n) && n > 0 && n <= max ? n : null
}

function formatBytes(bytes?: number): string {
  if (bytes == null || !Number.isFinite(bytes)) return '0 B'
  if (bytes < 1024) return `${bytes} B`
  if (bytes < 1024 * 1024) return `${(bytes / 1024).toFixed(1)} KB`
  return `${(bytes / (1024 * 1024)).toFixed(2)} MB`
}

function triggerFallbackDownload(url: string, fileName: string) {
  const link = document.createElement('a')
  link.href = url
  link.download = fileName
  link.rel = 'noopener'
  document.body.appendChild(link)
  link.click()
  link.remove()
}

function DatabaseExportFlow({
  schema,
  connectionName,
  allTables,
  initialSelectedTables,
  initialFormat = 'sql',
  tablesState = 'ready',
  tableError,
  onReloadTables,
  onClose,
  onExport,
  onCancelJob,
}: DatabaseExportDialogProps) {
  const { t } = useTranslation()
  const [preferences] = useState(readDatabaseExportPreferences)
  const tables = useMemo(() => sortExportTables(allTables), [allTables])
  const defaultChosen = useMemo(() => {
    if (tablesState !== 'ready') return []
    if (initialSelectedTables && initialSelectedTables.length > 0) {
      const wanted = new Set(initialSelectedTables)
      const matched = tables.filter(name => wanted.has(name))
      return matched.length > 0 ? matched : [...tables]
    }
    return [...allTables]
  }, [allTables, initialSelectedTables, tables, tablesState])

  const [selected, setSelected] = useState<string[]>(defaultChosen)
  const [filter, setFilter] = useState('')
  const initializedSelection = useRef(tablesState === 'ready')
  useEffect(() => {
    if (tablesState === 'ready' && !initializedSelection.current) {
      initializedSelection.current = true
      if (initialSelectedTables && initialSelectedTables.length > 0) {
        const wanted = new Set(initialSelectedTables)
        const matched = tables.filter(name => wanted.has(name))
        setSelected(matched.length > 0 ? matched : [...tables])
      } else {
        setSelected([...tables])
      }
    }
  }, [tablesState, tables, initialSelectedTables])

  const [format, setFormat] = useState<StreamingExportFormat>(initialFormat)
  const [packaging, setPackaging] = useState<ExportPackagingMode>('single')
  const [encoding, setEncoding] = useState<'utf-8' | 'utf-8-bom'>('utf-8')
  const [includeStructure, setIncludeStructure] = useState(preferences.includeStructure)
  const [includeData, setIncludeData] = useState(preferences.includeData)
  const [useNativeDdl, setUseNativeDdl] = useState(true)
  const [consistentSnapshot, setConsistentSnapshot] = useState(true)
  const [bigintAsText, setBigintAsText] = useState(true)
  const [includeColumnComments, setIncludeColumnComments] = useState(false)
  const [batchSize, setBatchSize] = useState(preferences.batchSize?.toString() ?? '')
  const [rowLimit, setRowLimit] = useState(preferences.rowLimit?.toString() ?? '')
  const [preferenceError, setPreferenceError] = useState(false)
  const [revealing, setRevealing] = useState(false)
  const revealLock = useRef(false)
  const [revealError, setRevealError] = useState<string | null>(null)
  const [step, setStep] = useState(0)
  const [review, setReview] = useState<DatabaseExportRequest | null>(null)
  const [busy, setBusy] = useState(false)
  const [cancelling, setCancelling] = useState(false)
  const [activeOpId, setActiveOpId] = useState<string | null>(null)
  const lock = useRef(false)
  const generation = useRef(0)
  const [err, setErr] = useState<string | null>(null)
  const [outcome, setOutcome] = useState<DatabaseExportOutcome | null>(null)

  const liveJob = useDataJob(activeOpId)

  useEffect(() => () => { generation.current++ }, [])
  useReportDatabaseWork('database-export', step === 1, busy)

  const isSql = format === 'sql'
  const effectiveIncludeStructure = isSql ? includeStructure : false
  const effectiveIncludeData = isSql ? includeData : true

  const filtered = useMemo(() => filterTables(tables, filter), [tables, filter])
  const selectedSet = new Set(selected)
  const chosen = tables.filter(name => selectedSet.has(name))
  const batch = positiveOption(batchSize, 1000)
  const limit = positiveOption(rowLimit, 4294967295)
  const validNumbers = !effectiveIncludeData || (batch !== null && limit !== null)
  const ready =
    tablesState === 'ready' &&
    exportReady({
      selectedCount: chosen.length,
      includeStructure: effectiveIncludeStructure,
      includeData: effectiveIncludeData,
    }) &&
    validNumbers
  const target = [connectionName, schema].filter(Boolean).join(' · ')

  const formatLabel = (fmt: StreamingExportFormat): string => {
    switch (fmt) {
      case 'sql': return 'SQL'
      case 'csv': return 'CSV'
      case 'tsv': return 'TSV'
      case 'json': return 'JSON'
      case 'ndjson': return 'NDJSON'
      case 'xlsx': return 'Excel (.xlsx)'
    }
  }

  const packagingLabel = (pkg: ExportPackagingMode): string => {
    switch (pkg) {
      case 'single': return t('dbexportStream.packSingle')
      case 'zip_by_table': return t('dbexportStream.packZipByTable')
      case 'split_50': return t('dbexportStream.packSplit50')
      case 'split_100': return t('dbexportStream.packSplit100')
    }
  }

  function close() {
    if (!lock.current) onClose()
  }

  function reviewExport() {
    if (!ready || lock.current) return
    const zipByTable = packaging === 'zip_by_table' || packaging === 'split_50' || packaging === 'split_100'
    const splitMaxMb = packaging === 'split_50' ? 50 : packaging === 'split_100' ? 100 : undefined
    // The final action uses this exact list, never an implicit "all" evaluated later.
    setReview({
      selectedTables: [...chosen],
      includeStructure: effectiveIncludeStructure,
      includeData: effectiveIncludeData,
      batchSize: effectiveIncludeData ? (batch ?? undefined) : undefined,
      rowLimit: effectiveIncludeData ? (limit ?? undefined) : undefined,
      format,
      useNativeDdl: effectiveIncludeStructure ? useNativeDdl : undefined,
      consistentSnapshot,
      zipByTable,
      splitMaxMb,
      bigintAsText: format === 'xlsx' ? bigintAsText : undefined,
      includeColumnComments:
        format === 'csv' || format === 'tsv' || format === 'xlsx' ? includeColumnComments : undefined,
      encoding: format === 'csv' || format === 'tsv' || format === 'sql' ? encoding : undefined,
    })
    // Preserve exact allowlisted preference shape (includeStructure/includeData/batchSize/rowLimit).
    setPreferenceError(
      !saveDatabaseExportPreferences({
        includeStructure,
        includeData,
        batchSize: batch ?? undefined,
        rowLimit: limit ?? undefined,
      }),
    )
    setStep(1)
  }

  async function reveal() {
    if (revealLock.current || outcome?.kind !== 'saved' || !canRevealExport()) return
    revealLock.current = true
    setRevealing(true)
    setRevealError(null)
    const token = generation.current
    try {
      await revealExportedFile(outcome.name)
    } catch (error) {
      if (token === generation.current) setRevealError(dbErrMsg(error))
    } finally {
      revealLock.current = false
      if (token === generation.current) setRevealing(false)
    }
  }

  async function run() {
    if (lock.current || step !== 1 || !review || tablesState !== 'ready') return
    lock.current = true
    setBusy(true)
    setCancelling(false)
    setStep(2)
    setErr(null)
    const opId = createClientOperationId()
    setActiveOpId(opId)
    const token = ++generation.current
    try {
      const result = await onExport({ ...review, operationId: opId })
      if (token !== generation.current) return
      if (
        !result ||
        !['saved', 'download', 'cancelled'].includes(result.kind) ||
        (result.kind !== 'cancelled' && (typeof result.name !== 'string' || !result.name.trim()))
      ) {
        throw new Error(t('dbflow.noReceipt'))
      }
      setOutcome(result)
    } catch (error) {
      if (token === generation.current) setErr(dbErrMsg(error))
    } finally {
      if (token === generation.current) {
        lock.current = false
        setBusy(false)
        setCancelling(false)
      }
    }
  }

  async function cancelActiveExport() {
    if (!busy || !activeOpId || cancelling) return
    setCancelling(true)
    try {
      if (onCancelJob) {
        await onCancelJob(activeOpId)
      } else {
        await requestCancelDataJob(activeOpId)
      }
    } catch {
      // Final error/cancel state is surfaced via the export promise.
    }
  }

  const check = (testId: string, on: boolean, toggle: () => void, label: string) => (
    <button className="db-flow-check" data-testid={testId} aria-pressed={on} onClick={toggle}>
      <span className="db-flow-checkmark">{on && <Icon name="check" size={10} />}</span>
      {label}
    </button>
  )

  const progressPct =
    liveJob && typeof liveJob.totalRows === 'number' && liveJob.totalRows > 0
      ? Math.min(100, Math.round((liveJob.processedRows / liveJob.totalRows) * 100))
      : null

  return (
    <DatabaseFileFlow
      title={t('dbexport.title')}
      target={target}
      steps={[t('dbflow.scope'), t('dbflow.review'), t('dbflow.receipt')]}
      step={step}
      busy={busy}
      onClose={close}
      footer={
        <>
          {step === 2 && busy && activeOpId && (
            <Btn
              variant="secondary"
              testId="dbexport-cancel"
              disabled={cancelling}
              onClick={() => void cancelActiveExport()}
            >
              {cancelling ? t('jobs.cancelling') : t('dbexportStream.cancelJob')}
            </Btn>
          )}
          <Btn variant="ghost" disabled={busy} onClick={close}>
            {step === 2 ? t('dbviews.close') : t('dbviews.cancel')}
          </Btn>
          {step === 0 && (
            <Btn variant="primary" testId="dbflow-next" disabled={!ready} onClick={reviewExport}>
              {t('dbflow.next')}
            </Btn>
          )}
          {step === 1 && (
            <>
              <Btn variant="secondary" testId="dbflow-back" onClick={() => setStep(0)}>
                {t('dbflow.back')}
              </Btn>
              <Btn
                variant="primary"
                icon="download"
                testId="dbexport-run"
                disabled={tablesState !== 'ready'}
                onClick={run}
              >
                {t('dbexport.export')}
              </Btn>
            </>
          )}
        </>
      }
    >
      {preferenceError && (
        <p role="alert" className="db-flow-notice">
          {t('dbExportOptions.memoryOnly')}
        </p>
      )}
      {step < 2 && tablesState === 'loading' && (
        <p role="status" className="db-flow-notice">
          {t('dbExportOptions.loadingTables')}
        </p>
      )}
      {step < 2 && tablesState === 'error' && (
        <p role="alert" className="db-flow-notice" data-danger="true">
          {tableError || t('dbExportOptions.tablesUnavailable')}{' '}
          {onReloadTables && (
            <Btn size="sm" onClick={onReloadTables}>
              {t('dbExportOptions.reloadTables')}
            </Btn>
          )}
        </p>
      )}

      {/* Step 0: Scope & streaming export options */}
      {step === 0 && (
        <>
          <h3>
            {t('dbexport.tableSelection')}{' '}
            <small className="db-flow-muted">
              {t('dbexport.selectedCount', { selected: chosen.length, total: allTables.length })}
            </small>
          </h3>
          <input
            data-testid="dbexport-filter"
            aria-label={t('dbexport.filterTables')}
            placeholder={t('dbexport.filterTables')}
            value={filter}
            onChange={e => setFilter(e.target.value)}
          />
          <div className="row gap8" style={{ marginTop: 8 }}>
            <Btn
              size="sm"
              variant="ghost"
              testId="dbexport-select-all"
              disabled={tablesState !== 'ready'}
              onClick={() => setSelected(selectAllFiltered(tables, chosen, filtered))}
            >
              {t('dbexport.selectAll')}
            </Btn>
            <Btn
              size="sm"
              variant="ghost"
              testId="dbexport-clear"
              disabled={tablesState !== 'ready'}
              onClick={() => setSelected(clearFiltered(chosen, filtered))}
            >
              {t('dbexport.clear')}
            </Btn>
          </div>
          <p className="db-flow-muted">{t('dbflow.filteredSelection')}</p>
          <div className="db-flow-table-picker">
            {filtered.length === 0 ? (
              tablesState === 'ready' ? (
                <p className="db-flow-muted">{t('dbexport.noTables')}</p>
              ) : null
            ) : (
              filtered.map(name => (
                <button
                  key={name}
                  data-testid={`dbexport-tbl:${name}`}
                  disabled={tablesState !== 'ready'}
                  aria-pressed={selectedSet.has(name)}
                  onClick={() => setSelected(toggleSelected(tables, chosen, name))}
                >
                  <span className="db-flow-checkmark">
                    {selectedSet.has(name) && <Icon name="check" size={10} />}
                  </span>
                  <Icon name="table-2" size={13} />
                  <span className="mono">{name}</span>
                </button>
              ))
            )}
          </div>

          <section style={{ marginTop: 10 }}>
            <h3>{t('dbexport.options')}</h3>
            <div className="db-flow-fields" style={{ marginTop: 0, marginBottom: 12 }}>
              <label>
                {t('dbexportStream.formatLabel')}
                <select
                  data-testid="dbexport-format"
                  value={format}
                  onChange={e => setFormat(e.target.value as StreamingExportFormat)}
                >
                  <option value="sql">{t('dbexportStream.formatSql')}</option>
                  <option value="csv">{t('dbexportStream.formatCsv')}</option>
                  <option value="tsv">{t('dbexportStream.formatTsv')}</option>
                  <option value="json">{t('dbexportStream.formatJson')}</option>
                  <option value="ndjson">{t('dbexportStream.formatNdjson')}</option>
                  <option value="xlsx">{t('dbexportStream.formatXlsx')}</option>
                </select>
              </label>
              <label>
                {t('dbexportStream.packagingLabel')}
                <select
                  data-testid="dbexport-packaging"
                  value={packaging}
                  onChange={e => setPackaging(e.target.value as ExportPackagingMode)}
                >
                  <option value="single">{t('dbexportStream.packSingle')}</option>
                  <option value="zip_by_table">{t('dbexportStream.packZipByTable')}</option>
                  <option value="split_50">{t('dbexportStream.packSplit50')}</option>
                  <option value="split_100">{t('dbexportStream.packSplit100')}</option>
                </select>
              </label>
            </div>

            {isSql && (
              <>
                {check(
                  'dbexport-opt-structure',
                  includeStructure,
                  () => setIncludeStructure(v => !v),
                  t('dbexport.includeStructure'),
                )}
                {check(
                  'dbexport-opt-data',
                  includeData,
                  () => setIncludeData(v => !v),
                  t('dbexport.includeData'),
                )}
              </>
            )}

            <div className="col gap6" style={{ marginTop: 8 }}>
              <label className="db-import-check">
                <input
                  type="checkbox"
                  data-testid="dbexport-opt-snapshot"
                  checked={consistentSnapshot}
                  onChange={e => setConsistentSnapshot(e.target.checked)}
                />
                <span>{t('dbexportStream.consistentSnapshot')}</span>
              </label>
              {isSql && includeStructure && (
                <label className="db-import-check">
                  <input
                    type="checkbox"
                    data-testid="dbexport-opt-native-ddl"
                    checked={useNativeDdl}
                    onChange={e => setUseNativeDdl(e.target.checked)}
                  />
                  <span>{t('dbexportStream.useNativeDdl')}</span>
                </label>
              )}
              {format === 'xlsx' && (
                <label className="db-import-check">
                  <input
                    type="checkbox"
                    data-testid="dbexport-opt-bigint"
                    checked={bigintAsText}
                    onChange={e => setBigintAsText(e.target.checked)}
                  />
                  <span>{t('dbexportStream.bigintAsText')}</span>
                </label>
              )}
              {(format === 'csv' || format === 'tsv' || format === 'xlsx') && (
                <label className="db-import-check">
                  <input
                    type="checkbox"
                    data-testid="dbexport-opt-comments"
                    checked={includeColumnComments}
                    onChange={e => setIncludeColumnComments(e.target.checked)}
                  />
                  <span>{t('dbexportStream.includeColumnComments')}</span>
                </label>
              )}
            </div>

            <p className="db-flow-muted">{t('dbExportOptions.remember')}</p>
            {isSql && includeStructure && !useNativeDdl && (
              <p className="db-flow-notice">{t('dbflow.derivedDdl')}</p>
            )}

            <div
              className="db-flow-fields"
              style={
                format === 'csv' || format === 'tsv' || format === 'sql'
                  ? { gridTemplateColumns: 'repeat(3, minmax(0, 1fr))' }
                  : undefined
              }
            >
              <label>
                {t('dbexport.batchSize')}
                <input
                  data-testid="dbexport-batch"
                  type="number"
                  min={1}
                  max={1000}
                  step={1}
                  disabled={!effectiveIncludeData}
                  value={batchSize}
                  onChange={e => setBatchSize(e.target.value)}
                  placeholder={t('dbexport.batchSizePlaceholder')}
                />
              </label>
              <label>
                {t('dbexport.rowLimit')}
                <input
                  data-testid="dbexport-rowlimit"
                  type="number"
                  min={1}
                  max={4294967295}
                  step={1}
                  disabled={!effectiveIncludeData}
                  value={rowLimit}
                  onChange={e => setRowLimit(e.target.value)}
                  placeholder={t('dbexport.rowLimitPlaceholder')}
                />
              </label>
              {(format === 'csv' || format === 'tsv' || format === 'sql') && (
                <label>
                  {t('dbexportStream.encodingLabel')}
                  <select
                    data-testid="dbexport-encoding"
                    value={encoding}
                    onChange={e => setEncoding(e.target.value as 'utf-8' | 'utf-8-bom')}
                  >
                    <option value="utf-8">{t('dbexportStream.encodingUtf8')}</option>
                    <option value="utf-8-bom">{t('dbexportStream.encodingUtf8Bom')}</option>
                  </select>
                </label>
              )}
            </div>
            {!validNumbers && (
              <p role="alert" className="db-flow-notice" data-danger="true">
                {t('dbflow.invalidLimits')}
              </p>
            )}
          </section>
        </>
      )}

      {/* Step 1: Review */}
      {step === 1 && review && (
        <section data-testid="dbexport-review">
          <h3>{t('dbflow.review')}</h3>
          <dl className="db-flow-summary">
            <dt>{t('dbviews.transferSource')}</dt>
            <dd className="mono">{target}</dd>
            <dt>{t('dbexport.tableSelection')}</dt>
            <dd className="mono">{review.selectedTables?.join(', ')}</dd>
            <dt>{t('dbflow.format')}</dt>
            <dd>
              {formatLabel(review.format ?? 'sql')} · {packagingLabel(packaging)}
            </dd>
            <dt>{t('dbexport.options')}</dt>
            <dd>
              {[
                review.includeStructure
                  ? review.useNativeDdl
                    ? `${t('dbexport.includeStructure')} (${t('dbexportStream.useNativeDdl')})`
                    : t('dbexport.includeStructure')
                  : null,
                review.includeData ? t('dbexport.includeData') : null,
                review.consistentSnapshot
                  ? t('dbexportStream.snapshotOn')
                  : t('dbexportStream.snapshotOff'),
                review.bigintAsText ? t('dbexportStream.bigintAsText') : null,
                review.includeColumnComments ? t('dbexportStream.includeColumnComments') : null,
              ]
                .filter(Boolean)
                .join(' · ')}
            </dd>
            {review.includeData && (
              <>
                <dt>{t('dbexport.batchSize')}</dt>
                <dd>{review.batchSize ?? t('dbflow.backendDefault')}</dd>
                <dt>{t('dbexport.rowLimit')}</dt>
                <dd>{review.rowLimit ?? t('dbflow.allRows')}</dd>
              </>
            )}
          </dl>
          {review.includeStructure && !review.useNativeDdl && (
            <p className="db-flow-notice">{t('dbflow.derivedDdl')}</p>
          )}
          <p className="db-flow-notice">{t('dbflow.exportBoundary')}</p>
        </section>
      )}

      {/* Step 2: Receipt & Live Streaming Progress */}
      {step === 2 && (
        <section
          className="db-flow-receipt"
          data-testid="dbflow-receipt"
          data-error={!!err}
          aria-live="polite"
        >
          <Icon
            name={
              busy
                ? 'loader'
                : err
                  ? 'alert-triangle'
                  : outcome?.kind === 'cancelled'
                    ? 'file'
                    : 'circle-check'
            }
            size={28}
          />
          <h3>
            {busy
              ? t('dbexport.exporting')
              : err
                ? t('dbflow.exportUnconfirmed')
                : outcome?.kind === 'cancelled'
                  ? t('dbflow.saveCancelled')
                  : outcome?.kind === 'download'
                    ? t('dbflow.downloadRequested')
                    : t('dbflow.saved')}
          </h3>
          <p className="mono">{target}</p>
          {outcome && outcome.kind !== 'cancelled' && <p className="mono">{outcome.name}</p>}
          {outcome && outcome.kind !== 'cancelled' && typeof outcome.exportedRows === 'number' && (
            <p className="db-flow-muted mono">
              {t('dbexportStream.summaryStats', {
                rows: outcome.exportedRows.toLocaleString(),
                bytes: formatBytes(outcome.bytesWritten),
                opId: outcome.operationId ?? activeOpId ?? '',
              })}
            </p>
          )}
          {busy && (
            <>
              {liveJob && (
                <div className="db-export-progress-track">
                  <div
                    className="db-export-progress-fill"
                    style={{ width: `${progressPct ?? 35}%` }}
                  />
                </div>
              )}
              <p className="db-flow-notice">
                {liveJob
                  ? `${liveJob.phase ?? ''} · ${
                      typeof liveJob.totalRows === 'number'
                        ? t('jobs.rowsProgress', {
                            processed: liveJob.processedRows.toLocaleString(),
                            total: liveJob.totalRows.toLocaleString(),
                          })
                        : t('jobs.rowsProcessed', {
                            processed: liveJob.processedRows.toLocaleString(),
                          })
                    }`
                  : t('dbflow.waitReceipt')}
              </p>
            </>
          )}
          {err && (
            <p role="alert" className="db-flow-notice" data-danger="true">
              {t('dbexport.error', { message: err })}
            </p>
          )}
          {outcome?.kind === 'download' && (
            <>
              <p className="db-flow-notice">{t('dbflow.browserSaveHint')}</p>
              {outcome.downloadUrl && (
                <Btn
                  variant="secondary"
                  icon="download"
                  onClick={() => triggerFallbackDownload(outcome.downloadUrl!, outcome.name)}
                >
                  {t('dbexportStream.downloadAgain')}
                </Btn>
              )}
            </>
          )}
          {outcome?.kind === 'saved' && canRevealExport() && (
            <Btn variant="secondary" icon="folder" disabled={revealing} onClick={() => void reveal()}>
              {t('dbExportOptions.reveal')}
            </Btn>
          )}
          {revealError && (
            <p role="alert" className="db-flow-notice" data-danger="true">
              {t('dbExportOptions.revealFailed', { error: revealError })}
            </p>
          )}
        </section>
      )}
    </DatabaseFileFlow>
  )
}
