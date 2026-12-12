import { isServer } from '../../services/transport'
import {
  startStreamingExport,
  type StreamingExportFormat,
} from '../../services/db'
import { dbErrKind } from '../../services/dbError'
import { createClientOperationId, pushTaskProgressEvent } from '../../state/dataJobs'
import type { DatabaseExportOutcome, DatabaseExportRequest } from './DatabaseExportDialog'

function extensionForExport(format: StreamingExportFormat, packagedAsZip: boolean): { ext: string; name: string } {
  if (packagedAsZip) return { ext: 'zip', name: 'ZIP Archive' }
  switch (format) {
    case 'csv': return { ext: 'csv', name: 'CSV' }
    case 'tsv': return { ext: 'tsv', name: 'TSV' }
    case 'json': return { ext: 'json', name: 'JSON' }
    case 'ndjson': return { ext: 'jsonl', name: 'NDJSON' }
    case 'xlsx': return { ext: 'xlsx', name: 'Excel' }
    case 'sql':
    default:
      return { ext: 'sql', name: 'SQL' }
  }
}

export function triggerBrowserDownload(url: string, fileName: string): void {
  const link = document.createElement('a')
  link.href = url
  link.download = fileName
  link.rel = 'noopener'
  document.body.appendChild(link)
  link.click()
  link.remove()
}

export interface ExecuteStreamingExportOptions {
  connId: string
  database: string
  schema: string
  req: DatabaseExportRequest
  operationId?: string
  whereClause?: string
  tableDdls?: Record<string, string>
  title?: string
}

/**
 * Shared Desktop + Web runner for `db_start_export(req, operationId)`.
 * - Desktop: prompts native Save dialog, writes directly via Rust streaming exporter.
 * - Web: never prompts or sends local filesystem path; triggers browser download via
 *   `/api/db/export-download/:token` and returns `{ kind: 'download', ... }`.
 */
export async function executeStreamingExport(
  opts: ExecuteStreamingExportOptions,
): Promise<DatabaseExportOutcome> {
  const format: StreamingExportFormat = opts.req.format ?? 'sql'
  const zipByTable = Boolean(opts.req.zipByTable)
  const splitMaxMb = opts.req.splitMaxMb
  const packagedAsZip = zipByTable || (typeof splitMaxMb === 'number' && splitMaxMb > 0)
  const { ext, name: filterName } = extensionForExport(format, packagedAsZip)

  const tableList = opts.req.selectedTables ?? []
  const rawStem =
    tableList.length === 1
      ? tableList[0]
      : (opts.schema || opts.database || 'database')
  const safeStem = rawStem.replace(/[\\/:*?"<>|]+/g, '_').trim() || 'export'
  const defaultFileName = `${safeStem}.${ext}`

  let path: string | undefined
  if (!isServer()) {
    const { save } = await import('@tauri-apps/plugin-dialog')
    const chosen = await save({
      defaultPath: defaultFileName,
      filters: [{ name: filterName, extensions: [ext] }],
    })
    if (!chosen) return { kind: 'cancelled' }
    path = chosen
  }

  const operationId = opts.operationId ?? createClientOperationId()

  try {
    const res = await startStreamingExport(
      {
        connId: opts.connId,
        database: opts.database,
        schema: opts.schema,
        selectedTables: opts.req.selectedTables,
        format,
        ...(path ? { path } : {}),
        includeStructure: opts.req.includeStructure,
        includeData: opts.req.includeData,
        useNativeDdl: opts.req.useNativeDdl ?? true,
        includeStorage: opts.req.includeStorage ?? false,
        ...(opts.tableDdls ? { tableDdls: opts.tableDdls } : {}),
        batchSize: opts.req.batchSize,
        rowLimit: opts.req.rowLimit,
        ...(opts.whereClause ? { whereClause: opts.whereClause } : {}),
        consistentSnapshot: opts.req.consistentSnapshot ?? false,
        zipByTable,
        splitMaxMb,
        bigintAsText: opts.req.bigintAsText ?? true,
        includeColumnComments: opts.req.includeColumnComments ?? false,
        encoding: opts.req.encoding ?? 'utf-8',
        title: opts.title,
      },
      operationId,
    )

    // Ensure the job center reflects completion even if a transport dropped intermediate frames.
    pushTaskProgressEvent({
      operationId: res.operationId,
      kind: 'export',
      status: res.status,
      title: opts.title ?? res.fileName,
      connId: opts.connId,
      phase: 'done',
      processedRows: res.exportedRows,
      totalRows: res.totalRows ?? res.exportedRows,
      bytesWritten: res.bytesWritten,
      fileName: res.fileName,
      downloadToken: res.downloadToken ?? undefined,
      downloadUrl: res.downloadUrl ?? undefined,
      updatedAt: Date.now(),
    })

    if (res.status === 'cancelled') {
      return { kind: 'cancelled', operationId: res.operationId }
    }

    if (isServer()) {
      const downloadUrl =
        res.downloadUrl ??
        (res.downloadToken ? `/api/db/export-download/${res.downloadToken}` : undefined)
      if (downloadUrl) {
        triggerBrowserDownload(downloadUrl, res.fileName || defaultFileName)
      }
      return {
        kind: 'download',
        name: res.fileName || defaultFileName,
        operationId: res.operationId,
        exportedRows: res.exportedRows,
        bytesWritten: res.bytesWritten,
        downloadUrl,
      }
    }

    return {
      kind: 'saved',
      name: res.path || path || res.fileName || defaultFileName,
      operationId: res.operationId,
      exportedRows: res.exportedRows,
      bytesWritten: res.bytesWritten,
    }
  } catch (err) {
    if (dbErrKind(err) === 'Cancelled') {
      return { kind: 'cancelled', operationId }
    }
    throw err
  }
}
