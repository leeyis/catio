import { render, screen, fireEvent, waitFor } from '@testing-library/react'
import { vi, describe, it, expect, beforeEach } from 'vitest'
import { LanguageProvider } from '../../state/LanguageContext'
import { DataProvider } from '../../state/DataContext'
import type { ConnectionProfile } from '../../state/connections'

// ---- mock the db service so the test-connection path is driven without Tauri ----
const h = vi.hoisted(() => ({
  testConnection: vi.fn(),
  testTransport: vi.fn(),
  dbConnect: vi.fn(),
  saveProfile: vi.fn(),
  loadProfiles: vi.fn((): ConnectionProfile[] => []),
  saveDbConnection: vi.fn(),
  sshTest: vi.fn(),
  dialogOpen: vi.fn(),
}))
vi.mock('@tauri-apps/plugin-dialog', () => ({
  open: h.dialogOpen,
}))
vi.mock('../../services/db', async (importOriginal) => {
  const mod = await importOriginal<typeof import('../../services/db')>()
  return { ...mod, testConnection: h.testConnection, testTransport: h.testTransport, dbConnect: h.dbConnect }
})
vi.mock('../../state/connections', () => ({ saveProfile: h.saveProfile, loadProfiles: h.loadProfiles }))
vi.mock('../../state/dbConnections', async (importOriginal) => {
  const actual = await importOriginal<typeof import('../../state/dbConnections')>()
  return { ...actual, saveDbConnection: h.saveDbConnection, generateProfileId: () => 'db-generated-id' }
})
vi.mock('../../services/ssh', async (orig) => {
  const actual = await orig<typeof import('../../services/ssh')>()
  return { ...actual, sshTest: h.sshTest }
})

import { NewConnectionModal } from './NewConnectionModal'

const PROFILE: ConnectionProfile = {
  id: 'live-1.2.3.4:22-deploy',
  name: 'my-server',
  host: '1.2.3.4',
  port: 2222,
  user: 'deploy',
  auth: { method: 'password' },
}

const PROFILE_WITH_JUMP: ConnectionProfile = {
  id: 'live-1.2.3.4:22-deploy',
  name: 'my-server',
  host: '1.2.3.4',
  port: 2222,
  user: 'deploy',
  auth: { method: 'password' },
  jump: {
    host: 'bastion.example.com',
    port: 22,
    user: 'ec2-user',
    auth: { method: 'password' },
  },
}

function wrap(ui: React.ReactNode) {
  return render(
    <LanguageProvider>
      <DataProvider>{ui}</DataProvider>
    </LanguageProvider>
  )
}

describe('NewConnectionModal', () => {
  beforeEach(() => {
    h.testConnection.mockReset()
    h.dbConnect.mockReset()
  })

  it('defaults to the DB kind and does not prefill mock values', () => {
    const { container } = wrap(<NewConnectionModal onClose={() => {}} />)
    // The DB engine picker (PostgreSQL) is shown → DB kind is active.
    expect(screen.getByText('PostgreSQL')).toBeTruthy()
    // No leftover mock prefill from the reference design.
    expect(container.textContent ?? '').not.toContain('prod-orders')
    const inputs = Array.from(container.querySelectorAll('input')) as HTMLInputElement[]
    expect(inputs.some(i => i.value === 'prod-orders')).toBe(false)
    expect(inputs.some(i => i.value === '10.0.4.2')).toBe(false)
    expect(inputs.some(i => i.value === 'app_ro')).toBe(false)
  })

  it('opens on the host tab when initialKind="host"', () => {
    wrap(<NewConnectionModal onClose={() => {}} initialKind="host" />)
    // Host kind shows the protocol segmented control (SSH) instead of the DB engine picker.
    expect(screen.getByText('SSH')).toBeTruthy()
    expect(screen.queryByText('PostgreSQL')).toBeNull()
    expect(screen.queryByRole('note')).toBeNull()
  })

  it('explains disabled credential storage and opens Security settings', () => {
    const onOpenSecuritySettings = vi.fn()
    wrap(
      <NewConnectionModal
        onClose={() => {}}
        initialKind="host"
        credentialStorageEnabled={false}
        onOpenSecuritySettings={onOpenSecuritySettings}
      />,
    )

    expect(screen.getByRole('note').textContent).toMatch(/当前不会保存此凭据|This credential will not be saved/)
    fireEvent.click(screen.getByRole('button', { name: /前往安全设置|Open Security Settings/ }))
    expect(onOpenSecuritySettings).toHaveBeenCalledTimes(1)
  })

  it('keeps the credential draft while temporarily hidden', () => {
    const modal = (hidden: boolean) => (
      <LanguageProvider>
        <DataProvider><NewConnectionModal onClose={() => {}} hidden={hidden} /></DataProvider>
      </LanguageProvider>
    )
    const { container, rerender } = render(modal(false))
    const secret = container.querySelector<HTMLInputElement>('input[type="password"]')!
    fireEvent.change(secret, { target: { value: 'draft-secret' } })

    rerender(modal(true))
    expect((container.firstElementChild as HTMLElement).style.display).toBe('none')
    rerender(modal(false))
    expect(container.querySelector<HTMLInputElement>('input[type="password"]')!.value).toBe('draft-secret')
  })

  it('port field rejects non-digit input', () => {
    const { container } = wrap(<NewConnectionModal onClose={() => {}} />)
    const inputs = Array.from(container.querySelectorAll('input')) as HTMLInputElement[]
    const port = inputs.find(i => i.value === '5432')!
    expect(port).toBeTruthy()
    fireEvent.change(port, { target: { value: '12ab34' } })
    expect(port.value).toBe('1234')
  })

  it('invokes testConnection and shows the real version + latency on success', async () => {
    h.testConnection.mockResolvedValue({ version: 'PostgreSQL 16.2 on x86_64', latencyMs: 7 })
    const { container } = wrap(<NewConnectionModal onClose={() => {}} />)
    // Fill required-ish fields.
    const inputs = Array.from(container.querySelectorAll('input')) as HTMLInputElement[]
    const host = inputs.find(i => i.getAttribute('placeholder') === '127.0.0.1')!
    fireEvent.change(host, { target: { value: '127.0.0.1' } })
    // Click 测试连接 (test connection)
    fireEvent.click(screen.getByText('测试连接'))
    expect(h.testConnection).toHaveBeenCalledTimes(1)
    await waitFor(() => {
      expect(screen.getByText(/PostgreSQL 16.2/)).toBeTruthy()
      expect(screen.getByText(/7ms/)).toBeTruthy()
    })
  })

  it('shows the failure label when testConnection rejects', async () => {
    h.testConnection.mockRejectedValue(new Error('connection refused'))
    wrap(<NewConnectionModal onClose={() => {}} />)
    fireEvent.click(screen.getByText('测试连接'))
    await waitFor(() => {
      expect(screen.getByText('测试失败')).toBeTruthy()
      expect(screen.getByText('connection refused')).toBeTruthy()
    })
  })
})

