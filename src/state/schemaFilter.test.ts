import { describe, it, expect, beforeEach } from 'vitest'
import { readHiddenSchemas, writeHiddenSchemas, filterSchemasByWhitelist, resolveVisibleSchemas } from './schemaFilter'

describe('state/schemaFilter', () => {
  beforeEach(() => localStorage.clear())

  it('defaults to nothing hidden for an unknown connection', () => {
    expect(readHiddenSchemas('conn-x')).toEqual([])
  })

  it('persists and reads back hidden schemas per connection', () => {
    writeHiddenSchemas('conn-a', ['esales', 'mes'])
    expect(readHiddenSchemas('conn-a')).toEqual(['esales', 'mes'])
    // isolated per connection key
    expect(readHiddenSchemas('conn-b')).toEqual([])
  })

  it('clearing (empty set) removes the entry', () => {
    writeHiddenSchemas('conn-a', ['esales'])
    writeHiddenSchemas('conn-a', [])
    expect(readHiddenSchemas('conn-a')).toEqual([])
    expect(localStorage.getItem('catio-hidden-schemas')).toBe('{}')
  })

  it('tolerates corrupt storage', () => {
    localStorage.setItem('catio-hidden-schemas', 'not json{')
    expect(readHiddenSchemas('conn-a')).toEqual([])
  })

  it('applies connection-level whitelist regexes first and tree funnel hidden set on top', () => {
    const all = [
      { name: 'commerce' },
      { name: 'reporting' },
      { name: 'pg_catalog' },
      { name: 'information_schema' },
    ]
    expect(filterSchemasByWhitelist(all.map(s => s.name), ['^(commerce|reporting)$'])).toEqual([
      'commerce',
      'reporting',
    ])
    // Invalid regex does not crash and is ignored safely
    expect(filterSchemasByWhitelist(all.map(s => s.name), ['[unclosed', '^commerce$'])).toEqual(['commerce'])

    const resolved = resolveVisibleSchemas(all, ['^(commerce|reporting)$'], new Set(['reporting']))
    expect(resolved.whitelisted.map(s => s.name)).toEqual(['commerce', 'reporting'])
    expect(resolved.visible.map(s => s.name)).toEqual(['commerce'])
  })
})
