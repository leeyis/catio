import { useCallback, useEffect, useMemo, useState } from 'react'
import { useTranslation } from 'react-i18next'
import { Icon } from '../Icon'
import { isServer } from '../../services/transport'
import { isTauri } from '../../services/ssh'
import {
  sqlLibList,
  sqlLibSaveFile,
  sqlLibDeleteFile,
  sqlLibSaveFolder,
  sqlLibSearchContent,
  sqlLibWatchDir,
  dbErrMsg,
  type SqlLibraryFile,
  type SqlLibraryFolder,
  type SqlLibrarySearchHit,
} from '../../services/db'
import { subscribeDbSqlFileChanged } from '../../services/dbEvents'

export interface SqlLibraryTreeProps {
  connId?: string
  connName?: string
  defaultSchema?: string
  onOpenFile: (file: SqlLibraryFile) => void
  onFilesLoaded?: (files: SqlLibraryFile[]) => void
}

const DEMO_FILES: SqlLibraryFile[] = [
  {
    path: 'daily/order-audit.sql',
    name: 'order-audit.sql',
    folder: 'daily',
    snippet: 'SELECT id, customer_id, amount FROM public.orders ORDER BY id DESC LIMIT 50;',
    content: 'SELECT id, customer_id, amount\nFROM public.orders\nORDER BY id DESC\nLIMIT 50;',
    sizeBytes: 74,
    updatedAt: 1700000000000,
    connectionName: 'prod-orders-pg',
    schema: 'public',
  },
  {
    path: 'daily/refund-summary.sql',
    name: 'refund-summary.sql',
    folder: 'daily',
    snippet: 'SELECT region, COUNT(*) AS cnt FROM public.orders GROUP BY region;',
    content: 'SELECT region, COUNT(*) AS cnt\nFROM public.orders\nGROUP BY region;',
    sizeBytes: 68,
    updatedAt: 1700000000000,
    connectionName: 'prod-orders-pg',
    schema: 'public',
  },
]