describe('NewConnectionModal — multi-engine catalog', () => {
  beforeEach(() => { h.testConnection.mockReset() })

  it('lists protocol-family variants and JDBC engines in the dropdown', () => {
    wrap(<NewConnectionModal onClose={() => {}} />)
    // open the engine dropdown (trigger shows the current engine, PostgreSQL)
    fireEvent.click(screen.getByText('PostgreSQL'))
    // native protocol-family variants are now selectable…
    expect(screen.getByText('CockroachDB')).toBeTruthy()
    expect(screen.getByText('MariaDB')).toBeTruthy()
    expect(screen.getByText('TiDB')).toBeTruthy()
    expect(screen.getByText('KingbaseES')).toBeTruthy()
    // …and JDBC-sidecar engines too
    expect(screen.getByText('Oracle')).toBeTruthy()
    expect(screen.getByText('IBM Db2')).toBeTruthy()
    expect(screen.getByText('Snowflake')).toBeTruthy()
    // group headers render (i18n)
    expect(screen.getByText('国产数据库')).toBeTruthy()
    expect(screen.getByText('JDBC（需驱动 JAR）')).toBeTruthy()
  })

  it('filters the engine catalog by name and selects the result', () => {
    const { container } = wrap(<NewConnectionModal onClose={() => {}} />)
    fireEvent.click(screen.getByText('PostgreSQL'))

    fireEvent.change(screen.getByRole('searchbox'), { target: { value: 'mysql' } })

    expect(screen.getByText('MySQL')).toBeTruthy()
    expect(screen.queryByText('Oracle')).toBeNull()
    fireEvent.click(screen.getByText('MySQL'))
    expect(screen.queryByRole('searchbox')).toBeNull()
    expect(Array.from(container.querySelectorAll('input')).some(input => input.value === '3306')).toBe(true)
  })

  it('threads the selected variant driverProfile through testConnection', async () => {
    h.testConnection.mockResolvedValue({ version: 'CockroachDB CCL v23', latencyMs: 5 })
    const { container } = wrap(<NewConnectionModal onClose={() => {}} />)
    fireEvent.click(screen.getByText('PostgreSQL'))
    fireEvent.click(screen.getByText('CockroachDB'))
    // port should snap to the engine default (26257)
    const inputs = Array.from(container.querySelectorAll('input')) as HTMLInputElement[]
    expect(inputs.some(i => i.value === '26257')).toBe(true)
    const host = inputs.find(i => i.getAttribute('placeholder') === '127.0.0.1')!
    fireEvent.change(host, { target: { value: '127.0.0.1' } })
    fireEvent.click(screen.getByText('测试连接'))
    await waitFor(() => expect(h.testConnection).toHaveBeenCalledTimes(1))
    expect(h.testConnection.mock.calls[0][0]).toMatchObject({
      dbType: 'postgres', driverProfile: 'cockroachdb',
    })
  })

  it('threads SSL/TLS options (ssl + caCertPath + sslRejectUnauthorized) through testConnection', async () => {
    h.testConnection.mockResolvedValue({ version: 'PostgreSQL 16.2', latencyMs: 6 })
    const { container } = wrap(<NewConnectionModal onClose={() => {}} />)
    const inputs = () => Array.from(container.querySelectorAll('input')) as HTMLInputElement[]
    const host = inputs().find(i => i.getAttribute('placeholder') === '127.0.0.1')!
    fireEvent.change(host, { target: { value: '127.0.0.1' } })
    // Switch to SSL / TLS sub-tab and enable SSL
    fireEvent.click(screen.getByRole('tab', { name: /SSL \/ TLS/ }))
    fireEvent.click(screen.getByLabelText('启用 SSL/TLS'))
    // fill CA cert path (revealed only after SSL is on)
    const ca = inputs().find(i => i.getAttribute('placeholder') === '/path/to/ca.pem')!
    fireEvent.change(ca, { target: { value: '/etc/ssl/ca.pem' } })
    // opt out of verification
    fireEvent.click(screen.getByLabelText('不校验服务器证书'))
    fireEvent.click(screen.getByText('测试连接'))
    await waitFor(() => expect(h.testConnection).toHaveBeenCalledTimes(1))
    expect(h.testConnection.mock.calls[0][0]).toMatchObject({
      ssl: true,
      caCertPath: '/etc/ssl/ca.pem',
      sslRejectUnauthorized: false,
    })
  })

  it('omits SSL fields entirely when SSL is left off', async () => {
    h.testConnection.mockResolvedValue({ version: 'PostgreSQL 16.2', latencyMs: 6 })
    const { container } = wrap(<NewConnectionModal onClose={() => {}} />)
    const host = (Array.from(container.querySelectorAll('input')) as HTMLInputElement[])
      .find(i => i.getAttribute('placeholder') === '127.0.0.1')!
    fireEvent.change(host, { target: { value: '127.0.0.1' } })
    fireEvent.click(screen.getByText('测试连接'))
    await waitFor(() => expect(h.testConnection).toHaveBeenCalledTimes(1))
    const args = h.testConnection.mock.calls[0][0]
    expect('ssl' in args).toBe(false)
    expect('caCertPath' in args).toBe(false)
    expect('sslRejectUnauthorized' in args).toBe(false)
  })

  it('shows the JDBC driver row with a download button for a downloadable engine', async () => {
    wrap(<NewConnectionModal onClose={() => {}} />)
    fireEvent.click(screen.getByText('PostgreSQL'))
    fireEvent.click(screen.getByText('Oracle'))
    // Oracle has a Maven download → driver row offers "下载驱动".
    await waitFor(() => expect(screen.getByText('下载驱动')).toBeTruthy())
    expect(screen.getByText('JDBC 驱动未安装')).toBeTruthy()
  })

  it('shows a download button for 达梦 (now on Maven Central)', async () => {
    wrap(<NewConnectionModal onClose={() => {}} />)
    fireEvent.click(screen.getByText('PostgreSQL'))
    fireEvent.click(screen.getByText('达梦 DM'))
    // 达梦驱动已在 Maven Central → 显示下载按钮。
    await waitFor(() => expect(screen.getByText('下载驱动')).toBeTruthy())
  })

  it('shows a manual hint (no download button) for a proprietary engine', async () => {
    wrap(<NewConnectionModal onClose={() => {}} />)
    fireEvent.click(screen.getByText('PostgreSQL'))
    fireEvent.click(screen.getByText('Cassandra'))
    // Cassandra 无自包含 Maven jar → 手动提示，无下载按钮。
    await waitFor(() => expect(screen.getByText('需手动提供驱动 JAR')).toBeTruthy())
    expect(screen.queryByText('下载驱动')).toBeNull()
  })

  it('shows a download button for IoTDB, YashanDB, XuguDB, and GBase 8s synced with JDBC_DOWNLOADABLE', async () => {
    for (const label of ['Apache IoTDB', 'YashanDB', 'XuguDB', 'GBase 8s']) {
      const view = wrap(<NewConnectionModal onClose={() => {}} />)
      fireEvent.click(screen.getByText('PostgreSQL'))
      fireEvent.click(screen.getByText(label))
      await waitFor(() => expect(screen.getByText('下载驱动')).toBeTruthy())
      view.unmount()
    }
  })

  it('threads a JDBC engine as dbType=jdbc + its driverProfile', async () => {
    h.testConnection.mockResolvedValue({ version: 'Oracle 21c', latencyMs: 9 })
    const { container } = wrap(<NewConnectionModal onClose={() => {}} />)
    fireEvent.click(screen.getByText('PostgreSQL'))
    fireEvent.click(screen.getByText('Oracle'))
    const inputs = Array.from(container.querySelectorAll('input')) as HTMLInputElement[]
    const host = inputs.find(i => i.getAttribute('placeholder') === '127.0.0.1')!
    fireEvent.change(host, { target: { value: '127.0.0.1' } })
    fireEvent.click(screen.getByText('测试连接'))
    await waitFor(() => expect(h.testConnection).toHaveBeenCalledTimes(1))
    expect(h.testConnection.mock.calls[0][0]).toMatchObject({
      dbType: 'jdbc', driverProfile: 'oracle',
    })
  })
})

