import { describe, it, expect, beforeEach, vi } from 'vitest'
import {
  saveDbWorkspaceState,
  loadDbWorkspaceState,
  clearDbWorkspaceState,
  pushClosedWorkbenchTab,
  popClosedWorkbenchTab,
  MAX_DRAFT_SQL_BYTES,
  MAX_WORKSPACE_STATE_BYTES,
  type DbWorkspaceSnapshot,
  type PersistedWorkbenchTab,
} from './dbWorkspacePersistence'
import { hydrateUserStores, clearUserStores } from '../services/userStore'

describe('dbWorkspacePersistence', () => {
  beforeEach(() => {
    localStorage.clear()
    delete (window as { __CATIO_SERVER__?: boolean }).__CATIO_SERVER__
    clearUserStores()
  })

  it('persists and restores tabs, SQL draft, cursor position, sidebar width/collapse, and per-tab fullscreen state', () => {
    const snap: DbWorkspaceSnapshot = {
      profileId: 'db-1',
      activeTabId: 'sql:1',
      sidebarCollapsed: true,
      sidebarWidth: 264,
      explorerMode: 'library',
      tabs: [
        { id: 'table:public.orders', kind: 'table', schema: 'public', table: 'orders' },
        {
          id: 'sql:1',
          kind: 'sql',
          qid: 1,
          defaultSchema: 'public',
          title: 'audit.sql',
          filePath: 'daily/audit.sql',
          draftSql: 'SELECT * FROM public.orders LIMIT 20;',
          cursorOffset: 14,
          fullscreen: true,
        },
      ],
      closedTabs: [],
      updatedAt: 1700000000,
    }

    saveDbWorkspaceState(snap)
    const restored = loadDbWorkspaceState('db-1')
    expect(restored).not.toBeNull()
    expect(restored!.activeTabId).toBe('sql:1')
    expect(restored!.sidebarCollapsed).toBe(true)
    expect(restored!.sidebarWidth).toBe(264)
    expect(restored!.explorerMode).toBe('library')
    expect(restored!.tabs).toHaveLength(2)
    const sqlTab = restored!.tabs[1]
    expect(sqlTab.kind).toBe('sql')
    if (sqlTab.kind === 'sql') {
      expect(sqlTab.draftSql).toBe('SELECT * FROM public.orders LIMIT 20;')
      expect(sqlTab.cursorOffset).toBe(14)
      expect(sqlTab.fullscreen).toBe(true)
      expect(sqlTab.filePath).toBe('daily/audit.sql')
    }
  })

  it('enforces draft SQL and snapshot size limits without crashing', () => {
    const hugeSql = 'SELECT 1;\n'.repeat(Math.ceil((MAX_DRAFT_SQL_BYTES * 2) / 10))
    const tabs: PersistedWorkbenchTab[] = Array.from({ length: 12 }, (_, idx) => ({
      id: `sql:${idx + 1}`,
      kind: 'sql' as const,
      qid: idx + 1,
      draftSql: hugeSql,
      cursorOffset: 999_999,
    }))
    saveDbWorkspaceState({
      profileId: 'db-huge',
      activeTabId: 'sql:1',
      sidebarCollapsed: false,
      sidebarWidth: 216,
      explorerMode: 'objects',
      tabs,
      closedTabs: [],
      updatedAt: Date.now(),
    })

    const restored = loadDbWorkspaceState('db-huge')
    expect(restored).not.toBeNull()
    const serializedBytes = new TextEncoder().encode(JSON.stringify(restored)).length
    expect(serializedBytes).toBeLessThanOrEqual(MAX_WORKSPACE_STATE_BYTES)
    for (const tab of restored!.tabs) {
      if (tab.kind === 'sql' && tab.draftSql) {
        expect(new TextEncoder().encode(tab.draftSql).length).toBeLessThanOrEqual(MAX_DRAFT_SQL_BYTES)
      }
    }
  })

  it('never persists passwords or secrets in SQL drafts or arbitrary fields', () => {
    saveDbWorkspaceState({
      profileId: 'db-sec',
      activeTabId: 'sql:1',
      sidebarCollapsed: false,
      sidebarWidth: 216,
      explorerMode: 'objects',
      tabs: [
        {
          id: 'sql:1',
          kind: 'sql',
          qid: 1,
          draftSql: "ALTER USER app_user IDENTIFIED BY 'TopSecret999!';\nSELECT 1;",
        },
      ],
      closedTabs: [],
      updatedAt: Date.now(),
    })
    const raw = localStorage.getItem('catio-db-workspaces') ?? ''
    expect(raw).not.toContain('TopSecret999!')
  })

  it('pushes and pops recently closed tabs in LIFO order for Ctrl/Cmd+Shift+T', () => {
    const t1: PersistedWorkbenchTab = { id: 'table:public.orders', kind: 'table', schema: 'public', table: 'orders' }
    const t2: PersistedWorkbenchTab = { id: 'sql:2', kind: 'sql', qid: 2, draftSql: 'SELECT 42' }
    pushClosedWorkbenchTab('db-closed', t1)
    pushClosedWorkbenchTab('db-closed', t2)

    expect(popClosedWorkbenchTab('db-closed')).toEqual(t2)
    expect(popClosedWorkbenchTab('db-closed')).toEqual(t1)
    expect(popClosedWorkbenchTab('db-closed')).toBeNull()
  })

  it('isolates workspace snapshots per authenticated user via userStore in server mode', async () => {
    ;(window as { __CATIO_SERVER__?: boolean }).__CATIO_SERVER__ = true
    const serverBuckets: Record<string, unknown[]> = {
      alice: [],
      bob: [],
    }
    let currentUser: 'alice' | 'bob' = 'alice'
    const fetchSpy = vi.spyOn(globalThis, 'fetch').mockImplementation(async (_url, init) => {
      const body = JSON.parse(String(init?.body ?? '{}')) as { cmd: string; args?: Record<string, unknown> }
      if (body.cmd === 'store_list') {
        return new Response(JSON.stringify(serverBuckets[currentUser]), { status: 200 })
      }
      if (body.cmd === 'store_set') {
        const payload = body.args?.payload as { id: string }
        serverBuckets[currentUser] = [
          ...serverBuckets[currentUser].filter((x) => (x as { id: string }).id !== payload.id),
          payload,
        ]
        return new Response(JSON.stringify(true), { status: 200 })
      }
      return new Response(JSON.stringify(true), { status: 200 })
    })

    try {
      await hydrateUserStores(['db-workspaces'])
      saveDbWorkspaceState({
        profileId: 'shared-profile',
        activeTabId: 'sql:1',
        sidebarCollapsed: false,
        sidebarWidth: 220,
        explorerMode: 'library',
        tabs: [{ id: 'sql:1', kind: 'sql', qid: 1, draftSql: 'SELECT alice_secret_query' }],
        closedTabs: [],
        updatedAt: Date.now(),
      })
      expect(loadDbWorkspaceState('shared-profile')?.explorerMode).toBe('library')

      // Switch to Bob: Alice's workspace must NOT be visible.
      clearUserStores()
      currentUser = 'bob'
      await hydrateUserStores(['db-workspaces'])
      expect(loadDbWorkspaceState('shared-profile')).toBeNull()
    } finally {
      fetchSpy.mockRestore()
    }
  })

  it('clears a profile workspace cleanly', () => {
    saveDbWorkspaceState({
      profileId: 'db-del',
      activeTabId: null,
      sidebarCollapsed: false,
      sidebarWidth: 216,
      explorerMode: 'objects',
      tabs: [],
      closedTabs: [],
      updatedAt: Date.now(),
    })
    expect(loadDbWorkspaceState('db-del')).not.toBeNull()
    clearDbWorkspaceState('db-del')
    expect(loadDbWorkspaceState('db-del')).toBeNull()
  })
})
