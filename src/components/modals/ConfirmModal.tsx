import type { ReactNode } from 'react'
import { useTranslation } from 'react-i18next'
import { Btn, IconBtn } from '../atoms'

export interface ConfirmModalProps {
  nonBlocking?: boolean
  title: string
  message: ReactNode
  confirmLabel: string
  cancelLabel?: string
  confirmDisabled?: boolean
  danger?: boolean
  confirmIcon?: string
  secondaryAction?: { label: string; onClick: () => void }
  onConfirm: () => void
  onCancel: () => void
}

export function ConfirmModal({ nonBlocking = false, title, message, confirmLabel, cancelLabel, confirmDisabled, danger, confirmIcon, secondaryAction, onConfirm, onCancel }: ConfirmModalProps) {
  const { t } = useTranslation()

  return (
    <div
      onClick={nonBlocking ? undefined : onCancel}
      role={nonBlocking ? 'region' : undefined} aria-label={nonBlocking ? title : undefined}
      style={nonBlocking ? {
        position: 'absolute',
        inset: 0,
        zIndex: 60,
        display: 'grid',
        placeItems: 'center',
        padding: 16,
        pointerEvents: 'none',
      } : {
        position: 'absolute', inset: 0, zIndex: 70,
        background: 'color-mix(in srgb, var(--cta-bg) 42%, transparent)',
        backdropFilter: 'blur(3px)',
        display: 'grid', placeItems: 'center',
      }}
    >
      <div
        onClick={e => e.stopPropagation()}
        className="pop-in"
        style={{
          width: nonBlocking ? 'min(380px, 100%)' : 380,
          maxHeight: nonBlocking ? 'min(70vh, 100%)' : undefined,
          pointerEvents: nonBlocking ? 'auto' : undefined,
          background: 'var(--surface-card)',
          borderRadius: 18,
          border: '1px solid var(--border-hairline)',
          boxShadow: 'var(--shadow-window)',
          overflow: nonBlocking ? 'auto' : 'hidden',
          display: 'flex',
          flexDirection: 'column',
        }}
      >
        {/* header */}
        <div className="row" style={{ justifyContent: 'space-between', padding: '18px 20px 14px', borderBottom: '1px solid var(--border-hairline)' }}>
          <span style={{ fontSize: 15, fontWeight: 700, letterSpacing: '-0.2px' }}>
            {title}
          </span>
          <IconBtn name="x" size={16} variant="bare" onClick={onCancel} />
        </div>

        {/* body */}
        <div className="col" style={{ gap: 10, padding: '16px 20px 20px' }}>
          <div style={{ fontSize: 12.5, color: 'var(--text-tertiary)', lineHeight: 1.5 }}>
            {message}
          </div>
          <div className="row gap8" style={{ justifyContent: 'flex-end', flexWrap: 'wrap', marginTop: 4 }}>
            <Btn variant="ghost" onClick={onCancel}>{cancelLabel ?? t('modals.cancel')}</Btn>
            {secondaryAction && <Btn onClick={secondaryAction.onClick}>{secondaryAction.label}</Btn>}
            <Btn variant={danger ? 'danger' : 'primary'} icon={confirmIcon ?? (danger ? 'trash-2' : 'check')} disabled={confirmDisabled} onClick={onConfirm}>{confirmLabel}</Btn>
          </div>
        </div>
      </div>
    </div>
  )
}