describe('NewConnectionModal — create mode', () => {
  beforeEach(() => {
    h.saveProfile.mockClear()
    h.saveDbConnection.mockReset()
    h.dbConnect.mockReset()
    h.sshTest.mockReset()
  })

  it('starts with EMPTY defaults (no prototype sample values)', () => {
    wrap(<NewConnectionModal onClose={() => {}} onConnect={() => {}} />)
    // host/SSH tab so the host fields are visible
    fireEvent.click(screen.getByText('主机 / 终端'))
    const name = screen.getByText('名称').parentElement!.querySelector('input') as HTMLInputElement
    const host = screen.getByText('主机').parentElement!.querySelector('input') as HTMLInputElement
    expect(name.value).toBe('')
    expect(host.value).toBe('')
    const user = screen.getByText('用户名').parentElement!.querySelector('input') as HTMLInputElement
    expect(user.value).toBe('')
    // No prototype sample values anywhere.
    expect(screen.queryByDisplayValue('prod-web-01')).toBeNull()
    expect(screen.queryByDisplayValue('10.0.1.21')).toBeNull()
    expect(screen.queryByDisplayValue('deploy')).toBeNull()
    expect(screen.queryByDisplayValue('catio')).toBeNull()
    // Port resets to the sensible SSH default on the host tab.
    const port = screen.getByText('端口').parentElement!.querySelector('input') as HTMLInputElement
    expect(port.value).toBe('22')
  })

  it('Test button calls sshTest and renders the real result', async () => {
    h.sshTest.mockResolvedValue({ ok: true, latencyMs: 17 })
    wrap(<NewConnectionModal onClose={() => {}} onConnect={() => {}} />)
    fireEvent.click(screen.getByText('主机 / 终端'))
    const host = screen.getByText('主机').parentElement!.querySelector('input') as HTMLInputElement
    const user = screen.getByText('用户名').parentElement!.querySelector('input') as HTMLInputElement
    fireEvent.input(host, { target: { value: '1.2.3.4' } })
    fireEvent.input(user, { target: { value: 'root' } })
    fireEvent.click(screen.getByText('测试连接'))
    expect(h.sshTest).toHaveBeenCalledTimes(1)
    expect(h.sshTest.mock.calls[0][0]).toMatchObject({ host: '1.2.3.4', user: 'root' })
    await waitFor(() => expect(screen.getByText(/测试通过 · 17ms/)).toBeTruthy())
  })

  it('ProxyJump toggle is OFF by default and reveals jump fields when ON', () => {
    wrap(<NewConnectionModal onClose={() => {}} onConnect={() => {}} />)
    fireEvent.click(screen.getByText('主机 / 终端'))
    // Jump fields not shown initially
    expect(screen.queryByText('跳板主机')).toBeNull()
    // Toggle ProxyJump ON
    const toggleBtn = screen.getByRole('switch')
    fireEvent.click(toggleBtn)
    // Jump fields should now be visible
    expect(screen.getByText('跳板主机')).toBeTruthy()
    expect(screen.getByText('跳板用户')).toBeTruthy()
    expect(screen.getByText('跳板密码/口令')).toBeTruthy()
  })

  it('Save&Connect includes jump in args (with secret) and saves profile WITHOUT jump secret', () => {
    const onConnect = vi.fn()
    wrap(<NewConnectionModal onClose={() => {}} onConnect={onConnect} />)
    fireEvent.click(screen.getByText('主机 / 终端'))

    // Fill target fields
    const host = screen.getByText('主机').parentElement!.querySelector('input') as HTMLInputElement
    const user = screen.getByText('用户名').parentElement!.querySelector('input') as HTMLInputElement
    fireEvent.input(host, { target: { value: '10.0.0.5' } })
    fireEvent.input(user, { target: { value: 'app' } })

    // Enable ProxyJump
    const toggleBtn = screen.getByRole('switch')
    fireEvent.click(toggleBtn)

    // Fill jump fields
    const jumpHost = screen.getByText('跳板主机').parentElement!.querySelector('input') as HTMLInputElement
    const jumpUser = screen.getByText('跳板用户').parentElement!.querySelector('input') as HTMLInputElement
    fireEvent.input(jumpHost, { target: { value: 'bastion.example.com' } })
    fireEvent.input(jumpUser, { target: { value: 'ec2-user' } })

    // Fill jump secret (placeholder is the proxyJumpSecret i18n key: '跳板密码/口令')
    const jumpSecretInput = screen.getByPlaceholderText('跳板密码/口令') as HTMLInputElement
    fireEvent.change(jumpSecretInput, { target: { value: 'jump-pw-123' } })

    // Click Save & Connect
    fireEvent.click(screen.getByText('保存并连接'))

    // onConnect args should carry jump with secret
    expect(onConnect).toHaveBeenCalledTimes(1)
    const [args] = onConnect.mock.calls[0] as [import('../../services/ssh').SshConnectArgs, unknown]
    expect(args.jump).toBeDefined()
    expect(args.jump?.host).toBe('bastion.example.com')
    expect(args.jump?.user).toBe('ec2-user')
    expect(args.jump?.secret).toBe('jump-pw-123')

    // saveProfile should be called WITHOUT jump secret
    expect(h.saveProfile).toHaveBeenCalledTimes(1)
    const savedProfile = h.saveProfile.mock.calls[0][0] as ConnectionProfile
    expect(savedProfile.jump?.host).toBe('bastion.example.com')
    expect(JSON.stringify(savedProfile)).not.toContain('jump-pw-123')
    // jump.secret should not be in the saved profile
    expect(JSON.stringify(savedProfile)).not.toContain('"secret"')
  })

  it('Save&Connect persists host notes on the saved profile', () => {
    const onConnect = vi.fn()
    wrap(<NewConnectionModal onClose={() => {}} onConnect={onConnect} />)
    fireEvent.click(screen.getByText('主机 / 终端'))

    const host = screen.getByText('主机').parentElement!.querySelector('input') as HTMLInputElement
    const user = screen.getByText('用户名').parentElement!.querySelector('input') as HTMLInputElement
    const notes = screen.getByText('备注').parentElement!.querySelector('textarea') as HTMLTextAreaElement
    fireEvent.input(host, { target: { value: '10.0.0.8' } })
    fireEvent.input(user, { target: { value: 'deploy' } })
    fireEvent.change(notes, { target: { value: '生产主机，密码提示看团队 vault 条目 A' } })

    fireEvent.click(screen.getByText('保存并连接'))

    expect(h.saveProfile).toHaveBeenCalledTimes(1)
    expect(h.saveProfile.mock.calls[0][0]).toMatchObject({
      id: 'live-10.0.0.8:22-deploy',
      notes: '生产主机，密码提示看团队 vault 条目 A',
    })
  })

  it('Save&Connect persists DB notes on the saved profile', () => {
    h.dbConnect.mockImplementation(() => new Promise(() => {}))
    wrap(<NewConnectionModal onClose={() => {}} />)

    const name = screen.getByText('名称').parentElement!.querySelector('input') as HTMLInputElement
    const host = screen.getByText('主机').parentElement!.querySelector('input') as HTMLInputElement
    const user = screen.getByText('用户').parentElement!.querySelector('input') as HTMLInputElement
    const notes = screen.getByText('备注').parentElement!.querySelector('textarea') as HTMLTextAreaElement
    fireEvent.change(name, { target: { value: 'orders-prod' } })
    fireEvent.change(host, { target: { value: '127.0.0.1' } })
    fireEvent.change(user, { target: { value: 'app_ro' } })
    fireEvent.change(notes, { target: { value: '只读账号，密码提示：轮换批次 2026Q3' } })

    fireEvent.click(screen.getByText('保存并连接'))

    expect(h.saveDbConnection).toHaveBeenCalledTimes(1)
    expect(h.saveDbConnection.mock.calls[0][0]).toMatchObject({
      id: 'db-generated-id',
      name: 'orders-prod',
      notes: '只读账号，密码提示：轮换批次 2026Q3',
    })
  })
})

