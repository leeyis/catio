import { useState } from 'react'
import { useTranslation } from 'react-i18next'
import { Btn, IconBtn } from '../atoms'
import { Icon } from '../Icon'
import { isServer, isTauri } from '../../services/transport'
import type { DbObjectType } from '../../services/db'

/** 对象管理操作（涵盖全部 13 项数据库/Schema/表管理命令）。 */
export type ObjectAdminOp =
  | 'drop'
  | 'rename'
  | 'truncate'
  | 'empty'
  | 'duplicate'
  | 'duplicateWithData'
  | 'vacuum'
  | 'createDatabase'
  | 'dropDatabase'
  | 'alterDatabase'
  | 'attachDatabase'
  | 'createSchema'
  | 'dropSchema'

export interface ObjectAdminExtra {
  charset?: string
  collation?: string
  owner?: string
  path?: string
  alias?: string
  readOnly?: boolean
  cascade?: boolean
  full?: boolean
  analyze?: boolean
}

export interface ObjectAdminModalProps {
  op: ObjectAdminOp
  objectType: DbObjectType
  schema?: string
  /** 目标对象名（破坏性操作的确认对象，rename/duplicate 的源对象）。 */
  name: string
  /**
   * 确认回调。保持向后兼容：`payload` 传主文本输入，`extra` 传附加表单字段。
   */
  onConfirm: (payload?: string, extra?: ObjectAdminExtra) => void
  onCancel: () => void
}

const inputBaseStyle: React.CSSProperties = {
  height: 34,
  padding: '0 12px',
  borderRadius: 9,
  fontSize: 13,
  background: 'var(--surface-sunken)',
  color: 'var(--text-primary)',
  outline: 'none',
}

/**
 * 危险/结构操作的统一二次确认弹窗。镜像 BroadcastConfirmModal 的遮罩 + pop-in 样式，
 * 不硬编码颜色（走 danger / accent 主题变量，主题切换正常）。
 */
