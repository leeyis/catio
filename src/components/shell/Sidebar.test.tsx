import { describe, it, expect, vi } from 'vitest'
import { render, screen, fireEvent, act } from '@testing-library/react'
import { LanguageProvider } from '../../state/LanguageContext'
import { DataProvider } from '../../state/DataContext'
import { ConnRow, Sidebar, TitleBar } from './Sidebar'
import { pushTaskProgressEvent, resetDataJobsStore } from '../../state/dataJobs'
import type { Connection } from '../../services/types'

const CONN: Connection = {
  id: 'live-1.2.3.4:22-deploy',
  group: '',
  kind: 'host',
  name: 'my-server',
  sub: 'deploy@1.2.3.4:22',
  icon: 'server',
  status: 'idle',
  proto: 'ssh',
}

function wrap(ui: React.ReactNode) {
  return render(
    <LanguageProvider>
      <DataProvider>{ui}</DataProvider>
    </LanguageProvider>
  )
}

describe('Sidebar ConnRow', () => {
  it('clicking the card body calls onOpen (details path)', () => {
    const onOpen = vi.fn()
    wrap(<ConnRow conn={CONN} onOpen={onOpen} />)
    fireEvent.click(screen.getByText('my-server'))
    expect(onOpen).toHaveBeenCalledWith(CONN)
  })

  it('no longer renders the per-card detail icon button', () => {
    const onOpen = vi.fn()
    const { container } = wrap(<ConnRow conn={CONN} onOpen={onOpen} />)
    // The old detail affordance was an icon-btn with title 详情.
    expect(screen.queryByTitle('详情')).toBeNull()
    // Hovering should not surface any inner button (the row is the only clickable).
    fireEvent.mouseEnter(container.firstChild as Element)
    expect(container.querySelector('button')).toBeNull()
  })
})

describe('collapsed Sidebar connection logos', () => {
  it('removes button padding and centers the fixed-size logo tile', () => {
    const ubuntu = { ...CONN, id: 'ubuntu', name: 'Ubuntu', os: 'ubuntu' }
    wrap(<Sidebar collapsed conns={[ubuntu]} onOpen={() => {}} />)

    const button = screen.getByTitle('Ubuntu')
    expect(button).toHaveStyle({ padding: '0px', display: 'grid', placeItems: 'center' })
    expect(button.querySelector('.connection-logo')).toBeTruthy()
  })
})

describe('Sidebar footer auth state', () => {
  it('auth disabled: shows authDisabled text, no mock user, enable button calls onEnableAuth', () => {
    const onOpen = vi.fn()
    const onEnableAuth = vi.fn()
    wrap(
      <Sidebar
        onOpen={onOpen}
        authEnabled={false}
        currentUser="skyler"
        onEnableAuth={onEnableAuth}
      />
    )
    // Shows the auth-disabled label (zh locale default)
    expect(screen.getByText('未设登录密码')).toBeTruthy()
    // Enable affordance is present
    const enableBtn = screen.getByText('立即设置')
    expect(enableBtn).toBeTruthy()
    // Clicking enable calls onEnableAuth
    fireEvent.click(enableBtn)
    expect(onEnableAuth).toHaveBeenCalledTimes(1)
  })

  it('auth disabled: does NOT show the lock button', () => {
    const onOpen = vi.fn()
    wrap(
      <Sidebar
        onOpen={onOpen}
        authEnabled={false}
        currentUser="skyler"
      />
    )
    expect(screen.queryByTitle('锁定工作区')).toBeNull()
  })

  it('auth enabled: shows currentUser + lock button, no authDisabled text', () => {
    const onOpen = vi.fn()
    const onLock = vi.fn()
    wrap(
      <Sidebar
        onOpen={onOpen}
        authEnabled={true}
        currentUser="alice"
        onLock={onLock}
      />
    )
    // User name shown
    expect(screen.getByText('alice')).toBeTruthy()
    // Lock button present (zh locale title)
    const lockBtn = screen.getByTitle('锁定工作区')
    expect(lockBtn).toBeTruthy()
    fireEvent.click(lockBtn)
    expect(onLock).toHaveBeenCalledTimes(1)
    // Auth-disabled text must not appear
    expect(screen.queryByText('未设登录密码')).toBeNull()
  })
})

describe('Sidebar Vault context menu', () => {
  it('opens right-click menu on DB and Host rows with direct open, edit, favorite, and new actions', () => {
    const dbConn: Connection = {
      id: 'db-ctx-1',
      group: '',
      kind: 'db',
      name: 'prod-orders',
      sub: 'postgres · 10.0.1.10:5432',
      icon: 'database',
      engine: 'postgres',
      status: 'idle',
    }
    const onDirectOpen = vi.fn()
    const onEdit = vi.fn()
    const onNew = vi.fn()
    wrap(
      <Sidebar
        conns={[dbConn, CONN]}
        filter="db"
        onOpen={() => {}}
        onDetail={() => {}}
        onDirectConnect={onDirectOpen}
        onEditConnection={onEdit}
        onNewConnection={onNew}
      />,
    )

    fireEvent.contextMenu(screen.getByText('prod-orders'))
    const menu = screen.getByTestId('vault-context-menu')
    expect(menu).toBeTruthy()
    expect(screen.getByRole('menuitem', { name: '打开数据库' })).toBeTruthy()
    expect(screen.getByRole('menuitem', { name: '编辑连接' })).toBeTruthy()
    expect(screen.getByRole('menuitem', { name: '收藏' })).toBeTruthy()
    expect(screen.getByRole('menuitem', { name: '新建连接' })).toBeTruthy()

    fireEvent.click(screen.getByRole('menuitem', { name: '编辑连接' }))
    expect(onEdit).toHaveBeenCalledWith(dbConn)

    fireEvent.contextMenu(screen.getByText('prod-orders'))
    fireEvent.click(screen.getByRole('menuitem', { name: '打开数据库' }))
    expect(onDirectOpen).toHaveBeenCalledWith(dbConn)

    fireEvent.contextMenu(screen.getByText('prod-orders'))
    fireEvent.click(screen.getByRole('menuitem', { name: '新建连接' }))
    expect(onNew).toHaveBeenCalledWith('db')
  })
})

describe('TitleBar conditional jobs button (WU-13)', () => {
  it('stays clean when idle and surfaces #btn-jobs left of theme toggle only when jobs exist', () => {
    resetDataJobsStore()
    const { container, rerender } = wrap(
      <TitleBar theme="dawn" onToggleTheme={() => {}} onOpenSettings={() => {}} />,
    )
    expect(container.querySelector('#btn-jobs')).toBeNull()
    expect(container.querySelector('.titlebar input')).toBeNull()

    act(() => {
      pushTaskProgressEvent({
        operationId: 'op-sidebar-test-1',
        kind: 'export',
        status: 'running',
        title: 'Export orders',
        processedRows: 10,
        totalRows: 100,
      })
    })
    rerender(
      <LanguageProvider>
        <DataProvider>
          <TitleBar theme="dawn" onToggleTheme={() => {}} onOpenSettings={() => {}} />
        </DataProvider>
      </LanguageProvider>,
    )
    expect(container.querySelector('#btn-jobs')).not.toBeNull()
    expect(container.querySelector('#jobs-dot')).not.toBeNull()
    act(() => { resetDataJobsStore() })
  })
})