describe('NewConnectionModal — 本地终端', () => {
  beforeEach(() => { h.saveProfile.mockClear() })

  it('选中「本地」协议后隐藏主机/端口/用户名/密码字段', () => {
    wrap(<NewConnectionModal onClose={() => {}} onOpenTerminal={() => {}} />)
    fireEvent.click(screen.getByText('主机 / 终端'))
    // 切到本地协议。
    fireEvent.click(screen.getByText('本地'))
    // 本地终端不应显示这些 SSH 字段。
    expect(screen.queryByText('主机')).toBeNull()
    expect(screen.queryByText('端口')).toBeNull()
    expect(screen.queryByText('用户名')).toBeNull()
    expect(screen.queryByPlaceholderText('密码')).toBeNull()
    // 名称与分组仍在。
    expect(screen.getByText('名称')).toBeTruthy()
    expect(screen.getByText('分组')).toBeTruthy()
  })

  it('保存本地连接:持久化 proto=local 的 profile 且不含认证字段', () => {
    const onOpenTerminal = vi.fn()
    const onClose = vi.fn()
    wrap(<NewConnectionModal onClose={onClose} onOpenTerminal={onOpenTerminal} />)
    fireEvent.click(screen.getByText('主机 / 终端'))
    fireEvent.click(screen.getByText('本地'))
    const name = screen.getByText('名称').parentElement!.querySelector('input') as HTMLInputElement
    fireEvent.input(name, { target: { value: '本机' } })
    fireEvent.click(screen.getByText('连接'))
    // 应持久化 profile 以便进 Vault、可复用。
    expect(h.saveProfile).toHaveBeenCalledTimes(1)
    const saved = h.saveProfile.mock.calls[0][0] as ConnectionProfile
    expect(saved).toMatchObject({ name: '本机', proto: 'local' })
    // 认证字段为占位空值,不泄漏用户名/主机。
    expect(saved.host).toBe('')
    expect(saved.user).toBe('')
    // 同时打开本地终端标签。
    expect(onOpenTerminal).toHaveBeenCalledWith({ proto: 'local', name: '本机' })
    expect(onClose).toHaveBeenCalledTimes(1)
  })
})

