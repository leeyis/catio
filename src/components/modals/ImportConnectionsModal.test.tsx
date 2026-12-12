import { render, screen, fireEvent, waitFor } from '@testing-library/react'
import { vi, describe, it, expect, beforeEach } from 'vitest'
import { LanguageProvider } from '../../state/LanguageContext'
import { DataProvider } from '../../state/DataContext'

const h = vi.hoisted(() => ({ saveDbConnection: vi.fn() }))
vi.mock('../../state/dbConnections', async (orig) => {
  const actual = await orig<typeof import('../../state/dbConnections')>()
  return { ...actual, saveDbConnection: h.saveDbConnection }
})

import { ImportConnectionsModal } from './ImportConnectionsModal'

function wrap(ui: React.ReactNode) {
  return render(
    <LanguageProvider>
      <DataProvider>{ui}</DataProvider>
    </LanguageProvider>,
  )
}

/** Drive a File through the hidden <input type=file> + FileReader path. */
function uploadFile(name: string, content: string) {
  const input = screen.getByTestId('import-file-input') as HTMLInputElement
  const file = new File([content], name, { type: 'text/plain' })
  // jsdom's FileReader.readAsText reads File contents fine.
  fireEvent.change(input, { target: { files: [file] } })
}

const DBEAVER_JSON = JSON.stringify({
  connections: {
    c1: {
      provider: 'mysql',
      name: 'prod-mysql',
      configuration: { host: 'db.example.com', port: '3306', user: 'appuser', 'database-name': 'orders' },
    },
  },
})

describe('ImportConnectionsModal', () => {
  beforeEach(() => h.saveDbConnection.mockReset())

  it('parses a DBeaver file and previews the connection', async () => {
    wrap(<ImportConnectionsModal onClose={() => {}} />)
    uploadFile('data-sources.json', DBEAVER_JSON)
    expect(await screen.findByText('prod-mysql')).toBeTruthy()
    // Draft has no password → "需要认证" badge shows.
    expect(screen.getAllByText('需要认证').length).toBeGreaterThan(0)
  })

  it('imports the selected drafts via saveDbConnection and closes', async () => {
    const onClose = vi.fn()
    const onImported = vi.fn()
    wrap(<ImportConnectionsModal onClose={onClose} onImported={onImported} />)
    uploadFile('data-sources.json', DBEAVER_JSON)
    await screen.findByText('prod-mysql')
    fireEvent.click(screen.getByText('导入 1 条'))
    await waitFor(() => expect(h.saveDbConnection).toHaveBeenCalledTimes(1))
    const saved = h.saveDbConnection.mock.calls[0][0]
    expect(saved.name).toBe('prod-mysql')
    expect(saved.dbType).toBe('mysql')
    expect(saved.host).toBe('db.example.com')
    expect(saved.needsAuth).toBe(true)
    expect(saved.id).toBeTruthy()
    expect(onImported).toHaveBeenCalledWith(1)
    expect(onClose).toHaveBeenCalled()
  })

  it('shows an error when the file has no importable connections', async () => {
    wrap(<ImportConnectionsModal onClose={() => {}} />)
    uploadFile('data-sources.json', '{"foo":1}')
    expect(await screen.findByText(/未发现可导入的连接/)).toBeTruthy()
  })

  it('shows a parse error on malformed content', async () => {
    wrap(<ImportConnectionsModal onClose={() => {}} />)
    uploadFile('data-sources.json', 'not json at all')
    expect(await screen.findByText(/无法解析该文件/)).toBeTruthy()
  })

  it('renders all 6 supported client tools and decrypts encrypted backup with selective checkbox preview', async () => {
    const { exportEncryptedBackup } = await import('../../services/connectionImport')
    wrap(<ImportConnectionsModal onClose={() => {}} />)
    for (const label of ['DBeaver', 'Navicat', 'DataGrip', 'Another Redis Desktop Manager', 'RDM', 'SQLark']) {
      expect(screen.getByText(label)).toBeTruthy()
    }

    const encrypted = await exportEncryptedBackup(
      [
        { id: 'p1', name: 'backup-pg', dbType: 'postgres', engineId: 'postgres', host: 'pg.local', port: 5432, user: 'app' },
        { id: 'p2', name: 'backup-redis', dbType: 'redis', engineId: 'redis', host: 'redis.local', port: 6379, user: '' },
      ],
      'secret-pass-42',
    )
    const backupInput = screen.getByTestId('import-backup-file-input') as HTMLInputElement
    fireEvent.change(backupInput, { target: { files: [new File([encrypted], 'my.catio-backup', { type: 'application/json' })] } })

    const passInput = await screen.findByTestId('backup-passphrase-input')
    // Wrong passphrase shows explicit error
    fireEvent.change(passInput, { target: { value: 'wrong-pass' } })
    fireEvent.click(screen.getByTestId('backup-decrypt-btn'))
    expect(await screen.findByText(/口令错误|无法解密/)).toBeTruthy()

    // Correct passphrase previews both items and allows unchecking one before import
    fireEvent.change(passInput, { target: { value: 'secret-pass-42' } })
    fireEvent.click(screen.getByTestId('backup-decrypt-btn'))
    expect(await screen.findByText('backup-pg')).toBeTruthy()
    expect(screen.getByText('backup-redis')).toBeTruthy()

    // Uncheck backup-redis so only backup-pg is imported
    fireEvent.click(screen.getByText('backup-redis'))
    fireEvent.click(screen.getByText('导入 1 条'))
    await waitFor(() => expect(h.saveDbConnection).toHaveBeenCalledTimes(1))
    expect(h.saveDbConnection.mock.calls[0][0].name).toBe('backup-pg')
    expect(h.saveDbConnection.mock.calls[0][0].needsAuth).toBe(true)
  })
})
