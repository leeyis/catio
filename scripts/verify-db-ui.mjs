#!/usr/bin/env node
/**
 * Deterministic Playwright UI verification harness for Catio <-> DBX Phase 0-2.
 *
 * Usage:
 *   node scripts/verify-db-ui.mjs [--mode=server|desktop] [--suite=base|wave0-conn|...|all] [--screenshots=/abs/dir]
 *
 * Launches `vite preview --port 0` on an ephemeral localhost port, intercepts `/api/invoke` + `/ws`
 * (server mode) or injects `window.__TAURI_INTERNALS__` (desktop mode), and runs machine-verifiable
 * assertions across Dawn / Amber / Grove themes x 1440x900 & 1280x800 viewports.
 */

import { spawn } from 'node:child_process'
import fs from 'node:fs'
import path from 'node:path'
import process from 'node:process'
import { chromium } from 'playwright-core'

const VALID_MODES = new Set(['server', 'desktop'])
const VALID_SUITES = new Set([
  'base',
  'wave0',
  'wave0-conn',
  'wave0-ro',
  'wave1',
  'wave1-grid',
  'wave1-sql',
  'wave1-workspace',
  'wave2',
  'wave2-meta',
  'wave2-struct',
  'wave2-diff',
  'wave2-jobs',
  'wave2-compare',
  'wave2-io',
  'wave2-transfer',
  'all',
])

function parseArgs(argv) {
  let mode = 'server'
  let suite = 'base'
  let screenshotsDir = null
  for (const arg of argv) {
    if (arg.startsWith('--mode=')) mode = arg.slice('--mode='.length)
    else if (arg.startsWith('--suite=')) suite = arg.slice('--suite='.length)
    else if (arg.startsWith('--screenshots=')) screenshotsDir = arg.slice('--screenshots='.length)
  }
  if (!VALID_MODES.has(mode)) {
    throw new Error(`Invalid --mode="${mode}". Expected server|desktop.`)
  }
  if (!VALID_SUITES.has(suite)) {
    throw new Error(`Invalid --suite="${suite}". Valid suites: ${[...VALID_SUITES].join(', ')}`)
  }
  return { mode, suite, screenshotsDir }
}

function findBrowserExecutable() {
  const envExe = process.env.CATIO_PLAYWRIGHT_EXECUTABLE
  if (envExe && fs.existsSync(envExe)) return envExe
  const candidates =
    process.platform === 'darwin'
      ? [
          '/Applications/Google Chrome.app/Contents/MacOS/Google Chrome',
          '/Applications/Microsoft Edge.app/Contents/MacOS/Microsoft Edge',
          '/Applications/Chromium.app/Contents/MacOS/Chromium',
        ]
      : process.platform === 'win32'
        ? [
            'C:\\Program Files\\Google\\Chrome\\Application\\chrome.exe',
            'C:\\Program Files (x86)\\Google\\Chrome\\Application\\chrome.exe',
            'C:\\Program Files (x86)\\Microsoft\\Edge\\Application\\msedge.exe',
            'C:\\Program Files\\Microsoft\\Edge\\Application\\msedge.exe',
          ]
        : [
            '/usr/bin/google-chrome',
            '/usr/bin/google-chrome-stable',
            '/usr/bin/chromium',
            '/usr/bin/chromium-browser',
            '/usr/bin/microsoft-edge',
          ]
  return candidates.find(p => fs.existsSync(p)) ?? null
}

async function launchBrowser() {
  const executablePath = findBrowserExecutable()
  if (executablePath) {
    return chromium.launch({ executablePath, headless: true })
  }
  const channels = ['chrome', 'msedge', undefined]
  let lastErr = null
  for (const channel of channels) {
    try {
      return await chromium.launch({ ...(channel ? { channel } : {}), headless: true })
    } catch (err) {
      lastErr = err
    }
  }
  throw new Error(`Failed to launch Chromium/Chrome/Edge: ${lastErr?.message ?? lastErr}`)
}

