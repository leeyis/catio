import fs from 'node:fs'
import path from 'node:path'
import { describe, it, expect } from 'vitest'
import { render } from '@testing-library/react'
import { Icon, ICON_NAMES } from '../src/components/Icon'

const NEW_ICONS = [
  'pin',
  'rotate-ccw',
  'arrow-left-right',
  'bar-chart-2',
  'file-text',
  'panel-left-close',
  'file-plus',
] as const

function walkSourceFiles(dir: string): string[] {
  const out: string[] = []
  for (const entry of fs.readdirSync(dir, { withFileTypes: true })) {
    const full = path.join(dir, entry.name)
    if (entry.isDirectory()) out.push(...walkSourceFiles(full))
    else if (/\.(tsx|ts)$/.test(entry.name) && !/\.test\./.test(entry.name)) out.push(full)
  }
  return out
}

describe('Icon', () => {
  it('renders a known icon as svg with data-icon and without fallback', () => {
    const { container } = render(<Icon name="server" size={16} />)
    const svg = container.querySelector('svg')
    expect(svg).toBeTruthy()
    expect(svg?.getAttribute('data-icon')).toBe('server')
    expect(svg?.getAttribute('data-icon-fallback')).toBeNull()
  })

  it.each(NEW_ICONS)('renders real vector paths for newly added icon "%s"', (name) => {
    expect(ICON_NAMES).toContain(name)
    const { container } = render(<Icon name={name} size={16} />)
    const svg = container.querySelector('svg')
    expect(svg).toBeTruthy()
    expect(svg?.getAttribute('data-icon')).toBe(name)
    expect(svg?.getAttribute('data-icon-fallback')).toBeNull()
    expect(svg?.innerHTML).not.toBe('<circle cx="12" cy="12" r="10"/>')
  })

  it('marks unknown icon names with data-icon-fallback="true"', () => {
    const { container } = render(<Icon name="non-existent-icon-xyz" size={16} />)
    const svg = container.querySelector('svg')
    expect(svg).toBeTruthy()
    expect(svg?.getAttribute('data-icon')).toBe('non-existent-icon-xyz')
    expect(svg?.getAttribute('data-icon-fallback')).toBe('true')
  })

  it('defines every literal <Icon name="..."> referenced anywhere in src/', () => {
    const defined = new Set(ICON_NAMES)
    const srcDir = path.resolve(process.cwd(), 'src')
    const missing: string[] = []
    for (const file of walkSourceFiles(srcDir)) {
      const content = fs.readFileSync(file, 'utf8')
      for (const match of content.matchAll(/<Icon\b[^>]*\bname=(?:"([^"]+)"|'([^']+)')/g)) {
        const iconName = match[1] || match[2]
        if (iconName && !defined.has(iconName)) {
          missing.push(`${path.relative(process.cwd(), file)}: ${iconName}`)
        }
      }
    }
    expect(missing).toEqual([])
  })
})