describe('NewConnectionModal — edit mode', () => {
  beforeEach(() => { h.saveProfile.mockClear(); h.sshTest.mockReset() })

  it('leaves the password field empty in edit mode (secrets never stored)', () => {
    wrap(<NewConnectionModal editProfile={PROFILE} onClose={() => {}} />)
    const pw = screen.getByPlaceholderText('密码') as HTMLInputElement
    expect(pw.value).toBe('')
  })

  it('renders the edit title and prefills fields from the profile', () => {
    wrap(<NewConnectionModal editProfile={PROFILE} onClose={() => {}} />)
    expect(screen.getByText('编辑连接')).toBeTruthy()
    expect((screen.getByDisplayValue('my-server') as HTMLInputElement)).toBeTruthy()
    expect((screen.getByDisplayValue('1.2.3.4') as HTMLInputElement)).toBeTruthy()
    expect((screen.getByDisplayValue('2222') as HTMLInputElement)).toBeTruthy()
    expect((screen.getByDisplayValue('deploy') as HTMLInputElement)).toBeTruthy()
  })

  it('Save updates the SAME id, calls onSaved, and does NOT call onConnect', () => {
    const onSaved = vi.fn()
    const onConnect = vi.fn()
    const onClose = vi.fn()
    wrap(<NewConnectionModal editProfile={PROFILE} onSaved={onSaved} onConnect={onConnect} onClose={onClose} />)
    fireEvent.click(screen.getByText('保存'))
    expect(h.saveProfile).toHaveBeenCalledTimes(1)
    expect(h.saveProfile.mock.calls[0][0]).toMatchObject({ id: 'live-1.2.3.4:22-deploy', name: 'my-server', host: '1.2.3.4', port: 2222, user: 'deploy' })
    expect(onSaved).toHaveBeenCalledTimes(1)
    expect(onConnect).not.toHaveBeenCalled()
    expect(onClose).toHaveBeenCalledTimes(1)
  })

  it('prefills jump fields from editProfile.jump (no secret)', () => {
    wrap(<NewConnectionModal editProfile={PROFILE_WITH_JUMP} onClose={() => {}} />)
    // Toggle should be ON because profile has jump
    expect(screen.getByText('跳板主机')).toBeTruthy()
    expect(screen.getByDisplayValue('bastion.example.com')).toBeTruthy()
    expect(screen.getByDisplayValue('ec2-user')).toBeTruthy()
    // Jump secret should be empty (never prefilled)
    const jumpSecretInputs = document.querySelectorAll('input[type="password"]')
    jumpSecretInputs.forEach(inp => {
      expect((inp as HTMLInputElement).value).toBe('')
    })
  })

  it('Save in edit mode persists jump profile WITHOUT secret', () => {
    const onSaved = vi.fn()
    const onClose = vi.fn()
    wrap(<NewConnectionModal editProfile={PROFILE_WITH_JUMP} onSaved={onSaved} onClose={onClose} />)
    fireEvent.click(screen.getByText('保存'))
    expect(h.saveProfile).toHaveBeenCalledTimes(1)
    const saved = h.saveProfile.mock.calls[0][0] as ConnectionProfile
    expect(saved.jump?.host).toBe('bastion.example.com')
    expect(saved.jump?.user).toBe('ec2-user')
    // No secret in saved profile
    expect(JSON.stringify(saved)).not.toContain('"secret"')
    expect(onSaved).toHaveBeenCalledTimes(1)
  })
})

