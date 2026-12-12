import { describe, it, expect, vi, beforeEach } from 'vitest'
import { render, screen, waitFor } from '@testing-library/react'
import { LanguageProvider } from '../../state/LanguageContext'
import { DataProvider } from '../../state/DataContext'
import { WriteGuardProvider } from './WriteUnlockModal'
import { DatabaseWorkProvider } from '../../state/databaseDraftWork'
import i18n from '../../i18n'
import { DataTransferDialog } from './DataTransferDialog'

describe('DataTransferDialog thin forwarder (zero dual-entry invariant, WU-15)', () => {
  beforeEach(async () => {
    localStorage.clear()
    await i18n.changeLanguage('en')
  })

  it('forwards immediately to TransferPane and closes without rendering a duplicate modal when onOpenTransferPane is supplied', async () => {
    const onClose = vi.fn()
    const onOpenTransferPane = vi.fn()
    render(
      <LanguageProvider>
        <DataProvider>
          <WriteGuardProvider>
            <DatabaseWorkProvider owner={{ ownerId: 'test', workbenchId: 'wb', profileId: 'src' }}>
              <DataTransferDialog
                connections={[{ id: 'src', name: 'prod-pg', engine: 'postgres' }]}
                initialSourceConnId="src"
                initialSourceSchema="public"
                initialSourceTable="orders"
                onClose={onClose}
                onOpenTransferPane={onOpenTransferPane}
              />
            </DatabaseWorkProvider>
          </WriteGuardProvider>
        </DataProvider>
      </LanguageProvider>,
    )

    await waitFor(() => {
      expect(onOpenTransferPane).toHaveBeenCalledWith({
        sourceConnId: 'src',
        sourceSchema: 'public',
        sourceTable: 'orders',
      })
      expect(onClose).toHaveBeenCalledTimes(1)
    })
    expect(screen.queryByRole('dialog')).not.toBeInTheDocument()
  })

  it('embeds unified TransferPane rather than legacy flow if mounted without onOpenTransferPane', () => {
    render(
      <LanguageProvider>
        <DataProvider>
          <WriteGuardProvider>
            <DatabaseWorkProvider owner={{ ownerId: 'test', workbenchId: 'wb', profileId: 'src' }}>
              <DataTransferDialog
                connections={[{ id: 'src', name: 'prod-pg', engine: 'postgres' }]}
                initialSourceConnId="src"
                initialSourceSchema="public"
                initialSourceTable="orders"
                onClose={() => {}}
              />
            </DatabaseWorkProvider>
          </WriteGuardProvider>
        </DataProvider>
      </LanguageProvider>,
    )
    expect(screen.getByTestId('transfer-pane')).toBeInTheDocument()
  })
})
