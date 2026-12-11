import { describe, it, expect } from 'vitest'
import {
  createAltTapDetector,
  historySuggestAriaPressed,
  historySuggestButtonStyle,
  historySuggestTitleKey,
  isHistorySuggestMode,
  nextHistorySuggestMode,
  type AltTapKeyEvent,
} from './historySuggestMode'

function keyEv(type: 'keydown' | 'keyup', key: string, mods: Partial<AltTapKeyEvent> = {}): AltTapKeyEvent {
  return {
    type,
    key,
    ctrlKey: false,
    metaKey: false,
    shiftKey: false,
    repeat: false,
    isComposing: false,
    ...mods,
  }
}

describe('historySuggestMode helpers', () => {
  it('cycles through live -> onDemand -> off -> live', () => {
    expect(nextHistorySuggestMode('live')).toBe('onDemand')
    expect(nextHistorySuggestMode('onDemand')).toBe('off')
    expect(nextHistorySuggestMode('off')).toBe('live')
  })

  it('validates mode values and maps title/aria/style per state', () => {
    expect(isHistorySuggestMode('live')).toBe(true)
    expect(isHistorySuggestMode('onDemand')).toBe(true)
    expect(isHistorySuggestMode('off')).toBe(true)
    expect(isHistorySuggestMode('unknown')).toBe(false)

    expect(historySuggestTitleKey('live')).toBe('workbench.historySuggestLive')
    expect(historySuggestTitleKey('onDemand')).toBe('workbench.historySuggestOnDemand')
    expect(historySuggestTitleKey('off')).toBe('workbench.historySuggestOff')

    expect(historySuggestAriaPressed('live')).toBe(true)
    expect(historySuggestAriaPressed('onDemand')).toBe('mixed')
    expect(historySuggestAriaPressed('off')).toBe(false)

    expect(historySuggestButtonStyle('live').background).toBe('var(--accent-soft)')
    expect(historySuggestButtonStyle('onDemand').border).toContain('dashed')
    expect(historySuggestButtonStyle('off').color).toBe('var(--text-faint)')
  })
})

describe('createAltTapDetector', () => {
  it('triggers on a clean solo Alt/⌥ keydown + keyup', () => {
    const det = createAltTapDetector()
    expect(det.onKeyEvent(keyEv('keydown', 'Alt'))).toBe(false)
    expect(det.onKeyEvent(keyEv('keyup', 'Alt'))).toBe(true)
    // Subsequent keyup without keydown does not re-trigger
    expect(det.onKeyEvent(keyEv('keyup', 'Alt'))).toBe(false)
  })

  it('tolerates key-repeat while holding only Alt before releasing', () => {
    const det = createAltTapDetector()
    expect(det.onKeyEvent(keyEv('keydown', 'Alt'))).toBe(false)
    expect(det.onKeyEvent(keyEv('keydown', 'Alt', { repeat: true }))).toBe(false)
    expect(det.onKeyEvent(keyEv('keyup', 'Alt'))).toBe(true)
  })

  it('ignores Alt combinations such as Alt+B, Alt+Tab, Ctrl+Alt, Shift+Alt, and AltGraph', () => {
    const det = createAltTapDetector()
    // Alt + b (readline backward-word)
    det.onKeyEvent(keyEv('keydown', 'Alt'))
    det.onKeyEvent(keyEv('keydown', 'b'))
    det.onKeyEvent(keyEv('keyup', 'b'))
    expect(det.onKeyEvent(keyEv('keyup', 'Alt'))).toBe(false)

    // Ctrl + Alt
    det.onKeyEvent(keyEv('keydown', 'Control', { ctrlKey: true }))
    det.onKeyEvent(keyEv('keydown', 'Alt', { ctrlKey: true }))
    expect(det.onKeyEvent(keyEv('keyup', 'Alt', { ctrlKey: true }))).toBe(false)

    // Alt + Shift
    det.onKeyEvent(keyEv('keydown', 'Alt'))
    det.onKeyEvent(keyEv('keydown', 'Shift', { shiftKey: true }))
    expect(det.onKeyEvent(keyEv('keyup', 'Alt'))).toBe(false)

    // AltGraph (European keyboard third-level shift)
    det.onKeyEvent(keyEv('keydown', 'AltGraph'))
    expect(det.onKeyEvent(keyEv('keyup', 'AltGraph'))).toBe(false)
  })

  it('cancels a pending tap on reset (blur/mousedown) or IME composition', () => {
    const det = createAltTapDetector()
    det.onKeyEvent(keyEv('keydown', 'Alt'))
    det.reset()
    expect(det.onKeyEvent(keyEv('keyup', 'Alt'))).toBe(false)

    det.onKeyEvent(keyEv('keydown', 'Alt', { isComposing: true }))
    expect(det.onKeyEvent(keyEv('keyup', 'Alt'))).toBe(false)
  })
})