export function SqlLibraryTree({
  connId,
  connName,
  defaultSchema,
  onOpenFile,
  onFilesLoaded,
}: SqlLibraryTreeProps) {
  const { t } = useTranslation()
  const liveBackend = isTauri() || isServer()
  const [files, setFiles] = useState<SqlLibraryFile[]>(() => (liveBackend ? [] : DEMO_FILES))
  const [folders, setFolders] = useState<SqlLibraryFolder[]>([])
  const [search, setSearch] = useState('')
  const [searchHits, setSearchHits] = useState<SqlLibrarySearchHit[] | null>(null)
  const [loading, setLoading] = useState(false)
  const [error, setError] = useState<string | null>(null)
  const [creating, setCreating] = useState<'file' | 'folder' | null>(null)
  const [newPath, setNewPath] = useState('')
  const [expandedFolders, setExpandedFolders] = useState<Record<string, boolean>>({})

  const refresh = useCallback(async () => {
    if (!liveBackend) {
      onFilesLoaded?.(files)
      return
    }
    setLoading(true)
    setError(null)
    try {
      const res = await sqlLibList()
      setFiles(res.files)
      setFolders(res.folders)
      onFilesLoaded?.(res.files)
    } catch (e) {
      setError(dbErrMsg(e))
    } finally {
      setLoading(false)
    }
  }, [liveBackend, onFilesLoaded])

  useEffect(() => {
    void refresh()
    if (!liveBackend) return
    let unsub: (() => void) | undefined
    let disposed = false
    void sqlLibWatchDir().catch(() => {})
    void subscribeDbSqlFileChanged(() => {
      if (!disposed) void refresh()
    }).then(fn => {
      if (disposed) fn()
      else unsub = fn
    })
    return () => {
      disposed = true
      unsub?.()
      void sqlLibWatchDir({ stop: true }).catch(() => {})
    }
  }, [liveBackend, refresh])

  useEffect(() => {
    const q = search.trim()
    if (!q) {
      setSearchHits(null)
      return
    }
    let cancelled = false
    if (!liveBackend) {
      const lower = q.toLowerCase()
      const localHits: SqlLibrarySearchHit[] = files
        .filter(
          f =>
            f.name.toLowerCase().includes(lower) ||
            f.path.toLowerCase().includes(lower) ||
            (f.content ?? f.snippet).toLowerCase().includes(lower),
        )
        .map(f => ({
          path: f.path,
          name: f.name,
          folder: f.folder,
          line: 1,
          snippet: f.snippet,
          connectionName: f.connectionName,
          schema: f.schema,
        }))
      setSearchHits(localHits)
      return
    }
    const timer = setTimeout(() => {
      void sqlLibSearchContent(q, 100)
        .then(hits => {
          if (!cancelled) setSearchHits(hits)
        })
        .catch(e => {
          if (!cancelled) setError(dbErrMsg(e))
        })
    }, 150)
    return () => {
      cancelled = true
      clearTimeout(timer)
    }
  }, [search, liveBackend, files])

  const grouped = useMemo(() => {
    const map = new Map<string, SqlLibraryFile[]>()
    for (const folder of folders) {
      map.set(folder.path, [])
    }
    for (const f of files) {
      const key = f.folder || ''
      const arr = map.get(key) ?? []
      arr.push(f)
      map.set(key, arr)
    }
    return Array.from(map.entries()).sort(([a], [b]) => a.localeCompare(b))
  }, [files, folders])

  async function submitCreate() {
    const trimmed = newPath.trim()
    if (!trimmed) return
    setError(null)
    try {
      if (creating === 'folder') {
        if (liveBackend) {
          await sqlLibSaveFolder(trimmed)
          await refresh()
        } else {
          setFolders(prev => [...prev, { path: trimmed, name: trimmed.split('/').pop() || trimmed, fileCount: 0 }])
        }
      } else if (creating === 'file') {
        const filePath = trimmed.toLowerCase().endsWith('.sql') ? trimmed : `${trimmed}.sql`
        const initialContent = `-- ${filePath}\nSELECT 1;\n`
        if (liveBackend) {
          const saved = await sqlLibSaveFile({
            path: filePath,
            content: initialContent,
            connectionId: connId,
            connectionName: connName,
            schema: defaultSchema,
          })
          await refresh()
          onOpenFile(saved)
        } else {
          const parts = filePath.split('/')
          const name = parts.pop() || filePath
          const folder = parts.join('/')
          const localFile: SqlLibraryFile = {
            path: filePath,
            name,
            folder,
            snippet: 'SELECT 1;',
            content: initialContent,
            sizeBytes: initialContent.length,
            updatedAt: Date.now(),
            connectionId: connId,
            connectionName: connName,
            schema: defaultSchema,
          }
          setFiles(prev => {
            const next = [...prev.filter(x => x.path !== filePath), localFile]
            onFilesLoaded?.(next)
            return next
          })
          onOpenFile(localFile)
        }
      }
      setCreating(null)
      setNewPath('')
    } catch (e) {
      setError(dbErrMsg(e))
    }
  }

  async function handleDelete(e: React.MouseEvent, file: SqlLibraryFile) {
    e.stopPropagation()
    setError(null)
    try {
      if (liveBackend) {
        await sqlLibDeleteFile(file.path)
        await refresh()
      } else {
        setFiles(prev => {
          const next = prev.filter(x => x.path !== file.path)
          onFilesLoaded?.(next)
          return next
        })
      }
    } catch (err) {
      setError(dbErrMsg(err))
    }
  }

  function openByPath(hit: SqlLibrarySearchHit) {
    const existing = files.find(f => f.path === hit.path)
    if (existing) {
      onOpenFile(existing)
      return
    }
    onOpenFile({
      path: hit.path,
      name: hit.name,
      folder: hit.folder,
      snippet: hit.snippet,
      content: hit.snippet,
      sizeBytes: hit.snippet.length,
      updatedAt: Date.now(),
      connectionName: hit.connectionName,
      schema: hit.schema,
    })
  }

  return (
    <div data-testid="sql-library-panel" className="col grow" style={{ minHeight: 0 }}>
      {/* Search + New SQL file / folder */}
      <div className="row gap6" style={{ margin: '0 10px 8px', alignItems: 'center' }}>
        <div
          className="row gap6"
          style={{
            flex: 1,
            minWidth: 0,
            height: 30,
            padding: '0 9px',
            background: 'var(--surface-sunken)',
            border: '1px solid var(--border-hairline)',
            borderRadius: 9,
          }}
        >
          <Icon name="search" size={13} style={{ color: 'var(--text-faint)', flex: 'none' }} />
          <input
            data-testid="sql-lib-search"
            value={search}
            onChange={e => setSearch(e.target.value)}
            placeholder={t('sqlLib.searchPlaceholder')}
            style={{
              flex: 1,
              minWidth: 0,
              border: 'none',
              outline: 'none',
              background: 'transparent',
              fontSize: 12,
              color: 'var(--text-primary)',
            }}
          />
          {search && (
            <button
              type="button"
              className="icon-btn bare"
              style={{ width: 18, height: 18 }}
              onClick={() => setSearch('')}
              aria-label={t('shell.close')}
            >
              <Icon name="x" size={11} />
            </button>
          )}
        </div>
        <button
          type="button"
          className="icon-btn bare"
          data-testid="sql-lib-new-file"
          style={{ width: 28, height: 28, flex: 'none' }}
          title={t('sqlLib.newFile')}
          aria-label={t('sqlLib.newFile')}
          onClick={() => {
            setCreating(c => (c === 'file' ? null : 'file'))
            setNewPath('')
          }}
        >
          <Icon name="plus" size={14} />
        </button>
        <button
          type="button"
          className="icon-btn bare"
          data-testid="sql-lib-new-folder"
          style={{ width: 28, height: 28, flex: 'none' }}
          title={t('sqlLib.newFolder')}
          aria-label={t('sqlLib.newFolder')}
          onClick={() => {
            setCreating(c => (c === 'folder' ? null : 'folder'))
            setNewPath('')
          }}
        >
          <Icon name="folder-plus" size={13} />
        </button>
      </div>

      {creating && (
        <div
          data-testid="sql-lib-create-form"
          className="row gap6"
          style={{ margin: '0 10px 8px', alignItems: 'center' }}
        >
          <input
            autoFocus
            data-testid="sql-lib-create-input"
            value={newPath}
            onChange={e => setNewPath(e.target.value)}
            onKeyDown={e => {
              if (e.key === 'Enter') void submitCreate()
              if (e.key === 'Escape') setCreating(null)
            }}
            placeholder={
              creating === 'folder' ? t('sqlLib.folderPlaceholder') : t('sqlLib.filePlaceholder')
            }
            style={{
              flex: 1,
              minWidth: 0,
              height: 28,
              padding: '0 8px',
              borderRadius: 7,
              border: '1px solid var(--accent-primary)',
              background: 'var(--surface-card)',
              color: 'var(--text-primary)',
              fontSize: 11.5,
              outline: 'none',
            }}
          />
          <button
            type="button"
            data-testid="sql-lib-create-submit"
            className="btn btn-primary sm"
            style={{ height: 28, padding: '0 8px', fontSize: 11 }}
            onClick={() => void submitCreate()}
          >
            <Icon name="check" size={12} />
          </button>
        </div>
      )}

      {error && (
        <div
          role="alert"
          style={{
            margin: '0 10px 8px',
            padding: '6px 8px',
            borderRadius: 7,
            background: 'var(--danger-soft)',
            color: 'var(--danger-fg)',
            fontSize: 11,
          }}
        >
          {error}
        </div>
      )}

      <div className="grow scrollon" style={{ overflowY: 'auto', padding: '0 6px 10px' }}>
        {searchHits !== null ? (
          searchHits.length === 0 ? (
            <div
              style={{
                padding: '24px 10px',
                textAlign: 'center',
                fontSize: 11.5,
                color: 'var(--text-faint)',
              }}
            >
              {t('sqlLib.noSearchHits')}
            </div>
          ) : (
            <div className="col" style={{ gap: 2 }}>
              {searchHits.map(hit => {
                const bindLabel = [hit.connectionName, hit.schema].filter(Boolean).join(' · ')
                return (
                  <button
                    key={`${hit.path}:${hit.line}`}
                    type="button"
                    data-testid={`sql-lib-hit:${hit.path}`}
                    className="col treeleaf"
                    onClick={() => openByPath(hit)}
                    style={{
                      width: '100%',
                      textAlign: 'left',
                      padding: '6px 8px',
                      borderRadius: 8,
                      gap: 2,
                      color: 'var(--text-primary)',
                    }}
                  >
                    <div className="row gap6" style={{ width: '100%', minWidth: 0 }}>
                      <Icon name="file-code" size={12} style={{ color: 'var(--text-tertiary)', flex: 'none' }} />
                      <span className="mono ell" style={{ fontSize: 11.5, fontWeight: 500 }}>
                        {hit.name}
                      </span>
                      <span className="mono" style={{ marginLeft: 'auto', fontSize: 10, color: 'var(--text-faint)' }}>
                        L{hit.line}
                      </span>
                    </div>
                    <span className="mono ell" style={{ fontSize: 10.5, color: 'var(--text-tertiary)', width: '100%' }}>
                      {hit.snippet}
                    </span>
                    {bindLabel && (
                      <span className="mono ell" style={{ fontSize: 10, color: 'var(--text-faint)', width: '100%' }}>
                        {bindLabel}
                      </span>
                    )}
                  </button>
                )
              })}
            </div>
          )
        ) : loading && files.length === 0 ? (
          <div style={{ padding: '20px 10px', textAlign: 'center', fontSize: 11.5, color: 'var(--text-faint)' }}>
            {t('workbench.metadataLoading')}
          </div>
        ) : grouped.length === 0 ? (
          <div
            className="col"
            style={{
              alignItems: 'center',
              justifyContent: 'center',
              gap: 6,
              padding: '28px 12px',
              color: 'var(--text-faint)',
              textAlign: 'center',
            }}
          >
            <Icon name="file-code" size={20} />
            <span style={{ fontSize: 11.5 }}>{t('sqlLib.empty')}</span>
          </div>
        ) : (
          grouped.map(([folderPath, items]) => {
            const isRoot = folderPath === ''
            const open = expandedFolders[folderPath] !== false
            return (
              <div key={folderPath || '__root__'} style={{ marginBottom: 4 }}>
                {!isRoot && (
                  <button
                    type="button"
                    className="row gap6 treeleaf"
                    onClick={() => setExpandedFolders(prev => ({ ...prev, [folderPath]: !open }))}
                    style={{
                      width: '100%',
                      padding: '5px 8px',
                      borderRadius: 7,
                      color: 'var(--text-tertiary)',
                      fontSize: 11.5,
                      fontWeight: 600,
                    }}
                  >
                    <Icon
                      name="chevron-right"
                      size={11}
                      style={{
                        transform: open ? 'rotate(90deg)' : 'none',
                        transition: 'transform .15s',
                        flex: 'none',
                      }}
                    />
                    <Icon name={open ? 'folder-open' : 'folder'} size={12} style={{ flex: 'none' }} />
                    <span className="ell">{folderPath}</span>
                    <span className="mono" style={{ marginLeft: 'auto', fontSize: 10, color: 'var(--text-faint)' }}>
                      {items.length}
                    </span>
                  </button>
                )}
                {open &&
                  items.map(file => {
                    const bindLabel = [file.connectionName, file.schema].filter(Boolean).join(' · ')
                    return (
                      <div
                        key={file.path}
                        className="row treerow treeleaf"
                        data-testid={`sql-lib-file:${file.path}`}
                        onClick={() => onOpenFile(file)}
                        style={{
                          padding: isRoot ? '6px 8px' : '6px 8px 6px 22px',
                          borderRadius: 8,
                          cursor: 'pointer',
                          alignItems: 'center',
                          gap: 6,
                        }}
                      >
                        <Icon name="file-code" size={13} style={{ color: 'var(--text-tertiary)', flex: 'none' }} />
                        <div className="col" style={{ flex: 1, minWidth: 0, gap: 2 }}>
                          <span className="mono ell" style={{ fontSize: 11.5, color: 'var(--text-primary)' }}>
                            {file.name}
                          </span>
                          <span
                            className="mono ell"
                            data-testid={`sql-lib-bind:${file.path}`}
                            style={{ fontSize: 10, color: 'var(--text-faint)' }}
                          >
                            {bindLabel || file.snippet || t('sqlLib.unbound')}
                          </span>
                        </div>
                        <button
                          type="button"
                          className="icon-btn bare treerow-actions"
                          style={{ width: 20, height: 20, color: 'var(--text-tertiary)', flex: 'none' }}
                          title={t('sqlLib.deleteFile')}
                          aria-label={t('sqlLib.deleteFile')}
                          onClick={e => void handleDelete(e, file)}
                        >
                          <Icon name="trash-2" size={12} />
                        </button>
                      </div>
                    )
                  })}
              </div>
            )
          })
        )}
      </div>
    </div>
  )
}