function startVitePreview() {
  const distIndex = path.resolve(process.cwd(), 'dist/index.html')
  if (!fs.existsSync(distIndex)) {
    throw new Error('dist/index.html not found — run `npm run build` before scripts/verify-db-ui.mjs')
  }
  const viteBin = path.resolve(
    process.cwd(),
    'node_modules/.bin',
    process.platform === 'win32' ? 'vite.cmd' : 'vite',
  )
  const child = spawn(viteBin, ['preview', '--host', '127.0.0.1', '--port', '0'], {
    cwd: process.cwd(),
    stdio: ['ignore', 'pipe', 'pipe'],
  })

  return new Promise((resolve, reject) => {
    let stdout = ''
    let stderr = ''
    const timer = setTimeout(() => {
      child.kill('SIGTERM')
      reject(new Error(`Timed out waiting for vite preview.\nstdout: ${stdout}\nstderr: ${stderr}`))
    }, 15000)

    const onData = (chunk) => {
      const text = chunk.toString('utf8')
      stdout += text
      // Strip ANSI escapes before matching URL
      const clean = stdout.replace(/\u001b\[[0-9;]*m/g, '')
      const m = clean.match(/https?:\/\/127\.0\.0\.1:\d+\/?/)
      if (m) {
        clearTimeout(timer)
        resolve({ url: m[0].replace(/\/$/, ''), child })
      }
    }
    child.stdout.on('data', onData)
    child.stderr.on('data', chunk => { stderr += chunk.toString('utf8') })
    child.on('exit', code => {
      clearTimeout(timer)
      reject(new Error(`vite preview exited early (${code}).\nstdout: ${stdout}\nstderr: ${stderr}`))
    })
  })
}

const FULL_PG_CAPS = {
  querySessions: true,
  writable: true,
  transactions: true,
  schemas: true,
  sqlConsole: true,
  er: true,
  structureEdit: true,
  views: true,
  functions: true,
  mtls: true,
  nativeDdl: true,
  tableDesigner: true,
  sqliteRebuild: false,
  constraints: true,
  partitions: true,
  sequences: true,
  materializedViews: true,
  triggers: true,
  schemaDiff: true,
  dataCompare: true,
  structureTransfer: true,
  explainPlan: true,
  streamingExport: true,
  largeValueChunks: true,
  rowIdentity: true,
}

const SEED_GROUPS = [{ id: 'grp-prod', name: 'Production' }]
const SEED_DB_PROFILES = [
  {
    id: 'db-prod-pg',
    name: 'prod-orders-pg',
    dbType: 'postgres',
    engineId: 'postgres',
    host: '10.0.1.10',
    port: 5432,
    user: 'app_ro',
    database: 'orders',
    group: 'grp-prod',
    ssl: true,
  },
  {
    id: 'db-staging-mysql',
    name: 'staging-billing-mysql',
    dbType: 'mysql',
    engineId: 'mysql',
    host: '10.0.1.20',
    port: 3306,
    user: 'billing',
    database: 'billing',
    group: 'grp-prod',
  },
  {
    id: 'db-mem-sqlite',
    name: 'scratch-sqlite',
    dbType: 'sqlite',
    engineId: 'sqlite',
    host: ':memory:',
    port: 0,
    user: '',
  },
]
const SEED_HOST_PROFILES = [
  {
    id: 'host-bastion-1',
    name: 'prod-bastion',
    host: '10.0.0.1',
    port: 22,
    user: 'ops',
    auth: 'key',
    proto: 'ssh',
    group: 'grp-prod',
  },
]

function createRpcHandler() {
  const stores = {
    connections: [...SEED_HOST_PROFILES],
    'db-connections': [...SEED_DB_PROFILES],
    'vnc-connections': [],
    'rdp-connections': [],
    'tunnel-connections': [],
    groups: [...SEED_GROUPS],
    'connection-favorites': [],
    snippets: [],
    history: [],
    conversations: [],
  }

  return function handleRpc(cmd, args = {}) {
    switch (cmd) {
      case 'auth_me':
        return {
          user: { id: 1, username: 'admin', isAdmin: true, createdAt: 1700000000 },
          needsBootstrap: false,
        }
      case 'installation_settings':
        return { defaultTheme: 'dawn', credentialStorageEnabled: true }
      case 'store_list':
        return stores[args.store] ?? []
      case 'store_set': {
        const list = stores[args.store] ?? []
        stores[args.store] = [...list.filter(x => x.id !== args.itemId), args.payload]
        return null
      }
      case 'store_delete': {
        stores[args.store] = (stores[args.store] ?? []).filter(x => x.id !== args.itemId)
        return null
      }
      case 'store_clear':
        stores[args.store] = []
        return null
      case 'secret_recall':
        return { secret: 'mock-demo-secret' }
      case 'secret_remember':
      case 'secret_forget':
        return null
      case 'list_serial_ports':
        return ['/dev/ttyUSB0']
      case 'db_jdbc_driver_status':
        return { installed: true, downloadable: false, fileName: 'mock-driver.jar', jars: [], driversDir: '' }
      case 'db_connect':
        return {
          connId: 'conn-pg-1',
          version: 'PostgreSQL 16.2',
          capabilities: FULL_PG_CAPS,
        }
      case 'db_test_connection':
        return { version: 'PostgreSQL 16.2', latencyMs: 4 }
      case 'db_disconnect':
        return null
      case 'db_schema_catalog':
        return {
          namespaces: ['public', 'reporting'],
          defaultNamespace: 'public',
          defaultNamespaceError: null,
        }
      case 'db_schema_namespace': {
        const schema = args.schema || 'public'
        return {
          name: schema,
          tables:
            schema === 'public'
              ? [
                  { name: 'orders', kind: 'table', rowsEstimate: 128420 },
                  { name: 'customers', kind: 'table', rowsEstimate: 24180 },
                  { name: 'v_daily_revenue', kind: 'view', rowsEstimate: null },
                ]
              : [{ name: 'monthly_rollup', kind: 'table', rowsEstimate: 480 }],
          functions: schema === 'public' ? ['calc_total'] : [],
          functionsError: null,
        }
      }
      case 'db_schema':
        return [
          ['public', [{ name: 'orders', kind: 'table', rowsEstimate: 128420 }]],
          ['reporting', [{ name: 'monthly_rollup', kind: 'table', rowsEstimate: 480 }]],
        ]
      case 'db_table_structure':
        return {
          comment: 'Primary order ledger',
          columns: [
            { name: 'id', typeName: 'bigint', nullable: false, default: null, key: 'PK', comment: 'Order ID' },
            { name: 'customer_id', typeName: 'bigint', nullable: false, default: null, key: 'FK', comment: 'Customer FK' },
            { name: 'status', typeName: 'text', nullable: false, default: "'paid'", key: '', comment: 'Order status' },
            { name: 'amount', typeName: 'numeric(12,2)', nullable: false, default: '0', key: '', comment: 'USD amount' },
          ],
          indexes: [{ name: 'orders_pkey', columns: 'id', unique: true, method: 'btree' }],
          fks: [{ column: 'customer_id', references: 'public.customers.id', onDelete: 'RESTRICT', onUpdate: 'NO ACTION', constraintName: 'fk_orders_customer' }],
          triggers: [{ name: 'trg_orders_audit', timing: 'AFTER', event: 'INSERT' }],
        }
      case 'db_table_preview':
      case 'db_table_query':
      case 'db_query':
      case 'db_query_page':
        return {
          columns: [
            { name: 'id', type: 'bigint', pk: true },
            { name: 'customer_id', type: 'bigint', fk: true },
            { name: 'status', type: 'text' },
            { name: 'amount', type: 'numeric(12,2)' },
          ],
          rows: [
            [1001, 42, 'paid', 199.5],
            [1002, 43, 'pending', 84.0],
            [1003, 44, 'shipped', 420.25],
          ],
          truncated: false,
        }
      case 'db_column_catalog':
        return {
          tables: [
            ['orders', ['id', 'customer_id', 'status', 'amount']],
            ['customers', ['id', 'email', 'tier']],
          ],
          errors: [],
          truncated: false,
        }
      case 'db_schema_columns':
        return [
          ['orders', 'id', 'bigint'],
          ['orders', 'status', 'text'],
        ]
      case 'db_open_query_session':
        return { id: 'qs-1', transactionState: 'idle', busy: false, canCancel: true, supportsTransactions: true, leaseSeconds: 300 }
      case 'db_query_session_status':
      case 'db_query_session_transaction':
        return { id: args.querySessionId || 'qs-1', transactionState: 'idle', busy: false, canCancel: true, supportsTransactions: true, leaseSeconds: 300 }
      case 'db_close_query_session':
      case 'db_query_session_ping':
        return null
      case 'db_history':
      case 'db_snippets':
      case 'db_er_model':
      case 'tunnel_list':
      case 'ssh_list_tunnels':
      case 'mcp_list_servers':
        return []
      default:
        return null
    }
  }
}

async function setupContext(browser, mode, viewport, theme) {
  const context = await browser.newContext({ viewport })
  const page = await context.newPage()
  const rpcHandler = createRpcHandler()
  const wsSockets = []

  // Avoid flaky browser speculative /favicon.ico 404 against vite preview (real assets still 404)
  await page.route('**/favicon.ico', route => route.fulfill({ status: 204, body: '' }))

  if (mode === 'server') {
    await page.addInitScript((initialTheme) => {
      window.__CATIO_SERVER__ = true
      localStorage.setItem('catio-theme', initialTheme)
      localStorage.setItem('catio-lang', 'zh')
    }, theme)

    await page.route('**/api/invoke', async (route) => {
      let body = {}
      try {
        body = route.request().postDataJSON() || {}
      } catch {
        body = {}
      }
      const result = rpcHandler(body.cmd, body.args || {})
      await route.fulfill({
        status: 200,
        contentType: 'application/json',
        body: JSON.stringify(result),
      })
    })

    await page.routeWebSocket('**/ws', (ws) => {
      wsSockets.push(ws)
      ws.onMessage((raw) => {
        try {
          const msg = JSON.parse(String(raw))
          if (msg.type === 'ping') ws.send(JSON.stringify({ type: 'pong' }))
          else if (msg.type === 'sub' && msg.id != null) {
            ws.send(JSON.stringify({ type: 'reply', id: msg.id, ok: true, result: { topic: msg.topic } }))
          }
        } catch {
          /* ignore */
        }
      })
    })
  } else {
    // Desktop mode: inject window.__TAURI_INTERNALS__ mock + seed localStorage profiles (no secrets)
    await page.exposeFunction('__catioMockInvoke', (cmd, args) => rpcHandler(cmd, args))
    await page.addInitScript(
      ({ initialTheme, dbs, hosts, groups }) => {
        localStorage.setItem('catio-theme', initialTheme)
        localStorage.setItem('catio-lang', 'zh')
        localStorage.setItem('catio-db-connections', JSON.stringify(dbs))
        localStorage.setItem('catio-connections', JSON.stringify(hosts))
        localStorage.setItem('catio-groups', JSON.stringify(groups))
        let cbId = 1
        const callbacks = new Map()
        window.__TAURI_INTERNALS__ = {
          metadata: {
            currentWindow: { label: 'main' },
            currentWebview: { label: 'main' },
          },
          transformCallback(cb, once) {
            const id = cbId++
            callbacks.set(id, { cb, once })
            return id
          },
          unregisterCallback(id) {
            callbacks.delete(id)
          },
          invoke(cmd, args) {
            if (cmd.startsWith('plugin:event|')) return Promise.resolve(0)
            if (cmd.startsWith('plugin:window|')) return Promise.resolve(null)
            return window.__catioMockInvoke(cmd, args || {})
          },
        }
        window.__TAURI_EVENT_PLUGIN_INTERNALS__ = {
          unregisterListener() {},
        }
      },
      { initialTheme: theme, dbs: SEED_DB_PROFILES, hosts: SEED_HOST_PROFILES, groups: SEED_GROUPS },
    )
  }

  return { context, page, wsSockets }
}

/** Browser-side evaluators for the 10 hard UI invariants. */
async function evaluateUiInvariants(page, { theme, expectModal, expectCheckbox, expectEngineGlyph, expectSelects, expectConnRows }) {
  return page.evaluate(
    ({ theme, expectModal, expectCheckbox, expectEngineGlyph, expectSelects, expectConnRows }) => {
      const failures = []
      const metrics = {
        selectCount: 0,
        selectArrowsMissing: 0,
        fallbackIcons: 0,
        leftStripes: 0,
        connRowCount: 0,
        logoTileCount: 0,
        engineGlyphCount: 0,
        checkboxCount: 0,
        backdropCount: 0,
        wcagFailures: 0,
        overflowX: false,
      }

      const isVisible = (el) => {
        if (!el) return false
        const st = getComputedStyle(el)
        if (st.display === 'none' || st.visibility === 'hidden' || Number(st.opacity) === 0) return false
        const r = el.getBoundingClientRect()
        return r.width > 0 && r.height > 0
      }

      const parseRgba = (str) => {
        const m = String(str || '').match(/rgba?\(\s*([\d.]+)[,\s]+([\d.]+)[,\s]+([\d.]+)(?:\s*[,/]\s*([\d.]+))?\s*\)/)
        if (!m) return null
        return {
          r: Number(m[1]),
          g: Number(m[2]),
          b: Number(m[3]),
          a: m[4] === undefined ? 1 : Number(m[4]),
        }
      }

      const relLum = ({ r, g, b }) => {
        const chan = (c) => {
          const s = c / 255
          return s <= 0.03928 ? s / 12.92 : ((s + 0.055) / 1.055) ** 2.4
        }
        return 0.2126 * chan(r) + 0.7152 * chan(g) + 0.0722 * chan(b)
      }

      const blendOver = (fg, bg) => ({
        r: fg.r * fg.a + bg.r * (1 - fg.a),
        g: fg.g * fg.a + bg.g * (1 - fg.a),
        b: fg.b * fg.a + bg.b * (1 - fg.a),
        a: 1,
      })

      const contrastRatio = (c1, c2) => {
        const l1 = relLum(c1)
        const l2 = relLum(c2)
        const lighter = Math.max(l1, l2)
        const darker = Math.min(l1, l2)
        return (lighter + 0.05) / (darker + 0.05)
      }

      const isDark = theme === 'amber' || theme === 'grove'
      const rootStyle = getComputedStyle(document.documentElement)
      const canvasBg = parseRgba(getComputedStyle(document.querySelector('.win') || document.body).backgroundColor) || { r: 15, g: 23, b: 42, a: 1 }

      // Assertion #2: All visible <select> must have SVG arrow background-image
      const selects = [...document.querySelectorAll('select')].filter(isVisible)
      metrics.selectCount = selects.length
      if (expectSelects && selects.length === 0) {
        failures.push('Assertion #2: matched 0 visible <select> elements (non-empty guard failed)')
      }
      for (const sel of selects) {
        const bgImg = getComputedStyle(sel).backgroundImage || ''
        if (!bgImg.includes('data:image/svg+xml')) {
          metrics.selectArrowsMissing++
          failures.push(`Assertion #2: <select aria-label="${sel.getAttribute('aria-label') || ''}"> missing data:image/svg+xml arrow (got: ${bgImg})`)
        }
      }

      // Assertion #3: Zero fallback icons
      const fallbacks = [...document.querySelectorAll('svg[data-icon-fallback="true"]')]
      metrics.fallbackIcons = fallbacks.length
      if (fallbacks.length > 0) {
        const names = fallbacks.map(el => el.getAttribute('data-icon')).join(', ')
        failures.push(`Assertion #3: found ${fallbacks.length} fallback icons: ${names}`)
      }

      // Assertion #4: Zero vertical left color stripes on conn-row / grid-row cells / db-toast
      const connRows = [...document.querySelectorAll('[data-testid="conn-row"]')].filter(isVisible)
      metrics.connRowCount = connRows.length
      if (expectConnRows && connRows.length === 0) {
        failures.push('Assertion #4: matched 0 visible [data-testid="conn-row"] elements')
      }
      const stripeTargets = [
        ...connRows,
        ...[...document.querySelectorAll('[data-testid="grid-row"] > *')].filter(isVisible),
        ...[...document.querySelectorAll('[data-testid="db-toast"]')].filter(isVisible),
      ]
      for (const el of stripeTargets) {
        const st = getComputedStyle(el)
        const blw = parseFloat(st.borderLeftWidth) || 0
        const blc = parseRgba(st.borderLeftColor)
        if (blw >= 2 && blc && blc.a > 0.05) {
          metrics.leftStripes++
          failures.push(`Assertion #4: vertical left border stripe (${blw}px ${st.borderLeftColor}) on ${el.tagName}[data-testid="${el.getAttribute('data-testid') || ''}"]`)
        }
        const before = getComputedStyle(el, '::before')
        if (before && before.content && before.content !== 'none' && before.content !== 'normal') {
          const bw = parseFloat(before.width) || 0
          const bh = parseFloat(before.height) || 0
          const bbg = parseRgba(before.backgroundColor)
          if (bw > 0 && bw <= 6 && bh >= 12 && bbg && bbg.a > 0.1) {
            metrics.leftStripes++
            failures.push(`Assertion #4: ::before vertical stripe (${bw}x${bh} ${before.backgroundColor})`)
          }
        }
      }

      // Assertion #5: Dark theme .connection-logo & .engine-glyph non-transparent and NOT cold white #F8FAFC
      const logos = [...document.querySelectorAll('.connection-logo')].filter(isVisible)
      const glyphs = [...document.querySelectorAll('.engine-glyph')].filter(isVisible)
      metrics.logoTileCount = logos.length
      metrics.engineGlyphCount = glyphs.length
      if (isDark) {
        if (expectConnRows && logos.length === 0) {
          failures.push('Assertion #5: matched 0 visible .connection-logo elements in dark theme')
        }
        if (expectEngineGlyph && glyphs.length === 0) {
          failures.push('Assertion #5: matched 0 visible .engine-glyph elements in dark theme')
        }
        for (const el of [...logos, ...glyphs]) {
          const bg = parseRgba(getComputedStyle(el).backgroundColor)
          if (!bg || bg.a === 0) {
            failures.push(`Assertion #5: transparent background on .${el.className} in ${theme}`)
          } else if (bg.r === 248 && bg.g === 250 && bg.b === 252) {
            failures.push(`Assertion #5: cold white #F8FAFC background on .${el.className} in ${theme}`)
          }
        }
      }

      // Assertion #6: Visible checkboxes must use custom appearance: none
      const checkboxes = [...document.querySelectorAll('input[type="checkbox"]')].filter(isVisible)
      metrics.checkboxCount = checkboxes.length
      if (expectCheckbox && checkboxes.length === 0) {
        failures.push('Assertion #6: matched 0 visible input[type="checkbox"] elements')
      }
      for (const cb of checkboxes) {
        const st = getComputedStyle(cb)
        const app = st.appearance || st.webkitAppearance || ''
        if (app !== 'none') {
          failures.push(`Assertion #6: checkbox appearance is "${app}", expected "none"`)
        }
      }

      // Assertion #7: Dark theme modal backdrop luminance < 0.15
      const backdrops = [...document.querySelectorAll('[data-modal-backdrop="true"], .db-file-flow-backdrop')].filter(isVisible)
      metrics.backdropCount = backdrops.length
      if (isDark && expectModal) {
        if (backdrops.length === 0) {
          failures.push('Assertion #7: matched 0 visible modal backdrop elements')
        }
        for (const bd of backdrops) {
          const bg = parseRgba(getComputedStyle(bd).backgroundColor)
          if (!bg || bg.a === 0) {
            failures.push(`Assertion #7: modal backdrop has transparent background in ${theme}`)
          } else {
            const blended = blendOver(bg, canvasBg)
            const lum = relLum(blended)
            if (lum >= 0.15) {
              failures.push(`Assertion #7: dark theme modal backdrop luminance ${lum.toFixed(3)} >= 0.15 (bg=${getComputedStyle(bd).backgroundColor})`)
            }
          }
        }
      }

      // Assertion #10: No horizontal overflow + WCAG 2.1 contrast on core design tokens
      if (document.documentElement.scrollWidth > window.innerWidth) {
        metrics.overflowX = true
        failures.push(`Assertion #10: horizontal overflow scrollWidth=${document.documentElement.scrollWidth} > innerWidth=${window.innerWidth}`)
      }

      // WCAG 2.1 contrast checks using computed token values on live surface
      const probe = document.createElement('div')
      probe.style.position = 'fixed'
      probe.style.visibility = 'hidden'
      document.body.appendChild(probe)
      const resolveColor = (cssExpr) => {
        probe.style.color = ''
        probe.style.color = cssExpr
        return parseRgba(getComputedStyle(probe).color)
      }
      const surfaceCard = resolveColor('var(--surface-card)')
      const textPrimary = resolveColor('var(--text-primary)')
      const textSecondary = resolveColor('var(--text-secondary)')
      const textTertiary = resolveColor('var(--text-tertiary)')
      const accentPrimary = resolveColor('var(--accent-primary)')
      const onAccent = resolveColor('var(--on-accent)')
      probe.remove()

      const contrastPairs = [
        ['--text-primary on --surface-card', textPrimary, surfaceCard, 4.5],
        ['--text-secondary on --surface-card', textSecondary, surfaceCard, 4.5],
        ['--text-tertiary on --surface-card', textTertiary, surfaceCard, 3.0],
        ['--on-accent on --accent-primary', onAccent, accentPrimary, 4.5],
      ]
      for (const [label, fg, bg, minRatio] of contrastPairs) {
        if (fg && bg) {
          const ratio = contrastRatio(blendOver(fg, bg), bg)
          if (ratio < minRatio) {
            metrics.wcagFailures++
            failures.push(`Assertion #10: WCAG contrast failure for ${label} in ${theme}: ${ratio.toFixed(2)}:1 < ${minRatio}:1`)
          }
        }
      }

      // Verify modal card fits inside viewport when open
      if (expectModal && backdrops.length > 0) {
        const card = backdrops[0].firstElementChild
        if (card) {
          const rect = card.getBoundingClientRect()
          if (rect.left < -1 || rect.top < -1 || rect.right > window.innerWidth + 1 || rect.bottom > window.innerHeight + 1) {
            failures.push(`Assertion #10: modal clipped outside viewport (${Math.round(rect.left)},${Math.round(rect.top)}..${Math.round(rect.right)},${Math.round(rect.bottom)} vs ${window.innerWidth}x${window.innerHeight})`)
          }
        }
      }

      return { failures, metrics, themeAttr: rootStyle.getPropertyValue('--backdrop-bg').trim() }
    },
    { theme, expectModal, expectCheckbox, expectEngineGlyph, expectSelects, expectConnRows },
  )
}

async function runThemeViewportPass({ browser, baseUrl, mode, suite, theme, viewport, screenshotsDir }) {
  const { context, page } = await setupContext(browser, mode, viewport, theme)
  const consoleErrors = []
  const pageErrors = []
  const failedRequests = []
  page.on('console', (msg) => {
    if (msg.type() === 'error') consoleErrors.push(msg.text())
  })
  page.on('pageerror', (err) => {
    pageErrors.push(String(err))
  })
  page.on('response', (res) => {
    if (res.status() >= 400) failedRequests.push(`${res.status()} ${res.url()}`)
  })

  const allFailures = []
  const agg = {
    selectArrowsMissing: 0,
    fallbackIcons: 0,
    leftStripes: 0,
    wcagFailures: 0,
  }

  try {
    await page.goto(`${baseUrl}/#${theme}`, { waitUntil: 'networkidle' })
    // Wait for Vault sidebar to render
    await page.waitForSelector('.titlebar', { timeout: 10000 })

    // Switch Vault filter to "数据库" / "Databases" so DB conn-rows with .connection-logo are visible
    const dbFilterBtn = page.locator('button', { hasText: /数据库|Databases/ }).first()
    if ((await dbFilterBtn.count()) > 0) {
      await dbFilterBtn.click()
      await page.waitForSelector('[data-testid="conn-row"]', { timeout: 5000 })
    }

    // Step 1: Open NewConnectionModal (verifies backdrop, .engine-glyph, <select>, checkbox, Vault conn-row + .connection-logo!)
    const newConnBtn = page.locator('button', { hasText: /新建连接|New connection/ }).first()
    await newConnBtn.waitFor({ state: 'visible', timeout: 5000 })
    await newConnBtn.click()
    await page.waitForSelector('[data-modal-backdrop="true"]', { timeout: 5000 })
    await page.waitForSelector('.engine-glyph', { timeout: 5000 })

    // Ensure SSL checkbox is visible in DB mode (it lives in NewConnectionModal)
    const modalCheck = await evaluateUiInvariants(page, {
      theme,
      expectModal: true,
      expectCheckbox: true,
      expectEngineGlyph: true,
      expectSelects: true,
      expectConnRows: true,
    })
    allFailures.push(...modalCheck.failures.map(f => `[${theme}/${viewport.width}x${viewport.height}/modal] ${f}`))
    agg.selectArrowsMissing += modalCheck.metrics.selectArrowsMissing
    agg.fallbackIcons += modalCheck.metrics.fallbackIcons
    agg.leftStripes += modalCheck.metrics.leftStripes
    agg.wcagFailures += modalCheck.metrics.wcagFailures

    if (screenshotsDir && viewport.width === 1440) {
      fs.mkdirSync(screenshotsDir, { recursive: true })
      await page.screenshot({ path: path.join(screenshotsDir, `wu03-${mode}-${theme}-modal.png`) })
    }

    // Close NewConnectionModal via its explicit close (×) button
    await page.locator('[data-modal-backdrop="true"] button:has(svg[data-icon="x"])').first().click()
    await page.waitForSelector('[data-modal-backdrop="true"]', { state: 'hidden', timeout: 5000 })

    // Step 2: Connect to the seeded PostgreSQL profile → open DbWorkbench → DataGrid + SqlConsole!
    const pgRow = page.locator('[data-testid="conn-row"]', { hasText: 'prod-orders-pg' }).first()
    await pgRow.click()
    // DetailsPanel opens on the right; click its Connect button
    const connectBtn = page.locator('button', { hasText: /^连接$|^Connect$/ }).first()
    await connectBtn.waitFor({ state: 'visible', timeout: 5000 })
    await connectBtn.click()

    // In desktop mode (no server secret vault), ConnectSecretPrompt asks for a password
    const pwdInput = page.locator('input[type="password"]').first()
    try {
      await pwdInput.waitFor({ state: 'visible', timeout: 800 })
      await pwdInput.fill('mock-demo-secret')
      await pwdInput.press('Enter')
    } catch {
      /* server mode recalled cached secret automatically */
    }

    // Wait for DbWorkbench SchemaBrowser
    await page.waitForSelector('[data-testid="schema-node:public"]', { timeout: 10000 })
    await page.locator('[data-testid="schema-node:public"]').click()
    await page.waitForSelector('[data-testid="schema-tbl:public.orders"]', { timeout: 5000 })
    await page.locator('[data-testid="schema-tbl:public.orders"]').click()
    await page.waitForSelector('[data-testid="wbtab-table:public.orders"]', { timeout: 5000 })

    // Verify DataGrid view (<select> page size, icons, zero stripes, no overflow)
    const gridCheck = await evaluateUiInvariants(page, {
      theme,
      expectModal: false,
      expectCheckbox: false,
      expectEngineGlyph: false,
      expectSelects: true,
      expectConnRows: true,
    })
    allFailures.push(...gridCheck.failures.map(f => `[${theme}/${viewport.width}x${viewport.height}/grid] ${f}`))
    agg.selectArrowsMissing += gridCheck.metrics.selectArrowsMissing
    agg.fallbackIcons += gridCheck.metrics.fallbackIcons
    agg.leftStripes += gridCheck.metrics.leftStripes
    agg.wcagFailures += gridCheck.metrics.wcagFailures

    if (screenshotsDir && viewport.width === 1440) {
      await page.screenshot({ path: path.join(screenshotsDir, `wu03-${mode}-${theme}-grid.png`) })
    }

    // Step 3: Open SQL Console (verifies namespace/limit/timeout <select> arrows + run dropdown accent surface!)
    await page.locator('[data-testid="wb-new-query"]').click()
    await page.waitForSelector('[data-testid="sql-default-schema"]', { timeout: 5000 })

    const sqlCheck = await evaluateUiInvariants(page, {
      theme,
      expectModal: false,
      expectCheckbox: false,
      expectEngineGlyph: false,
      expectSelects: true,
      expectConnRows: true,
    })
    allFailures.push(...sqlCheck.failures.map(f => `[${theme}/${viewport.width}x${viewport.height}/sql] ${f}`))
    agg.selectArrowsMissing += sqlCheck.metrics.selectArrowsMissing
    agg.fallbackIcons += sqlCheck.metrics.fallbackIcons
    agg.leftStripes += sqlCheck.metrics.leftStripes
    agg.wcagFailures += sqlCheck.metrics.wcagFailures

    // Assertion #8 (SQL run dropdown accent check): verify in base / wave1-sql / all
    const runDropBtn = page.locator('.db-run-group .db-run-menu > button').first()
    if ((await runDropBtn.count()) > 0 && (await runDropBtn.isVisible())) {
      const checkRunAccent = async (stateLabel) => {
        const res = await page.evaluate(() => {
          const btn = document.querySelector('.db-run-group .db-run-menu > button')
          if (!btn) return null
          const probe = document.createElement('div')
          probe.style.backgroundColor = 'var(--accent-primary)'
          probe.style.color = 'var(--on-accent)'
          document.body.appendChild(probe)
          const expectedBg = getComputedStyle(probe).backgroundColor
          const expectedFg = getComputedStyle(probe).color
          probe.remove()
          const actual = getComputedStyle(btn)
          return {
            actualBg: actual.backgroundColor,
            expectedBg,
            actualFg: actual.color,
            expectedFg,
          }
        })
        if (res && (res.actualBg !== res.expectedBg || res.actualFg !== res.expectedFg)) {
          allFailures.push(
            `[${theme}/${viewport.width}x${viewport.height}/sql:${stateLabel}] Assertion #8: run dropdown lost accent surface (bg=${res.actualBg} vs ${res.expectedBg}, fg=${res.actualFg} vs ${res.expectedFg})`,
          )
        }
      }
      await checkRunAccent('default')
      await runDropBtn.hover()
      await checkRunAccent('hover')
      await runDropBtn.click()
      await checkRunAccent('expanded')
      await page.keyboard.press('Escape')
    }

    // Assertion #9 base hook: TitleBar never contains a search input
    const titlebarSearchInputs = await page.locator('.titlebar input').count()
    if (titlebarSearchInputs > 0) {
      allFailures.push(`[${theme}/${viewport.width}x${viewport.height}] Assertion #9: TitleBar must not contain search inputs (found ${titlebarSearchInputs})`)
    }

    if (consoleErrors.length > 0) {
      const reqInfo = failedRequests.length > 0 ? ` [http>=400: ${failedRequests.join(', ')}]` : ''
      allFailures.push(`[${theme}/${viewport.width}x${viewport.height}] Assertion #1: ${consoleErrors.length} console.error(s): ${consoleErrors.join(' | ')}${reqInfo}`)
    }
    if (pageErrors.length > 0) {
      allFailures.push(`[${theme}/${viewport.width}x${viewport.height}] Assertion #1: ${pageErrors.length} pageerror(s): ${pageErrors.join(' | ')}`)
    }

    return {
      theme,
      viewport: `${viewport.width}x${viewport.height}`,
      suite,
      consoleErrors: consoleErrors.length,
      pageErrors: pageErrors.length,
      ...agg,
      failures: allFailures,
    }
  } finally {
    await context.close()
  }
}

async function main() {
  const { mode, suite, screenshotsDir } = parseArgs(process.argv.slice(2))
  const { url: baseUrl, child } = await startVitePreview()
  const browser = await launchBrowser()

  const themes = ['dawn', 'amber', 'grove']
  const viewports = [
    { width: 1440, height: 900 },
    { width: 1280, height: 800 },
  ]

  const results = []
  try {
    for (const theme of themes) {
      for (const viewport of viewports) {
        const res = await runThemeViewportPass({
          browser,
          baseUrl,
          mode,
          suite,
          theme,
          viewport,
          screenshotsDir,
        })
        results.push(res)
      }
    }
  } finally {
    await browser.close()
    child.kill('SIGTERM')
  }

  const allFailures = results.flatMap(r => r.failures)
  const summary = {
    mode,
    suite,
    viewports: viewports.map(v => `${v.width}x${v.height}`),
    themes,
    passes: results.length,
    consoleErrors: results.reduce((s, r) => s + r.consoleErrors + r.pageErrors, 0),
    selectArrowsMissing: results.reduce((s, r) => s + r.selectArrowsMissing, 0),
    fallbackIcons: results.reduce((s, r) => s + r.fallbackIcons, 0),
    leftStripes: results.reduce((s, r) => s + r.leftStripes, 0),
    wcagContrastFailures: results.reduce((s, r) => s + r.wcagFailures, 0),
    status: allFailures.length === 0 ? 'passed' : 'failed',
  }

  console.log(JSON.stringify(summary, null, 2))
  if (allFailures.length > 0) {
    console.error('\nUI verification failures:')
    for (const f of allFailures) console.error('  -', f)
    process.exit(1)
  }
}

main().catch((err) => {
  console.error(err?.stack || err)
  process.exit(1)
})
