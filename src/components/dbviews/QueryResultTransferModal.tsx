/* Direct SQL query result-set transfer modal (`db_transfer_query_result`, WU-15).
 * Triggered from SqlConsole output toolbar「传至目标表」:
 * - Pre-fills column names & inferred target SQL types from the active result set
 * - Supports creating a new table OR writing into an existing table (Append / Overwrite / Upsert)
 * - Overwrite enforces exact target table name re-entry
 * - Target writes are strictly guarded by WU-02 `useWriteGuard` and tracked via WU-13 `OperationRegistry`. */
import { useEffect, useMemo, useState } from 'react'
import { useTranslation } from 'react-i18next'
import { Icon } from '../Icon'
import { Btn } from '../atoms'
import { useData } from '../../state/DataContext'
import { useActiveDbConnections } from '../../state/dbConnections'
import { createClientOperationId, requestCancelDataJob, useDataJob } from '../../state/dataJobs'
import { useWriteGuard } from './WriteUnlockModal'
import { availableTransferModes } from './dataTransfer'
import {
  dbErrMsg,
  getSchema,
  preferredNamespace,
  transferQueryResult,
  type QueryResultTransferReceipt,
  type TransferMode,
} from '../../services/db'
import type { Connection, ResultColumn, SchemaNamespace } from '../../services/types'

export interface QueryResultTransferModalProps {
  sourceConnId?: string
  sourceConnName?: string
  sourceEngine?: string
  defaultSchema?: string
  columns: ResultColumn[]
  rows: unknown[][]
  binaryCells?: [number, number][]
  onClose: () => void
  onTransferred?: (receipt: QueryResultTransferReceipt) => void
}

interface EditableResultCol {
  name: string
  typeName: string
  nullable: boolean
}

function inferDefaultType(col: ResultColumn, colIdx: number, rows: unknown[][], binaryCells?: [number, number][]): string {
  const declared = col.type?.trim()
  if (declared && declared.toLowerCase() !== 'unknown' && declared.toLowerCase() !== 'any') {
    return declared
  }
  if (binaryCells?.some(([, c]) => c === colIdx)) return 'BLOB'
  let sawVal = false
  let allBool = true
  let allInt = true
  let allNum = true
  for (const row of rows.slice(0, 100)) {
    const val = row[colIdx]
    if (val === null || val === undefined) continue
    sawVal = true
    if (typeof val === 'boolean') {
      allInt = false
      allNum = false
    } else if (typeof val === 'number') {
      allBool = false
      if (!Number.isInteger(val)) allInt = false
    } else {
      allBool = false
      allInt = false
      allNum = false
    }
  }
  if (!sawVal) return 'TEXT'
  if (allBool) return 'BOOLEAN'
  if (allInt) return 'BIGINT'
  if (allNum) return 'DOUBLE PRECISION'
  return 'TEXT'
}

