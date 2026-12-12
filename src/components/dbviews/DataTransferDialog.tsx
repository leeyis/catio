/* Thin forwarding shim replacing the legacy standalone 4-step DataTransferDialog (WU-15).
 *
 * Hard invariant (Zero Dual Entry):
 * - Cross-DB migration now lives exclusively in the unified `DbWorkbench` `kind: 'transfer'`
 *   document tab (`TransferPane.tsx`).
 * - When `onOpenTransferPane` is supplied, mounting this component immediately forwards the
 *   preselected source schema/table to `TransferPane` and closes without rendering a second modal.
 * - If any legacy caller mounts it without `onOpenTransferPane`, it embeds the unified
 *   `TransferPane` directly rather than maintaining a second independent migration implementation. */

import { useEffect, useMemo } from 'react'
import { useTranslation } from 'react-i18next'
import { Icon } from '../Icon'
import { TransferPane } from '../workbench/TransferPane'
import type { Connection } from '../../services/types'

export interface TransferConnectionOption {
  id: string
  name: string
  engine?: string
}

export interface DataTransferDialogProps {
  connections: TransferConnectionOption[]
  initialSourceConnId: string
  initialSourceSchema?: string
  initialSourceTable: string
  onClose: () => void
  onTransferred?: (rowsTransferred: number) => void
  /** Preferred forwarding callback: opens the unified `TransferPane` document tab and closes. */
  onOpenTransferPane?: (opts: {
    sourceConnId: string
    sourceSchema?: string
    sourceTable?: string
  }) => void
}

export function DataTransferDialog({
  connections,
  initialSourceConnId,
  initialSourceSchema,
  initialSourceTable,
  onClose,
  onTransferred,
  onOpenTransferPane,
}: DataTransferDialogProps) {
  const { t } = useTranslation()

  useEffect(() => {
    if (!onOpenTransferPane) return
    onOpenTransferPane({
      sourceConnId: initialSourceConnId,
      sourceSchema: initialSourceSchema,
      sourceTable: initialSourceTable,
    })
    onClose()
  }, [onOpenTransferPane, initialSourceConnId, initialSourceSchema, initialSourceTable, onClose])

  const fallbackConn: Connection = useMemo(() => {
    const src = connections.find(c => c.id === initialSourceConnId)
    return {
      id: initialSourceConnId,
      name: src?.name ?? initialSourceConnId,
      kind: 'db',
      engine: src?.engine ?? 'postgres',
      engineId: src?.engine ?? 'postgres',
      host: '',
      port: 0,
      user: '',
      sub: src?.engine ?? 'postgres',
      tag: 'db',
      group: 'db',
      icon: 'database',
      status: 'up',
    }
  }, [connections, initialSourceConnId])

  const fallbackSchemas = useMemo(
    () => [
      {
        name: initialSourceSchema || 'public',
        tables: initialSourceTable ? [{ name: initialSourceTable, rows: '', cols: 0 }] : [],
        views: [],
        functions: [],
      },
    ],
    [initialSourceSchema, initialSourceTable],
  )

  if (onOpenTransferPane) {
    return null
  }

  return (
    <div
      className="tr-modal-backdrop"
      data-modal-backdrop="true"
      data-testid="legacy-transfer-forwarder"
      role="dialog"
      aria-modal="true"
      aria-label={t('transferPane.title')}
      onMouseDown={e => {
        if (e.target === e.currentTarget) onClose()
      }}
    >
      <div className="tr-modal-card" style={{ width: 'min(960px, 94vw)', height: 'min(680px, 88vh)' }}>
        <div className="tr-modal-hd">
          <div className="row gap8">
            <Icon name="arrow-right" size={14} style={{ color: 'var(--accent-primary)' }} />
            <strong style={{ fontSize: 13 }}>{t('transferPane.title')}</strong>
          </div>
          <button
            type="button"
            className="icon-btn bare"
            style={{ width: 24, height: 24 }}
            aria-label={t('transferPane.close')}
            onClick={onClose}
          >
            <Icon name="x" size={14} />
          </button>
        </div>
        <div className="col grow" style={{ minHeight: 0, overflow: 'hidden' }}>
          <TransferPane
            connId={initialSourceConnId}
            conn={fallbackConn}
            schemas={fallbackSchemas}
            initialSourceSchema={initialSourceSchema}
            initialSourceTable={initialSourceTable}
            onTransferred={onTransferred}
          />
        </div>
      </div>
    </div>
  )
}
