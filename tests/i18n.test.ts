import fs from 'node:fs'
import path from 'node:path'
import { describe, it, expect } from 'vitest'
import i18n from '../src/i18n'
import zh from '../src/i18n/zh.json'
import en from '../src/i18n/en.json'

interface LeafNode {
  type: string
  value: unknown
}

function collectNodes(
  obj: unknown,
  prefix = '',
  leaves = new Map<string, LeafNode>(),
  kinds = new Map<string, string>(),
): { leaves: Map<string, LeafNode>; kinds: Map<string, string> } {
  if (obj === null || typeof obj !== 'object' || Array.isArray(obj)) {
    const type = obj === null ? 'null' : Array.isArray(obj) ? 'array' : typeof obj
    if (prefix) {
      kinds.set(prefix, type)
      leaves.set(prefix, { type, value: obj })
    }
    return { leaves, kinds }
  }
  if (prefix) kinds.set(prefix, 'object')
  for (const [k, v] of Object.entries(obj as Record<string, unknown>)) {
    collectNodes(v, prefix ? `${prefix}.${k}` : k, leaves, kinds)
  }
  return { leaves, kinds }
}

function extractPlaceholders(text: string): string[] {
  const vars = new Set<string>()
  for (const m of text.matchAll(/\{\{\s*([^}\s]+)\s*\}\}/g)) {
    vars.add(m[1])
  }
  return [...vars].sort()
}

describe('i18n', () => {
  it('defaults to zh and switches to en', async () => {
    expect(i18n.language).toBe('zh')
    expect(i18n.t('common.newConnection')).toBe('新建连接')
    await i18n.changeLanguage('en')
    expect(i18n.t('common.newConnection')).toBe('New connection')
    await i18n.changeLanguage('zh')
  })

  it('keeps zh.json and en.json leaf keys, node types, and {{var}} placeholders strictly aligned with no empty/TODO strings', () => {
    const zhTree = collectNodes(zh)
    const enTree = collectNodes(en)

    const onlyInZh = [...zhTree.leaves.keys()].filter(k => !enTree.leaves.has(k))
    const onlyInEn = [...enTree.leaves.keys()].filter(k => !zhTree.leaves.has(k))
    expect(onlyInZh, `Keys only in zh.json: ${onlyInZh.join(', ')}`).toEqual([])
    expect(onlyInEn, `Keys only in en.json: ${onlyInEn.join(', ')}`).toEqual([])

    const typeMismatches: string[] = []
    for (const [pathKey, zhKind] of zhTree.kinds) {
      const enKind = enTree.kinds.get(pathKey)
      if (enKind && zhKind !== enKind) {
        typeMismatches.push(`${pathKey}: zh=${zhKind} vs en=${enKind}`)
      }
    }
    expect(typeMismatches).toEqual([])

    const placeholderMismatches: string[] = []
    const invalidValues: string[] = []
    for (const [pathKey, zhLeaf] of zhTree.leaves) {
      const enLeaf = enTree.leaves.get(pathKey)
      if (zhLeaf.type === 'string') {
        const zStr = String(zhLeaf.value)
        if (zStr.trim() === '' || /\bTODO\b/i.test(zStr)) {
          invalidValues.push(`zh.${pathKey} = ${JSON.stringify(zStr)}`)
        }
      }
      if (enLeaf && enLeaf.type === 'string') {
        const eStr = String(enLeaf.value)
        if (eStr.trim() === '' || /\bTODO\b/i.test(eStr)) {
          invalidValues.push(`en.${pathKey} = ${JSON.stringify(eStr)}`)
        }
      }
      if (zhLeaf.type === 'string' && enLeaf?.type === 'string') {
        const zVars = extractPlaceholders(String(zhLeaf.value))
        const eVars = extractPlaceholders(String(enLeaf.value))
        if (zVars.join(',') !== eVars.join(',')) {
          placeholderMismatches.push(`${pathKey}: zh=[${zVars.join(',')}] vs en=[${eVars.join(',')}]`)
        }
      }
    }

    expect(placeholderMismatches).toEqual([])
    expect(invalidValues).toEqual([])
  })

  it('static scan guard: every static literal t("...") call in src/ exists in both zh.json and en.json', () => {
    const zhTree = collectNodes(zh)
    const enTree = collectNodes(en)
    const srcRoot = path.resolve(process.cwd(), 'src')

    function walkTsFiles(dir: string, out: string[] = []): string[] {
      for (const entry of fs.readdirSync(dir, { withFileTypes: true })) {
        const full = path.join(dir, entry.name)
        if (entry.isDirectory()) {
          walkTsFiles(full, out)
        } else if (
          /\.(?:ts|tsx)$/.test(entry.name) &&
          !/\.(?:test|spec)\.(?:ts|tsx)$/.test(entry.name)
        ) {
          out.push(full)
        }
      }
      return out
    }

    const staticCallRe = /(?<![A-Za-z0-9_$.])(?:i18n\.)?t\(\s*(['"])([a-zA-Z][a-zA-Z0-9_-]*(?:\.[a-zA-Z0-9_-]+)+)\1(?:\s*,|\s*\))/g
    const missing: string[] = []

    for (const file of walkTsFiles(srcRoot)) {
      const rel = path.relative(process.cwd(), file)
      const content = fs.readFileSync(file, 'utf8')
      for (const m of content.matchAll(staticCallRe)) {
        const key = m[2]
        const inZh = zhTree.kinds.has(key)
        const inEn = enTree.kinds.has(key)
        if (!inZh || !inEn) {
          missing.push(`${rel}: ${key} (zh=${inZh}, en=${inEn})`)
        }
      }
    }

    expect(missing, `Missing i18n keys referenced in src/:\n${missing.join('\n')}`).toEqual([])
  })
})