export function QueryResultTransferModal({
  sourceConnId,
  sourceConnName,
  sourceEngine,
  defaultSchema,
  columns,
  rows,
  binaryCells,
  onClose,
  onTransferred,
}: QueryResultTransferModalProps) {
  const { t } = useTranslation()
  const D = useData()
  const guard = useWriteGuard()
  const activeConns = useActiveDbConnections()

  const connOptions = useMemo(() => {
    const map = new Map<string, { connId: string; profileId?: string; name: string; engine: string }>()
    for (const c of activeConns) {
      map.set(c.connId, { connId: c.connId, profileId: c.profileId, name: c.name, engine: c.dbType })
    }
    if (sourceConnId && !map.has(sourceConnId)) {
      map.set(sourceConnId, {
        connId: sourceConnId,
        name: sourceConnName || sourceConnId,
        engine: sourceEngine || 'postgres',
      })
    }
    return [...map.values()]
  }, [activeConns, sourceConnId, sourceConnName, sourceEngine])

  const [targetConnId, setTargetConnId] = useState<string>(() => sourceConnId || connOptions[0]?.connId || '')
  const [schemas, setSchemas] = useState<SchemaNamespace[]>([])
  const [targetSchema, setTargetSchema] = useState<string>(defaultSchema || '')
  const [createTable, setCreateTable] = useState<boolean>(true)
  const [targetTable, setTargetTable] = useState<string>('query_result_copy')
  const [mode, setMode] = useState<TransferMode>('append')
  const [overwriteConfirm, setOverwriteConfirm] = useState('')
  const [editableCols, setEditableCols] = useState<EditableResultCol[]>(() =>
    columns.map((c, idx) => ({
      name: c.name || `col_${idx + 1}`,
      typeName: inferDefaultType(c, idx, rows, binaryCells),
      nullable: true,
    })),
  )

  const [busy, setBusy] = useState(false)
  const [activeOpId, setActiveOpId] = useState<string | null>(null)
  const [error, setError] = useState<string | null>(null)
  const [receipt, setReceipt] = useState<QueryResultTransferReceipt | null>(null)
  const liveJob = useDataJob(activeOpId)

  const tgtInfo = connOptions.find(c => c.connId === targetConnId)
  const tgtProfile: Connection | undefined = tgtInfo?.profileId ? D.byId[tgtInfo.profileId] : undefined
  const modes = useMemo(() => availableTransferModes(tgtInfo?.engine), [tgtInfo?.engine])

  useEffect(() => {
    if (!modes.includes(mode)) setMode('append')
  }, [modes, mode])

  useEffect(() => {
    let alive = true
    if (!targetConnId) {
      setSchemas([])
      return
    }
    void getSchema(targetConnId)
      .then(res => {
        if (!alive) return
        setSchemas(res.schemas)
        const names = res.schemas.map(s => s.name)
        setTargetSchema(cur =>
          cur && names.includes(cur) ? cur : preferredNamespace(names, defaultSchema, res.defaultNamespace),
        )
      })
      .catch(() => {
        if (alive) setSchemas([])
      })
    return () => {
      alive = false
    }
  }, [targetConnId, defaultSchema])

  const existingTables = useMemo(
    () => schemas.find(s => s.name === targetSchema)?.tables.map(tb => tb.name) ?? [],
    [schemas, targetSchema],
  )

  const cleanTableName = targetTable.trim()
  const needsOverwriteConfirm = !createTable && mode === 'overwrite'
  const canExecute =
    !busy &&
    !receipt &&
    Boolean(targetConnId) &&
    Boolean(cleanTableName) &&
    editableCols.length > 0 &&
    editableCols.every(c => c.name.trim().length > 0) &&
    (!needsOverwriteConfirm || overwriteConfirm === cleanTableName)

  async function handleExecute() {
    if (!canExecute) return
    setBusy(true)
    setError(null)
    const opId = createClientOperationId()
    setActiveOpId(opId)
    try {
      const outcome = await guard.runGuarded(
        {
          connId: targetConnId,
          connName: tgtInfo?.name ?? targetConnId,
          actionLabel: `${t('transferPane.queryResultTitle')} · ${cleanTableName}`,
          risk: 'high',
          readOnly: tgtProfile?.readOnly,
          isProduction: tgtProfile?.prod,
          savePassword: tgtProfile?.savePassword,
        },
        () =>
          transferQueryResult(
            {
              targetConnId,
              targetSchema: targetSchema || undefined,
              targetTable: cleanTableName,
              createTable,
              mode: createTable ? 'append' : mode,
              allowDestructive: needsOverwriteConfirm ? true : undefined,
              columns: editableCols.map(c => ({
                name: c.name.trim(),
                typeName: c.typeName.trim() || undefined,
                nullable: c.nullable,
              })),
              rows,
              binaryCells,
            },
            opId,
          ),
      )
      if (!outcome.executed || !outcome.result) return
      setReceipt(outcome.result)
      onTransferred?.(outcome.result)
    } catch (err) {
      setError(dbErrMsg(err))
    } finally {
      setBusy(false)
    }
  }

  return (
    <div
      className="tr-modal-backdrop"
      data-modal-backdrop="true"
      data-testid="query-result-transfer-modal"
      role="dialog"
      aria-modal="true"
      aria-label={t('transferPane.queryResultTitle')}
      onMouseDown={e => {
        if (e.target === e.currentTarget && !busy) onClose()
      }}
    >
      <div className="tr-modal-card">
        <div className="tr-modal-hd">
          <div className="row gap8">
            <Icon name="arrow-right" size={15} style={{ color: 'var(--accent-primary)' }} />
            <strong style={{ fontSize: 13 }}>{t('transferPane.queryResultTitle')}</strong>
          </div>
          <button
            type="button"
            className="icon-btn bare"
            style={{ width: 24, height: 24 }}
            disabled={busy}
            aria-label={t('transferPane.close')}
            onClick={onClose}
          >
            <Icon name="x" size={14} />
          </button>
        </div>

        <div className="tr-modal-bd">
          {receipt ? (
            <div className="sd-receipt-ok" data-testid="qr-transfer-receipt">
              <Icon name="circle-check" size={16} style={{ color: 'var(--signal-green)', flex: 'none' }} />
              <div className="col gap4">
                <strong>
                  {t('transferPane.queryResultDone', {
                    rows: receipt.rowsTransferred.toLocaleString(),
                    table: receipt.targetSchema ? `${receipt.targetSchema}.${receipt.targetTable}` : receipt.targetTable,
                  })}
                </strong>
                {receipt.tableCreated && (
                  <span style={{ fontSize: 11, color: 'var(--text-tertiary)' }}>
                    {t('transferPane.queryResultCreatedBadge')}
                  </span>
                )}
              </div>
            </div>
          ) : (
            <>
              <div className="sd-grid-2">
                <div className="sd-field">
                  <label htmlFor="qr-target-conn">{t('transferPane.targetConn')}</label>
                  <select
                    id="qr-target-conn"
                    className="sd-select"
                    data-testid="qr-target-conn"
                    value={targetConnId}
                    disabled={busy}
                    onChange={e => {
                      setTargetConnId(e.target.value)
                      setOverwriteConfirm('')
                    }}
                  >
                    <option value="">{t('transferPane.selectConnection')}</option>
                    {connOptions.map(c => (
                      <option key={c.connId} value={c.connId}>
                        {c.name} ({c.engine})
                      </option>
                    ))}
                  </select>
                </div>

                <div className="sd-field">
                  <label htmlFor="qr-target-schema">{t('transferPane.targetSchema')}</label>
                  <select
                    id="qr-target-schema"
                    className="sd-select"
                    data-testid="qr-target-schema"
                    value={targetSchema}
                    disabled={busy || schemas.length === 0}
                    onChange={e => setTargetSchema(e.target.value)}
                  >
                    {schemas.length === 0 && <option value={targetSchema}>{targetSchema || 'default'}</option>}
                    {schemas.map(s => (
                      <option key={s.name} value={s.name}>
                        {s.name}
                      </option>
                    ))}
                  </select>
                </div>
              </div>

              <div className="tr-mode-row">
                <button
                  type="button"
                  className="tr-mode-btn"
                  data-testid="qr-mode-create"
                  aria-pressed={createTable}
                  disabled={busy}
                  onClick={() => {
                    setCreateTable(true)
                    setMode('append')
                    setOverwriteConfirm('')
                  }}
                >
                  {t('transferPane.queryResultCreateNew')}
                </button>
                <button
                  type="button"
                  className="tr-mode-btn"
                  data-testid="qr-mode-existing"
                  aria-pressed={!createTable}
                  disabled={busy}
                  onClick={() => {
                    setCreateTable(false)
                    if (existingTables.length > 0 && !existingTables.includes(targetTable)) {
                      setTargetTable(existingTables[0])
                    }
                  }}
                >
                  {t('transferPane.queryResultUseExisting')}
                </button>
              </div>

              <div className="sd-field">
                <label htmlFor="qr-target-table">{t('transferPane.queryResultTargetTable')}</label>
                {createTable || existingTables.length === 0 ? (
                  <input
                    id="qr-target-table"
                    className="sd-input mono"
                    data-testid="qr-target-table-input"
                    value={targetTable}
                    disabled={busy}
                    placeholder={t('transferPane.queryResultTargetTablePlaceholder')}
                    onChange={e => setTargetTable(e.target.value)}
                  />
                ) : (
                  <select
                    id="qr-target-table"
                    className="sd-select mono"
                    data-testid="qr-target-table-select"
                    value={targetTable}
                    disabled={busy}
                    onChange={e => {
                      setTargetTable(e.target.value)
                      setOverwriteConfirm('')
                    }}
                  >
                    {existingTables.map(name => (
                      <option key={name} value={name}>
                        {name}
                      </option>
                    ))}
                  </select>
                )}
              </div>

              {!createTable && (
                <div className="col gap8">
                  <span style={{ fontSize: 11.5, fontWeight: 600, color: 'var(--text-secondary)' }}>
                    {t('transferPane.writeMode')}
                  </span>
                  <div className="tr-mode-row">
                    {modes.map(m => (
                      <button
                        key={m}
                        type="button"
                        className={`tr-mode-btn${m === 'overwrite' ? ' danger' : ''}`}
                        aria-pressed={mode === m}
                        disabled={busy}
                        onClick={() => {
                          setMode(m)
                          setOverwriteConfirm('')
                        }}
                      >
                        {t(
                          m === 'append'
                            ? 'transferPane.modeAppend'
                            : m === 'overwrite'
                              ? 'transferPane.modeOverwrite'
                              : 'transferPane.modeUpsert',
                        )}
                      </button>
                    ))}
                  </div>
                  {needsOverwriteConfirm && (
                    <div className="col gap6">
                      <div className="sd-notice-bar sd-notice-rounded">
                        <Icon name="alert-triangle" size={14} style={{ flex: 'none' }} />
                        <span>{t('transferPane.overwriteWarning')}</span>
                      </div>
                      <label className="sd-field">
                        <span>{t('transferPane.overwriteConfirmLabel', { target: cleanTableName })}</span>
                        <input
                          className="sd-input mono"
                          data-testid="qr-overwrite-confirm"
                          value={overwriteConfirm}
                          onChange={e => setOverwriteConfirm(e.target.value)}
                        />
                      </label>
                    </div>
                  )}
                </div>
              )}

              <div className="col gap6">
                <span style={{ fontSize: 11.5, fontWeight: 600, color: 'var(--text-secondary)' }}>
                  {t('transferPane.queryResultColumnsTitle', {
                    cols: editableCols.length,
                    rows: rows.length.toLocaleString(),
                  })}
                </span>
                <div className="tr-plan-table-wrap" style={{ maxHeight: 210 }}>
                  <table className="tr-plan-table" data-testid="qr-columns-table">
                    <thead>
                      <tr>
                        <th>{t('transferPane.queryResultColName')}</th>
                        <th>{t('transferPane.queryResultColType')}</th>
                        <th style={{ width: 76 }}>{t('transferPane.queryResultColNullable')}</th>
                      </tr>
                    </thead>
                    <tbody>
                      {editableCols.map((col, idx) => (
                        <tr key={idx}>
                          <td>
                            <input
                              className="db-struct-cell-input mono"
                              value={col.name}
                              disabled={busy}
                              onChange={e =>
                                setEditableCols(prev =>
                                  prev.map((c, i) => (i === idx ? { ...c, name: e.target.value } : c)),
                                )
                              }
                            />
                          </td>
                          <td>
                            <input
                              className="db-struct-cell-input mono"
                              value={col.typeName}
                              disabled={busy || !createTable}
                              onChange={e =>
                                setEditableCols(prev =>
                                  prev.map((c, i) => (i === idx ? { ...c, typeName: e.target.value } : c)),
                                )
                              }
                            />
                          </td>
                          <td>
                            <input
                              type="checkbox"
                              checked={col.nullable}
                              disabled={busy || !createTable}
                              onChange={e =>
                                setEditableCols(prev =>
                                  prev.map((c, i) => (i === idx ? { ...c, nullable: e.target.checked } : c)),
                                )
                              }
                            />
                          </td>
                        </tr>
                      ))}
                    </tbody>
                  </table>
                </div>
              </div>

              {busy && (
                <div className="tr-progress-card col gap8">
                  <div className="row" style={{ justifyContent: 'space-between', alignItems: 'center' }}>
                    <span className="row gap6" style={{ fontSize: 12, fontWeight: 600 }}>
                      <Icon name="loader" size={13} style={{ animation: 'spin 1s linear infinite' }} />
                      {t('transferPane.queryResultTransferring')}
                    </span>
                    {activeOpId && (
                      <Btn variant="secondary" size="sm" onClick={() => void requestCancelDataJob(activeOpId)}>
                        {t('transferPane.cancelTransfer')}
                      </Btn>
                    )}
                  </div>
                  <div className="tr-prog-track">
                    <div
                      className="tr-prog-fill"
                      style={{
                        width: `${
                          liveJob?.totalRows
                            ? Math.min(100, Math.round((liveJob.processedRows / Math.max(1, liveJob.totalRows)) * 100))
                            : 35
                        }%`,
                      }}
                    />
                  </div>
                </div>
              )}
            </>
          )}

          {error && (
            <div role="alert" className="sd-notice-bar sd-notice-rounded">
              <Icon name="alert-triangle" size={14} style={{ flex: 'none' }} />
              <span>{error}</span>
            </div>
          )}
        </div>

        <div className="tr-modal-ft">
          <Btn variant="ghost" disabled={busy} onClick={onClose}>
            {t(receipt ? 'transferPane.close' : 'transferPane.cancel')}
          </Btn>
          {!receipt && (
            <Btn
              variant={needsOverwriteConfirm ? 'danger' : 'primary'}
              icon="arrow-right"
              disabled={!canExecute}
              testId="qr-execute-btn"
              onClick={() => void handleExecute()}
            >
              {busy
                ? t('transferPane.queryResultTransferring')
                : t('transferPane.queryResultExecute', { rows: rows.length.toLocaleString() })}
            </Btn>
          )}
        </div>
      </div>
    </div>
  )
}
