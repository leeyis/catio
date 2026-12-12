/* Persistent cross-DB transfer task tree (left sidebar inside TransferPane, WU-15).
 * Aligned with prototype `#transfer-saved-list`: zero credentials persisted, zero left stripes. */
import { useState } from 'react'
import { useTranslation } from 'react-i18next'
import { Icon } from '../Icon'
import type { SavedTransferTask } from '../../state/transferTasks'

export interface TransferTaskTreeProps {
  tasks: SavedTransferTask[]
  activeTaskId: string | null
  defaultNewName: string
  onSelect: (task: SavedTransferTask) => void
  onSaveCurrent: (name: string) => void
  onDelete: (id: string) => void
}

export function TransferTaskTree({
  tasks,
  activeTaskId,
  defaultNewName,
  onSelect,
  onSaveCurrent,
  onDelete,
}: TransferTaskTreeProps) {
  const { t } = useTranslation()
  const [savingOpen, setSavingOpen] = useState(false)
  const [draftName, setDraftName] = useState('')

  function openSaveBox() {
    setDraftName(defaultNewName)
    setSavingOpen(true)
  }

  function submitSave() {
    const trimmed = draftName.trim() || defaultNewName || t('transferPane.title')
    onSaveCurrent(trimmed)
    setSavingOpen(false)
    setDraftName('')
  }

  return (
    <div className="sd-pane-l" data-testid="transfer-task-tree">
      <div className="sd-pane-l-hd">
        <span>{t('transferPane.savedTasks')}</span>
        <button
          type="button"
          className="icon-btn bare"
          data-testid="transfer-save-task-btn"
          style={{ width: 22, height: 22 }}
          title={t('transferPane.saveCurrentTask')}
          aria-label={t('transferPane.saveCurrentTask')}
          onClick={openSaveBox}
        >
          <Icon name="plus" size={13} />
        </button>
      </div>

      {savingOpen && (
        <div
          className="col gap6"
          style={{
            padding: '8px 8px 6px',
            borderBottom: '1px solid var(--border-hairline)',
            background: 'var(--surface-card)',
          }}
        >
          <input
            className="sd-input"
            data-testid="transfer-save-name-input"
            style={{ height: 28, fontSize: 11.5 }}
            placeholder={t('transferPane.saveTaskPlaceholder')}
            value={draftName}
            autoFocus
            onChange={e => setDraftName(e.target.value)}
            onKeyDown={e => {
              if (e.key === 'Enter') submitSave()
              else if (e.key === 'Escape') setSavingOpen(false)
            }}
          />
          <div className="row gap6" style={{ justifyContent: 'flex-end' }}>
            <button
              type="button"
              className="btn btn-ghost sm"
              style={{ height: 24, padding: '0 8px', fontSize: 11 }}
              onClick={() => setSavingOpen(false)}
            >
              {t('transferPane.cancel')}
            </button>
            <button
              type="button"
              className="btn btn-primary sm"
              data-testid="transfer-save-confirm-btn"
              style={{ height: 24, padding: '0 10px', fontSize: 11 }}
              onClick={submitSave}
            >
              {t('transferPane.save')}
            </button>
          </div>
        </div>
      )}

      <div id="transfer-saved-list" className="grow scrollon col gap2" style={{ padding: 6 }}>
        {tasks.length === 0 ? (
          <div
            style={{
              padding: '14px 8px',
              fontSize: 11,
              lineHeight: 1.55,
              color: 'var(--text-faint)',
            }}
          >
            {t('transferPane.noSavedTasks')}
          </div>
        ) : (
          tasks.map(task => {
            const isActive = task.id === activeTaskId
            return (
              <div
                key={task.id}
                role="button"
                tabIndex={0}
                data-testid={`transfer-saved-item-${task.id}`}
                className={`tr-saved-item${isActive ? ' active' : ''}`}
                onClick={() => onSelect(task)}
                onKeyDown={e => {
                  if (e.key === 'Enter' || e.key === ' ') {
                    e.preventDefault()
                    onSelect(task)
                  }
                }}
              >
                <div className="col grow" style={{ minWidth: 0, gap: 2 }}>
                  <span className="ell" style={{ fontSize: 12 }}>
                    {task.name}
                  </span>
                  <span className="mono ell" style={{ fontSize: 10, color: 'var(--text-faint)' }}>
                    {task.sourceSchema || 'default'} → {task.targetSchema || 'default'} · {task.objects.length}
                  </span>
                </div>
                <button
                  type="button"
                  className="icon-btn bare"
                  data-testid={`transfer-saved-delete-${task.id}`}
                  style={{ width: 20, height: 20, flex: 'none' }}
                  title={t('transferPane.deleteTask')}
                  aria-label={t('transferPane.deleteTask')}
                  onClick={e => {
                    e.stopPropagation()
                    onDelete(task.id)
                  }}
                >
                  <Icon name="trash-2" size={11} />
                </button>
              </div>
            )
          })
        )}
      </div>
    </div>
  )
}
