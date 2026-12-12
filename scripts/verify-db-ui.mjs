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
    isProduction: true,
    readOnly: true,
    watermark: true,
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
    auth: { method: 'password' },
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
    'db-workspaces': [],
  }

  let sqlLibFiles = [
    {
      path: 'daily/order-audit.sql',
      name: 'order-audit.sql',
      folder: 'daily',
      snippet: 'SELECT id, customer_id, amount FROM public.orders ORDER BY id DESC LIMIT 50;',
      content: '-- @catio-binding connName=prod-orders-pg schema=public\nSELECT id, customer_id, amount\nFROM public.orders\nORDER BY id DESC\nLIMIT 50;',
      sizeBytes: 128,
      updatedAt: 1700000000000,
      connectionName: 'prod-orders-pg',
      schema: 'public',
    },
    {
      path: 'daily/refund-summary.sql',
      name: 'refund-summary.sql',
      folder: 'daily',
      snippet: 'SELECT region, COUNT(*) AS cnt FROM public.orders GROUP BY region;',
      content: '-- @catio-binding connName=prod-orders-pg schema=public\nSELECT region, COUNT(*) AS cnt\nFROM public.orders\nGROUP BY region;',
      sizeBytes: 118,
      updatedAt: 1700000000000,
      connectionName: 'prod-orders-pg',
      schema: 'public',
    },
  ]
  const sqlLibFolders = [{ path: 'daily', name: 'daily', fileCount: 2 }]

  let writeUnlockedUntil = 0
  let writeUnlockReason = null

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
      case 'db_test_connection_info':
        return { version: 'PostgreSQL 16.2', latencyMs: 4, sslEnabled: true, readOnly: true }
      case 'db_write_unlock_state': {
        const now = Date.now()
        const unlocked = writeUnlockedUntil > now
        return {
          readOnly: true,
          isProduction: true,
          unlocked,
          remainingSecs: unlocked ? Math.max(0, Math.ceil((writeUnlockedUntil - now) / 1000)) : 0,
          expiresAtUnixMs: unlocked ? writeUnlockedUntil : null,
          reason: unlocked ? writeUnlockReason : null,
        }
      }
      case 'db_unlock_writes': {
        const secs = Number(args.durationSecs || 900)
        writeUnlockedUntil = Date.now() + secs * 1000
        writeUnlockReason = args.reason || null
        return {
          readOnly: true,
          isProduction: true,
          unlocked: true,
          remainingSecs: secs,
          expiresAtUnixMs: writeUnlockedUntil,
          reason: writeUnlockReason,
        }
      }
      case 'db_lock_writes': {
        writeUnlockedUntil = 0
        writeUnlockReason = null
        return {
          readOnly: true,
          isProduction: true,
          unlocked: false,
          remainingSecs: 0,
          expiresAtUnixMs: null,
          reason: null,
        }
      }
      case 'db_connection_parameters':
        return {
          dbType: 'postgres',
          host: '10.0.1.10',
          port: 5432,
          user: 'app_ro',
          database: 'orders',
          ssl: true,
          sslMode: 'verify-full',
          readOnly: true,
          isProduction: true,
          serverParameters: [],
        }
      case 'db_test_transport':
        return { ok: true, latencyMs: 6, message: 'SSH tunnel verified via 10.0.0.1:22' }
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
            { name: 'receipt_blob', typeName: 'bytea', nullable: true, default: null, key: '', comment: 'Binary receipt' },
            { name: 'payload_note', typeName: 'text', nullable: true, default: null, key: '', comment: 'Audit payload' },
            { name: 'region', typeName: 'text', nullable: false, default: "'us-east'", key: '', comment: 'Region' },
            { name: 'currency', typeName: 'text', nullable: false, default: "'USD'", key: '', comment: 'Currency' },
            { name: 'channel', typeName: 'text', nullable: false, default: "'web'", key: '', comment: 'Channel' },
            { name: 'created_at', typeName: 'timestamptz', nullable: false, default: 'now()', key: '', comment: 'Created at' },
          ],
          indexes: [
            {
              name: 'orders_pkey',
              columns: 'id',
              unique: true,
              method: 'btree',
              columnDefs: [{ name: 'id', order: 'ASC', nullable: false, expression: null }],
              predicate: null,
            },
            {
              name: 'idx_orders_active_customer',
              columns: 'customer_id, created_at',
              unique: false,
              method: 'btree',
              columnDefs: [
                { name: 'customer_id', order: 'ASC', nullable: false, expression: null },
                { name: 'created_at', order: 'DESC', nullable: false, expression: null },
              ],
              predicate: "status <> 'refunded'",
            },
          ],
          fks: [{ column: 'customer_id', references: 'public.customers.id', onDelete: 'RESTRICT', onUpdate: 'NO ACTION', constraintName: 'fk_orders_customer' }],
          triggers: [{ name: 'trg_orders_audit', timing: 'AFTER', event: 'INSERT' }],
          constraints: [
            { name: 'chk_orders_amount', kind: 'CHECK', expression: 'amount >= 0', columns: ['amount'], enforced: true },
            { name: 'uq_orders_customer_ts', kind: 'UNIQUE', expression: '(customer_id, created_at)', columns: ['customer_id', 'created_at'], enforced: true },
          ],
          partitions: [
            { name: 'orders_2026_q1', strategy: 'RANGE', expression: "FOR VALUES FROM ('2026-01-01') TO ('2026-04-01')", rowsEstimate: 64200, sizeBytes: 12582912 },
            { name: 'orders_2026_q2', strategy: 'RANGE', expression: "FOR VALUES FROM ('2026-04-01') TO ('2026-07-01')", rowsEstimate: 64220, sizeBytes: 12582912 },
          ],
          options: {
            engine: 'heap',
            tablespace: 'pg_default',
            partitionBy: 'RANGE (created_at)',
            storageParameters: ['fillfactor=80'],
          },
        }
      case 'db_table_ddl': {
        const inc = args.includeStorage !== false
        const storagePart = inc ? '\nWITH (fillfactor=80)\nTABLESPACE "pg_default"' : ''
        return {
          source: 'native',
          engineDetail: 'pg_catalog',
          warnings: [],
          ddl:
            `CREATE TABLE "public"."${args.table || 'orders'}" (\n` +
            `  "id" bigint NOT NULL,\n` +
            `  "customer_id" bigint NOT NULL,\n` +
            `  "status" text NOT NULL DEFAULT 'paid',\n` +
            `  "amount" numeric(12,2) NOT NULL DEFAULT 0,\n` +
            `  "created_at" timestamptz NOT NULL DEFAULT now(),\n` +
            `  CONSTRAINT "orders_pkey" PRIMARY KEY ("id"),\n` +
            `  CONSTRAINT "chk_orders_amount" CHECK (amount >= 0)\n` +
            `) PARTITION BY RANGE (created_at)${storagePart};\n` +
            `CREATE INDEX "idx_orders_active_customer" ON "public"."orders" ("customer_id", "created_at" DESC) WHERE (status <> 'refunded');\n` +
            `COMMENT ON TABLE "public"."orders" IS 'Primary order ledger';`,
        }
      }
      case 'db_list_extended_objects':
        return {
          materializedViews: [{ name: 'mv_daily_sales', schema: args.schema || 'public', detail: 'populated' }],
          sequences: [{ name: 'orders_id_seq', schema: args.schema || 'public', detail: 'bigint' }],
          customTypes: [{ name: 'order_status_enum', schema: args.schema || 'public', detail: 'ENUM' }],
          extensions: [{ name: 'pgcrypto', schema: args.schema || 'public', detail: '1.3' }],
          rules: [{ name: 'orders_audit_rule', schema: args.schema || 'public', detail: 'orders' }],
          events: [],
          synonyms: [],
        }
      case 'db_object_dependencies':
        return [
          { direction: 'depends_on', schema: 'public', name: 'customers', objectType: 'TABLE', detail: 'fk_orders_customer (customer_id -> id)' },
          { direction: 'referenced_by', schema: 'public', name: 'v_daily_revenue', objectType: 'VIEW', detail: null },
          { direction: 'referenced_by', schema: 'public', name: 'mv_daily_sales', objectType: 'MATERIALIZED VIEW', detail: null },
        ]
      case 'db_table_stats':
        return {
          schema: args.schema || 'public',
          table: args.table || 'orders',
          rowCountEstimate: 128420,
          tableSizeBytes: 18874368,
          indexSizeBytes: 6291456,
          totalSizeBytes: 25165824,
          engine: 'heap',
          comment: 'Primary order ledger',
          extra: [['dead_tuples', '142']],
        }
      case 'db_object_source':
        return args.kind === 'function' || args.kind === 'procedure'
          ? 'CREATE OR REPLACE FUNCTION public.calc_total(order_id bigint)\nRETURNS numeric\nLANGUAGE sql AS $$\n  SELECT COALESCE(SUM(amount), 0) FROM public.orders WHERE id = order_id;\n$$;'
          : 'CREATE OR REPLACE VIEW public.v_daily_revenue AS\nSELECT date_trunc(\'day\', created_at) AS day, SUM(amount) AS revenue\nFROM public.orders\nGROUP BY 1;'
      case 'db_execute_procedure':
        return {
          columns: [{ name: 'calc_total', type: 'numeric' }],
          rows: [[1248.5]],
          truncated: false,
        }
      case 'db_create_database':
      case 'db_drop_database':
      case 'db_alter_database':
      case 'db_attach_database':
      case 'db_create_schema':
      case 'db_drop_schema':
      case 'db_empty_table':
      case 'db_duplicate_table_with_data':
      case 'db_refresh_materialized_view':
      case 'db_vacuum_table':
        return 0
      case 'db_task_history_list':
        return [
          {
            operationId: 'op_hist_cancelled_01',
            kind: 'export',
            status: 'cancelled',
            title: 'Export reporting.monthly_rollup (CSV)',
            phase: 'counting',
            processedRows: 0,
            totalRows: 480,
            startedAt: 1700000000000,
            updatedAt: 1700000001200,
            durationMs: 1200,
          },
          {
            operationId: 'op_hist_done_02',
            kind: 'export',
            status: 'done',
            title: 'Export public.customers (SQL)',
            phase: 'done',
            processedRows: 24180,
            totalRows: 24180,
            bytesWritten: 6291456,
            fileName: 'customers.sql',
            startedAt: 1700000010000,
            updatedAt: 1700000012800,
            durationMs: 2800,
          },
        ]
      case 'db_task_cancel':
        return true
      case 'db_start_export': {
        const req = args.req || {}
        const fmt = req.format || 'sql'
        const zip = Boolean(req.zipByTable) || Boolean(req.splitMaxMb)
        const fileName = zip ? 'orders.zip' : `orders.${fmt === 'ndjson' ? 'jsonl' : fmt}`
        const opId = args.operationId || 'op_mock_export_01'
        const token = '0123456789abcdef0123456789abcdef'
        return {
          operationId: opId,
          status: 'done',
          format: fmt,
          tablesExported: (req.selectedTables || ['orders']).length,
          exportedRows: 128420,
          totalRows: 128420,
          bytesWritten: 50960793,
          fileName,
          path: null,
          files: [fileName],
          downloadToken: token,
          downloadUrl: `/api/db/export-download/${token}`,
          durationMs: 2400,
          consistentSnapshot: Boolean(req.consistentSnapshot),
        }
      }
      case 'db_table_preview':
      case 'db_table_query':
      case 'db_query':
      case 'db_query_page': {
        const statuses = ['paid', 'pending', 'shipped', 'refunded']
        const regions = ['us-east-1', 'eu-west-1', 'ap-east-1', 'us-west-2']
        const channels = ['web', 'ios', 'api', 'pos']
        const rows = Array.from({ length: 100 }, (_, i) => [
          1001 + i,
          42 + (i % 19),
          statuses[i % statuses.length],
          Number((84 + i * 13.75).toFixed(2)),
          i % 3 === 0 ? '0x89504e470d0a1a0a0000000d49484452' : '0xdeadbeef',
          i % 3 === 1 ? '{"event":"order_settled","items":128}…' : `Order #${1001 + i} settled`,
          regions[i % regions.length],
          'USD',
          channels[i % channels.length],
          `2026-12-${String((i % 28) + 1).padStart(2, '0')} 10:${String(i % 60).padStart(2, '0')}:00`,
        ])
        const binaryCells = rows.map((_, i) => [i, 4])
        const largeValues = [
          { row: 0, column: 4, handleId: 'lv-mock-bytea-0', byteLength: 43827, mimeHint: 'image/png', isBinary: true },
          { row: 1, column: 5, handleId: 'lv-mock-text-1', byteLength: 131072, mimeHint: 'application/json', isBinary: false },
          { row: 3, column: 4, handleId: 'lv-mock-bytea-3', byteLength: 2097152, mimeHint: 'application/octet-stream', isBinary: true },
        ]
        return {
          columns: [
            { name: 'id', type: 'bigint', pk: true },
            { name: 'customer_id', type: 'bigint', fk: true },
            { name: 'status', type: 'text' },
            { name: 'amount', type: 'numeric(12,2)' },
            { name: 'receipt_blob', type: 'bytea' },
            { name: 'payload_note', type: 'text' },
            { name: 'region', type: 'text' },
            { name: 'currency', type: 'text' },
            { name: 'channel', type: 'text' },
            { name: 'created_at', type: 'timestamptz' },
          ],
          rows,
          binaryCells,
          largeValues,
          truncated: true,
          ...(cmd === 'db_query'
            ? {
                resultSets: [
                  {
                    name: 'Result 1',
                    columns: [
                      { name: 'id', type: 'bigint', pk: true },
                      { name: 'customer_id', type: 'bigint', fk: true },
                      { name: 'status', type: 'text' },
                      { name: 'amount', type: 'numeric(12,2)' },
                      { name: 'region', type: 'text' },
                    ],
                    rows: rows.slice(0, 12).map(r => [r[0], r[1], r[2], r[3], r[6]]),
                    truncated: false,
                  },
                  {
                    name: 'Result 2',
                    columns: [
                      { name: 'region', type: 'text' },
                      { name: 'order_count', type: 'bigint' },
                      { name: 'total_amount', type: 'numeric(12,2)' },
                    ],
                    rows: [
                      ['us-east-1', 42, 18420.5],
                      ['eu-west-1', 31, 14210.0],
                      ['ap-east-1', 27, 11895.25],
                    ],
                    truncated: false,
                  },
                ],
                messages: [
                  { severity: 'notice', message: 'NOTICE: using index orders_pkey on public.orders', detail: 'PostgreSQL 16.2 planner' },
                ],
                timing: {
                  totalMs: 36,
                  connectMs: 4,
                  parseMs: 2,
                  executeMs: 24,
                  fetchMs: 6,
                },
              }
            : {}),
        }
      }
      case 'db_read_large_value_chunk': {
        const isText = String(args.handleId || '').includes('text')
        const offset = Number(args.offset || 0)
        if (isText) {
          const sample = JSON.stringify({ event: 'order_settled', offset, chunk: 'streamed-json-segment' })
          return {
            handleId: args.handleId,
            offset,
            length: sample.length,
            totalBytes: 131072,
            isBinary: false,
            mimeHint: 'application/json',
            hasMore: offset + sample.length < 131072,
            dataBase64: Buffer.from(sample, 'utf8').toString('base64'),
            text: sample,
          }
        }
        const rawBytes = Buffer.from([
          0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a,
          0x00, 0x00, 0x00, 0x0d, 0x49, 0x48, 0x44, 0x52,
          0xde, 0xad, 0xbe, 0xef, 0xca, 0xfe, 0xba, 0xbe,
          0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08,
        ])
        return {
          handleId: args.handleId,
          offset,
          length: rawBytes.length,
          totalBytes: 43827,
          isBinary: true,
          mimeHint: 'image/png',
          hasMore: offset + rawBytes.length < 43827,
          dataBase64: rawBytes.toString('base64'),
        }
      }
      case 'db_download_large_value':
        return {
          byteLength: 43827,
          mimeHint: 'image/png',
          downloadToken: 'mock-dl-token-128bit',
          downloadUrl: '/api/db/large-value/mock-dl-token-128bit',
        }
      case 'db_release_large_value':
        return null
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
      case 'db_preview_dml':
        return 'UPDATE "public"."orders" SET "status" = \'shipped\' WHERE "id" = 1001 AND "status" = \'paid\''
      case 'db_apply_edits':
        return 1
      case 'db_analyze_query_editability':
        return { editable: false, isJoin: false, tables: [], columns: [], reason: null }
      case 'db_execute_conditional_update':
        return {
          sql: 'UPDATE "public"."orders" SET "status" = \'archived\' WHERE "status" = \'pending\'',
          matchedRows: 12,
          affectedRows: args.req?.dryRun ? 0 : 12,
          dryRun: !!args.req?.dryRun,
        }
      case 'db_split_query': {
        const raw = String(args.sql || '').trim()
        return raw ? [raw] : []
      }
      case 'db_explain':
        return {
          columns: [{ name: 'QUERY PLAN', type: 'json' }],
          rows: [[JSON.stringify([{ Plan: { 'Node Type': 'Index Scan', 'Relation Name': 'orders', 'Index Name': 'orders_pkey', 'Total Cost': 18.4, 'Plan Rows': 12 } }])]],
          truncated: false,
        }
      case 'db_preview_dml_changes':
        return {
          rewrittenSql: 'SELECT * FROM public.orders WHERE status = \'pending\' LIMIT 50',
          estimatedRows: 12,
          sample: {
            columns: [
              { name: 'id', type: 'bigint', pk: true },
              { name: 'status', type: 'text' },
              { name: 'amount', type: 'numeric(12,2)' },
            ],
            rows: [
              [1002, 'pending', 97.75],
              [1006, 'pending', 152.75],
            ],
            truncated: false,
          },
        }
      case 'db_expand_wildcard':
        return {
          columns: ['id', 'customer_id', 'status', 'amount', 'region', 'created_at'],
          expandedSql: '"id", "customer_id", "status", "amount", "region", "created_at"',
        }
      // ---- WU-08: SQL file library, dual-mode full-DB search, cancel metadata ----
      case 'db_sql_lib_list':
        return {
          root: '/users/1/sql_library',
          files: sqlLibFiles,
          folders: sqlLibFolders,
        }
      case 'db_sql_lib_save_file': {
        const rel = String(args.path || 'untitled.sql')
        const parts = rel.split('/')
        const name = parts[parts.length - 1] || rel
        const folder = parts.length > 1 ? parts.slice(0, -1).join('/') : ''
        const content = String(args.content || '')
        const entry = {
          path: rel,
          name,
          folder,
          snippet: content.replace(/\s+/g, ' ').trim().slice(0, 140),
          content,
          sizeBytes: Buffer.byteLength(content, 'utf8'),
          updatedAt: Date.now(),
          connectionId: args.connectionId || undefined,
          connectionName: args.connectionName || 'prod-orders-pg',
          schema: args.schema || 'public',
        }
        sqlLibFiles = [...sqlLibFiles.filter(f => f.path !== rel), entry]
        return entry
      }
      case 'db_sql_lib_delete_file': {
        const before = sqlLibFiles.length
        sqlLibFiles = sqlLibFiles.filter(f => f.path !== args.path)
        return sqlLibFiles.length < before
      }
      case 'db_sql_lib_save_folder': {
        const rel = String(args.path || 'scripts')
        const name = rel.split('/').pop() || rel
        if (!sqlLibFolders.some(f => f.path === rel)) {
          sqlLibFolders.push({ path: rel, name, fileCount: 0 })
        }
        return { path: rel, name, fileCount: 0 }
      }
      case 'db_sql_lib_search_content': {
        const kw = String(args.keyword || '').toLowerCase()
        return sqlLibFiles
          .filter(f => f.content.toLowerCase().includes(kw) || f.path.toLowerCase().includes(kw))
          .map(f => ({
            path: f.path,
            name: f.name,
            folder: f.folder,
            line: 2,
            snippet: f.snippet,
            connectionName: f.connectionName,
            schema: f.schema,
          }))
      }
      case 'db_sql_lib_watch_dir':
        return { watching: !args.stop, dir: '/users/1/sql_library' }
      case 'db_search_data':
        return {
          keyword: String(args.keyword || ''),
          schema: args.schema || 'public',
          hits: [
            {
              schema: args.schema || 'public',
              table: 'orders',
              matchedColumns: ['status', 'payload_note'],
              matchedRows: 24,
              columns: ['id', 'status', 'amount'],
              sampleRows: [[1001, 'paid', 84.0]],
            },
          ],
          scannedTables: 2,
          totalMatchedRows: 24,
          truncated: false,
          cancelled: false,
          errors: [],
        }
      case 'db_search_structure':
        return {
          keyword: String(args.keyword || ''),
          items: [
            {
              schema: args.schema || 'public',
              objectName: 'orders',
              objectKind: 'table',
              columnName: null,
              dataType: null,
              detail: 'table',
            },
            {
              schema: args.schema || 'public',
              objectName: 'orders',
              objectKind: 'column',
              columnName: 'amount',
              dataType: 'numeric(12,2)',
              detail: 'numeric(12,2)',
            },
          ],
          truncated: false,
          cancelled: false,
          errors: [],
        }
      case 'db_cancel_metadata':
        return null
      case 'db_column_distinct_values': {
        const col = String(args.column || 'status')
        return {
          column: col,
          items: [
            { value: 'paid', count: 42 },
            { value: 'pending', count: 28 },
            { value: 'shipped', count: 19 },
            { value: 'refunded', count: 11 },
            { value: null, count: 3 },
          ],
          truncated: false,
          limit: Math.min(200, Math.max(1, Number(args.limit || 200))),
        }
      }
      case 'db_fetch_fk_preview': {
        const pairs = Array.isArray(args.keyPairs) ? args.keyPairs : []
        const firstVal = pairs[0]?.[1] ?? 100
        return {
          columns: [
            { name: 'id', type: 'bigint', pk: true },
            { name: 'company', type: 'text' },
            { name: 'tier', type: 'text' },
            { name: 'region', type: 'text' },
          ],
          rows: [[firstVal, 'Acme Cloud Corp', 'enterprise', 'us-east-1']],
          truncated: false,
        }
      }
      // ---- WU-11: Schema Diff mock handlers ----
      case 'db_prepare_schema_diff': {
        const srcSchema = String(args.sourceSchema || 'public')
        const tgtSchema = String(args.targetSchema || 'public')
        return {
          diffId: 'sdiff_0123456789abcdef0123456789abcdef',
          sourceConnId: String(args.sourceConnId || 'conn-pg-1'),
          sourceSchema: srcSchema,
          sourceDialect: 'postgres',
          targetConnId: String(args.targetConnId || 'conn-pg-1'),
          targetSchema: tgtSchema,
          targetDialect: 'postgres',
          targetFingerprint: 'a'.repeat(64),
          objects: [
            {
              id: 'table:orders',
              objectType: 'table',
              schema: tgtSchema,
              name: 'orders',
              sourceName: 'orders',
              targetName: 'orders',
              changeKind: 'modified',
              destructive: true,
              destructiveReasons: ['DROP COLUMN orders.legacy_code'],
              sourceDdl:
                `CREATE TABLE "${tgtSchema}"."orders" (\n` +
                `  "id" bigint NOT NULL,\n` +
                `  "customer_id" bigint NOT NULL,\n` +
                `  "amount" numeric(14,2) NOT NULL DEFAULT 0.00,\n` +
                `  "channel_code" varchar(32) NOT NULL DEFAULT 'direct' /* extended attribution channel column for multi-region analytics pipelines */,\n` +
                `  "status" varchar(24) NOT NULL\n` +
                `) PARTITION BY RANGE (created_at);`,
              targetDdl:
                `CREATE TABLE "${tgtSchema}"."orders" (\n` +
                `  "id" bigint NOT NULL,\n` +
                `  "customer_id" bigint NOT NULL,\n` +
                `  "amount" numeric(12,2) NOT NULL DEFAULT 0.00,\n` +
                `  "legacy_code" varchar(16) /* deprecated legacy column scheduled for removal during v2.4 cleanup migration */,\n` +
                `  "status" varchar(24) NOT NULL\n` +
                `) PARTITION BY RANGE (created_at);`,
              summary: 'Alter table orders: +1 col, -1 col, ~1 col',
              dependencies: [],
            },
            {
              id: 'index:orders.idx_orders_region_status',
              objectType: 'index',
              schema: tgtSchema,
              name: 'idx_orders_region_status',
              parentTable: 'orders',
              sourceName: 'idx_orders_region_status',
              targetName: 'idx_orders_region_status',
              changeKind: 'added',
              destructive: false,
              destructiveReasons: [],
              sourceDdl: `CREATE INDEX "idx_orders_region_status" ON "${tgtSchema}"."orders" ("region", "status");`,
              targetDdl: '-- Target schema does not contain this index',
              summary: 'Create index idx_orders_region_status on orders',
              dependencies: ['table:orders'],
            },
            {
              id: 'view:v_daily_revenue',
              objectType: 'view',
              schema: tgtSchema,
              name: 'v_daily_revenue',
              sourceName: 'v_daily_revenue',
              targetName: 'v_daily_revenue',
              changeKind: 'modified',
              destructive: false,
              destructiveReasons: [],
              sourceDdl: `CREATE OR REPLACE VIEW "${tgtSchema}"."v_daily_revenue" AS\nSELECT date_trunc('day', created_at) AS d, SUM(amount) AS gmv, COUNT(*) AS cnt FROM "${tgtSchema}"."orders" GROUP BY 1;`,
              targetDdl: `CREATE OR REPLACE VIEW "${tgtSchema}"."v_daily_revenue" AS\nSELECT date_trunc('day', created_at) AS d, SUM(amount) AS gmv FROM "${tgtSchema}"."orders" GROUP BY 1;`,
              summary: 'Update view v_daily_revenue',
              dependencies: ['table:orders'],
            },
          ],
          summary: { added: 1, removed: 0, modified: 2, total: 3, destructive: 1 },
          impactReport: {
            totalObjects: 3,
            destructiveCount: 1,
            hasDestructive: true,
            items: [
              {
                objectId: 'table:orders',
                objectType: 'table',
                name: 'orders',
                changeKind: 'modified',
                destructive: true,
                reasons: ['DROP COLUMN orders.legacy_code'],
                warnings: [],
              },
              {
                objectId: 'index:orders.idx_orders_region_status',
                objectType: 'index',
                name: 'idx_orders_region_status',
                changeKind: 'added',
                destructive: false,
                reasons: [],
                warnings: [],
              },
              {
                objectId: 'view:v_daily_revenue',
                objectType: 'view',
                name: 'v_daily_revenue',
                changeKind: 'modified',
                destructive: false,
                reasons: [],
                warnings: [],
              },
            ],
          },
          warnings: [],
        }
      }
      case 'db_build_schema_sync_plan': {
        const selected = Array.isArray(args.selectedObjectIds) ? args.selectedObjectIds : []
        const hasOrders = selected.includes('table:orders')
        const orderedStatements = []
        const rollbackStatements = []
        const missingRollbackObjects = []
        if (hasOrders) {
          orderedStatements.push(
            'ALTER TABLE "public"."orders" ALTER COLUMN "amount" TYPE numeric(14,2);',
            'ALTER TABLE "public"."orders" ADD COLUMN "channel_code" varchar(32) NOT NULL DEFAULT \'direct\';',
            'ALTER TABLE "public"."orders" DROP COLUMN "legacy_code";',
          )
          rollbackStatements.push(
            'ALTER TABLE "public"."orders" DROP COLUMN "channel_code";',
            'ALTER TABLE "public"."orders" ALTER COLUMN "amount" TYPE numeric(12,2);',
          )
          missingRollbackObjects.push({
            objectId: 'table:orders',
            objectType: 'table',
            name: 'orders',
            reason: 'DROP COLUMN orders.legacy_code loses existing column data and cannot be losslessly restored',
          })
        }
        if (selected.includes('index:orders.idx_orders_region_status')) {
          orderedStatements.push('CREATE INDEX "idx_orders_region_status" ON "public"."orders" ("region", "status");')
          rollbackStatements.unshift('DROP INDEX IF EXISTS "public"."idx_orders_region_status";')
        }
        if (selected.includes('view:v_daily_revenue')) {
          orderedStatements.push('CREATE OR REPLACE VIEW "public"."v_daily_revenue" AS SELECT date_trunc(\'day\', created_at) AS d, SUM(amount) AS gmv, COUNT(*) AS cnt FROM "public"."orders" GROUP BY 1;')
          rollbackStatements.push('CREATE OR REPLACE VIEW "public"."v_daily_revenue" AS SELECT date_trunc(\'day\', created_at) AS d, SUM(amount) AS gmv FROM "public"."orders" GROUP BY 1;')
        }
        return {
          planId: 'splan_fedcba9876543210fedcba9876543210',
          diffId: String(args.diffId || 'sdiff_0123456789abcdef0123456789abcdef'),
          orderedStatements,
          rollbackStatements,
          missingRollbackObjects,
          impactReport: {
            totalObjects: selected.length,
            destructiveCount: hasOrders ? 1 : 0,
            hasDestructive: hasOrders,
            items: [],
          },
          targetFingerprint: 'a'.repeat(64),
          transactionalDdl: true,
          warnings: [],
        }
      }
      case 'db_deploy_schema_sync':
        return {
          diffId: String(args.diffId || 'sdiff_0123456789abcdef0123456789abcdef'),
          planId: String(args.planId || 'splan_fedcba9876543210fedcba9876543210'),
          executedStatements: 5,
          transactionalDdl: true,
          newTargetFingerprint: 'b'.repeat(64),
          warnings: [],
        }
      // ---- WU-10: Multi-change structure designer & visual create table ----
      case 'db_preview_create_table': {
        const tbl = args.plan?.tableName || 'new_table'
        const sch = args.schema || 'public'
        return {
          statements: [`CREATE TABLE "${sch}"."${tbl}" ("id" bigint NOT NULL, PRIMARY KEY ("id"));`],
          transactionalDdl: true,
          warnings: [],
        }
      }
      case 'db_apply_create_table':
        return {
          statementsExecuted: 1,
          totalStatements: 1,
          usedRebuild: false,
          transactionalDdl: true,
          fingerprint: 'fp-create-1',
          warnings: [],
        }
      case 'db_preview_table_alter': {
        const sch = args.schema || 'public'
        const tbl = args.table || 'orders'
        const plan = args.plan || {}
        const stmts = []
        for (const c of plan.addColumns || []) {
          stmts.push(`ALTER TABLE "${sch}"."${tbl}" ADD COLUMN "${c.name}" ${c.dataType || 'text'}${c.nullable === false ? ' NOT NULL' : ''};`)
        }
        for (const m of plan.modifyColumns || []) {
          if (m.dataType) {
            stmts.push(`ALTER TABLE "${sch}"."${tbl}" ALTER COLUMN "${m.originalName}" TYPE ${m.dataType};`)
          }
          if (m.newName && m.newName !== m.originalName) {
            stmts.push(`ALTER TABLE "${sch}"."${tbl}" RENAME COLUMN "${m.originalName}" TO "${m.newName}";`)
          }
        }
        for (const d of plan.dropColumns || []) {
          stmts.push(`ALTER TABLE "${sch}"."${tbl}" DROP COLUMN "${d}";`)
        }
        for (const ix of plan.addIndexes || []) {
          stmts.push(`CREATE ${ix.unique ? 'UNIQUE ' : ''}INDEX "${ix.name}" ON "${sch}"."${tbl}" (${(ix.columns || []).map(c => `"${c}"`).join(', ')});`)
        }
        if (stmts.length === 0) {
          stmts.push(`-- No structural statements generated for "${sch}"."${tbl}"`)
        }
        return {
          statements: stmts,
          requiresRebuild: Boolean(plan.forceRebuild),
          transactionalDdl: true,
          warnings: [],
          fingerprint: 'fp-orders-v1',
        }
      }
      case 'db_apply_table_alter':
        return {
          statementsExecuted: 1,
          totalStatements: 1,
          usedRebuild: Boolean(args.plan?.forceRebuild),
          transactionalDdl: true,
          fingerprint: 'fp-orders-v2',
          warnings: [],
        }
      case 'db_data_compare_batch': {
        const req = args.req || {}
        const budget = Number(req.rowBudget || 50000)
        const truncated = budget <= 5000
        const ignored = Array.isArray(req.ignoredColumns) ? req.ignoredColumns : []
        const unmatched = ignored.filter(c => c === 'ghost_col')
        return {
          compareId: 'dcmp_0123456789abcdef0123456789abcdef',
          operationId: String(args.operationId || 'op_cmp_verify_1'),
          sourceConnId: String(req.sourceConnId || 'conn-prod-pg'),
          sourceSchema: String(req.sourceSchema || 'public'),
          sourceDialect: 'postgres',
          targetConnId: String(req.targetConnId || 'conn-prod-pg'),
          targetSchema: String(req.targetSchema || 'public'),
          targetDialect: 'postgres',
          rowBudget: budget,
          unmatchedIgnoredColumns: unmatched,
          totalInserts: 1,
          totalUpdates: 2,
          totalDeletes: 1,
          anyTruncated: truncated,
          durationMs: 18,
          tables: [
            {
              tableId: 'orders',
              sourceTable: 'orders',
              targetTable: 'orders',
              keyColumns: ['id'],
              targetKeyColumns: ['id'],
              keyKind: 'primary_key',
              comparedColumns: ['id', 'status', 'amount', 'receipt_blob'],
              targetColumns: ['id', 'status', 'amount', 'receipt_blob'],
              ignoredColumns: ignored.filter(c => c !== 'ghost_col'),
              unmatchedIgnoredColumns: unmatched,
              sourceRowsRead: truncated ? 5000 : 1200,
              targetRowsRead: truncated ? 5000 : 1200,
              sourceTruncated: truncated,
              targetTruncated: false,
              syncEligible: !truncated,
              truncationReason: truncated
                ? 'Table orders (source) exceeded row budget (5000 rows); sync SQL generation and writes are refused'
                : null,
              syncIneligibleReason: truncated
                ? 'Table orders (source) exceeded row budget (5000 rows); sync SQL generation and writes are refused'
                : null,
              insertCount: 1,
              updateCount: 1,
              deleteCount: 1,
              unchangedCount: truncated ? 4997 : 1197,
              previewRowsTruncated: false,
              error: null,
              rows: [
                {
                  id: 'insert:0',
                  kind: 'insert',
                  keyValues: [904220],
                  sourceRow: [904220, 'paid', 480.0, '0xdeadbeef'],
                  sourceBinaryCols: [3],
                  changedColumns: [0, 1, 2, 3],
                },
                {
                  id: 'update:0',
                  kind: 'update',
                  keyValues: [904218],
                  sourceRow: [904218, 'paid', 1320.0, '0xdeadbeef'],
                  targetRow: [904218, 'pending', 1280.0, '0xdeadbeef'],
                  sourceBinaryCols: [3],
                  targetBinaryCols: [],
                  changedColumns: [1, 2, 3],
                },
                {
                  id: 'delete:0',
                  kind: 'delete',
                  keyValues: [904200],
                  targetRow: [904200, 'void', 15.0, '0x00'],
                  targetBinaryCols: [3],
                  changedColumns: [0, 1, 2, 3],
                },
              ],
            },
            {
              tableId: 'customers',
              sourceTable: 'customers',
              targetTable: 'customers',
              keyColumns: ['email'],
              targetKeyColumns: ['email'],
              keyKind: 'unique_index',
              comparedColumns: ['email', 'name'],
              targetColumns: ['email', 'name'],
              ignoredColumns: [],
              unmatchedIgnoredColumns: [],
              sourceRowsRead: 420,
              targetRowsRead: 420,
              sourceTruncated: false,
              targetTruncated: false,
              syncEligible: !truncated,
              truncationReason: truncated ? 'Batch truncated' : null,
              syncIneligibleReason: null,
              insertCount: 0,
              updateCount: 1,
              deleteCount: 0,
              unchangedCount: 419,
              previewRowsTruncated: false,
              error: null,
              rows: [
                {
                  id: 'update:0',
                  kind: 'update',
                  keyValues: ['ada@example.com'],
                  sourceRow: ['ada@example.com', 'Ada Lovelace'],
                  targetRow: ['ada@example.com', 'Ada'],
                  changedColumns: [1],
                },
              ],
            },
          ],
        }
      }
      case 'db_build_data_compare_sync_sql':
        return {
          compareId: String(args.compareId || 'dcmp_0123456789abcdef0123456789abcdef'),
          targetConnId: 'conn-prod-pg',
          targetSchema: 'public',
          statements: [
            'INSERT INTO "public"."orders" ("id", "status", "amount", "receipt_blob") VALUES (904220, \'paid\', 480, decode(\'deadbeef\', \'hex\'));',
            'UPDATE "public"."orders" SET "status" = \'paid\', "amount" = 1320, "receipt_blob" = decode(\'deadbeef\', \'hex\') WHERE "id" = 904218;',
          ],
          sql: [
            'INSERT INTO "public"."orders" ("id", "status", "amount", "receipt_blob") VALUES (904220, \'paid\', 480, decode(\'deadbeef\', \'hex\'));',
            'UPDATE "public"."orders" SET "status" = \'paid\', "amount" = 1320, "receipt_blob" = decode(\'deadbeef\', \'hex\') WHERE "id" = 904218;',
          ].join('\n'),
          insertCount: 1,
          updateCount: 1,
          deleteCount: 0,
          selectedTables: ['orders'],
        }
      case 'db_apply_data_compare_sync':
        return {
          compareId: String(args.compareId || 'dcmp_0123456789abcdef0123456789abcdef'),
          operationId: String(args.operationId || 'op_cmp_apply_1'),
          targetConnId: 'conn-prod-pg',
          targetSchema: 'public',
          executedStatements: 2,
          affectedRows: 2,
          insertCount: 1,
          updateCount: 1,
          deleteCount: 0,
          selectedTables: ['orders'],
          durationMs: 14,
        }
      // ---- WU-15: Multi-object structure + data transfer & query result direct transfer ----
      case 'db_plan_transfer': {
        const req = args.req || {}
        const conv = req.caseConversion || 'keep'
        const convert = (s) => (conv === 'upper' ? s.toUpperCase() : conv === 'lower' ? s.toLowerCase() : s)
        const srcSchema = req.sourceSchema || 'public'
        const tgtSchema = req.targetSchema || 'reporting'
        const filters = req.tableFilters || {}
        const reqObjs = Array.isArray(req.objects) && req.objects.length > 0
          ? req.objects
          : [
              { name: 'customers', kind: 'table', strategy: 'structureAndData' },
              { name: 'orders', kind: 'table', strategy: 'structureAndData' },
              { name: 'v_daily_revenue', kind: 'view', strategy: 'structureOnly' },
            ]
        const orderRank = (o) => (o.kind === 'view' ? 2 : o.name === 'customers' ? 0 : 1)
        const sorted = [...reqObjs].sort((a, b) => orderRank(a) - orderRank(b))
        const orderedObjects = sorted.map((o, idx) => {
          const tgtName = convert(o.targetName || o.name)
          const isView = o.kind === 'view'
          const whereClause = filters[o.name] || null
          const ddlStmt = isView
            ? `CREATE OR REPLACE VIEW "${tgtSchema}"."${tgtName}" AS\nSELECT date_trunc('day', created_at) AS day, SUM(amount) AS revenue\nFROM "${tgtSchema}"."${convert('orders')}"\nGROUP BY 1;`
            : `CREATE TABLE "${tgtSchema}"."${tgtName}" (\n  "${convert('id')}" bigint NOT NULL PRIMARY KEY,\n  "${convert('status')}" text NOT NULL\n);`
          return {
            order: idx + 1,
            sourceName: o.name,
            targetName: tgtName,
            kind: o.kind || 'table',
            strategy: o.strategy || (isView ? 'structureOnly' : 'structureAndData'),
            estimatedRows: isView ? null : o.name === 'customers' ? 24180 : 128420,
            whereClause,
            dependsOn: o.name === 'orders' ? ['customers'] : isView ? ['orders'] : [],
            needsReview: isView,
            reviewReasons: isView ? ['View definition SQL may require target dialect adjustment'] : [],
            typeMappingSummary: isView ? 'View DDL (manual review)' : 'bigint → bigint · text → text',
            ddlStatements: [ddlStmt],
            indexStatements: o.name === 'orders' ? [`CREATE INDEX "${convert('idx_orders_status')}" ON "${tgtSchema}"."${tgtName}" ("${convert('status')}");`] : [],
            columnMappings: isView
              ? []
              : [
                  { sourceColumn: 'id', targetColumn: convert('id'), sourceType: 'bigint', targetType: 'bigint', lossy: false, note: null },
                  { sourceColumn: 'status', targetColumn: convert('status'), sourceType: 'text', targetType: 'text', lossy: false, note: null },
                ],
          }
        })
        return {
          planId: 'tplan_verify_0123456789abcdef01234567',
          sourceConnId: req.sourceConnId || 'conn-pg-1',
          targetConnId: req.targetConnId || 'conn-pg-1',
          sourceDialect: 'postgres',
          targetDialect: 'postgres',
          sourceSchema: srcSchema,
          targetSchema: tgtSchema,
          caseConversion: conv,
          mode: req.mode || 'append',
          sameInstanceFastPath: (req.sourceConnId || 'conn-pg-1') === (req.targetConnId || 'conn-pg-1'),
          orderedObjects,
          typeMappings: [
            { sourceType: 'bigint', targetType: 'bigint', lossy: false, note: null },
            { sourceType: 'numeric(12,2)', targetType: 'numeric(12,2)', lossy: false, note: null },
            { sourceType: 'bytea', targetType: 'bytea', lossy: false, note: null },
          ],
          ddlPreview: orderedObjects.flatMap(o => o.ddlStatements),
          warnings: [],
          targetFingerprint: 'fp_tr_verify_0123456789abcdef',
        }
      }
      case 'db_start_transfer':
        return {
          operationId: args.operationId || 'op_tr_verify_01',
          planId: args.planId || 'tplan_verify_0123456789abcdef01234567',
          status: 'done',
          objectsCompleted: 3,
          totalObjects: 3,
          rowsTransferred: 152600,
          usedSameInstanceFastPath: true,
          perObject: [
            { sourceName: 'customers', targetName: 'customers', kind: 'table', ddlApplied: true, rowsTransferred: 24180, status: 'done', error: null },
            { sourceName: 'orders', targetName: 'orders', kind: 'table', ddlApplied: true, rowsTransferred: 128420, status: 'done', error: null },
            { sourceName: 'v_daily_revenue', targetName: 'v_daily_revenue', kind: 'view', ddlApplied: true, rowsTransferred: 0, status: 'done', error: null },
          ],
          durationMs: 420,
          warnings: [],
        }
      case 'db_transfer_query_result': {
        const req = args.req || {}
        return {
          operationId: args.operationId || 'op_qr_verify_01',
          status: 'done',
          rowsTransferred: Array.isArray(req.rows) ? req.rows.length : 12,
          tableCreated: Boolean(req.createTable),
          targetTable: req.targetTable || 'query_result_export',
          durationMs: 85,
        }
      }
      // ---- WU-14: Multi-encoding / Create-new-table import & SQL file execution ----
      case 'db_import_preview_bytes':
      case 'db_import_preview': {
        const opts = args.parseOptions || {
          delimiter: ',',
          headerRow: 1,
          dataStartRow: 2,
          trimValues: false,
          emptyStringAsNull: true,
        }
        return {
          fileName: args.fileName || 'orders_gb18030.csv',
          fileType: 'csv',
          sizeBytes: 128,
          columns: ['id', 'amount', 'status'],
          rows: [
            ['1001', '99.50', 'paid'],
            ['1002', 'bad_num', 'pending'],
          ],
          totalRows: 2,
          truncated: false,
          sourceFingerprint: 'e'.repeat(64),
          parseOptions: opts,
          inferredColumns: [
            { name: 'id', inferredType: 'integer', sqlType: 'BIGINT', nullable: false },
            { name: 'amount', inferredType: 'text', sqlType: 'TEXT', nullable: false },
            { name: 'status', inferredType: 'text', sqlType: 'TEXT', nullable: false },
          ],
        }
      }
      case 'db_preview_import_ddl': {
        const sch = args.schema || 'public'
        const tbl = args.table || 'orders_gb18030'
        const cols = Array.isArray(args.columns) ? args.columns : []
        const body = cols.map(c => `  "${c.name}" ${c.sqlType}${c.nullable ? '' : ' NOT NULL'}`).join(',\n')
        return `CREATE TABLE "${sch}"."${tbl}" (\n${body}\n);`
      }
      case 'db_import_table_bytes':
      case 'db_import_table': {
        const token = 'fedcba9876543210fedcba9876543210'
        return {
          rowsImported: 1,
          totalRows: 2,
          rowsFailed: 1,
          rowsSkipped: 0,
          errorRows: [{ rowNumber: 2, error: 'invalid input syntax for type numeric: "bad_num"', values: ['1002', 'bad_num', 'pending'] }],
          errorRowsTruncated: false,
          errorCsvDownloadToken: token,
          errorCsvDownloadUrl: `/api/db/export-download/${token}`,
          errorCsvContent: 'row_number,error,id,amount,status\r\n2,"invalid input syntax",1002,bad_num,pending\r\n',
          operationId: args.operationId || 'op_mock_import_01',
          usedCopy: false,
          createdTable: args.targetMode === 'createNewTable',
        }
      }
      case 'db_sql_file_preview_bytes':
      case 'db_sql_file_preview':
        return {
          fileName: args.fileName || 'restore_dump.sql',
          sizeBytes: 256,
          statementCount: 3,
          fingerprint: 'f'.repeat(64),
          encoding: 'UTF-8',
          includedFiles: [],
        }
      case 'db_inspect_sql_file_tables_bytes':
      case 'db_inspect_sql_file_tables':
        return {
          fileName: args.fileName || 'restore_dump.sql',
          totalStatements: 3,
          globalStatements: 0,
          tables: [
            { name: 'orders', schema: 'public', createCount: 1, insertCount: 1, otherCount: 0, totalStatements: 2 },
            { name: 'customers', schema: 'public', createCount: 0, insertCount: 1, otherCount: 0, totalStatements: 1 },
          ],
        }
      case 'db_run_sql_file_bytes':
      case 'db_run_sql_file': {
        const execId = args.executionId || args.req?.executionId || 'sql-mock-1'
        const token = 'abcdef0123456789abcdef0123456789'
        return {
          executionId: execId,
          status: 'done',
          statementIndex: 3,
          total: 3,
          successCount: 2,
          failureCount: 1,
          affectedRows: 2,
          elapsedMs: 14,
          statementSummary: 'INSERT INTO public.orders ...',
          failureLog: 'file,statement_index,statement_summary,error\r\nrestore_dump.sql,3,"INSERT INTO bad",relation does not exist\r\n',
          failureLogDownloadToken: token,
          failureLogDownloadUrl: `/api/db/export-download/${token}`,
          error: null,
        }
      }
      case 'db_run_sql_files_bytes':
      case 'db_run_sql_files': {
        const execId = args.executionId || args.req?.executionId || 'sql-batch-1'
        return {
          executionId: execId,
          status: 'done',
          totalFiles: 2,
          completedFiles: 2,
          totalStatements: 4,
          successCount: 4,
          failureCount: 0,
          affectedRows: 4,
          elapsedMs: 22,
          fileReceipts: [],
          failures: [],
          failuresTruncated: false,
          error: null,
        }
      }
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
  await page.route('**/api/db/large-value/*', route => route.fulfill({
    status: 200,
    contentType: 'application/octet-stream',
    body: Buffer.from([0x89, 0x50, 0x4e, 0x47]),
  }))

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

    await page.route('**/api/db/export-download/**', async (route) => {
      await route.fulfill({
        status: 200,
        contentType: 'application/octet-stream',
        headers: { 'content-disposition': 'attachment; filename="orders.csv"' },
        body: 'id,amount\r\n1,99.50\r\n',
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
  const { context, page, wsSockets } = await setupContext(browser, mode, viewport, theme)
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

    // Verify DB create basic tab (backdrop, EngineGlyph, group <select>, Vault rows)
    const modalCheck = await evaluateUiInvariants(page, {
      theme,
      expectModal: true,
      expectCheckbox: false,
      expectEngineGlyph: true,
      expectSelects: true,
      expectConnRows: true,
    })
    allFailures.push(...modalCheck.failures.map(f => `[${theme}/${viewport.width}x${viewport.height}/modal] ${f}`))
    agg.selectArrowsMissing += modalCheck.metrics.selectArrowsMissing
    agg.fallbackIcons += modalCheck.metrics.fallbackIcons
    agg.leftStripes += modalCheck.metrics.leftStripes
    agg.wcagFailures += modalCheck.metrics.wcagFailures

    // Capture Create-DB basic view BEFORE switching sub-tabs so screenshot shows pristine initial state
    if (screenshotsDir && viewport.width === 1440 && (suite === 'base' || suite === 'wave0-conn' || suite === 'wave0' || suite === 'all')) {
      fs.mkdirSync(screenshotsDir, { recursive: true })
      const prefix = suite === 'wave0-conn' ? 'wu01' : 'wu03'
      await page.screenshot({ path: path.join(screenshotsDir, `${prefix}-${mode}-${theme}-modal-new-db.png`), animations: 'disabled' })
    }

    // Verify SSL / TLS tab custom checkbox (appearance: none)
    await page.locator('[data-testid="db-tab-ssl"]').click()
    const sslCheckbox = page.locator('[data-testid="conn-modal"] input[type="checkbox"]').first()
    await sslCheckbox.check()
    const sslCheck = await evaluateUiInvariants(page, {
      theme,
      expectModal: true,
      expectCheckbox: true,
      expectEngineGlyph: false,
      expectSelects: true,
      expectConnRows: true,
    })
    await sslCheckbox.uncheck()
    allFailures.push(...sslCheck.failures.map(f => `[${theme}/${viewport.width}x${viewport.height}/modal-ssl] ${f}`))
    agg.selectArrowsMissing += sslCheck.metrics.selectArrowsMissing
    agg.fallbackIcons += sslCheck.metrics.fallbackIcons
    agg.leftStripes += sslCheck.metrics.leftStripes
    agg.wcagFailures += sslCheck.metrics.wcagFailures

    const runWave0Ro = suite === 'wave0-ro' || suite === 'wave0' || suite === 'all'
    if (runWave0Ro) {
      // Verify SSL mode <-> sslNoVerify linkage
      await sslCheckbox.check()
      await page.locator('[data-testid="ssl-no-verify-checkbox"]').check()
      const modeAfterNoVerify = await page.locator('[data-testid="ssl-mode-select"]').inputValue()
      if (modeAfterNoVerify !== 'require') {
        allFailures.push(`[${theme}/${viewport.width}x${viewport.height}/wave0-ro:ssl] checking sslNoVerify should downgrade verify-full -> require, got ${modeAfterNoVerify}`)
      }
      await page.locator('[data-testid="ssl-mode-select"]').selectOption('verify-full')
      if (await page.locator('[data-testid="ssl-no-verify-checkbox"]').isChecked()) {
        allFailures.push(`[${theme}/${viewport.width}x${viewport.height}/wave0-ro:ssl] selecting verify-full must uncheck sslNoVerify`)
      }
      await page.locator('[data-testid="ssl-mode-select"]').selectOption('disable')
      if (!(await page.locator('[data-testid="ssl-ca-cert-input"]').isDisabled())) {
        allFailures.push(`[${theme}/${viewport.width}x${viewport.height}/wave0-ro:ssl] sslMode=disable must disable CA cert input`)
      }
      await sslCheckbox.uncheck()

      // Verify Safety & Timeouts tab
      await page.locator('[data-testid="db-tab-safety"]').click()
      await page.waitForSelector('[data-testid="safety-tab-panel"]', { timeout: 5000 })
      const safetyCheck = await evaluateUiInvariants(page, {
        theme,
        expectModal: true,
        expectCheckbox: false,
        expectEngineGlyph: false,
        expectSelects: false,
        expectConnRows: true,
      })
      allFailures.push(...safetyCheck.failures.map(f => `[${theme}/${viewport.width}x${viewport.height}/wave0-ro:safety] ${f}`))
      agg.selectArrowsMissing += safetyCheck.metrics.selectArrowsMissing
      agg.fallbackIcons += safetyCheck.metrics.fallbackIcons
      agg.leftStripes += safetyCheck.metrics.leftStripes
      agg.wcagFailures += safetyCheck.metrics.wcagFailures
      if (screenshotsDir && viewport.width === 1440 && theme === 'dawn') {
        fs.mkdirSync(screenshotsDir, { recursive: true })
        await page.screenshot({ path: path.join(screenshotsDir, `wu02-${mode}-${theme}-modal-safety.png`), animations: 'disabled' })
      }
    }

    await page.locator('[data-testid="db-tab-basic"]').click()

    const runWave0Conn = suite === 'wave0-conn' || suite === 'wave0' || suite === 'all'
    if (runWave0Conn) {
      // 1a. Modal shell geometry + transparent 4 sub-tabs + kind-cards height stability (<= 1px)
      const shellCheck = await page.evaluate(() => {
        const errs = []
        const card = document.querySelector('[data-testid="conn-modal"]')
        if (!card) {
          errs.push('missing [data-testid="conn-modal"]')
        } else {
          const rect = card.getBoundingClientRect()
          if (rect.width < 580 || rect.width > 624) {
            errs.push(`modal width=${Math.round(rect.width)}px outside expected ~620px`)
          }
          const radius = getComputedStyle(card).borderRadius
          if (!radius.startsWith('18px')) {
            errs.push(`modal borderRadius=${radius}, expected 18px`)
          }
        }
        const subtabs = document.querySelector('[data-testid="db-subtabs"]')
        if (!subtabs) {
          errs.push('missing [data-testid="db-subtabs"]')
        } else {
          const bg = getComputedStyle(subtabs).backgroundColor
          if (bg !== 'rgba(0, 0, 0, 0)' && bg !== 'transparent') {
            errs.push(`db-subtabs background is "${bg}", expected transparent`)
          }
          const tabs = subtabs.querySelectorAll('[role="tab"]')
          if (tabs.length !== 4) {
            errs.push(`db-subtabs has ${tabs.length} tabs, expected 4`)
          }
        }
        const kindBox = document.querySelector('[data-testid="kind-cards"]')
        const hDb = kindBox ? kindBox.getBoundingClientRect().height : 0
        return { errs, hDb }
      })
      allFailures.push(...shellCheck.errs.map(f => `[${theme}/${viewport.width}x${viewport.height}/wave0-conn] ${f}`))

      // Switch to Host mode & check height stability <= 1px + no DB sub-tabs + Web protocol filtering
      await page.locator('[data-testid="kind-card-host"]').click()
      const hostInfo = await page.evaluate((hDb) => {
        const errs = []
        const kindBox = document.querySelector('[data-testid="kind-cards"]')
        const hHost = kindBox ? kindBox.getBoundingClientRect().height : 0
        if (Math.abs(hHost - hDb) > 1) {
          errs.push(`kind-cards height shifted by ${Math.abs(hHost - hDb).toFixed(2)}px (${hDb.toFixed(1)} -> ${hHost.toFixed(1)})`)
        }
        if (document.querySelector('[data-testid="db-subtabs"]')) {
          errs.push('Host mode must not render DB sub-tabs')
        }
        const modalText = document.querySelector('[data-testid="conn-modal"]')?.textContent || ''
        return { errs, modalText }
      }, shellCheck.hDb)
      allFailures.push(...hostInfo.errs.map(f => `[${theme}/${viewport.width}x${viewport.height}/wave0-conn:host] ${f}`))
      if (mode === 'server') {
        for (const forbidden of ['RDP', 'Serial']) {
          if (await page.locator('[data-testid="conn-modal"] button', { hasText: new RegExp(`^${forbidden}$`) }).count() > 0) {
            allFailures.push(`[${theme}/${viewport.width}x${viewport.height}/wave0-conn:host] Web mode must hide ${forbidden} protocol`)
          }
        }
      }
      const hostInv = await evaluateUiInvariants(page, {
        theme,
        expectModal: true,
        expectCheckbox: false,
        expectEngineGlyph: false,
        expectSelects: true,
        expectConnRows: true,
      })
      allFailures.push(...hostInv.failures.map(f => `[${theme}/${viewport.width}x${viewport.height}/wave0-conn:host] ${f}`))
      agg.selectArrowsMissing += hostInv.metrics.selectArrowsMissing
      agg.fallbackIcons += hostInv.metrics.fallbackIcons
      agg.leftStripes += hostInv.metrics.leftStripes
      agg.wcagFailures += hostInv.metrics.wcagFailures

      if (screenshotsDir && viewport.width === 1440 && theme === 'dawn') {
        await page.screenshot({ path: path.join(screenshotsDir, `wu01-${mode}-${theme}-modal-new-host.png`), animations: 'disabled' })
      }

      // Switch back to DB mode → open SSH / Proxy tab
      await page.locator('[data-testid="kind-card-db"]').click()
      await page.locator('[data-testid="db-tab-transport"]').click()
      await page.locator('[data-testid="transport-enable-toggle"] [role="switch"]').click()
      await page.waitForSelector('[data-testid="transport-route-preview"]', { timeout: 5000 })

      const checkRouteNoHardcodedIp = async (label, expectedSubstr) => {
        const text = (await page.locator('[data-testid="transport-route-preview"]').textContent()) || ''
        if (text.includes('10.0.4.2')) {
          allFailures.push(`[${theme}/${viewport.width}x${viewport.height}/wave0-conn:${label}] route preview contains hardcoded 10.0.4.2: ${text}`)
        }
        if (!text.includes('<host>:')) {
          allFailures.push(`[${theme}/${viewport.width}x${viewport.height}/wave0-conn:${label}] unfilled host should display <host>:<port>, got: ${text}`)
        }
        if (expectedSubstr && !text.includes(expectedSubstr)) {
          allFailures.push(`[${theme}/${viewport.width}x${viewport.height}/wave0-conn:${label}] route preview missing "${expectedSubstr}", got: ${text}`)
        }
      }

      // Mode 1: SSH Tunnel (reusing seeded Vault host prod-bastion)
      await checkRouteNoHardcodedIp('ssh-reuse', 'prod-bastion:22')
      // Click Test Transport and verify db_test_transport response renders
      await page.locator('[data-testid="btn-test-transport"]').click()
      await page.locator('[data-testid="btn-test-transport"]', { hasText: /6\s*ms/ }).waitFor({ state: 'visible', timeout: 5000 })

      const transportInv = await evaluateUiInvariants(page, {
        theme,
        expectModal: true,
        expectCheckbox: false,
        expectEngineGlyph: false,
        expectSelects: false,
        expectConnRows: true,
      })
      allFailures.push(...transportInv.failures.map(f => `[${theme}/${viewport.width}x${viewport.height}/wave0-conn:transport] ${f}`))
      agg.selectArrowsMissing += transportInv.metrics.selectArrowsMissing
      agg.fallbackIcons += transportInv.metrics.fallbackIcons
      agg.leftStripes += transportInv.metrics.leftStripes
      agg.wcagFailures += transportInv.metrics.wcagFailures

      if (screenshotsDir && viewport.width === 1440) {
        await page.screenshot({ path: path.join(screenshotsDir, `wu01-${mode}-${theme}-modal-transport.png`), animations: 'disabled' })
      }

      // Mode 2: SOCKS5
      await page.locator('[data-testid="conn-modal"] button', { hasText: /^SOCKS5$/ }).click()
      await checkRouteNoHardcodedIp('socks5', 'SOCKS5')

      // Mode 3: HTTP Proxy
      await page.locator('[data-testid="conn-modal"] button', { hasText: /HTTP 代理|HTTP Proxy/ }).click()
      await checkRouteNoHardcodedIp('http-proxy', 'HTTP')

      // Verify file DB (SQLite) hides SSH/Proxy and SSL/TLS tabs
      await page.locator('[data-testid="db-tab-basic"]').click()
      await page.locator('[data-testid="conn-modal"] button:has(.engine-glyph)').first().click()
      await page.locator('[data-testid="conn-modal"] button', { hasText: /^SQLite$/ }).first().click()
      if ((await page.locator('[data-testid="db-tab-transport"]').count()) > 0 || (await page.locator('[data-testid="db-tab-ssl"]').count()) > 0) {
        allFailures.push(`[${theme}/${viewport.width}x${viewport.height}/wave0-conn:sqlite] file DB must hide SSH/Proxy and SSL/TLS tabs`)
      }
    }

    // Close NewConnectionModal via its explicit close (×) button
    await page.locator('[data-modal-backdrop="true"] button:has(svg[data-icon="x"])').first().click()
    await page.waitForSelector('[data-modal-backdrop="true"]', { state: 'hidden', timeout: 5000 })

    // Vault right-click context menu → Edit Connection modal (wave0-conn)
    if (runWave0Conn) {
      const pgRowCtx = page.locator('[data-testid="conn-row"]', { hasText: 'prod-orders-pg' }).first()
      await pgRowCtx.click({ button: 'right' })
      await page.waitForSelector('[data-testid="vault-context-menu"]', { timeout: 5000 })
      const menuItems = await page.locator('[data-testid="vault-context-menu"] [role="menuitem"]').count()
      if (menuItems !== 4) {
        allFailures.push(`[${theme}/${viewport.width}x${viewport.height}/wave0-conn:ctx] expected 4 Vault context menu items, got ${menuItems}`)
      }
      await page.locator('[data-testid="vault-context-menu"] [role="menuitem"]', { hasText: /编辑连接|Edit connection/ }).click()
      await page.waitForSelector('[data-testid="conn-modal"]', { timeout: 5000 })
      if ((await page.locator('[data-testid="kind-cards"]').count()) > 0) {
        allFailures.push(`[${theme}/${viewport.width}x${viewport.height}/wave0-conn:edit] Edit mode must hide Host/DB kind cards`)
      }
      const editInv = await evaluateUiInvariants(page, {
        theme,
        expectModal: true,
        expectCheckbox: false,
        expectEngineGlyph: true,
        expectSelects: true,
        expectConnRows: true,
      })
      allFailures.push(...editInv.failures.map(f => `[${theme}/${viewport.width}x${viewport.height}/wave0-conn:edit] ${f}`))
      agg.selectArrowsMissing += editInv.metrics.selectArrowsMissing
      agg.fallbackIcons += editInv.metrics.fallbackIcons
      agg.leftStripes += editInv.metrics.leftStripes
      agg.wcagFailures += editInv.metrics.wcagFailures

      if (screenshotsDir && viewport.width === 1440) {
        await page.screenshot({ path: path.join(screenshotsDir, `wu01-${mode}-${theme}-modal-edit-db.png`), animations: 'disabled' })
      }

      await page.locator('[data-modal-backdrop="true"] button:has(svg[data-icon="x"])').first().click()
      await page.waitForSelector('[data-modal-backdrop="true"]', { state: 'hidden', timeout: 5000 })
    }

    // Step 2: Connect to the seeded PostgreSQL profile → open DbWorkbench → DataGrid + SqlConsole!
    const pgRow = page.locator('[data-testid="conn-row"]', { hasText: 'prod-orders-pg' }).first()
    if (runWave0Ro) {
      // Vault PROD outline badge check + zero left vertical stripe
      const prodBadgeCheck = await page.evaluate(() => {
        const errs = []
        const rows = Array.from(document.querySelectorAll('[data-testid="conn-row"]'))
        const pg = rows.find(r => (r.textContent || '').includes('prod-orders-pg'))
        if (!pg) {
          errs.push('missing prod-orders-pg row in Vault')
        } else {
          const badge = pg.querySelector('[data-testid="conn-prod-badge"]')
          if (!badge || (badge.textContent || '').trim() !== 'PROD') {
            errs.push('prod-orders-pg Vault row missing outline PROD badge')
          } else {
            const st = getComputedStyle(badge)
            if (parseFloat(st.borderTopWidth) < 0.5) {
              errs.push(`Vault PROD badge expected outline border, got borderTopWidth=${st.borderTopWidth}`)
            }
          }
          const rowSt = getComputedStyle(pg)
          if (parseFloat(rowSt.borderLeftWidth) >= 2) {
            errs.push(`Vault PROD row must have ZERO left vertical stripe, got borderLeftWidth=${rowSt.borderLeftWidth}`)
          }
        }
        return errs
      })
      allFailures.push(...prodBadgeCheck.map(f => `[${theme}/${viewport.width}x${viewport.height}/wave0-ro:vault] ${f}`))
    }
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
    await page.waitForSelector('[data-testid="grid-row"]', { timeout: 5000 })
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

    const runWave1Grid = suite === 'wave1-grid' || suite === 'wave1' || suite === 'all'
    if (runWave1Grid) {
      await page.waitForSelector('[data-testid="large-value-pill"]', { timeout: 5000 })
      const wave1GridCheck = await page.evaluate(() => {
        const errs = []
        const rows = [...document.querySelectorAll('[data-testid="grid-row"]')]
        if (rows.length === 0) {
          errs.push('matched 0 [data-testid="grid-row"] elements')
        } else if (rows.length >= 120) {
          errs.push(`mounted ${rows.length} grid rows, expected < 120 via virtualization`)
        }
        // Monochrome restraint: zero colored status dots inside DataGrid rows
        const statusDots = document.querySelectorAll('[data-testid="grid-row"] .dot')
        if (statusDots.length > 0) {
          errs.push(`found ${statusDots.length} forbidden colored status .dot elements inside DataGrid`)
        }
        // Zero left vertical stripes on grid cells
        const cells = [...document.querySelectorAll('[data-testid="grid-row"] > *')]
        for (const c of cells) {
          const st = getComputedStyle(c)
          if (parseFloat(st.borderLeftWidth) >= 2) {
            errs.push(`grid cell has forbidden vertical left border (${st.borderLeftWidth})`)
          }
        }
        // Verify BYTEA capsule presence & zero clipping inside its fixed column track
        const byteaPills = [...document.querySelectorAll('[data-testid="large-value-pill"][data-large-kind="binary"]')]
        if (byteaPills.length === 0) {
          errs.push('matched 0 BYTEA large-value pills')
        }
        for (const pill of [...document.querySelectorAll('[data-testid="large-value-pill"]')]) {
          const text = (pill.textContent || '').trim()
          if (pill.scrollWidth > pill.clientWidth + 1) {
            errs.push(`large-value pill "${text}" text clipped (scrollWidth=${pill.scrollWidth} > clientWidth=${pill.clientWidth})`)
          }
          const cell = pill.parentElement
          if (cell) {
            const pRect = pill.getBoundingClientRect()
            const cRect = cell.getBoundingClientRect()
            if (pRect.width <= 0 || pRect.left < cRect.left - 1 || pRect.right > cRect.right + 1 || pRect.top < cRect.top - 1 || pRect.bottom > cRect.bottom + 1) {
              errs.push(`large-value pill "${text}" clipped against cell bounds (pill=${Math.round(pRect.left)}..${Math.round(pRect.right)} vs cell=${Math.round(cRect.left)}..${Math.round(cRect.right)})`)
            }
          }
        }
        return errs
      })
      allFailures.push(...wave1GridCheck.map(f => `[${theme}/${viewport.width}x${viewport.height}/wave1-grid:pills] ${f}`))

      // Programmatic vertical + horizontal scroll: verify header & row first-column alignment <= 1px
      const scrollAlign = await page.evaluate(async () => {
        const scroller = document.querySelector('[data-testid="grid-scroll-container"]')
        if (!scroller) return ['missing [data-testid="grid-scroll-container"]']
        scroller.scrollTop = 720
        scroller.scrollLeft = 220
        scroller.dispatchEvent(new Event('scroll'))
        await new Promise(r => requestAnimationFrame(() => requestAnimationFrame(r)))

        const errs = []
        const mountedRows = [...document.querySelectorAll('[data-testid="grid-row"]')]
        if (mountedRows.length === 0 || mountedRows.length >= 120) {
          errs.push(`after scroll mounted ${mountedRows.length} rows (expected > 0 && < 120)`)
        }
        const firstRow = mountedRows[0]
        if (!firstRow) return errs
        const firstIdx = Number(firstRow.getAttribute('data-row-index') || '0')
        if (firstIdx <= 0) {
          errs.push(`vertical virtualizer did not advance row index after scrollTop=720 (firstIdx=${firstIdx})`)
        }

        const headerRownum = document.querySelector('[data-testid="grid-header-rownum"]')
        const rowRownum = firstRow.querySelector('[data-row-select]')
        if (headerRownum && rowRownum) {
          const delta = Math.abs(headerRownum.getBoundingClientRect().left - rowRownum.getBoundingClientRect().left)
          if (delta > 1) {
            errs.push(`sticky # column header/row drift=${delta.toFixed(2)}px (> 1px)`)
          }
        } else {
          errs.push('missing header or row sticky # cell')
        }

        const firstHeaderCol = document.querySelector('[data-grid-header] [data-col-index]')
        if (!firstHeaderCol) {
          errs.push('missing [data-grid-header] [data-col-index]')
        } else {
          const colIdx = firstHeaderCol.getAttribute('data-col-index')
          const matchingRowCol = firstRow.querySelector(`[data-col-index="${colIdx}"]`)
          if (!matchingRowCol) {
            errs.push(`row missing matching data-col-index="${colIdx}"`)
          } else {
            const delta = Math.abs(firstHeaderCol.getBoundingClientRect().left - matchingRowCol.getBoundingClientRect().left)
            if (delta > 1) {
              errs.push(`first data column (col=${colIdx}) header/row left drift=${delta.toFixed(2)}px (> 1px)`)
            }
          }
        }

        // Scroll back to origin for visual inspection & drawer test
        scroller.scrollTop = 0
        scroller.scrollLeft = 0
        scroller.dispatchEvent(new Event('scroll'))
        await new Promise(r => requestAnimationFrame(() => requestAnimationFrame(r)))
        return errs
      })
      allFailures.push(...scrollAlign.map(f => `[${theme}/${viewport.width}x${viewport.height}/wave1-grid:scroll] ${f}`))

      if (screenshotsDir && viewport.width === 1440) {
        fs.mkdirSync(screenshotsDir, { recursive: true })
        await page.screenshot({ path: path.join(screenshotsDir, `wu04-${mode}-${theme}-grid.png`), animations: 'disabled' })
      }

      // Click BYTEA capsule -> verify chunked large-value inspector opens & loads streamed chunk bytes
      await page.locator('[data-testid="large-value-pill"][data-large-kind="binary"]').first().click()
      await page.locator('[data-testid="large-value-load-more"]').waitFor({ state: 'visible', timeout: 5000 })
      const inspectorText = (await page.locator('[data-testid="db-value-content"]').textContent()) || ''
      if (!/00000000\s+89 50 4e 47/i.test(inspectorText)) {
        allFailures.push(`[${theme}/${viewport.width}x${viewport.height}/wave1-grid:inspector] expected streamed 8-byte hex dump in inspector, got: "${inspectorText.slice(0, 80)}"`)
      }

      if (screenshotsDir && viewport.width === 1440 && theme === 'dawn') {
        await page.screenshot({ path: path.join(screenshotsDir, `wu04-${mode}-${theme}-inspector.png`), animations: 'disabled' })
      }

      // Close large-value inspector
      await page.locator('aside[role="complementary"] button:has(svg[data-icon="x"])').first().click()
      await page.waitForSelector('[data-testid="db-value-content"]', { state: 'hidden', timeout: 5000 })

      // WU-05: Dirty cell (zero left vertical stripe, top-right 4px amber dot, hover revert), 3-color change dots, and floating Cmd/Ctrl+F find & replace bar
      const statusCell = page.locator('[data-testid="grid-row"][data-row-index="0"] [data-col-index="2"]').first()
      await statusCell.dblclick()
      const editInput = page.locator('[data-testid="grid-row"][data-row-index="0"] input').first()
      await editInput.waitFor({ state: 'visible', timeout: 5000 })
      await editInput.fill('shipped')
      await editInput.press('Enter')
      await page.waitForSelector('.db-grid-cell-edited', { timeout: 5000 })
      // Move cursor away from row 0 so the non-hovered 4px top-right amber dot is rendered visibly
      await page.mouse.move(20, 20)

      const dirtyCellCheck = await page.evaluate(() => {
        const errs = []
        const dirty = document.querySelector('.db-grid-cell-edited')
        if (!dirty) return ['missing .db-grid-cell-edited after inline edit']
        const st = getComputedStyle(dirty)
        if ((parseFloat(st.borderLeftWidth) || 0) >= 2) {
          errs.push(`dirty cell has forbidden left vertical border (${st.borderLeftWidth})`)
        }
        const before = getComputedStyle(dirty, '::before')
        if (before && before.content && before.content !== 'none' && before.content !== 'normal') {
          const bw = parseFloat(before.width) || 0
          const bh = parseFloat(before.height) || 0
          if (bw > 0 && bh >= 12) {
            errs.push(`dirty cell has forbidden ::before left stripe (${bw}x${bh})`)
          }
        }
        const after = getComputedStyle(dirty, '::after')
        const aw = parseFloat(after.width) || 0
        const ah = parseFloat(after.height) || 0
        if (after.display === 'none' || Math.abs(aw - 4) > 0.5 || Math.abs(ah - 4) > 0.5) {
          errs.push(`dirty cell ::after dot expected visible 4x4px, got display=${after.display} ${aw}x${ah}px`)
        }
        if (!dirty.querySelector('.cell-revert')) {
          errs.push('dirty cell missing hover .cell-revert button')
        }
        const dots = document.querySelector('[data-testid="dg-change-dots"]')
        const editedDot = document.querySelector('[data-testid="dg-dot-edited"]')
        const newDot = document.querySelector('[data-testid="dg-dot-new"]')
        const delDot = document.querySelector('[data-testid="dg-dot-deleted"]')
        if (!dots || !editedDot || !newDot || !delDot) {
          errs.push('missing 3-color change dots in DataGrid status bar')
        } else if (parseFloat(getComputedStyle(editedDot).opacity) < 0.9) {
          errs.push(`edited change dot should be active (opacity=1), got ${getComputedStyle(editedDot).opacity}`)
        }
        return errs
      })
      allFailures.push(...dirtyCellCheck.map(f => `[${theme}/${viewport.width}x${viewport.height}/wave1-grid:wu05-dirty] ${f}`))

      // Trigger Cmd/Ctrl+F floating find & replace bar
      const gridContainer = page.locator('[data-testid="grid-scroll-container"]')
      await gridContainer.focus()
      await page.keyboard.press('Control+f')
      await page.waitForSelector('[data-testid="dg-find-bar"]', { timeout: 5000 })
      await page.locator('[data-testid="dg-find-input"]').fill('pending')
      await page.waitForSelector('[data-find-hit="true"]', { timeout: 5000 })

      const findBarCheck = await page.evaluate(() => {
        const errs = []
        const bar = document.querySelector('[data-testid="dg-find-bar"]')
        const host = document.querySelector('.db-grid-content')
        if (!bar || !host) return ['missing #dg-find-bar or .db-grid-content']
        const br = bar.getBoundingClientRect()
        const hr = host.getBoundingClientRect()
        if (br.width <= 0 || br.height <= 0) {
          errs.push('#dg-find-bar has zero dimensions')
        }
        if (br.left < hr.left - 1 || br.right > hr.right + 1 || br.top < hr.top - 1 || br.bottom > window.innerHeight + 1) {
          errs.push(`#dg-find-bar overflows container/viewport (bar=${Math.round(br.left)},${Math.round(br.top)}..${Math.round(br.right)},${Math.round(br.bottom)} vs host=${Math.round(hr.left)},${Math.round(hr.top)}..${Math.round(hr.right)},${Math.round(hr.bottom)})`)
        }
        const hits = document.querySelectorAll('[data-find-hit="true"]').length
        if (hits === 0) {
          errs.push('expected >= 1 highlighted [data-find-hit="true"] cell for query "pending"')
        }
        return errs
      })
      allFailures.push(...findBarCheck.map(f => `[${theme}/${viewport.width}x${viewport.height}/wave1-grid:wu05-find] ${f}`))

      const wu05Inv = await evaluateUiInvariants(page, {
        theme,
        expectModal: false,
        expectCheckbox: false,
        expectEngineGlyph: false,
        expectSelects: true,
        expectConnRows: true,
      })
      allFailures.push(...wu05Inv.failures.map(f => `[${theme}/${viewport.width}x${viewport.height}/wave1-grid:wu05-inv] ${f}`))
      agg.selectArrowsMissing += wu05Inv.metrics.selectArrowsMissing
      agg.fallbackIcons += wu05Inv.metrics.fallbackIcons
      agg.leftStripes += wu05Inv.metrics.leftStripes
      agg.wcagFailures += wu05Inv.metrics.wcagFailures

      if (screenshotsDir && viewport.width === 1440) {
        fs.mkdirSync(screenshotsDir, { recursive: true })
        await page.screenshot({ path: path.join(screenshotsDir, `wu05-${mode}-${theme}-grid-edit-find.png`), animations: 'disabled' })
      }

      // Close find bar and revert dirty cell cleanly so subsequent suites start pristine
      await page.locator('[data-testid="dg-find-close"]').click()
      await page.waitForSelector('[data-testid="dg-find-bar"]', { state: 'hidden', timeout: 5000 })
      await page.locator('.db-grid-cell-edited').first().hover()
      await page.locator('.db-grid-cell-edited .cell-revert').first().click()
      await page.waitForSelector('.db-grid-cell-edited', { state: 'hidden', timeout: 5000 })

      // Verify Custom Copy Extractor modal once at 1440 (Dawn + Amber/Grove dark backdrop check)
      if (viewport.width === 1440) {
        await statusCell.click({ button: 'right' })
        await page.locator('[role="menu"] [role="menuitem"]', { hasText: /自定义提取器|Copy with custom extractor/ }).click()
        await page.waitForSelector('[data-testid="dg-extractor-modal"]', { timeout: 5000 })
        const extInv = await evaluateUiInvariants(page, {
          theme,
          expectModal: true,
          expectCheckbox: true,
          expectEngineGlyph: false,
          expectSelects: true,
          expectConnRows: true,
        })
        allFailures.push(...extInv.failures.map(f => `[${theme}/${viewport.width}x${viewport.height}/wave1-grid:wu05-extractor] ${f}`))
        agg.selectArrowsMissing += extInv.metrics.selectArrowsMissing
        agg.fallbackIcons += extInv.metrics.fallbackIcons
        agg.leftStripes += extInv.metrics.leftStripes
        agg.wcagFailures += extInv.metrics.wcagFailures
        if (screenshotsDir && theme === 'dawn') {
          await page.screenshot({ path: path.join(screenshotsDir, `wu05-${mode}-${theme}-extractor.png`), animations: 'disabled' })
        }
        await page.locator('[data-testid="dg-extractor-modal"] button:has(svg[data-icon="x"])').first().click()
        await page.waitForSelector('[data-testid="dg-extractor-modal"]', { state: 'hidden', timeout: 5000 })
      }

      // WU-06: 9-metric selection pill (#dg-metrics-pill / #pop-metrics), FK preview (#pop-fk),
      // distinct values popover (#pop-distinct), auto-refresh split menu, and 3-tab drawer (#dg-drawer)
      const assertInViewport = async (selector, label) => {
        const err = await page.evaluate((sel) => {
          const el = document.querySelector(sel)
          if (!el) return `missing element ${sel}`
          const r = el.getBoundingClientRect()
          if (r.width <= 0 || r.height <= 0) return `${sel} has zero dimensions`
          if (r.left < -1 || r.top < -1 || r.right > window.innerWidth + 1 || r.bottom > window.innerHeight + 1) {
            return `${sel} overflows viewport (${Math.round(r.left)},${Math.round(r.top)}..${Math.round(r.right)},${Math.round(r.bottom)} vs ${window.innerWidth}x${window.innerHeight})`
          }
          return null
        }, selector)
        if (err) {
          allFailures.push(`[${theme}/${viewport.width}x${viewport.height}/wave1-grid:${label}] ${err}`)
        }
      }

      // ① Single cell hides #dg-metrics-pill; multi-cell range shows it with 9 metrics inside viewport
      const amountCell0 = page.locator('[data-testid="grid-row"][data-row-index="0"] [data-col-index="3"]').first()
      const amountCell3 = page.locator('[data-testid="grid-row"][data-row-index="3"] [data-col-index="3"]').first()
      await amountCell0.click()
      if ((await page.locator('#dg-metrics-pill').count()) !== 0) {
        allFailures.push(`[${theme}/${viewport.width}x${viewport.height}/wave1-grid:wu06-metrics] #dg-metrics-pill must be hidden for single-cell selection`)
      }
      await amountCell3.click({ modifiers: ['Shift'] })
      await page.waitForSelector('#dg-metrics-pill', { state: 'visible', timeout: 5000 })
      await page.locator('#dg-metrics-pill').click()
      await page.waitForSelector('#pop-metrics', { state: 'visible', timeout: 5000 })
      const metricRowCount = await page.locator('#pop-metrics [data-testid^="dg-metric-row-"]').count()
      if (metricRowCount !== 9) {
        allFailures.push(`[${theme}/${viewport.width}x${viewport.height}/wave1-grid:wu06-metrics] expected 9 metrics in #pop-metrics, got ${metricRowCount}`)
      }
      await assertInViewport('#pop-metrics', 'wu06-pop-metrics')
      const wu06MetricsInv = await evaluateUiInvariants(page, {
        theme,
        expectModal: false,
        expectCheckbox: false,
        expectEngineGlyph: false,
        expectSelects: true,
        expectConnRows: true,
      })
      allFailures.push(...wu06MetricsInv.failures.map(f => `[${theme}/${viewport.width}x${viewport.height}/wave1-grid:wu06-metrics-inv] ${f}`))
      agg.selectArrowsMissing += wu06MetricsInv.metrics.selectArrowsMissing
      agg.fallbackIcons += wu06MetricsInv.metrics.fallbackIcons
      agg.leftStripes += wu06MetricsInv.metrics.leftStripes
      agg.wcagFailures += wu06MetricsInv.metrics.wcagFailures

      if (screenshotsDir && viewport.width === 1440) {
        fs.mkdirSync(screenshotsDir, { recursive: true })
        await page.screenshot({ path: path.join(screenshotsDir, `wu06-${mode}-${theme}-metrics.png`), animations: 'disabled' })
      }
      await page.locator('[data-testid="dg-metric-row-median"]').click()
      await page.waitForSelector('#pop-metrics', { state: 'hidden', timeout: 5000 })

      // ② FK cell text click only selects (does NOT open #pop-fk); trailing ↗ opens #pop-fk within viewport
      const fkTextSpan = page.locator('[data-testid="grid-row"][data-row-index="0"] [data-col-index="1"] .db-fk-cell > span').first()
      await fkTextSpan.click()
      if ((await page.locator('[data-testid="pop-fk"]').count()) !== 0) {
        allFailures.push(`[${theme}/${viewport.width}x${viewport.height}/wave1-grid:wu06-fk] clicking FK cell text must NOT open #pop-fk`)
      }
      await page.locator('[data-testid="fk-jump-0-customer_id"]').click()
      await page.waitForSelector('[data-testid="pop-fk"]', { state: 'visible', timeout: 5000 })
      await page.waitForFunction(
        () => (document.querySelector('[data-testid="pop-fk"]')?.textContent || '').includes('Acme Cloud Corp'),
        null,
        { timeout: 5000 },
      )
      await assertInViewport('[data-testid="pop-fk"]', 'wu06-pop-fk')
      const wu06FkInv = await evaluateUiInvariants(page, {
        theme,
        expectModal: false,
        expectCheckbox: false,
        expectEngineGlyph: false,
        expectSelects: true,
        expectConnRows: true,
      })
      allFailures.push(...wu06FkInv.failures.map(f => `[${theme}/${viewport.width}x${viewport.height}/wave1-grid:wu06-fk-inv] ${f}`))
      agg.selectArrowsMissing += wu06FkInv.metrics.selectArrowsMissing
      agg.fallbackIcons += wu06FkInv.metrics.fallbackIcons
      agg.leftStripes += wu06FkInv.metrics.leftStripes
      agg.wcagFailures += wu06FkInv.metrics.wcagFailures
      if (screenshotsDir && viewport.width === 1440) {
        fs.mkdirSync(screenshotsDir, { recursive: true })
        await page.screenshot({ path: path.join(screenshotsDir, `wu06-${mode}-${theme}-fk-preview.png`), animations: 'disabled' })
      }
      await page.locator('[data-testid="pop-fk"] button:has(svg[data-icon="x"])').first().click()
      await page.waitForSelector('[data-testid="pop-fk"]', { state: 'hidden', timeout: 5000 })

      // ③ Column distinct values popover within viewport + custom checkboxes + NULL bucket
      await page.locator('[data-testid="col-distinct-btn-status"]').click({ force: true })
      await page.waitForSelector('[data-testid="dg-distinct-popover"]', { state: 'visible', timeout: 5000 })
      await page.waitForFunction(
        () => {
          const text = document.querySelector('[data-testid="dg-distinct-popover"]')?.textContent || ''
          return text.includes('paid') && text.includes('NULL')
        },
        null,
        { timeout: 5000 },
      )
      await assertInViewport('[data-testid="dg-distinct-popover"]', 'wu06-pop-distinct')
      const wu06DistinctInv = await evaluateUiInvariants(page, {
        theme,
        expectModal: false,
        expectCheckbox: true,
        expectEngineGlyph: false,
        expectSelects: true,
        expectConnRows: true,
      })
      allFailures.push(...wu06DistinctInv.failures.map(f => `[${theme}/${viewport.width}x${viewport.height}/wave1-grid:wu06-distinct-inv] ${f}`))
      agg.selectArrowsMissing += wu06DistinctInv.metrics.selectArrowsMissing
      agg.fallbackIcons += wu06DistinctInv.metrics.fallbackIcons
      agg.leftStripes += wu06DistinctInv.metrics.leftStripes
      agg.wcagFailures += wu06DistinctInv.metrics.wcagFailures
      await page.locator('[data-testid="dg-distinct-popover"] button:has(svg[data-icon="x"])').first().click()
      await page.waitForSelector('[data-testid="dg-distinct-popover"]', { state: 'hidden', timeout: 5000 })

      // ④ Auto-refresh split dropdown stays inside viewport
      await page.locator('#btn-autorefresh-menu').click()
      await page.waitForSelector('[data-testid="dg-autorefresh-menu"]', { state: 'visible', timeout: 5000 })
      await assertInViewport('[data-testid="dg-autorefresh-menu"]', 'wu06-autorefresh-menu')
      await page.locator('#btn-autorefresh-menu').click()
      await page.waitForSelector('[data-testid="dg-autorefresh-menu"]', { state: 'hidden', timeout: 5000 })

      // ⑤ 3-tab right drawer (#dg-drawer): Record (with prev/next) | Columns (finder + formatter select) | Hex / JSON
      await page.locator('[data-testid="db-record-toggle"]').click()
      await page.waitForSelector('[data-testid="dg-drawer"]', { state: 'visible', timeout: 5000 })
      await page.locator('[data-testid="dg-drawer-tab-cols"]').click()
      await page.waitForSelector('[data-testid="dg-column-finder"]', { state: 'visible', timeout: 5000 })
      const wu06ColsInv = await evaluateUiInvariants(page, {
        theme,
        expectModal: false,
        expectCheckbox: false,
        expectEngineGlyph: false,
        expectSelects: true,
        expectConnRows: true,
      })
      allFailures.push(...wu06ColsInv.failures.map(f => `[${theme}/${viewport.width}x${viewport.height}/wave1-grid:wu06-drawer-cols] ${f}`))
      agg.selectArrowsMissing += wu06ColsInv.metrics.selectArrowsMissing
      agg.fallbackIcons += wu06ColsInv.metrics.fallbackIcons
      agg.leftStripes += wu06ColsInv.metrics.leftStripes
      agg.wcagFailures += wu06ColsInv.metrics.wcagFailures

      await page.locator('[data-testid="dg-drawer-tab-inspect"]').click()
      await page.waitForSelector('[data-testid="value-mode-hex"]', { state: 'visible', timeout: 5000 })
      await page.locator('[data-testid="value-mode-hex"]').click()
      await page.waitForSelector('[data-testid="dg-hex-rows"]', { state: 'visible', timeout: 5000 })
      if (screenshotsDir && viewport.width === 1440) {
        fs.mkdirSync(screenshotsDir, { recursive: true })
        await page.screenshot({ path: path.join(screenshotsDir, `wu06-${mode}-${theme}-drawer.png`), animations: 'disabled' })
      }
      await page.locator('[data-testid="dg-drawer"] button:has(svg[data-icon="x"])').first().click()
      await page.waitForSelector('[data-testid="dg-drawer"]', { state: 'hidden', timeout: 5000 })
    }

    if (screenshotsDir && viewport.width === 1440 && !runWave0Conn && !runWave0Ro && !runWave1Grid) {
      await page.screenshot({ path: path.join(screenshotsDir, `wu03-${mode}-${theme}-grid.png`) })
    }

    // Step 2c (wave0-ro): Verify #prod-watermark, #ro-strip locked/unlocked countdown, and top-layer #modal-unlock
    if (runWave0Ro) {
      const roDomCheck = await page.evaluate(() => {
        const errs = []
        const wm = document.getElementById('prod-watermark')
        if (!wm) {
          errs.push('missing #prod-watermark overlay on production workbench')
        } else {
          const wmStyle = getComputedStyle(wm)
          const op = parseFloat(wmStyle.opacity)
          if (!(op >= 0.04 && op <= 0.14)) {
            errs.push(`#prod-watermark opacity=${op} outside [0.04, 0.14]`)
          }
          if (wmStyle.pointerEvents !== 'none') {
            errs.push(`#prod-watermark pointer-events=${wmStyle.pointerEvents}, expected none`)
          }
          const label = wm.getAttribute('data-watermark-label') || ''
          if (!label.includes('prod-orders-pg')) {
            errs.push(`#prod-watermark label="${label}" missing dynamic connection name`)
          }
        }
        const strip = document.getElementById('ro-strip')
        if (!strip) {
          errs.push('missing #ro-strip in SchemaBrowser for read-only connection')
        } else if (strip.getAttribute('data-unlocked') !== 'false') {
          errs.push(`#ro-strip initial data-unlocked=${strip.getAttribute('data-unlocked')}, expected false`)
        }
        return errs
      })
      allFailures.push(...roDomCheck.map(f => `[${theme}/${viewport.width}x${viewport.height}/wave0-ro:locked] ${f}`))

      if (screenshotsDir && viewport.width === 1440) {
        fs.mkdirSync(screenshotsDir, { recursive: true })
        await page.screenshot({ path: path.join(screenshotsDir, `wu02-${mode}-${theme}-ro-locked.png`), animations: 'disabled' })
      }

      // Open top-layer #modal-unlock from #ro-strip
      await page.locator('[data-testid="ro-unlock-btn"]').click()
      await page.waitForSelector('#modal-unlock', { timeout: 5000 })
      const unlockZ = await page.evaluate(() => {
        const el = document.getElementById('modal-unlock')
        return el ? parseInt(getComputedStyle(el).zIndex || '0', 10) : 0
      })
      if (unlockZ < 120) {
        allFailures.push(`[${theme}/${viewport.width}x${viewport.height}/wave0-ro:unlock-modal] #modal-unlock z-index=${unlockZ}, expected >= 120`)
      }
      const unlockModalText = (await page.locator('#modal-unlock').textContent()) || ''
      if (unlockModalText.includes('{{')) {
        allFailures.push(`[${theme}/${viewport.width}x${viewport.height}/wave0-ro:unlock-modal] raw i18n placeholder leaked in #modal-unlock: "${unlockModalText}"`)
      }
      const unlockInv = await evaluateUiInvariants(page, {
        theme,
        expectModal: true,
        expectCheckbox: false,
        expectEngineGlyph: false,
        expectSelects: false,
        expectConnRows: true,
      })
      allFailures.push(...unlockInv.failures.map(f => `[${theme}/${viewport.width}x${viewport.height}/wave0-ro:unlock-modal] ${f}`))
      agg.selectArrowsMissing += unlockInv.metrics.selectArrowsMissing
      agg.fallbackIcons += unlockInv.metrics.fallbackIcons
      agg.leftStripes += unlockInv.metrics.leftStripes
      agg.wcagFailures += unlockInv.metrics.wcagFailures

      if (screenshotsDir && viewport.width === 1440 && theme === 'dawn') {
        await page.screenshot({ path: path.join(screenshotsDir, `wu02-${mode}-${theme}-modal-unlock.png`), animations: 'disabled' })
      }

      // Confirm timed unlock -> #ro-strip switches to unlocked countdown state (`MM:SS` + Lock button)
      await page.locator('[data-testid="unlock-confirm-btn"]').click()
      await page.waitForSelector('#modal-unlock', { state: 'hidden', timeout: 5000 })
      await page.waitForSelector('[data-testid="ro-lock-btn"]', { timeout: 5000 })
      const unlockedText = (await page.locator('#ro-strip').textContent()) || ''
      const unlockedAttr = await page.locator('#ro-strip').getAttribute('data-unlocked')
      if (unlockedAttr !== 'true' || !/\d{2}:\d{2}/.test(unlockedText)) {
        allFailures.push(`[${theme}/${viewport.width}x${viewport.height}/wave0-ro:unlocked] expected unlocked countdown MM:SS, got data-unlocked=${unlockedAttr}, text="${unlockedText}"`)
      }

      if (screenshotsDir && viewport.width === 1440 && theme === 'dawn') {
        await page.screenshot({ path: path.join(screenshotsDir, `wu02-${mode}-${theme}-ro-unlocked.png`), animations: 'disabled' })
      }

      // Re-lock immediately -> returns to locked state
      await page.locator('[data-testid="ro-lock-btn"]').click()
      await page.waitForSelector('[data-testid="ro-unlock-btn"]', { timeout: 5000 })
      const relockedAttr = await page.locator('#ro-strip').getAttribute('data-unlocked')
      if (relockedAttr !== 'false') {
        allFailures.push(`[${theme}/${viewport.width}x${viewport.height}/wave0-ro:relocked] expected data-unlocked=false after Lock click, got ${relockedAttr}`)
      }
    }

    // Step 2b (wave0-conn): Explorer footer click opens Edit modal directly on SSH / Proxy tab
    if (runWave0Conn) {
      const footerBtn = page.locator('[data-testid="explorer-conn-footer"]').first()
      await footerBtn.waitFor({ state: 'visible', timeout: 5000 })
      await footerBtn.click()
      await page.waitForSelector('[data-testid="conn-modal"]', { timeout: 5000 })
      const transportSelected = await page.locator('[data-testid="db-tab-transport"]').getAttribute('aria-selected')
      if (transportSelected !== 'true') {
        allFailures.push(`[${theme}/${viewport.width}x${viewport.height}/wave0-conn:footer] expected Explorer footer click to open SSH/Proxy tab (aria-selected=${transportSelected})`)
      }
      if ((await page.locator('[data-testid="kind-cards"]').count()) > 0) {
        allFailures.push(`[${theme}/${viewport.width}x${viewport.height}/wave0-conn:footer] Explorer footer edit modal must hide kind cards`)
      }
      await page.locator('[data-modal-backdrop="true"] button:has(svg[data-icon="x"])').first().click()
      await page.waitForSelector('[data-modal-backdrop="true"]', { state: 'hidden', timeout: 5000 })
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

    // Step 3b (wave1-sql): Verify Vite-bundled SQL Web Worker, 3 context <select> arrows,
    // 5-mode Run dropdown, first/last-line anti-clipping Hover Card, parameter dialog,
    // multi-result-sets / Messages / Timing tabs, and Multi-DB modal across all themes & viewports.
    const runWave1Sql = suite === 'wave1-sql' || suite === 'wave1' || suite === 'all'
    if (runWave1Sql) {
      // ① Wait for real Vite-bundled module Web Worker to boot & respond with 0 404/CSP errors
      const workerHost = page.locator('[data-sql-worker-mode]').first()
      await workerHost.waitFor({ state: 'visible', timeout: 10000 })
      await page.waitForFunction(
        () => {
          const el = document.querySelector('[data-sql-worker-mode]')
          return (
            el?.getAttribute('data-sql-worker-mode') === 'worker' &&
            el?.getAttribute('data-sql-worker-ready') === 'true' &&
            Number(el?.getAttribute('data-sql-worker-seq') || '0') >= 1
          )
        },
        null,
        { timeout: 10000 },
      )
      if (failedRequests.length > 0) {
        allFailures.push(`[${theme}/${viewport.width}x${viewport.height}/wave1-sql:worker] HTTP >= 400 while booting SQL Worker: ${failedRequests.join(', ')}`)
      }

      // ② Assert all 3 context <select> elements (Schema / LIMIT / Timeout) are visible and carry --select-arrow
      const ctxSelectCheck = await page.evaluate(() => {
        const errs = []
        const selects = [...document.querySelectorAll('.db-query-options select')].filter((el) => {
          const st = getComputedStyle(el)
          const r = el.getBoundingClientRect()
          return st.display !== 'none' && r.width > 0 && r.height > 0
        })
        if (selects.length < 3) {
          errs.push(`expected >= 3 visible context <select> controls in .db-query-options, got ${selects.length}`)
        }
        for (const sel of selects) {
          const bgImg = getComputedStyle(sel).backgroundImage || ''
          if (!bgImg.includes('data:image/svg+xml')) {
            errs.push(`context <select aria-label="${sel.getAttribute('aria-label') || ''}"> missing --select-arrow (${bgImg})`)
          }
        }
        return errs
      })
      allFailures.push(...ctxSelectCheck.map(f => `[${theme}/${viewport.width}x${viewport.height}/wave1-sql:selects] ${f}`))

      // ③ Verify 5-mode Run dropdown opens with 5 menuitems while keeping accent surface
      if ((await runDropBtn.count()) > 0) {
        await runDropBtn.click()
        const runModeCount = await page.locator('[role="menu"] [role="menuitem"]').count()
        if (runModeCount !== 5) {
          allFailures.push(`[${theme}/${viewport.width}x${viewport.height}/wave1-sql:run-menu] expected 5 run mode menuitems, got ${runModeCount}`)
        }
        await page.keyboard.press('Escape')
      }

      // ④ Populate multi-line SQL with table refs on BOTH first line and last line + :min_amount parameter
      const sqlDoc = [
        'SELECT o.id, o.status, o.amount::numeric',
        'FROM public.orders o',
        'WHERE o.amount >= :min_amount',
        '-- audit filter 1',
        '-- audit filter 2',
        '-- audit filter 3',
        '-- audit filter 4',
        '-- audit filter 5',
        '-- audit filter 6',
        '-- audit filter 7',
        '-- audit filter 8',
        'JOIN public.customers c ON c.id = o.customer_id;',
      ].join('\n')

      const prevSeq = Number((await workerHost.getAttribute('data-sql-worker-seq')) || '0')
      const cmContent = page.locator('.db-sql-console .cm-content').first()
      await cmContent.click()
      await page.keyboard.press(process.platform === 'darwin' ? 'Meta+A' : 'Control+A')
      await page.keyboard.insertText(sqlDoc)

      await page.waitForFunction(
        (minSeq) => {
          const el = document.querySelector('[data-sql-worker-mode]')
          const seq = Number(el?.getAttribute('data-sql-worker-seq') || '0')
          const refs = document.querySelectorAll('.cm-sql-ident-ref').length
          const params = document.querySelectorAll('.param-tok').length
          const plays = document.querySelectorAll('.cm-sql-play-gutter .gutter-play').length
          return seq > minSeq && refs >= 2 && params >= 1 && plays >= 1
        },
        prevSeq,
        { timeout: 10000 },
      )

      // Check Hover Card on BOTH first table ref (near top) and last table ref (near bottom)
      const identRefs = page.locator('.cm-sql-ident-ref')
      const refCount = await identRefs.count()
      const verifyHoverUnclipped = async (label, locator) => {
        await locator.scrollIntoViewIfNeeded()
        await locator.hover()
        await page.waitForSelector('#sql-hover-card', { state: 'visible', timeout: 5000 })
        const check = await page.evaluate(() => {
          const card = document.getElementById('sql-hover-card')
          const root = document.querySelector('[data-sql-worker-mode]')
          if (!card || !root) return { ok: false, reason: 'missing card or root' }
          const c = card.getBoundingClientRect()
          const r = root.getBoundingClientRect()
          const clippedRoot = c.left < r.left - 1 || c.top < r.top - 1 || c.right > r.right + 1 || c.bottom > r.bottom + 1
          const clippedVp = c.left < 0 || c.top < 0 || c.right > window.innerWidth + 1 || c.bottom > window.innerHeight + 1
          if (clippedRoot || clippedVp) {
            return {
              ok: false,
              reason: `card (${Math.round(c.left)},${Math.round(c.top)}..${Math.round(c.right)},${Math.round(c.bottom)}) clipped against editor (${Math.round(r.left)},${Math.round(r.top)}..${Math.round(r.right)},${Math.round(r.bottom)}) or viewport (${window.innerWidth}x${window.innerHeight})`,
            }
          }
          return { ok: true, height: c.height, width: c.width }
        })
        if (!check.ok) {
          allFailures.push(`[${theme}/${viewport.width}x${viewport.height}/wave1-sql:hover-${label}] ${check.reason}`)
        }
      }

      await verifyHoverUnclipped('first-line', identRefs.first())
      await verifyHoverUnclipped('last-line', identRefs.nth(refCount - 1))
      if (screenshotsDir && viewport.width === 1440 && theme === 'dawn') {
        fs.mkdirSync(screenshotsDir, { recursive: true })
        await page.screenshot({ path: path.join(screenshotsDir, `wu07-${mode}-${theme}-hover-card.png`), animations: 'disabled' })
      }
      // Move pointer away from editor to dismiss Hover Card cleanly
      await page.mouse.move(4, 4)

      // ⑤ Click Run -> unbound :min_amount opens #modal-params -> fill & execute -> verify multi-result-sets + Messages + Timing
      await page.locator('[data-testid="sql-run"]').click()
      await page.waitForSelector('#modal-params', { state: 'visible', timeout: 5000 })
      const paramsInv = await evaluateUiInvariants(page, {
        theme,
        expectModal: true,
        expectCheckbox: false,
        expectEngineGlyph: false,
        expectSelects: true,
        expectConnRows: true,
      })
      allFailures.push(...paramsInv.failures.map(f => `[${theme}/${viewport.width}x${viewport.height}/wave1-sql:params-modal] ${f}`))
      agg.selectArrowsMissing += paramsInv.metrics.selectArrowsMissing
      agg.fallbackIcons += paramsInv.metrics.fallbackIcons
      agg.leftStripes += paramsInv.metrics.leftStripes
      agg.wcagFailures += paramsInv.metrics.wcagFailures

      if (screenshotsDir && viewport.width === 1440 && theme === 'dawn') {
        fs.mkdirSync(screenshotsDir, { recursive: true })
        await page.screenshot({ path: path.join(screenshotsDir, `wu07-${mode}-${theme}-modal-params.png`), animations: 'disabled' })
      }

      await page.locator('[data-testid="sql-param-input-min_amount"]').fill('100')
      await page.locator('[data-testid="sql-params-execute"]').click()
      await page.waitForSelector('#modal-params', { state: 'hidden', timeout: 5000 })
      await page.waitForSelector('[data-testid="sql-result-tab-1"]', { timeout: 5000 })
      await page.waitForSelector('[data-testid="sql-result-tab-2"]', { timeout: 5000 })

      // Switch to Result 2, Messages (PG NOTICE), and Timing (36 ms breakdown)
      await page.locator('[data-testid="sql-result-tab-2"]').click()
      await page.locator('[data-testid="sql-tab-messages"]').click()
      const logText = (await page.locator('[data-testid="sql-execution-log"]').textContent()) || ''
      if (!logText.includes('orders_pkey')) {
        allFailures.push(`[${theme}/${viewport.width}x${viewport.height}/wave1-sql:messages] expected server NOTICE in Messages tab, got: "${logText.slice(0, 120)}"`)
      }
      await page.locator('[data-testid="sql-tab-timing"]').click()
      const timingText = (await page.locator('[data-testid="sql-timing-panel"]').textContent()) || ''
      if (!timingText.includes('36 ms')) {
        allFailures.push(`[${theme}/${viewport.width}x${viewport.height}/wave1-sql:timing] expected 36 ms total timing breakdown, got: "${timingText.slice(0, 120)}"`)
      }
      await page.locator('[data-testid="sql-result-tab-1"]').click()

      const sqlAfterRunInv = await evaluateUiInvariants(page, {
        theme,
        expectModal: false,
        expectCheckbox: false,
        expectEngineGlyph: false,
        expectSelects: true,
        expectConnRows: true,
      })
      allFailures.push(...sqlAfterRunInv.failures.map(f => `[${theme}/${viewport.width}x${viewport.height}/wave1-sql:console] ${f}`))
      agg.selectArrowsMissing += sqlAfterRunInv.metrics.selectArrowsMissing
      agg.fallbackIcons += sqlAfterRunInv.metrics.fallbackIcons
      agg.leftStripes += sqlAfterRunInv.metrics.leftStripes
      agg.wcagFailures += sqlAfterRunInv.metrics.wcagFailures

      if (screenshotsDir && viewport.width === 1440) {
        fs.mkdirSync(screenshotsDir, { recursive: true })
        await page.screenshot({ path: path.join(screenshotsDir, `wu07-${mode}-${theme}-sql-console.png`), animations: 'disabled' })
      }

      // ⑥ Open Multi-DB dialog (#modal-multidb) and verify modal + custom checkboxes + backdrop luminance
      await page.locator('[data-testid="sql-multidb-btn"]').click()
      await page.waitForSelector('#modal-multidb', { state: 'visible', timeout: 5000 })
      const multiInv = await evaluateUiInvariants(page, {
        theme,
        expectModal: true,
        expectCheckbox: true,
        expectEngineGlyph: false,
        expectSelects: false,
        expectConnRows: true,
      })
      allFailures.push(...multiInv.failures.map(f => `[${theme}/${viewport.width}x${viewport.height}/wave1-sql:multidb] ${f}`))
      agg.selectArrowsMissing += multiInv.metrics.selectArrowsMissing
      agg.fallbackIcons += multiInv.metrics.fallbackIcons
      agg.leftStripes += multiInv.metrics.leftStripes
      agg.wcagFailures += multiInv.metrics.wcagFailures

      if (screenshotsDir && viewport.width === 1440 && theme === 'dawn') {
        fs.mkdirSync(screenshotsDir, { recursive: true })
        await page.screenshot({ path: path.join(screenshotsDir, `wu07-${mode}-${theme}-modal-multidb.png`), animations: 'disabled' })
      }
      await page.locator('#modal-multidb button:has(svg[data-icon="x"])').first().click()
      await page.waitForSelector('#modal-multidb', { state: 'hidden', timeout: 5000 })
    }

    // Step 3c (wave1-grid / WU-06): Verify ResultInsights X/Y multi-series monochrome stepped charts (zero rainbow colors)
    if (runWave1Grid) {
      if ((await page.locator('[data-testid="sql-result-tab-2"]').count()) === 0) {
        const cmContent = page.locator('.db-sql-console .cm-content').first()
        await cmContent.click()
        await page.keyboard.press(process.platform === 'darwin' ? 'Meta+A' : 'Control+A')
        await page.keyboard.insertText('SELECT region, COUNT(*) AS order_count, SUM(amount) AS total_amount FROM public.orders GROUP BY region;')
        await page.locator('[data-testid="sql-run"]').click()
        await page.waitForSelector('[data-testid="sql-result-tab-2"]', { timeout: 5000 })
      }
      await page.locator('[data-testid="sql-result-tab-2"]').click()
      await page.locator('.db-output-nav button:has(svg[data-icon="bar-chart-2"])').first().click()
      await page.waitForSelector('.db-result-insights', { state: 'visible', timeout: 5000 })
      // Switch to chart view (3rd tab inside .db-result-insights > nav)
      await page.locator('.db-result-insights > nav button').nth(2).click()
      await page.waitForSelector('[data-testid="insights-chart-type-bar"]', { state: 'visible', timeout: 5000 })

      const checkMonochromeChart = async (chartType, testId) => {
        await page.locator(`[data-testid="insights-chart-type-${chartType}"]`).click()
        await page.waitForSelector(`[data-testid="${testId}"]`, { state: 'visible', timeout: 5000 })
        const chartErrs = await page.evaluate((tid) => {
          const errs = []
          const root = document.querySelector(`[data-testid="${tid}"]`)
          if (!root) return [`missing [data-testid="${tid}"]`]
          if (root.getAttribute('data-chart-monochrome') !== 'true') {
            errs.push(`${tid} missing data-chart-monochrome="true"`)
          }
          const hexRe = /#[0-9a-fA-F]{3,8}\b/
          const nodes = [root, ...root.querySelectorAll('*')]
          for (const node of nodes) {
            for (const attr of ['fill', 'stroke']) {
              const v = node.getAttribute(attr)
              if (v && hexRe.test(v)) {
                errs.push(`${tid} contains forbidden hardcoded hex ${attr}="${v}"`)
              }
            }
            const inlineStyle = node.getAttribute('style') || ''
            if (hexRe.test(inlineStyle)) {
              errs.push(`${tid} contains forbidden hardcoded hex in inline style: ${inlineStyle}`)
            }
          }
          return errs
        }, testId)
        allFailures.push(...chartErrs.map(f => `[${theme}/${viewport.width}x${viewport.height}/wave1-grid:wu06-insights-${chartType}] ${f}`))
      }

      await checkMonochromeChart('bar', 'insights-bar-chart')
      await checkMonochromeChart('line', 'insights-line-chart')
      await checkMonochromeChart('pie', 'insights-pie-chart')
      await page.locator('[data-testid="insights-chart-type-bar"]').click()
      await page.waitForSelector('[data-testid="insights-bar-chart"]', { state: 'visible', timeout: 5000 })

      const wu06InsightsInv = await evaluateUiInvariants(page, {
        theme,
        expectModal: false,
        expectCheckbox: true,
        expectEngineGlyph: false,
        expectSelects: true,
        expectConnRows: true,
      })
      allFailures.push(...wu06InsightsInv.failures.map(f => `[${theme}/${viewport.width}x${viewport.height}/wave1-grid:wu06-insights-inv] ${f}`))
      agg.selectArrowsMissing += wu06InsightsInv.metrics.selectArrowsMissing
      agg.fallbackIcons += wu06InsightsInv.metrics.fallbackIcons
      agg.leftStripes += wu06InsightsInv.metrics.leftStripes
      agg.wcagFailures += wu06InsightsInv.metrics.wcagFailures

      if (screenshotsDir && viewport.width === 1440) {
        fs.mkdirSync(screenshotsDir, { recursive: true })
        await page.screenshot({ path: path.join(screenshotsDir, `wu06-${mode}-${theme}-insights.png`), animations: 'disabled' })
      }
    }

    // Step 3d (wave1-workspace · WU-08): Verify Explorer Objects | SQL Library toggle,
    // Schema menu -> Dual-mode Full-DB Search modal, unified Ctrl+K / Ctrl+Shift+P Command
    // Palette (keyboard nav + ESC + New Connection first item), 6-tool Import modal + Encrypted
    // Backup section, and full-screen SettingsView auto-restore workspace toggle.
    const runWave1Workspace = suite === 'wave1-workspace' || suite === 'wave1' || suite === 'all'
    if (runWave1Workspace) {
      // ① Explorer top segmented control: Objects | SQL Library
      const segObjects = page.locator('[data-testid="explorer-seg-objects"]')
      const segLibrary = page.locator('[data-testid="explorer-seg-library"]')
      await segObjects.waitFor({ state: 'visible', timeout: 5000 })
      await segLibrary.waitFor({ state: 'visible', timeout: 5000 })
      await segLibrary.click()
      await page.waitForSelector('[data-testid="sql-library-panel"]', { state: 'visible', timeout: 5000 })
      await page.waitForSelector('[data-testid="sql-lib-new-file"]', { state: 'visible', timeout: 5000 })
      await page.waitForSelector('[data-testid="sql-lib-file:daily/order-audit.sql"]', { state: 'visible', timeout: 5000 })

      const libText = (await page.locator('[data-testid="sql-library-panel"]').textContent()) || ''
      if (!libText.includes('order-audit.sql') || !libText.includes('prod-orders-pg')) {
        allFailures.push(`[${theme}/${viewport.width}x${viewport.height}/wave1-workspace:sql-lib] expected seeded SQL file & connection binding subtitle, got: "${libText.slice(0, 140)}"`)
      }

      const libInv = await evaluateUiInvariants(page, {
        theme,
        expectModal: false,
        expectCheckbox: false,
        expectEngineGlyph: false,
        expectSelects: true,
        expectConnRows: true,
      })
      allFailures.push(...libInv.failures.map(f => `[${theme}/${viewport.width}x${viewport.height}/wave1-workspace:sql-lib] ${f}`))
      agg.selectArrowsMissing += libInv.metrics.selectArrowsMissing
      agg.fallbackIcons += libInv.metrics.fallbackIcons
      agg.leftStripes += libInv.metrics.leftStripes
      agg.wcagFailures += libInv.metrics.wcagFailures

      if (screenshotsDir && viewport.width === 1440) {
        fs.mkdirSync(screenshotsDir, { recursive: true })
        await page.screenshot({ path: path.join(screenshotsDir, `wu08-${mode}-${theme}-sql-library.png`), animations: 'disabled' })
      }

      await segObjects.click()
      await page.waitForSelector('[data-testid="sql-library-panel"]', { state: 'hidden', timeout: 5000 })

      // ② Schema context menu preserves ER / Data Compare / New View and opens Dual-mode Full-DB Search
      await page.locator('[data-testid="schema-node:public"]').click({ button: 'right' })
      await page.waitForSelector('[data-testid="wb-db-search"]', { state: 'visible', timeout: 5000 })
      const compareVisible = await page.locator('[data-testid="wb-compare"]').isVisible()
      if (!compareVisible) {
        allFailures.push(`[${theme}/${viewport.width}x${viewport.height}/wave1-workspace:schema-menu] Schema menu missing existing Data Compare entry`)
      }
      await page.locator('[data-testid="wb-db-search"]').click()
      await page.waitForSelector('#modal-db-search', { state: 'visible', timeout: 5000 })

      await page.locator('[data-testid="db-search-input"]').fill('paid')
      await page.locator('[data-testid="db-search-run"]').click()
      await page.locator('#modal-db-search td', { hasText: 'public.orders' }).first().waitFor({ state: 'visible', timeout: 5000 })

      await page.locator('[data-testid="db-search-tab-structure"]').click()
      await page.locator('[data-testid="db-search-input"]').fill('amount')
      await page.locator('[data-testid="db-search-run"]').click()
      await page.locator('#modal-db-search td', { hasText: 'amount' }).first().waitFor({ state: 'visible', timeout: 5000 })

      const searchInv = await evaluateUiInvariants(page, {
        theme,
        expectModal: true,
        expectCheckbox: false,
        expectEngineGlyph: false,
        expectSelects: false,
        expectConnRows: true,
      })
      allFailures.push(...searchInv.failures.map(f => `[${theme}/${viewport.width}x${viewport.height}/wave1-workspace:db-search] ${f}`))
      agg.selectArrowsMissing += searchInv.metrics.selectArrowsMissing
      agg.fallbackIcons += searchInv.metrics.fallbackIcons
      agg.leftStripes += searchInv.metrics.leftStripes
      agg.wcagFailures += searchInv.metrics.wcagFailures

      if (screenshotsDir && viewport.width === 1440 && theme === 'dawn') {
        fs.mkdirSync(screenshotsDir, { recursive: true })
        await page.screenshot({ path: path.join(screenshotsDir, `wu08-${mode}-${theme}-db-search.png`), animations: 'disabled' })
      }
      await page.keyboard.press('Escape')
      await page.waitForSelector('#modal-db-search', { state: 'hidden', timeout: 5000 })

      // ③ Unified Command Palette: Ctrl+K keyboard navigation + ESC, then Ctrl+Shift+P -> New Connection -> 6-tool Import modal
      await segObjects.click()
      await page.keyboard.press('Control+k')
      await page.waitForSelector('#modal-cmdk', { state: 'visible', timeout: 5000 })

      const cmdkOptions = page.locator('#modal-cmdk [role="option"]')
      const firstId = await cmdkOptions.nth(0).getAttribute('data-testid')
      if (firstId !== 'cmdk-item-new-connection') {
        allFailures.push(`[${theme}/${viewport.width}x${viewport.height}/wave1-workspace:cmdk] expected first command palette item to be cmdk-item-new-connection, got "${firstId}"`)
      }
      if ((await cmdkOptions.nth(0).getAttribute('aria-selected')) !== 'true') {
        allFailures.push(`[${theme}/${viewport.width}x${viewport.height}/wave1-workspace:cmdk] expected first item aria-selected="true" initially`)
      }
      await page.keyboard.press('ArrowDown')
      if ((await cmdkOptions.nth(1).getAttribute('aria-selected')) !== 'true') {
        allFailures.push(`[${theme}/${viewport.width}x${viewport.height}/wave1-workspace:cmdk] ArrowDown did not move aria-selected to second option`)
      }
      await page.keyboard.press('ArrowUp')
      if ((await cmdkOptions.nth(0).getAttribute('aria-selected')) !== 'true') {
        allFailures.push(`[${theme}/${viewport.width}x${viewport.height}/wave1-workspace:cmdk] ArrowUp did not move aria-selected back to first option`)
      }

      const cmdkInv = await evaluateUiInvariants(page, {
        theme,
        expectModal: true,
        expectCheckbox: false,
        expectEngineGlyph: false,
        expectSelects: false,
        expectConnRows: true,
      })
      allFailures.push(...cmdkInv.failures.map(f => `[${theme}/${viewport.width}x${viewport.height}/wave1-workspace:cmdk] ${f}`))
      agg.selectArrowsMissing += cmdkInv.metrics.selectArrowsMissing
      agg.fallbackIcons += cmdkInv.metrics.fallbackIcons
      agg.leftStripes += cmdkInv.metrics.leftStripes
      agg.wcagFailures += cmdkInv.metrics.wcagFailures

      if (screenshotsDir && viewport.width === 1440) {
        fs.mkdirSync(screenshotsDir, { recursive: true })
        await page.screenshot({ path: path.join(screenshotsDir, `wu08-${mode}-${theme}-cmdk.png`), animations: 'disabled' })
      }

      await page.keyboard.press('Escape')
      await page.waitForSelector('#modal-cmdk', { state: 'hidden', timeout: 5000 })

      // Re-open via Ctrl+Shift+P and press Enter on first item ("New Connection") -> open 6-tool Import modal
      await segObjects.click()
      await page.keyboard.press('Control+Shift+P')
      await page.waitForSelector('#modal-cmdk', { state: 'visible', timeout: 5000 })
      await page.keyboard.press('Enter')
      await page.waitForSelector('[data-testid="conn-modal"]', { state: 'visible', timeout: 5000 })

      await page.locator('[data-testid="conn-modal"] button:has(svg[data-icon="download"])').first().click()
      await page.waitForSelector('#modal-import-connections', { state: 'visible', timeout: 5000 })

      for (const toolId of ['dbeaver', 'navicat', 'datagrip', 'ardm', 'rdm', 'sqlark']) {
        const visible = await page.locator(`[data-testid="import-tool-${toolId}"]`).isVisible()
        if (!visible) {
          allFailures.push(`[${theme}/${viewport.width}x${viewport.height}/wave1-workspace:import] missing client tool card import-tool-${toolId}`)
        }
      }
      if (!(await page.locator('[data-testid="import-backup-section"]').isVisible())) {
        allFailures.push(`[${theme}/${viewport.width}x${viewport.height}/wave1-workspace:import] missing encrypted local backup section`)
      }

      const importInv = await evaluateUiInvariants(page, {
        theme,
        expectModal: true,
        expectCheckbox: false,
        expectEngineGlyph: false,
        expectSelects: false,
        expectConnRows: true,
      })
      allFailures.push(...importInv.failures.map(f => `[${theme}/${viewport.width}x${viewport.height}/wave1-workspace:import] ${f}`))
      agg.selectArrowsMissing += importInv.metrics.selectArrowsMissing
      agg.fallbackIcons += importInv.metrics.fallbackIcons
      agg.leftStripes += importInv.metrics.leftStripes
      agg.wcagFailures += importInv.metrics.wcagFailures

      if (screenshotsDir && viewport.width === 1440) {
        fs.mkdirSync(screenshotsDir, { recursive: true })
        await page.screenshot({ path: path.join(screenshotsDir, `wu08-${mode}-${theme}-import-6tools.png`), animations: 'disabled' })
      }

      await page.locator('#modal-import-connections button:has(svg[data-icon="x"])').first().click()
      await page.waitForSelector('#modal-import-connections', { state: 'hidden', timeout: 5000 })
      await page.locator('[data-testid="conn-modal"] button:has(svg[data-icon="x"])').first().click()
      await page.waitForSelector('[data-testid="conn-modal"]', { state: 'hidden', timeout: 5000 })

      // ④ SettingsView preserves full-screen layout (§0.2B #2) and exposes Auto-Restore Workspace toggle
      const settingsBtn = page.locator('button.tb-iconbtn:has(svg[data-icon="settings"])').first()
      await settingsBtn.click()
      await page.waitForSelector('[data-testid="setting-auto-restore-workspace"]', { state: 'visible', timeout: 5000 })
      const settingsInv = await evaluateUiInvariants(page, {
        theme,
        expectModal: false,
        expectCheckbox: false,
        expectEngineGlyph: false,
        expectSelects: false,
        expectConnRows: false,
      })
      allFailures.push(...settingsInv.failures.map(f => `[${theme}/${viewport.width}x${viewport.height}/wave1-workspace:settings] ${f}`))
      agg.selectArrowsMissing += settingsInv.metrics.selectArrowsMissing
      agg.fallbackIcons += settingsInv.metrics.fallbackIcons
      agg.leftStripes += settingsInv.metrics.leftStripes
      agg.wcagFailures += settingsInv.metrics.wcagFailures
      await settingsBtn.click()
      await page.waitForSelector('[data-testid="setting-auto-restore-workspace"]', { state: 'hidden', timeout: 5000 })
    }

    // Step 3e (wave2-meta · WU-09): Verify single-row 8 tabs at 1280x800 & 1440x900 (no wrap/clip,
    // no nested Structure tab), Constraints & Partitions with §0.2B #6 search + x/y + refresh,
    // native DDL source bar + includeStorage toggle, extended object tree nodes, Dependencies/Stats
    // modal, and ProcedureRunModal across Dawn/Amber/Grove.
    const runWave2Meta = suite === 'wave2-meta' || suite === 'wave2' || suite === 'all'
    if (runWave2Meta) {
      // Ensure `public` schema is expanded and `orders` table tab is open
      const ordersLeaf = page.locator('[data-testid="schema-tbl:public.orders"]')
      if (!(await ordersLeaf.isVisible().catch(() => false))) {
        await page.locator('[data-testid="schema-node:public"]').click()
        await ordersLeaf.waitFor({ state: 'visible', timeout: 5000 })
      }
      await ordersLeaf.click()
      await page.waitForSelector('.db-object-tabs [role="tab"]', { state: 'visible', timeout: 5000 })

      // ① Single-row 8 tabs: exact count = 8, single line (no wrap), no horizontal clipping, zero nested local tabs
      const tabLayout = await page.evaluate(() => {
        const bar = document.querySelector('.db-object-tabs')
        if (!bar) return { error: 'missing .db-object-tabs' }
        const tabs = [...bar.querySelectorAll('[role="tab"]')]
        const rects = tabs.map(t => t.getBoundingClientRect())
        const baseTop = rects[0]?.top ?? 0
        const wrapped = rects.some(r => Math.abs(r.top - baseTop) > 2)
        const clipped = bar.scrollWidth > bar.clientWidth + 2
        const nestedLocalTabs = document.querySelectorAll('.db-structure-local-tabs').length
        return {
          count: tabs.length,
          labels: tabs.map(t => (t.textContent || '').trim()),
          wrapped,
          clipped,
          scrollWidth: bar.scrollWidth,
          clientWidth: bar.clientWidth,
          nestedLocalTabs,
        }
      })
      if (tabLayout.error) {
        allFailures.push(`[${theme}/${viewport.width}x${viewport.height}/wave2-meta:8tabs] ${tabLayout.error}`)
      } else {
        if (tabLayout.count !== 8) {
          allFailures.push(`[${theme}/${viewport.width}x${viewport.height}/wave2-meta:8tabs] expected 8 single-row tabs, got ${tabLayout.count}: ${tabLayout.labels.join(', ')}`)
        }
        if (tabLayout.wrapped) {
          allFailures.push(`[${theme}/${viewport.width}x${viewport.height}/wave2-meta:8tabs] tabs wrapped onto multiple rows`)
        }
        if (tabLayout.clipped) {
          allFailures.push(`[${theme}/${viewport.width}x${viewport.height}/wave2-meta:8tabs] tabs horizontally clipped (scrollWidth=${tabLayout.scrollWidth} > clientWidth=${tabLayout.clientWidth})`)
        }
        if (tabLayout.nestedLocalTabs > 0) {
          allFailures.push(`[${theme}/${viewport.width}x${viewport.height}/wave2-meta:8tabs] forbidden nested .db-structure-local-tabs found (${tabLayout.nestedLocalTabs})`)
        }
      }

      // ② Constraints tab (§0.2B #6: search + x/y + refresh)
      await page.locator('[data-testid="object-view-constraints"]').click()
      await page.locator('.db-structure-content td', { hasText: 'chk_orders_amount' }).first().waitFor({ state: 'visible', timeout: 5000 })
      const conMetaCount = (await page.locator('.db-metadata-count').textContent())?.trim()
      if (conMetaCount !== '2 / 2') {
        allFailures.push(`[${theme}/${viewport.width}x${viewport.height}/wave2-meta:constraints] expected count "2 / 2", got "${conMetaCount}"`)
      }
      await page.locator('.db-metadata-search input').fill('chk_orders')
      const conFiltered = (await page.locator('.db-metadata-count').textContent())?.trim()
      if (conFiltered !== '1 / 2') {
        allFailures.push(`[${theme}/${viewport.width}x${viewport.height}/wave2-meta:constraints] expected filtered count "1 / 2", got "${conFiltered}"`)
      }
      await page.locator('.db-metadata-search input').fill('')

      // ③ Partitions tab (§0.2B #6: search + x/y + refresh)
      await page.locator('[data-testid="object-view-partitions"]').click()
      await page.locator('.db-structure-content td', { hasText: 'orders_2026_q1' }).first().waitFor({ state: 'visible', timeout: 5000 })
      const partMetaCount = (await page.locator('.db-metadata-count').textContent())?.trim()
      if (partMetaCount !== '2 / 2') {
        allFailures.push(`[${theme}/${viewport.width}x${viewport.height}/wave2-meta:partitions] expected count "2 / 2", got "${partMetaCount}"`)
      }

      // ④ DDL tab: native DDL source bar + includeStorage checkbox toggle
      await page.locator('[data-testid="object-view-ddl"]').click()
      await page.waitForSelector('[data-testid="ddl-source-bar"][data-source="native"]', { state: 'visible', timeout: 5000 })
      await page.waitForSelector('[data-testid="ddl-code-view"]', { state: 'visible', timeout: 5000 })
      const ddlSource = await page.locator('[data-testid="ddl-source-bar"]').getAttribute('data-source')
      if (ddlSource !== 'native') {
        allFailures.push(`[${theme}/${viewport.width}x${viewport.height}/wave2-meta:ddl] expected data-source="native", got "${ddlSource}"`)
      }
      const ddlWithStorage = (await page.locator('[data-testid="ddl-code-view"]').textContent()) || ''
      if (!ddlWithStorage.includes('TABLESPACE')) {
        allFailures.push(`[${theme}/${viewport.width}x${viewport.height}/wave2-meta:ddl] expected TABLESPACE when includeStorage=true`)
      }
      // Toggle storage off and verify TABLESPACE disappears
      await page.locator('.db-check-toggle').first().click()
      await page.waitForFunction(() => {
        const el = document.querySelector('[data-testid="ddl-code-view"]')
        return el && !el.textContent?.includes('TABLESPACE')
      }, { timeout: 5000 })
      // Toggle storage back on for screenshot & invariant check
      await page.locator('.db-check-toggle').first().click()
      await page.waitForFunction(() => {
        const el = document.querySelector('[data-testid="ddl-code-view"]')
        return el && el.textContent?.includes('TABLESPACE')
      }, { timeout: 5000 })

      // ⑤ Extended objects in Explorer tree
      await page.locator('[data-testid="ext-folder:matviews:public"]').waitFor({ state: 'visible', timeout: 5000 })
      await page.locator('[data-testid="ext-folder:sequences:public"]').waitFor({ state: 'visible', timeout: 5000 })
      await page.locator('[data-testid="ext-folder:matviews:public"]').click()
      await page.locator('.db-explorer', { hasText: 'mv_daily_sales' }).first().waitFor({ state: 'visible', timeout: 5000 })

      const ddlInv = await evaluateUiInvariants(page, {
        theme,
        expectModal: false,
        expectCheckbox: false,
        expectEngineGlyph: false,
        expectSelects: false,
        expectConnRows: true,
      })
      allFailures.push(...ddlInv.failures.map(f => `[${theme}/${viewport.width}x${viewport.height}/wave2-meta:ddl] ${f}`))
      agg.selectArrowsMissing += ddlInv.metrics.selectArrowsMissing
      agg.fallbackIcons += ddlInv.metrics.fallbackIcons
      agg.leftStripes += ddlInv.metrics.leftStripes
      agg.wcagFailures += ddlInv.metrics.wcagFailures

      if (screenshotsDir) {
        fs.mkdirSync(screenshotsDir, { recursive: true })
        if (viewport.width === 1440) {
          await page.screenshot({ path: path.join(screenshotsDir, `wu09-${mode}-${theme}-ddl-8tabs.png`), animations: 'disabled' })
        } else if (theme === 'dawn') {
          await page.screenshot({ path: path.join(screenshotsDir, `wu09-${mode}-${theme}-1280-8tabs.png`), animations: 'disabled' })
        }
      }

      // ⑥ Table context menu -> Dependencies & Table Statistics modal (§0.2B #3 preserved + WU-09 items)
      await ordersLeaf.click({ button: 'right' })
      await page.waitForSelector('[data-testid="leaf-deps:TABLE:orders"]', { state: 'visible', timeout: 5000 })
      await page.locator('[data-testid="leaf-admin-item:empty:TABLE:orders"]').waitFor({ state: 'visible', timeout: 5000 })
      await page.locator('[data-testid="leaf-admin-item:truncate:TABLE:orders"]').waitFor({ state: 'visible', timeout: 5000 })
      await page.locator('[data-testid="leaf-deps:TABLE:orders"]').click()
      await page.waitForSelector('[data-testid="object-dependencies-modal"]', { state: 'visible', timeout: 5000 })
      await page.locator('[data-testid="object-dependencies-modal"]', { hasText: 'public.customers' }).waitFor({ state: 'visible', timeout: 5000 })
      await page.locator('[data-testid="insights-tab-stats"]').click()
      await page.locator('[data-testid="object-dependencies-modal"]', { hasText: '128,420' }).waitFor({ state: 'visible', timeout: 5000 })

      const insightsInv = await evaluateUiInvariants(page, {
        theme,
        expectModal: true,
        expectCheckbox: false,
        expectEngineGlyph: false,
        expectSelects: false,
        expectConnRows: true,
      })
      allFailures.push(...insightsInv.failures.map(f => `[${theme}/${viewport.width}x${viewport.height}/wave2-meta:insights] ${f}`))
      agg.selectArrowsMissing += insightsInv.metrics.selectArrowsMissing
      agg.fallbackIcons += insightsInv.metrics.fallbackIcons
      agg.leftStripes += insightsInv.metrics.leftStripes
      agg.wcagFailures += insightsInv.metrics.wcagFailures

      if (screenshotsDir && viewport.width === 1440 && theme === 'dawn') {
        fs.mkdirSync(screenshotsDir, { recursive: true })
        await page.screenshot({ path: path.join(screenshotsDir, `wu09-${mode}-${theme}-insights.png`), animations: 'disabled' })
      }
      await page.locator('[data-testid="object-dependencies-modal"] button:has(svg[data-icon="x"])').first().click()
      await page.waitForSelector('[data-testid="object-dependencies-modal"]', { state: 'hidden', timeout: 5000 })

      // ⑦ Function ObjectPane -> ProcedureRunModal (parameterized execution + dark <select> arrow check)
      const fnFolderBtn = page.locator('.db-explorer button.treeleaf:has(svg[data-icon="function-square"])').first()
      await fnFolderBtn.click()
      await page.locator('.db-explorer button', { hasText: 'calc_total()' }).first().click()
      await page.waitForSelector('[data-testid="obj-execute-btn"]', { state: 'visible', timeout: 5000 })
      await page.locator('[data-testid="obj-execute-btn"]').click()
      await page.waitForSelector('[data-testid="procedure-run-modal"]', { state: 'visible', timeout: 5000 })
      await page.locator('[data-testid="proc-add-param"]').click()
      await page.locator('[data-testid="proc-param-type-0"]').selectOption('number')
      await page.locator('[data-testid="proc-param-val-0"]').fill('1001')

      const procInv = await evaluateUiInvariants(page, {
        theme,
        expectModal: true,
        expectCheckbox: false,
        expectEngineGlyph: false,
        expectSelects: true,
        expectConnRows: true,
      })
      allFailures.push(...procInv.failures.map(f => `[${theme}/${viewport.width}x${viewport.height}/wave2-meta:proc] ${f}`))
      agg.selectArrowsMissing += procInv.metrics.selectArrowsMissing
      agg.fallbackIcons += procInv.metrics.fallbackIcons
      agg.leftStripes += procInv.metrics.leftStripes
      agg.wcagFailures += procInv.metrics.wcagFailures

      if (screenshotsDir && viewport.width === 1440 && theme === 'amber') {
        fs.mkdirSync(screenshotsDir, { recursive: true })
        await page.screenshot({ path: path.join(screenshotsDir, `wu09-${mode}-${theme}-proc-run.png`), animations: 'disabled' })
      }
      await page.locator('[data-testid="procedure-run-modal"] button:has(svg[data-icon="x"])').first().click()
      await page.waitForSelector('[data-testid="procedure-run-modal"]', { state: 'hidden', timeout: 5000 })
    }

    // Step 3f (wave2-diff · WU-11): Verify 3-step Schema Diff, side-by-side horizontally scrollable
    // word-level DDL diff across Dawn/Amber/Grove x 1440x900 & 1280x800, real-time destructive risk
    // banner linked to checkboxes, Step 3 Sync/Rollback dual tabs + missingRollbackObjects warning,
    // and <1280px cooperative Explorer auto-collapse with zero truncation.
    const runWave2Diff = suite === 'wave2-diff' || suite === 'wave2' || suite === 'all'
    if (runWave2Diff) {
      // ① Open Schema Diff from `public` schema context menu
      const pubSchema = page.locator('[data-testid="schema-node:public"]')
      await pubSchema.waitFor({ state: 'visible', timeout: 5000 })
      await pubSchema.click({ button: 'right' })
      await page.waitForSelector('[data-testid="wb-schema-diff"]', { state: 'visible', timeout: 5000 })
      await page.locator('[data-testid="wb-schema-diff"]').click()
      await page.waitForSelector('[data-testid="schema-diff-pane"]', { state: 'visible', timeout: 5000 })

      // ② Step 1 invariants (<select> arrows, custom checkboxes, swap direction)
      const step1Inv = await evaluateUiInvariants(page, {
        theme,
        expectModal: false,
        expectCheckbox: true,
        expectEngineGlyph: false,
        expectSelects: true,
        expectConnRows: true,
      })
      allFailures.push(...step1Inv.failures.map(f => `[${theme}/${viewport.width}x${viewport.height}/wave2-diff:step1] ${f}`))
      agg.selectArrowsMissing += step1Inv.metrics.selectArrowsMissing
      agg.fallbackIcons += step1Inv.metrics.fallbackIcons
      agg.leftStripes += step1Inv.metrics.leftStripes
      agg.wcagFailures += step1Inv.metrics.wcagFailures

      const dirBeforeSwap = (await page.locator('[data-testid="diff-dir-label"]').textContent())?.trim()
      await page.locator('[data-testid="diff-swap-btn"]').click()
      const dirAfterSwap = (await page.locator('[data-testid="diff-dir-label"]').textContent())?.trim()
      if (dirBeforeSwap === dirAfterSwap) {
        allFailures.push(`[${theme}/${viewport.width}x${viewport.height}/wave2-diff:swap] direction label did not change after swap ("${dirBeforeSwap}")`)
      }
      await page.locator('[data-testid="diff-swap-btn"]').click()

      // ③ Step 2: Run compare -> verify word-level side-by-side DDL diff, horizontal scroll, & live risk banner
      await page.locator('[data-testid="diff-next-btn"]').click()
      await page.waitForSelector('[data-testid="side-by-side-ddl-diff"]', { state: 'visible', timeout: 5000 })
      await page.waitForSelector('[data-testid="diff-risk-banner"]', { state: 'visible', timeout: 5000 })

      const diffMetrics = await page.evaluate(() => {
        const srcBody = document.querySelector('[data-testid="diff-pane-source"]')
        const tgtBody = document.querySelector('[data-testid="diff-pane-target"]')
        const addWords = document.querySelectorAll('.sd-dw-add').length
        const delWords = document.querySelectorAll('.sd-dw-del').length
        if (!srcBody || !tgtBody) return { error: 'missing diff pane bodies' }
        const canScrollSrc = srcBody.scrollWidth > srcBody.clientWidth
        srcBody.scrollLeft = 80
        const scrolledLeft = srcBody.scrollLeft
        srcBody.scrollLeft = 0
        const pageOverflow = document.documentElement.scrollWidth > window.innerWidth + 1
        return {
          addWords,
          delWords,
          canScrollSrc,
          scrolledLeft,
          srcScrollWidth: srcBody.scrollWidth,
          srcClientWidth: srcBody.clientWidth,
          pageOverflow,
        }
      })
      if (diffMetrics.error) {
        allFailures.push(`[${theme}/${viewport.width}x${viewport.height}/wave2-diff:step2] ${diffMetrics.error}`)
      } else {
        if (diffMetrics.addWords === 0 || diffMetrics.delWords === 0) {
          allFailures.push(`[${theme}/${viewport.width}x${viewport.height}/wave2-diff:step2] expected word-level diff highlights (.sd-dw-add=${diffMetrics.addWords}, .sd-dw-del=${diffMetrics.delWords})`)
        }
        if (!diffMetrics.canScrollSrc || diffMetrics.scrolledLeft <= 0) {
          allFailures.push(`[${theme}/${viewport.width}x${viewport.height}/wave2-diff:step2] DDL pane must be horizontally scrollable (scrollW=${diffMetrics.srcScrollWidth}, clientW=${diffMetrics.srcClientWidth}, scrolledLeft=${diffMetrics.scrolledLeft})`)
        }
        if (diffMetrics.pageOverflow) {
          allFailures.push(`[${theme}/${viewport.width}x${viewport.height}/wave2-diff:step2] horizontal page overflow detected`)
        }
      }

      // Live risk banner linkage: uncheck destructive `table:orders` -> banner hides immediately!
      await page.locator('[data-testid="diff-obj-check:table:orders"]').uncheck()
      await page.waitForSelector('[data-testid="diff-risk-banner"]', { state: 'hidden', timeout: 3000 })
      await page.locator('[data-testid="diff-obj-check:table:orders"]').check()
      await page.waitForSelector('[data-testid="diff-risk-banner"]', { state: 'visible', timeout: 3000 })

      const step2Inv = await evaluateUiInvariants(page, {
        theme,
        expectModal: false,
        expectCheckbox: true,
        expectEngineGlyph: false,
        expectSelects: false,
        expectConnRows: true,
      })
      allFailures.push(...step2Inv.failures.map(f => `[${theme}/${viewport.width}x${viewport.height}/wave2-diff:step2] ${f}`))
      agg.selectArrowsMissing += step2Inv.metrics.selectArrowsMissing
      agg.fallbackIcons += step2Inv.metrics.fallbackIcons
      agg.leftStripes += step2Inv.metrics.leftStripes
      agg.wcagFailures += step2Inv.metrics.wcagFailures

      if (screenshotsDir) {
        fs.mkdirSync(screenshotsDir, { recursive: true })
        if (viewport.width === 1440) {
          await page.screenshot({ path: path.join(screenshotsDir, `wu11-${mode}-${theme}-step2-diff.png`), animations: 'disabled' })
        } else if (theme === 'dawn') {
          await page.screenshot({ path: path.join(screenshotsDir, `wu11-${mode}-${theme}-1280-diff.png`), animations: 'disabled' })
        }
      }

      // ④ <1280px cooperative Explorer collapse check (verify Explorer folds to 36px narrow rail!)
      if (viewport.width === 1280) {
        await page.setViewportSize({ width: 1180, height: 800 })
        await page.waitForSelector('[data-testid="wb-expand-sidebar"]', { state: 'visible', timeout: 5000 })
        const narrowOverflow = await page.evaluate(() => document.documentElement.scrollWidth > window.innerWidth + 1)
        if (narrowOverflow) {
          allFailures.push(`[${theme}/1180x800/wave2-diff:narrow] horizontal overflow under <1280px collapsed layout`)
        }
        if (screenshotsDir && theme === 'dawn') {
          fs.mkdirSync(screenshotsDir, { recursive: true })
          await page.screenshot({ path: path.join(screenshotsDir, `wu11-${mode}-${theme}-1180-collapsed.png`), animations: 'disabled' })
        }
        await page.setViewportSize(viewport)
        await page.waitForSelector('[data-testid="wb-expand-sidebar"]', { state: 'hidden', timeout: 5000 })
      }

      // ⑤ Step 3: Build plan -> verify Sync / Rollback dual tabs + missingRollbackObjects warning bar
      await page.locator('[data-testid="diff-next-btn"]').click()
      await page.waitForSelector('[data-testid="diff-missing-rollback-banner"]', { state: 'visible', timeout: 5000 })
      await page.waitForSelector('[data-testid="diff-script-preview"]', { state: 'visible', timeout: 5000 })
      await page.locator('[data-testid="diff-tab-rollback"]').click()
      const rbText = (await page.locator('[data-testid="diff-script-preview"]').textContent()) || ''
      if (!rbText.includes('DROP INDEX')) {
        allFailures.push(`[${theme}/${viewport.width}x${viewport.height}/wave2-diff:step3] rollback tab missing expected rollback SQL`)
      }
      await page.locator('[data-testid="diff-tab-sync"]').click()

      const step3Inv = await evaluateUiInvariants(page, {
        theme,
        expectModal: false,
        expectCheckbox: false,
        expectEngineGlyph: false,
        expectSelects: false,
        expectConnRows: true,
      })
      allFailures.push(...step3Inv.failures.map(f => `[${theme}/${viewport.width}x${viewport.height}/wave2-diff:step3] ${f}`))
      agg.selectArrowsMissing += step3Inv.metrics.selectArrowsMissing
      agg.fallbackIcons += step3Inv.metrics.fallbackIcons
      agg.leftStripes += step3Inv.metrics.leftStripes
      agg.wcagFailures += step3Inv.metrics.wcagFailures

      if (screenshotsDir && viewport.width === 1440 && (theme === 'dawn' || theme === 'amber')) {
        fs.mkdirSync(screenshotsDir, { recursive: true })
        await page.screenshot({ path: path.join(screenshotsDir, `wu11-${mode}-${theme}-step3-plan.png`), animations: 'disabled' })
      }
    }

    // Step 3g (wave2-jobs · WU-13): Verify conditional TitleBar #btn-jobs (hidden when idle,
    // revealed on WS `running` push with #jobs-dot left of theme button, #pop-jobs cancel + `已取消`
    // trace + history tab), DataGrid `高级导出…` -> strict 3-step streaming export wizard with
    // all <select> arrows, custom checkboxes, and Dawn/Amber/Grove contrast compliance.
    const runWave2Jobs = suite === 'wave2-jobs' || suite === 'wave2' || suite === 'all'
    if (runWave2Jobs) {
      // ① Idle state: TitleBar MUST NOT render #btn-jobs or any search input
      const idleJobsCount = await page.locator('#btn-jobs').count()
      if (idleJobsCount !== 0) {
        allFailures.push(`[${theme}/${viewport.width}x${viewport.height}/wave2-jobs:idle] Assertion #9: #btn-jobs must be hidden when idle (found ${idleJobsCount})`)
      }

      // Ensure WS socket is established before pushing `db://task-progress`
      if (mode === 'server') {
        const wsReadyDeadline = Date.now() + 5000
        while (wsSockets.length === 0 && Date.now() < wsReadyDeadline) {
          await page.waitForTimeout(50)
        }
        if (wsSockets.length === 0) {
          allFailures.push(`[${theme}/${viewport.width}x${viewport.height}/wave2-jobs:ws] no active /ws socket captured by routeWebSocket`)
        }
        // Wait briefly for `sub db://task-progress` message to complete
        await page.waitForTimeout(120)

        // ② Push `running` job over /ws -> #btn-jobs + #jobs-dot must appear left of theme toggle
        const runningPayload = {
          operationId: 'op_ws_orders_01',
          kind: 'export',
          status: 'running',
          title: 'Export public.orders (ZIP)',
          connId: 'conn-pg-1',
          phase: 'writing',
          processedRows: 64210,
          totalRows: 128420,
          bytesWritten: 25165824,
          updatedAt: Date.now(),
        }
        for (const ws of wsSockets) {
          ws.send(JSON.stringify({ type: 'event', topic: 'db://task-progress', payload: runningPayload }))
        }
        await page.waitForSelector('#btn-jobs', { state: 'visible', timeout: 5000 })
        await page.waitForSelector('#jobs-dot', { state: 'visible', timeout: 5000 })

        const btnOrder = await page.evaluate(() => {
          const jobs = document.getElementById('btn-jobs')
          const btns = [...document.querySelectorAll('.titlebar .tb-iconbtn')]
          const idx = btns.indexOf(jobs)
          const rJobs = jobs?.getBoundingClientRect()
          const rNext = btns[idx + 1]?.getBoundingClientRect()
          return {
            idx,
            leftOfTheme: Boolean(rJobs && rNext && rJobs.right <= rNext.left + 2),
          }
        })
        if (btnOrder.idx !== 0 || !btnOrder.leftOfTheme) {
          allFailures.push(`[${theme}/${viewport.width}x${viewport.height}/wave2-jobs:titlebar] #btn-jobs must render directly left of theme button (${JSON.stringify(btnOrder)})`)
        }

        // ③ Open #pop-jobs, check bounds + invariants + screenshot, then cancel & push `cancelled`
        await page.locator('#btn-jobs').click()
        await page.waitForSelector('#pop-jobs', { state: 'visible', timeout: 5000 })
        const popBounds = await page.evaluate(() => {
          const pop = document.getElementById('pop-jobs')
          if (!pop) return null
          const r = pop.getBoundingClientRect()
          return {
            left: r.left,
            right: r.right,
            top: r.top,
            bottom: r.bottom,
            inViewport: r.left >= 0 && r.top >= 0 && r.right <= window.innerWidth + 1 && r.bottom <= window.innerHeight + 1,
          }
        })
        if (!popBounds || !popBounds.inViewport) {
          allFailures.push(`[${theme}/${viewport.width}x${viewport.height}/wave2-jobs:popover] #pop-jobs clipped outside viewport (${JSON.stringify(popBounds)})`)
        }

        const popRunningInv = await evaluateUiInvariants(page, {
          theme,
          expectModal: false,
          expectCheckbox: false,
          expectEngineGlyph: false,
          expectSelects: false,
          expectConnRows: true,
        })
        allFailures.push(...popRunningInv.failures.map(f => `[${theme}/${viewport.width}x${viewport.height}/wave2-jobs:pop-running] ${f}`))
        agg.selectArrowsMissing += popRunningInv.metrics.selectArrowsMissing
        agg.fallbackIcons += popRunningInv.metrics.fallbackIcons
        agg.leftStripes += popRunningInv.metrics.leftStripes
        agg.wcagFailures += popRunningInv.metrics.wcagFailures

        if (screenshotsDir && viewport.width === 1440 && theme === 'dawn') {
          fs.mkdirSync(screenshotsDir, { recursive: true })
          await page.screenshot({ path: path.join(screenshotsDir, `wu13-${mode}-${theme}-jobs-running.png`), animations: 'disabled' })
        }

        // Click cancel button & push `cancelled` event -> assert `已取消` trace & #jobs-dot hidden
        await page.locator('[data-testid="job-cancel-op_ws_orders_01"]').click()
        const cancelledPayload = {
          ...runningPayload,
          status: 'cancelled',
          updatedAt: Date.now() + 200,
        }
        for (const ws of wsSockets) {
          ws.send(JSON.stringify({ type: 'event', topic: 'db://task-progress', payload: cancelledPayload }))
        }
        await page.waitForSelector('[data-testid="job-status-op_ws_orders_01"]', { state: 'visible', timeout: 5000 })
        const cancelText = ((await page.locator('[data-testid="job-status-op_ws_orders_01"]').textContent()) || '').trim()
        if (!cancelText.includes('已取消')) {
          allFailures.push(`[${theme}/${viewport.width}x${viewport.height}/wave2-jobs:cancel] expected cancelled trace '已取消', got '${cancelText}'`)
        }
        const dotAfterCancel = await page.locator('#jobs-dot').count()
        if (dotAfterCancel !== 0) {
          allFailures.push(`[${theme}/${viewport.width}x${viewport.height}/wave2-jobs:cancel] #jobs-dot must hide after no running jobs remain`)
        }

        if (screenshotsDir && viewport.width === 1440) {
          fs.mkdirSync(screenshotsDir, { recursive: true })
          await page.screenshot({ path: path.join(screenshotsDir, `wu13-${mode}-${theme}-jobs-cancelled.png`), animations: 'disabled' })
        }

        // Verify History tab renders persisted cancelled entry, then clear recent & verify idle hides #btn-jobs
        await page.locator('[data-testid="jobs-tab-history"]').click()
        await page.locator('#pop-jobs', { hasText: 'Export reporting.monthly_rollup (CSV)' }).waitFor({ state: 'visible', timeout: 5000 })
        await page.locator('[data-testid="jobs-tab-current"]').click()
        await page.locator('[data-testid="jobs-clear-recent"]').click()
        await page.waitForSelector('#btn-jobs', { state: 'hidden', timeout: 5000 })
      }

      // ④ Open public.orders -> DataGrid Export dropdown -> Advanced export… -> strict 3-step wizard
      const ordersLeaf = page.locator('[data-testid="schema-tbl:public.orders"]')
      if (!(await ordersLeaf.isVisible().catch(() => false))) {
        await page.locator('[data-testid="schema-node:public"]').click()
        await ordersLeaf.waitFor({ state: 'visible', timeout: 5000 })
      }
      await ordersLeaf.click()
      const segDataBtn = page.locator('[data-testid="object-view-data"]').first()
      if ((await segDataBtn.count()) > 0 && (await segDataBtn.isVisible().catch(() => false))) {
        await segDataBtn.click()
      }
      await page.locator('[data-testid="grid-row"]:visible').first().waitFor({ state: 'visible', timeout: 5000 })

      // Open DataGrid export dropdown & click `高级导出…`
      await page.locator('.db-object-workspace button', { hasText: '导出' }).first().click()
      await page.waitForSelector('[data-testid="grid-advanced-export"]', { state: 'visible', timeout: 5000 })
      await page.locator('[data-testid="grid-advanced-export"]').click()
      await page.waitForSelector('.db-file-flow', { state: 'visible', timeout: 5000 })

      // §0.2B #7: Export wizard MUST strictly keep 3 steps (Scope -> Review -> Receipt)
      const stepCount = await page.locator('.db-file-flow-steps li').count()
      if (stepCount !== 3) {
        allFailures.push(`[${theme}/${viewport.width}x${viewport.height}/wave2-jobs:export] expected strictly 3 wizard steps (§0.2B #7), got ${stepCount}`)
      }

      // Ensure CSV format selected so format, packaging, encoding <select> and checkboxes are all visible
      await page.locator('[data-testid="dbexport-format"]').selectOption('csv')
      await page.locator('[data-testid="dbexport-packaging"]').selectOption('split_100')
      await page.locator('[data-testid="dbexport-encoding"]').selectOption('utf-8-bom')

      const wizardInv = await evaluateUiInvariants(page, {
        theme,
        expectModal: true,
        expectCheckbox: true,
        expectEngineGlyph: false,
        expectSelects: true,
        expectConnRows: true,
      })
      allFailures.push(...wizardInv.failures.map(f => `[${theme}/${viewport.width}x${viewport.height}/wave2-jobs:wizard] ${f}`))
      agg.selectArrowsMissing += wizardInv.metrics.selectArrowsMissing
      agg.fallbackIcons += wizardInv.metrics.fallbackIcons
      agg.leftStripes += wizardInv.metrics.leftStripes
      agg.wcagFailures += wizardInv.metrics.wcagFailures

      if (screenshotsDir && viewport.width === 1440) {
        fs.mkdirSync(screenshotsDir, { recursive: true })
        await page.screenshot({ path: path.join(screenshotsDir, `wu13-${mode}-${theme}-export-wizard.png`), animations: 'disabled' })
      }

      // Walk Step 1 -> Step 2 (Review) -> Step 3 (Receipt) and verify Web download copy `已发起下载`
      await page.locator('[data-testid="dbflow-next"]').click()
      await page.waitForSelector('[data-testid="dbexport-review"]', { state: 'visible', timeout: 5000 })
      if (mode === 'server') {
        await page.locator('[data-testid="dbexport-run"]').click()
        await page.waitForSelector('[data-testid="dbflow-receipt"]', { state: 'visible', timeout: 5000 })
        await page.locator('[data-testid="dbflow-receipt"]', { hasText: '已发起下载' }).waitFor({ state: 'visible', timeout: 5000 })
      }
      await page.locator('.db-file-flow button:has(svg[data-icon="x"])').first().click()
      await page.waitForSelector('.db-file-flow', { state: 'hidden', timeout: 5000 })
    }

    // Step 3h (wave2-struct · WU-10): Verify multi-change structure draft designer (#tsec-struct &
    // #struct-draft-bar), §0.2B #6 preservation (search + x/y + refresh, NO New Table in Columns),
    // zero left stripes on diff rows, non-SQLite strictly hides SQLite rebuild button, Add Index
    // modal <select> arrows, and Schema menu -> visual Create Partitioned Table modal.
    const runWave2Struct = suite === 'wave2-struct' || suite === 'wave2' || suite === 'all'
    if (runWave2Struct) {
      const ordersLeaf = page.locator('[data-testid="schema-tbl:public.orders"]')
      if (!(await ordersLeaf.isVisible().catch(() => false))) {
        await page.locator('[data-testid="schema-node:public"]').click()
        await ordersLeaf.waitFor({ state: 'visible', timeout: 5000 })
      }
      await ordersLeaf.click()
      await page.waitForSelector('[data-testid="seg-structure"]', { state: 'visible', timeout: 5000 })
      await page.locator('[data-testid="seg-structure"]').click()
      await page.waitForSelector('#tsec-struct', { state: 'visible', timeout: 5000 })
      await page.locator('#tsec-struct td', { hasText: 'customer_id' }).first().waitFor({ state: 'visible', timeout: 5000 })

      // ① §0.2B #6: metadata search + x/y count + Refresh preserved; NO "New table" button in Columns tab
      const colMetaCount = (await page.locator('#tsec-struct .db-metadata-count').textContent())?.trim()
      if (colMetaCount !== '10 / 10') {
        allFailures.push(`[${theme}/${viewport.width}x${viewport.height}/wave2-struct:columns] expected "10 / 10", got "${colMetaCount}"`)
      }
      const dupNewTableCount = await page.locator('#tsec-struct button', { hasText: /新建表|New table/ }).count()
      if (dupNewTableCount > 0) {
        allFailures.push(`[${theme}/${viewport.width}x${viewport.height}/wave2-struct:columns] §0.2B #6 violation: found ${dupNewTableCount} "New table" button inside #tsec-struct`)
      }

      // ② Stage multi-change draft: add a new inline column + modify existing `status` column
      await page.locator('#tsec-struct .db-structure-toolbar button', { hasText: /添加列|Add column/ }).click()
      await page.waitForSelector('#struct-draft-bar', { state: 'visible', timeout: 5000 })
      const addedRow = page.locator('#tsec-struct tr[data-draft-status="added"]').first()
      await addedRow.locator('input').nth(0).fill('priority')
      await addedRow.locator('input').nth(1).fill('integer')

      // Click `status` cell to inline-edit and modify its type
      await page.locator('#tsec-struct tr[data-testid="struct-col-row-status"] td').nth(2).click()
      const modRow = page.locator('#tsec-struct tr[data-testid="struct-col-row-status"]')
      await modRow.locator('input').nth(1).fill('varchar(32)')

      // Strictly assert non-SQLite connection hides SQLite rebuild button & notice
      const sqliteRebuildBtnCount = await page.locator('[data-testid="btn-sqlite-rebuild"]').count()
      const sqliteNoticeCount = await page.locator('[data-testid="sqlite-rebuild-notice"]').count()
      if (sqliteRebuildBtnCount > 0 || sqliteNoticeCount > 0) {
        allFailures.push(`[${theme}/${viewport.width}x${viewport.height}/wave2-struct:sqlite-gate] non-SQLite table rendered SQLite rebuild controls (btn=${sqliteRebuildBtnCount}, notice=${sqliteNoticeCount})`)
      }

      // Verify zero vertical left color stripes on diff rows (.db-struct-row-add / .db-struct-row-mod)
      const diffRowStripes = await page.evaluate(() => {
        const targets = [...document.querySelectorAll('#tsec-struct .db-struct-row-add, #tsec-struct .db-struct-row-mod, #tsec-struct .db-struct-row-add td, #tsec-struct .db-struct-row-mod td')]
        let count = 0
        for (const el of targets) {
          const st = getComputedStyle(el)
          const blw = parseFloat(st.borderLeftWidth) || 0
          if (blw >= 2) count++
          const bef = getComputedStyle(el, '::before')
          if (bef && bef.content && bef.content !== 'none' && bef.content !== 'normal') {
            const bw = parseFloat(bef.width) || 0
            const bh = parseFloat(bef.height) || 0
            if (bw > 0 && bw <= 6 && bh >= 12) count++
          }
        }
        return count
      })
      if (diffRowStripes > 0) {
        allFailures.push(`[${theme}/${viewport.width}x${viewport.height}/wave2-struct:stripes] found ${diffRowStripes} vertical left stripe(s) on structure diff rows`)
      }

      const structDraftInv = await evaluateUiInvariants(page, {
        theme,
        expectModal: false,
        expectCheckbox: true,
        expectEngineGlyph: false,
        expectSelects: false,
        expectConnRows: true,
      })
      allFailures.push(...structDraftInv.failures.map(f => `[${theme}/${viewport.width}x${viewport.height}/wave2-struct:draft] ${f}`))
      agg.selectArrowsMissing += structDraftInv.metrics.selectArrowsMissing
      agg.fallbackIcons += structDraftInv.metrics.fallbackIcons
      agg.leftStripes += structDraftInv.metrics.leftStripes + diffRowStripes
      agg.wcagFailures += structDraftInv.metrics.wcagFailures

      if (screenshotsDir && viewport.width === 1440) {
        fs.mkdirSync(screenshotsDir, { recursive: true })
        await page.screenshot({ path: path.join(screenshotsDir, `wu10-${mode}-${theme}-struct-draft.png`), animations: 'disabled' })
      }

      // ③ Preview Alter SQL modal from #struct-draft-bar
      await page.locator('[data-testid="struct-draft-preview"]').click()
      await page.waitForSelector('[data-testid="alter-preview-modal"]', { state: 'visible', timeout: 5000 })
      const previewSqlText = (await page.locator('[data-testid="alter-preview-sql"]').textContent()) || ''
      if (!previewSqlText.includes('ADD COLUMN "priority"') || !previewSqlText.includes('ALTER COLUMN "status"')) {
        allFailures.push(`[${theme}/${viewport.width}x${viewport.height}/wave2-struct:preview] unexpected alter preview SQL: ${previewSqlText}`)
      }
      const alterPreviewInv = await evaluateUiInvariants(page, {
        theme,
        expectModal: true,
        expectCheckbox: false,
        expectEngineGlyph: false,
        expectSelects: false,
        expectConnRows: true,
      })
      allFailures.push(...alterPreviewInv.failures.map(f => `[${theme}/${viewport.width}x${viewport.height}/wave2-struct:preview] ${f}`))
      agg.selectArrowsMissing += alterPreviewInv.metrics.selectArrowsMissing
      agg.fallbackIcons += alterPreviewInv.metrics.fallbackIcons
      agg.leftStripes += alterPreviewInv.metrics.leftStripes
      agg.wcagFailures += alterPreviewInv.metrics.wcagFailures

      if (screenshotsDir && viewport.width === 1440 && theme === 'dawn') {
        fs.mkdirSync(screenshotsDir, { recursive: true })
        await page.screenshot({ path: path.join(screenshotsDir, `wu10-${mode}-${theme}-alter-preview.png`), animations: 'disabled' })
      }

      await page.locator('[data-testid="alter-preview-modal"] button:has(svg[data-icon="x"])').first().click()
      await page.waitForSelector('[data-testid="alter-preview-modal"]', { state: 'hidden', timeout: 5000 })
      await page.locator('[data-testid="struct-draft-reset"]').click()
      await page.waitForSelector('#struct-draft-bar', { state: 'hidden', timeout: 5000 })

      // ④ Indexes tab Add Index modal (<select> arrow & custom checkbox check)
      await page.locator('[data-testid="object-view-indexes"]').click()
      await page.locator('#tsec-struct .db-structure-toolbar button', { hasText: /新建索引|Add index/ }).click()
      await page.waitForSelector('[data-testid="struct-add-index-modal"]', { state: 'visible', timeout: 5000 })
      const addIdxInv = await evaluateUiInvariants(page, {
        theme,
        expectModal: true,
        expectCheckbox: true,
        expectEngineGlyph: false,
        expectSelects: true,
        expectConnRows: true,
      })
      allFailures.push(...addIdxInv.failures.map(f => `[${theme}/${viewport.width}x${viewport.height}/wave2-struct:add-index] ${f}`))
      agg.selectArrowsMissing += addIdxInv.metrics.selectArrowsMissing
      agg.fallbackIcons += addIdxInv.metrics.fallbackIcons
      agg.leftStripes += addIdxInv.metrics.leftStripes
      agg.wcagFailures += addIdxInv.metrics.wcagFailures
      await page.locator('[data-testid="struct-add-index-modal"] button:has(svg[data-icon="x"])').first().click()
      await page.waitForSelector('[data-testid="struct-add-index-modal"]', { state: 'hidden', timeout: 5000 })

      // ⑤ Schema context menu -> Visual Create Partitioned Table modal (CreateObjectModal)
      await page.locator('[data-testid="schema-node:public"]').click({ button: 'right' })
      await page.locator('button', { hasText: /新建表|New table/ }).first().click()
      await page.waitForSelector('[data-testid="create-object-modal"]', { state: 'visible', timeout: 5000 })
      await page.locator('[data-testid="create-table-name"]').fill('order_events')
      await page.locator('[data-testid="create-partition-strategy"]').selectOption('RANGE')
      await page.locator('[data-testid="create-partition-key"]').fill('created_at')
      await page.locator('[data-testid="create-add-partition"]').click()
      const createSqlText = (await page.locator('[data-testid="create-table-sql-preview"]').textContent()) || ''
      if (!createSqlText.includes('PARTITION BY RANGE (created_at)') || !createSqlText.includes('PARTITION OF "public"."order_events"')) {
        allFailures.push(`[${theme}/${viewport.width}x${viewport.height}/wave2-struct:create-table] unexpected partitioned CREATE TABLE SQL: ${createSqlText}`)
      }

      const createModalInv = await evaluateUiInvariants(page, {
        theme,
        expectModal: true,
        expectCheckbox: true,
        expectEngineGlyph: false,
        expectSelects: true,
        expectConnRows: true,
      })
      allFailures.push(...createModalInv.failures.map(f => `[${theme}/${viewport.width}x${viewport.height}/wave2-struct:create-table] ${f}`))
      agg.selectArrowsMissing += createModalInv.metrics.selectArrowsMissing
      agg.fallbackIcons += createModalInv.metrics.fallbackIcons
      agg.leftStripes += createModalInv.metrics.leftStripes
      agg.wcagFailures += createModalInv.metrics.wcagFailures

      if (screenshotsDir && viewport.width === 1440) {
        fs.mkdirSync(screenshotsDir, { recursive: true })
        await page.screenshot({ path: path.join(screenshotsDir, `wu10-${mode}-${theme}-create-partitioned-table.png`), animations: 'disabled' })
      }
      await page.locator('[data-testid="create-object-modal"] button:has(svg[data-icon="x"])').first().click()
      await page.waitForSelector('[data-testid="create-object-modal"]', { state: 'hidden', timeout: 5000 })
    }

    // Step 3i (wave2-compare · WU-12): Verify batch multi-table streaming Data Compare pane,
    // strict absence of prototype #btn-cmp-trunc demo button (§0.2B #9), multi-table switching,
    // field mapping modal, export SQL modal, real backend truncation fuse locking sync, and
    // <select> arrows + checkboxes + zero stripes + WCAG contrast across Dawn/Amber/Grove.
    const runWave2Compare = suite === 'wave2-compare' || suite === 'wave2' || suite === 'all'
    if (runWave2Compare) {
      // ① Open Data Compare from `public` schema context menu
      const pubSchema = page.locator('[data-testid="schema-node:public"]')
      await pubSchema.waitFor({ state: 'visible', timeout: 5000 })
      await pubSchema.click({ button: 'right' })
      await page.waitForSelector('[data-testid="wb-compare"]', { state: 'visible', timeout: 5000 })
      await page.locator('[data-testid="wb-compare"]').click()
      await page.waitForSelector('[data-testid="compare-pane"]', { state: 'visible', timeout: 5000 })

      // ② Hard §0.2B #9 check: prototype demo button `#btn-cmp-trunc` MUST NOT exist in DOM!
      const forbiddenDemoBtn = await page.locator('#btn-cmp-trunc').count()
      if (forbiddenDemoBtn > 0) {
        allFailures.push(`[${theme}/${viewport.width}x${viewport.height}/wave2-compare] §0.2B #9 violation: forbidden prototype button #btn-cmp-trunc found in production DOM`)
      }

      // ③ Verify swap direction works cleanly when schemas differ
      await page.locator('[data-testid="cmp-tgt-schema"]').selectOption('reporting')
      const dirBefore = (await page.locator('[data-testid="cmp-dir-label"]').textContent())?.trim()
      await page.locator('[data-testid="cmp-swap-btn"]').click()
      const dirAfter = (await page.locator('[data-testid="cmp-dir-label"]').textContent())?.trim()
      if (dirBefore === dirAfter) {
        allFailures.push(`[${theme}/${viewport.width}x${viewport.height}/wave2-compare:swap] direction label did not update after swap ("${dirBefore}")`)
      }
      await page.locator('[data-testid="cmp-swap-btn"]').click()
      await page.locator('[data-testid="cmp-tgt-schema"]').selectOption('public')

      // ④ Run batch compare at 50,000 budget -> verify multi-table switching, filters, & UI invariants
      await page.locator('[data-testid="cmp-run-btn"]').click()
      await page.waitForSelector('[data-testid="cmp-diff-table"]', { state: 'visible', timeout: 5000 })

      const cmpMainInv = await evaluateUiInvariants(page, {
        theme,
        expectModal: false,
        expectCheckbox: true,
        expectEngineGlyph: false,
        expectSelects: true,
        expectConnRows: true,
      })
      allFailures.push(...cmpMainInv.failures.map(f => `[${theme}/${viewport.width}x${viewport.height}/wave2-compare:main] ${f}`))
      agg.selectArrowsMissing += cmpMainInv.metrics.selectArrowsMissing
      agg.fallbackIcons += cmpMainInv.metrics.fallbackIcons
      agg.leftStripes += cmpMainInv.metrics.leftStripes
      agg.wcagFailures += cmpMainInv.metrics.wcagFailures

      // Switch between `customers` and `orders` tables in left list
      await page.locator('[data-testid="cmp-table-item:customers"]').click()
      await page.locator('[data-testid="cmp-diff-table"]', { hasText: 'Ada Lovelace' }).waitFor({ state: 'visible', timeout: 5000 })
      await page.locator('[data-testid="cmp-table-item:orders"]').click()
      await page.locator('[data-testid="cmp-diff-table"]', { hasText: '904218' }).waitFor({ state: 'visible', timeout: 5000 })

      // Open Field Mapping modal -> verify backdrop luminance + <select> arrows + checkboxes inside modal
      await page.locator('[data-testid="cmp-mapping-btn"]').click()
      await page.waitForSelector('[data-testid="cmp-field-mapping-modal"]', { state: 'visible', timeout: 5000 })
      await page.waitForSelector('[data-testid="cmp-map-col:id"]', { state: 'visible', timeout: 5000 })
      const mappingInv = await evaluateUiInvariants(page, {
        theme,
        expectModal: true,
        expectCheckbox: true,
        expectEngineGlyph: false,
        expectSelects: true,
        expectConnRows: true,
      })
      allFailures.push(...mappingInv.failures.map(f => `[${theme}/${viewport.width}x${viewport.height}/wave2-compare:mapping-modal] ${f}`))
      agg.selectArrowsMissing += mappingInv.metrics.selectArrowsMissing
      agg.fallbackIcons += mappingInv.metrics.fallbackIcons
      agg.leftStripes += mappingInv.metrics.leftStripes
      agg.wcagFailures += mappingInv.metrics.wcagFailures
      await page.locator('[data-testid="cmp-field-mapping-modal"] button:has(svg[data-icon="x"])').first().click()
      await page.waitForSelector('[data-testid="cmp-field-mapping-modal"]', { state: 'hidden', timeout: 5000 })

      // Open Export SQL modal -> verify SQL preview & backdrop luminance
      await page.locator('[data-testid="cmp-export-sql-btn"]').click()
      await page.waitForSelector('[data-testid="cmp-sql-modal"]', { state: 'visible', timeout: 5000 })
      const sqlModalInv = await evaluateUiInvariants(page, {
        theme,
        expectModal: true,
        expectCheckbox: false,
        expectEngineGlyph: false,
        expectSelects: false,
        expectConnRows: true,
      })
      allFailures.push(...sqlModalInv.failures.map(f => `[${theme}/${viewport.width}x${viewport.height}/wave2-compare:sql-modal] ${f}`))
      agg.selectArrowsMissing += sqlModalInv.metrics.selectArrowsMissing
      agg.fallbackIcons += sqlModalInv.metrics.fallbackIcons
      agg.leftStripes += sqlModalInv.metrics.leftStripes
      agg.wcagFailures += sqlModalInv.metrics.wcagFailures
      await page.locator('[data-testid="cmp-sql-modal"] button:has(svg[data-icon="x"])').first().click()
      await page.waitForSelector('[data-testid="cmp-sql-modal"]', { state: 'hidden', timeout: 5000 })

      if (screenshotsDir && viewport.width === 1440) {
        fs.mkdirSync(screenshotsDir, { recursive: true })
        await page.screenshot({ path: path.join(screenshotsDir, `wu12-${mode}-${theme}-compare-main.png`), animations: 'disabled' })
      }

      // ⑤ Real backend truncation fuse: lower rowBudget to 5000 -> backend returns sourceTruncated=true, syncEligible=false
      await page.locator('[data-testid="cmp-row-budget"]').selectOption('5000')
      await page.locator('[data-testid="cmp-run-btn"]').click()
      await page.waitForSelector('[data-testid="cmp-trunc-banner"]', { state: 'visible', timeout: 5000 })

      const syncDisabled = await page.locator('[data-testid="cmp-sync-btn"]').isDisabled()
      const exportDisabled = await page.locator('[data-testid="cmp-export-sql-btn"]').isDisabled()
      if (!syncDisabled || !exportDisabled) {
        allFailures.push(`[${theme}/${viewport.width}x${viewport.height}/wave2-compare:trunc] real truncated state must disable sync (${syncDisabled}) & export (${exportDisabled}) buttons`)
      }

      const truncInv = await evaluateUiInvariants(page, {
        theme,
        expectModal: false,
        expectCheckbox: true,
        expectEngineGlyph: false,
        expectSelects: true,
        expectConnRows: true,
      })
      allFailures.push(...truncInv.failures.map(f => `[${theme}/${viewport.width}x${viewport.height}/wave2-compare:trunc] ${f}`))
      agg.selectArrowsMissing += truncInv.metrics.selectArrowsMissing
      agg.fallbackIcons += truncInv.metrics.fallbackIcons
      agg.leftStripes += truncInv.metrics.leftStripes
      agg.wcagFailures += truncInv.metrics.wcagFailures

      if (screenshotsDir && viewport.width === 1440) {
        fs.mkdirSync(screenshotsDir, { recursive: true })
        await page.screenshot({ path: path.join(screenshotsDir, `wu12-${mode}-${theme}-compare-truncated.png`), animations: 'disabled' })
      }
    }

    // Step 3j (wave2-transfer · WU-15): Verify unified TransferPane (#docpane-transfer 3-step wizard,
    // left saved task tree with zero secrets persisted, case-conversion <select> arrow, per-table WHERE
    // modal, DDL review modal, exact Overwrite re-entry gate, read-only top-layer #modal-unlock,
    // #pop-jobs live progress linkage, and SqlConsole output「传至目标表」QueryResultTransferModal).
    const runWave2Transfer = suite === 'wave2-transfer' || suite === 'wave2' || suite === 'all'
    if (runWave2Transfer) {
      // ① Open TransferPane from Schema `public` context menu (zero dual-entry modal!)
      await page.locator('[data-testid="schema-node:public"]').click({ button: 'right' })
      await page.waitForSelector('[data-testid="wb-transfer"]', { state: 'visible', timeout: 5000 })
      await page.locator('[data-testid="wb-transfer"]').click()
      await page.waitForSelector('#docpane-transfer', { state: 'visible', timeout: 5000 })
      await page.waitForSelector('[data-testid="wbtab-transfer"]', { state: 'visible', timeout: 5000 })
      await page.waitForSelector('#transfer-saved-list', { state: 'visible', timeout: 5000 })

      // Save task in left TransferTaskTree and verify zero secrets are written to localStorage
      await page.locator('[data-testid="transfer-save-task-btn"]').click()
      await page.waitForSelector('[data-testid="transfer-save-name-input"]', { state: 'visible', timeout: 5000 })
      await page.locator('[data-testid="transfer-save-name-input"]').fill('Nightly PG Reporting Sync')
      await page.locator('[data-testid="transfer-save-confirm-btn"]').click()
      await page.locator('#transfer-saved-list', { hasText: 'Nightly PG Reporting Sync' }).waitFor({ state: 'visible', timeout: 5000 })
      const savedTasksRaw = await page.evaluate(() => localStorage.getItem('catio-transfer-tasks') || '')
      if (/password|secret|passphrase|privateKey|mock-demo-secret/i.test(savedTasksRaw)) {
        allFailures.push(`[${theme}/${viewport.width}x${viewport.height}/wave2-transfer:secrets] saved transfer task leaked secret field: ${savedTasksRaw}`)
      }

      // Step 1 invariants (select arrows, checkboxes, zero fallback icons, zero left stripes)
      const step1Inv = await evaluateUiInvariants(page, {
        theme,
        expectModal: false,
        expectCheckbox: true,
        expectEngineGlyph: false,
        expectSelects: true,
        expectConnRows: true,
      })
      allFailures.push(...step1Inv.failures.map(f => `[${theme}/${viewport.width}x${viewport.height}/wave2-transfer:step1] ${f}`))
      agg.selectArrowsMissing += step1Inv.metrics.selectArrowsMissing
      agg.fallbackIcons += step1Inv.metrics.fallbackIcons
      agg.leftStripes += step1Inv.metrics.leftStripes
      agg.wcagFailures += step1Inv.metrics.wcagFailures

      if (screenshotsDir && viewport.width === 1440) {
        fs.mkdirSync(screenshotsDir, { recursive: true })
        await page.screenshot({ path: path.join(screenshotsDir, `wu15-${mode}-${theme}-transfer-step1.png`), animations: 'disabled' })
      }

      // ② Step 2: Topological plan, case-conversion <select> arrow, per-table WHERE modal, DDL review modal
      await page.locator('[data-testid="transfer-step1-next"]').click()
      await page.waitForSelector('[data-testid="transfer-step2-body"]', { state: 'visible', timeout: 5000 })
      await page.waitForSelector('[data-testid="transfer-case-select"]', { state: 'visible', timeout: 5000 })

      const step2Inv = await evaluateUiInvariants(page, {
        theme,
        expectModal: false,
        expectCheckbox: false,
        expectEngineGlyph: false,
        expectSelects: true,
        expectConnRows: true,
      })
      allFailures.push(...step2Inv.failures.map(f => `[${theme}/${viewport.width}x${viewport.height}/wave2-transfer:step2] ${f}`))
      agg.selectArrowsMissing += step2Inv.metrics.selectArrowsMissing
      agg.fallbackIcons += step2Inv.metrics.fallbackIcons
      agg.leftStripes += step2Inv.metrics.leftStripes
      agg.wcagFailures += step2Inv.metrics.wcagFailures

      // Switch case conversion to UPPER -> verify target table names transform, then switch back to keep
      await page.locator('[data-testid="transfer-case-select"]').selectOption('upper')
      await page.locator('[data-testid="transfer-plan-row-orders"]', { hasText: 'ORDERS' }).waitFor({ state: 'visible', timeout: 5000 })
      await page.locator('[data-testid="transfer-case-select"]').selectOption('keep')
      await page.locator('[data-testid="transfer-plan-row-orders"]', { hasText: 'orders' }).waitFor({ state: 'visible', timeout: 5000 })

      // Per-table WHERE modal
      await page.locator('[data-testid="transfer-where-btn-orders"]').click()
      await page.waitForSelector('[data-testid="transfer-where-modal"]', { state: 'visible', timeout: 5000 })
      const whereInv = await evaluateUiInvariants(page, {
        theme,
        expectModal: true,
        expectCheckbox: false,
        expectEngineGlyph: false,
        expectSelects: false,
        expectConnRows: true,
      })
      allFailures.push(...whereInv.failures.map(f => `[${theme}/${viewport.width}x${viewport.height}/wave2-transfer:where-modal] ${f}`))
      agg.selectArrowsMissing += whereInv.metrics.selectArrowsMissing
      agg.fallbackIcons += whereInv.metrics.fallbackIcons
      agg.leftStripes += whereInv.metrics.leftStripes
      agg.wcagFailures += whereInv.metrics.wcagFailures
      await page.locator('[data-testid="transfer-where-input"]').fill("status = 'paid'")
      await page.locator('[data-testid="transfer-where-save"]').click()
      await page.waitForSelector('[data-testid="transfer-where-modal"]', { state: 'hidden', timeout: 5000 })
      await page.locator('[data-testid="transfer-plan-row-orders"]', { hasText: "status = 'paid'" }).waitFor({ state: 'visible', timeout: 5000 })

      // Needs-review DDL modal
      await page.locator('[data-testid="transfer-review-ddl-v_daily_revenue"]').click()
      await page.waitForSelector('[data-testid="transfer-ddl-review-modal"]', { state: 'visible', timeout: 5000 })
      const ddlInv = await evaluateUiInvariants(page, {
        theme,
        expectModal: true,
        expectCheckbox: false,
        expectEngineGlyph: false,
        expectSelects: false,
        expectConnRows: true,
      })
      allFailures.push(...ddlInv.failures.map(f => `[${theme}/${viewport.width}x${viewport.height}/wave2-transfer:ddl-modal] ${f}`))
      agg.selectArrowsMissing += ddlInv.metrics.selectArrowsMissing
      agg.fallbackIcons += ddlInv.metrics.fallbackIcons
      agg.leftStripes += ddlInv.metrics.leftStripes
      agg.wcagFailures += ddlInv.metrics.wcagFailures
      if (screenshotsDir && viewport.width === 1440 && theme === 'dawn') {
        fs.mkdirSync(screenshotsDir, { recursive: true })
        await page.screenshot({ path: path.join(screenshotsDir, `wu15-${mode}-${theme}-ddl-review.png`), animations: 'disabled' })
      }
      await page.locator('[data-testid="transfer-ddl-confirm"]').click()
      await page.waitForSelector('[data-testid="transfer-ddl-review-modal"]', { state: 'hidden', timeout: 5000 })

      // ③ Step 3: Exact Overwrite confirmation gate + read-only #modal-unlock + #pop-jobs WS linkage
      await page.locator('[data-testid="transfer-step2-next"]').click()
      await page.waitForSelector('[data-testid="transfer-step3-body"]', { state: 'visible', timeout: 5000 })
      await page.locator('[data-testid="transfer-mode-overwrite"]').click()
      const execBtn = page.locator('[data-testid="transfer-execute-btn"]')
      if (!(await execBtn.isDisabled())) {
        allFailures.push(`[${theme}/${viewport.width}x${viewport.height}/wave2-transfer:overwrite] execute button must be disabled before exact target name re-entry`)
      }
      await page.locator('[data-testid="transfer-overwrite-confirm"]').fill('reporting ')
      if (!(await execBtn.isDisabled())) {
        allFailures.push(`[${theme}/${viewport.width}x${viewport.height}/wave2-transfer:overwrite] execute button must stay disabled on trailing-space mismatch`)
      }
      await page.locator('[data-testid="transfer-overwrite-confirm"]').fill('reporting')
      if (await execBtn.isDisabled()) {
        allFailures.push(`[${theme}/${viewport.width}x${viewport.height}/wave2-transfer:overwrite] execute button must enable once exact target schema is typed`)
      }

      const step3Inv = await evaluateUiInvariants(page, {
        theme,
        expectModal: false,
        expectCheckbox: false,
        expectEngineGlyph: false,
        expectSelects: false,
        expectConnRows: true,
      })
      allFailures.push(...step3Inv.failures.map(f => `[${theme}/${viewport.width}x${viewport.height}/wave2-transfer:step3] ${f}`))
      agg.selectArrowsMissing += step3Inv.metrics.selectArrowsMissing
      agg.fallbackIcons += step3Inv.metrics.fallbackIcons
      agg.leftStripes += step3Inv.metrics.leftStripes
      agg.wcagFailures += step3Inv.metrics.wcagFailures

      if (screenshotsDir && viewport.width === 1440) {
        fs.mkdirSync(screenshotsDir, { recursive: true })
        await page.screenshot({ path: path.join(screenshotsDir, `wu15-${mode}-${theme}-transfer-step3.png`), animations: 'disabled' })
      }

      // Clicking Execute on read-only target pops top-layer #modal-unlock without unmounting #docpane-transfer
      await execBtn.click()
      await page.waitForSelector('#modal-unlock', { state: 'visible', timeout: 5000 })
      if (!(await page.locator('#docpane-transfer').isVisible())) {
        allFailures.push(`[${theme}/${viewport.width}x${viewport.height}/wave2-transfer:ro-unlock] #docpane-transfer unmounted when #modal-unlock opened`)
      }
      await page.locator('[data-testid="unlock-confirm-btn"]').click()
      await page.waitForSelector('#modal-unlock', { state: 'hidden', timeout: 5000 })
      // High-risk unlock requires explicit re-click to execute
      await execBtn.click()
      await page.waitForSelector('[data-testid="transfer-progress-card"]', { state: 'visible', timeout: 5000 })

      // Verify /ws db://task-progress linkage with #btn-jobs & #pop-jobs
      if (mode === 'server' && wsSockets.length > 0) {
        const trJobPayload = {
          operationId: 'op_ws_transfer_verify_01',
          kind: 'transfer',
          status: 'running',
          title: 'Transfer public → reporting (3 objects)',
          phase: 'transferring:orders',
          processedRows: 64200,
          totalRows: 152600,
          startedAt: Date.now() - 800,
          updatedAt: Date.now(),
        }
        for (const ws of wsSockets) {
          ws.send(JSON.stringify({ type: 'event', topic: 'db://task-progress', payload: trJobPayload }))
        }
        await page.waitForSelector('#btn-jobs', { state: 'visible', timeout: 5000 })
        await page.waitForSelector('#jobs-dot', { state: 'visible', timeout: 5000 })
        for (const ws of wsSockets) {
          ws.send(JSON.stringify({ type: 'event', topic: 'db://task-progress', payload: { ...trJobPayload, status: 'done', processedRows: 152600, updatedAt: Date.now() + 200 } }))
        }
        await page.waitForSelector('#jobs-dot', { state: 'hidden', timeout: 5000 })
        await page.locator('#btn-jobs').click()
        await page.waitForSelector('#pop-jobs', { state: 'visible', timeout: 5000 })
        await page.locator('[data-testid="jobs-clear-recent"]').click()
        await page.waitForSelector('#btn-jobs', { state: 'hidden', timeout: 5000 })
      }

      // ④ SqlConsole output toolbar「传至目标表」-> QueryResultTransferModal
      await page.locator('[data-testid="wbtab-sql:1"]').click()
      await page.waitForSelector('.db-sql-console .cm-content', { state: 'visible', timeout: 5000 })
      const cmContent = page.locator('.db-sql-console .cm-content').first()
      await cmContent.click()
      await page.keyboard.press(process.platform === 'darwin' ? 'Meta+A' : 'Control+A')
      await page.keyboard.insertText('SELECT id, customer_id, status, amount FROM public.orders LIMIT 10;')
      await page.locator('[data-testid="sql-run"]').click()
      await page.waitForSelector('[data-testid="sql-transfer-result-btn"]', { state: 'visible', timeout: 5000 })
      await page.locator('[data-testid="sql-transfer-result-btn"]').click()
      await page.waitForSelector('[data-testid="query-result-transfer-modal"]', { state: 'visible', timeout: 5000 })
      const qrColsCount = await page.locator('[data-testid="qr-columns-table"] tbody tr').count()
      if (qrColsCount < 2) {
        allFailures.push(`[${theme}/${viewport.width}x${viewport.height}/wave2-transfer:query-result] expected >= 2 prefilled result columns, got ${qrColsCount}`)
      }
      const qrModalInv = await evaluateUiInvariants(page, {
        theme,
        expectModal: true,
        expectCheckbox: true,
        expectEngineGlyph: false,
        expectSelects: true,
        expectConnRows: true,
      })
      allFailures.push(...qrModalInv.failures.map(f => `[${theme}/${viewport.width}x${viewport.height}/wave2-transfer:query-result] ${f}`))
      agg.selectArrowsMissing += qrModalInv.metrics.selectArrowsMissing
      agg.fallbackIcons += qrModalInv.metrics.fallbackIcons
      agg.leftStripes += qrModalInv.metrics.leftStripes
      agg.wcagFailures += qrModalInv.metrics.wcagFailures
      if (screenshotsDir && viewport.width === 1440 && theme === 'dawn') {
        fs.mkdirSync(screenshotsDir, { recursive: true })
        await page.screenshot({ path: path.join(screenshotsDir, `wu15-${mode}-${theme}-query-result-transfer.png`), animations: 'disabled' })
      }
      await page.locator('[data-testid="query-result-transfer-modal"] button:has(svg[data-icon="x"])').first().click()
      await page.waitForSelector('[data-testid="query-result-transfer-modal"]', { state: 'hidden', timeout: 5000 })
    }

    // Step 3k (wave2-io · WU-14): Verify WU-14 4-step TableImportDialog (encoding/new-table DDL/conflict/SAVEPOINT/error CSV)
    // and SqlFileDialog (Web include-disabled notice / table restore / failure log export) across themes & viewports.
    const runWave2Io = suite === 'wave2-io' || suite === 'wave2' || suite === 'all'
    if (runWave2Io) {
      // ① Return to public.orders DataGrid and open TableImportDialog
      await page.locator('[data-testid="wbtab-table:public.orders"]').click()
      const dataSubtab = page.locator('[data-testid="object-view-data"]').first()
      if ((await dataSubtab.count()) > 0 && (await dataSubtab.isVisible().catch(() => false))) {
        await dataSubtab.click()
      }
      await page.locator('[data-testid="grid-row"]:visible').first().waitFor({ state: 'visible', timeout: 5000 })
      const importBtn = page.locator('button', { hasText: /^导入$|^Import$/ }).first()
      await importBtn.waitFor({ state: 'visible', timeout: 5000 })
      await importBtn.click()
      await page.waitForSelector('.db-file-flow', { state: 'visible', timeout: 5000 })

      // Assert §0.2B #7: strictly 4 steps in TableImportDialog
      const stepCount = await page.locator('.db-file-flow-steps li').count()
      if (stepCount !== 4) {
        allFailures.push(`[${theme}/${viewport.width}x${viewport.height}/wave2-io:import-steps] §0.2B #7 violation: expected 4 wizard steps, got ${stepCount}`)
      }

      if (mode === 'server') {
        // Upload sample CSV into Step 1 and verify encoding + delimiter <select> arrows & checkboxes
        await page.locator('[data-testid="browser-import-file"]').setInputFiles({
          name: 'orders_gb18030.csv',
          mimeType: 'text/csv',
          buffer: Buffer.from('id,amount,status\n1001,99.50,paid\n1002,bad_num,pending\n', 'utf8'),
        })
        await page.waitForSelector('[data-testid="dbimport-encoding"]', { state: 'visible', timeout: 5000 })
        await page.locator('[data-testid="dbimport-encoding"]').selectOption('gb18030')
        await page.locator('.db-file-flow button', { hasText: /更新预览|Update preview/ }).click()
        await page.waitForSelector('.db-file-flow table', { state: 'visible', timeout: 5000 })

        const step1Inv = await evaluateUiInvariants(page, {
          theme,
          expectModal: true,
          expectCheckbox: true,
          expectEngineGlyph: false,
          expectSelects: true,
          expectConnRows: true,
        })
        allFailures.push(...step1Inv.failures.map(f => `[${theme}/${viewport.width}x${viewport.height}/wave2-io:import-step1] ${f}`))
        agg.selectArrowsMissing += step1Inv.metrics.selectArrowsMissing
        agg.fallbackIcons += step1Inv.metrics.fallbackIcons
        agg.leftStripes += step1Inv.metrics.leftStripes
        agg.wcagFailures += step1Inv.metrics.wcagFailures

        // Step 2: Check Create New Table inferred DDL preview, then switch back to Existing + conflict strategy + continue-on-error
        await page.locator('[data-testid="dbflow-next"]').click()
        await page.waitForSelector('[data-testid="dbimport-mode-create"]', { state: 'visible', timeout: 5000 })
        await page.locator('[data-testid="dbimport-mode-create"]').click()
        await page.waitForSelector('[data-testid="dbimport-ddl-preview"]', { state: 'visible', timeout: 5000 })
        const ddlText = (await page.locator('[data-testid="dbimport-ddl-preview"]').textContent()) || ''
        if (!ddlText.includes('CREATE TABLE')) {
          allFailures.push(`[${theme}/${viewport.width}x${viewport.height}/wave2-io:import-ddl] missing CREATE TABLE in DDL preview: ${ddlText}`)
        }
        await page.locator('[data-testid="dbimport-mode-existing"]').click()
        await page.waitForSelector('[data-testid="dbimport-conflict-strategy"]', { state: 'visible', timeout: 5000 })
        await page.locator('[data-testid="dbimport-conflict-strategy"]').selectOption('skip')
        await page.locator('[data-testid="dbimport-continue-on-error"]').check()

        const step2Inv = await evaluateUiInvariants(page, {
          theme,
          expectModal: true,
          expectCheckbox: true,
          expectEngineGlyph: false,
          expectSelects: true,
          expectConnRows: true,
        })
        allFailures.push(...step2Inv.failures.map(f => `[${theme}/${viewport.width}x${viewport.height}/wave2-io:import-step2] ${f}`))
        agg.selectArrowsMissing += step2Inv.metrics.selectArrowsMissing
        agg.fallbackIcons += step2Inv.metrics.fallbackIcons
        agg.leftStripes += step2Inv.metrics.leftStripes
        agg.wcagFailures += step2Inv.metrics.wcagFailures

        if (screenshotsDir && viewport.width === 1440) {
          fs.mkdirSync(screenshotsDir, { recursive: true })
          await page.screenshot({ path: path.join(screenshotsDir, `wu14-${mode}-${theme}-import-step2.png`), animations: 'disabled' })
        }

        // Step 3 (Review) -> Execute -> Step 4 (Receipt with error CSV export and NO second run button)
        await page.locator('[data-testid="dbflow-next"]').click()
        await page.waitForSelector('[data-testid="dbimport-review"]', { state: 'visible', timeout: 5000 })
        await page.locator('[data-testid="dbimport-run"]').click()
        await page.waitForSelector('[data-testid="dbimport-export-errors"]', { state: 'visible', timeout: 5000 })
        const secondRunBtns = await page.locator('[data-testid="dbimport-run"]').count()
        if (secondRunBtns > 0) {
          allFailures.push(`[${theme}/${viewport.width}x${viewport.height}/wave2-io:import-receipt] §0.2B #7 violation: Step 4 rendered ${secondRunBtns} execute button(s)`)
        }
      }

      await page.locator('.db-file-flow-header button:has(svg[data-icon="x"])').first().click()
      await page.waitForSelector('.db-file-flow', { state: 'hidden', timeout: 5000 })

      // ② Open SqlFileDialog from SQL Console More menu
      await page.locator('[data-testid^="wbtab-sql:"]').first().click()
      const moreActionsBtn = page.locator('button[aria-label="更多操作"], button[aria-label="More actions"]').first()
      await moreActionsBtn.waitFor({ state: 'visible', timeout: 5000 })
      await moreActionsBtn.click()
      await page.waitForSelector('[data-testid="sql-run-file"]', { state: 'visible', timeout: 5000 })
      await page.locator('[data-testid="sql-run-file"]').click()
      await page.waitForSelector('[data-testid="sqlfile-dialog"]', { state: 'visible', timeout: 5000 })
      await page.waitForSelector('[data-testid="sqlfile-include-notice"]', { state: 'visible', timeout: 5000 })

      if (mode === 'server') {
        await page.locator('[data-testid="browser-sql-file"]').setInputFiles({
          name: 'restore_dump.sql',
          mimeType: 'application/sql',
          buffer: Buffer.from('CREATE TABLE public.orders(id BIGINT);\nINSERT INTO public.orders VALUES (1);\nINSERT INTO public.customers VALUES (1);\n', 'utf8'),
        })
        await page.waitForSelector('[data-testid="sqlfile-table-restore"]', { state: 'visible', timeout: 5000 })

        const sqlFileInv = await evaluateUiInvariants(page, {
          theme,
          expectModal: true,
          expectCheckbox: true,
          expectEngineGlyph: false,
          expectSelects: false,
          expectConnRows: true,
        })
        allFailures.push(...sqlFileInv.failures.map(f => `[${theme}/${viewport.width}x${viewport.height}/wave2-io:sqlfile] ${f}`))
        agg.selectArrowsMissing += sqlFileInv.metrics.selectArrowsMissing
        agg.fallbackIcons += sqlFileInv.metrics.fallbackIcons
        agg.leftStripes += sqlFileInv.metrics.leftStripes
        agg.wcagFailures += sqlFileInv.metrics.wcagFailures

        if (screenshotsDir && viewport.width === 1440) {
          fs.mkdirSync(screenshotsDir, { recursive: true })
          await page.screenshot({ path: path.join(screenshotsDir, `wu14-${mode}-${theme}-sqlfile.png`), animations: 'disabled' })
        }

        // Execute and verify failure log export button appears
        await page.locator('[data-testid="sqlfile-dialog"] button:has(svg[data-icon="play"])').first().click()
        await page.waitForSelector('[data-testid="sqlfile-export-failures"]', { state: 'visible', timeout: 5000 })
      }

      await page.locator('[data-testid="sqlfile-dialog"] button:has(svg[data-icon="x"])').first().click()
      await page.waitForSelector('[data-testid="sqlfile-dialog"]', { state: 'hidden', timeout: 5000 })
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
