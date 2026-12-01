import { useTranslation } from 'react-i18next'
import type { TFunction } from 'i18next'
import type { AgentToolCall } from '../../services/agentRuntime'
import { Icon } from '../Icon'
import './AgentToolCard.css'

function readReceipt(call: AgentToolCall) {
  const text = call.finalTerminalReceipt ?? call.result
  if (call.name !== 'terminal_exec' || !text) return
  try {
    const value = JSON.parse(text)
    if (typeof value?.output !== 'string' || !['completed', 'streaming', 'timeout', 'closed', 'unsupported', 'blocked', 'denied'].includes(value.captureStatus)) return
    return {
      capture: String(value.captureStatus), output: String(value.output), truncated: value.truncated === true,
      code: value.captureStatus === 'completed' && Number.isInteger(value.exitCode) ? Number(value.exitCode) : undefined,
    }
  } catch { return }
}

function describeStatus(call: AgentToolCall, receipt: ReturnType<typeof readReceipt>, translate: TFunction) {
  const capture = receipt?.capture
  const code = receipt?.code
  if (code !== undefined) {
    const detail = translate('panels.receiptExit', { code })
    const status = translate(code === 0 ? 'panels.fileStatus_succeeded' : 'panels.fileStatus_failed')
    return { icon: code === 0 ? 'check' : 'x', label: `${status} · ${detail}`, detail }
  }
  let icon = 'alert-triangle'
  let label: string
  if (capture === 'streaming' || capture === 'timeout') label = translate('panels.receiptSample')
  else if (capture === 'closed' || capture === 'completed') label = translate('panels.receiptUnknown')
  else {
    const status = capture ?? call.status
    switch (status) {
      case undefined: icon = 'clock'; label = translate('panels.receiptWaiting'); break
      case 'success':
      case 'succeeded':
        if (call.name === 'terminal_exec') label = translate('panels.receiptUnknown')
        else { icon = 'check'; label = translate('panels.fileStatus_succeeded') }
        break
      case 'failed': icon = 'x'; label = translate('panels.fileStatus_failed'); break
      case 'denied': case 'blocked': case 'cancelled': case 'unsupported': label = translate(`panels.fileStatus_${status}`); break
      default: label = translate(call.name === 'terminal_exec' ? 'panels.receiptUnknown' : 'panels.taskUnknown')
    }
  }
  return { icon, label, detail: label }
}

export function AgentToolCard({ call }: { call: AgentToolCall }) {
  const { t } = useTranslation()
  const receipt = readReceipt(call)
  const state = describeStatus(call, receipt, t)
  const input = call.input
  const command = call.name === 'terminal_exec' ? (typeof input === 'string' ? input :
    input && typeof input === 'object' && 'command' in input && typeof input.command === 'string' ? input.command : undefined) : undefined
  const inputText = command ?? (typeof input === 'string' ? input : JSON.stringify(input, null, 2))
  const inputLabel = t(command === undefined ? 'panels.receiptInput' : 'panels.receiptCommand')
  const output = receipt?.output ?? call.result?.slice(0, 300)
  const truncated = receipt ? receipt.truncated : (call.result?.length ?? 0) > 300
  const outputLabel = t('panels.receiptOutput')
  return (
    <details className="agent-tool-card">
      <summary>
        <span className={`agent-tool-status ${state.icon}`} role="img" aria-label={state.label} title={state.label}>
          <Icon name={state.icon} size={14} stroke={2.4} />
        </span>
        <span className="mono agent-tool-title">{command || call.name || call.id}</span>
        <Icon name="chevron-right" size={12} className="agent-tool-chevron" />
      </summary>
      <div className="agent-tool-body">
        {inputText !== undefined && <>
          <div className="agent-tool-caption">{inputLabel}</div>
          <pre className="mono agent-tool-input" aria-label={inputLabel}>{inputText}</pre>
        </>}
        <div className="agent-tool-caption">{outputLabel}<span>{state.detail}</span></div>
        {output ? <pre className="mono agent-tool-output" role="region" aria-label={outputLabel} tabIndex={0}>{output}</pre> :
          output === '' && <span className="agent-tool-note">{t('panels.receiptEmpty')}</span>}
        {truncated && <span className="agent-tool-note">{t('panels.receiptTruncated')}</span>}
      </div>
    </details>
  )
}