describe('NewConnectionModal — SSH key file picker & 2FA', () => {
  beforeEach(() => {
    h.saveProfile.mockClear()
    h.sshTest.mockReset()
    h.dialogOpen.mockReset()
    delete (window as unknown as Record<string, unknown>).__TAURI_INTERNALS__
  })

  it('picks a key file via native dialog (no extension restriction) and threads secondFactor without persisting it', async () => {
    ;(window as unknown as Record<string, unknown>).__TAURI_INTERNALS__ = {}
    h.dialogOpen.mockResolvedValue('/Users/tester/.ssh/spark-temp.key')
    h.sshTest.mockResolvedValue({ ok: true, latencyMs: 12 })
    const onConnect = vi.fn()

    wrap(<NewConnectionModal onClose={() => {}} onConnect={onConnect} initialKind="host" />)

    const host = screen.getByText('主机').parentElement!.querySelector('input') as HTMLInputElement
    const user = screen.getByText('用户名').parentElement!.querySelector('input') as HTMLInputElement
    fireEvent.input(host, { target: { value: 'example.com' } })
    fireEvent.input(user, { target: { value: 'admin' } })

    // Switch to key-file auth
    fireEvent.click(screen.getByText('密钥文件'))

    // Empty key path disables SSH test button
    const testBtn = screen.getByText('测试连接').closest('button') as HTMLButtonElement
    expect(testBtn.disabled).toBe(true)

    // Pick key file via native dialog button
    fireEvent.click(screen.getByRole('button', { name: /选择文件/ }))
    await waitFor(() => expect(h.dialogOpen).toHaveBeenCalledTimes(1))
    expect(h.dialogOpen).toHaveBeenCalledWith(expect.objectContaining({ multiple: false }))
    expect(h.dialogOpen.mock.calls[0][0]).not.toHaveProperty('filters')

    const keyInput = screen.getByLabelText('密钥路径') as HTMLInputElement
    await waitFor(() => expect(keyInput.value).toBe('/Users/tester/.ssh/spark-temp.key'))
    expect(testBtn.disabled).toBe(false)

    // Fill optional 2FA account password
    const mfaInput = screen.getByPlaceholderText('仅服务器要求「密钥 + 密码」双重认证时填写') as HTMLInputElement
    fireEvent.change(mfaInput, { target: { value: 'linux-account-pw' } })

    // Test connection sends keyFile + secondFactor
    fireEvent.click(testBtn)
    await waitFor(() => expect(h.sshTest).toHaveBeenCalledTimes(1))
    expect(h.sshTest.mock.calls[0][0]).toMatchObject({
      host: 'example.com',
      user: 'admin',
      auth: { method: 'keyFile', path: '/Users/tester/.ssh/spark-temp.key' },
      secondFactor: 'linux-account-pw',
    })

    // Save & Connect sends secondFactor in memory, but NEVER persists it to profile
    fireEvent.click(screen.getByText('保存并连接'))
    expect(onConnect).toHaveBeenCalledTimes(1)
    expect(onConnect.mock.calls[0][0]).toMatchObject({
      auth: { method: 'keyFile', path: '/Users/tester/.ssh/spark-temp.key' },
      secondFactor: 'linux-account-pw',
    })
    expect(h.saveProfile).toHaveBeenCalledTimes(1)
    const saved = h.saveProfile.mock.calls[0][0] as ConnectionProfile
    expect(saved.auth).toEqual({ method: 'keyFile', path: '/Users/tester/.ssh/spark-temp.key' })
    expect(JSON.stringify(saved)).not.toContain('linux-account-pw')
    expect(JSON.stringify(saved)).not.toContain('secondFactor')
  })

  it('picks a jump host key file via native dialog when jump auth is keyFile', async () => {
    ;(window as unknown as Record<string, unknown>).__TAURI_INTERNALS__ = {}
    h.dialogOpen.mockResolvedValue('/Users/tester/.ssh/bastion_ed25519')

    wrap(<NewConnectionModal onClose={() => {}} onConnect={() => {}} initialKind="host" />)
    fireEvent.click(screen.getByRole('switch'))

    // Second "密钥文件" button belongs to the jump host auth selector
    const keyFileBtns = screen.getAllByText('密钥文件')
    fireEvent.click(keyFileBtns[1])

    fireEvent.click(screen.getByRole('button', { name: /选择文件/ }))
    await waitFor(() => {
      const jumpInput = document.getElementById('ssh-jump-key-path') as HTMLInputElement
      expect(jumpInput.value).toBe('/Users/tester/.ssh/bastion_ed25519')
    })
  })

  it('shows localized hints for PassphraseRequired and AdditionalAuthRequired test results', async () => {
    h.sshTest
      .mockResolvedValueOnce({ ok: false, latencyMs: 5, error: 'private key requires a passphrase', errorKind: 'PassphraseRequired' })
      .mockResolvedValueOnce({ ok: false, latencyMs: 18, error: 'public key accepted; password required', errorKind: 'AdditionalAuthRequired' })

    wrap(<NewConnectionModal onClose={() => {}} onConnect={() => {}} initialKind="host" />)
    const host = screen.getByText('主机').parentElement!.querySelector('input') as HTMLInputElement
    const user = screen.getByText('用户名').parentElement!.querySelector('input') as HTMLInputElement
    fireEvent.input(host, { target: { value: 'example.com' } })
    fireEvent.input(user, { target: { value: 'admin' } })
    fireEvent.click(screen.getByText('密钥文件'))
    fireEvent.change(screen.getByLabelText('密钥路径'), { target: { value: '~/.ssh/id_ed25519' } })

    fireEvent.click(screen.getByText('测试连接'))
    await waitFor(() => expect(screen.getByText(/私钥已加密，请填写密钥口令/)).toBeTruthy())

    fireEvent.click(screen.getByText(/私钥已加密，请填写密钥口令/).closest('button')!)
    await waitFor(() => expect(screen.getByText(/公钥已通过，请填写账号密码完成二次认证/)).toBeTruthy())
  })
})

