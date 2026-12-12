import { useEffect, useMemo, useRef, useState } from 'react'
import { useTranslation } from 'react-i18next'
import { Icon } from '../Icon'
import { Btn, IconBtn, Segmented } from '../atoms'
import { PanelShell } from './PanelShell'
import { AutoModal, SearchSelect, type TargetOption } from './AutoModal'
import {
  automationDeleteSkill,
  automationDuplicateSkill,
  automationRollbackSkill,
  automationImportSkill,
  automationInstallSkill,
  automationListSkills,
  automationReadSkillFile,
  automationSetSkillEnabled,
  type Skill,
  type SkillRisk,
  type SkillScope,
} from '../../services/automation'
import {
  isBuiltinSkill,
  skillDisplayDescription,
  skillDisplayName,
  skillMatchesQuery,
} from '../../services/skillCatalog'

type SkillSourceFilter = 'all' | 'builtin' | 'custom'

export function SkillsPanel({
  onClose,
  targets,
  onChanged,
}: {
  onClose: () => void
  targets: TargetOption[]
  onChanged?: () => void
}) {
  const { t, i18n } = useTranslation()
  const lang = i18n.language || 'zh'
  const aliveRef = useRef(true)
  const [skills, setSkills] = useState<Skill[]>([])
  const [mode, setMode] = useState<'import' | 'install' | null>(null)
  const [filterTab, setFilterTab] = useState<SkillSourceFilter>('all')
  const [query, setQuery] = useState('')
  const [detail, setDetail] = useState<Skill | null>(null)
  const [duplicating, setDuplicating] = useState(false)
  const [actionError, setActionError] = useState<string | null>(null)

  const refresh = (notify = false) => {
    void automationListSkills()
      .then(list => {
        if (!aliveRef.current) return
        setSkills(list)
        if (notify) onChanged?.()
      })
      .catch(() => {
        if (aliveRef.current) setActionError(t('panels.skillActionFailed'))
      })
  }
  useEffect(() => {
    aliveRef.current = true
    refresh(false)
    return () => { aliveRef.current = false }
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [])

  const builtinCount = useMemo(() => skills.filter(isBuiltinSkill).length, [skills])
  const customCount = skills.length - builtinCount

  const visibleSkills = useMemo(() => {
    return skills.filter(s => {
      if (filterTab === 'builtin' && !isBuiltinSkill(s)) return false
      if (filterTab === 'custom' && isBuiltinSkill(s)) return false
      return skillMatchesQuery(s, query)
    })
  }, [skills, filterTab, query])

  const scopeChip = (s: Skill) =>
    s.scope === 'global'
      ? <span className="chip" style={{ background: 'color-mix(in srgb, var(--signal-blue) 14%, transparent)', color: 'var(--signal-blue)' }}>{t('panels.skillScopeGlobal')}</span>
      : <span className="chip" style={{ background: 'color-mix(in srgb, var(--signal-violet) 14%, transparent)', color: 'var(--signal-violet)' }}>{t('panels.skillScopeTarget')}</span>

  const riskChip = (risk: Skill['riskPolicy']) => {
    const map: Record<Skill['riskPolicy'], [string, string]> = {
      readonly: [t('panels.skillRiskReadonly'), 'var(--signal-green)'],
      readonlyPreferred: [t('panels.skillRiskReadonlyPreferred'), 'var(--text-tertiary)'],
      confirmedWrite: [t('panels.skillRiskConfirmedWrite'), 'var(--signal-amber)'],
    }
    const [label, color] = map[risk]
    return <span className="chip" style={{ background: `color-mix(in srgb, ${color} 14%, transparent)`, color }}>{label}</span>
  }

  const toggle = (s: Skill, enabled: boolean) => {
    setActionError(null)
    void automationSetSkillEnabled(s.id, enabled)
      .then(() => refresh(true))
      .catch(() => { if (aliveRef.current) setActionError(t('panels.skillActionFailed')) })
  }

  const remove = (s: Skill) => {
    if (isBuiltinSkill(s)) return
    if (!window.confirm(t('panels.skillDeleteConfirm', { name: skillDisplayName(s, lang) }))) return
    setActionError(null)
    void automationDeleteSkill(s.id)
      .then(() => {
        if (!aliveRef.current) return
        if (detail?.id === s.id) setDetail(null)
        refresh(true)
      })
      .catch(() => { if (aliveRef.current) setActionError(t('panels.skillActionFailed')) })
  }

  const duplicate = async (s: Skill) => {
    setDuplicating(true)
    setActionError(null)
    try {
      await automationDuplicateSkill(s.id)
      if (!aliveRef.current) return
      setDetail(null)
      setFilterTab('custom')
      refresh(true)
    } catch {
      if (aliveRef.current) setActionError(t('panels.skillActionFailed'))
    } finally {
      if (aliveRef.current) setDuplicating(false)
    }
  }

  return (
    <PanelShell icon="zap" title={t('panels.skillsTitle')} sub={t('panels.skillsSub')} onClose={onClose}>
      <div className="col gap8" style={{ padding: '10px 12px', borderBottom: '1px solid var(--border-hairline)' }}>
        <div className="row gap8">
          <Btn size="sm" variant="primary" style={{ flex: 1 }} onClick={() => setMode('import')}>{t('panels.skillImport')}</Btn>
          <Btn size="sm" variant="secondary" style={{ flex: 1 }} onClick={() => setMode('install')}>{t('panels.skillInstall')}</Btn>
        </div>
        <Segmented
          size="sm"
          value={filterTab}
          onChange={v => setFilterTab(v as SkillSourceFilter)}
          options={[
            { value: 'all', label: `${t('panels.skillFilterAll')} · ${skills.length}` },
            { value: 'builtin', label: `${t('panels.skillFilterBuiltin')} · ${builtinCount}` },
            { value: 'custom', label: `${t('panels.skillFilterCustom')} · ${customCount}` },
          ]}
        />
        <div className="row gap6" style={{ height: 30, padding: '0 10px', borderRadius: 8, background: 'var(--surface-sunken)', border: '1px solid var(--border-hairline)', color: 'var(--text-faint)' }}>
          <Icon name="search" size={12} />
          <input
            value={query}
            onChange={e => setQuery(e.target.value)}
            placeholder={t('panels.skillSearchPlaceholder')}
            style={{ flex: 1, minWidth: 0, border: 'none', outline: 'none', background: 'transparent', fontSize: 12, color: 'var(--text-primary)' }}
          />
          {query && (
            <button type="button" className="icon-btn bare" aria-label={t('panels.skillClearSearch')} style={{ width: 18, height: 18 }} onClick={() => setQuery('')}>
              <Icon name="x" size={11} />
            </button>
          )}
        </div>
        {actionError && !detail && (
          <div role="alert" style={{ fontSize: 11.5, color: 'var(--danger-fg)', padding: '4px 6px', borderRadius: 6, background: 'var(--danger-soft)' }}>
            {actionError}
          </div>
        )}
      </div>

      <div className="col grow" style={{ minHeight: 0, overflowY: 'auto', padding: 10, gap: 6 }}>
        {visibleSkills.length === 0 && (
          <div className="col" style={{ alignItems: 'center', padding: '30px 0', gap: 8, color: 'var(--text-faint)' }}>
            <Icon name="zap" size={22} />
            <span style={{ fontSize: 12.5 }}>{skills.length === 0 ? `${t('panels.skillImport')} / ${t('panels.skillInstall')}` : t('panels.skillNoMatch')}</span>
          </div>
        )}
        {visibleSkills.map(s => {
          const builtin = isBuiltinSkill(s)
          const title = skillDisplayName(s, lang)
          const desc = skillDisplayDescription(s, lang)
          const openDetail = () => { setActionError(null); setDetail(s) }
          return (
            <div key={s.id} className="row gap10" style={{ padding: '10px 12px', borderRadius: 10, background: 'var(--surface-card)', border: '1px solid var(--border-hairline)', opacity: s.enabled ? 1 : 0.55 }}>
              <div className="icon-badge" style={{ width: 34, height: 34, borderRadius: 9, background: 'var(--accent-soft)', color: 'var(--accent-primary)', cursor: 'pointer' }} onClick={openDetail}>
                <Icon name="zap" size={16} />
              </div>
              <div
                role="button"
                tabIndex={0}
                aria-label={title}
                className="col grow"
                style={{ minWidth: 0, gap: 2, cursor: 'pointer' }}
                onClick={openDetail}
                onKeyDown={e => { if (e.key === 'Enter' || e.key === ' ') { e.preventDefault(); openDetail() } }}
              >
                <div className="row gap6" style={{ minWidth: 0, flexWrap: 'wrap' }}>
                  <span className="ell" style={{ fontSize: 13, fontWeight: 600 }}>{title}</span>
                  <span className="chip mono">v{s.version}</span>
                  {builtin
                    ? <span className="chip" style={{ background: 'var(--accent-soft)', color: 'var(--accent-primary)' }}>{t('panels.skillBuiltin')}</span>
                    : scopeChip(s)}
                  {!builtin && (s.source.type === 'url'
                    ? <span className="chip" style={{ background: 'color-mix(in srgb, var(--signal-violet) 14%, transparent)', color: 'var(--signal-violet)' }}>{t('panels.skillSourceUrl')}</span>
                    : <span className="chip">{t('panels.skillSourceImport')}</span>)}
                </div>
                <span className="ell" style={{ fontSize: 10.5, color: 'var(--text-faint)' }}>{desc}</span>
                <div className="row gap6" style={{ marginTop: 2, flexWrap: 'wrap' }}>
                  {riskChip(s.riskPolicy)}
                  {s.slug && <span className="chip mono">/{s.slug}</span>}
                </div>
              </div>
              {!builtin && s.version > 1 && (
                <button type="button" className="btn sm" onClick={() => { if (window.confirm(t('panels.skillRollbackConfirm'))) void automationRollbackSkill(s.id, s.version).then(() => refresh(true)).catch(() => { if (aliveRef.current) setActionError(t('panels.skillRollbackFailed')) }) }}>
                  {t('panels.skillRollback')}
                </button>
              )}
              <button type="button" className={`toggle ${s.enabled ? 'on' : ''}`} aria-pressed={s.enabled} aria-label={t('panels.skillToggleEnabled', { name: title })} onClick={() => toggle(s, !s.enabled)}><span className="knob" /></button>
              {!builtin && <IconBtn name="trash-2" size={14} variant="bare" title={t('panels.skillDelete')} onClick={() => remove(s)} />}
            </div>
          )
        })}
      </div>

      {mode && <SkillFormModal mode={mode} targets={targets} onClose={() => setMode(null)} onDone={() => { setMode(null); refresh(true) }} />}

      {detail && (
        <AutoModal
          title={skillDisplayName(detail, lang)}
          onClose={() => setDetail(null)}
          footer={<>
            <Btn variant="secondary" disabled={duplicating} onClick={() => void duplicate(detail)}>{t('panels.skillDuplicate')}</Btn>
            <Btn variant="primary" onClick={() => setDetail(null)}>{t('panels.skillClose')}</Btn>
          </>}
        >
          <div className="row gap6" style={{ flexWrap: 'wrap' }}>
            {detail.slug && <span className="chip mono" style={{ background: 'var(--accent-soft)', color: 'var(--accent-primary)' }}>/{detail.slug}</span>}
            {isBuiltinSkill(detail)
              ? <span className="chip" style={{ background: 'var(--accent-soft)', color: 'var(--accent-primary)' }}>{t('panels.skillBuiltin')} · v{detail.version}</span>
              : <span className="chip mono">v{detail.version}</span>}
            {riskChip(detail.riskPolicy)}
            {detail.saveReport && (
              <span className="chip" style={{ background: 'color-mix(in srgb, var(--signal-green) 14%, transparent)', color: 'var(--signal-green)' }}>
                {t('panels.skillSaveReport')}
              </span>
            )}
          </div>
          {skillDisplayDescription(detail, lang) !== detail.promptTemplate && (
            <div style={{ fontSize: 12, color: 'var(--text-tertiary)', lineHeight: 1.5 }}>{skillDisplayDescription(detail, lang)}</div>
          )}
          <pre
            className="mono"
            style={{
              margin: 0,
              padding: '10px 12px',
              borderRadius: 8,
              background: 'var(--surface-sunken)',
              border: '1px solid var(--border-hairline)',
              fontSize: 11.5,
              lineHeight: 1.55,
              color: 'var(--text-secondary)',
              whiteSpace: 'pre-wrap',
              maxHeight: 340,
              overflowY: 'auto',
            }}
          >
            {detail.promptTemplate}
          </pre>
          {actionError && <span role="alert" style={{ fontSize: 11.5, color: 'var(--danger-fg)' }}>{actionError}</span>}
        </AutoModal>
      )}
    </PanelShell>
  )
}

function SkillFormModal({ mode, targets, onClose, onDone }: { mode: 'import' | 'install'; targets: TargetOption[]; onClose: () => void; onDone: () => void }) {
  const { t } = useTranslation()
  const [scope, setScope] = useState<SkillScope>('global')
  const [targetRef, setTargetRef] = useState('')
  const [body, setBody] = useState('')
  const [fileName, setFileName] = useState('')
  const [url, setUrl] = useState('')
  const [risk, setRisk] = useState<SkillRisk>('readonly')
  const [error, setError] = useState('')

  const pickFile = async () => {
    try {
      const { open } = await import('@tauri-apps/plugin-dialog')
      const picked = await open({ multiple: false, filters: [{ name: 'Skill', extensions: ['json', 'md'] }] })
      if (!picked || Array.isArray(picked)) return
      const text = await automationReadSkillFile(picked)
      setBody(text); setFileName(picked)
    } catch { /* fall through to manual paste */ }
  }

  const save = async () => {
    try {
      if (mode === 'import') await automationImportSkill(body, scope, targetRef || undefined, risk)
      else await automationInstallSkill(url, scope, targetRef || undefined, risk)
      onDone()
    } catch (e) {
      setError(String(e))
    }
  }

  const input = { width: '100%', height: 32, padding: '0 10px', borderRadius: 8, border: '1px solid var(--border-hairline)', background: 'var(--surface-sunken)', color: 'var(--text-primary)', fontSize: 12.5, outline: 'none' } as const
  const label = { fontSize: 11.5, fontWeight: 600, color: 'var(--text-secondary)' } as const

  return (
    <AutoModal title={mode === 'import' ? t('panels.skillImport') : t('panels.skillInstall')} onClose={onClose}
      footer={<>
        <Btn variant="secondary" onClick={onClose}>{t('panels.cancel')}</Btn>
        <Btn variant="primary" onClick={save}>{mode === 'import' ? t('panels.skillImport') : t('panels.skillInstall')}</Btn>
      </>}>
      <div className="col gap4">
        <span style={label}>{t('panels.skillScope')}</span>
        <Segmented size="sm" value={scope} onChange={v => setScope(v as SkillScope)}
          options={[{ value: 'global', label: t('panels.skillScopeGlobal') }, { value: 'target', label: t('panels.skillScopeTarget') }]} />
        {scope === 'target' && <SearchSelect options={targets} value={targetRef} onChange={setTargetRef} placeholder={t('panels.skillTargetPlaceholder')} />}
      </div>
      <div className="col gap4">
        <span style={label}>{t('panels.skillRisk')}</span>
        <Segmented size="sm" value={risk} onChange={v => setRisk(v as SkillRisk)}
          options={[
            { value: 'readonly', label: t('panels.skillRiskReadonly') },
            { value: 'readonlyPreferred', label: t('panels.skillRiskReadonlyPreferred') },
            { value: 'confirmedWrite', label: t('panels.skillRiskConfirmedWrite') },
          ]} />
      </div>
      {mode === 'import' ? (
        <div className="col gap4">
          <span style={label}>{t('panels.skillFileLabel')}</span>
          <div className="row gap8" style={{ padding: '10px 12px', borderRadius: 8, border: '1px solid var(--border-hairline)', background: 'var(--surface-sunken)', cursor: 'pointer' }}
            onClick={pickFile}>
            <Icon name="file-plus" size={15} style={{ color: 'var(--accent-primary)' }} />
            <span style={{ fontSize: 12.5, color: fileName ? 'var(--text-primary)' : 'var(--text-faint)' }}>{fileName || t('panels.skillFilePick')}</span>
          </div>
          <textarea rows={5} style={{ ...input, height: 110, paddingTop: 8 }} className="mono" value={body} onChange={e => setBody(e.target.value)} placeholder={t('panels.skillBodyPlaceholder')} />
        </div>
      ) : (
        <div className="col gap4">
          <span style={label}>{t('panels.skillUrlLabel')}</span>
          <input style={input} value={url} onChange={e => setUrl(e.target.value)} placeholder="https://…/skill.json" />
        </div>
      )}
      {error && <span role="alert" style={{ fontSize: 11, color: 'var(--danger-fg)' }}>{error}</span>}
    </AutoModal>
  )
}