export function ObjectAdminModal({ op, schema, name, onConfirm, onCancel }: ObjectAdminModalProps) {
  const { t } = useTranslation()
  const webOnlyServer = isServer() && !isTauri()
  const [text, setText] = useState(op === 'attachDatabase' && webOnlyServer ? ':memory:' : '')
  const [alias, setAlias] = useState('')
  const [charset, setCharset] = useState('')
  const [collation, setCollation] = useState('')
  const [owner, setOwner] = useState('')
  const [readOnly, setReadOnly] = useState(false)
  const [cascade, setCascade] = useState(false)
  const [vacuumFull, setVacuumFull] = useState(false)
  const [vacuumAnalyze, setVacuumAnalyze] = useState(true)

  const destructive =
    op === 'drop' ||
    op === 'truncate' ||
    op === 'empty' ||
    op === 'dropDatabase' ||
    op === 'dropSchema'
  const qualified = schema && !['createDatabase', 'dropDatabase', 'alterDatabase', 'attachDatabase', 'createSchema', 'dropSchema'].includes(op)
    ? `${schema}.${name}`
    : name

  const trimmed = text.trim()
  const enabled =
    destructive
      ? trimmed === name
      : op === 'vacuum'
        ? true
        : op === 'attachDatabase'
          ? trimmed.length > 0 && alias.trim().length > 0
          : op === 'rename'
            ? trimmed.length > 0 && trimmed !== name
            : op === 'alterDatabase'
              ? (trimmed.length > 0 && trimmed !== name) || charset.trim().length > 0 || collation.trim().length > 0 || owner.trim().length > 0
              : /* duplicate / duplicateWithData / createDatabase / createSchema */ trimmed.length > 0

  const title =
    op === 'drop' ? t('workbench.objAdmin.dropTitle', { name: qualified })
    : op === 'truncate' ? t('workbench.objAdmin.truncateTitle', { name: qualified })
    : op === 'empty' ? t('workbench.objAdmin.emptyTitle', { name: qualified })
    : op === 'rename' ? t('workbench.objAdmin.renameTitle', { name: qualified })
    : op === 'duplicate' ? t('workbench.objAdmin.duplicateTitle')
    : op === 'duplicateWithData' ? t('workbench.objAdmin.duplicateWithDataTitle')
    : op === 'vacuum' ? t('workbench.objAdmin.vacuumTitle', { name: qualified })
    : op === 'createDatabase' ? t('workbench.objAdmin.createDatabaseTitle')
    : op === 'dropDatabase' ? t('workbench.objAdmin.dropDatabaseTitle', { name })
    : op === 'alterDatabase' ? t('workbench.objAdmin.alterDatabaseTitle', { name })
    : op === 'attachDatabase' ? t('workbench.objAdmin.attachDatabaseTitle')
    : op === 'createSchema' ? t('workbench.objAdmin.createSchemaTitle')
    : t('workbench.objAdmin.dropSchemaTitle', { name })

  const inputLabel =
    op === 'rename' || op === 'alterDatabase' ? t('workbench.objAdmin.newNameLabel')
    : op === 'duplicate' || op === 'duplicateWithData' ? t('workbench.objAdmin.targetNameLabel')
    : op === 'createDatabase' ? t('workbench.objAdmin.dbNameLabel')
    : op === 'createSchema' ? t('workbench.objAdmin.schemaNameLabel')
    : op === 'attachDatabase' ? t('workbench.objAdmin.attachPathLabel')
    : t('workbench.objAdmin.typeToConfirm', { name })

  const warn =
    op === 'drop' ? t('workbench.objAdmin.dropWarn', { name: qualified })
    : op === 'truncate' ? t('workbench.objAdmin.truncateWarn', { name: qualified })
    : op === 'empty' ? t('workbench.objAdmin.emptyWarn', { name: qualified })
    : op === 'dropDatabase' ? t('workbench.objAdmin.dropDatabaseWarn', { name })
    : op === 'dropSchema' ? t('workbench.objAdmin.dropSchemaWarn', { name })
    : ''

  function confirm() {
    if (!enabled) return
    if (destructive) {
      if (op === 'dropSchema') {
        onConfirm(undefined, { cascade })
      } else {
        onConfirm(undefined)
      }
      return
    }
    if (op === 'vacuum') {
      onConfirm(undefined, { full: vacuumFull, analyze: vacuumAnalyze })
      return
    }
    if (op === 'attachDatabase') {
      onConfirm(trimmed, { path: trimmed, alias: alias.trim(), readOnly })
      return
    }
    if (op === 'createDatabase' || op === 'alterDatabase') {
      onConfirm(trimmed || undefined, {
        charset: charset.trim() || undefined,
        collation: collation.trim() || undefined,
        owner: owner.trim() || undefined,
      })
      return
    }
    onConfirm(trimmed)
  }

  const accentBorder = destructive ? 'var(--danger-border)' : 'var(--border-hairline)'

  return (
    <div data-modal-backdrop="true" onClick={onCancel}
      style={{ position: 'absolute', inset: 0, zIndex: 90,
        background: 'var(--backdrop-bg)', backdropFilter: 'blur(3px)',
        display: 'grid', placeItems: 'center' }}>
      <div onClick={e => e.stopPropagation()} className="pop-in"
        style={{ width: 460, maxWidth: 'calc(100vw - 48px)', background: 'var(--surface-card)', borderRadius: 18,
          border: `1px solid ${accentBorder}`, boxShadow: 'var(--shadow-window)', overflow: 'hidden',
          display: 'flex', flexDirection: 'column' }}>
        {/* 标题栏 */}
        <div className="row" style={{ justifyContent: 'space-between', padding: '18px 20px 14px', borderBottom: '1px solid var(--border-hairline)' }}>
          <span className="row gap8" style={{ fontSize: 15, fontWeight: 700, letterSpacing: '-0.2px', color: destructive ? 'var(--danger-fg)' : undefined }}>
            {destructive && <Icon name="alert-triangle" size={16} />}
            {title}
          </span>
          <IconBtn name="x" size={16} variant="bare" onClick={onCancel} />
        </div>

        {/* 主体 */}
        <div className="col" style={{ gap: 12, padding: '16px 20px 18px' }}>
          {warn && (
            <div className="row gap8" style={{ padding: '10px 12px', borderRadius: 10, background: 'var(--danger-soft)', border: '1px solid var(--danger-border)', color: 'var(--danger-fg)', fontSize: 12.5, lineHeight: 1.5 }}>
              <Icon name="alert-triangle" size={14} style={{ flex: 'none', marginTop: 1 }} />
              <span>{warn}</span>
            </div>
          )}

          {op === 'vacuum' ? (
            <div className="col" style={{ gap: 10 }}>
              <span style={{ fontSize: 12.5, color: 'var(--text-secondary)' }}>
                {t('workbench.objAdmin.vacuumConfirm', { name: qualified })}
              </span>
              <label className="db-check-toggle">
                <input type="checkbox" checked={vacuumFull} onChange={e => setVacuumFull(e.target.checked)} />
                <span className="db-check-box" aria-hidden="true">{vacuumFull && <Icon name="check" size={10} />}</span>
                <span>{t('workbench.objAdmin.vacuumFull')}</span>
              </label>
              <label className="db-check-toggle">
                <input type="checkbox" checked={vacuumAnalyze} onChange={e => setVacuumAnalyze(e.target.checked)} />
                <span className="db-check-box" aria-hidden="true">{vacuumAnalyze && <Icon name="check" size={10} />}</span>
                <span>{t('workbench.objAdmin.vacuumAnalyze')}</span>
              </label>
            </div>
          ) : (
            <div className="col" style={{ gap: 6 }}>
              <span style={{ fontSize: 11.5, fontWeight: 600, color: 'var(--text-tertiary)' }}>{inputLabel}</span>
              <input data-testid="obj-admin-input" value={text} onChange={e => setText(e.target.value)} autoFocus
                onKeyDown={e => { if (e.key === 'Enter') confirm() }}
                style={{ ...inputBaseStyle, border: `1px solid ${enabled ? 'var(--accent-primary)' : accentBorder}` }} />
            </div>
          )}

          {op === 'attachDatabase' && (
            <>
              {webOnlyServer && (
                <div className="row gap6" style={{ fontSize: 11.5, color: 'var(--text-tertiary)' }}>
                  <Icon name="info" size={13} style={{ flex: 'none' }} />
                  <span>{t('workbench.objAdmin.attachWebHint')}</span>
                </div>
              )}
              <div className="col" style={{ gap: 6 }}>
                <span style={{ fontSize: 11.5, fontWeight: 600, color: 'var(--text-tertiary)' }}>{t('workbench.objAdmin.attachAliasLabel')}</span>
                <input data-testid="obj-admin-alias" value={alias} onChange={e => setAlias(e.target.value)}
                  placeholder="archive"
                  onKeyDown={e => { if (e.key === 'Enter') confirm() }}
                  style={{ ...inputBaseStyle, border: '1px solid var(--border-hairline)' }} />
              </div>
              <label className="db-check-toggle">
                <input type="checkbox" checked={readOnly} onChange={e => setReadOnly(e.target.checked)} />
                <span className="db-check-box" aria-hidden="true">{readOnly && <Icon name="check" size={10} />}</span>
                <span>{t('workbench.objAdmin.attachReadOnly')}</span>
              </label>
            </>
          )}

          {(op === 'createDatabase' || op === 'alterDatabase') && (
            <div className="row gap8">
              <div className="col grow" style={{ gap: 5 }}>
                <span style={{ fontSize: 11, fontWeight: 600, color: 'var(--text-tertiary)' }}>{t('workbench.objAdmin.dbCharsetLabel')}</span>
                <input value={charset} onChange={e => setCharset(e.target.value)} placeholder="utf8mb4 / UTF8"
                  style={{ ...inputBaseStyle, border: '1px solid var(--border-hairline)' }} />
              </div>
              <div className="col grow" style={{ gap: 5 }}>
                <span style={{ fontSize: 11, fontWeight: 600, color: 'var(--text-tertiary)' }}>{t('workbench.objAdmin.dbCollationLabel')}</span>
                <input value={collation} onChange={e => setCollation(e.target.value)} placeholder="utf8mb4_unicode_ci"
                  style={{ ...inputBaseStyle, border: '1px solid var(--border-hairline)' }} />
              </div>
              <div className="col grow" style={{ gap: 5 }}>
                <span style={{ fontSize: 11, fontWeight: 600, color: 'var(--text-tertiary)' }}>{t('workbench.objAdmin.dbOwnerLabel')}</span>
                <input value={owner} onChange={e => setOwner(e.target.value)} placeholder="postgres"
                  style={{ ...inputBaseStyle, border: '1px solid var(--border-hairline)' }} />
              </div>
            </div>
          )}

          {op === 'dropSchema' && (
            <label className="db-check-toggle">
              <input type="checkbox" checked={cascade} onChange={e => setCascade(e.target.checked)} />
              <span className="db-check-box" aria-hidden="true">{cascade && <Icon name="check" size={10} />}</span>
              <span>{t('workbench.objAdmin.dropSchemaCascade')}</span>
            </label>
          )}

          <div className="row" style={{ justifyContent: 'flex-end', gap: 8, marginTop: 2 }}>
            <Btn testId="obj-admin-cancel" variant="ghost" onClick={onCancel}>{t('workbench.objAdmin.cancel')}</Btn>
            <Btn testId="obj-admin-confirm" variant={destructive ? 'danger' : 'primary'} onClick={confirm}
              disabled={!enabled} style={!enabled ? { opacity: 0.5, cursor: 'not-allowed' } : undefined}>
              {t('workbench.objAdmin.confirm')}
            </Btn>
          </div>
        </div>
      </div>
    </div>
  )
}