describe('NewConnectionModal — WU-01 dual-mode shell & SSH / Proxy transport', () => {
  beforeEach(() => {
    h.testConnection.mockReset()
    h.testTransport.mockReset()
    h.dbConnect.mockReset()
    h.saveDbConnection.mockReset()
    h.loadProfiles.mockReturnValue([
      { id: 'vault-bastion', name: 'prod-bastion', host: '10.0.0.1', port: 22, user: 'ops', auth: { method: 'password' } },
    ])
  })

  it('shows Host/DB kind cards in create mode, hides them in edit mode, and DB edit save updates profile without auto-connect', () => {
    const onClose = vi.fn()
    const onSaved = vi.fn()
    // 1. Create mode shows kind cards + 4 DB sub-tabs
    const createView = wrap(<NewConnectionModal onClose={onClose} />)
    expect(screen.getByTestId('kind-card-host')).toBeTruthy()
    expect(screen.getByTestId('kind-card-db')).toBeTruthy()
    expect(screen.getByRole('tab', { name: /常规/ })).toBeTruthy()
    expect(screen.getByRole('tab', { name: /SSH \/ 代理/ })).toBeTruthy()
    expect(screen.getByRole('tab', { name: /SSL \/ TLS/ })).toBeTruthy()
    expect(screen.getByRole('tab', { name: /安全与超时/ })).toBeTruthy()
    createView.unmount()

    // 2. Edit mode hides kind cards, prefills DB profile, and Save updates profile without calling dbConnect
    wrap(
      <NewConnectionModal
        onClose={onClose}
        onSaved={onSaved}
        editProfile={{
          id: 'db-existing-1',
          name: 'orders-pg',
          dbType: 'postgres',
          engineId: 'postgres',
          host: 'pg.corp.internal',
          port: 5432,
          user: 'reader',
        }}
      />,
    )
    expect(screen.queryByTestId('kind-card-host')).toBeNull()
    expect(screen.queryByTestId('kind-card-db')).toBeNull()
    expect(screen.getByText('编辑连接')).toBeTruthy()
    expect(screen.getByDisplayValue('pg.corp.internal')).toBeTruthy()

    fireEvent.click(screen.getByRole('button', { name: '保存' }))
    expect(h.saveDbConnection).toHaveBeenCalledTimes(1)
    expect(h.saveDbConnection.mock.calls[0][0]).toMatchObject({ id: 'db-existing-1', host: 'pg.corp.internal' })
    expect(h.dbConnect).not.toHaveBeenCalled()
    expect(onSaved).toHaveBeenCalledTimes(1)
    expect(onClose).toHaveBeenCalledTimes(1)
  })

  it('hides SSH/Proxy and SSL/TLS tabs when a file database (SQLite) is selected', () => {
    wrap(<NewConnectionModal onClose={() => {}} />)
    expect(screen.getByRole('tab', { name: /SSH \/ 代理/ })).toBeTruthy()
    expect(screen.getByRole('tab', { name: /SSL \/ TLS/ })).toBeTruthy()

    fireEvent.click(screen.getByText('PostgreSQL'))
    fireEvent.click(screen.getByText('SQLite'))

    expect(screen.queryByRole('tab', { name: /SSH \/ 代理/ })).toBeNull()
    expect(screen.queryByRole('tab', { name: /SSL \/ TLS/ })).toBeNull()
    expect(screen.getByRole('tab', { name: /常规/ })).toBeTruthy()
  })

  it('supports 3 transport modes with dynamic route preview (zero 10.0.4.2) and tests transport via db_test_transport', async () => {
    h.testTransport.mockResolvedValue({
      ok: true,
      latencyMs: 9,
      mode: 'sshTunnel',
      targetEndpoint: 'db.prod.local:5432',
      hostKeyFingerprint: 'SHA256:testfp',
    })
    const { container } = wrap(<NewConnectionModal onClose={() => {}} />)

    // Switch to SSH / Proxy tab before filling host: route preview must show <host>:5432 and NEVER 10.0.4.2
    fireEvent.click(screen.getByRole('tab', { name: /SSH \/ 代理/ }))
    fireEvent.click(screen.getByRole('switch'))

    const routeBox = screen.getByTestId('transport-route-preview')
    expect(routeBox.textContent).toContain('<host>:5432')
    expect(routeBox.textContent).not.toContain('10.0.4.2')

    // Switch back to basic tab, enter real host, then return to transport tab
    fireEvent.click(screen.getByRole('tab', { name: /常规/ }))
    const hostInput = Array.from(container.querySelectorAll('input')).find(i => i.placeholder === '127.0.0.1')!
    fireEvent.change(hostInput, { target: { value: 'db.prod.local' } })
    fireEvent.click(screen.getByRole('tab', { name: /SSH \/ 代理/ }))

    expect(screen.getByTestId('transport-route-preview').textContent).toContain('db.prod.local:5432')
    expect(screen.getByTestId('transport-route-preview').textContent).toContain('prod-bastion:22')

    // Click Test Transport button -> calls db_test_transport
    fireEvent.click(screen.getByTestId('btn-test-transport'))
    await waitFor(() => expect(h.testTransport).toHaveBeenCalledTimes(1))
    expect(h.testTransport.mock.calls[0][0]).toMatchObject({
      mode: 'sshTunnel',
      sshHostId: 'vault-bastion',
      host: '10.0.0.1',
      port: 22,
      user: 'ops',
    })
    expect(h.testTransport.mock.calls[0][1]).toBe('db.prod.local')
    expect(h.testTransport.mock.calls[0][2]).toBe(5432)

    // Switch through SOCKS5 and HTTP Proxy modes
    fireEvent.click(screen.getByText('SOCKS5'))
    expect(screen.getByTestId('transport-route-preview').textContent).toContain('SOCKS5')
    fireEvent.click(screen.getByText('HTTP 代理'))
    expect(screen.getByTestId('transport-route-preview').textContent).toContain('HTTP')
  })

  it('WU-02: enforces SSL mode & sslNoVerify mutual exclusion, disables certs on disable, and disables SQL Server mTLS', async () => {
    render(<NewConnectionModal onClose={() => {}} initialKind="db" />)

    // Go to SSL / TLS tab and enable SSL
    fireEvent.click(screen.getByTestId('db-tab-ssl'))
    const enableSsl = screen.getByTestId('ssl-enable-checkbox') as HTMLInputElement
    fireEvent.click(enableSsl)

    const modeSelect = screen.getByTestId('ssl-mode-select') as HTMLSelectElement
    const caInput = screen.getByTestId('ssl-ca-cert-input') as HTMLInputElement
    const certInput = screen.getByTestId('ssl-client-cert-input') as HTMLInputElement
    const keyInput = screen.getByTestId('ssl-client-key-input') as HTMLInputElement
    const noVerify = screen.getByTestId('ssl-no-verify-checkbox') as HTMLInputElement

    // Default sslMode is verify-full; checking sslNoVerify downgrades mode to require
    expect(modeSelect.value).toBe('verify-full')
    fireEvent.click(noVerify)
    expect(noVerify.checked).toBe(true)
    expect(modeSelect.value).toBe('require')

    // Switching back to verify-full or verify-ca automatically unchecks sslNoVerify
    fireEvent.change(modeSelect, { target: { value: 'verify-ca' } })
    expect(noVerify.checked).toBe(false)

    // Switching to disable disables CA/client cert/key inputs & noVerify
    fireEvent.change(modeSelect, { target: { value: 'disable' } })
    expect(caInput.disabled).toBe(true)
    expect(certInput.disabled).toBe(true)
    expect(keyInput.disabled).toBe(true)
    expect(noVerify.disabled).toBe(true)

    // Switch back to verify-full and switch engine to SQL Server -> client cert/key disabled
    fireEvent.change(modeSelect, { target: { value: 'verify-full' } })
    fireEvent.click(screen.getByTestId('db-tab-basic'))
    fireEvent.click(screen.getByRole('button', { name: /PostgreSQL/i }))
    fireEvent.click(screen.getByRole('button', { name: /SQL Server/i }))
    fireEvent.click(screen.getByTestId('db-tab-ssl'))
    expect((screen.getByTestId('ssl-client-cert-input') as HTMLInputElement).disabled).toBe(true)
    expect((screen.getByTestId('ssl-client-key-input') as HTMLInputElement).disabled).toBe(true)
  })

  it('WU-02: parses pasted URI, supports custom_jdbc, persists safety & timeout fields, and shows edit-mode PROD badge', async () => {
    // 1. Create mode: Paste URI + Safety & Timeouts save
    const { unmount } = render(<NewConnectionModal onClose={() => {}} initialKind="db" />)

    fireEvent.click(screen.getByTestId('btn-paste-uri'))
    fireEvent.change(screen.getByTestId('uri-paste-input'), {
      target: { value: 'postgresql://readonly:topsecret@orders-db.internal:5433/orders?sslmode=require' },
    })
    fireEvent.click(screen.getByTestId('uri-paste-apply'))

    // Verify URI populated host/port/user/database & SSL
    fireEvent.click(screen.getByTestId('db-tab-ssl'))
    expect((screen.getByTestId('ssl-enable-checkbox') as HTMLInputElement).checked).toBe(true)
    expect((screen.getByTestId('ssl-mode-select') as HTMLSelectElement).value).toBe('require')

    // Enable PROD + ReadOnly + disable SavePassword in Safety & Timeouts tab
    fireEvent.click(screen.getByTestId('db-tab-safety'))
    fireEvent.click(screen.getByTestId('toggle-is-production').querySelector('[role="switch"]')!)
    fireEvent.click(screen.getByTestId('toggle-read-only').querySelector('[role="switch"]')!)
    fireEvent.click(screen.getByTestId('toggle-save-password').querySelector('[role="switch"]')!)

    // Save & Connect
    fireEvent.click(screen.getByRole('button', { name: /保存并连接/ }))
    await waitFor(() => expect(h.dbConnect).toHaveBeenCalledTimes(1))
    const saved = h.saveDbConnection.mock.calls[0][0]
    expect(saved.host).toBe('orders-db.internal')
    expect(saved.port).toBe(5433)
    expect(saved.user).toBe('readonly')
    expect(saved.database).toBe('orders')
    expect(saved.isProduction).toBe(true)
    expect(saved.readOnly).toBe(true)
    expect(saved.watermark).toBe(true)
    expect(saved.savePassword).toBe(false)
    expect(JSON.stringify(saved)).not.toContain('topsecret')
    unmount()

    // 2. Edit mode of a PROD profile shows restrained outline PROD badge in modal header
    render(<NewConnectionModal onClose={() => {}} editProfile={saved} />)
    expect(screen.getByTestId('conn-modal-prod-badge').textContent).toBe('PROD')
  })

  it('WU-02: custom_jdbc engine shows custom JDBC fields without built-in driver download card', () => {
    render(<NewConnectionModal onClose={() => {}} initialKind="db" />)
    fireEvent.click(screen.getByRole('button', { name: /PostgreSQL/i }))
    fireEvent.click(screen.getByRole('button', { name: /Custom JDBC/i }))
    expect(screen.getByTestId('custom-jdbc-section')).toBeTruthy()
    expect(screen.queryByText(/未安装 JDBC 驱动/)).toBeNull()
  })

  it('persists watermark: false when disabling canvas watermark on a PROD connection and keeps it off in edit mode', async () => {
    const { unmount } = render(<NewConnectionModal onClose={() => {}} initialKind="db" />)
    fireEvent.click(screen.getByTestId('btn-paste-uri'))
    fireEvent.change(screen.getByTestId('uri-paste-input'), {
      target: { value: 'postgresql://readonly@10.0.0.12:5432/orders' },
    })
    fireEvent.click(screen.getByTestId('uri-paste-apply'))

    fireEvent.click(screen.getByTestId('db-tab-safety'))
    const prodSwitch = screen.getByTestId('toggle-is-production').querySelector('[role="switch"]')!
    const wmSwitch = screen.getByTestId('toggle-watermark').querySelector('[role="switch"]')!

    // Turning on PROD auto-enables watermark; then user explicitly disables watermark
    fireEvent.click(prodSwitch)
    expect(wmSwitch.getAttribute('aria-checked')).toBe('true')
    fireEvent.click(wmSwitch)
    expect(wmSwitch.getAttribute('aria-checked')).toBe('false')

    fireEvent.click(screen.getByRole('button', { name: /保存并连接/ }))
    await waitFor(() => expect(h.saveDbConnection).toHaveBeenCalledTimes(1))
    const saved = h.saveDbConnection.mock.calls[0][0]
    expect(saved.isProduction).toBe(true)
    expect(saved.watermark).toBe(false)
    unmount()

    // Reopen edit mode with saved profile -> watermark switch must stay OFF
    render(<NewConnectionModal onClose={() => {}} editProfile={saved} />)
    fireEvent.click(screen.getByTestId('db-tab-safety'))
    const reopenedWmSwitch = screen.getByTestId('toggle-watermark').querySelector('[role="switch"]')!
    expect(reopenedWmSwitch.getAttribute('aria-checked')).toBe('false')
  })
})
