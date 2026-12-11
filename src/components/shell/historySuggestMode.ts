import type React from 'react'

/**
 * Three-state terminal command suggestion mode:
 * - `live`: show candidates/ghost live while typing (实时指令提示)
 * - `onDemand`: quiet while typing; single-tap Alt / ⌥ shows candidates on demand (按需指令提示(单击Alt/⌥))
 * - `off`: suggestions completely disabled (关闭指令提示)
 */
export type HistorySuggestMode = 'live' | 'onDemand' | 'off'

export function isHistorySuggestMode(value: unknown): value is HistorySuggestMode {
  return value === 'live' || value === 'onDemand' || value === 'off'
}

export function nextHistorySuggestMode(mode: HistorySuggestMode): HistorySuggestMode {
  if (mode === 'live') return 'onDemand'
  if (mode === 'onDemand') return 'off'
  return 'live'
}

export function historySuggestTitleKey(mode: HistorySuggestMode): string {
  if (mode === 'off') return 'workbench.historySuggestOff'
  if (mode === 'onDemand') return 'workbench.historySuggestOnDemand'
  return 'workbench.historySuggestLive'
}

export function historySuggestAriaPressed(mode: HistorySuggestMode): boolean | 'mixed' {
  if (mode === 'live') return true
  if (mode === 'onDemand') return 'mixed'
  return false
}

export function historySuggestButtonStyle(mode: HistorySuggestMode): React.CSSProperties {
  if (mode === 'live') {
    return {
      color: 'var(--accent-primary)',
      background: 'var(--accent-soft)',
      opacity: 1,
    }
  }
  if (mode === 'onDemand') {
    return {
      color: 'var(--accent-primary)',
      background: 'transparent',
      border: '1px dashed color-mix(in srgb, var(--accent-primary) 55%, transparent)',
      opacity: 0.95,
    }
  }
  return {
    color: 'var(--text-faint)',
    background: undefined,
    opacity: 0.65,
  }
}

export interface AltTapKeyEvent {
  type: string
  key: string
  ctrlKey: boolean
  metaKey: boolean
  shiftKey: boolean
  repeat?: boolean
  isComposing?: boolean
}

export interface AltTapDetector {
  /** Feed keydown/keyup events; returns `true` only on a clean solo Alt/⌥ keyup. */
  onKeyEvent(ev: AltTapKeyEvent): boolean
  /** Cancel any in-flight tap (e.g., on window blur, mouse click, or mode switch). */
  reset(): void
}

/**
 * Distinguishes a clean solo Alt / Option (⌥) tap from Alt shortcuts (Alt+B, Alt+F,
 * Alt+Tab, Ctrl+Alt+..., Shift+Alt, macOS ⌥+key composition, Alt+click).
 */
export function createAltTapDetector(): AltTapDetector {
  let pending = false
  return {
    onKeyEvent(ev) {
      if (ev.type === 'keydown') {
        if (ev.key === 'Alt') {
          if (!ev.ctrlKey && !ev.metaKey && !ev.shiftKey && !ev.isComposing) {
            if (!ev.repeat) pending = true
          } else {
            pending = false
          }
        } else {
          pending = false
        }
        return false
      }
      if (ev.type === 'keyup') {
        if (ev.key === 'Alt') {
          const triggered = pending && !ev.ctrlKey && !ev.metaKey && !ev.shiftKey
          pending = false
          return triggered
        }
      }
      return false
    },
    reset() {
      pending = false
    },
  }
}
